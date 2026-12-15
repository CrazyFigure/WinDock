//! 主实例：单实例锁、IPC 转发、全局状态机与生命周期协调。
//!
//! 生命周期顺序（安全前置门禁）：创建双栏窗口 → 守护进程握手 → 落盘恢复记录 → 隐藏任务栏。
//! 退出顺序：撤销 AppBar → 恢复任务栏 → 通知守护进程 → 清除恢复标记。

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::os::windows::io::IntoRawHandle;
use std::os::windows::process::CommandExt;
use std::sync::atomic::{AtomicIsize, AtomicU32, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, LRESULT, POINT, RECT, WAIT_OBJECT_0, WPARAM};
use windows::Win32::Graphics::Gdi::InvalidateRect;
use windows::Win32::System::Threading::{
    CreateMutexW, GetCurrentProcess, TerminateProcess, WaitForSingleObject,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    MOD_ALT, MOD_CONTROL, MOD_SHIFT, VK_DOWN, VK_ESCAPE, VK_LWIN, VK_RETURN, VK_RWIN, VK_UP,
};
use windows::Win32::UI::Shell::{Shell_NotifyIconW, NIIF_INFO, NIF_INFO, NIM_MODIFY, NOTIFYICONDATAW};
use windows::Win32::UI::WindowsAndMessaging::*;

mod updates;

use crate::attention::{AttentionReason, Outcome};
use crate::config::{Config, DockItem, DockItems, Store};
use crate::dock::icons::{IconCache, IconResult, IconWorker, DOCK_ICON_SRC_SIZE};
use crate::dock::items::{self, FuncKind};
use crate::dock::preview::{PreviewClick, PreviewRequest, WindowPreview};
use crate::dock::render::{render, RenderCtx};
use crate::dock::Dock;
use crate::guard::Heartbeat;
use crate::hotkey;
use crate::menu::{icon, ContextMenu, MenuItem};
use crate::monitor::{self, MonitorState};
use crate::taskbar::{self, TaskbarController, WM_APP_TASKBAR_RESHOW};
use crate::topbar::color_sync::{self, Rgb};
use crate::topbar::ime::{self, WM_APP_IME_SYNC};
use crate::topbar::panel::{NetworkData, PanelAction, PanelKind, StatusPanel};
use crate::topbar::status;
use crate::topbar::tray_mirror::{self, TrayIconCache, TrayInvocation, TrayItem, TrayOutcome, TrayRefreshRequest, TraySnapshot, TrayTarget};
use crate::topbar::tray_popover::Popover;
use crate::topbar::tray_popup::{CancelSignal, CoverContext, WM_APP_TRAY_COVER_ZORDER};
use crate::topbar::tray_tooltip::{TipTarget, TrayTooltip, TIMER_TRAY_TIP};
use crate::topbar::work_area::WorkAreaWindows;
use crate::topbar::{Hit, TopBar};
use crate::tray::Tray;
use crate::ui::DibTarget;
use crate::win32::{all_monitors, class_name, monitor_at_cursor, wide, wide_static, window_dpi, MonitorInfo};

pub const CLASS_MAIN: &str = "WinDockMain";
pub const MUTEX_NAME: &str = "Local\\WinDock-SingleInstance";
pub const WM_APP_IPC: u32 = WM_APP + 1;
pub const WM_APP_TRAY: u32 = WM_APP + 2;
pub const WM_APP_COLOR: u32 = WM_APP + 32;
pub const WM_APP_DOCK_COLOR: u32 = WM_APP + 33;
pub const WM_APP_OVERLAY_DISMISS: u32 = WM_APP + 60;
pub const WM_APP_OVERLAY_WHEEL: u32 = WM_APP + 61;
pub const WM_APP_OVERLAY_KEY: u32 = WM_APP + 62;
pub const WM_APP_PANEL_DRAG_MOVE: u32 = WM_APP + 63;
pub const WM_APP_PANEL_DRAG_UP: u32 = WM_APP + 64;

pub const IPC_SETTINGS: usize = 1;
pub const IPC_TOGGLE_DOCK: usize = 2;
pub const IPC_TOGGLE_TOPBAR: usize = 3;
pub const IPC_RESTORE_TASKBAR: usize = 4;

const TIMER_FRAME: usize = 1;
const TIMER_SLOW: usize = 2;
const TIMER_EDGE: usize = 3;
const TIMER_TRAY_CONTEXT: usize = 4;
const TIMER_TRAY_FLASH: usize = 6;
/// 固定图标内容的后台刷新周期（提醒本身已由事件驱动，不再需要高频复查）。
const TRAY_ICON_REFRESH_MS: Duration = Duration::from_millis(1500);
/// 等待滚动或键盘操作暂歇后再借用原生任务栏。
const TRAY_CAPTURE_IDLE_MS: u32 = 320;
/// 事件驱动强制图标刷新的最小间隔（每次都要借用任务栏并挂遮罩，必须限频）。
const TRAY_FORCED_REFRESH_MIN_INTERVAL: Duration = Duration::from_millis(800);
/// 应用进入前台后，图标需稳定这么久才允许学习为常态基线（避免学到尚未改回去的提醒图标）。
const BASELINE_LEARN_SETTLE: Duration = Duration::from_millis(1500);
/// 容许短时重绘或遮挡，超时后丢弃旧事件及其确认计数。
const ATTENTION_SAMPLE_TIMEOUT: Duration = Duration::from_secs(5);
/// 采样被取消后的初次退避重试间隔。
const TRAY_CANCELED_RETRY_DELAY: Duration = Duration::from_millis(350);
/// 连续多次取消后放宽至空闲周期，避免高频与用户输入抢占遮罩。
const TRAY_CANCELED_STREAK_DELAY: Duration = Duration::from_millis(750);
/// Windows Shell 窗口任务栏闪烁事件码（HSHELL_REDRAW | HSHELL_HIGHBIT）。
const HSHELL_FLASH_CODE: usize = 0x8006;
/// Explorer 重建、主题切换等整体性变化后的提醒抑制窗口。
const ATTENTION_RESUBSCRIBE_SUPPRESS: Duration = Duration::from_secs(2);
/// 固定溢出项首屏自动补采实时图的最大非取消尝试次数（仅单元测试使用）。
#[cfg(test)]
const MAX_OVERFLOW_LIVE_ATTEMPTS: u8 = 3;
/// Win+D 切换桌面或窗口还原动画结束后的状态复查定时器。
const TIMER_MONITOR_SETTLE: usize = 7;
/// 最大化窗口取色二次校验定时器（覆盖还原动画滞后导致首次采到壁纸残影的场景）。
const TIMER_COLOR_RECHECK: usize = 8;
/// 光标进入顶部栏后二次确认外部窗口离焦的防竞态定时器（规避 Win32 投递消息优先于输入队列的竞争）。
const TIMER_TOPBAR_LEAVE_SYNC: usize = 9;
/// 顶栏共用轻量校对定时器，处理没有窗口事件的输入法切换和应用内预览。
const TIMER_TOPBAR_SYNC: usize = 10;
/// 面板操作或输入法切换后一次性复查定时器。
const TIMER_IME_RECHECK: usize = 11;
/// 在有效点击发出的异步恢复完成后，把窗口切到前台。
const TIMER_WINDOW_RESTORE: usize = 12;
/// 等首屏窗口消息处理完再采样。底部有交互时短暂复查，随后交还常规刷新。
const TIMER_TRAY_STARTUP: usize = 13;
const TRAY_STARTUP_RETRY_MS: u32 = 100;
const HK_DOCK: i32 = 7001;
const HK_TOPBAR: i32 = 7002;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// 85 MB 软水位：超过即触发降载。
const SOFT_WATERMARK: u64 = 85_000_000;

// ---------- 菜单命令 ----------
const M_SETTINGS: usize = 1;
const M_TOGGLE_DOCK: usize = 2;
const M_TOGGLE_TOPBAR: usize = 3;
const M_TOGGLE_TASKBAR: usize = 4;
const M_EXIT: usize = 5;
const M_ABOUT: usize = 6;
const M_LOCK: usize = 7;
const M_SLEEP: usize = 8;
const M_RESTART: usize = 9;
const M_SHUTDOWN: usize = 10;
const M_TASKMGR: usize = 11;
const M_STARTUP: usize = 13;
const M_RESTART_APP: usize = 14;
const M_APP_OPEN: usize = 100;
const M_APP_NEW: usize = 101;
const M_APP_ADMIN: usize = 102;
const M_APP_LOCATION: usize = 103;
const M_APP_PIN: usize = 104;
const M_APP_UNPIN: usize = 105;
const M_APP_CLOSE_WINDOWS: usize = 106;
const M_TRASH_OPEN: usize = 111;
const M_TRASH_EMPTY: usize = 112;
const M_FUNC_OPEN: usize = 113;
const M_FUNC_LOCATION: usize = 114;
const M_FUNC_UNPIN: usize = 115;
const M_FG_MIN: usize = 300;
const M_FG_MAX: usize = 301;
const M_FG_CENTER: usize = 302;
const M_FG_CLOSE: usize = 303;
const M_FG_LEFT_HALF: usize = 304;
const M_FG_RIGHT_HALF: usize = 305;
const M_SHOW_DESKTOP: usize = 306;
const M_OPEN_FILE_MANAGER: usize = 307;
const M_OPEN_TERMINAL: usize = 308;
const M_OPEN_BASE: usize = 310;
const M_OPEN_LAST: usize = M_OPEN_BASE + 5;

/// 首次取色等待窗口绘制，普通复查可用窗口自身颜色兜底，输入后的快速复查只看可见像素。
#[derive(Clone, Copy, PartialEq, Eq)]
enum CaptionSample {
    Initial,
    Recheck,
    AfterInput,
}

/// 后台取色结果通过窗口消息移交，收发两端共用同一类型。
struct CaptionResult {
    token: u64,
    hmon: isize,
    target: isize,
    kind: CaptionSample,
    rgb: Option<Rgb>,
}

/// 复用系统输入时间，在 200ms 校对周期内尽早采样，并留出一次关闭动画结束后的复查。
/// 连续移动鼠标时限制采样频率，停止操作后不再额外采样。系统毫秒计数会回绕。
fn caption_probe_due(now: u32, input: u32, previous: Option<u32>) -> bool {
    // 刚移动鼠标就关闭预览时，首采可能受上次限频影响，给两个约 400ms 的周期留出余量。
    const INPUT_WINDOW_MS: u32 = 850;
    const MIN_INTERVAL_MS: u32 = 350;
    now.wrapping_sub(input) <= INPUT_WINDOW_MS
        && previous.is_none_or(|last| now.wrapping_sub(last) >= MIN_INTERVAL_MS)
}

static APP_PTR: AtomicIsize = AtomicIsize::new(0);
static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);
static SHELL_HOOK_MSG: AtomicU32 = AtomicU32::new(0);
thread_local! {
    /// with_app 重入深度：模态菜单/DestroyWindow 期间同步派发的嵌套消息直接忽略，避免 `&mut` 别名。
    static HANDLER_DEPTH: Cell<u32> = const { Cell::new(0) };
}

pub fn app_ptr() -> *mut App {
    APP_PTR.load(Ordering::SeqCst) as *mut App
}

/// 当前是否正处于 App 事件处理（嵌套消息应被忽略）。
pub fn handler_busy() -> bool {
    HANDLER_DEPTH.with(|d| d.get()) > 0
}

/// 通过窗口 GWLP_USERDATA 取回 App 并执行回调。
pub fn with_app(hwnd: HWND, f: impl FnOnce(&mut App)) {
    if HANDLER_DEPTH.with(|d| d.get()) > 0 {
        return;
    }
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut App;
    if ptr.is_null() {
        return;
    }
    hold_app(|| f(unsafe { &mut *ptr }));
}

/// 在已持有 `&mut App` 的自定义窗口过程中执行回调，按嵌套深度保存并恢复标志，防止重入修改 `App`。
pub fn hold_app<R>(f: impl FnOnce() -> R) -> R {
    struct DepthGuard(u32);
    impl Drop for DepthGuard {
        fn drop(&mut self) {
            HANDLER_DEPTH.with(|d| d.set(self.0));
        }
    }
    let prev = HANDLER_DEPTH.with(|d| {
        let p = d.get();
        d.set(p + 1);
        p
    });
    let _guard = DepthGuard(prev);
    f()
}

pub fn tray_icon_cache() -> Arc<TrayIconCache> {
    let ptr = app_ptr();
    if ptr.is_null() {
        return Arc::new(TrayIconCache::default());
    }
    unsafe { (*ptr).tray_icons.clone() }
}

pub fn app_icon_cache() -> Arc<IconCache> {
    let ptr = app_ptr();
    if ptr.is_null() {
        return Arc::new(IconCache::default());
    }
    unsafe { (*ptr).icons.clone() }
}

// ---------- 单实例 ----------

pub enum Instance {
    Primary(HANDLE),
    Secondary(HWND),
}

pub fn find_main_window() -> Option<HWND> {
    unsafe { FindWindowW(wide_static(CLASS_MAIN), None).ok().filter(|h| !h.0.is_null()) }
}

pub fn acquire_instance() -> Result<Instance, String> {
    let name = wide(MUTEX_NAME);
    let handle = unsafe { CreateMutexW(None, true, PCWSTR(name.as_ptr())).map_err(crate::win32::error_string)? };
    if unsafe { windows::Win32::Foundation::GetLastError() } == windows::Win32::Foundation::ERROR_ALREADY_EXISTS {
        unsafe {
            let _ = CloseHandle(handle);
        }
        Ok(Instance::Secondary(find_main_window().unwrap_or_default()))
    } else {
        Ok(Instance::Primary(handle))
    }
}

/// 把命令转发给已有主实例；返回是否送达。
pub fn forward(hwnd: HWND, cmd: usize) -> bool {
    if hwnd.0.is_null() {
        return false;
    }
    let mut result: usize = 0;
    let r = unsafe {
        SendMessageTimeoutW(
            hwnd,
            WM_APP_IPC,
            WPARAM(cmd),
            LPARAM(1),
            SMTO_ABORTIFHUNG | SMTO_NOTIMEOUTIFNOTHUNG,
            3000,
            Some(&mut result),
        )
    };
    r.0 != 0 && result == 1
}

// ---------- 菜单上下文 ----------

fn cursor_pos() -> POINT {
    let mut pt = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut pt);
    }
    pt
}

fn invalidate(hwnd: HWND) {
    unsafe {
        let _ = InvalidateRect(hwnd, None, false);
    }
}

fn fill_buf(buf: &mut [u16], s: &str) {
    let wide_s: Vec<u16> = s.encode_utf16().take(buf.len() - 1).collect();
    buf[..wide_s.len()].copy_from_slice(&wide_s);
    buf[wide_s.len()] = 0;
}

fn is_desktop_class(class: &str) -> bool {
    matches!(
        class,
        "Progman"
            | "WorkerW"
            | "Shell_TrayWnd"
            | "Shell_SecondaryTrayWnd"
            | "Shell_IconView"
            | "#32768"
            | "tooltips_class32"
            | "Windows.UI.Input.InputSite.WindowClass"
            | "Windows.UI.Composition.DesktopWindowContentBridge"
    ) || class.starts_with("NotifyIconOverflowWindow")
        || class.starts_with("TopLevelWindowForOverflowXamlIsland")
        || class.starts_with("Xaml_WindowedPopupClass")
        || class.contains("QWindowPopup")
        // 仅过滤内部壳层与浮窗；设置窗口作为独立应用窗口允许前台菜单与窗口管理操作
        || (class.starts_with("WinDock") && class != crate::settings::CLASS_SETTINGS)
}

#[derive(Clone, Default)]
pub enum MenuCtx {
    #[default]
    None,
    DockEntry(usize, usize),
    DockFunc(usize),
    Foreground(isize),
    ShelfKey(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DropPathKind {
    App,
    Folder,
    PlainFile,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DockDropAction {
    Reject,
    MoveToTrash,
    OpenWithApp(usize),
    PinToRight,
    PinAppsOrFolders,
}

/// 区分外部拖入路径属于应用、文件夹还是普通文件，避免普通文档误触发 Dock 固定。
fn classify_drop_path(path: &str) -> DropPathKind {
    if std::path::Path::new(path).is_dir() {
        return DropPathKind::Folder;
    }
    let lower = path.to_ascii_lowercase();
    if lower.ends_with(".exe") || lower.ends_with(".lnk") || lower.ends_with(".bat") || lower.ends_with(".cmd") {
        DropPathKind::App
    } else {
        DropPathKind::PlainFile
    }
}

/// 根据拖放区位置、命中槽位类型与拖入条目类别决定 Dock 外部拖放行为。
fn plan_dock_drop(
    in_zone: bool,
    in_right_zone: bool,
    hit_is_trash: bool,
    hit_app_idx: Option<usize>,
    hit_is_blocked_slot: bool,
    kinds: &[DropPathKind],
) -> DockDropAction {
    if !in_zone || kinds.is_empty() {
        return DockDropAction::Reject;
    }
    if hit_is_trash {
        return DockDropAction::MoveToTrash;
    }
    if kinds.iter().all(|k| *k == DropPathKind::PlainFile) {
        if let Some(app_idx) = hit_app_idx {
            if !hit_is_blocked_slot {
                return DockDropAction::OpenWithApp(app_idx);
            }
            return DockDropAction::Reject;
        }
        if in_right_zone && !hit_is_blocked_slot {
            return DockDropAction::PinToRight;
        }
        return DockDropAction::Reject;
    }
    if hit_is_blocked_slot {
        return DockDropAction::Reject;
    }
    DockDropAction::PinAppsOrFolders
}

/// entries 结构是否变化（决定是否 relayout）。
fn entries_same_structure(a: &crate::dock::items::EntryList, b: &crate::dock::items::EntryList) -> bool {
    a.apps.len() == b.apps.len()
        && a.right.len() == b.right.len()
        && a.apps.iter().zip(b.apps.iter()).all(|(x, y)| {
            x.id == y.id && x.icon_key == y.icon_key && x.windows.is_empty() == y.windows.is_empty()
        })
        && a.right.iter().zip(b.right.iter()).all(|(x, y)| x.kind == y.kind)
}

fn entries_equal(a: &crate::dock::items::EntryList, b: &crate::dock::items::EntryList) -> bool {
    entries_same_structure(a, b)
        && a.apps
            .iter()
            .zip(b.apps.iter())
            .all(|(x, y)| x.label == y.label && x.windows == y.windows)
}

struct TrayClick {
    target: TrayClickTarget,
    anchor: Option<RECT>,
    owner: HWND,
    is_popover: bool,
}

/// 端到端耗时超过该值才写日志（正常点击不刷屏）。
const CLICK_E2E_LOG_MS: u128 = 800;
/// 校验目标是否真正到前台的最长观察时间。
const CLICK_E2E_WATCH_MS: u64 = 3000;

/// 一次左键点击的端到端追踪：覆盖"排队等待 / 走向 / 点击线程 / 结果处理 / 窗口到前台"。
///
/// 上一轮只在点击线程内埋点，快路径与主线程排队完全没有日志，
/// 导致"点击后完全没反应、很久窗口才出现"这类问题无处定位。
struct ClickTrace {
    /// 点击受理时刻（排队中的后续点击沿用最早时刻，才能量出排队等待）。
    received_at: Instant,
    /// 走向：窗口快路径 / 原生托盘点击线程。
    route: &'static str,
    /// 被在途托盘工作挡住、等待其收尾的耗时。
    queued_ms: u128,
    /// 点击线程派发时刻。
    thread_started: Option<Instant>,
    /// 点击线程从派发到返回的耗时。
    thread_ms: u128,
    /// 结果处理耗时（在派发返回时确定，不含后续的到前台观察窗口）。
    handled_ms: u128,
    /// 目标可执行文件（小写），用于校验是否真的到了前台。
    target_exe: Option<String>,
    /// 目标窗口句柄（已知时优先按句柄校验）。
    target_hwnd: Option<isize>,
}

impl ClickTrace {
    fn new(received_at: Instant) -> Self {
        Self {
            received_at,
            route: "未派发",
            queued_ms: 0,
            thread_started: None,
            thread_ms: 0,
            handled_ms: 0,
            target_exe: None,
            target_hwnd: None,
        }
    }

    /// 当前前台窗口是否就是本次点击的目标。
    ///
    /// 句柄与可执行文件任一命中即算到达（快路径可能选中同应用的另一个窗口）；
    /// 目标身份完全未知时不做判定，避免误报"未到前台"。
    fn reached(&self, active: HWND) -> bool {
        if active.0.is_null() {
            return false;
        }
        if self.target_hwnd.is_some_and(|hwnd| active.0 as isize == hwnd) {
            return true;
        }
        match self.target_exe.as_deref() {
            Some(exe) => taskbar::process_image(taskbar::window_pid(active)) == exe,
            None => true,
        }
    }
}

/// 等待异步显示的单个窗口。新的用户操作或前台切换可以撤销此请求。
struct PendingWindowRestore {
    hwnd: HWND,
    pid: u32,
    foreground: HWND,
    input_sequence: Option<usize>,
    input_tick: Option<u32>,
    started: Instant,
    retried: bool,
}

enum TrayClickTarget {
    Shelf(TrayItem),
    Dock(DockOpen),
}

/// 无窗口时保留原始启动参数，只有确认没有托盘入口时才使用。
struct DockOpen {
    exe: String,
    pinned: Option<DockItem>,
}

impl DockOpen {
    fn launch(&self) {
        if let Some(item) = &self.pinned {
            items::launch_item(item);
        } else if !self.exe.is_empty() {
            let _ = crate::win32::open_shell_path("open", &self.exe, None);
        }
    }
}

enum TrayWork {
    // 图标采样中的用户点击排在其后，避免两个后台线程同时操作同一个原生托盘。
    Refresh {
        cancel: Arc<CancelSignal>,
        reading_overflow: bool,
        queued_click: Option<TrayClick>,
        /// 工作发起时刻：看门狗据此判定后台线程是否卡死。
        started_at: Instant,
    },
    Click {
        cancel: Arc<CancelSignal>,
        right: bool,
        screen: POINT,
        anchor: Option<RECT>,
        owner: HWND,
        is_popover: bool,
        dock_open: Option<DockOpen>,
        /// 托盘左键发起时的用户操作序号，用于识别随后的点击或按键。
        input_sequence: Option<usize>,
        queued_click: Option<TrayClick>,
        /// 工作发起时刻：看门狗据此判定后台线程是否卡死。
        started_at: Instant,
    },
}

impl TrayWork {
    /// 工作已持续多久。
    fn elapsed(&self) -> Duration {
        match self {
            TrayWork::Refresh { started_at, .. } | TrayWork::Click { started_at, .. } => started_at.elapsed(),
        }
    }

    /// 取出排队中的点击（看门狗强制收尾时用于立即放行）。
    fn take_queued_click(&mut self) -> Option<TrayClick> {
        match self {
            TrayWork::Refresh { queued_click, .. } | TrayWork::Click { queued_click, .. } => queued_click.take(),
        }
    }

    /// 将返回结果与发起该工作的取消信号对应，过期任务不能退还新任务的借用。
    fn signal(&self) -> &Arc<CancelSignal> {
        match self {
            TrayWork::Refresh { cancel, .. } | TrayWork::Click { cancel, .. } => cancel,
        }
    }

    /// 取消在途工作。
    fn cancel(&self) {
        self.signal().cancel();
    }
}

/// 在途托盘工作的硬超时：超过即判定后台线程卡死，强制收尾。
///
/// 实测曾出现点击排队 47 秒——工作线程被 Explorer 的跨进程调用拖住后不再返回，
/// `tray_work` 永远不复位，后续点击全部无限期等待。
const TRAY_WORK_TIMEOUT: Duration = Duration::from_millis(3000);
/// 点击排在在途工作之后最多等这么久，超出即放弃等待并立即派发。
const TRAY_CLICK_QUEUE_LIMIT: Duration = Duration::from_millis(800);
/// 同一图标仍等待原生唤起时的去抖窗口，已经显示的窗口可立即再次切换。
const TRAY_CLICK_DEBOUNCE: Duration = Duration::from_millis(350);
/// 顶栏按下/拖拽状态超过该时长且物理按键已抬起，即判定为卡住并强制清理。
const STUCK_PRESS_TIMEOUT: Duration = Duration::from_millis(1500);

/// 判断光标是否正处于指定显示器底部任务栏与 Dock 交互热区（用于延后后台托盘遮罩采样）。
fn cursor_in_bottom_taskbar_zone(pt: POINT, mon: MonitorInfo) -> bool {
    let band = crate::win32::dp(96, mon.dpi);
    pt.x >= mon.rect.left
        && pt.x < mon.rect.right
        && pt.y >= mon.rect.bottom - band
        && pt.y <= mon.rect.bottom
}

struct TrayContext {
    /// 发起右键菜单的顶部栏或收纳浮层窗口
    owner: HWND,
    /// 发起右键菜单的图标键，用于仅屏蔽该图标自身的悬浮提示
    key: String,
    /// 是否由收纳浮层发起（菜单关闭后需联动收起收纳浮层）
    is_popover: bool,
    /// 已捕获到的原生或自定义右键菜单窗口句柄
    menu: Option<HWND>,
    /// 右键菜单锚定的屏幕图标矩形，供首帧异步重定位稳定期持续纠偏使用
    anchor: Option<RECT>,
    /// 异步菜单稳定期截止时刻（期间若菜单被框架拉回底部则自动纠偏回锚点）
    settle_until: Option<Instant>,
}

/// 跟踪顶部栏托盘右键菜单及其对应图标的悬浮预览抑制状态。
#[derive(Default)]
struct TrayTipGate {
    context: Option<TrayContext>,
    /// 未捕获菜单窗口句柄时的兜底抑制 `(宿主窗口, 图标键)`，鼠标离开原图标即解除
    suppressed: Option<(HWND, String)>,
}

impl TrayTipGate {
    fn has_active_menu(&self) -> bool {
        self.context.is_some()
    }

    fn is_popover_owner(&self, hwnd: HWND) -> bool {
        self.context
            .as_ref()
            .is_some_and(|ctx| ctx.is_popover && ctx.owner == hwnd)
    }

    /// 仅抑制当前右键菜单所属的 `(宿主窗口, 图标键)`，移动到其他图标时照常显示预览。
    fn is_suppressed(&self, owner: HWND, key: &str) -> bool {
        self.context
            .as_ref()
            .is_some_and(|ctx| ctx.owner == owner && ctx.key == key)
            || self
                .suppressed
                .as_ref()
                .is_some_and(|(sup_owner, sup_key)| *sup_owner == owner && sup_key == key)
    }

    fn clear_suppressed(&mut self) {
        self.suppressed = None;
    }

    /// 鼠标移出兜底抑制的图标（进入其他图标、空白区或另一窗口）后解除抑制。
    fn update_hover(&mut self, owner: HWND, hovered_key: Option<&str>) {
        if self
            .suppressed
            .as_ref()
            .is_some_and(|(sup_owner, sup_key)| *sup_owner != owner || hovered_key != Some(sup_key.as_str()))
        {
            self.suppressed = None;
        }
    }
}

enum TraySeed {
    Loading(Option<HWND>),
    /// 首屏注册已完成，短暂等待 Explorer 完成布局或用户离开底部交互区。
    PendingCapture { generation: u64, since: Instant },
    Ready,
}

impl TraySeed {
    /// 仅在首轮可采样且已有主托盘固定项时复用身份。全在折叠区时需重读提升后的布局，
    /// 否则一次采样失败就会让后续轮询误判为没有需要跟踪的图标。
    fn reusable_generation(&self, current: u64, capture_live: bool, has_main: bool) -> Option<u64> {
        match self {
            Self::PendingCapture { generation, .. } if *generation == current && capture_live && has_main => Some(current),
            _ => None,
        }
    }
}

/// 顶部栏与收纳浮层都是无边框窗口，使用实际图标矩形确定屏幕锚点。
fn tray_anchor(hwnd: HWND, icon: RECT) -> Option<RECT> {
    let mut bounds = RECT::default();
    unsafe { GetWindowRect(hwnd, &mut bounds).ok()? };
    Some(RECT {
        left: bounds.left + icon.left,
        top: bounds.top + icon.top,
        right: bounds.left + icon.right,
        bottom: bounds.top + icon.bottom,
    })
}

/// 用户正在操作原生菜单时，延后定期采样，避免 Explorer 重新处理托盘显隐。
fn foreground_has_menu() -> bool {
    let mut info = GUITHREADINFO {
        cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    let found = unsafe { GetGUIThreadInfo(0, &mut info).is_ok() };
    found && (info.flags & (GUI_INMENUMODE | GUI_POPUPMENUMODE)).0 != 0
}

/// 非激活浮层（顶部栏菜单/收纳格/状态面板，以及左键单击展开的 Dock 窗口预览）的底层输入钩子共享快照。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct OverlayHookState {
    main_hwnd: isize,
    generation: usize,
    overlay_rects: Vec<RECT>,
    topbar_toggle_rects: Vec<RECT>,
    dock_rects: Vec<RECT>,
    popover_rect: Option<RECT>,
    context_menu_open: bool,
    context_menu_has_hover: bool,
    panel_dragging_slider: bool,
    panel_win_rect: Option<RECT>,
    tray_menu_active: bool,
}

impl OverlayHookState {
    fn has_active_overlay(&self) -> bool {
        self.context_menu_open
            || self.popover_rect.is_some()
            || self.panel_dragging_slider
            || !self.overlay_rects.is_empty()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MouseHookDecision {
    PassThrough,
    DismissOverlay,
    ForwardPanelDragMove,
    ForwardPanelDragUp,
    ConsumePopoverWheel(i16),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeyHookDecision {
    PassThrough,
    ConsumeAndDispatch(u32),
    PassAndDismiss,
}

/// 判断顶部栏命中区域是否为展开/切换浮层或下拉菜单的按钮（点击时交由 TopBar 自身切换逻辑）。
fn is_topbar_overlay_toggle_hit(hit: &Hit) -> bool {
    matches!(
        hit,
        Hit::ProductMenu
            | Hit::AppMenu
            | Hit::MenuFile
            | Hit::MenuWindow
            | Hit::MenuGo
            | Hit::TrayToggle
            | Hit::Ime
            | Hit::Network
            | Hit::Brightness
            | Hit::Volume
            | Hit::Battery
            | Hit::Control
            | Hit::Clock
    )
}

/// 将屏幕坐标 `(x, y)` 打包为 `LPARAM`（支持多屏负坐标）。
#[inline]
fn pack_point_lparam(x: i32, y: i32) -> isize {
    let lx = (x.clamp(i16::MIN as i32, i16::MAX as i32) as i16 as u16) as usize;
    let ly = (y.clamp(i16::MIN as i32, i16::MAX as i32) as i16 as u16) as usize;
    (lx | (ly << 16)) as isize
}

/// 评估底层鼠标事件在非激活浮层开启时的路由决策（纯逻辑，便于单测覆盖全部边界）。
fn eval_mouse_ll(state: &OverlayHookState, msg: u32, pt: POINT, wheel_delta: i16) -> MouseHookDecision {
    if !state.has_active_overlay() {
        return MouseHookDecision::PassThrough;
    }
    // 拖拽亮度/音量滑块期间：非激活窗口的 SetCapture 无法接收窗外事件，通过钩子补传移动与抬起
    if state.panel_dragging_slider {
        match msg {
            WM_MOUSEMOVE => {
                if state.panel_win_rect.is_none_or(|r| !crate::win32::rect_contains(r, pt.x, pt.y)) {
                    return MouseHookDecision::ForwardPanelDragMove;
                }
                return MouseHookDecision::PassThrough;
            }
            WM_LBUTTONUP => return MouseHookDecision::ForwardPanelDragUp,
            WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN => return MouseHookDecision::PassThrough,
            _ => {}
        }
    }
    if msg == WM_MOUSEWHEEL {
        if !state.tray_menu_active
            && state.popover_rect.is_some_and(|r| crate::win32::rect_contains(r, pt.x, pt.y))
        {
            return MouseHookDecision::ConsumePopoverWheel(wheel_delta);
        }
        return MouseHookDecision::PassThrough;
    }
    if matches!(msg, WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN) {
        if state.tray_menu_active {
            return MouseHookDecision::PassThrough;
        }
        if state.overlay_rects.iter().any(|&r| crate::win32::rect_contains(r, pt.x, pt.y)) {
            return MouseHookDecision::PassThrough;
        }
        if state.topbar_toggle_rects.iter().any(|&r| crate::win32::rect_contains(r, pt.x, pt.y)) {
            return MouseHookDecision::PassThrough;
        }
        // 单击展开的窗口预览期间，左键点击 Dock 本体交给 Dock 自己处理（同图标切换关闭或切换其他图标）
        if msg == WM_LBUTTONDOWN
            && state.dock_rects.iter().any(|&r| crate::win32::rect_contains(r, pt.x, pt.y))
        {
            return MouseHookDecision::PassThrough;
        }
        return MouseHookDecision::DismissOverlay;
    }
    MouseHookDecision::PassThrough
}

/// 窗口预览浮窗的定时评估输入与决策（纯逻辑，覆盖悬停触发与左键单击固定展开两类状态）。
#[derive(Clone, Copy, Debug)]
struct PreviewEvalInput {
    overlay_blocking: bool,
    show_hover_preview: bool,
    preview_visible: bool,
    preview_target: Option<(usize, usize)>,
    pinned_by_click: bool,
    hover_target: Option<(usize, usize)>,
    in_preview_rect: bool,
    leave_elapsed_ms: Option<u128>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PreviewEvalAction {
    Keep,
    Close,
    ShowHover(usize, usize),
    StartLeaveTimer,
    ClearLeaveTimer,
}

fn plan_window_preview_eval(input: PreviewEvalInput) -> PreviewEvalAction {
    if input.overlay_blocking {
        return if input.preview_visible {
            PreviewEvalAction::Close
        } else {
            PreviewEvalAction::Keep
        };
    }
    if !input.show_hover_preview {
        // 关闭悬停预览开关时，仅关闭悬停触发的预览，保留左键单击主动展开的预览浮窗
        return if input.preview_visible && !input.pinned_by_click {
            PreviewEvalAction::Close
        } else {
            PreviewEvalAction::Keep
        };
    }
    if let Some((di, hi)) = input.hover_target {
        if input.preview_visible && input.preview_target == Some((di, hi)) {
            return PreviewEvalAction::ClearLeaveTimer;
        }
        return PreviewEvalAction::ShowHover(di, hi);
    }
    if !input.preview_visible || input.pinned_by_click {
        return PreviewEvalAction::ClearLeaveTimer;
    }
    if input.in_preview_rect {
        PreviewEvalAction::ClearLeaveTimer
    } else if input.leave_elapsed_ms.is_some_and(|ms| ms >= 220) {
        PreviewEvalAction::Close
    } else if input.leave_elapsed_ms.is_none() {
        PreviewEvalAction::StartLeaveTimer
    } else {
        PreviewEvalAction::Keep
    }
}

/// 评估底层键盘事件在非激活浮层开启时的路由决策（Esc 关闭、菜单方向/回车导航、Win 键自动收起）。
fn eval_keyboard_ll(state: &OverlayHookState, msg: u32, vk: u32, alt_down: bool) -> KeyHookDecision {
    if !state.has_active_overlay() || state.tray_menu_active {
        return KeyHookDecision::PassThrough;
    }
    if msg != WM_KEYDOWN && msg != WM_SYSKEYDOWN {
        return KeyHookDecision::PassThrough;
    }
    if vk == VK_LWIN.0 as u32 || vk == VK_RWIN.0 as u32 {
        return KeyHookDecision::PassAndDismiss;
    }
    if msg != WM_KEYDOWN || alt_down {
        return KeyHookDecision::PassThrough;
    }
    if vk == VK_ESCAPE.0 as u32 {
        return KeyHookDecision::ConsumeAndDispatch(vk);
    }
    if state.context_menu_open
        && (vk == VK_UP.0 as u32 || vk == VK_DOWN.0 as u32 || vk == VK_RETURN.0 as u32)
    {
        return KeyHookDecision::ConsumeAndDispatch(vk);
    }
    KeyHookDecision::PassThrough
}

#[derive(Default)]
struct OverlayHooks {
    mouse: HHOOK,
    keyboard: HHOOK,
    state: OverlayHookState,
}

thread_local! {
    // 底层钩子在主消息线程安装并回调，使用线程局部存储避免跨线程锁竞争
    static OVERLAY_HOOKS: RefCell<OverlayHooks> = RefCell::new(OverlayHooks::default());
    // 只保存操作序号，鼠标移动和 WinDock 自己合成的托盘输入不改变序号。
    static DISCRETE_INPUT_SEQUENCE: Arc<AtomicUsize> = Arc::new(AtomicUsize::new(0));
}

/// 两类低级钩子均已安装时，取当前线程的离散操作序号。
fn tray_input_sequence() -> Option<usize> {
    OVERLAY_HOOKS.with(|slot| {
        let hooks = slot.try_borrow().ok()?;
        (!hooks.mouse.is_invalid() && !hooks.keyboard.is_invalid())
            .then(|| DISCRETE_INPUT_SEQUENCE.with(|seq| seq.load(Ordering::Relaxed)))
    })
}

/// 消息来自真实用户或远控输入时，只记录点击、滚轮与按键发生这一事实。
fn count_tray_input(message: u32, extra_info: usize) {
    if extra_info != crate::topbar::tray_popup::TRAY_INPUT_EXTRA_INFO
        && matches!(message, WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN
            | WM_MOUSEWHEEL | WM_MOUSEHWHEEL | WM_KEYDOWN | WM_SYSKEYDOWN)
    {
        DISCRETE_INPUT_SEQUENCE.with(|seq| seq.fetch_add(1, Ordering::Relaxed));
    }
}

/// 卸载当前线程安装的非激活浮层输入钩子并清空共享状态。
fn uninstall_overlay_hooks() {
    OVERLAY_HOOKS.with(|slot| {
        if let Ok(mut hooks) = slot.try_borrow_mut() {
            unsafe {
                if !hooks.mouse.is_invalid() {
                    let _ = UnhookWindowsHookEx(hooks.mouse);
                    hooks.mouse = HHOOK::default();
                }
                if !hooks.keyboard.is_invalid() {
                    let _ = UnhookWindowsHookEx(hooks.keyboard);
                    hooks.keyboard = HHOOK::default();
                }
            }
            hooks.state = OverlayHookState::default();
        }
    });
}

unsafe extern "system" fn overlay_mouse_ll_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 && lparam.0 != 0 {
        let info = &*(lparam.0 as *const MSLLHOOKSTRUCT);
        let msg = wparam.0 as u32;
        count_tray_input(msg, info.dwExtraInfo);
        let wheel_delta = crate::win32::hiword(info.mouseData as usize) as i16;
        let picked = OVERLAY_HOOKS.with(|slot| {
            slot.try_borrow().ok().map(|hooks| {
                (
                    hooks.state.main_hwnd,
                    hooks.state.generation,
                    eval_mouse_ll(&hooks.state, msg, info.pt, wheel_delta),
                )
            })
        });
        if let Some((main_hwnd, generation, decision)) = picked {
            if main_hwnd != 0 {
                let target = HWND(main_hwnd as *mut _);
                match decision {
                    MouseHookDecision::PassThrough => {}
                    MouseHookDecision::DismissOverlay => {
                        let _ = PostMessageW(target, WM_APP_OVERLAY_DISMISS, WPARAM(generation), LPARAM(0));
                    }
                    MouseHookDecision::ForwardPanelDragMove => {
                        let lp = pack_point_lparam(info.pt.x, info.pt.y);
                        let _ = PostMessageW(target, WM_APP_PANEL_DRAG_MOVE, WPARAM(generation), LPARAM(lp));
                    }
                    MouseHookDecision::ForwardPanelDragUp => {
                        let lp = pack_point_lparam(info.pt.x, info.pt.y);
                        let _ = PostMessageW(target, WM_APP_PANEL_DRAG_UP, WPARAM(generation), LPARAM(lp));
                    }
                    MouseHookDecision::ConsumePopoverWheel(delta) => {
                        let _ = PostMessageW(target, WM_APP_OVERLAY_WHEEL, WPARAM(generation), LPARAM(delta as isize));
                        return LRESULT(1);
                    }
                }
            }
        }
    }
    CallNextHookEx(None, code, wparam, lparam)
}

unsafe extern "system" fn overlay_keyboard_ll_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 && lparam.0 != 0 {
        let info = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
        let msg = wparam.0 as u32;
        count_tray_input(msg, info.dwExtraInfo);
        let alt_down = (info.flags.0 & LLKHF_ALTDOWN.0) != 0;
        let picked = OVERLAY_HOOKS.with(|slot| {
            slot.try_borrow().ok().map(|hooks| {
                (
                    hooks.state.main_hwnd,
                    hooks.state.generation,
                    eval_keyboard_ll(&hooks.state, msg, info.vkCode, alt_down),
                )
            })
        });
        if let Some((main_hwnd, generation, decision)) = picked {
            if main_hwnd != 0 {
                let target = HWND(main_hwnd as *mut _);
                match decision {
                    KeyHookDecision::PassThrough => {}
                    KeyHookDecision::PassAndDismiss => {
                        let _ = PostMessageW(target, WM_APP_OVERLAY_DISMISS, WPARAM(generation), LPARAM(0));
                    }
                    KeyHookDecision::ConsumeAndDispatch(vk) => {
                        let _ = PostMessageW(target, WM_APP_OVERLAY_KEY, WPARAM(generation), LPARAM(vk as isize));
                        return LRESULT(1);
                    }
                }
            }
        }
    }
    CallNextHookEx(None, code, wparam, lparam)
}

pub struct App {
    pub hwnd: HWND,
    pub mutex: HANDLE,
    pub store: Store,
    pub config: Config,
    pub dock_items: DockItems,
    pub icons: Arc<IconCache>,
    pub icon_worker: Arc<IconWorker>,
    pub tray_icons: Arc<TrayIconCache>,
    pub text_scratch: DibTarget,
    pub tray: Tray,
    pub taskbar: TaskbarController,
    pub heartbeat: Option<Heartbeat>,
    pub guard_handle: Option<HANDLE>,
    pub docks: Vec<Dock>,
    pub topbars: Vec<TopBar>,
    topbar_work_area: WorkAreaWindows,
    pub settings: Option<crate::settings::Settings>,
    pub context_menu: ContextMenu,
    pub status_panel: StatusPanel,
    pub topbar_menu: Option<(usize, Hit)>,
    pub status_panel_bar: Option<(usize, Hit)>,
    pub overlay_generation: usize,
    pub overlay_fg: Option<isize>,
    pub window_preview: WindowPreview,
    pub preview_leave_at: Option<Instant>,
    /// 再次单击图标收起预览后暂存 `(dock_idx, entry_idx)`，鼠标移开前不再由悬停自动重开
    pub preview_suppressed_hover: Option<(usize, usize)>,
    pub snap: MonitorState,
    /// Dock 归并显示同路径窗口，后台恢复时仍优先回到上次使用的实例。
    recent_app_windows: HashMap<String, (isize, u32)>,
    pending_window_restore: Option<PendingWindowRestore>,
    pub dock_visible: bool,
    pub topbar_visible: bool,
    pub dock_revealed: bool,
    pub mouse_in_dock: bool,
    pub edge_since: Option<Instant>,
    pub hide_at: Option<Instant>,
    pub trash_full: bool,
    /// 清空及状态回读期间只允许一个回收站工作线程。
    trash_empty_worker: Option<JoinHandle<bool>>,
    pub last_frame: Instant,
    pub frame_on: bool,
    pub edge_timer_on: bool,
    topbar_timer_on: bool,
    pub slow_ticks: u64,
    pub last_clock: String,
    pub last_ime: String,
    pub tray_raw_items: Vec<TrayItem>,
    tray_snapshot_generation: u64,
    pub last_tray_refresh: Option<Instant>,
    last_tray_details: Option<Instant>,
    tray_details_pending: bool,
    /// 上一次后台采样是否被用户操作/切窗取消（用于缩短退避重抓时间）。
    tray_last_canceled: bool,
    /// 连续被取消次数，用于平滑拉长退避重试间隔。
    tray_cancel_streak: u8,
    /// 托盘提升状态变化后待执行的加速图标刷新标记（提醒本身已由事件驱动，不走此通道）。
    tray_urgent_pending: bool,
    /// 下一次刷新必须按显式抓图执行（事件驱动补抓图标像素，不受鼠标轻抖取消）。
    tray_force_capture: bool,
    /// 最近一次事件驱动强制图标刷新的时间（借用任务栏需要限频）。
    last_forced_tray_refresh: Option<Instant>,
    /// 等待验证的图标更新，按注册项保留原生控件身份和事件时间。
    pending_evaluate: HashMap<String, (Vec<i32>, Instant)>,
    /// 应用进入前台后等待图标稳定再学习常态基线的键（值为标记时刻）。
    pending_learn: HashMap<String, Instant>,
    /// 最近一次提醒状态变化的日志时间（同一原因限流）。
    last_attention_log: Option<Instant>,
    /// 当前进行中的左键点击端到端追踪。
    click_trace: Option<ClickTrace>,
    /// 最近一次顶栏托盘图标按下的键与时刻（用于快速重复点击去抖）。
    last_tray_click: Option<(String, Instant)>,
    /// 顶栏托盘图标按下/拖拽开始的时刻：抬起事件丢失时据此强制清理。
    topbar_press_at: Option<Instant>,
    /// 是否已向系统注册 Shell Hook 窗口通知。
    shell_hook_registered: bool,
    /// 最近一次已知运行应用可执行文件列表（变更时主动刷新托盘注册缓存）。
    known_running_exes: Vec<String>,
    /// 本会话内因固定到顶部栏而临时提升到主托盘区的原生图标控制器。
    tray_promotions: crate::topbar::tray_registry::TrayPromotionController,
    tray_work: Option<TrayWork>,
    tray_seed: TraySeed,
    tray_gate: TrayTipGate,
    tray_tip: TrayTooltip,
    /// 光标刚移入顶部栏时待 60ms 二次确认离焦的 `(顶部栏句柄, 外部目标窗口句柄列表)`
    topbar_leave_sync: Option<(HWND, Vec<isize>)>,
    pub temp_show_until: Option<Instant>,
    pub display_dirty_at: Option<Instant>,
    pub cursor_monitor: isize,
    // 当前正在后台采样的 (显示器句柄, 最大化窗口句柄)
    pub color_sampling: Option<(isize, isize)>,
    pub color_token: u64,
    pub color_busy: bool,
    /// 上次操作后快速复查的系统毫秒计数，与最后输入时间使用相同时钟。
    last_caption_probe: Option<u32>,
    pub dock_color_token: u64,
    pub dock_color_busy: bool,
    pub last_beat: Instant,
    pub menu_ctx: MenuCtx,
    pub update: updates::UpdateState,
    pub exiting: bool,
}

// ---------- 启动 ----------

pub fn run(open_settings: bool) -> i32 {
    let data = crate::win32::data_dir();
    crate::log::init(&data, "main");
    unsafe {
        let _ = windows::Win32::System::Ole::OleInitialize(None);
    }
    let hinst = crate::win32::hinstance();
    unsafe {
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(main_proc),
            hInstance: hinst,
            lpszClassName: wide_static(CLASS_MAIN),
            ..Default::default()
        };
        let _ = RegisterClassExW(&wc);
        let msg_id = RegisterWindowMessageW(w!("TaskbarCreated"));
        TASKBAR_CREATED.store(msg_id, Ordering::SeqCst);
        let shell_msg = RegisterWindowMessageW(w!("SHELLHOOK"));
        SHELL_HOOK_MSG.store(shell_msg, Ordering::SeqCst);
    }
    let mutex = match acquire_instance() {
        Ok(Instance::Primary(h)) => Some(h),
        Ok(Instance::Secondary(other)) => {
            let _ = forward(other, IPC_SETTINGS);
            return 0;
        }
        Err(e) => {
            crate::log::log(&format!("单实例锁失败: {e}"));
            None
        }
    };
    let hwnd = match unsafe {
        CreateWindowExW(WS_EX_TOOLWINDOW, wide_static(CLASS_MAIN), w!("WinDock"), WS_POPUP, 0, 0, 0, 0, None, None, hinst, None)
    } {
        Ok(h) => h,
        Err(e) => {
            crate::log::log(&format!("主窗口创建失败: {}", crate::win32::error_string(e)));
            return 1;
        }
    };

    let store = Store::open();
    let mut config = store.load_config();
    // 首次或原路径失效时自动搜索已安装的 WinLaunchpad
    let wlp_invalid = !config.general.winlaunchpad_path.is_empty()
        && !std::path::Path::new(&config.general.winlaunchpad_path).is_file();
    if (config.general.winlaunchpad_path.is_empty() && !config.general.winlaunchpad_auto_searched) || wlp_invalid {
        if let Some(found) = items::detect_winlaunchpad() {
            config.general.winlaunchpad_path = found;
            config.general.winlaunchpad_auto_searched = true;
            let _ = store.save_config(&config);
        } else if wlp_invalid {
            config.general.winlaunchpad_path.clear();
            config.general.winlaunchpad_auto_searched = true;
            let _ = store.save_config(&config);
        } else {
            config.general.winlaunchpad_auto_searched = true;
            let _ = store.save_config(&config);
        }
    }
    // 首次升级或首次初始化时默认开启开机自启，之后遵循用户手动开关状态
    if !config.general.startup_initialized {
        if crate::startup::state() == crate::startup::StartupState::Off {
            let _ = crate::startup::set_enabled(true);
        }
        config.general.startup_initialized = true;
        let _ = store.save_config(&config);
    }
    // 托盘首屏不等开始菜单与商店应用枚举。索引就绪前保留磁盘标签，避免将临时名称写回。
    let mut dock_items = if config.topbar.enabled && !config.topbar.pinned_tray_keys.is_empty()
        && monitor::prepare_shortcut_index(hwnd)
    {
        store.read_dock_items()
    } else {
        store.load_dock_items()
    };
    if !store.dock_items_path().exists() {
        dock_items = items::seed_items();
        let _ = store.save_dock_items(&dock_items);
    }
    let mut taskbar = TaskbarController::new(Store::open());
    taskbar.recover_previous(std::process::id());
    crate::topbar::tray_registry::recover_stale_promotions(&store, std::process::id());
    monitor::refresh();
    let icon_worker = IconWorker::start(hwnd, store.icons_dir());
    let app = Box::new(App {
        hwnd,
        mutex: mutex.unwrap_or_default(),
        store,
        config,
        dock_items,
        icons: Arc::new(IconCache::default()),
        icon_worker,
        tray_icons: Arc::new(TrayIconCache::new(hwnd)),
        text_scratch: DibTarget::default(),
        tray: Tray::new(hwnd, hinst),
        taskbar,
        heartbeat: None,
        guard_handle: None,
        docks: Vec::new(),
        topbars: Vec::new(),
        topbar_work_area: WorkAreaWindows::default(),
        settings: None,
        context_menu: ContextMenu::default(),
        status_panel: StatusPanel::default(),
        topbar_menu: None,
        status_panel_bar: None,
        overlay_generation: 0,
        overlay_fg: None,
        window_preview: WindowPreview::default(),
        preview_leave_at: None,
        preview_suppressed_hover: None,
        snap: monitor::snapshot(),
        recent_app_windows: HashMap::new(),
        pending_window_restore: None,
        dock_visible: true,
        topbar_visible: true,
        dock_revealed: false,
        mouse_in_dock: false,
        edge_since: None,
        hide_at: None,
        trash_full: false,
        trash_empty_worker: None,
        last_frame: Instant::now(),
        frame_on: false,
        edge_timer_on: false,
        topbar_timer_on: false,
        slow_ticks: 0,
        last_clock: String::new(),
        last_ime: String::new(),
        tray_raw_items: Vec::new(),
        tray_snapshot_generation: 0,
        last_tray_refresh: None,
        last_tray_details: None,
        tray_details_pending: false,
        tray_last_canceled: false,
        tray_cancel_streak: 0,
        tray_urgent_pending: false,
        tray_force_capture: false,
        last_forced_tray_refresh: None,
        pending_evaluate: HashMap::new(),
        pending_learn: HashMap::new(),
        last_attention_log: None,
        click_trace: None,
        last_tray_click: None,
        topbar_press_at: None,
        shell_hook_registered: false,
        known_running_exes: Vec::new(),
        tray_promotions: crate::topbar::tray_registry::TrayPromotionController::new(std::process::id()),
        tray_work: None,
        tray_seed: TraySeed::Ready,
        tray_gate: TrayTipGate::default(),
        tray_tip: TrayTooltip::default(),
        topbar_leave_sync: None,
        temp_show_until: None,
        display_dirty_at: None,
        cursor_monitor: 0,
        color_sampling: None,
        color_token: 0,
        color_busy: false,
        last_caption_probe: None,
        dock_color_token: 0,
        dock_color_busy: false,
        last_beat: Instant::now(),
        menu_ctx: MenuCtx::None,
        update: updates::UpdateState::new(Instant::now()),
        exiting: false,
    });
    let ptr = Box::into_raw(app);
    APP_PTR.store(ptr as isize, Ordering::SeqCst);
    unsafe {
        let _ = SetWindowLongPtrW(hwnd, GWLP_USERDATA, ptr as isize);
        (*ptr).init();
    }
    if open_settings {
        with_app(hwnd, |app| app.open_settings(None));
    }

    unsafe {
        let mut msg = MSG::default();
        loop {
            // BOOL > 0：取到消息；0：WM_QUIT；-1：出错
            let r = GetMessageW(&mut msg, None, 0, 0);
            if r.0 <= 0 {
                break;
            }
            let _ = TranslateMessage(&msg);
            let _ = DispatchMessageW(&msg);
            (*ptr).beat();
        }
    }
    // 无论通过 WM_CLOSE 还是菜单退出，此处 hwnd 可能已销毁，直接通过 ptr 调用幂等 shutdown
    unsafe {
        (*ptr).shutdown();
    }
    APP_PTR.store(0, Ordering::SeqCst);
    if let Some(mutex) = mutex {
        unsafe {
            let _ = CloseHandle(mutex);
        }
    }
    unsafe {
        drop(Box::from_raw(ptr));
    }
    0
}

impl App {
    fn init(&mut self) {
        self.heartbeat = Heartbeat::create(std::process::id());
        // 与窗口监控、顶部栏和守护进程初始化并行准备首屏图标。
        if self.config.topbar.enabled && tray_mirror::spawn_seed(self.hwnd, self.tray_icons.clone()) {
            self.tray_seed = TraySeed::Loading(None);
        }
        monitor::install(self.hwnd);
        taskbar::install_hook(self.hwnd);
        ime::install(self.hwnd);
        self.shell_hook_registered = unsafe { RegisterShellHookWindow(self.hwnd).as_bool() };
        // 托盘提醒的事件源线程：UIA 属性变更订阅 + 进程外 WinEvent 钩子。
        crate::attention::start(self.hwnd);
        self.apply_attention_config();
        self.snap = monitor::snapshot();
        self.register_hotkeys();
        self.rebuild_bars();
        // 首次启动立刻刷新顶部栏时钟/电量/音量/网络/输入法状态
        self.refresh_status(true);
        self.trash_full = items::recycle_bin_full();
        self.tray.add();
        self.spawn_guard();
        // 安全前置门禁：双栏已创建、守护进程握手后才隐藏任务栏
        self.apply_taskbar_hide();
        self.sync_shelf_items();
        self.refresh_tray();
        self.sync_edge_timer();
        self.sync_topbar_timer();
        unsafe {
            SetTimer(self.hwnd, TIMER_SLOW, 1000, None);
            // 启动 300ms 后进行一次输入法状态复查，确保初始前后台与任务栏 UIA 稳定对齐
            let _ = SetTimer(self.hwnd, TIMER_IME_RECHECK, 300, None);
        }
    }

    fn beat(&mut self) {
        if self.last_beat.elapsed() >= Duration::from_millis(1000) {
            self.last_beat = Instant::now();
            if let Some(h) = &self.heartbeat {
                h.signal();
            }
        }
    }

    fn spawn_guard(&mut self) {
        let mut cmd = std::process::Command::new(crate::win32::exe_path());
        cmd.arg("--guard")
            .arg("--parent-pid")
            .arg(std::process::id().to_string())
            .arg("--hotkey")
            .arg(&self.config.general.emergency_restore_hotkey)
            .creation_flags(CREATE_NO_WINDOW);
        match cmd.spawn() {
            Ok(child) => {
                let pid = child.id();
                let handle = HANDLE(child.into_raw_handle());
                // 等待守护进程握手（窗口出现），最多 3 秒
                let start = Instant::now();
                while start.elapsed() < Duration::from_secs(3) {
                    if unsafe { FindWindowW(w!("WinDockGuard"), None) }
                        .is_ok_and(|hwnd| taskbar::window_pid(hwnd) == pid)
                    {
                        self.guard_handle = Some(handle);
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(30));
                }
                // 旧守护窗口或启动超时都不能作为本次任务栏接管的恢复保障。
                unsafe { let _ = CloseHandle(handle); }
                crate::log::log("守护进程握手超时");
            }
            Err(e) => crate::log::log(&format!("守护进程启动失败: {e}")),
        }
    }

    fn register_hotkeys(&mut self) {
        hotkey::unregister(self.hwnd, HK_DOCK);
        hotkey::unregister(self.hwnd, HK_TOPBAR);
        let g = self.config.general.clone();
        for (id, text) in [(HK_DOCK, &g.toggle_dock_hotkey), (HK_TOPBAR, &g.toggle_topbar_hotkey)] {
            let Some(spec) = hotkey::parse(text) else { continue };
            if hotkey::register(self.hwnd, id, spec) {
                continue;
            }
            // 冲突回退：叠加全部修饰键再试一次
            let all = hotkey::HotkeySpec {
                mods: spec.mods
                    | MOD_CONTROL.0 as u32
                    | MOD_ALT.0 as u32
                    | MOD_SHIFT.0 as u32,
                vk: spec.vk,
            };
            if !hotkey::register(self.hwnd, id, all) {
                crate::log::log(&format!("全局快捷键被占用，已停用: {text}"));
            }
        }
    }

    /// 只接管当前有 WinDock 入口的显示器。智能避让和全屏让位仍保留原有唤出方式。
    fn apply_taskbar_hide(&mut self) {
        if self.exiting || self.taskbar.paused || !self.config.general.hide_taskbar_on_start
            || self.guard_handle.is_none()
        {
            return;
        }
        let mut covered = Vec::new();
        if self.topbar_visible && self.config.topbar.enabled {
            covered.extend(self.topbars.iter().map(|bar| bar.monitor.hmonitor.0 as isize));
        }
        if self.dock_visible && self.config.dock.enabled {
            covered.extend(self.docks.iter().map(|dock| dock.monitor.hmonitor.0 as isize));
        }
        let monitors = all_monitors();
        let all_covered = !monitors.is_empty()
            && monitors.iter().all(|monitor| covered.contains(&(monitor.hmonitor.0 as isize)));
        self.taskbar.sync(&covered, all_covered, self.config.general.taskbar_autohide);
    }

    fn shutdown(&mut self) {
        if self.exiting {
            return;
        }
        self.exiting = true;
        // 先交出任务栏隐藏所有权并取消在途托盘工作：卡住的后台线程此后不得再隐藏任务栏或留下遮罩，
        // 否则会把已经还原的原生任务栏再次藏起来（退出后任务栏不出现）。
        crate::taskbar::mark_exiting();
        if let Some(work) = self.tray_work.take() {
            work.cancel();
        }
        self.hide_tray_covers();
        unsafe {
            let _ = KillTimer(self.hwnd, TIMER_FRAME);
            let _ = KillTimer(self.hwnd, TIMER_SLOW);
            let _ = KillTimer(self.hwnd, TIMER_EDGE);
            let _ = KillTimer(self.hwnd, TIMER_TRAY_FLASH);
            let _ = KillTimer(self.hwnd, TIMER_TRAY_STARTUP);
            let _ = KillTimer(self.hwnd, TIMER_MONITOR_SETTLE);
            let _ = KillTimer(self.hwnd, TIMER_COLOR_RECHECK);
            let _ = KillTimer(self.hwnd, TIMER_TOPBAR_LEAVE_SYNC);
            let _ = KillTimer(self.hwnd, TIMER_TOPBAR_SYNC);
            let _ = KillTimer(self.hwnd, TIMER_IME_RECHECK);
            let _ = KillTimer(self.hwnd, TIMER_WINDOW_RESTORE);
        }
        self.topbar_leave_sync = None;
        self.frame_on = false;
        self.edge_timer_on = false;
        self.topbar_timer_on = false;
        crate::attention::stop();
        uninstall_overlay_hooks();
        self.context_menu.destroy();
        self.status_panel.destroy();
        self.window_preview.destroy();
        self.update.close_prompt();
        if let Some(s) = self.settings.as_mut() {
            s.destroy();
        }
        self.settings = None;
        for bar in &mut self.topbars {
            if let Some(p) = bar.popover.as_mut() {
                Self::silence(p.hwnd);
            }
            Self::silence(bar.hwnd);
            bar.destroy();
        }
        self.topbars.clear();
        for dock in &mut self.docks {
            Self::silence(dock.hwnd_overlay);
            Self::silence(dock.hwnd_trigger);
            dock.destroy();
        }
        self.docks.clear();
        self.tray.remove();
        // 撤销 AppBar → 还原临时提升托盘 → 恢复任务栏 → 清除恢复记录
        self.tray_promotions.restore_all(&self.store);
        self.taskbar.restore_all();
        self.topbar_work_area.restore();
        if self.shell_hook_registered {
            unsafe {
                let _ = DeregisterShellHookWindow(self.hwnd);
            }
            self.shell_hook_registered = false;
        }
        taskbar::uninstall_hook();
        ime::uninstall();
        monitor::uninstall();
        hotkey::unregister(self.hwnd, HK_DOCK);
        hotkey::unregister(self.hwnd, HK_TOPBAR);
        if let Some(h) = self.guard_handle.take() {
            unsafe {
                let _ = CloseHandle(h);
            }
        }
        let _ = self.store.save_config(&self.config);
        let _ = self.store.save_dock_items(&self.dock_items);
    }

    fn silence(hwnd: HWND) {
        unsafe {
            let _ = SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        }
    }

    pub fn quit(&mut self) {
        // 先执行幂等清理（撤销 AppBar、恢复任务栏、保存配置），再销毁主窗口触发 PostQuitMessage
        self.shutdown();
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }

    /// 构造重启协调子进程的命令行参数（等待当前主进程与守护进程退出后再拉起新实例）。
    fn restart_wait_args(pid: u32, guard_pid: u32) -> Vec<String> {
        let mut args = vec![
            "--restart-wait".to_string(),
            "--parent-pid".to_string(),
            pid.to_string(),
        ];
        if guard_pid != 0 {
            args.push("--guard-pid".to_string());
            args.push(guard_pid.to_string());
        }
        args
    }

    /// 重启 WinDock：先拉起等待子进程再正常退出清理，确保新实例接管前已释放单实例锁与恢复任务栏。
    pub fn restart(&mut self) {
        if self.exiting {
            return;
        }
        let exe = crate::win32::exe_path();
        let pid = std::process::id();
        let guard_pid = self
            .guard_handle
            .map(|h| unsafe { windows::Win32::System::Threading::GetProcessId(h) })
            .unwrap_or(0);
        let mut cmd = std::process::Command::new(&exe);
        cmd.args(Self::restart_wait_args(pid, guard_pid));
        if let Some(dir) = exe.parent() {
            cmd.current_dir(dir);
        }
        cmd.creation_flags(CREATE_NO_WINDOW);
        match cmd.spawn() {
            Ok(_) => {
                crate::log::log("用户触发重启 WinDock");
                self.quit();
            }
            Err(e) => {
                crate::log::log(&format!("重启 WinDock 启动新实例失败: {e}"));
                self.notify_tray("重启 WinDock 失败，请手动重新打开。");
            }
        }
    }

    // ---------- 双栏创建/重建 ----------

    /// 顶部栏显示器集合。
    fn topbar_monitors(&self) -> Vec<MonitorInfo> {
        let all = all_monitors();
        let Some(first) = all.first().copied() else { return Vec::new() };
        let primary = all.iter().find(|m| m.primary).copied().unwrap_or(first);
        if self.config.topbar.display_mode == "all" { all } else { vec![primary] }
    }

    fn dock_monitors(&self) -> Vec<MonitorInfo> {
        let all = all_monitors();
        let Some(first) = all.first().copied() else { return Vec::new() };
        match self.config.dock.display_mode.as_str() {
            "all" => all,
            "cursor" => vec![monitor_at_cursor().unwrap_or(
                all.iter().find(|m| m.primary).copied().unwrap_or(first),
            )],
            _ => vec![all.iter().find(|m| m.primary).copied().unwrap_or(first)],
        }
    }

    fn rebuild_bars(&mut self) {
        self.clear_topbar_leave_sync(None);
        self.close_popover_immediate();
        self.clear_tray_context();
        self.tray_gate.clear_suppressed();
        self.tray_tip.clear(self.hwnd);
        self.close_context_menu_immediate();
        self.close_panel_immediate();
        self.close_window_preview();
        for bar in &mut self.topbars {
            if let Some(p) = bar.popover.as_mut() {
                Self::silence(p.hwnd);
            }
            Self::silence(bar.hwnd);
            bar.destroy();
        }
        self.topbars.clear();
        for dock in &mut self.docks {
            Self::silence(dock.hwnd_overlay);
            Self::silence(dock.hwnd_trigger);
            dock.destroy();
        }
        self.docks.clear();

        if self.config.topbar.enabled {
            let mons = self.topbar_monitors();
            let label = self.active_app_label();
            for m in mons {
                if let Ok(mut bar) = TopBar::new(app_ptr(), m, &self.config.topbar, &self.config.appearance) {
                    bar.pinned = self.config.topbar.pinned_tray_keys.clone();
                    bar.active_app = label.clone();
                    bar.dark_text = bar.desktop_dark_text;
                    bar.wanted_visible = self.topbar_visible;
                    // 热插拔和启动时也先确认这一屏是否有全屏应用，避免先显示一帧顶栏。
                    bar.layout(&self.config.topbar);
                    bar.sync_yield(&self.snap, &self.config);
                    self.topbars.push(bar);
                }
            }
        }

        if self.config.dock.enabled {
            let mons = self.dock_monitors();
            self.cursor_monitor = mons.first().map(|m| m.hmonitor.0 as isize).unwrap_or(0);
            for m in mons {
                if let Ok(mut dock) = Dock::new(app_ptr(), m, &self.config.dock, &self.config.appearance) {
                    dock.register_drop();
                    self.docks.push(dock);
                }
            }
            self.refresh_entries();
        }
        self.sync_shelf_items();
        self.on_state_changed();
        self.apply_taskbar_hide();
        self.sync_edge_timer();
        self.sync_topbar_timer();
        self.ensure_frame();
    }

    // ---------- Dock 条目 ----------

    pub fn refresh_entries(&mut self) {
        if self.docks.is_empty() {
            return;
        }
        if let Some(window) = self.snap.windows.iter().find(|window| window.hwnd.0 as isize == self.snap.foreground) {
            self.recent_app_windows.insert(window.exe.clone(), (self.snap.foreground, window.pid));
        }
        let cfg = &self.config.dock;
        let apps = monitor::running_apps();
        let mut list = items::build_entries(&self.dock_items, &apps, cfg.show_running_apps);
        if !cfg.show_folders {
            list.right.retain(|f| !matches!(f.kind, FuncKind::Folder(_)));
        }
        // 已设置 WinLaunchpad 且未自定义固定项时，启动台居最左，文件管理器紧随其后。
        if !self.config.general.winlaunchpad_path.is_empty()
            && !self.dock_items.items.iter().any(|i| i.kind == "winlaunchpad")
        {
            list.apps.insert(
                0,
                items::Entry {
                    id: "special:launchpad".into(),
                    pinned: None,
                    running_exe: None,
                    label: "启动台".into(),
                    icon_key: items::launchpad_icon_key().into(),
                    windows: Vec::new(),
                },
            );
            if let Some(exp_pos) = list.apps.iter().skip(1).position(|e| {
                e.running_exe
                    .as_deref()
                    .is_some_and(|p| p.ends_with("\\explorer.exe"))
                    || e.icon_key.to_lowercase().contains("explorer.exe")
                    || e.label == crate::win32::FILE_MANAGER_NAME
            }) {
                let real_pos = exp_pos + 1;
                // 仅在文件管理器未固定时自动紧随启动台，避免覆盖用户自定义的固定排序
                if real_pos != 1 && list.apps[real_pos].pinned.is_none() {
                    let exp = list.apps.remove(real_pos);
                    list.apps.insert(1, exp);
                }
            }
        }
        // 在用户自定义文件夹之后追加内置功能区（回收站与最右侧的 WinDock 设置）。
        Self::append_builtin_right_entries(&mut list.right, cfg.show_trash);
        let appearance = &self.config.appearance;
        let mut changed = false;
        for dock in &mut self.docks {
            if entries_equal(&dock.entries, &list) {
                continue;
            }
            let structural = !entries_same_structure(&dock.entries, &list);
            dock.set_entries(list.clone());
            if structural {
                dock.relayout(cfg, appearance);
            }
            changed = true;
        }
        if changed {
            if self.window_preview.visible {
                self.sync_open_window_preview();
            }
            self.ensure_frame();
        }
    }

    /// 追加 Dock 右侧内置功能条目，并将 WinDock 设置固定在最右侧。
    fn append_builtin_right_entries(right: &mut Vec<items::FuncEntry>, show_trash: bool) {
        if show_trash {
            right.push(items::FuncEntry {
                kind: FuncKind::Trash,
                label: "回收站".into(),
                icon_key: items::trash_icon_key().into(),
            });
        }
        // 使用明确的产品名称，避免在 Dock Tooltip 中与 Windows 系统“设置”混淆。
        right.push(items::FuncEntry {
            kind: FuncKind::Settings,
            label: "WinDock 设置".into(),
            icon_key: items::settings_icon_key().into(),
        });
    }

    fn pinned_item(&self, sorted_index: usize) -> Option<DockItem> {
        self.dock_items.sorted().get(sorted_index).map(|i| (*i).clone())
    }

    // ---------- 状态变化 ----------

    fn active_app_label(&self) -> String {
        if !self.snap.foreground_name.is_empty() {
            return self.snap.foreground_name.clone();
        }
        let fg = HWND(self.snap.foreground as *mut _);
        if fg.0.is_null() || self.snap.foreground_exe.is_empty() || is_desktop_class(&class_name(fg)) {
            return "桌面".into();
        }
        monitor::app_display_name(&self.snap.foreground_exe, Some(&self.snap.foreground_title))
    }

    /// 判断当前是否有顶部栏菜单、状态面板、收纳浮层或托盘提示遮盖顶部采样区。
    fn has_topbar_overlay(&self) -> bool {
        self.context_menu.visible
            || self.status_panel.visible
            || self.tray_gate.has_active_menu()
            || self.tray_tip.is_visible()
            || self.topbars.iter().any(|b| b.popover.as_ref().is_some_and(|p| p.visible))
    }

    /// 计算指定显示器顶部栏应保持或进入融合取色的目标最大化窗口句柄。
    fn bar_fusion_target(snap: &MonitorState, hmon: isize, cfg: &crate::config::TopbarCfg) -> Option<isize> {
        if !cfg.adaptive_maximized_color || snap.fullscreen {
            return None;
        }
        snap.maximized_on(hmon)
            .filter(|w| !color_sync::is_excluded(&w.exe, &cfg.adaptive_color_exclude))
            .map(|w| w.hwnd)
    }

    /// 与显隐状态共用全屏、远控和手动开关判定，隐藏时及时归还工作区。
    fn sync_dock_work_area(&mut self, recheck: bool) {
        for i in 0..self.docks.len() {
            let visible = self.dock_state(i).0;
            self.docks[i].sync_work_area(visible, recheck);
        }
    }

    fn on_state_changed(&mut self) {
        self.sync_dock_work_area(false);
        let label = self.active_app_label();
        let fullscreen = self.snap.fullscreen;
        // 仅远控会话前台时收起残留浮层，其他屏幕的菜单仍可正常操作。
        let remote_active = self.snap.covering_apps.iter().any(|cover| {
            cover.hwnd == self.snap.foreground
                && self.snap.remote_on(cover.monitor, &self.config.dock.remote_apps)
        });
        if fullscreen || remote_active {
            self.close_popover_immediate();
            self.close_context_menu_immediate();
            self.close_panel_immediate();
            self.close_window_preview();
        }
        let cfg = &self.config.topbar;
        let fg = self.live_external_foreground();
        let cur_ime = if cfg.has_status("ime") {
            status::ime_label(fg)
        } else {
            String::new()
        };
        let need_tip = cfg.has_status("ime")
            && (cur_ime != self.last_ime || self.topbars.iter().any(|b| b.status.ime_tip.is_empty()));
        let cur_ime_tip = if need_tip { Some(status::ime_tooltip(fg)) } else { None };
        let net_ok = status::network_connected();
        let mut released = false;
        for bar in &mut self.topbars {
            bar.active_app = label.clone();
            bar.status.ime = cur_ime.clone();
            if let Some(tip) = &cur_ime_tip {
                bar.status.ime_tip = tip.clone();
            } else if !cfg.has_status("ime") {
                bar.status.ime_tip.clear();
            }
            bar.status.network = net_ok;
            // 远控时同步释放该屏工作区，退出后按用户原来的显隐设置恢复。
            let reserved = bar.appbar;
            bar.sync_yield(&self.snap, &self.config);
            released |= reserved && bar.released_top.is_some();
            bar.layout(&self.config.topbar);
            invalidate(bar.hwnd);
        }
        // 会话初次按视频尺寸居中时，先让被本机顶栏盖住的标题栏露出来。
        crate::topbar::work_area::reveal_remote_title(&mut self.topbars, &self.snap, &self.config.dock.remote_apps);
        // 立即校正未随工作区扩展的会话；Explorer 延后重排时仍由低频校对兜底。
        if released {
            self.topbar_work_area.sync(&self.topbars, &self.snap.windows);
        }
        self.last_ime = cur_ime;
        self.sync_edge_timer();

        // 最大化窗口自动取色融合（按显示器独立跟踪最上层可见最大化窗口，点击顶部栏或切出浮窗不失真）
        let cfg = &self.config.topbar;
        let mut need_sample = false;
        let mut any_glass_changed = false;
        let mut invalidate_sampling = false;
        for bar in &mut self.topbars {
            let hmon = bar.monitor.hmonitor.0 as isize;
            if let Some(target_hwnd) = Self::bar_fusion_target(&self.snap, hmon, cfg) {
                if bar.fused_hwnd != target_hwnd || bar.mode != crate::topbar::ColorMode::Fused {
                    bar.fused_hwnd = target_hwnd;
                    bar.color_dirty = true;
                }
                if bar.color_dirty {
                    need_sample = true;
                }
            } else {
                let had_fused = bar.fused_hwnd != 0 || bar.mode == crate::topbar::ColorMode::Fused;
                bar.fused_hwnd = 0;
                bar.color_dirty = false;
                if self.color_sampling.is_some_and(|(m, _)| m == hmon) {
                    self.color_sampling = None;
                    invalidate_sampling = true;
                }
                let base_rgb = bar.desktop_base;
                let desktop_dark = bar.desktop_dark_text;
                bar.set_fused_target(None, base_rgb, true);
                bar.dark_text = desktop_dark;
                invalidate(bar.hwnd);
                if had_fused {
                    any_glass_changed = true;
                }
            }
        }
        if invalidate_sampling {
            self.color_token += 1;
        }
        // 先更新各屏目标，再决定是否需要监听同一窗口内的颜色变化。
        self.sync_topbar_timer();
        let any_fused = self.topbars.iter().any(|b| b.fused_hwnd != 0);
        if !any_fused {
            unsafe {
                let _ = KillTimer(self.hwnd, TIMER_COLOR_RECHECK);
            }
        } else if need_sample {
            if !self.has_topbar_overlay() {
                self.sample_topbar(CaptionSample::Initial);
            }
            // 延迟 280ms 复查一次标题栏颜色，避免 Win+D 还原动画期间首次采样采到壁纸
            unsafe {
                let _ = SetTimer(self.hwnd, TIMER_COLOR_RECHECK, 280, None);
            }
        }
        if any_glass_changed {
            self.ensure_frame();
        }
        if !self.docks.is_empty() {
            // 同步所有屏幕的触发窗，再统一调度需要推进的显隐动画。
            let mut visibility_changed = false;
            for i in 0..self.docks.len() {
                // 已下沉的 Dock 进入远控时显示目标不变，仍须立即撤掉拦截鼠标的触发窗。
                let (want, revealable) = self.dock_state(i);
                self.docks[i].update_trigger(revealable && !want);
                visibility_changed |= self.docks[i].want_visible != want;
            }
            if visibility_changed {
                self.ensure_frame();
            }
            self.sync_dock_backdrops();
        }
    }

    /// 协调 Dock 背后配色与液态玻璃条带采样：优先跟随背后窗口色，其次 Windows 系统主题，最后降级壁纸。
    fn sync_dock_backdrops(&mut self) {
        let appearance = self.config.appearance.clone();
        let is_liquid = appearance.dock_material == "liquid_glass";
        if (appearance.theme != "system" && !is_liquid) || self.snap.fullscreen {
            self.dock_color_token += 1;
            let mut dirty = false;
            for d in &mut self.docks {
                d.apply_backdrop_color(None, &appearance, true);
                if !is_liquid {
                    d.apply_glass_strip(None, &appearance);
                }
                dirty |= d.dirty;
            }
            if dirty {
                self.ensure_frame();
            }
            return;
        }
        for d in &mut self.docks {
            d.backdrop_dirty = true;
            if is_liquid {
                d.glass_dirty = true;
            }
        }
        self.spawn_dock_backdrop_sample();
    }

    /// 为下一个已显示且待更新背后配色/液态玻璃背景的 Dock 异步拉起采样线程（隐藏中将直接在显出首帧零遮挡采样）。
    fn spawn_dock_backdrop_sample(&mut self) {
        let is_liquid = self.config.appearance.dock_material == "liquid_glass";
        if (self.config.appearance.theme != "system" && !is_liquid)
            || self.snap.fullscreen
            || self.dock_color_busy
        {
            return;
        }
        let target = self
            .docks
            .iter()
            // 弹跳、悬停和显隐动画会改变采样范围，保留已有玻璃，待稳定后再更新。
            .find(|d| {
                (d.backdrop_dirty || (is_liquid && d.glass_dirty)) && d.window_visible && d.want_visible
                    && (!is_liquid || d.glass_above_y_hint().is_some())
            })
            .map(|d| {
                (
                    d.monitor.hmonitor.0 as isize,
                    d.glass_zone_rect(),
                    d.capsule_screen_rect(),
                    d.win_rect,
                    d.monitor.rect,
                    d.glass_above_y_hint(),
                    d.glass_flank_x_bounds(),
                )
            });
        let Some((hmon, zone_rect, cap_screen, win_rect, mon_rect, above_y_hint, flank_bounds)) = target else {
            return;
        };
        let source = color_sync::DockBackdrop::for_mode(&self.config.dock.hide_mode, true);
        self.dock_color_busy = true;
        self.dock_color_token += 1;
        let token = self.dock_color_token;
        let main = self.hwnd.0 as isize;
        let spawned = std::thread::Builder::new()
            .name("dock-color".into())
            .spawn(move || {
                let (rgb, glass) = color_sync::sample_dock_backdrop_bundle(
                    zone_rect,
                    cap_screen,
                    win_rect,
                    mon_rect,
                    source,
                    is_liquid,
                    above_y_hint,
                    flank_bounds,
                );
                let payload = Box::new((token, hmon, rgb, glass));
                unsafe {
                    let _ = PostMessageW(
                        HWND(main as *mut _),
                        WM_APP_DOCK_COLOR,
                        WPARAM(0),
                        LPARAM(Box::into_raw(payload) as isize),
                    );
                }
            });
        if spawned.is_err() {
            self.dock_color_busy = false;
        }
    }

    fn on_dock_color(&mut self, lparam: isize) {
        self.dock_color_busy = false;
        let (token, hmon, rgb, glass) =
            *unsafe { Box::from_raw(lparam as *mut (u64, isize, Option<Rgb>, Option<color_sync::DockGlassStrip>)) };
        let is_liquid = self.config.appearance.dock_material == "liquid_glass";
        if token != self.dock_color_token {
            // 主题刷新时正在采样的旧任务已结束，继续处理仍待更新的显示器。
            self.spawn_dock_backdrop_sample();
            return;
        }
        if self.config.appearance.theme != "system" && !is_liquid {
            return;
        }
        let appearance = self.config.appearance.clone();
        let instant = self.config.topbar.color_transition_ms == 0 || appearance.reduce_motion;
        // 每个采样任务只属于一块显示器，直接移交条带，避免复制两层像素和外围样本。
        if let Some(d) = self.docks.iter_mut().find(|d| d.monitor.hmonitor.0 as isize == hmon) {
            d.apply_visible_backdrop(rgb, glass, &appearance, instant);
            if d.dirty {
                self.ensure_frame();
            }
        }
        self.spawn_dock_backdrop_sample();
    }

    /// 浮窗/菜单关闭后若仍无其它遮罩且存在待取色顶部栏，立即补采一次颜色。
    fn flush_pending_color_samples(&mut self) {
        if !self.has_topbar_overlay()
            && self.topbars.iter().any(|b| b.fused_hwnd != 0 && b.color_dirty)
        {
            self.sample_topbar(CaptionSample::Recheck);
        }
    }

    /// 无遮罩时将已进入融合态的顶部栏标记为待复查并触发新一轮采样。
    fn schedule_fused_color_recheck(&mut self) {
        if !self.config.topbar.adaptive_maximized_color || self.snap.fullscreen {
            return;
        }
        let mut any = false;
        for bar in &mut self.topbars {
            if bar.fused_hwnd != 0 {
                bar.color_dirty = true;
                any = true;
            }
        }
        if any && !self.has_topbar_overlay() {
            self.sample_topbar(CaptionSample::Recheck);
        }
    }

    /// 同一窗口内开关图片可能没有任何窗口事件；仅复查可见的前台融合栏，不抢占正常取色。
    fn recheck_caption_after_input(&mut self) {
        if self.exiting || self.color_busy || self.has_topbar_overlay()
            || !self.topbars.iter().any(|bar| bar.tracks_foreground(self.snap.foreground))
        {
            return;
        }
        let Some(input) = crate::topbar::tray_popup::last_input_tick() else { return };
        let now = unsafe { windows::Win32::System::SystemInformation::GetTickCount() };
        if caption_probe_due(now, input, self.last_caption_probe) {
            self.last_caption_probe = Some(now);
            self.sample_topbar(CaptionSample::AfterInput);
        }
    }

    /// 依次为待取色的顶栏启动后台采样；目标变更时递增代次以废止旧结果。
    fn sample_topbar(&mut self, kind: CaptionSample) {
        if !self.config.topbar.adaptive_maximized_color || self.snap.fullscreen {
            return;
        }
        let next = self
            .topbars
            .iter()
            .find(|b| match kind {
                CaptionSample::AfterInput => b.tracks_foreground(self.snap.foreground),
                _ => b.fused_hwnd != 0 && b.color_dirty,
            })
            .map(|b| (b.monitor.hmonitor.0 as isize, b.fused_hwnd, b.monitor.rect, b.height));
        let Some((hmon, target, mon_rect, bar_h)) = next else {
            self.color_sampling = None;
            return;
        };
        if self.color_busy {
            // 若目标窗口在采样中途发生变化，立即推进 token 使旧线程返回结果自然作废
            if self.color_sampling != Some((hmon, target)) {
                self.color_token += 1;
            }
            return;
        }
        self.color_busy = true;
        self.color_sampling = Some((hmon, target));
        self.color_token += 1;
        let token = self.color_token;
        let main = self.hwnd.0 as isize;
        let spawned = std::thread::Builder::new()
            .name("caption-color".into())
            .spawn(move || {
                if kind == CaptionSample::Initial {
                    std::thread::sleep(Duration::from_millis(60));
                }
                let hwnd = HWND(target as *mut _);
                // 快速复查遇遮挡就保留原色，避免频繁跨进程 PrintWindow 或切到系统兜底色。
                let rgb = if kind == CaptionSample::AfterInput {
                    color_sync::sample_below_topbar_for_window(hwnd, mon_rect, bar_h)
                } else {
                    Some(color_sync::caption_color(hwnd, Some(mon_rect), bar_h))
                };
                let payload = Box::into_raw(Box::new(CaptionResult { token, hmon, target, kind, rgb }));
                unsafe {
                    // 退出期间主窗口可能已经销毁，投递失败时仍由采样线程释放结果。
                    if PostMessageW(HWND(main as *mut _), WM_APP_COLOR, WPARAM(0), LPARAM(payload as isize)).is_err() {
                        drop(Box::from_raw(payload));
                    }
                }
            });
        if spawned.is_err() {
            self.color_busy = false;
            self.color_sampling = None;
        }
    }

    fn on_color(&mut self, lparam: isize) {
        self.color_busy = false;
        self.color_sampling = None;
        let CaptionResult { token, hmon, target, kind, rgb } =
            *unsafe { Box::from_raw(lparam as *mut CaptionResult) };
        // 后台取色期间可能切换了前台窗口或打开菜单，快速复查不能覆盖新状态。
        if token != self.color_token || (kind == CaptionSample::AfterInput
            && (target != self.snap.foreground || self.has_topbar_overlay()))
        {
            if !self.has_topbar_overlay() {
                self.sample_topbar(CaptionSample::Recheck);
            }
            return;
        }
        let instant = self.config.topbar.color_transition_ms == 0 || self.config.appearance.reduce_motion;
        let mut applied = false;
        for bar in &mut self.topbars {
            if bar.monitor.hmonitor.0 as isize == hmon && bar.fused_hwnd == target && target != 0 {
                // 快速复查不能清除并发到达的常规取色请求。
                if kind != CaptionSample::AfterInput {
                    bar.color_dirty = false;
                }
                if let Some(rgb) = rgb {
                    applied |= bar.set_fused_target(Some(rgb), bar.desktop_base, instant);
                }
            }
        }
        if applied {
            self.ensure_frame();
        }
        if !self.has_topbar_overlay() {
            self.sample_topbar(CaptionSample::Recheck);
        }
    }

    fn refresh_status(&mut self, full: bool) {
        let cfg = &self.config.topbar;
        let fg = self.live_external_foreground();
        {
            let base = status::snapshot(
                &cfg.clock_format,
                fg,
                cfg.has_status("ime"),
                cfg.has_status("network"),
                full && cfg.has_status("volume"),
                cfg.has_status("battery"),
            );
            let new_clock = base.clock.clone();
            let new_ime = base.ime.clone();
            for bar in &mut self.topbars {
                let mut st = base.clone();
                if !full {
                    st.volume = bar.status.volume;
                    st.battery = bar.status.battery;
                }
                bar.status = st;
                bar.layout(&self.config.topbar);
                invalidate(bar.hwnd);
            }
            self.last_clock = new_clock;
            self.last_ime = new_ime;
        }
    }

    // ---------- 任务栏 ----------

    fn toggle_taskbar(&mut self) {
        if self.taskbar.active() {
            let show = !self.taskbar.temporary_show();
            self.taskbar.set_temporary_show(show);
            self.apply_taskbar_hide();
            self.temp_show_until = None;
            if show {
                self.refresh_tray();
            }
        } else {
            self.taskbar.paused = false;
            self.apply_taskbar_hide();
        }
    }

    pub fn toggle_startup(&mut self) {
        match crate::startup::state() {
            crate::startup::StartupState::Enabled | crate::startup::StartupState::DisabledBySystem => {
                if let Err(e) = crate::startup::set_enabled(false) {
                    crate::log::log(&format!("关闭开机启动失败: {e}"));
                }
            }
            crate::startup::StartupState::Off => {
                if let Err(e) = crate::startup::set_enabled(true) {
                    crate::log::log(&format!("开启开机启动失败: {e}"));
                }
            }
        }
    }

    // ---------- 托盘镜像 ----------

    /// 收集需要在原生任务栏遮罩截屏时排除、且显示期间始终保持在遮罩上方的底部浮窗句柄。
    fn tray_cover_context(&self) -> CoverContext {
        let mut keep_above = Vec::with_capacity(self.docks.len() * 2 + 3);
        for d in &self.docks {
            if !d.hwnd_overlay.0.is_null() {
                keep_above.push(d.hwnd_overlay.0 as isize);
            }
            if !d.hwnd_trigger.0.is_null() {
                keep_above.push(d.hwnd_trigger.0 as isize);
            }
        }
        if !self.window_preview.hwnd.0.is_null() {
            keep_above.push(self.window_preview.hwnd.0 as isize);
        }
        if !self.context_menu.hwnd.0.is_null() {
            keep_above.push(self.context_menu.hwnd.0 as isize);
        }
        if !self.status_panel.hwnd.0.is_null() {
            keep_above.push(self.status_panel.hwnd.0 as isize);
        }
        CoverContext {
            main_hwnd: self.hwnd.0 as isize,
            keep_above,
        }
    }

    /// 托盘遮罩线程发现自身升到 Dock / 预览窗前方时，由主线程按精确层级立即把底部浮窗置顶。
    fn raise_dock_above_tray_cover(&self) {
        unsafe {
            let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
            for d in &self.docks {
                if d.window_visible && !d.hwnd_overlay.0.is_null() {
                    let _ = SetWindowPos(d.hwnd_overlay, HWND_TOPMOST, 0, 0, 0, 0, flags);
                }
                if d.trigger_visible && !d.hwnd_trigger.0.is_null() {
                    let _ = SetWindowPos(d.hwnd_trigger, HWND_TOPMOST, 0, 0, 0, 0, flags);
                }
            }
            if self.window_preview.visible && !self.window_preview.hwnd.0.is_null() {
                let _ = SetWindowPos(self.window_preview.hwnd, HWND_TOPMOST, 0, 0, 0, 0, flags);
            }
            if self.context_menu.visible && !self.context_menu.hwnd.0.is_null() {
                let _ = SetWindowPos(self.context_menu.hwnd, HWND_TOPMOST, 0, 0, 0, 0, flags);
            }
            if self.status_panel.visible && !self.status_panel.hwnd.0.is_null() {
                let _ = SetWindowPos(self.status_panel.hwnd, HWND_TOPMOST, 0, 0, 0, 0, flags);
            }
        }
    }

    /// 立即取消进行中的非溢出后台托盘采样，让遮罩与原生任务栏毫秒级退出。
    fn cancel_background_tray_refresh(&self) {
        if let Some(TrayWork::Refresh { cancel, reading_overflow: false, .. }) = &self.tray_work {
            cancel.cancel();
        }
    }

    /// 筛选出已固定在顶部栏、位于原生溢出区、尚停留在静态注册快照且未超重试上限的托盘键。
    #[cfg(test)]
    fn collect_uncaptured_pinned_overflow_keys(
        pinned_keys: &[String],
        items: &[TrayItem],
        attempts: &HashMap<String, u8>,
        is_live: impl Fn(&str) -> bool,
    ) -> Vec<String> {
        pinned_keys
            .iter()
            .filter(|key| {
                attempts.get(*key).copied().unwrap_or(0) < MAX_OVERFLOW_LIVE_ATTEMPTS
                    && items.iter().any(|item| {
                        item.key == **key
                            && item.overflow
                            && item.uia_key.as_deref().is_some_and(|uk| !is_live(uk))
                    })
            })
            .cloned()
            .collect()
    }

    /// 根据本轮溢出区抓图结果结算自动补采计数：被取消不消耗次数，稳定抓图后立即收敛。
    #[cfg(test)]
    fn settle_overflow_live_attempts(
        attempts: &mut HashMap<String, u8>,
        pending_keys: &[String],
        canceled: bool,
        overflow_captured: bool,
        is_live: impl Fn(&str) -> bool,
    ) {
        for key in pending_keys {
            if is_live(key) {
                attempts.remove(key);
            } else if canceled {
                continue;
            } else if overflow_captured {
                attempts.insert(key.clone(), MAX_OVERFLOW_LIVE_ATTEMPTS);
            } else {
                let count = attempts.entry(key.clone()).or_insert(0);
                *count = (*count).saturating_add(1).min(MAX_OVERFLOW_LIVE_ATTEMPTS);
            }
        }
    }

    /// 判断当前是否处于 Dock 活跃交互或屏幕底部任务栏热区，避免此时触发后台托盘遮罩采样。
    fn dock_busy_for_tray_reveal(&self) -> bool {
        if self.mouse_in_dock || self.edge_since.is_some() || self.window_preview.visible {
            return true;
        }
        if self.frame_on && self.docks.iter().any(Dock::animating) {
            return true;
        }
        if self.docks.iter().enumerate().any(|(index, d)| {
            // 智能模式下常驻且静止的 Dock 可以与采样共存。只等待临时唤出的 Dock 收起。
            let temporarily_revealed = self.dock_state(index).1 && (d.window_visible || d.want_visible);
            d.mouse_in
                || d.hover.is_some()
                || d.drag.is_some()
                || d.drop_settle
                || d.bounce.is_some()
                || temporarily_revealed
        }) {
            return true;
        }
        let pt = cursor_pos();
        if self.docks.iter().any(|d| cursor_in_bottom_taskbar_zone(pt, d.monitor)) {
            return true;
        }
        if let Some(primary) = crate::win32::primary_monitor() {
            if cursor_in_bottom_taskbar_zone(pt, primary) {
                return true;
            }
        }
        false
    }

    /// 主动发起一次包含原生溢出区实时抓图的托盘刷新，仅用于设置页手动刷新按钮。
    pub fn refresh_tray_with_overflow(&mut self) {
        self.tray_details_pending = true;
        self.cancel_background_tray_refresh();
        self.refresh_tray();
    }

    /// 事件驱动的强制图标刷新：图标刚被应用更新或用户刚点击过图标时补抓一次像素。
    ///
    /// 只绕过刷新间隔、输入空闲与冷却等节流门禁；仍在抓图进行中、全屏或原生菜单
    /// 打开时放弃，避免重复抓图、偷显任务栏与打断菜单。
    /// 保留最小间隔，合并短时间内连续到来的图标更新事件。
    fn force_tray_icon_refresh(&mut self) {
        let now = Instant::now();
        if self
            .last_forced_tray_refresh
            .is_some_and(|last| now.saturating_duration_since(last) < TRAY_FORCED_REFRESH_MIN_INTERVAL)
        {
            return;
        }
        if self.tray_work.is_some()
            || self.snap.fullscreen
            || self.tray_gate.has_active_menu()
            || self.topbars.is_empty()
            || matches!(self.tray_seed, TraySeed::Loading(_))
        {
            return;
        }
        self.last_forced_tray_refresh = Some(now);
        self.last_tray_refresh = None;
        self.tray_force_capture = true;
        // 隐藏态靠应用提交到 Shell 的快照同步，图标变动时提前使旧快照失效。
        self.tray_icons.invalidate_registrations();
        self.refresh_tray();
    }

    /// 判断顶部栏主托盘固定项中是否存在尚停留在静态注册快照的条目（用于放宽首屏同步取消条件）。
    fn has_uncaptured_pinned_live(&self) -> bool {
        let Some(bar) = self.topbars.first() else {
            return false;
        };
        bar.pinned.iter().any(|key| {
            bar.tray_items.iter().any(|item| {
                item.key == *key
                    && !item.overflow
                    && item.uia_key.as_deref().is_some_and(|uk| !self.tray_icons.is_live(uk))
            })
        })
    }

    pub fn refresh_tray(&mut self) {
        if self.topbars.is_empty() || self.tray_work.is_some() || self.snap.fullscreen
            || self.tray_gate.has_active_menu() || matches!(self.tray_seed, TraySeed::Loading(_))
        {
            return;
        }
        let reading_overflow = self.tray_details_pending;
        // 刚提升的固定项在快照中仍标为折叠，不能等第二轮注册扫描才开始采样。
        let promoted = matches!(self.tray_seed, TraySeed::PendingCapture { .. }) && self.tray_urgent_pending;
        let has_main = self.tracks_pinned_tray_notifications();
        // 底部有交互时只更新注册数据，避免后台截图与 Dock 的显隐、悬停和动画竞争。
        let capture_live = (promoted || has_main) && !self.dock_busy_for_tray_reveal();
        let peek = if reading_overflow || capture_live { self.taskbar.begin_tray_peek() } else { None };
        let forced = std::mem::take(&mut self.tray_force_capture);
        let initial_live_sync = forced || reading_overflow || promoted || self.has_uncaptured_pinned_live();
        // 主动或首屏尚未完成 Live 同步时，不因鼠标轻抖立即中止采样
        let cancel = Arc::new(if initial_live_sync {
            CancelSignal::for_explicit_capture()
        } else {
            CancelSignal::for_background_capture()
        });
        let pinned = self.topbars.iter().flat_map(|bar| bar.tray_items.iter().filter_map(|item| {
            bar.pinned.contains(&item.key).then(|| item.uia_key.clone()).flatten()
        })).collect();
        let cover = self.tray_cover_context();
        let request = TrayRefreshRequest {
            seed_generation: self.tray_seed.reusable_generation(self.tray_snapshot_generation, capture_live, has_main),
            peek,
            cancel: cancel.clone(),
            overflow: reading_overflow,
            pinned,
            cover,
        };
        if tray_mirror::spawn_refresh(self.hwnd, self.tray_icons.clone(), request) {
            if matches!(self.tray_seed, TraySeed::PendingCapture { .. }) {
                self.finish_startup_capture();
            }
            self.last_tray_refresh = Some(Instant::now());
            self.tray_urgent_pending = false;
            self.tray_last_canceled = false;
            if reading_overflow {
                self.tray_details_pending = false;
                self.last_tray_details = self.last_tray_refresh;
            }
            self.tray_work = Some(TrayWork::Refresh { cancel, reading_overflow, queued_click: None, started_at: Instant::now() });
        } else {
            self.taskbar.end_tray_peek();
        }
    }

    /// 后台采样退还主任务栏后，立即处理这段时间收到的图标点击。
    fn on_tray_refresh(&mut self, (source, mut snapshot): (Arc<CancelSignal>, TraySnapshot)) {
        if !self.tray_work.as_ref().is_some_and(|work| Arc::ptr_eq(work.signal(), &source)) {
            return;
        }
        let Some(TrayWork::Refresh { queued_click, started_at, .. }) = self.tray_work.take() else { return };
        self.taskbar.end_tray_peek();
        // 从采样完成时刻重新计算冷却周期，防止连续采样长时间占用底部遮罩。
        self.last_tray_refresh = Some(Instant::now());
        let canceled = snapshot.canceled;
        self.tray_last_canceled = canceled;
        if canceled {
            self.tray_cancel_streak = self.tray_cancel_streak.saturating_add(1);
        } else {
            self.tray_cancel_streak = 0;
        }
        let generation = snapshot.generation;
        let samples = std::mem::take(&mut snapshot.attention_samples);
        self.apply_tray_snapshot(snapshot);
        if !canceled && generation == self.tray_snapshot_generation {
            self.settle_icon_states(generation, started_at, &samples);
        }
        self.schedule_tray_flash();
        if let Some(click) = queued_click {
            self.invoke_tray(click);
        } else if self.tray_details_pending || (self.tray_urgent_pending && !canceled) {
            self.refresh_tray();
        }
    }

    /// 用本轮独立验证的实时样本学习基线和结算提醒。起闪还要求样本与原始事件是同一个控件。
    fn settle_icon_states(&mut self, generation: u64, started_at: Instant, samples: &HashMap<String, Vec<i32>>) {
        let now = Instant::now();
        self.pending_learn.retain(|_, at| now.saturating_duration_since(*at) < ATTENTION_SAMPLE_TIMEOUT);
        self.pending_evaluate.retain(|key, (_, at)| {
            let fresh = now.saturating_duration_since(*at) < ATTENTION_SAMPLE_TIMEOUT;
            if !fresh {
                self.tray_icons.reset_alert_confirm(key);
            }
            fresh
        });
        let Some(bar) = self.topbars.first() else { return };
        // 只评估"已固定 + 已绑定注册项"的图标：未绑定项的键含扫描序号，会随枚举顺序漂移，
        // 用它承载基线与提醒状态必然串台。
        let candidates: Vec<(String, Option<u32>)> = bar
            .tray_items
            .iter()
            .filter(|item| bar.pinned.contains(&item.key) && item.registration.is_some())
            .map(|item| (item.uia_key.clone().unwrap_or_else(|| item.key.clone()), item.owner_pid))
            .filter(|(key, _)| samples.contains_key(key) && self.tray_icons.has_live_sample(key, generation))
            .collect();
        let mut changed = false;
        for (key, owner_pid) in candidates {
            // 事件到达时可能已有旧刷新在途；它的帧既不能确认提醒，也不能消费这次事件。
            if let Some((runtime_id, event_at)) = self.pending_evaluate.get(&key) {
                if started_at < *event_at {
                    continue;
                }
                if samples.get(&key) != Some(runtime_id) {
                    self.pending_evaluate.remove(&key);
                    self.tray_icons.reset_alert_confirm(&key);
                    continue;
                }
            }
            // 只学习用户看到后稳定的图标。无可信样本时等下一轮补采。
            if !self.pending_evaluate.contains_key(&key)
                && self.pending_learn.get(&key).is_some_and(|at| now.saturating_duration_since(*at) >= BASELINE_LEARN_SETTLE)
                && self.tray_icons.learn_baseline(&key)
            {
                self.pending_learn.remove(&key);
                self.note_attention_change("已学习常态图标基线", Some(&key));
            }
            match self.tray_icons.classify_icon(&key) {
                crate::topbar::tray_mirror::IconState::Alert => {
                    if !self.config.topbar.tray_attention || !self.topbar_visible || !self.pending_evaluate.contains_key(&key) {
                        continue;
                    }
                    // 单帧偏差可能是抓图噪声或遮挡：连续确认后才起闪，避免没有真实提醒时闪红点。
                    if !self.tray_icons.confirm_alert(&key) {
                        continue;
                    }
                    self.pending_evaluate.remove(&key);
                    if self.tray_icons.raise_attention(&key, owner_pid, AttentionReason::IconUpdate) == Outcome::Raised {
                        self.note_attention_change("图标偏离常态，起闪", Some(&key));
                        changed = true;
                    }
                }
                crate::topbar::tray_mirror::IconState::Normal => {
                    self.pending_evaluate.remove(&key);
                    self.tray_icons.reset_alert_confirm(&key);
                    if self.tray_icons.attention_reason(&key) == Some(AttentionReason::IconUpdate) && self.tray_icons.stop_flash(&key) {
                        self.note_attention_change("图标恢复常态，停闪", Some(&key));
                        changed = true;
                    }
                }
                // 本轮无法判定（尚无同源实时基线或像素缺失）：清零确认计数，避免跨轮累计误起闪。
                crate::topbar::tray_mirror::IconState::Unknown => {
                    self.tray_icons.reset_alert_confirm(&key);
                }
            }
        }
        if changed {
            self.repaint_tray_frames();
        }
    }

    /// 统一计算后台托盘图标刷新间隔。提醒已由事件驱动，刷新只负责图标内容新鲜度。
    fn tray_refresh_interval(tracks_notifications: bool, taskbar_open: bool) -> Duration {
        if tracks_notifications {
            TRAY_ICON_REFRESH_MS
        } else if taskbar_open {
            Duration::from_secs(2)
        } else {
            Duration::from_secs(6)
        }
    }

    /// 纯计算实际生效的刷新等待间隔：紧急事件零延迟，连续取消平滑退避。
    fn calc_effective_tray_refresh_interval(
        urgent_pending: bool,
        last_canceled: bool,
        cancel_streak: u8,
        tracks_notifications: bool,
        taskbar_open: bool,
    ) -> Duration {
        if urgent_pending {
            Duration::ZERO
        } else if last_canceled {
            if cancel_streak >= 2 {
                TRAY_CANCELED_STREAK_DELAY
            } else {
                TRAY_CANCELED_RETRY_DELAY
            }
        } else {
            Self::tray_refresh_interval(tracks_notifications, taskbar_open)
        }
    }

    /// 结合紧急唤醒和上次被取消状态计算当前实际生效的刷新等待间隔。
    fn effective_tray_refresh_interval(&self, tracks_notifications: bool, taskbar_open: bool) -> Duration {
        Self::calc_effective_tray_refresh_interval(
            self.tray_urgent_pending,
            self.tray_last_canceled,
            self.tray_cancel_streak,
            tracks_notifications,
            taskbar_open,
        )
    }

    /// 接收系统 Shell Hook 通知（HSHELL_FLASH）：该应用的窗口正在任务栏上闪烁。
    /// 只点亮归属该进程且已固定的托盘图标，不再触发任何采样。
    fn on_shell_hook(&mut self, event: usize, lparam: isize) {
        if event != HSHELL_FLASH_CODE
            || lparam == 0
            || self.snap.fullscreen
            || !self.topbar_visible
            || !self.config.topbar.tray_attention
        {
            return;
        }
        let hwnd = HWND(lparam as *mut _);
        let pid = taskbar::window_pid(hwnd);
        if pid == 0 || pid == std::process::id() {
            return;
        }
        // 只点亮精确命中的实例：按 exe 广播会让同名多开实例一起起闪。
        let mut raised = false;
        for key in self.seen_instance_keys(pid, Some(hwnd.0 as isize)) {
            if self.tray_icons.raise_attention(&key, Some(pid), AttentionReason::ShellHook) == Outcome::Raised {
                self.note_attention_change("HSHELL_FLASH", Some(&key));
                raised = true;
            }
        }
        if raised {
            self.schedule_tray_flash();
            self.repaint_tray_frames();
        }
    }

    /// 处理事件源线程投递的提醒事件：图标更新即起闪候选，切入前台即停闪。
    ///
    /// 门禁拆分为两层：像素刷新与基线学习只受全屏约束（全屏下不得借用任务栏），
    /// 起闪/停闪才额外受提醒开关与顶栏可见性约束——关掉提醒后图标仍要保持最新。
    pub fn on_attention_event(&mut self, raw: crate::attention::RawEvent) {
        if self.snap.fullscreen {
            return;
        }
        let attention_on = self.config.topbar.tray_attention && self.topbar_visible;
        match raw {
            crate::attention::RawEvent::TrayIconUpdated { target, value_changed } => {
                if value_changed && attention_on {
                    // 控件重建后，上一个控件累计的确认次数作废。
                    if self.pending_evaluate.get(&target.key).is_some_and(|(id, _)| *id != target.runtime_id) {
                        self.tray_icons.reset_alert_confirm(&target.key);
                    }
                    // 同一按钮的重复属性事件沿用当前等待时间，让本轮及后续实时样本有机会完成确认。
                    let pending = self.pending_evaluate.entry(target.key).or_insert_with(|| (target.runtime_id.clone(), Instant::now()));
                    if pending.0 != target.runtime_id {
                        *pending = (target.runtime_id, Instant::now());
                    }
                }
                // 图标画面可能已被应用更新（纯位图变更不会改提示文字），立即补抓一次像素。
                self.force_tray_icon_refresh();
            }
            crate::attention::RawEvent::Foreground { hwnd, pid } => {
                self.note_app_seen(pid, Some(hwnd), attention_on, "切入前台");
            }
            // 上层窗口最小化或关闭后，下层应用露出来但不一定拿到焦点，同样视为"已被看到"。
            crate::attention::RawEvent::Revealed { hwnd, pid } => {
                self.note_app_seen(pid, Some(hwnd), attention_on, "窗口露出");
            }
            crate::attention::RawEvent::StackChanged => {
                // 窗口栈变化后重新确认 Z 序最上层的可见应用。
                if let Some(hwnd) = crate::win32::topmost_visible_app_window() {
                    let pid = taskbar::window_pid(hwnd);
                    if pid != 0 {
                        self.note_app_seen(pid, Some(hwnd.0 as isize), attention_on, "上层关闭后露出");
                    }
                }
            }
        }
    }

    /// 应用窗口已被用户看到（进入前台或因上层窗口消失而露出）：停闪、标记学习基线并重抓像素。
    ///
    /// 读完消息后应用往往只换图标位图、不改提示文字，因此这里必须主动重抓一次像素。
    fn note_app_seen(&mut self, pid: u32, hwnd: Option<isize>, attention_on: bool, cause: &str) {
        if attention_on && self.acknowledge_foreground_process(pid, hwnd) {
            self.note_attention_change(cause, None);
            self.schedule_tray_flash();
            self.repaint_tray_frames();
        }
        self.mark_pending_learn(pid, hwnd);
        self.force_tray_icon_refresh();
    }

    /// 把"确实被看到"的已固定实例标记为"待学习常态基线"，并记录标记时刻用于稳定门禁。
    ///
    /// 只标记精确命中的实例：把别的实例的提醒图标学成常态基线，正是
    /// "该闪的闪着闪着不闪了 / 不该闪的一直闪"的直接来源。
    fn mark_pending_learn(&mut self, pid: u32, hwnd: Option<isize>) {
        let now = Instant::now();
        for key in self.seen_instance_keys(pid, hwnd) {
            self.pending_evaluate.remove(&key);
            self.tray_icons.reset_alert_confirm(&key);
            // 不覆盖已有标记：频繁切换不应把稳定窗口反复清零，否则基线永远学不到。
            self.pending_learn.entry(key).or_insert(now);
        }
    }

    /// 找出"已被用户看到"的已固定托盘实例键。
    ///
    /// 先在全部托盘项中核对窗口和进程归属，再判断该实例是否已固定。
    fn seen_instance_keys(&self, pid: u32, hwnd: Option<isize>) -> Vec<String> {
        let Some(bar) = self.topbars.first() else { return Vec::new() };
        tray_mirror::resolve_attention_owner(&bar.tray_items, pid, hwnd, || taskbar::process_image(pid))
            .filter(|item| bar.pinned.contains(&item.key))
            .and_then(|item| item.uia_key.clone())
            .into_iter().collect()
    }

    /// 立即停止"已被用户看到"的实例的提醒（不会跨实例广播）。
    fn acknowledge_foreground_process(&mut self, pid: u32, hwnd: Option<isize>) -> bool {
        let mut stopped = false;
        for key in self.seen_instance_keys(pid, hwnd) {
            stopped |= self.tray_icons.stop_flash(&key);
        }
        stopped
    }

    /// 应用托盘提醒总开关与闪烁时限。
    fn apply_attention_config(&mut self) {
        self.tray_icons.set_attention_safety_timeout(Duration::from_secs(
            self.config.topbar.tray_attention_safety_secs.max(1),
        ));
        if !self.config.topbar.tray_attention {
            self.tray_icons.clear_flashes();
            self.pending_evaluate.clear();
        }
    }

    /// 记录提醒状态变化（60 秒内只写一条，避免高频事件刷屏）。
    ///
    /// 起闪时一并记录基线来源与当前像素偏差，便于核对红点是否由真实未读引起。
    fn note_attention_change(&mut self, cause: &str, key: Option<&str>) {
        let now = Instant::now();
        if self
            .last_attention_log
            .is_some_and(|last| now.saturating_duration_since(last) < Duration::from_secs(60))
        {
            return;
        }
        self.last_attention_log = Some(now);
        let reason = key
            .and_then(|key| self.tray_icons.attention_reason(key))
            .map(|reason| format!(" {reason:?}"))
            .unwrap_or_default();
        let baseline = key
            .and_then(|key| self.tray_icons.baseline_debug(key))
            .map(|(source, deviation)| format!(" 基线={source} 偏差={:.1}%", deviation * 100.0))
            .unwrap_or_default();
        let target = key.map(|key| format!(" 实例={key}")).unwrap_or_default();
        crate::log::log(&format!("托盘提醒状态变化: {cause}{reason}{target}{baseline}"));
    }

    /// 立即停止指定托盘项的提醒（用户已点击该图标）。
    fn acknowledge_tray_item(&mut self, key: &str, uia_key: Option<&str>) {
        let mut stopped = self.tray_icons.stop_flash(key);
        self.pending_evaluate.remove(key);
        if let Some(uia_key) = uia_key {
            self.pending_evaluate.remove(uia_key);
            stopped |= self.tray_icons.stop_flash(uia_key);
        }
        if stopped {
            self.note_attention_change("用户点击", Some(key));
            self.schedule_tray_flash();
            self.repaint_tray_frames();
        }
        // 点击后应用通常会立刻把图标改回常态，补抓一次像素避免顶部栏停留在旧画面。
        self.force_tray_icon_refresh();
    }

    /// 顶部栏是否存在需要定期同步图标内容的主托盘固定项。
    fn tracks_pinned_tray_notifications(&self) -> bool {
        self.topbar_visible && !self.snap.fullscreen && self.topbars.first().is_some_and(|bar| {
            bar.tray_items.iter().any(|item| {
                !item.overflow && item.uia_key.is_some() && bar.pinned.contains(&item.key)
            })
        })
    }

    /// 按共用相位安排下一次重绘，仅剩常亮红点时停止动画定时器。
    fn schedule_tray_flash(&self) -> bool {
        let (next, changed) = self.tray_icons.advance_flash_frames();
        unsafe {
            match next {
                Some(delay) => {
                    let _ = SetTimer(self.hwnd, TIMER_TRAY_FLASH, delay, None);
                }
                None => {
                    let _ = KillTimer(self.hwnd, TIMER_TRAY_FLASH);
                }
            }
        }
        if changed {
            self.repaint_tray_frames();
        }
        next.is_some()
    }

    /// 闪烁帧变化只需重绘顶部栏，应用列表与布局沿用现有快照。
    fn repaint_tray_frames(&self) {
        for bar in &self.topbars {
            if !bar.pinned.is_empty() {
                invalidate(bar.hwnd);
            }
        }
    }

    /// 首次点开收纳时，等一次轻量注册快照，让首屏同时包含窗口和托盘条目。
    fn on_tray_seed(&mut self, snapshot: TraySnapshot) {
        let generation = snapshot.generation;
        self.apply_tray_snapshot(snapshot);
        if let TraySeed::Loading(Some(hwnd)) = std::mem::replace(&mut self.tray_seed, TraySeed::Ready) {
            if let Some(index) = self.topbar_index(hwnd) {
                self.open_popover(index);
            }
        }
        // 刚提升固定项时 Explorer 正在重排任务栏，立即创建采样遮罩可能超时。
        // 低优先级定时器让首屏绘制和布局消息先完成，避免等待下一轮秒级轮询。
        if !self.config.topbar.pinned_tray_keys.is_empty()
            && unsafe { SetTimer(self.hwnd, TIMER_TRAY_STARTUP, TRAY_STARTUP_RETRY_MS, None) } != 0
        {
            self.tray_seed = TraySeed::PendingCapture { generation, since: Instant::now() };
            return;
        }
        self.try_startup_capture();
    }

    /// 首次采样仍遵守菜单、全屏和底部热区限制，繁忙时最多复查一个常规刷新周期。
    fn try_startup_capture(&mut self) {
        if matches!(self.tray_seed, TraySeed::PendingCapture { since, .. } if since.elapsed() >= TRAY_ICON_REFRESH_MS) {
            self.finish_startup_capture();
            return;
        }
        let taskbar_open = !self.taskbar.active() || self.taskbar.temporary_show();
        if !foreground_has_menu() && (taskbar_open || !self.dock_busy_for_tray_reveal()) {
            self.refresh_tray();
        }
    }

    /// 一旦派发或超出复查窗口，恢复常规刷新节奏。
    fn finish_startup_capture(&mut self) {
        unsafe { let _ = KillTimer(self.hwnd, TIMER_TRAY_STARTUP); }
        self.tray_seed = TraySeed::Ready;
    }

    /// 同步顶部栏固定托盘项到 Windows 主托盘区的临时提升状态，并在生效后安排一次主托盘复查抓图。
    fn sync_promoted_tray_items(&mut self) {
        let enabled = !self.exiting && self.topbar_visible && self.config.topbar.enabled;
        let candidates: Vec<(u64, String, bool)> = self
            .topbars
            .first()
            .map(|bar| bar.tray_items.as_slice())
            .unwrap_or(&self.tray_raw_items)
            .iter()
            .filter_map(|item| item.settings_id().map(|sid| (sid, item.key.clone(), item.overflow)))
            .collect();
        if self.tray_promotions.sync(
            &self.store,
            enabled,
            &self.config.topbar.pinned_tray_keys,
            &candidates,
        ) {
            self.tray_icons.invalidate_registrations();
            if enabled {
                if self.tray_work.is_none() {
                    self.last_tray_refresh = None;
                    self.tray_urgent_pending = true;
                }
                self.schedule_tray_flash();
            }
        }
    }

    /// 同步可见托盘的扫描结果，保留当前未展开区域的缓存。
    fn apply_tray_snapshot(&mut self, snapshot: TraySnapshot) {
        if snapshot.apply(&mut self.tray_raw_items, &mut self.tray_snapshot_generation) {
            self.sync_shelf_items();
        }
    }

    fn redraw_shelf_views(&mut self) {
        for bar in &mut self.topbars {
            invalidate(bar.hwnd);
            if let Some(p) = bar.popover.as_mut() {
                if p.visible {
                    p.render();
                }
            }
        }
        if let Some(s) = &self.settings {
            s.invalidate();
        }
        self.sync_promoted_tray_items();
    }

    /// 同步顶部栏与收纳浮层中的应用/托盘图标列表。
    pub fn sync_shelf_items(&mut self) {
        let apps = monitor::running_apps();
        let mut current_exes: Vec<String> = apps.iter().map(|app| app.key.clone()).collect();
        current_exes.sort_unstable();
        current_exes.dedup();
        if current_exes != self.known_running_exes {
            self.known_running_exes = current_exes;
            self.tray_icons.invalidate_registrations();
        }
        let mut items = tray_mirror::build_shelf_items(&apps, &self.tray_raw_items);
        tray_mirror::restore_legacy_pin_slots(&mut items, &self.config.topbar.pinned_tray_keys, &apps);
        // 应用退到后台后会从可见窗口列表消失，按托盘注册记住上次可确认的窗口。
        for item in &items {
            let handle = match item.app_hwnds.as_slice() {
                [handle] => *handle,
                windows if windows.contains(&self.snap.foreground) => self.snap.foreground,
                _ => continue,
            };
            self.remember_shelf_window(item, HWND(handle as *mut _));
        }
        // 只请求还缺少应用资源的条目。已提取的图标和 Dock 共用缓存。
        for key in items.iter().filter_map(|item| item.app_icon_key.as_deref()) {
            if self.icons.pixels(key, DOCK_ICON_SRC_SIZE).is_none() {
                self.icon_worker.request(key, DOCK_ICON_SRC_SIZE);
            }
        }
        // 兼容旧版按托盘注册 ID 或提示文字保存的固定项，保留已有排序。
        let pins = tray_mirror::resolve_pinned_keys(&self.config.topbar.pinned_tray_keys, &items);
        if pins != self.config.topbar.pinned_tray_keys {
            self.config.topbar.pinned_tray_keys = pins.clone();
            let _ = self.store.save_config(&self.config);
        }
        for bar in &mut self.topbars {
            bar.tray_items = items.clone();
            bar.pinned.clone_from(&pins);
            if let Some(p) = bar.popover.as_mut() {
                if p.is_open() {
                    p.pinned.clone_from(&pins);
                    p.update_items(items.clone());
                }
            }
            bar.layout(&self.config.topbar);
            invalidate(bar.hwnd);
        }
        if let Some(s) = &self.settings {
            s.invalidate();
        }
        self.sync_promoted_tray_items();
        self.refresh_tray_tip();
        self.sync_overlay_hooks();
    }

    // ---------- Dock 显隐状态机 ----------

    fn dock_state(&self, i: usize) -> (bool, bool) {
        let Some(dock) = self.docks.get(i) else { return (false, false) };
        let cfg = &self.config.dock;
        let mon = dock.monitor.hmonitor.0 as isize;
        let base = self.dock_visible && cfg.enabled
            && !self.snap.block_dock(mon, &cfg.remote_apps);
        if !base {
            return (false, false);
        }
        let hidden_by_mode = match cfg.hide_mode.as_str() {
            "always" => false,
            "auto" => true,
            _ => self.snap.is_monitor_maximized(mon),
        };
        if !hidden_by_mode {
            return (true, false);
        }
        (self.dock_revealed, true)
    }

    /// 推进边缘触发/离开延迟；返回是否仍在等待。
    fn eval_reveal(&mut self) -> bool {
        let cfg = &self.config.dock;
        let mut waiting = false;
        if let Some(t) = self.edge_since {
            if t.elapsed().as_millis() as u64 >= cfg.show_delay_ms as u64 {
                if !self.dock_revealed {
                    self.dock_revealed = true;
                }
            } else {
                waiting = true;
            }
        }
        if self.dock_revealed && !self.mouse_in_dock && self.edge_since.is_none() {
            let due = match self.hide_at {
                Some(t) => t.elapsed().as_millis() as u64 >= cfg.hide_delay_ms as u64,
                None => true,
            };
            if due {
                self.dock_revealed = false;
                self.hide_at = None;
            } else {
                waiting = true;
            }
        }
        waiting
    }

    fn toggle_dock(&mut self) {
        self.dock_visible = !self.dock_visible;
        self.sync_dock_work_area(false);
        self.dock_revealed = false;
        self.edge_since = None;
        self.mouse_in_dock = false;
        self.close_window_preview();
        self.apply_taskbar_hide();
        self.sync_edge_timer();
        self.ensure_frame();
    }

    fn toggle_topbar(&mut self) {
        self.topbar_visible = !self.topbar_visible;
        if !self.topbar_visible {
            self.close_popover_immediate();
            self.close_context_menu_immediate();
            self.close_panel_immediate();
        }
        self.sync_topbar_visibility();
        self.apply_taskbar_hide();
        self.sync_topbar_timer();
    }

    fn sync_topbar_visibility(&mut self) {
        for bar in &mut self.topbars {
            bar.wanted_visible = self.topbar_visible && self.config.topbar.enabled;
            bar.apply_wanted();
            invalidate(bar.hwnd);
        }
        self.sync_promoted_tray_items();
    }

    /// 顶栏可见且展示输入法或跟随前台最大化窗口时才启用 200ms 校对。
    fn sync_topbar_timer(&mut self) {
        let need = !self.exiting
            && self.topbar_visible
            && self.config.topbar.enabled
            && !self.topbars.is_empty()
            && !self.snap.fullscreen
            && (self.config.topbar.has_status("ime")
                || self.topbars.iter().any(|bar| bar.tracks_foreground(self.snap.foreground)));
        if need && !self.topbar_timer_on {
            self.topbar_timer_on = true;
            unsafe {
                let _ = SetTimer(self.hwnd, TIMER_TOPBAR_SYNC, 200, None);
            }
        } else if !need && self.topbar_timer_on {
            self.topbar_timer_on = false;
            unsafe {
                let _ = KillTimer(self.hwnd, TIMER_TOPBAR_SYNC);
            }
        }
    }

    /// 同步外部或面板操作后的输入法徽章、提示详情及已打开的输入法面板。
    fn sync_ime_status(&mut self, refresh_tip: bool) {
        if self.exiting || !self.config.topbar.has_status("ime") || self.topbars.is_empty() {
            return;
        }
        if !refresh_tip {
            ime::request_uia_refresh_throttled(250);
        }
        let uia_dirty = ime::poll_uia_dirty();
        let fg = self.live_external_foreground();
        let cur_ime = status::ime_label(fg);
        let label_changed = cur_ime != self.last_ime;
        if label_changed || refresh_tip || uia_dirty {
            let tip = status::ime_tooltip(fg);
            self.last_ime = cur_ime.clone();
            let mut tip_changed = false;
            for bar in &mut self.topbars {
                if bar.status.ime != cur_ime {
                    bar.status.ime = cur_ime.clone();
                    bar.status.ime_tip = tip.clone();
                    bar.layout(&self.config.topbar);
                    invalidate(bar.hwnd);
                } else if bar.status.ime_tip != tip {
                    bar.status.ime_tip = tip.clone();
                    tip_changed = true;
                }
            }
            if (label_changed || tip_changed)
                && self.tray_tip.target_id().is_some_and(|(_, k)| k == "__status_ime__")
            {
                self.refresh_tray_tip();
            }
        }
        self.status_panel.sync_ime_if_open();
    }

    /// 仅当存在隐藏模式 Dock 时才启动 80ms 边缘轮询，否则关闭以保持零唤醒空闲。
    fn sync_edge_timer(&mut self) {
        let need = !self.exiting
            && self.dock_visible
            && self.config.dock.enabled
            && !self.docks.is_empty()
            && (self.config.dock.hide_mode != "always" || self.window_preview.visible);
        if need && !self.edge_timer_on {
            self.edge_timer_on = true;
            unsafe {
                let _ = SetTimer(self.hwnd, TIMER_EDGE, 80, None);
            }
        } else if !need && self.edge_timer_on {
            self.edge_timer_on = false;
            unsafe {
                let _ = KillTimer(self.hwnd, TIMER_EDGE);
            }
        }
    }

    /// 80ms 轻量边缘/悬停检测：解决高速移动漏过 1px 触发窗、bottom_offset 缝隙早退及预览窗悬停桥接。
    fn on_edge_timer(&mut self) {
        if self.exiting {
            return;
        }
        let pt = cursor_pos();
        let edge_px = self.config.dock.trigger_edge_px.max(4);
        let mut on_edge = false;
        let mut in_dock_zone = self.context_menu.visible || self.status_panel.visible || self.window_preview.visible;

        for (i, dock) in self.docks.iter().enumerate() {
            let mon = dock.monitor;
            let in_mon_x = pt.x >= mon.rect.left && pt.x < mon.rect.right;
            let (_, hidden_mode) = self.dock_state(i);
            if hidden_mode && in_mon_x && pt.y >= mon.rect.bottom - edge_px && pt.y <= mon.rect.bottom {
                on_edge = true;
            }
            if dock.window_visible {
                let cap = dock.capsule_rect();
                let sl = dock.win_rect.left + cap.left;
                let sr = dock.win_rect.left + cap.right;
                let st = dock.win_rect.top + cap.top - crate::win32::dp(12, dock.dpi);
                // 桥接到底部屏幕边缘，防止移过 bottom_offset 缝隙时 Dock 立刻缩回
                if pt.x >= sl && pt.x <= sr && pt.y >= st && pt.y <= mon.rect.bottom {
                    in_dock_zone = true;
                }
            }
        }

        if on_edge {
            self.cancel_background_tray_refresh();
            if self.edge_since.is_none() {
                self.edge_since = Some(Instant::now());
            }
            self.hide_at = None;
            self.ensure_frame();
        } else if self.edge_since.is_some() {
            self.edge_since = None;
        }

        if in_dock_zone {
            self.cancel_background_tray_refresh();
            self.mouse_in_dock = true;
            self.hide_at = None;
        } else if self.mouse_in_dock {
            self.cancel_background_tray_refresh();
            self.mouse_in_dock = false;
            if self.dock_revealed {
                self.hide_at = Some(Instant::now());
                self.ensure_frame();
            }
        }

        self.eval_window_preview(pt);
    }

    /// 在指定 Dock 槽位上方展开窗口缩略图浮窗；`pinned_by_click` 为 true 时不因鼠标移出而自动关闭。
    fn open_window_preview_for_entry(&mut self, di: usize, hi: usize, pinned_by_click: bool) {
        let Some((exe, windows, anchor_cx, anchor_top, mon, dock_dark)) = self.docks.get(di).and_then(|dock| {
            let entry = dock.entries.apps.get(hi)?;
            let slot = dock.layout.slots.get(hi).copied()?;
            if entry.windows.is_empty() {
                return None;
            }
            let cap = dock.capsule_rect();
            let cx = dock.win_rect.left + dock.slot_x(hi).round() as i32;
            let top = dock.win_rect.top + cap.top + (slot.center_y - slot.size * 0.5).round() as i32;
            Some((
                entry.icon_key.clone(),
                entry.windows.clone(),
                cx,
                top,
                dock.monitor,
                dock.color_dark,
            ))
        }) else {
            self.close_window_preview();
            return;
        };

        self.cancel_background_tray_refresh();
        self.preview_leave_at = None;
        self.preview_suppressed_hover = None;

        if pinned_by_click {
            // 单击固定展开前先立即收起顶部栏非激活浮层，维持全局单一浮层上下文
            self.tray_tip.clear(self.hwnd);
            self.tray_gate.clear_suppressed();
            self.clear_tray_context();
            self.close_popover_immediate();
            self.close_context_menu_immediate();
            self.close_panel_immediate();
        }

        let same_target = self.window_preview.matches_target(di, hi);
        let same_windows = self.window_preview.matches_windows(&windows);
        if same_target && same_windows && pinned_by_click && !self.window_preview.pinned_by_click {
            self.window_preview.promote_to_click();
        } else if !same_target || !same_windows || self.window_preview.pinned_by_click != pinned_by_click {
            let ptr = app_ptr();
            let appearance = &self.config.appearance;
            self.window_preview.show_for(PreviewRequest {
                app_ptr: ptr,
                dock_idx: di,
                entry_idx: hi,
                exe_key: &exe,
                windows: &windows,
                anchor_cx,
                anchor_top,
                monitor: mon,
                appearance,
                dock_dark,
                pinned_by_click,
            });
        }

        if pinned_by_click {
            self.mark_overlay_opened();
        } else {
            self.sync_overlay_hooks();
        }
        if di < self.docks.len() {
            self.docks[di].dirty = true;
            self.render_dock(di);
        }
        self.sync_edge_timer();
        self.ensure_frame();
    }

    /// 关闭窗口缩略图浮窗并同步刷新输入钩子、边缘定时器与 Dock Tooltip 状态。
    fn close_window_preview(&mut self) {
        self.preview_leave_at = None;
        if !self.window_preview.visible && !self.window_preview.pinned_by_click {
            return;
        }
        self.window_preview.close();
        for d in &mut self.docks {
            d.dirty = true;
        }
        self.sync_overlay_hooks();
        self.sync_edge_timer();
        self.ensure_frame();
    }

    /// 在运行窗口列表刷新后同步已打开的窗口预览浮窗（窗口关闭清空时自动收起）。
    fn sync_open_window_preview(&mut self) {
        if !self.window_preview.visible {
            return;
        }
        let Some(hi) = self.window_preview.entry_idx else {
            self.close_window_preview();
            return;
        };
        let di = self.window_preview.dock_idx.unwrap_or(0);
        let pinned = self.window_preview.pinned_by_click;
        let Some(entry) = self.docks.get(di).and_then(|d| d.entries.apps.get(hi)) else {
            self.close_window_preview();
            return;
        };
        if entry.windows.is_empty() {
            self.close_window_preview();
        } else if !self.window_preview.matches_windows(&entry.windows) {
            self.open_window_preview_for_entry(di, hi, pinned);
        }
    }

    fn eval_window_preview(&mut self, pt: POINT) {
        let overlay_blocking = self.context_menu.visible || self.status_panel.visible;
        // 查找当前鼠标悬停且有打开窗口的 Dock 槽位
        let mut target_dock: Option<(usize, usize)> = None;
        if !overlay_blocking && self.config.dock.show_window_preview {
            for (di, dock) in self.docks.iter().enumerate() {
                if !dock.mouse_in || dock.drag.is_some() || dock.press.is_some() {
                    continue;
                }
                if let Some(hi) = dock.hover {
                    if self.preview_suppressed_hover == Some((di, hi)) {
                        continue;
                    }
                    if let Some(entry) = dock.entries.apps.get(hi) {
                        if !entry.windows.is_empty()
                            && dock.hover_since.is_some_and(|t| t.elapsed().as_millis() >= 220)
                        {
                            target_dock = Some((di, hi));
                        }
                    }
                }
            }
        }

        let mut wr = RECT::default();
        let in_preview = self.window_preview.visible
            && unsafe { GetWindowRect(self.window_preview.hwnd, &mut wr).is_ok() }
            && pt.x >= wr.left
            && pt.x < wr.right
            && pt.y >= wr.top
            && pt.y < wr.bottom;
        let leave_elapsed_ms = self.preview_leave_at.map(|t| t.elapsed().as_millis());
        let preview_target = self
            .window_preview
            .dock_idx
            .zip(self.window_preview.entry_idx);
        match plan_window_preview_eval(PreviewEvalInput {
            overlay_blocking,
            show_hover_preview: self.config.dock.show_window_preview,
            preview_visible: self.window_preview.visible,
            preview_target,
            pinned_by_click: self.window_preview.pinned_by_click,
            hover_target: target_dock,
            in_preview_rect: in_preview,
            leave_elapsed_ms,
        }) {
            PreviewEvalAction::Keep => {}
            PreviewEvalAction::Close => self.close_window_preview(),
            PreviewEvalAction::ShowHover(di, hi) => self.open_window_preview_for_entry(di, hi, false),
            PreviewEvalAction::StartLeaveTimer => self.preview_leave_at = Some(Instant::now()),
            PreviewEvalAction::ClearLeaveTimer => self.preview_leave_at = None,
        }
    }

    // ---------- 帧驱动 ----------

    fn ensure_frame(&mut self) {
        if self.frame_on || self.exiting {
            return;
        }
        self.frame_on = true;
        self.last_frame = Instant::now();
        unsafe {
            SetTimer(self.hwnd, TIMER_FRAME, 16, None);
        }
    }

    fn on_frame(&mut self) {
        if self.exiting {
            return;
        }
        let dt = (self.last_frame.elapsed().as_secs_f32() * 1000.0).clamp(0.0, 50.0);
        self.last_frame = Instant::now();
        let mut animating = self.eval_reveal();
        let n = self.docks.len();
        let transition = self.config.topbar.color_transition_ms;
        for i in 0..n {
            let (want, hidden) = self.dock_state(i);
            let cfg = &self.config.dock;
            let appearance = &self.config.appearance;
            let a = {
                let dock = &mut self.docks[i];
                dock.set_want_visible(want);
                dock.update_trigger(hidden);
                dock.tick(dt, cfg, appearance, transition)
            };
            let need_draw = a || self.docks[i].dirty;
            animating |= a;
            if need_draw {
                self.render_dock(i);
            }
        }
        let reduce = self.config.appearance.reduce_motion;
        let ptr = app_ptr() as isize;
        let mut any_overlay_closed = false;
        let mut any_overlay_geometry_changed = false;
        for bar in &mut self.topbars {
            animating |= bar.tick_color(dt, transition);
            animating |= bar.tick_tray_anim(dt, reduce);
            if let Some(p) = bar.popover.as_mut() {
                if p.is_animating() {
                    unsafe {
                        let _ = SetWindowLongPtrW(p.hwnd, GWLP_USERDATA, 0);
                    }
                    let (p_anim, p_changed, just_closed) = p.tick(dt, reduce);
                    unsafe {
                        let _ = SetWindowLongPtrW(p.hwnd, GWLP_USERDATA, ptr);
                    }
                    if p_changed {
                        invalidate(bar.hwnd);
                        any_overlay_geometry_changed = true;
                    }
                    if just_closed {
                        any_overlay_closed = true;
                    }
                    animating |= p_anim;
                }
            }
        }
        // 统一推进顶部栏右侧状态面板与左侧下拉菜单的抽屉滑出/收起帧动画
        if self.status_panel.is_animating() {
            let sp_hwnd = self.status_panel.hwnd;
            if !sp_hwnd.0.is_null() {
                unsafe {
                    let _ = SetWindowLongPtrW(sp_hwnd, GWLP_USERDATA, 0);
                }
            }
            let (sp_anim, sp_changed, just_closed) = self.status_panel.tick(dt, reduce);
            if !sp_hwnd.0.is_null() {
                unsafe {
                    let _ = SetWindowLongPtrW(sp_hwnd, GWLP_USERDATA, ptr);
                }
            }
            if sp_changed {
                any_overlay_geometry_changed = true;
            }
            if just_closed {
                self.status_panel_bar = None;
                any_overlay_closed = true;
            }
            animating |= sp_anim;
        }
        if self.context_menu.is_animating() {
            let cm_hwnd = self.context_menu.hwnd;
            if !cm_hwnd.0.is_null() {
                unsafe {
                    let _ = SetWindowLongPtrW(cm_hwnd, GWLP_USERDATA, 0);
                }
            }
            let (cm_anim, cm_changed, just_closed) = self.context_menu.tick(dt, reduce);
            if !cm_hwnd.0.is_null() {
                unsafe {
                    let _ = SetWindowLongPtrW(cm_hwnd, GWLP_USERDATA, ptr);
                }
            }
            if cm_changed {
                any_overlay_geometry_changed = true;
            }
            if just_closed {
                self.topbar_menu = None;
                any_overlay_closed = true;
            }
            animating |= cm_anim;
        }
        if any_overlay_closed {
            self.sync_topbar_active();
            self.flush_pending_color_samples();
        }
        if any_overlay_geometry_changed || any_overlay_closed {
            self.sync_overlay_hooks();
        }
        if !animating {
            unsafe {
                let _ = KillTimer(self.hwnd, TIMER_FRAME);
            }
            self.frame_on = false;
        }
    }

    fn render_dock(&mut self, i: usize) {
        let appearance_snapshot = self.config.appearance.clone();
        let is_liquid = appearance_snapshot.dock_material == "liquid_glass";
        // 首次从隐藏浮出前同步采样正后方画面（此时 Dock 尚未显示，完全无自遮挡且首帧零闪烁）
        if !self.docks[i].window_visible
            && self.docks[i].want_visible
            && (self.docks[i].backdrop_dirty || (is_liquid && self.docks[i].glass_dirty))
        {
            let (bg, glass) = if (appearance_snapshot.theme == "system" || is_liquid) && !self.snap.fullscreen {
                color_sync::sample_dock_backdrop_bundle(
                    self.docks[i].glass_zone_rect(),
                    self.docks[i].capsule_screen_rect(),
                    self.docks[i].win_rect,
                    self.docks[i].monitor.rect,
                    color_sync::DockBackdrop::for_mode(&self.config.dock.hide_mode, false),
                    is_liquid,
                    None,
                    self.docks[i].glass_flank_x_bounds(),
                )
            } else {
                (None, None)
            };
            self.docks[i].apply_backdrop_color(bg, &appearance_snapshot, true);
            self.docks[i].apply_glass_strip(glass, &appearance_snapshot);
        } else if is_liquid && self.docks[i].want_visible && self.docks[i].glass_strip.is_none() {
            // 常驻模式直接填入壁纸，临时浮出时仍需判断背后是否有应用窗口。
            if self.config.dock.hide_mode == "always"
                || monitor::dock_backdrop_windows(self.docks[i].capsule_screen_rect()).is_empty()
            {
                let strip = color_sync::dock_wallpaper_glass_strip(
                    self.docks[i].monitor.rect,
                    self.docks[i].glass_zone_rect(),
                );
                self.docks[i].apply_glass_strip(Some(strip), &appearance_snapshot);
            }
            self.docks[i].glass_dirty = true;
            self.spawn_dock_backdrop_sample();
        }
        let cfg = &self.config.dock;
        let appearance = &self.config.appearance;
        let icons = self.icons.clone();
        let worker = self.icon_worker.clone();
        let trash = self.trash_full;
        let suppress_tooltip = self.window_preview.visible;
        let scratch = &mut self.text_scratch;
        let font = self.docks[i].tooltip_font;
        let dock = &mut self.docks[i];
        let mut ctx = RenderCtx {
            cfg,
            appearance,
            icons: &icons,
            worker: &worker,
            text_scratch: scratch,
            tooltip_font: font,
            trash_full: trash,
            suppress_tooltip,
        };
        render(dock, &mut ctx);
    }

    fn on_slow(&mut self) {
        self.slow_ticks += 1;
        // 1Hz 校对顶部栏自身 mouse_in 状态，防止系统偶发漏发顶部栏 WM_MOUSELEAVE 导致悬停高亮或重入同步失效
        let cur_pt = cursor_pos();
        let cur_over = unsafe { WindowFromPoint(cur_pt) };
        let mut stale_bars = Vec::new();
        for bar in &mut self.topbars {
            if bar.mouse_in && bar.drag.is_none() && bar.press_icon.is_none() && cur_over != bar.hwnd {
                bar.mouse_in = false;
                bar.set_hover(None);
                stale_bars.push(bar.hwnd);
            }
        }
        for hwnd in stale_bars {
            self.clear_topbar_leave_sync(Some(hwnd));
            if self.tray_tip.owner() == Some(hwnd) {
                self.tray_tip.clear(self.hwnd);
            }
        }
        // 1Hz 轻量状态校对：兜底 Win+D 等系统级切换偶发漏掉 WinEvent 的场景
        if self.refresh_monitors() {
            self.update_monitor_snapshot();
            self.refresh_entries();
            self.sync_shelf_items();
            self.on_state_changed();
            self.dismiss_overlays_on_foreground_change();
            self.ensure_frame();
        }
        // 守护进程意外退出：先恢复任务栏，本会话暂停隐藏
        if let Some(h) = self.guard_handle {
            unsafe {
                if WaitForSingleObject(h, 0) == WAIT_OBJECT_0 {
                    crate::log::log("守护进程已退出，恢复任务栏并暂停隐藏");
                    let _ = CloseHandle(h);
                    self.guard_handle = None;
                    self.taskbar.restore_all();
                    self.taskbar.paused = true;
                }
            }
        }
        // 临时显示任务栏到期
        if let Some(t) = self.temp_show_until {
            if t <= Instant::now() {
                self.temp_show_until = None;
                self.taskbar.set_temporary_show(false);
                self.apply_taskbar_hide();
            }
        }
        // 时钟按分钟刷新；每 1 秒轻量校对输入法，每 3 秒轻量校对音量/电量
        let clock = status::clock_string(&self.config.topbar.clock_format);
        let cur_ime = if self.config.topbar.has_status("ime") {
            status::ime_label(self.live_external_foreground())
        } else {
            String::new()
        };
        if clock != self.last_clock || self.slow_ticks % 3 == 0 {
            self.refresh_status(true);
            self.last_ime = cur_ime;
        } else if cur_ime != self.last_ime {
            self.sync_ime_status(true);
        }
        // 只回收已完成的线程。清空期间跳过定期查询，避免主线程等待同一个 Shell 操作。
        let trash_full = if self.trash_empty_worker.as_ref().is_some_and(|worker| worker.is_finished()) {
            self.trash_empty_worker.take().and_then(|worker| worker.join().ok())
        } else if self.trash_empty_worker.is_none() && self.slow_ticks % 5 == 0 {
            Some(items::recycle_bin_full())
        } else {
            None
        };
        if let Some(full) = trash_full.filter(|&full| full != self.trash_full) {
            self.trash_full = full;
            for d in &mut self.docks {
                d.dirty = true;
            }
            self.ensure_frame();
        }
        // 跟随鼠标屏
        if self.config.dock.display_mode == "cursor" {
            let cur = monitor_at_cursor().map(|m| m.hmonitor.0 as isize).unwrap_or(0);
            if cur != 0 && cur != self.cursor_monitor {
                self.rebuild_bars();
            }
        }
        // 每 5 秒轻量校验壁纸签名，覆盖 Windows 聚焦/幻灯片换壁纸未广播 WM_SETTINGCHANGE 的场景
        if self.slow_ticks.is_multiple_of(5) && color_sync::check_wallpaper_changed() {
            self.on_theme_changed();
        }
        // 最大化融合态每 10 秒低频复查一次标题栏颜色（浮窗展开期间自动跳过，避免采到黑底阴影）
        if self.slow_ticks % 10 == 0 {
            self.schedule_fused_color_recheck();
        }
        // 可见 Dock 每 2 秒低频复查背后内容（覆盖应用内滚屏/标签页切换或壁纸切换等无窗口焦点变化场景）
        let need_dock_sample = self.config.appearance.theme == "system"
            || self.config.appearance.dock_material == "liquid_glass";
        if self.slow_ticks % 2 == 0
            && need_dock_sample
            && !self.snap.fullscreen
            && !self.dock_color_busy
        {
            let is_liquid = self.config.appearance.dock_material == "liquid_glass";
            let mut marked = false;
            for d in &mut self.docks {
                // 悬停放大/Tooltip/拖拽期间跳过低频复查，防止自身放大图标或气泡遮挡破坏已有采样
                let interacting = d.hover.is_some() || d.tooltip_visible || d.drag.is_some();
                if d.window_visible && d.want_visible && !interacting {
                    d.backdrop_dirty = true;
                    if is_liquid {
                        d.glass_dirty = true;
                    }
                    marked = true;
                }
            }
            if marked {
                self.spawn_dock_backdrop_sample();
            }
        }
        // 显示器/主题变更（防抖）
        if let Some(t) = self.display_dirty_at {
            if t.elapsed() >= Duration::from_millis(600) {
                self.display_dirty_at = None;
                self.snap = monitor::snapshot();
                self.rebuild_bars();
            }
        }
        // Explorer 可能在显示器广播之后才创建任务栏。用已有的低频校对接住迟到的窗口。
        self.apply_taskbar_hide();
        self.sync_dock_work_area(true);
        // 远控在收到视频分辨率后可能重新居中，窗口句柄和前台状态都不会变化。
        crate::topbar::work_area::reveal_remote_title(&mut self.topbars, &self.snap, &self.config.dock.remote_apps);
        // AppBar 工作区生效后，补齐仍沿用旧最大化边界的窗口。
        self.topbar_work_area.sync(&self.topbars, &self.snap.windows);
        // 托盘镜像与运行应用动态图标低频校对（仅顶部栏可见时触发，保持零高开销轮询）
        if !self.topbars.is_empty() && self.topbar_visible {
            let popover_open = self.topbars.iter().any(|b| b.popover.as_ref().is_some_and(|p| p.is_open()));
            let taskbar_open = !self.taskbar.active() || self.taskbar.temporary_show();
            if self.slow_ticks % 3 == 0 {
                let mut jobs: Vec<(String, Vec<isize>)> = Vec::new();
                if let Some(bar) = self.topbars.first() {
                    for it in &bar.tray_items {
                        if it.app_hwnds.is_empty() {
                            continue;
                        }
                        let pinned = self.config.topbar.pinned_tray_keys.iter().any(|k| k == &it.key);
                        if pinned || popover_open {
                            jobs.push((it.key.clone(), it.app_hwnds.clone()));
                        }
                    }
                }
                if !jobs.is_empty() {
                    tray_mirror::spawn_live_window_icon_refresh(self.hwnd, jobs, self.tray_icons.clone());
                }
            }
            // 同步固定和收纳图标的注册数据，任务栏实际可见时同时更新像素。
            let tracks_visible_icons = popover_open || self.tracks_pinned_tray_notifications();
            let tracks_pinned = self.tracks_pinned_tray_notifications();
            let interval = self.effective_tray_refresh_interval(tracks_pinned, taskbar_open);
            let due = self.last_tray_refresh.is_none_or(|last| last.elapsed() >= interval);
            let can_reveal = taskbar_open || !self.dock_busy_for_tray_reveal();
            let ready_regular = (tracks_visible_icons || taskbar_open || self.tray_urgent_pending)
                && due
                && crate::topbar::tray_popup::input_idle_for(TRAY_CAPTURE_IDLE_MS);
            if ready_regular && !foreground_has_menu() && can_reveal {
                self.refresh_tray();
            }
        }
        // 输入自检兜底：残留的鼠标捕获或遮罩会让其它窗口"打开却点不了"。
        self.release_stale_input_blockers();
        // 内存软水位降载
        if self.slow_ticks % 10 == 0 && Self::memory_bytes() > SOFT_WATERMARK {
            crate::log::log("内存超过 85MB 软水位，执行降载");
            let gen = crate::dock::icons::current_generation();
            self.icons.trim_to(crate::dock::icons::ICON_BUDGET_BYTES / 2, gen);
        }
        // 处理更新进度、弹窗操作及到期的自动检查。
        self.poll_updates();
    }

    fn memory_bytes() -> u64 {
        use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
        let mut c = PROCESS_MEMORY_COUNTERS {
            cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
            ..Default::default()
        };
        unsafe {
            if GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb).is_ok() {
                c.WorkingSetSize as u64
            } else {
                0
            }
        }
    }

    // ---------- 设置 ----------

    pub fn open_settings(&mut self, page: Option<crate::settings::Page>) {
        self.close_popover_immediate();
        self.close_context_menu_immediate();
        self.close_panel_immediate();
        if let Some(s) = self.settings.as_mut().filter(|s| s.is_open()) {
            s.activate();
            if let Some(p) = page {
                s.show_page(p, &self.config, &self.snap);
            }
            return;
        }
        self.settings = None;
        match crate::settings::Settings::open(self) {
            Ok(mut s) => {
                if let Some(p) = page {
                    s.show_page(p, &self.config, &self.snap);
                }
                self.settings = Some(s);
            }
            Err(e) => crate::log::log(&format!("设置窗口创建失败: {e}")),
        }
    }

    /// 关闭设置窗口（设置窗口 WM_CLOSE 入口）。
    pub fn close_settings(&mut self) {
        if let Some(mut s) = self.settings.take() {
            s.destroy();
        }
    }

    /// 设置页实时预览：应用当前配置（不落盘）。`rebuild` 表示显示器集合或启用状态变化需重建双栏。
    pub fn apply_config(&mut self, rebuild: bool) {
        // 配置预览切换显隐模式后，丢弃上一模式尚未返回的窗口采样。
        self.dock_color_token += 1;
        self.update.sync_prompt(&self.config);
        self.apply_attention_config();
        if rebuild {
            self.rebuild_bars();
            return;
        }
        let cfg = self.config.clone();
        for dock in &mut self.docks {
            dock.apply_appearance(&cfg.appearance);
            dock.relayout(&cfg.dock, &cfg.appearance);
        }
        for bar in &mut self.topbars {
            bar.pinned = cfg.topbar.pinned_tray_keys.clone();
            bar.apply_config(&cfg.topbar, &cfg.appearance);
            invalidate(bar.hwnd);
        }
        self.on_state_changed();
        if let Some(settings_hwnd) = self.settings.as_ref().filter(|s| s.is_open()).map(|s| s.hwnd()) {
            let settings_id = settings_hwnd.0 as isize;
            let mut fused_to_settings = false;
            for bar in &mut self.topbars {
                if bar.fused_hwnd == settings_id {
                    bar.color_dirty = true;
                    fused_to_settings = true;
                }
            }
            if fused_to_settings {
                unsafe {
                    // 设置页切换主题后等待本帧重绘完成再采样顶部栏融合色，避免采到旧色调
                    let _ = SetTimer(self.hwnd, TIMER_COLOR_RECHECK, 80, None);
                }
            }
        }
        self.sync_edge_timer();
        self.sync_topbar_timer();
        self.ensure_frame();
    }

    /// 落盘配置与 Dock 固定项。
    pub fn persist(&mut self) {
        self.apply_attention_config();
        let _ = self.store.save_config(&self.config);
        let _ = self.store.save_dock_items(&self.dock_items);
    }

    pub fn set_dock_items(&mut self, items: DockItems) {
        self.dock_items = items;
        let _ = self.store.save_dock_items(&self.dock_items);
        self.refresh_entries();
    }

    // ---------- 设置辅助 ----------

    /// 设置窗口录入快捷键期间暂停主进程全局热键（否则组合键会被 RegisterHotKey 吞掉）。
    pub fn suspend_hotkeys(&mut self, on: bool) {
        hotkey::unregister(self.hwnd, HK_DOCK);
        hotkey::unregister(self.hwnd, HK_TOPBAR);
        if !on {
            self.register_hotkeys();
        }
    }

    /// 绑定全局快捷键并立即生效；冲突时保持原绑定并返回原因。
    pub fn assign_hotkey(&mut self, slot: crate::settings::HotkeySlot, text: &str) -> Result<(), String> {
        use crate::settings::HotkeySlot;
        let spec = hotkey::parse(text).ok_or("快捷键格式无效")?;
        let g = self.config.general.clone();
        let same = |s: &str| hotkey::parse(s).map(|o| o == spec).unwrap_or(false);
        let duplicate = match slot {
            HotkeySlot::Dock => same(&g.toggle_topbar_hotkey) || same(&g.emergency_restore_hotkey),
            HotkeySlot::Topbar => same(&g.toggle_dock_hotkey) || same(&g.emergency_restore_hotkey),
            HotkeySlot::Restore => same(&g.toggle_dock_hotkey) || same(&g.toggle_topbar_hotkey),
        };
        if duplicate {
            return Err("与其他快捷键重复".into());
        }
        match slot {
            HotkeySlot::Dock | HotkeySlot::Topbar => {
                let (id, cur) = if slot == HotkeySlot::Dock {
                    (HK_DOCK, &g.toggle_dock_hotkey)
                } else {
                    (HK_TOPBAR, &g.toggle_topbar_hotkey)
                };
                hotkey::unregister(self.hwnd, id);
                if !hotkey::register(self.hwnd, id, spec) {
                    if let Some(old) = hotkey::parse(cur) {
                        hotkey::register(self.hwnd, id, old);
                    }
                    return Err("快捷键已被其他程序占用".into());
                }
                if slot == HotkeySlot::Dock {
                    self.config.general.toggle_dock_hotkey = text.to_string();
                } else {
                    self.config.general.toggle_topbar_hotkey = text.to_string();
                }
            }
            HotkeySlot::Restore => {
                // 紧急恢复热键由守护进程持有：更新配置后重启守护进程
                self.config.general.emergency_restore_hotkey = text.to_string();
                if let Some(h) = self.guard_handle.take() {
                    unsafe {
                        let _ = TerminateProcess(h, 0);
                        let _ = CloseHandle(h);
                    }
                }
                self.spawn_guard();
            }
        }
        let _ = self.store.save_config(&self.config);
        Ok(())
    }

    // ---------- IPC / 消息入口 ----------

    fn on_ipc(&mut self, cmd: usize) -> LRESULT {
        match cmd {
            IPC_SETTINGS => self.open_settings(None),
            IPC_TOGGLE_DOCK => self.toggle_dock(),
            IPC_TOGGLE_TOPBAR => self.toggle_topbar(),
            IPC_RESTORE_TASKBAR => {
                self.taskbar.restore_all();
                self.taskbar.paused = true;
            }
            _ => return LRESULT(0),
        }
        LRESULT(1)
    }

    fn on_hotkey(&mut self, id: i32) {
        match id {
            HK_DOCK => self.toggle_dock(),
            HK_TOPBAR => self.toggle_topbar(),
            _ => {}
        }
    }

    fn on_icon(&mut self, lparam: isize) {
        let result = *unsafe { Box::from_raw(lparam as *mut IconResult) };
        if let Some(px) = result.pixels {
            self.icons.insert(&result.key, result.size, px, result.w, result.h, crate::dock::icons::current_generation());
            self.ensure_frame();
            // 收纳浮层不一定仍在动画，应用静态图标提取完成后主动替换已显示的占位。
            if self.topbars.first().is_some_and(|bar| bar.tray_items.iter()
                .any(|item| item.app_icon_key.as_deref() == Some(result.key.as_str())))
            {
                self.redraw_shelf_views();
                return;
            }
        }
        if let Some(s) = &self.settings {
            s.invalidate();
        }
        self.sync_promoted_tray_items();
    }

    fn on_taskbar_created(&mut self) {
        self.tray.add();
        self.taskbar.end_tray_peek();
        // Explorer 重建会注销旧托盘按钮：清空提醒状态、重新建立事件订阅，并在重建窗口内抑制误触发。
        self.tray_icons.clear_flashes();
        self.tray_icons.suppress_attention(ATTENTION_RESUBSCRIBE_SUPPRESS);
        // 旧缓存键全部失效，待判定/待学习状态必须一并丢弃。
        self.pending_evaluate.clear();
        self.pending_learn.clear();
        crate::attention::update_targets(Vec::new());
        crate::attention::resubscribe();
        self.tray_icons.invalidate_registrations();
        self.tray_raw_items.clear();
        // Explorer 重启后旧的底栏注册也已经失效。
        for dock in &mut self.docks {
            dock.reserved_bottom = None;
        }
        self.sync_dock_work_area(false);
        self.sync_shelf_items();
        self.schedule_tray_flash();
        for bar in &mut self.topbars {
            // Explorer 重启后 AppBar 注册失效，需重新 ABM_NEW
            bar.appbar = false;
            bar.apply_wanted();
            invalidate(bar.hwnd);
        }
        self.apply_taskbar_hide();
        self.refresh_tray();
    }

    fn on_timer(&mut self, id: usize) {
        match id {
            TIMER_FRAME => self.on_frame(),
            TIMER_SLOW => self.on_slow(),
            TIMER_TRAY_STARTUP if matches!(self.tray_seed, TraySeed::PendingCapture { .. }) => self.try_startup_capture(),
            TIMER_EDGE => self.on_edge_timer(),
            TIMER_TRAY_CONTEXT => self.track_tray_context(),
            TIMER_WINDOW_RESTORE => self.complete_window_restore(),
            TIMER_TRAY_TIP => {
                // 计时器到点前再次确认当前悬停目标未被右键菜单抑制，避免弹窗前后竞态误显
                let suppressed = self
                    .tray_tip
                    .target_id()
                    .is_some_and(|(owner, key)| self.tray_gate.is_suppressed(owner, key));
                if suppressed {
                    self.tray_tip.clear(self.hwnd);
                } else {
                    // 顶部栏悬停仅展示已同步的提示内容，不再静默触发原生折叠面板展开以免引起桌面闪烁
                    let _ = self.tray_tip.on_timer(self.hwnd, self.config.appearance.is_dark());
                }
            }
            TIMER_TRAY_FLASH => {
                // 只推进提醒相位；图标内容刷新由 TIMER_SLOW 负责。
                self.schedule_tray_flash();
            }
            TIMER_MONITOR_SETTLE => {
                unsafe {
                    let _ = KillTimer(self.hwnd, TIMER_MONITOR_SETTLE);
                }
                if self.refresh_monitors() {
                    self.update_monitor_snapshot();
                    self.refresh_entries();
                    self.sync_shelf_items();
                    self.on_state_changed();
                    self.dismiss_overlays_on_foreground_change();
                    self.ensure_frame();
                }
            }
            TIMER_COLOR_RECHECK => {
                unsafe {
                    let _ = KillTimer(self.hwnd, TIMER_COLOR_RECHECK);
                }
                self.schedule_fused_color_recheck();
            }
            TIMER_TOPBAR_LEAVE_SYNC => {
                self.confirm_external_mouse_leave_for_topbar();
            }
            TIMER_TOPBAR_SYNC => {
                self.recheck_caption_after_input();
                self.sync_ime_status(false);
            }
            TIMER_IME_RECHECK => {
                unsafe {
                    let _ = KillTimer(self.hwnd, TIMER_IME_RECHECK);
                }
                self.sync_ime_status(true);
            }
            _ => {}
        }
    }

    // ---------- 菜单 ----------

    fn popup(&mut self, items: Vec<MenuItem>, ctx: MenuCtx) {
        let pt = cursor_pos();
        self.popup_at(items, ctx, pt.x, pt.y);
    }

    /// 在指定屏幕坐标弹出 macOS 风格自绘菜单。
    fn popup_at(&mut self, items: Vec<MenuItem>, ctx: MenuCtx, x: i32, y: i32) {
        let prev_fg = self.live_external_foreground();
        self.tray_tip.clear(self.hwnd);
        self.tray_gate.clear_suppressed();
        self.clear_tray_context();
        self.close_popover_immediate();
        self.close_panel_immediate();
        self.topbar_menu = None;
        self.sync_topbar_active();
        self.close_window_preview();
        self.menu_ctx = ctx;
        let ptr = app_ptr();
        let appearance = self.config.appearance.clone();
        self.context_menu.open(ptr, items, x, y, prev_fg, &appearance);
        self.mark_overlay_opened();
    }

    /// 在顶部栏按钮下方弹出带抽屉滑出动效的下拉菜单并点亮对应按钮激活态。
    fn popup_topbar_menu(
        &mut self,
        bi: usize,
        hit: Hit,
        items: Vec<MenuItem>,
        ctx: MenuCtx,
        anchor: RECT,
        dpi: u32,
        align_right: bool,
    ) {
        let prev_fg = self.live_external_foreground();
        self.tray_tip.clear(self.hwnd);
        self.tray_gate.clear_suppressed();
        self.clear_tray_context();
        self.close_popover_immediate();
        self.close_panel_immediate();
        self.close_window_preview();
        self.menu_ctx = ctx;
        self.topbar_menu = Some((bi, hit));
        self.sync_topbar_active();
        let ptr = app_ptr();
        let appearance = self.config.appearance.clone();
        self.context_menu
            .open_anchored(ptr, items, anchor, dpi, align_right, prev_fg, &appearance);
        self.mark_overlay_opened();
        if self.context_menu.is_animating() {
            self.ensure_frame();
        }
    }

    pub fn close_context_menu(&mut self) {
        let reduce = self.config.appearance.reduce_motion;
        let ptr = app_ptr() as isize;
        let cm_hwnd = self.context_menu.hwnd;
        if !cm_hwnd.0.is_null() {
            unsafe {
                let _ = SetWindowLongPtrW(cm_hwnd, GWLP_USERDATA, 0);
            }
        }
        let animating = self.context_menu.begin_close(reduce);
        if !cm_hwnd.0.is_null() {
            unsafe {
                let _ = SetWindowLongPtrW(cm_hwnd, GWLP_USERDATA, ptr);
            }
        }
        if !animating {
            self.topbar_menu = None;
        }
        self.sync_topbar_active();
        self.sync_overlay_hooks();
        if animating {
            self.ensure_frame();
        } else {
            self.flush_pending_color_samples();
        }
    }

    /// 立即隐藏自绘菜单并清理顶部栏菜单激活态（用于切换独占面板、退出或全屏让位）。
    pub fn close_context_menu_immediate(&mut self) {
        let cm_hwnd = self.context_menu.hwnd;
        let ptr = app_ptr() as isize;
        if !cm_hwnd.0.is_null() {
            unsafe {
                let _ = SetWindowLongPtrW(cm_hwnd, GWLP_USERDATA, 0);
            }
        }
        self.context_menu.close();
        if !cm_hwnd.0.is_null() {
            unsafe {
                let _ = SetWindowLongPtrW(cm_hwnd, GWLP_USERDATA, ptr);
            }
        }
        self.topbar_menu = None;
        self.sync_topbar_active();
        self.sync_overlay_hooks();
        self.flush_pending_color_samples();
    }

    pub fn menu_mouse_move(&mut self, x: i32, y: i32) {
        let had_hover = self.context_menu.has_hover();
        self.context_menu.on_mouse_move(x, y);
        if self.context_menu.has_hover() != had_hover {
            self.sync_overlay_hooks();
        }
    }

    pub fn menu_mouse_leave(&mut self) {
        let had_hover = self.context_menu.has_hover();
        self.context_menu.on_mouse_leave();
        if self.context_menu.has_hover() != had_hover {
            self.sync_overlay_hooks();
        }
    }

    pub fn menu_lbutton_down(&mut self, x: i32, y: i32) {
        self.context_menu.on_lbutton_down(x, y);
    }

    pub fn menu_lbutton_up(&mut self, x: i32, y: i32) {
        if let Some(id) = self.context_menu.on_lbutton_up(x, y) {
            self.topbar_menu = None;
            self.sync_topbar_active();
            self.sync_overlay_hooks();
            self.on_menu(id);
        }
        self.flush_pending_color_samples();
    }

    pub fn menu_key_down(&mut self, vk: u32) {
        let had_hover = self.context_menu.has_hover();
        let was_open = self.context_menu.is_open();
        if let Some(id) = self.context_menu.on_key_down(vk) {
            self.topbar_menu = None;
            self.sync_topbar_active();
            self.sync_overlay_hooks();
            self.on_menu(id);
        } else if self.context_menu.is_open() != was_open || self.context_menu.has_hover() != had_hover {
            self.sync_overlay_hooks();
        }
        self.flush_pending_color_samples();
    }

    fn taskbar_menu_label_for(active: bool, temporary_show: bool) -> &'static str {
        if active && temporary_show {
            "重新隐藏 Windows 任务栏"
        } else if active {
            "显示 Windows 任务栏"
        } else {
            "隐藏 Windows 任务栏"
        }
    }

    fn taskbar_menu_label(&self) -> &'static str {
        Self::taskbar_menu_label_for(self.taskbar.active(), self.taskbar.temporary_show())
    }

    /// 构建产品菜单（顶部栏左上角图标 & Dock 空白区右键菜单）条目列表。
    fn product_menu_items(dock_visible: bool, topbar_visible: bool, taskbar_label: &'static str) -> Vec<MenuItem> {
        vec![
            MenuItem::normal(M_SETTINGS, "WinDock 设置").with_icon(icon::SETTINGS),
            MenuItem::normal(M_ABOUT, "关于 WinDock").with_icon(icon::ABOUT),
            MenuItem::sep(),
            MenuItem::normal(M_TOGGLE_DOCK, if dock_visible { "隐藏 Dock" } else { "显示 Dock" }).with_icon(icon::DOCK),
            MenuItem::normal(M_TOGGLE_TOPBAR, if topbar_visible { "隐藏顶部栏" } else { "显示顶部栏" }).with_icon(icon::TOPBAR),
            MenuItem::normal(M_TOGGLE_TASKBAR, taskbar_label).with_icon(icon::TASKBAR),
            MenuItem::sep(),
            MenuItem::normal(M_LOCK, "锁定屏幕").with_icon(icon::LOCK),
            MenuItem::normal(M_SLEEP, "睡眠").with_icon(icon::SLEEP),
            MenuItem::danger(M_RESTART, "重新启动").with_icon(icon::RESTART),
            MenuItem::danger(M_SHUTDOWN, "关机").with_icon(icon::POWER),
            MenuItem::sep(),
            MenuItem::normal(M_TASKMGR, "任务管理器").with_icon(icon::PERFORMANCE),
            MenuItem::normal(M_RESTART_APP, "重启 WinDock").with_icon(icon::REFRESH),
            MenuItem::danger(M_EXIT, "退出 WinDock").with_icon(icon::EXIT),
        ]
    }

    /// 构建系统托盘图标菜单条目列表。
    fn tray_menu_items(
        dock_visible: bool,
        topbar_visible: bool,
        taskbar_label: &'static str,
        startup_item: MenuItem,
    ) -> Vec<MenuItem> {
        vec![
            MenuItem::normal(M_SETTINGS, "WinDock 设置"),
            MenuItem::sep(),
            MenuItem::normal(M_TOGGLE_DOCK, if dock_visible { "隐藏 Dock" } else { "显示 Dock" }),
            MenuItem::normal(M_TOGGLE_TOPBAR, if topbar_visible { "隐藏顶部栏" } else { "显示顶部栏" }),
            MenuItem::normal(M_TOGGLE_TASKBAR, taskbar_label),
            MenuItem::sep(),
            startup_item,
            MenuItem::sep(),
            MenuItem::normal(M_RESTART_APP, "重启 WinDock"),
            MenuItem::danger(M_EXIT, "退出 WinDock"),
        ]
    }

    fn product_menu(&mut self) {
        let pt = cursor_pos();
        self.product_menu_at(pt.x, pt.y);
    }

    fn product_menu_at(&mut self, x: i32, y: i32) {
        let v = Self::product_menu_items(self.dock_visible, self.topbar_visible, self.taskbar_menu_label());
        self.popup_at(v, MenuCtx::None, x, y);
    }

    // ---------- 消息入口 ----------

    pub fn on_monitor_event(&mut self) {
        let prev_fg = self.snap.foreground;
        self.refresh_monitors();
        self.update_monitor_snapshot();
        if self.snap.foreground != prev_fg && self.snap.foreground != 0 {
            let fg_pid = taskbar::window_pid(HWND(self.snap.foreground as *mut _));
            if fg_pid != 0 {
                let fg_hwnd = Some(self.snap.foreground);
                let attention_on = self.config.topbar.tray_attention && self.topbar_visible;
                let mut stopped = false;
                if attention_on && self.tray_icons.has_active_flashes() {
                    // 只停精确命中的实例，避免同名多开实例被一起取消。
                    for key in self.seen_instance_keys(fg_pid, fg_hwnd) {
                        stopped |= self.tray_icons.stop_flash(&key);
                    }
                }
                if stopped {
                    self.schedule_tray_flash();
                    self.repaint_tray_frames();
                }
                // 轮询兜底通道：钩子漏报时也要重抓像素并学习基线，覆盖 Alt+Tab 等任意激活路径。
                // 必须在"是否有活动闪烁"门禁之外——读完消息后学习新基线多数发生在无闪烁时。
                self.mark_pending_learn(fg_pid, fg_hwnd);
                self.force_tray_icon_refresh();
            }
        }
        self.refresh_entries();
        self.sync_shelf_items();
        self.on_state_changed();
        self.dismiss_overlays_on_foreground_change();
        self.ensure_frame();
        // 安排 200ms 尾随状态复查，确保 Win+D 还原动画结束后前台与最大化态完整同步
        unsafe {
            let _ = SetTimer(self.hwnd, TIMER_MONITOR_SETTLE, 200, None);
        }
    }

    /// 仅传递正在让位的顶栏记录，避免把其他屏幕上的普通窗口当作远控。
    fn refresh_monitors(&mut self) -> bool {
        let mut released = Vec::new();
        for bar in &mut self.topbars {
            let Some(old) = bar.released_top else { continue };
            // 窗口已向上扩展后不再沿用旧边界，用户随后还原到原尺寸也能退出让位。
            let rect = monitor::visible_window_rect(HWND(old.hwnd as *mut _));
            if rect.top < old.work.top {
                bar.released_top = None;
            } else {
                released.push(old);
            }
        }
        monitor::refresh_with_released(released)
    }

    /// 真正切换外部窗口时放弃旧画面。Explorer 为采样临时接管焦点的情况已在快照层过滤。
    fn update_monitor_snapshot(&mut self) {
        let next = monitor::snapshot();
        if self.snap.foreground != next.foreground {
            // 独立预览窗关闭后，底层最大化窗口可能一直是融合目标；回到前台也要重新取色。
            for bar in &mut self.topbars {
                if bar.tracks_foreground(next.foreground) {
                    bar.color_dirty = true;
                }
            }
            if let Some(TrayWork::Refresh { cancel, .. }) = &self.tray_work {
                cancel.cancel();
            }
        }
        self.snap = next;
    }

    fn notify_tray(&self, text: &str) {
        let mut info = [0u16; 256];
        fill_buf(&mut info, text);
        let mut title = [0u16; 64];
        fill_buf(&mut title, "WinDock");
        let data = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: 1,
            uFlags: NIF_INFO,
            szInfo: info,
            szInfoTitle: title,
            dwInfoFlags: NIIF_INFO,
            ..Default::default()
        };
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &data);
        }
    }

    pub fn on_tray(&mut self, msg: u32) {
        if msg != WM_RBUTTONUP && msg != WM_LBUTTONUP {
            return;
        }
        use crate::startup::StartupState;
        let startup_st = crate::startup::state();
        let startup_item = match startup_st {
            StartupState::Enabled => MenuItem::checked(M_STARTUP, "开机自启", true),
            StartupState::DisabledBySystem => MenuItem::normal(M_STARTUP, "开机自启（已被任务管理器禁用）"),
            StartupState::Off => MenuItem::normal(M_STARTUP, "开机自启"),
        };
        let v = Self::tray_menu_items(
            self.dock_visible,
            self.topbar_visible,
            self.taskbar_menu_label(),
            startup_item,
        );
        self.popup(v, MenuCtx::None);
    }

    pub fn on_menu(&mut self, id: usize) {
        let ctx = self.menu_ctx.clone();
        match id {
            M_SETTINGS => self.open_settings(None),
            M_ABOUT => self.open_settings(Some(crate::settings::Page::About)),
            M_TOGGLE_DOCK => self.toggle_dock(),
            M_TOGGLE_TOPBAR => self.toggle_topbar(),
            M_TOGGLE_TASKBAR => self.toggle_taskbar(),
            M_RESTART_APP => self.restart(),
            M_EXIT => self.quit(),
            M_LOCK => {
                let _ = crate::win32::open_shell_path("open", "rundll32.exe", Some("user32.dll,LockWorkStation"));
            }
            M_SLEEP => {
                unsafe {
                    let _ = windows::Win32::System::Power::SetSuspendState(false, true, false);
                }
            }
            M_RESTART => {
                let _ = crate::win32::open_shell_path("open", "shutdown.exe", Some("/r /t 0"));
            }
            M_SHUTDOWN => {
                let _ = crate::win32::open_shell_path("open", "shutdown.exe", Some("/s /t 0"));
            }
            M_TASKMGR => {
                let _ = crate::win32::open_shell_path("open", "taskmgr.exe", None);
            }
            M_STARTUP => self.toggle_startup(),
            M_TRASH_OPEN => items::open_recycle_bin(),
            M_TRASH_EMPTY => {
                // 多屏 Dock 共用同一清空操作，避免重复启动系统对话框。
                if self.trash_empty_worker.is_none() {
                    match items::spawn_empty_recycle_bin() {
                        Ok(worker) => self.trash_empty_worker = Some(worker),
                        Err(e) => crate::log::log(&format!("无法启动回收站清空线程: {e}")),
                    }
                }
            }
            M_FUNC_OPEN..=M_FUNC_UNPIN => self.dock_func_menu_action(id, ctx),
            M_APP_OPEN..=M_APP_CLOSE_WINDOWS => self.dock_menu_action(id, ctx),
            M_FG_MIN..=M_FG_RIGHT_HALF => {
                if let MenuCtx::Foreground(h) = ctx {
                    self.foreground_action(HWND(h as *mut _), id);
                }
            }
            M_SHOW_DESKTOP => {
                // 最小化当前已枚举的所有普通应用窗口，等效显示桌面
                let snap = monitor::snapshot();
                for w in snap.windows {
                    if !w.minimized {
                        unsafe {
                            let _ = ShowWindow(w.hwnd, SW_MINIMIZE);
                        }
                    }
                }
            }
            M_OPEN_FILE_MANAGER => {
                let _ = crate::win32::open_shell_path("open", "explorer.exe", Some("shell:MyComputerFolder"));
            }
            M_OPEN_TERMINAL => {
                if !crate::win32::open_shell_path("open", "wt.exe", None) {
                    let _ = crate::win32::open_shell_path("open", "powershell.exe", None);
                }
            }
            M_OPEN_BASE..=M_OPEN_LAST => {
                let shell = [
                    "shell:MyComputerFolder",
                    "shell:Desktop",
                    "shell:Downloads",
                    "shell:Personal",
                    "shell:RecycleBinFolder",
                    "ms-settings:",
                ][(id - M_OPEN_BASE) % 6];
                let _ = crate::win32::open_shell_path("open", "explorer.exe", Some(shell));
            }
            _ => {}
        }
    }

    fn foreground_action(&mut self, hwnd: HWND, id: usize) {
        unsafe {
            match id {
                M_FG_MIN => {
                    let _ = ShowWindow(hwnd, SW_MINIMIZE);
                }
                M_FG_MAX => {
                    let _ = ShowWindow(hwnd, if IsZoomed(hwnd).as_bool() { SW_RESTORE } else { SW_MAXIMIZE });
                }
                M_FG_CENTER => {
                    if IsZoomed(hwnd).as_bool() {
                        let _ = ShowWindow(hwnd, SW_RESTORE);
                    }
                    let mut r = RECT::default();
                    if GetWindowRect(hwnd, &mut r).is_ok() {
                        if let Some(mon) = crate::win32::monitor_of_window(hwnd) {
                            let w = r.right - r.left;
                            let h = r.bottom - r.top;
                            let x = mon.work.left + ((mon.work.right - mon.work.left - w) / 2).max(0);
                            let y = mon.work.top + ((mon.work.bottom - mon.work.top - h) / 2).max(0);
                            let _ = SetWindowPos(hwnd, None, x, y, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
                        }
                    }
                }
                M_FG_LEFT_HALF | M_FG_RIGHT_HALF => {
                    if IsZoomed(hwnd).as_bool() {
                        let _ = ShowWindow(hwnd, SW_RESTORE);
                    }
                    if let Some(mon) = crate::win32::monitor_of_window(hwnd) {
                        let half_w = (mon.work.right - mon.work.left) / 2;
                        let h = mon.work.bottom - mon.work.top;
                        let x = if id == M_FG_LEFT_HALF { mon.work.left } else { mon.work.left + half_w };
                        let _ = SetWindowPos(hwnd, None, x, mon.work.top, half_w, h, SWP_NOZORDER | SWP_NOACTIVATE);
                    }
                }
                _ => {
                    let _ = PostMessageW(hwnd, WM_CLOSE, WPARAM(0), LPARAM(0));
                }
            }
        }
    }

    fn dock_menu_action(&mut self, id: usize, ctx: MenuCtx) {
        let MenuCtx::DockEntry(di, i) = ctx else { return };
        let Some(e) = self
            .docks
            .get(di)
            .or_else(|| self.docks.first())
            .and_then(|d| d.entries.apps.get(i))
            .cloned()
        else {
            return;
        };
        if e.id == "special:launchpad" {
            if id == M_APP_OPEN {
                items::toggle_launchpad(&self.config.general.winlaunchpad_path);
            }
            return;
        }
        let item = e.pinned.and_then(|p| self.pinned_item(p));
        match id {
            M_APP_OPEN => self.open_dock_entry(di, i, false),
            // 显式新建保留原有启动语义，绕过窗口和托盘恢复。
            M_APP_NEW => {
                if let Some(it) = &item {
                    items::launch_item(it);
                } else if let Some(exe) = &e.running_exe {
                    let _ = crate::win32::open_shell_path("open", exe, None);
                }
            }
            M_APP_ADMIN => {
                if let Some(it) = &item {
                    items::run_as_admin(it);
                }
            }
            M_APP_LOCATION => {
                if let Some(it) = &item {
                    items::open_file_location(it);
                }
            }
            M_APP_PIN => {
                // 优先读取运行态保留的真实大小写 exe 路径，避免固定项存入全小写路径与名称。
                let target = item.as_ref().map(|it| it.target.clone()).or_else(|| {
                    e.running_exe.as_ref().map(|key| {
                        crate::monitor::running_apps()
                            .into_iter()
                            .find(|a| a.key == *key)
                            .map(|a| a.exe)
                            .unwrap_or_else(|| crate::win32::real_path_case(key))
                    })
                });
                if let Some(t) = target {
                    if let Some(it) = items::item_from_path_with_hint(&t, Some(&e.label)) {
                        items::add_pinned(&mut self.dock_items, it);
                        self.after_items_change();
                    }
                }
            }
            M_APP_UNPIN => {
                items::remove_pinned(&mut self.dock_items, &e.id);
                self.after_items_change();
            }
            // 逐个请求关闭窗口，后台进程是否保留由应用决定。
            M_APP_CLOSE_WINDOWS => {
                for w in &e.windows {
                    items::close_window(HWND(w.0 as *mut _));
                }
            }
            _ => {}
        }
    }

    fn after_items_change(&mut self) {
        let _ = self.store.save_dock_items(&self.dock_items);
        self.refresh_entries();
    }

    fn foreground_window(&self) -> Option<HWND> {
        let h = HWND(self.snap.foreground as *mut _);
        if h.0.is_null() || is_desktop_class(&class_name(h)) {
            None
        } else {
            Some(h)
        }
    }

    // ---------- Dock 事件 ----------

    fn dock_index(&self, hwnd: HWND) -> Option<usize> {
        self.docks.iter().position(|d| d.hwnd_overlay == hwnd || d.hwnd_trigger == hwnd)
    }

    pub fn dock_mouse_move(&mut self, hwnd: HWND, x: f32, y: f32) {
        let Some(i) = self.dock_index(hwnd) else { return };
        // Dock 放大动画与交互优先于后台托盘采样，右键和悬停详情仍照常处理。
        self.cancel_background_tray_refresh();
        self.mouse_in_dock = true;
        self.hide_at = None;
        self.edge_since = None;
        let mut render_now = false;
        let mut started_drag = false;
        let mut next_hover: Option<Option<usize>> = None;
        {
            let dock = &mut self.docks[i];
            dock.mouse = (x, y);
            dock.mouse_in = true;
            // 按住固定应用拖动超过阈值后自动启动拖拽排序/拖出移除
            if dock.drag.is_none() {
                if let Some((pi, px, py)) = dock.press {
                    let dist = ((x - px).powi(2) + (y - py).powi(2)).sqrt();
                    let is_pinned = dock.entries.apps.get(pi).and_then(|e| e.pinned).is_some();
                    if is_pinned && dist >= 5.0 * dock.dpi_scale() {
                        dock.begin_drag(pi, px, py, x, y);
                        started_drag = true;
                    }
                }
            }
            if dock.drag.is_some() {
                dock.update_drag(x, y);
                // 拖拽期间立即刷新分层窗口，规避 16ms 帧定时器节流导致的拖影滞后
                if dock.last_drag_render.is_none_or(|t| t.elapsed() >= Duration::from_millis(4)) {
                    dock.last_drag_render = Some(Instant::now());
                    render_now = true;
                }
            } else {
                let hit = dock.hit(x, y);
                if hit != dock.hover {
                    dock.hover = hit;
                    dock.hover_since = hit.map(|_| Instant::now());
                    if hit.is_none() {
                        dock.tooltip_visible = false;
                    }
                    dock.dirty = true;
                    next_hover = Some(hit);
                }
            }
        }
        if started_drag {
            self.preview_suppressed_hover = None;
            self.close_window_preview();
        } else if let Some(hit) = next_hover {
            if self.preview_suppressed_hover.is_some_and(|(di, hi)| di == i && hit != Some(hi)) {
                self.preview_suppressed_hover = None;
            }
        }
        if render_now {
            self.render_dock(i);
        }
        self.ensure_frame();
    }

    pub fn dock_mouse_leave(&mut self, hwnd: HWND) {
        let Some(i) = self.dock_index(hwnd) else { return };
        self.cancel_background_tray_refresh();
        if self.preview_suppressed_hover.is_some_and(|(di, _)| di == i) {
            self.preview_suppressed_hover = None;
        }
        {
            let dock = &mut self.docks[i];
            dock.mouse_in = false;
            dock.hover = None;
            dock.tooltip_visible = false;
            dock.hover_since = None;
            dock.dirty = true;
            if dock.drag.is_none() {
                dock.press = None;
            }
        }
        if !self.window_preview.visible && !self.context_menu.visible {
            self.mouse_in_dock = false;
            if self.dock_revealed {
                self.hide_at = Some(Instant::now());
            }
        }
        self.ensure_frame();
    }

    pub fn dock_lbutton_down(&mut self, hwnd: HWND, x: f32, y: f32) {
        let Some(i) = self.dock_index(hwnd) else { return };
        self.cancel_background_tray_refresh();
        let hit = self.docks[i].hit(x, y);
        // 若正在展示该多窗口应用的预览浮窗，按下时先保留它（悬停态可无闪烁升级，单击态可在抬起时切换收起）
        let keep_preview = hit.is_some_and(|hi| {
            self.window_preview.matches_target(i, hi)
                && self.docks[i]
                    .entries
                    .apps
                    .get(hi)
                    .is_some_and(|e| e.windows.len() > 1)
        });
        if !keep_preview {
            self.close_window_preview();
        }
        {
            let dock = &mut self.docks[i];
            dock.press = hit.map(|h| (h, x, y));
            dock.dirty = true;
        }
        self.ensure_frame();
    }

    pub fn dock_lbutton_up(&mut self, hwnd: HWND, x: f32, y: f32) {
        let Some(i) = self.dock_index(hwnd) else { return };
        let (drag, press, hit) = {
            let dock = &mut self.docks[i];
            if dock.drag.is_some() {
                dock.update_drag(x, y);
            }
            let hit = dock.hit(x, y);
            (dock.drag.take(), dock.press.take(), hit)
        };
        // 先读出拖拽状态，再在激活外部应用前归还捕获，避免新窗口收到点击时仍由 Dock 接管鼠标。
        unsafe {
            if windows::Win32::UI::Input::KeyboardAndMouse::GetCapture() == hwnd {
                let _ = windows::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture();
            }
        }
        if let Some(d) = drag {
            let entry = self.docks[i].entries.apps.get(d.from).cloned();
            if let Some(e) = entry.filter(|e| e.pinned.is_some()) {
                if d.remove {
                    self.docks[i].slot_draw_x.clear();
                    self.docks[i].drop_settle = false;
                    items::remove_pinned(&mut self.dock_items, &e.id);
                    self.after_items_change();
                } else if let Some(target) = d.target {
                    let pinned = crate::dock::pinned_app_indices(&self.docks[i].entries.apps);
                    if let (Some(pf), Some(pt)) = (
                        pinned.iter().position(|&k| k == d.from),
                        pinned.iter().position(|&k| k == target),
                    ) {
                        let drop_gx = d.x + d.grab_dx;
                        self.docks[i].prepare_drop_settle(d.from, target, drop_gx);
                        let mut ordered_ids: Vec<String> = pinned
                            .iter()
                            .filter_map(|&k| self.docks[i].entries.apps.get(k).map(|x| x.id.clone()))
                            .collect();
                        if pf < ordered_ids.len() && pt < ordered_ids.len() && pf != pt {
                            let moved = ordered_ids.remove(pf);
                            ordered_ids.insert(pt, moved);
                            if items::reorder_app_entries(&mut self.dock_items, &ordered_ids) {
                                self.after_items_change();
                            }
                        }
                    }
                }
            }
            self.render_dock(i);
        } else if let Some((pi, _, _)) = press {
            if hit == Some(pi) {
                self.activate_entry_on_dock(i, pi);
            }
        }
        self.ensure_frame();
    }

    pub fn dock_rbutton_up(&mut self, hwnd: HWND, x: f32, y: f32) {
        let Some(i) = self.dock_index(hwnd) else { return };
        self.cancel_background_tray_refresh();
        let hit = self.docks[i].hit(x, y);
        match hit {
            None => self.product_menu(),
            Some(h) => {
                let n = self.docks[i].entries.apps.len();
                if h < n {
                    self.dock_app_menu(i, h);
                } else {
                    match self.docks[i].func_kind(h) {
                        Some(FuncKind::Trash) => self.popup(
                            vec![
                                MenuItem::normal(M_TRASH_OPEN, "打开回收站").with_icon(icon::FOLDER),
                                MenuItem::danger(M_TRASH_EMPTY, "清空回收站").with_icon(icon::DELETE),
                            ],
                            MenuCtx::None,
                        ),
                        Some(FuncKind::Folder(_)) => self.dock_func_menu(h - n),
                        _ => self.run_func(h - n),
                    }
                }
            }
        }
    }

    fn dock_func_menu(&mut self, func_idx: usize) {
        let Some(FuncKind::Folder(pinned_idx)) =
            self.docks.first().and_then(|d| d.entries.right.get(func_idx)).map(|f| f.kind.clone())
        else {
            return;
        };
        if self.pinned_item(pinned_idx).is_none() {
            return;
        }
        self.popup(
            vec![
                MenuItem::normal(M_FUNC_OPEN, "打开").with_icon(icon::FOLDER),
                MenuItem::normal(M_FUNC_LOCATION, "打开所在位置").with_icon(icon::LOCATION),
                MenuItem::sep(),
                MenuItem::normal(M_FUNC_UNPIN, "取消固定到 Dock").with_icon(icon::UNPIN),
            ],
            MenuCtx::DockFunc(pinned_idx),
        );
    }

    fn dock_func_menu_action(&mut self, id: usize, ctx: MenuCtx) {
        let MenuCtx::DockFunc(pinned_idx) = ctx else { return };
        let Some(it) = self.pinned_item(pinned_idx) else { return };
        match id {
            M_FUNC_OPEN => items::open_folder(&it.target),
            M_FUNC_LOCATION => items::open_file_location(&it),
            M_FUNC_UNPIN => {
                items::remove_pinned(&mut self.dock_items, &it.id);
                self.after_items_change();
            }
            _ => {}
        }
    }

    fn dock_app_menu(&mut self, dock_idx: usize, i: usize) {
        let Some(e) = self
            .docks
            .get(dock_idx)
            .or_else(|| self.docks.first())
            .and_then(|d| d.entries.apps.get(i))
            .cloned()
        else {
            return;
        };
        if e.id == "special:launchpad" {
            self.popup(vec![MenuItem::normal(M_APP_OPEN, "打开启动台").with_icon(icon::GRID)], MenuCtx::DockEntry(dock_idx, i));
            return;
        }
        let mut v = vec![MenuItem::normal(M_APP_OPEN, "打开").with_icon(icon::OPEN)];
        if e.pinned.is_some() || e.running_exe.is_some() {
            v.push(MenuItem::normal(M_APP_NEW, "新建窗口").with_icon(icon::NEW_WINDOW));
        }
        if e.pinned.is_some() {
            v.push(MenuItem::normal(M_APP_ADMIN, "以管理员身份运行").with_icon(icon::SHIELD));
            v.push(MenuItem::normal(M_APP_LOCATION, "打开所在位置").with_icon(icon::LOCATION));
        }
        v.push(MenuItem::sep());
        if e.pinned.is_some() {
            v.push(MenuItem::normal(M_APP_UNPIN, "取消固定到 Dock").with_icon(icon::UNPIN));
        } else {
            v.push(MenuItem::normal(M_APP_PIN, "固定到 Dock").with_icon(icon::PIN));
        }
        if !e.windows.is_empty() {
            v.push(MenuItem::sep());
            v.push(MenuItem::danger(M_APP_CLOSE_WINDOWS, format!("关闭「{}」窗口", e.label)).with_icon(icon::CLOSE));
        }
        self.popup(v, MenuCtx::DockEntry(dock_idx, i));
    }

    pub fn dock_capture_lost(&mut self, hwnd: HWND) {
        let Some(i) = self.dock_index(hwnd) else { return };
        self.docks[i].drag = None;
        self.docks[i].press = None;
        self.docks[i].drop_settle = false;
        self.docks[i].slot_draw_x.clear();
        self.docks[i].dirty = true;
        self.ensure_frame();
    }

    pub fn dock_edge_hovered(&mut self, hwnd: HWND) {
        // 忽略关闭触发窗前已经排队的鼠标消息。
        if !self.dock_index(hwnd).is_some_and(|i| self.dock_state(i).1) {
            return;
        }
        self.cancel_background_tray_refresh();
        if self.edge_since.is_none() {
            self.edge_since = Some(Instant::now());
        }
        self.ensure_frame();
    }

    pub fn dock_edge_left(&mut self, _hwnd: HWND) {
        self.edge_since = None;
        if self.dock_revealed && !self.mouse_in_dock {
            self.hide_at = Some(Instant::now());
        }
        self.ensure_frame();
    }

    fn dock_drop_action_at(&self, dock_idx: usize, sx: i32, sy: i32, files: &[String]) -> DockDropAction {
        let dock = &self.docks[dock_idx];
        let in_zone = dock.in_drop_zone(sx, sy);
        if !in_zone || files.is_empty() {
            return DockDropAction::Reject;
        }
        let x = (sx - dock.win_rect.left) as f32;
        let y = (sy - dock.win_rect.top) as f32;
        let hit = dock.hit(x, y);
        let n = dock.entries.apps.len();
        let hit_app_idx = hit.filter(|&h| h < n);
        let hit_kind = hit.and_then(|h| dock.func_kind(h));
        let hit_is_trash = matches!(hit_kind, Some(FuncKind::Trash));
        let hit_is_blocked_slot = hit_app_idx.is_some_and(|h| dock.entries.apps[h].id == "special:launchpad")
            || matches!(hit_kind, Some(FuncKind::Settings) | Some(FuncKind::Launchpad));
        let kinds: Vec<DropPathKind> = files.iter().map(|f| classify_drop_path(f)).collect();
        plan_dock_drop(
            in_zone,
            dock.in_right_drop_zone(sx, sy),
            hit_is_trash,
            hit_app_idx,
            hit_is_blocked_slot,
            &kinds,
        )
    }

    fn open_files_with_entry(&self, entry_idx: usize, files: &[String]) {
        let Some(e) = self.docks.first().and_then(|d| d.entries.apps.get(entry_idx)).cloned() else {
            return;
        };
        if e.id == "special:launchpad" || files.is_empty() {
            return;
        }
        let item = e.pinned.and_then(|p| self.pinned_item(p));
        let exe = if let Some(it) = &item {
            if it.kind == "uwp" {
                return;
            }
            items::resolve_item_exe(it)
        } else if let Some(key) = &e.running_exe {
            crate::monitor::running_apps()
                .into_iter()
                .find(|a| a.key == *key)
                .map(|a| a.exe)
                .unwrap_or_else(|| crate::win32::real_path_case(key))
        } else {
            return;
        };
        if exe.is_empty() {
            return;
        }
        let params = files
            .iter()
            .map(|f| format!("\"{}\"", crate::win32::real_path_case(f)))
            .collect::<Vec<_>>()
            .join(" ");
        let _ = crate::win32::open_shell_path("open", &exe, Some(&params));
    }

    pub fn dock_external_drag(
        &mut self,
        hwnd: HWND,
        sx: i32,
        sy: i32,
        files: &[String],
    ) -> windows::Win32::System::Ole::DROPEFFECT {
        use windows::Win32::System::Ole::{DROPEFFECT_COPY, DROPEFFECT_LINK, DROPEFFECT_MOVE, DROPEFFECT_NONE};
        let Some(i) = self.dock_index(hwnd) else {
            return DROPEFFECT_NONE;
        };
        let action = self.dock_drop_action_at(i, sx, sy, files);
        // 仅在光标进入可见胶囊拖放区后才置位悬停与阻止自动隐藏，避免上方透明留白误吸拖放。
        let in_zone = self.docks[i].in_drop_zone(sx, sy);
        self.mouse_in_dock = in_zone;
        if in_zone {
            self.hide_at = None;
        }
        self.ensure_frame();
        match action {
            DockDropAction::Reject => DROPEFFECT_NONE,
            DockDropAction::MoveToTrash => DROPEFFECT_MOVE,
            DockDropAction::OpenWithApp(_) => DROPEFFECT_COPY,
            DockDropAction::PinToRight | DockDropAction::PinAppsOrFolders => DROPEFFECT_LINK | DROPEFFECT_COPY,
        }
    }

    pub fn dock_external_drag_leave(&mut self, hwnd: HWND) {
        if self.dock_index(hwnd).is_some() {
            self.mouse_in_dock = false;
            if self.dock_revealed {
                self.hide_at = Some(Instant::now());
            }
            self.ensure_frame();
        }
    }

    pub fn dock_external_drop(
        &mut self,
        hwnd: HWND,
        sx: i32,
        sy: i32,
        files: Vec<String>,
    ) -> windows::Win32::System::Ole::DROPEFFECT {
        use windows::Win32::System::Ole::{DROPEFFECT_COPY, DROPEFFECT_MOVE, DROPEFFECT_NONE};
        self.mouse_in_dock = false;
        let Some(i) = self.dock_index(hwnd) else {
            return DROPEFFECT_NONE;
        };
        let action = self.dock_drop_action_at(i, sx, sy, &files);
        let effect = match action {
            DockDropAction::Reject => DROPEFFECT_NONE,
            DockDropAction::MoveToTrash => {
                if items::move_to_recycle_bin(&files) {
                    self.trash_full = true;
                }
                DROPEFFECT_MOVE
            }
            DockDropAction::OpenWithApp(app_idx) => {
                self.open_files_with_entry(app_idx, &files);
                DROPEFFECT_COPY
            }
            DockDropAction::PinToRight | DockDropAction::PinAppsOrFolders => {
                let allow_plain = matches!(action, DockDropAction::PinToRight);
                let mut changed = false;
                for f in &files {
                    if !allow_plain && classify_drop_path(f) == DropPathKind::PlainFile {
                        continue;
                    }
                    if let Some(it) = items::item_from_path(f) {
                        let norm = it.target.to_lowercase();
                        let duplicate = self
                            .dock_items
                            .items
                            .iter()
                            .any(|existing| existing.kind == it.kind && existing.target.to_lowercase() == norm);
                        if !duplicate {
                            items::add_pinned(&mut self.dock_items, it);
                            changed = true;
                        }
                    }
                }
                if changed {
                    self.after_items_change();
                }
                if changed { DROPEFFECT_COPY } else { DROPEFFECT_NONE }
            }
        };
        self.ensure_frame();
        effect
    }

    fn activate_entry_on_dock(&mut self, dock_idx: usize, i: usize) {
        self.open_dock_entry(dock_idx, i, true);
    }

    /// Dock、顶部栏和窗口预览都按实时状态执行切换，恢复操作由同一个等待入口收尾。
    fn switch_app_window(&mut self, hwnd: HWND, toggle: bool, restore_if_hidden: bool) {
        self.cancel_background_tray_refresh();
        let foreground = unsafe { GetForegroundWindow() };
        self.pending_window_restore = None;
        if toggle && items::window_is_active(hwnd, foreground) {
            items::minimize_window(hwnd);
        } else if items::activate_window(hwnd, restore_if_hidden) {
            self.pending_window_restore = Some(PendingWindowRestore {
                hwnd,
                pid: taskbar::window_pid(hwnd),
                foreground,
                input_sequence: None,
                input_tick: crate::topbar::tray_popup::last_input_tick(),
                started: Instant::now(),
                retried: false,
            });
        }
        self.sync_overlay_hooks();
        if let Some(pending) = &mut self.pending_window_restore {
            pending.input_sequence = tray_input_sequence();
            unsafe { let _ = SetTimer(self.hwnd, TIMER_WINDOW_RESTORE, 20, None); }
        } else {
            unsafe { let _ = KillTimer(self.hwnd, TIMER_WINDOW_RESTORE); }
        }
    }

    /// 等候异步显示完成。只有原窗口仍匹配，且用户没有开始下一次操作时才请求前台。
    fn complete_window_restore(&mut self) {
        let Some(pending) = self.pending_window_restore.take() else {
            unsafe { let _ = KillTimer(self.hwnd, TIMER_WINDOW_RESTORE); }
            return;
        };
        let input_unchanged = pending.input_sequence.zip(tray_input_sequence())
            .map_or_else(|| pending.input_tick == crate::topbar::tray_popup::last_input_tick(), |(a, b)| a == b);
        let foreground = unsafe { GetForegroundWindow() };
        let active = items::window_is_active(pending.hwnd, foreground);
        let unchanged_foreground = foreground == pending.foreground || foreground.0.is_null()
            || monitor::is_transient_tray_or_popup_class(&class_name(foreground));
        if input_unchanged && (active || unchanged_foreground)
            && taskbar::window_pid(pending.hwnd) == pending.pid && pending.pid != 0
        {
            if unsafe { IsWindowVisible(pending.hwnd).as_bool() && !IsIconic(pending.hwnd).as_bool() } {
                items::activate_visible_window(pending.hwnd);
            } else if pending.started.elapsed() < Duration::from_millis(1200) {
                let mut pending = pending;
                // 个别窗口会异步处理显示请求。仅在仍是最小化时补发一次原生还原命令。
                if !pending.retried && pending.started.elapsed() >= Duration::from_millis(150)
                    && unsafe { IsIconic(pending.hwnd).as_bool() }
                {
                    let _ = unsafe { PostMessageW(pending.hwnd, WM_SYSCOMMAND, WPARAM(SC_RESTORE as usize), LPARAM(0)) };
                    pending.retried = true;
                }
                self.pending_window_restore = Some(pending);
                return;
            }
        }
        unsafe { let _ = KillTimer(self.hwnd, TIMER_WINDOW_RESTORE); }
        self.sync_overlay_hooks();
    }

    /// 左键和「打开」共用现有窗口、后台托盘与正常启动的顺序。
    fn open_dock_entry(&mut self, dock_idx: usize, i: usize, toggle: bool) {
        let di = if dock_idx < self.docks.len() { dock_idx } else { 0 };
        let Some(dock) = self.docks.get(di) else { return };
        let n = dock.entries.apps.len();
        if i >= n {
            self.run_func(i - n);
            return;
        }
        let Some(e) = dock.entries.apps.get(i).cloned() else { return };
        if e.id == "special:launchpad" {
            items::toggle_launchpad(&self.config.general.winlaunchpad_path);
            return;
        }
        // 关闭窗口的 WinEvent 可能还在队列中，点击时核对当前可见状态。
        let windows: Vec<_> = e.windows.iter().filter(|(handle, _)| unsafe {
            IsWindowVisible(HWND(*handle as *mut _)).as_bool()
        }).collect();
        match windows.len() {
            1 => {
                let target = HWND(windows[0].0 as *mut _);
                self.switch_app_window(target, toggle, false);
            }
            0 => {
                let pinned = e.pinned.and_then(|p| self.pinned_item(p));
                let exe = e.running_exe.or_else(|| pinned.as_ref().map(items::resolve_item_exe)).unwrap_or_default();
                let open = DockOpen { exe: taskbar::canonical_exe_lower(&exe), pinned };
                if !open.exe.is_empty() {
                    self.invoke_tray(TrayClick {
                        target: TrayClickTarget::Dock(open), anchor: None, owner: dock.hwnd_overlay, is_popover: false,
                    });
                } else {
                    open.launch();
                }
            }
            _ => {
                // 多窗口应用左键单击直接展示与悬停一致的实时预览浮窗；若已由单击固定展开则再次点击收起
                if toggle && self.window_preview.matches_target(di, i) && self.window_preview.pinned_by_click {
                    self.close_window_preview();
                    self.preview_suppressed_hover = Some((di, i));
                } else {
                    self.open_window_preview_for_entry(di, i, true);
                }
            }
        }
    }

    fn run_func(&mut self, k: usize) {
        let Some(kind) = self.docks.first().and_then(|d| d.entries.right.get(k)).map(|f| f.kind.clone()) else { return };
        match kind {
            FuncKind::Folder(idx) => {
                if let Some(it) = self.pinned_item(idx) {
                    items::open_folder(&it.target);
                }
            }
            FuncKind::Trash => items::open_recycle_bin(),
            FuncKind::Settings => self.open_settings(None),
            FuncKind::Launchpad => items::toggle_launchpad(&self.config.general.winlaunchpad_path),
        }
    }

    // ---------- 顶部栏事件 ----------

    fn topbar_index(&self, hwnd: HWND) -> Option<usize> {
        self.topbars.iter().position(|b| b.hwnd == hwnd)
    }

    fn popover_owner(&self, hwnd: HWND) -> Option<usize> {
        self.topbars.iter().position(|b| b.popover.as_ref().map(|p| p.hwnd) == Some(hwnd))
    }

    pub fn paint_topbar(&mut self, hwnd: HWND) {
        let Some(i) = self.topbar_index(hwnd) else { return };
        let t = &self.config.topbar;
        let a = &self.config.appearance;
        let icons = &self.tray_icons;
        let bar = &mut self.topbars[i];
        crate::topbar::render::paint(hwnd, bar, t, a, icons);
    }

    pub fn topbar_mouse_move(&mut self, hwnd: HWND, x: i32, y: i32) {
        let Some(i) = self.topbar_index(hwnd) else { return };
        // 合成光标移动不是用户输入：不得据此进入拖拽，否则抬起时会改写固定顺序。
        if crate::topbar::tray_popup::synthetic_cursor_active() {
            return;
        }
        let just_entered = !self.topbars[i].mouse_in;
        self.topbars[i].mouse_in = true;
        let mut start_drag = false;
        let mut paint_now = false;
        {
            let bar = &mut self.topbars[i];
            if let Some((pkey, px, py)) = bar.press_icon.clone() {
                if bar.drag.is_none() {
                    let dist = (((x - px).pow(2) + (y - py).pow(2)) as f32).sqrt();
                    if dist >= 4.0 * (bar.dpi as f32 / 96.0) && bar.begin_tray_drag(&pkey, px, x) {
                        bar.last_drag_paint = Some(Instant::now());
                        start_drag = true;
                        paint_now = true;
                    }
                }
            }
            if !start_drag && bar.drag.is_some() {
                bar.update_tray_drag(x);
                if bar.last_drag_paint.is_none_or(|t| t.elapsed() >= Duration::from_millis(4)) {
                    bar.last_drag_paint = Some(Instant::now());
                    paint_now = true;
                }
            }
        }
        if start_drag {
            self.tray_tip.clear(self.hwnd);
        }
        if self.topbars[i].drag.is_some() {
            if paint_now {
                let t = &self.config.topbar;
                let a = &self.config.appearance;
                let icons = &self.tray_icons;
                let bar = &mut self.topbars[i];
                crate::topbar::render::paint_immediate(hwnd, bar, t, a, icons);
            }
            self.ensure_frame();
            return;
        }
        if just_entered && self.topbars[i].press_icon.is_none() {
            self.sync_external_mouse_leave_for_topbar(hwnd, x);
        }
        let hit = self.topbars[i].hit_test(x, y);
        self.topbars[i].set_hover(hit);
        self.update_tray_tip(hwnd, x, y);
    }

    /// 清除顶部栏外部窗口离焦确认定时器；`only_bar` 为 `Some` 时仅清理匹配该顶部栏的待确认任务。
    fn clear_topbar_leave_sync(&mut self, only_bar: Option<HWND>) {
        if only_bar.is_some_and(|h| self.topbar_leave_sync.as_ref().is_none_or(|(bh, _)| *bh != h)) {
            return;
        }
        self.topbar_leave_sync = None;
        if !self.hwnd.0.is_null() {
            unsafe {
                let _ = KillTimer(self.hwnd, TIMER_TOPBAR_LEAVE_SYNC);
            }
        }
    }

    /// 光标从下方浏览器等应用滑入无焦点顶部栏时，向紧邻外部窗口补发鼠标离焦消息，
    /// 避免 Chromium 等应用因非客户区切换或 AppBar 边界漏收 `WM_MOUSELEAVE` 而残留标签预览弹窗。
    fn sync_external_mouse_leave_for_topbar(&mut self, hwnd: HWND, client_x: i32) {
        if crate::topbar::any_mouse_button_down() {
            return;
        }
        let pt = cursor_pos();
        if unsafe { WindowFromPoint(pt) } != hwnd {
            return;
        }
        let mut bar_rect = RECT::default();
        if unsafe { GetWindowRect(hwnd, &mut bar_rect) }.is_err() {
            return;
        }
        let screen_x = bar_rect.left + client_x;
        let targets = crate::topbar::collect_topbar_below_targets(bar_rect, screen_x, hwnd);
        if targets.is_empty() {
            self.clear_topbar_leave_sync(Some(hwnd));
            return;
        }
        crate::topbar::post_mouse_leave_to_targets(&targets);
        // 延迟 60ms 二次确认：规避 Win32 PostMessage 优先于外部窗口硬件输入队列中末帧 WM_MOUSEMOVE 的竞态
        self.topbar_leave_sync = Some((hwnd, targets.iter().map(|h| h.0 as isize).collect()));
        unsafe {
            let _ = SetTimer(self.hwnd, TIMER_TOPBAR_LEAVE_SYNC, 60, None);
        }
    }

    /// 60ms 后复核光标仍停留在顶部栏内，再补发一次外部窗口离焦消息确保彻底取消延迟预览计时器。
    fn confirm_external_mouse_leave_for_topbar(&mut self) {
        unsafe {
            let _ = KillTimer(self.hwnd, TIMER_TOPBAR_LEAVE_SYNC);
        }
        let Some((bar_hwnd, recorded)) = self.topbar_leave_sync.take() else { return };
        if crate::topbar::any_mouse_button_down() {
            return;
        }
        let Some(i) = self.topbar_index(bar_hwnd) else { return };
        let bar = &self.topbars[i];
        if !bar.mouse_in
            || !bar.visible
            || bar.hidden_by_fullscreen
            || bar.drag.is_some()
            || bar.press_icon.is_some()
        {
            return;
        }
        let pt = cursor_pos();
        if unsafe { WindowFromPoint(pt) } != bar_hwnd {
            return;
        }
        let mut bar_rect = RECT::default();
        if unsafe { GetWindowRect(bar_hwnd, &mut bar_rect) }.is_err() {
            return;
        }
        let mut targets: Vec<HWND> = recorded
            .into_iter()
            .map(|raw| HWND(raw as *mut _))
            .filter(|&h| h != bar_hwnd && crate::topbar::is_external_hover_leave_target(h))
            .collect();
        for h in crate::topbar::collect_topbar_below_targets(bar_rect, pt.x, bar_hwnd) {
            if !targets.contains(&h) {
                targets.push(h);
            }
        }
        if !targets.is_empty() {
            crate::topbar::post_mouse_leave_to_targets(&targets);
        }
    }

    /// 根据当前命中的格子提取实际托盘提示，而非替换成窗口的显示名称。
    fn resolve_tray_tip_target(
        topbars: &[TopBar],
        gate: &TrayTipGate,
        hwnd: HWND,
        x: i32,
        y: i32,
    ) -> (Option<TipTarget>, bool, bool, Option<String>) {
        let mut hidden_icon = false;
        let mut from_popover = false;
        let mut hovered_key: Option<String> = None;
        let target = if let Some(index) = topbars.iter().position(|b| b.hwnd == hwnd) {
            let bar = &topbars[index];
            match bar.hit_test(x, y) {
                Some(hit @ Hit::TrayIcon(_)) if bar.press_icon.is_none() && bar.drag.is_none() => {
                    let Hit::TrayIcon(key) = &hit else {
                        return (None, false, false, None);
                    };
                    hovered_key = Some(key.clone());
                    if gate.is_suppressed(hwnd, key) {
                        None
                    } else {
                        bar.tray_items.iter().find(|item| &item.key == key).and_then(|item| {
                            hidden_icon = item.overflow;
                            Some(TipTarget {
                                owner: hwnd,
                                key: key.clone(),
                                anchor: tray_anchor(hwnd, bar.rect_of(&hit)?)?,
                                dpi: bar.dpi,
                                text: item.hint().to_string(),
                                hidden_icon,
                            })
                        })
                    }
                }
                Some(Hit::Ime) if bar.press_icon.is_none() && bar.drag.is_none() && !bar.status.ime_tip.is_empty() => {
                    hovered_key = Some("__status_ime__".into());
                    bar.rect_of(&Hit::Ime)
                        .and_then(|rect| tray_anchor(hwnd, rect))
                        .map(|anchor| TipTarget {
                            owner: hwnd,
                            key: "__status_ime__".into(),
                            anchor,
                            dpi: bar.dpi,
                            text: bar.status.ime_tip.clone(),
                            hidden_icon: false,
                        })
                }
                _ => None,
            }
        } else {
            from_popover = true;
            topbars
                .iter()
                .position(|b| b.popover.as_ref().map(|p| p.hwnd) == Some(hwnd))
                .and_then(|index| topbars[index].popover.as_ref())
                .and_then(|p| {
                    if !p.is_open() || p.press.is_some() {
                        return None;
                    }
                    let index = p.index_at(x, y)?;
                    let item = p.items.get(index)?;
                    hovered_key = Some(item.key.clone());
                    if gate.is_suppressed(hwnd, &item.key) {
                        return None;
                    }
                    hidden_icon = item.overflow;
                    Some(TipTarget {
                        owner: hwnd,
                        key: item.key.clone(),
                        anchor: tray_anchor(hwnd, p.cell_rect(index)?)?,
                        dpi: p.dpi,
                        text: item.hint().to_string(),
                        hidden_icon,
                    })
                })
        };
        (target, from_popover, hidden_icon, hovered_key)
    }

    fn tray_item_screen_rect(&self, owner: HWND, key: &str) -> Option<RECT> {
        let local = if let Some(index) = self.topbar_index(owner) {
            self.topbars[index].rect_of(&Hit::TrayIcon(key.to_string()))?
        } else if let Some(index) = self.popover_owner(owner) {
            let p = self.topbars[index].popover.as_ref().filter(|p| p.is_open())?;
            let item_idx = p.items.iter().position(|it| it.key == key)?;
            p.cell_rect(item_idx)?
        } else {
            return None;
        };
        tray_anchor(owner, local)
    }

    /// 判断物理光标当前是否仍停留在指定顶部栏图标区域内。
    fn cursor_on_tray_item(&self, owner: HWND, key: &str) -> bool {
        let Some(rect) = self.tray_item_screen_rect(owner, key) else {
            return false;
        };
        let pt = cursor_pos();
        (rect.left..rect.right).contains(&pt.x) && (rect.top..rect.bottom).contains(&pt.y)
    }

    fn set_tray_context(&mut self, owner: HWND, key: String, is_popover: bool) {
        if let Some(prev) = self.tray_gate.context.take() {
            if prev.is_popover && (!is_popover || prev.owner != owner) {
                if let Some(index) = self.popover_owner(prev.owner) {
                    if let Some(p) = self.topbars[index].popover.as_mut() {
                        p.set_context_key(None);
                    }
                }
            }
        }
        unsafe {
            let _ = KillTimer(self.hwnd, TIMER_TRAY_CONTEXT);
        }
        self.tray_gate.context = Some(TrayContext {
            owner,
            key,
            is_popover,
            menu: None,
            anchor: None,
            settle_until: None,
        });
        self.sync_overlay_hooks();
    }

    fn clear_tray_context(&mut self) {
        let prev = self.tray_gate.context.take();
        unsafe {
            let _ = KillTimer(self.hwnd, TIMER_TRAY_CONTEXT);
        }
        if let Some(ctx) = prev {
            if ctx.is_popover {
                if let Some(index) = self.popover_owner(ctx.owner) {
                    if let Some(p) = self.topbars[index].popover.as_mut() {
                        p.set_context_key(None);
                    }
                }
            }
            self.flush_pending_color_samples();
            self.sync_overlay_hooks();
        }
    }

    fn update_tray_tip(&mut self, hwnd: HWND, x: i32, y: i32) {
        // 每次悬停更新前即时检查外部右键菜单是否已关闭，避免等待轮询定时器造成恢复延迟
        self.track_tray_context();
        let (mut target, _from_popover, _hidden_icon, hovered_key) =
            Self::resolve_tray_tip_target(&self.topbars, &self.tray_gate, hwnd, x, y);
        if self.status_panel.is_open()
            && target.as_ref().is_some_and(|t| t.key == "__status_ime__")
        {
            target = None;
        }
        self.tray_gate.update_hover(hwnd, hovered_key.as_deref());
        // 收纳格与顶部栏悬停均仅展示已同步提示内容，绝不静默触发展开原生折叠面板
        self.tray_tip.track(self.hwnd, target, self.config.appearance.is_dark());
    }

    fn refresh_tray_tip(&mut self) {
        let Some(owner) = self.tray_tip.owner() else { return };
        let mut point = POINT::default();
        let mut rect = RECT::default();
        if unsafe { GetCursorPos(&mut point).is_ok() && GetWindowRect(owner, &mut rect).is_ok() } {
            self.update_tray_tip(owner, point.x - rect.left, point.y - rect.top);
        }
    }

    pub fn topbar_mouse_leave(&mut self, hwnd: HWND) {
        self.clear_topbar_leave_sync(Some(hwnd));
        if self.tray_tip.owner() == Some(hwnd) {
            self.tray_tip.clear(self.hwnd);
        }
        // 忽略右键兜底归还光标期间滞后到达的 WM_MOUSELEAVE，仅在物理光标确实移出图标后解除抑制
        if self
            .tray_gate
            .suppressed
            .as_ref()
            .is_some_and(|(owner, key)| *owner == hwnd && !self.cursor_on_tray_item(*owner, key))
        {
            self.tray_gate.clear_suppressed();
        }
        let Some(i) = self.topbar_index(hwnd) else { return };
        self.topbars[i].mouse_in = false;
        if self.topbars[i].drag.is_none() {
            self.topbars[i].set_hover(None);
        }
    }

    pub fn topbar_lbutton_down(&mut self, hwnd: HWND, x: i32, y: i32) {
        self.tray_tip.clear(self.hwnd);
        self.tray_gate.clear_suppressed();
        let Some(i) = self.topbar_index(hwnd) else { return };
        if let Some(Hit::TrayIcon(key)) = self.topbars[i].hit_test(x, y) {
            // 合成光标移动期间不建立按下与捕获：
            // 否则合成鼠标事件会被顶栏吞掉（点击派发不出去），或被误判为拖拽。
            if crate::topbar::tray_popup::synthetic_cursor_active() {
                return;
            }
            // 只在上一次唤起尚未办完时合并快速重复点击。
            let now = Instant::now();
            let pending = matches!(self.tray_work, Some(TrayWork::Click { right: false, .. }))
                || self.pending_window_restore.as_ref().is_some_and(|pending| unsafe {
                    IsIconic(pending.hwnd).as_bool() || !IsWindowVisible(pending.hwnd).as_bool()
                });
            if pending && self.last_tray_click.as_ref().is_some_and(|(last_key, at)| last_key == &key
                && now.saturating_duration_since(*at) < TRAY_CLICK_DEBOUNCE)
            {
                return;
            }
            self.last_tray_click = Some((key.clone(), now));
            self.topbar_press_at = Some(now);
            self.topbars[i].press_icon = Some((key, x, y));
            unsafe {
                let _ = windows::Win32::UI::Input::KeyboardAndMouse::SetCapture(hwnd);
            }
            return;
        }
        self.topbar_click(hwnd, x, y, false);
    }

    pub fn topbar_lbutton_up(&mut self, hwnd: HWND, x: i32, y: i32) {
        let Some(i) = self.topbar_index(hwnd) else { return };
        // 合成光标操作期间到达的抬起不属于用户输入：只清理状态，绝不重排固定顺序。
        if crate::topbar::tray_popup::synthetic_cursor_active() {
            self.topbar_press_at = None;
            self.topbars[i].press_icon = None;
            self.topbars[i].drag = None;
            unsafe {
                if windows::Win32::UI::Input::KeyboardAndMouse::GetCapture() == hwnd {
                    let _ = windows::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture();
                }
            }
            return;
        }
        if self.topbars[i].drag.is_some() {
            self.topbars[i].update_tray_drag(x);
        }
        self.topbar_press_at = None;
        let press = self.topbars[i].press_icon.take();
        let drag = self.topbars[i].drag.take();
        unsafe {
            if windows::Win32::UI::Input::KeyboardAndMouse::GetCapture() == hwnd {
                let _ = windows::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture();
            }
        }
        if let Some(d) = drag {
            let drop_cx = (d.x + d.grab_dx) as f32;
            self.topbars[i].prepare_tray_drop_settle(&d.key, drop_cx);
            self.reorder_topbar_by_visual(i, &d.key, d.target_idx);
            let hit = self.topbars[i].hit_test(x, y);
            self.topbars[i].set_hover(hit);
            let t = &self.config.topbar;
            let a = &self.config.appearance;
            let icons = &self.tray_icons;
            crate::topbar::render::paint_immediate(hwnd, &mut self.topbars[i], t, a, icons);
            self.ensure_frame();
            return;
        }
        if let Some((pkey, _, _)) = press {
            if matches!(self.topbars[i].hit_test(x, y), Some(Hit::TrayIcon(ref k)) if k == &pkey) {
                if let Some(item) = self.topbars[i].tray_items.iter().find(|item| item.key == pkey).cloned() {
                    self.invoke_tray_native(hwnd, item, None);
                }
            }
        }
    }

    pub fn topbar_capture_lost(&mut self, hwnd: HWND) {
        if let Some(i) = self.topbar_index(hwnd) {
            self.topbar_press_at = None;
            self.topbars[i].press_icon = None;
            self.topbars[i].tray_draw_x.clear();
            self.topbars[i].tray_drop_settle = false;
            if self.topbars[i].drag.take().is_some() {
                invalidate(hwnd);
            }
        }
    }

    /// 顶部栏和收纳格共用原生托盘交互。普通窗口仍有自己的窗口菜单。
    fn invoke_tray_native(&mut self, owner: HWND, item: TrayItem, anchor: Option<RECT>) {
        self.invoke_tray(TrayClick { target: TrayClickTarget::Shelf(item), anchor, owner, is_popover: false });
    }

    fn invoke_tray(&mut self, click: TrayClick) {
        self.tray_tip.clear(self.hwnd);
        self.tray_gate.clear_suppressed();
        let TrayClick { target, anchor, owner, is_popover } = click;
        let right = anchor.is_some();
        let screen = anchor.map_or(POINT::default(), |icon| POINT { x: icon.left, y: icon.bottom });
        if !right {
            // 左键才需要端到端追踪；排队中的后续点击沿用最早受理时刻，才能量出排队等待。
            self.begin_click_trace(&target);
            if let Some(menu) = self.tray_gate.context.as_ref().and_then(|ctx| ctx.menu) {
                crate::topbar::tray_popup::dismiss_tray_menu(menu);
            }
            self.clear_tray_context();
        }
        if let TrayClickTarget::Shelf(item) = &target {
            // 用户已点开该图标：立即停止提醒，不等任何后台判定（主托盘区与折叠区一视同仁）。
            self.acknowledge_tray_item(&item.key, item.uia_key.as_deref());
            if right {
                // 右键请求发起即锁定当前来源图标的提示抑制，覆盖光标临时迁出与归还全过程
                self.set_tray_context(owner, item.key.clone(), is_popover);
            }
        }
        // 已确认的窗口无需等待后台图标采集。只有上一次原生点击尚未完成时保持派发顺序。
        if !right && !matches!(self.tray_work, Some(TrayWork::Click { .. })) {
            if let TrayClickTarget::Shelf(item) = &target {
                if self.invoke_window_shelf_item(item, false, screen) {
                    self.mark_click_route("窗口快路径");
                    self.finish_click_trace();
                    return;
                }
            }
        }
        if let Some(work) = &mut self.tray_work {
            // 在途工作已卡死时不再排队等待：强制收尾后立即派发本次点击。
            if work.elapsed() >= TRAY_WORK_TIMEOUT {
                crate::log::log(&format!(
                    "托盘点击排队: 在途工作已超时 {}ms，强制收尾并立即派发",
                    work.elapsed().as_millis()
                ));
                // 当前请求比已排队的旧点击更新，只派发当前请求。
                let _ = self.force_finish_tray_work();
            } else {
                let queued_click = match work {
                    TrayWork::Refresh { cancel, queued_click, .. } => {
                        cancel.cancel();
                        queued_click
                    }
                    TrayWork::Click { cancel, dock_open, queued_click, .. } => {
                        if let TrayClickTarget::Dock(open) = &target {
                            if dock_open.as_ref().is_some_and(|pending| pending.exe == open.exe) {
                                return;
                            }
                        }
                        // 新的点击到来时让在途点击尽快收尾，避免排在其后长时间等待。
                        cancel.cancel();
                        queued_click
                    }
                };
                *queued_click = Some(TrayClick { target, anchor, owner, is_popover });
                return;
            }
        }
        let (request, dock_open) = match target {
            TrayClickTarget::Shelf(item) => (TrayTarget::Shelf(item), None),
            TrayClickTarget::Dock(open) => (TrayTarget::Dock {
                exe: open.exe.clone(), recent_window: self.recent_app_windows.get(&open.exe).copied(),
            }, Some(open)),
        };
        let peek = self.taskbar.begin_tray_peek();
        let cover = self.tray_cover_context();
        let cancel = Arc::new(CancelSignal::new());
        if tray_mirror::spawn_invocation(self.hwnd, request, anchor, peek, self.tray_icons.clone(), cover, cancel.clone()) {
            self.mark_click_route("原生托盘点击线程");
            self.tray_work = Some(TrayWork::Click {
                cancel, right, screen, anchor, owner, is_popover, dock_open,
                input_sequence: None, queued_click: None, started_at: Instant::now(),
            });
            self.sync_overlay_hooks();
            if let Some(TrayWork::Click { input_sequence, cancel, .. }) = &mut self.tray_work {
                *input_sequence = tray_input_sequence();
                // 工作线程与结果处理共用本次点击的输入序号，移动鼠标不会打断窗口唤起。
                if let Some(start) = *input_sequence {
                    cancel.watch_click_input(DISCRETE_INPUT_SEQUENCE.with(Arc::clone), start);
                }
            }
        } else {
            self.taskbar.end_tray_peek();
            self.finish_click_trace();
            if is_popover {
                self.close_popover();
            } else if right {
                self.clear_tray_context();
            }
        }
    }

    /// 记录点击受理时刻与目标身份；已在追踪中的排队点击保留最早受理时刻。
    fn begin_click_trace(&mut self, target: &TrayClickTarget) {
        let now = Instant::now();
        let trace = self.click_trace.get_or_insert_with(|| ClickTrace::new(now));
        match target {
            TrayClickTarget::Shelf(item) => {
                if trace.target_exe.is_none() {
                    trace.target_exe = item.app_exe.as_deref().map(taskbar::canonical_exe_lower);
                }
                if trace.target_hwnd.is_none() {
                    trace.target_hwnd = item.app_hwnds.first().copied();
                }
            }
            TrayClickTarget::Dock(open) => {
                if trace.target_exe.is_none() {
                    trace.target_exe = Some(open.exe.clone());
                }
            }
        }
    }

    /// 记录本次点击实际走向，并累计被在途工作挡住的排队耗时。
    fn mark_click_route(&mut self, route: &'static str) {
        let now = Instant::now();
        if let Some(trace) = self.click_trace.as_mut() {
            trace.route = route;
            trace.queued_ms = now.saturating_duration_since(trace.received_at).as_millis();
            if route == "原生托盘点击线程" {
                trace.thread_started = Some(now);
            }
        }
    }

    /// 结束追踪：在后台线程校验目标是否真正到前台，仅在超阈值或未到前台时写日志。
    fn finish_click_trace(&mut self) {
        let Some(mut trace) = self.click_trace.take() else { return };
        if let Some(started) = trace.thread_started {
            trace.thread_ms = started.elapsed().as_millis();
        }
        // 结果处理耗时必须在派发返回时就定格：后面的"到前台观察窗口"最长 3 秒，
        // 若一起计入会把观察时间误报成处理耗时。
        trace.handled_ms = trace
            .received_at
            .elapsed()
            .as_millis()
            .saturating_sub(trace.queued_ms + trace.thread_ms);
        let dispatched_ms = trace.queued_ms + trace.thread_ms + trace.handled_ms;
        let spawned = std::thread::Builder::new().name("click-trace".into()).spawn(move || {
            let deadline = Instant::now() + Duration::from_millis(CLICK_E2E_WATCH_MS);
            let mut reached_ms = None;
            while Instant::now() < deadline {
                if trace.reached(unsafe { GetForegroundWindow() }) {
                    reached_ms = Some(trace.received_at.elapsed().as_millis());
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            // 正常点击不写日志；只有明显变慢或目标始终没到前台才记录，便于复现后定位。
            if dispatched_ms > CLICK_E2E_LOG_MS || reached_ms.is_none() {
                let active = unsafe { GetForegroundWindow() };
                let active_desc = if active.0.is_null() {
                    "无".to_string()
                } else {
                    format!(
                        "{}({})",
                        crate::win32::class_name(active),
                        taskbar::process_image(taskbar::window_pid(active))
                    )
                };
                crate::log::log(&format!(
                    "托盘点击端到端: 走向={} 排队={}ms 点击线程={}ms 结果处理={}ms 派发完成={}ms 到前台={} 当前前台={}",
                    trace.route,
                    trace.queued_ms,
                    trace.thread_ms,
                    trace.handled_ms,
                    dispatched_ms,
                    reached_ms.map(|ms| format!("{ms}ms")).unwrap_or_else(|| "未到前台".into()),
                    active_desc,
                ));
            }
        });
        if spawned.is_err() {
            crate::log::log("点击端到端追踪线程创建失败");
        }
    }

    /// 强制收尾卡死的在途托盘工作：取消、隐藏遮罩与被借用的任务栏、复位状态并放行排队点击。
    ///
    /// 后台线程被 Explorer 的跨进程调用拖住时不会返回，`tray_work` 永远不复位，
    /// 后续点击会无限期排队（实测曾排队 47 秒），残留遮罩还会挡住应用窗口。
    fn force_finish_tray_work(&mut self) -> Option<TrayClick> {
        let mut work = self.tray_work.take()?;
        work.cancel();
        let queued = work.take_queued_click();
        self.sync_overlay_hooks();
        self.taskbar.end_tray_peek();
        self.hide_tray_covers();
        crate::log::log("托盘看门狗: 已取消在途工作并收回任务栏借用");
        queued
    }

    /// 隐藏所有仍可见的托盘遮罩窗口，返回是否真的隐藏过。
    ///
    /// 后台采样遮罩不带 `WS_EX_TRANSPARENT`，残留即会挡住应用窗口并吃掉点击。
    fn hide_tray_covers(&self) -> bool {
        let mut hidden = false;
        unsafe {
            let mut previous = HWND::default();
            while let Ok(cover) = FindWindowExW(None, previous, wide_static("WinDockTrayCover"), None) {
                previous = cover;
                if taskbar::window_pid(cover) == std::process::id() && IsWindowVisible(cover).as_bool() {
                    let _ = ShowWindowAsync(cover, SW_HIDE);
                    hidden = true;
                }
            }
        }
        hidden
    }

    /// 空闲时的输入自检兜底：释放 WinDock 残留的鼠标捕获，并隐藏没有对应托盘工作的可见遮罩。
    ///
    /// "窗口打开了但里面点不了"最常见的两个 WinDock 侧原因：残留的鼠标捕获会吞掉所有点击，
    /// 后台采样遮罩（不穿透鼠标）会挡住任务栏区域。两者都只应在交互期间存在。
    /// 顶栏按下/拖拽状态卡住时强制清理并释放鼠标捕获。
    ///
    /// 抬起事件丢失（例如被合成点击或捕获错位吞掉）会让 `press_icon`/`drag` 与捕获一直留着，
    /// 之后所有点击都被送给 WinDock——表现就是"窗口打开了但里面点不了"。
    /// 这段自愈必须先于 `interacting` 门禁执行，否则卡住状态本身会让门禁永远为真。
    fn clear_stuck_topbar_press(&mut self) {
        use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, GetCapture, ReleaseCapture, VK_LBUTTON};
        let Some(started) = self.topbar_press_at else { return };
        // 物理按键仍按下时属于正常拖拽，不干预。
        if unsafe { GetAsyncKeyState(i32::from(VK_LBUTTON.0)) < 0 } || started.elapsed() < STUCK_PRESS_TIMEOUT {
            return;
        }
        for bar in &mut self.topbars {
            bar.press_icon = None;
            bar.drag = None;
            bar.last_drag_paint = None;
        }
        self.topbar_press_at = None;
        unsafe {
            if !GetCapture().0.is_null() {
                let _ = ReleaseCapture();
            }
        }
        crate::log::log("输入自检: 顶栏按下/拖拽状态超时且按键已抬起，已强制清理并释放捕获");
    }

    fn release_stale_input_blockers(&mut self) {
        use windows::Win32::UI::Input::KeyboardAndMouse::{GetCapture, ReleaseCapture};
        // 卡住的按下/拖拽会持有鼠标捕获，必须先于下面的 interacting 门禁处理。
        self.clear_stuck_topbar_press();
        // 在途托盘工作卡死时优先强制收尾：遮罩与任务栏借用都必须清掉，否则会一直挡住应用窗口。
        let timed_out = self.tray_work.as_ref().is_some_and(|work| work.elapsed() >= TRAY_WORK_TIMEOUT);
        let queued_too_long = self.tray_work.as_ref().is_some_and(|work| {
            matches!(work, TrayWork::Refresh { queued_click: Some(_), .. })
                && self.click_trace.as_ref().is_some_and(|trace| trace.received_at.elapsed() >= TRAY_CLICK_QUEUE_LIMIT)
        });
        if timed_out || queued_too_long {
            if let Some(click) = self.force_finish_tray_work() {
                self.invoke_tray(click);
            }
        }
        // 有任何交互在进行时不做干预，避免打断正常的拖拽与滑块操作。
        let interacting = self.topbars.iter().any(|bar| bar.press_icon.is_some() || bar.drag.is_some())
            || self.docks.iter().any(|dock| dock.press.is_some() || dock.drag.is_some())
            || self.has_open_overlay()
            || self.status_panel.is_dragging_slider()
            || self.settings.is_some();
        if interacting {
            return;
        }
        unsafe {
            let capture = GetCapture();
            if !capture.0.is_null() && monitor::is_our_window(&class_name(capture)) {
                crate::log::log("空闲自检: WinDock 残留鼠标捕获，已释放");
                let _ = ReleaseCapture();
            }
        }
        // 遮罩清理按"是否仍可见"判断，不依赖在途工作是否存在（在途工作卡死时它恰恰是残留来源）。
        if self.tray_work.is_none() && self.hide_tray_covers() {
            crate::log::log("空闲自检: 残留可见托盘遮罩，已隐藏");
        }
        // 任务栏本应隐藏却仍可见时，它会挡住应用窗口底部区域（微信输入框、IDE 底部栏）并吃掉点击。
        if self.taskbar.active() && !self.taskbar.temporary_show() && self.tray_work.is_none() {
            if let Some(tray) = taskbar::primary_taskbar().filter(|&tray| taskbar::is_hidden(tray) && taskbar::is_visible(tray)) {
                crate::log::log("空闲自检: 任务栏本应隐藏却仍可见，重新隐藏");
                self.taskbar.run_rehide(tray);
            }
        }
    }

    fn on_tray_invoked(&mut self, (source, result): (Arc<CancelSignal>, TrayInvocation)) {
        if !self.tray_work.as_ref().is_some_and(|work| Arc::ptr_eq(work.signal(), &source)) {
            return;
        }
        let Some(TrayWork::Click { right, screen, anchor, owner, is_popover, dock_open, queued_click, input_sequence, .. }) = self.tray_work.take() else { return };
        let input_unchanged = input_sequence.zip(tray_input_sequence()).map(|(before, now)| before == now);
        self.sync_overlay_hooks();
        self.taskbar.end_tray_peek();
        self.apply_tray_snapshot(result.snapshot);
        if let Some(open) = dock_open {
            match &result.outcome {
                TrayOutcome::DockWithoutTray => self.finish_dock_open(owner, &open),
                TrayOutcome::DockHiddenWindow(handle, pid) => {
                    let hwnd = HWND(*handle as *mut _);
                    if taskbar::window_pid(hwnd) == *pid && taskbar::process_image(*pid) == open.exe {
                        self.switch_app_window(hwnd, false, true);
                    }
                }
                _ => {}
            }
        }
        if let Some(click) = queued_click {
            if right && click.anchor.is_none() {
                if let Some(menu) = result.menu {
                    crate::topbar::tray_popup::dismiss_tray_menu(HWND(menu as *mut _));
                }
                self.clear_tray_context();
            }
            self.invoke_tray(click);
            return;
        }
        // 左键激活托盘应用后往往会消除未读提示，清零刷新冷却以便尽快同步最新图标
        if !right {
            self.last_tray_refresh = None;
        }
        let item = match result.outcome {
            // 普通窗口才回退到窗口菜单。
            TrayOutcome::Window(item) => {
                self.invoke_window_shelf_item(&item, right, screen);
                if is_popover {
                    self.close_popover();
                } else if right {
                    self.clear_tray_context();
                }
                self.finish_click_trace();
                return;
            }
            TrayOutcome::Native(item, activation) => {
                // 先收回借用的任务栏再切换窗口，避免 Explorer 的退出动画盖住刚唤起的应用。
                if let Some(activation) = activation.filter(|_| !source.is_canceled()) {
                    activation.apply(input_unchanged);
                }
                item
            }

            _ => {
                self.finish_click_trace();
                return;
            }
        };
        if right
            && self
                .tray_gate
                .context
                .as_ref()
                .is_some_and(|ctx| ctx.owner == owner && ctx.key == item.key)
        {
            if let Some(menu) = result.menu {
                if let Some(ctx) = &mut self.tray_gate.context {
                    ctx.menu = Some(HWND(menu as *mut _));
                    ctx.anchor = anchor;
                    // 打开后 500ms 内持续校验位置，防止异步 UI 框架在布局完成后把菜单拖回底部。
                    ctx.settle_until = anchor.map(|_| Instant::now() + Duration::from_millis(500));
                }
                // 原生/自定义菜单拥有自己的消息循环：持续监测其可见性，菜单开启期间仅屏蔽来源图标的悬浮预览。
                unsafe { let _ = SetTimer(self.hwnd, TIMER_TRAY_CONTEXT, 45, None); }
                self.track_tray_context();
            } else {
                self.clear_tray_context();
                // 未能捕获菜单窗口句柄时，只要光标仍停留在该图标上则继续抑制提示直到离开
                if self.cursor_on_tray_item(owner, &item.key) {
                    self.tray_gate.suppressed = Some((owner, item.key));
                }
            }
        }
        self.finish_click_trace();
    }

    /// 等待后台扫描时若窗口已经打开，直接切换过去，避免二次启动。
    fn finish_dock_open(&mut self, owner: HWND, open: &DockOpen) {
        if self.refresh_monitors() {
            self.update_monitor_snapshot();
            self.refresh_entries();
            self.sync_shelf_items();
            self.on_state_changed();
        }
        if let Some(app) = monitor::running_apps().into_iter().find(|app| app.key == open.exe) {
            if let Some(window) = app.windows.first() {
                self.switch_app_window(window.hwnd, false, false);
                return;
            }
        }
        if let Some(index) = self.docks.iter().find(|dock| dock.hwnd_overlay == owner).and_then(|dock| {
            dock.entries.apps.iter().position(|entry| {
                open.pinned.as_ref().is_some_and(|item| item.id == entry.id)
                    || (open.pinned.is_none() && entry.running_exe.as_deref() == Some(open.exe.as_str()))
            })
        }) {
            for dock in &mut self.docks {
                dock.trigger_bounce(index);
            }
            self.ensure_frame();
        }
        open.launch();
    }

    /// 只保存与托盘注册归属相符的窗口，隐藏后可以继续恢复同一个实例。
    fn remember_shelf_window(&self, item: &TrayItem, hwnd: HWND) {
        let (Some(id), Some(exe)) = (item.registration, item.app_exe.as_deref()) else { return };
        let pid = taskbar::window_pid(hwnd);
        if pid != 0 && item.owner_pid.is_none_or(|owner| owner == pid)
            && taskbar::process_image(pid) == taskbar::canonical_exe_lower(exe)
        {
            self.tray_icons.remember_invoked_window(id, hwnd.0 as isize, pid);
        }
    }

    /// 先找真实前台，再用已记录的托盘窗口或当前唯一实例。最小化窗口也可以直接还原。
    fn shelf_window(&self, item: &TrayItem) -> Option<HWND> {
        let unique_entry = tray_mirror::tray_entry_is_unique(item, &self.tray_raw_items);
        let shared_owner = tray_mirror::tray_owner_is_shared(item, &self.tray_raw_items);
        let remembered = item.registration.and_then(|id| self.tray_icons.invoked_window(id))
            .map(|(hwnd, _)| hwnd).filter(|&hwnd| unsafe { IsWindowVisible(hwnd).as_bool() });
        let valid = |hwnd| {
            if !unsafe { IsWindowVisible(hwnd).as_bool() } || !monitor::is_restorable_app_window(hwnd) {
                return false;
            }
            if shared_owner && !item.app_hwnds.contains(&(hwnd.0 as isize)) {
                return false;
            }
            let pid = taskbar::window_pid(hwnd);
            tray_mirror::tray_owns_window(item, pid, &taskbar::process_image(pid), unique_entry)
        };
        let foreground = unsafe { GetForegroundWindow() };
        let foreground = unsafe { GetAncestor(foreground, GA_ROOTOWNER) };
        if remembered == Some(foreground) || valid(foreground) {
            return Some(foreground);
        }
        if remembered.is_some() {
            return remembered;
        }
        if let Some(hwnd) = item.app_hwnds.iter().map(|&h| HWND(h as *mut _)).find(|&hwnd| valid(hwnd)) {
            return Some(hwnd);
        }
        let mut windows = self.snap.windows.iter()
            .filter(|window| tray_mirror::tray_owns_window(item, window.pid, &window.exe, unique_entry))
            .map(|window| window.hwnd)
            .filter(|&hwnd| valid(hwnd));
        windows.next().filter(|_| windows.next().is_none())
    }

    /// 顶栏左键共用 Dock 窗口切换逻辑。隐藏窗口仍交由原生托盘回调唤起。
    fn invoke_window_shelf_item(&mut self, item: &TrayItem, right: bool, screen: POINT) -> bool {
        if right && item.uia_key.is_some() {
            return false;
        }
        let Some(target) = self.shelf_window(item) else { return false };
        if right {
            self.show_native_window_system_menu(target, screen.x, screen.y);
        } else {
            if let Some(trace) = self.click_trace.as_mut() {
                trace.target_hwnd = Some(target.0 as isize);
            }
            self.remember_shelf_window(item, target);
            self.switch_app_window(target, true, false);
        }
        true
    }

    fn show_native_window_system_menu(&self, target: HWND, sx: i32, sy: i32) {
        unsafe {
            let hmenu = GetSystemMenu(target, false);
            if hmenu.0.is_null() {
                return;
            }
            let _ = SetForegroundWindow(self.hwnd);
            let flags = TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_LEFTALIGN;
            let cmd = TrackPopupMenu(hmenu, flags, sx, sy, 0, self.hwnd, None);
            if cmd.0 > 0 {
                let _ = PostMessageW(target, WM_SYSCOMMAND, WPARAM(cmd.0 as usize), LPARAM(0));
            }
        }
    }

    fn reorder_topbar_by_visual(&mut self, bar_idx: usize, key: &str, target_idx: usize) {
        let ordered: Vec<String> = crate::topbar::tray_slots_sorted(&self.topbars[bar_idx].hits)
            .into_iter()
            .map(|(k, _)| k)
            .collect();
        let merged = crate::topbar::reorder_pinned_tray_keys(
            &ordered,
            &self.config.topbar.pinned_tray_keys,
            key,
            target_idx,
        );
        self.apply_pinned_tray_keys(merged);
    }

    fn apply_pinned_tray_keys(&mut self, keys: Vec<String>) {
        self.config.topbar.pinned_tray_keys = keys.clone();
        let _ = self.store.save_config(&self.config);
        for bar in &mut self.topbars {
            bar.pinned = keys.clone();
            bar.layout(&self.config.topbar);
            if let Some(p) = bar.popover.as_mut() {
                p.pinned = keys.clone();
                p.render();
            }
            invalidate(bar.hwnd);
        }
        if let Some(s) = &self.settings {
            s.invalidate();
        }
        self.sync_promoted_tray_items();
    }

    pub fn topbar_appbar_notify(&mut self, hwnd: HWND, code: u32) {
        let Some(i) = self.topbar_index(hwnd) else { return };
        match code {
            // ABN_POSCHANGED (1)：仅当窗口实际偏离显示器顶部时才重新定位，绝不盲目触发 ABM_SETPOS 循环
            1 => {
                let bar = &self.topbars[i];
                let mut wr = RECT::default();
                let _ = unsafe { GetWindowRect(bar.hwnd, &mut wr) };
                if wr.left != bar.monitor.rect.left || wr.top != bar.monitor.rect.top || (wr.bottom - wr.top) != bar.height {
                    self.topbars[i].register_appbar(false);
                }
            }
            // ABN_FULLSCREENAPP (2) 没有全屏窗口和显示器标识。待窗口完成切换后按屏幕复查。
            2 if self.config.topbar.fullscreen_yield => {
                unsafe { let _ = SetTimer(self.hwnd, TIMER_MONITOR_SETTLE, 200, None); }
            }
            _ => {}
        }
    }

    /// 系统浅/深主题或壁纸变化时仅更新外观与重绘，不销毁重建 AppBar，彻底杜绝闪烁与画面抖动。
    pub fn on_theme_changed(&mut self) {
        // 让旧采样失效，保留现有条带直至新背景到达，避免中途画出一帧纯色。
        self.dock_color_token += 1;
        self.apply_config(false);
    }

    /// 设置页切换「启动时隐藏任务栏」后实时应用生效。
    pub fn sync_taskbar_setting(&mut self) {
        if self.config.general.hide_taskbar_on_start {
            self.taskbar.paused = false;
            self.apply_taskbar_hide();
        } else {
            self.taskbar.restore_all();
        }
    }

    pub fn topbar_dpi_changed(&mut self, hwnd: HWND, lparam: isize) {
        let Some(i) = self.topbar_index(hwnd) else { return };
        let suggested = unsafe { &*(lparam as *const RECT) };
        let w = suggested.right - suggested.left;
        let h = suggested.bottom - suggested.top;
        unsafe {
            let _ = SetWindowPos(hwnd, None, suggested.left, suggested.top, w, h, SWP_NOZORDER | SWP_NOACTIVATE);
        }
        let bar = &mut self.topbars[i];
        bar.dpi = window_dpi(hwnd);
        bar.apply_config(&self.config.topbar, &self.config.appearance);
    }

    pub fn display_changed(&mut self) {
        self.display_dirty_at = Some(Instant::now());
    }

    pub fn topbar_click(&mut self, hwnd: HWND, x: i32, y: i32, right: bool) {
        let Some(i) = self.topbar_index(hwnd) else { return };
        let Some(hit) = self.topbars[i].hit_test(x, y) else { return };
        // 顶部应用菜单由左键打开，右键只交给命中的托盘应用。
        if right && !matches!(hit, Hit::TrayIcon(_)) {
            return;
        }
        let (anchor, dpi) = {
            let bar = &self.topbars[i];
            let mut wr = RECT::default();
            let _ = unsafe { GetWindowRect(bar.hwnd, &mut wr) };
            let r = bar.rect_of(&hit).unwrap_or_default();
            (
                RECT {
                    left: wr.left + r.left,
                    top: wr.top + r.top,
                    right: wr.left + r.right,
                    bottom: wr.top + r.bottom,
                },
                bar.dpi,
            )
        };
        if matches!(
            hit,
            Hit::ProductMenu | Hit::AppMenu | Hit::MenuFile | Hit::MenuWindow | Hit::MenuGo
        ) && self.context_menu.is_open()
            && self.topbar_menu.as_ref() == Some(&(i, hit.clone()))
        {
            self.close_context_menu();
            return;
        }
        match hit {
            Hit::ProductMenu => {
                let v = Self::product_menu_items(self.dock_visible, self.topbar_visible, self.taskbar_menu_label());
                self.popup_topbar_menu(i, hit, v, MenuCtx::None, anchor, dpi, false);
            }
            Hit::AppMenu => {
                let (v, ctx) = match self.foreground_window() {
                    Some(fg) => {
                        let zoomed = unsafe { IsZoomed(fg).as_bool() };
                        (
                            vec![
                                MenuItem::normal(M_FG_MIN, "最小化").with_icon(icon::MINIMIZE),
                                MenuItem::normal(M_FG_MAX, if zoomed { "还原" } else { "最大化" }).with_icon(if zoomed { icon::RESTORE } else { icon::MAXIMIZE }),
                                MenuItem::normal(M_FG_CENTER, "居中").with_icon(icon::CENTER),
                                MenuItem::sep(),
                                MenuItem::danger(M_FG_CLOSE, "关闭窗口").with_icon(icon::CLOSE),
                            ],
                            MenuCtx::Foreground(fg.0 as isize),
                        )
                    }
                    None => (
                        vec![
                            MenuItem::normal(M_OPEN_FILE_MANAGER, "打开文件管理器").with_icon(icon::FOLDER),
                            MenuItem::normal(M_SETTINGS, "WinDock 设置").with_icon(icon::SETTINGS),
                        ],
                        MenuCtx::None,
                    ),
                };
                self.popup_topbar_menu(i, hit, v, ctx, anchor, dpi, false);
            }
            Hit::MenuFile => {
                let mut v = vec![
                    MenuItem::normal(M_OPEN_FILE_MANAGER, "新建文件管理器窗口").with_icon(icon::NEW_WINDOW),
                    MenuItem::normal(M_OPEN_TERMINAL, "打开终端").with_icon(icon::TERMINAL),
                ];
                let ctx = if let Some(fg) = self.foreground_window() {
                    v.push(MenuItem::sep());
                    v.push(MenuItem::danger(M_FG_CLOSE, "关闭当前窗口").with_icon(icon::CLOSE));
                    MenuCtx::Foreground(fg.0 as isize)
                } else {
                    MenuCtx::None
                };
                self.popup_topbar_menu(i, hit, v, ctx, anchor, dpi, false);
            }
            Hit::MenuWindow => {
                let (mut v, ctx) = match self.foreground_window() {
                    Some(fg) => {
                        let zoomed = unsafe { IsZoomed(fg).as_bool() };
                        (
                            vec![
                                MenuItem::normal(M_FG_MIN, "最小化").with_icon(icon::MINIMIZE),
                                MenuItem::normal(M_FG_MAX, if zoomed { "还原" } else { "最大化" }).with_icon(if zoomed { icon::RESTORE } else { icon::MAXIMIZE }),
                                MenuItem::normal(M_FG_CENTER, "居中显示").with_icon(icon::CENTER),
                                MenuItem::sep(),
                                MenuItem::normal(M_FG_LEFT_HALF, "贴靠左半屏").with_icon(icon::LEFT),
                                MenuItem::normal(M_FG_RIGHT_HALF, "贴靠右半屏").with_icon(icon::RIGHT),
                                MenuItem::sep(),
                            ],
                            MenuCtx::Foreground(fg.0 as isize),
                        )
                    }
                    None => (Vec::new(), MenuCtx::None),
                };
                v.push(MenuItem::normal(M_SHOW_DESKTOP, "最小化全部窗口（显示桌面）").with_icon(icon::DESKTOP));
                self.popup_topbar_menu(i, hit, v, ctx, anchor, dpi, false);
            }
            Hit::MenuGo => {
                let v = vec![
                    MenuItem::normal(M_OPEN_BASE, "此电脑").with_icon(icon::PC),
                    MenuItem::normal(M_OPEN_BASE + 1, "桌面").with_icon(icon::DESKTOP),
                    MenuItem::normal(M_OPEN_BASE + 2, "下载").with_icon(icon::DOWNLOAD),
                    MenuItem::normal(M_OPEN_BASE + 3, "文档").with_icon(icon::DOCUMENT),
                    MenuItem::sep(),
                    MenuItem::normal(M_OPEN_BASE + 4, "回收站").with_icon(icon::TRASH),
                    MenuItem::normal(M_OPEN_BASE + 5, "Windows 设置").with_icon(icon::SYSTEM),
                ];
                self.popup_topbar_menu(i, hit, v, MenuCtx::None, anchor, dpi, false);
            }
            Hit::TrayToggle => {
                if self.topbars[i].popover.as_ref().is_some_and(|p| p.is_open()) {
                    self.close_popover();
                } else {
                    self.open_popover(i);
                }
            }
            Hit::TrayIcon(key) => {
                let bar = &self.topbars[i];
                if let Some(item) = bar.tray_items.iter().find(|item| item.key == key).cloned() {
                    let anchor = if right {
                        let Some(anchor) = bar.rect_of(&Hit::TrayIcon(key)).and_then(|icon| tray_anchor(hwnd, icon)) else { return };
                        Some(anchor)
                    } else {
                        None
                    };
                    if right {
                        // 右键托盘图标前先立即收起既有的收纳浮层、自绘菜单与状态面板，防止上下文错乱
                        self.close_popover_immediate();
                        self.close_context_menu_immediate();
                        self.close_panel_immediate();
                    }
                    self.invoke_tray_native(hwnd, item, anchor);
                }
            }
            Hit::Ime => self.toggle_status_panel(i, PanelKind::Ime, hit),
            Hit::Network => self.toggle_status_panel(i, PanelKind::Network, hit),
            Hit::Brightness => self.toggle_status_panel(i, PanelKind::Brightness, hit),
            Hit::Volume => self.toggle_status_panel(i, PanelKind::Volume, hit),
            Hit::Battery => self.toggle_status_panel(i, PanelKind::Battery, hit),
            Hit::Control => self.toggle_status_panel(i, PanelKind::Control, hit),
            Hit::Clock => self.toggle_status_panel(i, PanelKind::Clock, hit),
        }
    }

    fn set_topbar_active(&mut self, bi: Option<usize>, hit: Option<Hit>) {
        for (idx, bar) in self.topbars.iter_mut().enumerate() {
            let next = if Some(idx) == bi { hit.clone() } else { None };
            if bar.active_hit != next {
                bar.active_hit = next;
                invalidate(bar.hwnd);
            }
        }
    }

    /// 根据当前仍处于打开态的顶部栏面板/下拉菜单/收纳浮层统一刷新按钮高亮。
    fn sync_topbar_active(&mut self) {
        let target: Option<(usize, Hit)> = if self.status_panel.is_open() {
            self.status_panel_bar.clone()
        } else if self.context_menu.is_open() {
            self.topbar_menu.clone()
        } else {
            self.topbars
                .iter()
                .position(|b| b.popover.as_ref().is_some_and(|p| p.is_open()))
                .map(|bi| (bi, Hit::TrayToggle))
        };
        match target {
            Some((bi, hit)) => self.set_topbar_active(Some(bi), Some(hit)),
            None => self.set_topbar_active(None, None),
        }
    }

    fn has_open_overlay(&self) -> bool {
        self.context_menu.is_open()
            || self.status_panel.is_open()
            || self.window_preview.is_click_open()
            || self.topbars.iter().any(|b| b.popover.as_ref().is_some_and(|p| p.is_open()))
    }

    /// 读取当前真实的外部前台窗口（过滤 WinDock 浮窗与瞬态壳层弹窗，避免切换失真）。
    fn live_external_foreground(&self) -> HWND {
        let fg = unsafe { GetForegroundWindow() };
        if !fg.0.is_null() {
            let class = class_name(fg);
            if !monitor::is_our_window(&class) && !monitor::is_transient_tray_or_popup_class(&class) {
                return fg;
            }
        }
        HWND(self.snap.foreground as *mut _)
    }

    /// 记录新一轮非激活浮层开启代数与背景前台窗口，并立即同步底层输入钩子。
    fn mark_overlay_opened(&mut self) {
        self.overlay_generation = self.overlay_generation.wrapping_add(1);
        self.overlay_fg = Some(self.live_external_foreground().0 as isize);
        self.sync_overlay_hooks();
    }

    /// 在浮层交互和原生托盘左键等待期间共享低级输入钩子，其他时段卸载。
    fn sync_overlay_hooks(&self) {
        let waiting_for_tray_window = matches!(self.tray_work, Some(TrayWork::Click { right: false, .. }));
        if self.hwnd.0.is_null() || self.exiting || (!self.has_open_overlay() && !waiting_for_tray_window && self.pending_window_restore.is_none()) {
            uninstall_overlay_hooks();
            return;
        }
        let mut overlay_rects = Vec::new();
        if self.context_menu.is_open() {
            if let Some(r) = self.context_menu.visible_screen_rect() {
                overlay_rects.push(r);
            }
        }
        let mut panel_win_rect = None;
        if self.status_panel.is_open() {
            if let Some(r) = self.status_panel.visible_screen_rect() {
                overlay_rects.push(r);
            }
            panel_win_rect = crate::win32::window_rect(self.status_panel.hwnd);
        }
        let mut popover_rect = None;
        for bar in &self.topbars {
            if let Some(p) = bar.popover.as_ref().filter(|p| p.is_open()) {
                if let Some(r) = p.visible_screen_rect() {
                    overlay_rects.push(r);
                    popover_rect = Some(r);
                }
            }
        }
        let mut dock_rects = Vec::new();
        if self.window_preview.is_click_open() {
            if let Some(r) = self.window_preview.screen_rect() {
                overlay_rects.push(r);
            }
            for d in &self.docks {
                dock_rects.extend(d.interactive_screen_rects());
            }
        }
        let mut topbar_toggle_rects = Vec::new();
        for bar in &self.topbars {
            if !bar.visible || bar.hidden_by_fullscreen {
                continue;
            }
            let Some(wr) = crate::win32::window_rect(bar.hwnd) else { continue };
            for (r, hit) in &bar.hits {
                if is_topbar_overlay_toggle_hit(hit) {
                    topbar_toggle_rects.push(RECT {
                        left: wr.left + r.left,
                        top: wr.top + r.top,
                        right: wr.left + r.right,
                        bottom: wr.top + r.bottom,
                    });
                }
            }
        }
        let next_state = OverlayHookState {
            main_hwnd: self.hwnd.0 as isize,
            generation: self.overlay_generation,
            overlay_rects,
            topbar_toggle_rects,
            dock_rects,
            popover_rect,
            context_menu_open: self.context_menu.is_open(),
            context_menu_has_hover: self.context_menu.has_hover(),
            panel_dragging_slider: self.status_panel.is_open() && self.status_panel.is_dragging_slider(),
            panel_win_rect,
            tray_menu_active: self.tray_gate.has_active_menu(),
        };
        OVERLAY_HOOKS.with(|slot| {
            if let Ok(mut hooks) = slot.try_borrow_mut() {
                hooks.state = next_state;
                unsafe {
                    if hooks.mouse.is_invalid() {
                        hooks.mouse = SetWindowsHookExW(WH_MOUSE_LL, Some(overlay_mouse_ll_proc), None, 0)
                            .unwrap_or_default();
                    }
                    if hooks.keyboard.is_invalid() {
                        hooks.keyboard = SetWindowsHookExW(WH_KEYBOARD_LL, Some(overlay_keyboard_ll_proc), None, 0)
                            .unwrap_or_default();
                    }
                }
            }
        });
    }

    /// 当非激活浮层开启期间外部前台应用发生切换（如 Alt+Tab / Win+D）时自动收起浮层。
    fn dismiss_overlays_on_foreground_change(&mut self) {
        if !self.has_open_overlay()
            || self.tray_gate.has_active_menu()
            || matches!(
                self.tray_work,
                Some(TrayWork::Refresh { reading_overflow: true, .. } | TrayWork::Click { .. })
            )
        {
            return;
        }
        let cur_fg = self.live_external_foreground().0 as isize;
        if self.overlay_fg.is_some_and(|prev| prev != cur_fg) {
            self.close_popover();
            self.close_context_menu();
            self.close_panel();
            self.close_window_preview();
        }
    }

    fn on_overlay_dismiss(&mut self, generation: usize) {
        if generation != self.overlay_generation || self.tray_gate.has_active_menu() {
            return;
        }
        self.close_popover();
        self.close_context_menu();
        self.close_panel();
        self.close_window_preview();
    }

    fn on_overlay_wheel(&mut self, generation: usize, delta: i16) {
        if generation != self.overlay_generation || self.tray_gate.has_active_menu() {
            return;
        }
        let open_hwnd = self
            .topbars
            .iter()
            .find_map(|b| b.popover.as_ref().filter(|p| p.is_open()).map(|p| p.hwnd));
        if let Some(hwnd) = open_hwnd {
            self.popover_wheel(hwnd, delta);
        }
    }

    fn on_overlay_key(&mut self, generation: usize, vk: u32) {
        if generation != self.overlay_generation || self.tray_gate.has_active_menu() {
            return;
        }
        if vk == VK_ESCAPE.0 as u32 {
            self.close_popover();
            self.close_context_menu();
            self.close_panel();
            self.close_window_preview();
            return;
        }
        if self.context_menu.is_open() {
            self.menu_key_down(vk);
        }
    }

    fn panel_drag_move_screen(&mut self, generation: usize, sx: i32, sy: i32) {
        if generation != self.overlay_generation
            || !self.status_panel.is_open()
            || !self.status_panel.is_dragging_slider()
        {
            return;
        }
        let Some(wr) = crate::win32::window_rect(self.status_panel.hwnd) else {
            return;
        };
        self.panel_mouse_move(sx - wr.left, sy - wr.top);
    }

    fn panel_drag_up_screen(&mut self, generation: usize, sx: i32, sy: i32) {
        if generation != self.overlay_generation
            || !self.status_panel.is_open()
            || !self.status_panel.is_dragging_slider()
        {
            return;
        }
        let Some(wr) = crate::win32::window_rect(self.status_panel.hwnd) else {
            self.status_panel.cancel_drag();
            self.sync_overlay_hooks();
            return;
        };
        self.panel_lbutton_up(sx - wr.left, sy - wr.top);
    }

    fn toggle_status_panel(&mut self, bi: usize, kind: PanelKind, hit: Hit) {
        if self.status_panel.is_open()
            && self.status_panel.kind == kind
            && self.status_panel_bar.as_ref().is_some_and(|(idx, _)| *idx == bi)
        {
            self.close_panel();
            return;
        }
        let prev_fg = self.live_external_foreground();
        self.tray_tip.clear(self.hwnd);
        self.tray_gate.clear_suppressed();
        self.clear_tray_context();
        self.close_popover_immediate();
        self.close_context_menu_immediate();
        self.close_window_preview();
        let (anchor, dpi) = {
            let bar = &self.topbars[bi];
            let mut wr = RECT::default();
            let _ = unsafe { GetWindowRect(bar.hwnd, &mut wr) };
            let r = bar.rect_of(&hit).unwrap_or_default();
            (
                RECT {
                    left: wr.left + r.left,
                    top: wr.top + r.top,
                    right: wr.left + r.right,
                    bottom: wr.top + r.bottom,
                },
                bar.dpi,
            )
        };
        let ptr = app_ptr();
        let main_hwnd = self.hwnd;
        let appearance = self.config.appearance.clone();
        self.status_panel_bar = Some((bi, hit));
        self.status_panel.brightness_mode = self.config.topbar.brightness_mode;
        self.status_panel.open(ptr, main_hwnd, kind, anchor, dpi, prev_fg, &appearance);
        self.sync_topbar_active();
        self.mark_overlay_opened();
        if self.status_panel.is_animating() {
            self.ensure_frame();
        }
    }

    /// 触发状态面板平滑收起（若开启减弱动态效果则立即隐藏）。
    pub fn close_panel(&mut self) {
        let reduce = self.config.appearance.reduce_motion;
        let ptr = app_ptr() as isize;
        let sp_hwnd = self.status_panel.hwnd;
        if !sp_hwnd.0.is_null() {
            unsafe {
                let _ = SetWindowLongPtrW(sp_hwnd, GWLP_USERDATA, 0);
            }
        }
        let animating = self.status_panel.begin_close(reduce);
        if !sp_hwnd.0.is_null() {
            unsafe {
                let _ = SetWindowLongPtrW(sp_hwnd, GWLP_USERDATA, ptr);
            }
        }
        if !animating {
            self.status_panel_bar = None;
        }
        self.sync_topbar_active();
        self.sync_overlay_hooks();
        if animating {
            self.ensure_frame();
        } else {
            self.flush_pending_color_samples();
        }
    }

    /// 立即隐藏状态面板并清理高亮状态（用于切换独占浮层、退出、全屏让位或锁屏睡眠）。
    pub fn close_panel_immediate(&mut self) {
        let sp_hwnd = self.status_panel.hwnd;
        let ptr = app_ptr() as isize;
        if !sp_hwnd.0.is_null() {
            unsafe {
                let _ = SetWindowLongPtrW(sp_hwnd, GWLP_USERDATA, 0);
            }
        }
        self.status_panel.close();
        if !sp_hwnd.0.is_null() {
            unsafe {
                let _ = SetWindowLongPtrW(sp_hwnd, GWLP_USERDATA, ptr);
            }
        }
        self.status_panel_bar = None;
        self.sync_topbar_active();
        self.sync_overlay_hooks();
        self.flush_pending_color_samples();
    }

    pub fn panel_mouse_move(&mut self, x: i32, y: i32) {
        let act = self.status_panel.on_mouse_move(x, y);
        self.handle_panel_action(act);
    }

    pub fn panel_mouse_leave(&mut self) {
        self.status_panel.on_mouse_leave();
    }

    pub fn panel_lbutton_down(&mut self, x: i32, y: i32) {
        let act = self.status_panel.on_lbutton_down(x, y);
        self.handle_panel_action(act);
        self.sync_overlay_hooks();
    }

    pub fn panel_lbutton_up(&mut self, x: i32, y: i32) {
        let act = self.status_panel.on_lbutton_up(self.hwnd, x, y);
        self.handle_panel_action(act);
        self.sync_overlay_hooks();
    }

    pub fn panel_capture_lost(&mut self) {
        // 非激活状态面板失捕时仅重置滑块拖拽态，避免误关面板
        self.status_panel.cancel_drag();
        self.sync_overlay_hooks();
    }

    fn on_panel_data(&mut self, lparam: isize) {
        let (token, data) = *unsafe { Box::from_raw(lparam as *mut (u64, NetworkData)) };
        self.status_panel.on_network_data(token, data);
        self.sync_overlay_hooks();
    }

    fn handle_panel_action(&mut self, act: PanelAction) {
        match act {
            PanelAction::None => {}
            PanelAction::Close => self.close_panel(),
            PanelAction::OpenSettings => {
                self.close_panel_immediate();
                self.open_settings(None);
            }
            PanelAction::NotificationCenter => {
                self.close_panel();
                crate::topbar::panel::trigger_notification_center();
            }
            PanelAction::LockScreen => {
                self.close_panel_immediate();
                self.on_menu(M_LOCK);
            }
            PanelAction::Sleep => {
                self.close_panel_immediate();
                self.on_menu(M_SLEEP);
            }
            PanelAction::VolumeChanged(v, m) => {
                for bar in &mut self.topbars {
                    bar.status.volume = Some((v, m));
                    invalidate(bar.hwnd);
                }
            }
            PanelAction::BrightnessModeChanged(mode) => {
                self.config.topbar.brightness_mode = mode;
                let _ = self.store.save_config(&self.config);
            }
            PanelAction::ImeChanged { close } => {
                self.sync_ime_status(true);
                unsafe {
                    // 外部窗口异步处理输入法切换后，65ms 二次校准确保顶部栏与输入法真实状态一致
                    let _ = SetTimer(self.hwnd, TIMER_IME_RECHECK, 65, None);
                }
                if close {
                    self.close_panel();
                }
            }
            PanelAction::ToggleTheme => {
                let next = if self.config.appearance.is_dark() { "light" } else { "dark" };
                self.config.appearance.theme = next.into();
                let _ = self.store.save_config(&self.config);
                self.apply_config(false);
                if self.status_panel.is_open() {
                    let prev_fg = self.live_external_foreground();
                    let bi = self.status_panel_bar.as_ref().map(|(idx, _)| *idx).unwrap_or(0);
                    let (anchor, dpi) = self
                        .topbars
                        .get(bi)
                        .map(|b| {
                            let mut wr = RECT::default();
                            let _ = unsafe { GetWindowRect(b.hwnd, &mut wr) };
                            let r = b.rect_of(&Hit::Control).unwrap_or_default();
                            (
                                RECT {
                                    left: wr.left + r.left,
                                    top: wr.top + r.top,
                                    right: wr.left + r.right,
                                    bottom: wr.top + r.bottom,
                                },
                                b.dpi,
                            )
                        })
                        .unwrap_or((RECT::default(), 96));
                    let ptr = app_ptr();
                    let main_hwnd = self.hwnd;
                    let appearance = self.config.appearance.clone();
                    self.status_panel.open(ptr, main_hwnd, PanelKind::Control, anchor, dpi, prev_fg, &appearance);
                    self.mark_overlay_opened();
                }
            }
            PanelAction::SwitchKind(kind) => {
                if let Some(bi) = self.topbars.iter().position(|_| true) {
                    let hit = match kind {
                        PanelKind::Network => Hit::Network,
                        PanelKind::Brightness => Hit::Brightness,
                        PanelKind::Volume => Hit::Volume,
                        PanelKind::Battery => Hit::Battery,
                        PanelKind::Ime => Hit::Ime,
                        PanelKind::Clock => Hit::Clock,
                        PanelKind::Control => Hit::Control,
                    };
                    self.toggle_status_panel(bi, kind, hit);
                }
            }
        }
    }

    pub fn paint_preview(&mut self) {
        self.window_preview.paint(&self.icons);
    }

    pub fn preview_mouse_move(&mut self, x: i32, y: i32) {
        self.preview_leave_at = None;
        self.mouse_in_dock = true;
        self.hide_at = None;
        self.window_preview.on_mouse_move(x, y);
    }

    pub fn preview_mouse_leave(&mut self) {
        self.window_preview.on_mouse_leave();
    }

    pub fn preview_lbutton_down(&mut self, x: i32, y: i32) {
        self.window_preview.on_lbutton_down(x, y);
    }

    pub fn preview_lbutton_up(&mut self, x: i32, y: i32) {
        match self.window_preview.on_lbutton_up(x, y) {
            PreviewClick::Activate(h) => {
                self.close_window_preview();
                self.switch_app_window(HWND(h as *mut _), false, false);
            }
            PreviewClick::Close(h) => {
                self.close_window_preview();
                items::close_window(HWND(h as *mut _));
            }
            PreviewClick::None => {}
        }
    }

    fn open_popover(&mut self, bi: usize) {
        if let TraySeed::Loading(pending) = &mut self.tray_seed {
            let hwnd = self.topbars[bi].hwnd;
            *pending = (*pending != Some(hwnd)).then_some(hwnd);
            return;
        }
        self.tray_tip.clear(self.hwnd);
        self.tray_gate.clear_suppressed();
        self.clear_tray_context();
        self.close_context_menu_immediate();
        self.close_panel_immediate();
        self.close_window_preview();
        self.sync_shelf_items();
        let (anchor, items, pinned) = {
            let bar = &self.topbars[bi];
            let mut wr = RECT::default();
            let _ = unsafe { GetWindowRect(bar.hwnd, &mut wr) };
            let r = bar.rect_of(&Hit::TrayToggle).unwrap_or_default();
            (
                RECT {
                    left: wr.left + r.left,
                    top: wr.top + r.top,
                    right: wr.left + r.right,
                    bottom: wr.top + r.bottom,
                },
                bar.tray_items.clone(),
                bar.pinned.clone(),
            )
        };
        let prev_fg = self.live_external_foreground();
        let ptr = app_ptr();
        let appearance = self.config.appearance.clone();
        // 多屏模式下先立即收起其他显示器上的收纳浮层，保持单一活动浮层
        for (idx, other) in self.topbars.iter_mut().enumerate() {
            if idx != bi {
                if let Some(p) = other.popover.as_mut() {
                    if p.visible {
                        unsafe {
                            let _ = SetWindowLongPtrW(p.hwnd, GWLP_USERDATA, 0);
                        }
                        p.close();
                        unsafe {
                            let _ = SetWindowLongPtrW(p.hwnd, GWLP_USERDATA, ptr as isize);
                        }
                    }
                }
            }
        }
        let bar = &mut self.topbars[bi];
        if bar.popover.is_none() {
            match Popover::new(ptr, bar.dpi) {
                Ok(p) => bar.popover = Some(p),
                Err(e) => {
                    crate::log::log(&format!("托盘浮层创建失败: {e}"));
                    return;
                }
            }
        }
        let need_anim = if let Some(p) = bar.popover.as_mut() {
            p.open(anchor, items, pinned, prev_fg, &appearance);
            p.is_animating()
        } else {
            false
        };
        self.sync_topbar_active();
        self.mark_overlay_opened();
        if need_anim {
            self.ensure_frame();
        }
        // 打开收纳格仅执行主托盘轻量刷新，不再静默展开原生折叠面板以免交替显示
        self.refresh_tray();
    }

    fn clear_popover_tracking(&mut self) {
        if self.tray_tip.owner().is_some_and(|owner| self.popover_owner(owner).is_some()) {
            self.tray_tip.clear(self.hwnd);
        }
        if self
            .tray_gate
            .suppressed
            .as_ref()
            .is_some_and(|(owner, _)| self.popover_owner(*owner).is_some())
        {
            self.tray_gate.clear_suppressed();
        }
        // 仅当右键菜单确实来自收纳浮层时才联动清理上下文，避免关闭收纳格误伤顶部栏菜单跟踪
        if self.tray_gate.context.as_ref().is_some_and(|ctx| ctx.is_popover) {
            self.tray_gate.context = None;
            unsafe { let _ = KillTimer(self.hwnd, TIMER_TRAY_CONTEXT); }
        }
        if let TraySeed::Loading(pending) = &mut self.tray_seed {
            *pending = None;
        }
    }

    /// 触发收纳浮层平滑收起（若开启减弱动态效果则立即隐藏）。
    pub fn close_popover(&mut self) {
        self.clear_popover_tracking();
        let reduce = self.config.appearance.reduce_motion;
        let ptr = app_ptr() as isize;
        let mut animating = false;
        let mut finished_immediately = false;
        for bar in &mut self.topbars {
            if let Some(p) = bar.popover.as_mut() {
                if p.visible {
                    unsafe {
                        let _ = SetWindowLongPtrW(p.hwnd, GWLP_USERDATA, 0);
                    }
                    let still_anim = p.begin_close(reduce);
                    unsafe {
                        let _ = SetWindowLongPtrW(p.hwnd, GWLP_USERDATA, ptr);
                    }
                    invalidate(bar.hwnd);
                    if still_anim {
                        animating = true;
                    } else {
                        finished_immediately = true;
                    }
                }
            }
        }
        self.sync_topbar_active();
        self.sync_overlay_hooks();
        if animating {
            self.ensure_frame();
        }
        if finished_immediately && !self.topbars.iter().any(|b| b.popover.as_ref().is_some_and(|p| p.visible)) {
            self.flush_pending_color_samples();
        }
    }

    /// 立即隐藏所有收纳浮层并释放绘图缓冲（用于退出、重建与独占面板切换）。
    pub fn close_popover_immediate(&mut self) {
        self.clear_popover_tracking();
        let ptr = app_ptr() as isize;
        let mut closed = false;
        for bar in &mut self.topbars {
            if let Some(p) = bar.popover.as_mut() {
                if p.visible {
                    unsafe {
                        let _ = SetWindowLongPtrW(p.hwnd, GWLP_USERDATA, 0);
                    }
                    p.close();
                    unsafe {
                        let _ = SetWindowLongPtrW(p.hwnd, GWLP_USERDATA, ptr);
                    }
                    invalidate(bar.hwnd);
                    closed = true;
                }
            }
        }
        if closed {
            self.sync_topbar_active();
            self.flush_pending_color_samples();
        }
        self.sync_overlay_hooks();
    }

    /// Explorer 或应用菜单接管焦点时收纳格仍然可见，菜单自行关闭后再收起。
    pub fn popover_deactivated(&mut self, hwnd: HWND, next: HWND) {
        let next = if next.0.is_null() { unsafe { GetForegroundWindow() } } else { next };
        if matches!(self.tray_work, Some(TrayWork::Refresh { reading_overflow: true, .. }))
            && (next.0.is_null()
                || taskbar::primary_taskbar().is_some_and(|tray| taskbar::window_pid(tray) == taskbar::window_pid(next)))
        {
            return;
        }
        if !self.tray_gate.is_popover_owner(hwnd) {
            self.close_popover();
        }
    }

    fn track_tray_context(&mut self) {
        let Some(ctx) = self.tray_gate.context.as_ref() else { return };
        let Some(menu) = ctx.menu else { return };
        if !taskbar::is_visible(menu) {
            if ctx.is_popover {
                self.close_popover();
            } else {
                self.clear_tray_context();
            }
            return;
        }
        if let (Some(anchor), Some(until)) = (ctx.anchor, ctx.settle_until) {
            if Instant::now() < until {
                crate::topbar::tray_popup::keep_menu_at_anchor(menu, anchor);
            }
        }
    }

    pub fn popover_mouse_move(&mut self, hwnd: HWND, x: i32, y: i32) {
        let Some(bi) = self.popover_owner(hwnd) else { return };
        let mut sb_dragging = false;
        if let Some(p) = self.topbars[bi].popover.as_mut() {
            if !p.is_open() {
                return;
            }
            p.on_mouse_move(x, y);
            sb_dragging = p.sb_drag.is_some();
        }
        if sb_dragging {
            self.tray_tip.clear(self.hwnd);
        } else {
            self.update_tray_tip(hwnd, x, y);
        }
    }

    pub fn popover_mouse_leave(&mut self, hwnd: HWND) {
        if self.tray_tip.owner() == Some(hwnd) {
            self.tray_tip.clear(self.hwnd);
        }
        // 忽略右键兜底归还光标期间滞后到达的 WM_MOUSELEAVE，仅在物理光标确实移出图标后解除抑制
        if self
            .tray_gate
            .suppressed
            .as_ref()
            .is_some_and(|(owner, key)| *owner == hwnd && !self.cursor_on_tray_item(*owner, key))
        {
            self.tray_gate.clear_suppressed();
        }
        let Some(bi) = self.popover_owner(hwnd) else { return };
        if let Some(p) = self.topbars[bi].popover.as_mut() {
            if p.is_open() {
                p.on_mouse_leave();
            }
        }
    }

    pub fn popover_wheel(&mut self, hwnd: HWND, delta: i16) {
        self.tray_tip.clear(self.hwnd);
        let Some(bi) = self.popover_owner(hwnd) else { return };
        let bar = &mut self.topbars[bi];
        if let Some(p) = bar.popover.as_mut() {
            if !p.is_open() {
                return;
            }
            let step = if delta > 0 { -1i32 } else { 1i32 };
            let next = (p.scroll as i32 + step).clamp(0, p.scroll_max() as i32) as usize;
            if next != p.scroll {
                p.press = None;
                p.sb_drag = None;
                p.scroll = next;
                p.render();
            }
        }
    }

    pub fn popover_lbutton_down(&mut self, hwnd: HWND, x: i32, y: i32) {
        self.tray_tip.clear(self.hwnd);
        self.tray_gate.clear_suppressed();
        let Some(bi) = self.popover_owner(hwnd) else { return };
        let mut capture_sb = false;
        if let Some(p) = self.topbars[bi].popover.as_mut() {
            if !p.is_open() {
                return;
            }
            capture_sb = p.on_lbutton_down(x, y);
        }
        if capture_sb {
            unsafe {
                let _ = windows::Win32::UI::Input::KeyboardAndMouse::SetCapture(hwnd);
            }
        }
    }

    pub fn popover_rbutton_down(&mut self) {
        self.tray_tip.clear(self.hwnd);
    }

    pub fn popover_lbutton_up(&mut self, hwnd: HWND, x: i32, y: i32) {
        let Some(bi) = self.popover_owner(hwnd) else { return };
        let (toggle_key, had_sb_drag) = {
            let Some(p) = self.topbars[bi].popover.as_mut() else { return };
            if !p.is_open() {
                return;
            }
            let was_drag = p.sb_drag.is_some();
            (p.on_lbutton_up(x, y), was_drag)
        };
        if had_sb_drag {
            unsafe {
                if windows::Win32::UI::Input::KeyboardAndMouse::GetCapture() == hwnd {
                    let _ = windows::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture();
                }
            }
        }
        if let Some(key) = toggle_key {
            self.toggle_tray_pin(&key);
        }
    }

    pub fn popover_capture_lost(&mut self, hwnd: HWND) {
        let Some(bi) = self.popover_owner(hwnd) else { return };
        if let Some(p) = self.topbars[bi].popover.as_mut() {
            if p.is_open() {
                p.on_capture_lost();
            }
        }
    }

    pub fn popover_rclick(&mut self, hwnd: HWND, x: i32, y: i32) {
        let Some(bi) = self.popover_owner(hwnd) else { return };
        let Some(p) = self.topbars[bi].popover.as_ref() else { return };
        if !p.is_open() {
            return;
        }
        let Some(index) = p.index_at(x, y) else { return };
        let Some(item) = p.items.get(index).cloned() else { return };
        let Some(anchor) = p.cell_rect(index).and_then(|icon| tray_anchor(hwnd, icon)) else { return };
        let Some(p) = self.topbars[bi].popover.as_mut() else { return };
        p.set_context_key(Some(item.key.clone()));
        self.invoke_tray(TrayClick { target: TrayClickTarget::Shelf(item), anchor: Some(anchor), owner: hwnd, is_popover: true });
    }

    /// 切换某应用/托盘图标「固定到顶部栏 / 收进折叠区」。
    pub fn toggle_tray_pin(&mut self, key: &str) {
        let mut keys = self.config.topbar.pinned_tray_keys.clone();
        if let Some(pos) = keys.iter().position(|k| k == key) {
            keys.remove(pos);
        } else {
            keys.push(key.to_string());
        }
        self.apply_pinned_tray_keys(keys);
    }

}

// ---------- 窗口过程 ----------

unsafe extern "system" fn main_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let taskbar_created = TASKBAR_CREATED.load(Ordering::SeqCst);
    let shell_hook = SHELL_HOOK_MSG.load(Ordering::SeqCst);
    match msg {
        WM_APP_IPC => {
            let mut result = LRESULT(0);
            with_app(hwnd, |app| result = app.on_ipc(wparam.0));
            return result;
        }
        WM_CLOSE => {
            with_app(hwnd, |app| app.quit());
            return LRESULT(0);
        }
        WM_DESTROY => {
            unsafe { PostQuitMessage(0) };
            return LRESULT(0);
        }
        WM_ENDSESSION => {
            if wparam.0 != 0 {
                with_app(hwnd, |app| app.shutdown());
            }
            return LRESULT(1);
        }
        _ => {}
    }
    with_app(hwnd, |app| match msg {
        WM_APP_TRAY => app.on_tray(lparam.0 as u32),
        WM_APP_COLOR => app.on_color(lparam.0),
        WM_APP_DOCK_COLOR => app.on_dock_color(lparam.0),
        crate::dock::icons::WM_APP_ICON => app.on_icon(lparam.0),
        crate::monitor::WM_APP_MONITOR => app.on_monitor_event(),
        crate::monitor::WM_APP_NAMES_READY => {
            // 只迁移当前列表，不覆盖用户在等待期间的增删、改名与排序。
            app.store.migrate_dock_labels(&mut app.dock_items);
            app.on_monitor_event();
        }
        WM_APP_TASKBAR_RESHOW => app.taskbar.run_rehide(HWND(lparam.0 as *mut _)),
        WM_APP_IME_SYNC => app.sync_ime_status(true),
        crate::topbar::status::WM_APP_STATUS => {}
        crate::topbar::tray_mirror::WM_APP_TRAY_ITEMS => {
            if lparam.0 != 0 {
                app.on_tray_refresh(*Box::from_raw(lparam.0 as *mut (Arc<CancelSignal>, TraySnapshot)));
            }
        }
        crate::topbar::tray_mirror::WM_APP_TRAY_SEED => {
            if lparam.0 != 0 {
                app.on_tray_seed(*Box::from_raw(lparam.0 as *mut TraySnapshot));
            }
        }
        crate::topbar::tray_mirror::WM_APP_TRAY_INVOKED => {
            if lparam.0 != 0 {
                app.on_tray_invoked(*Box::from_raw(lparam.0 as *mut (Arc<CancelSignal>, TrayInvocation)));
            }
        }
        WM_APP_TRAY_COVER_ZORDER => app.raise_dock_above_tray_cover(),
        crate::attention::WM_APP_ATTENTION_EVENT => {
            if lparam.0 != 0 {
                app.on_attention_event(*Box::from_raw(lparam.0 as *mut crate::attention::RawEvent));
            }
        }
        crate::topbar::tray_mirror::WM_APP_TRAY_ICONS_CHANGED => app.redraw_shelf_views(),
        crate::topbar::panel::WM_APP_PANEL_DATA => app.on_panel_data(lparam.0),
        crate::topbar::brightness::WM_APP_BRIGHTNESS_DATA => {
            if lparam.0 != 0 {
                let event = *Box::from_raw(lparam.0 as *mut crate::topbar::brightness::Event);
                app.status_panel.on_brightness_data(event);
                app.sync_overlay_hooks();
            }
        }
        WM_APP_OVERLAY_DISMISS => app.on_overlay_dismiss(wparam.0),
        WM_APP_OVERLAY_WHEEL => app.on_overlay_wheel(wparam.0, lparam.0 as i16),
        WM_APP_OVERLAY_KEY => app.on_overlay_key(wparam.0, lparam.0 as u32),
        WM_APP_PANEL_DRAG_MOVE => app.panel_drag_move_screen(
            wparam.0,
            crate::win32::get_x_lparam(lparam.0),
            crate::win32::get_y_lparam(lparam.0),
        ),
        WM_APP_PANEL_DRAG_UP => app.panel_drag_up_screen(
            wparam.0,
            crate::win32::get_x_lparam(lparam.0),
            crate::win32::get_y_lparam(lparam.0),
        ),
        crate::topbar::WM_APP_APPBAR => {}
        crate::update::WM_APP_UPDATE_REQUEST => app.request_update(),
        crate::update::prompt::WM_APP_UPDATE_PROMPT => app.handle_update_prompt(),
        WM_HOTKEY => app.on_hotkey(wparam.0 as i32),
        WM_TIMER => app.on_timer(wparam.0),
        WM_DISPLAYCHANGE => {
            app.display_dirty_at = Some(Instant::now());
        }
        WM_SETTINGCHANGE => {
            // 仅在系统主题或壁纸切换时刷新配色，严格忽略 SPI_SETWORKAREA(0x002F) 防止 AppBar 死循环闪烁
            if crate::topbar::is_wallpaper_setting_change(wparam.0, lparam.0) {
                color_sync::invalidate_wallpaper_cache();
                if app.topbars.is_empty() {
                    app.on_theme_changed();
                }
            } else if crate::topbar::is_theme_setting_change(lparam.0) {
                app.on_theme_changed();
                // 外观切换会让托盘整体重绘，短暂抑制提醒触发避免群闪。
                app.tray_icons.suppress_attention(ATTENTION_RESUBSCRIBE_SUPPRESS);
            }
        }
        WM_DPICHANGED => app.display_dirty_at = Some(Instant::now()),
        _ if msg == taskbar_created && taskbar_created != 0 => app.on_taskbar_created(),
        _ if msg == shell_hook && shell_hook != 0 => app.on_shell_hook(wparam.0, lparam.0),
        _ => {}
    });
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::TopbarCfg;
    use crate::monitor::MaximizedWindow;

    #[test]
    fn tray_focus_tracks_discrete_input_and_ignores_pointer_motion() {
        let sequence = DISCRETE_INPUT_SEQUENCE.with(Arc::clone);
        let before = sequence.load(Ordering::Relaxed);
        let click = CancelSignal::new();
        click.watch_click_input(sequence.clone(), before);
        count_tray_input(WM_MOUSEMOVE, 0);
        count_tray_input(WM_KEYDOWN, crate::topbar::tray_popup::TRAY_INPUT_EXTRA_INFO);
        count_tray_input(WM_LBUTTONDOWN, crate::topbar::tray_popup::TRAY_INPUT_EXTRA_INFO);
        assert!(click.can_retry_click(0));
        count_tray_input(WM_MOUSEHWHEEL, 0);
        count_tray_input(WM_LBUTTONDOWN, 0);
        count_tray_input(WM_SYSKEYDOWN, 0);
        assert_eq!(sequence.load(Ordering::Relaxed), before.wrapping_add(3));
        assert!(!click.can_retry_click(0));
    }

    #[test]
    fn caption_probe_catches_in_place_preview_close_then_goes_idle() {
        // 最后一次输入后，每 200ms 校对；即使第一次仍是预览动画，第二次也能取到原色。
        let mut last = None;
        let mut probes = Vec::new();
        for now in (1100..=3100).step_by(200) {
            if caption_probe_due(now, 1000, last) {
                probes.push(now);
                last = Some(now);
            }
        }
        assert_eq!(probes, [1100, 1500]);
        // 关闭前刚采过一次时，第一轮被限频，仍能在动画结束后补采。
        assert!(!caption_probe_due(1200, 1000, Some(990)));
        assert!(caption_probe_due(1400, 1000, Some(990)));
        assert!(caption_probe_due(1800, 1000, Some(1400)));
        // 连续操作时不逐次采样，系统运行约 49.7 天后计数回绕仍按实际间隔判断。
        assert!(!caption_probe_due(1700, 1699, last));
        assert!(caption_probe_due(1900, 1899, last));
        assert!(caption_probe_due(100, u32::MAX - 10, Some(u32::MAX - 320)));
        assert!(!caption_probe_due(100, u32::MAX - 10, Some(u32::MAX - 80)));
    }

    #[test]
    fn transient_popups_do_not_break_maximized_bar_fusion() {
        let mut snap = MonitorState::default();
        snap.maximized_windows.push(MaximizedWindow {
            monitor: 1001,
            hwnd: 5001,
            exe: r"C:\Program Files\Google\Chrome\Application\chrome.exe".into(),
            rect: RECT { left: 0, top: 30, right: 1920, bottom: 1080 },
        });
        snap.maximized_windows.push(MaximizedWindow {
            monitor: 1002,
            hwnd: 5002,
            exe: r"C:\Users\demo\AppData\Local\Programs\Microsoft VS Code\Code.exe".into(),
            rect: RECT { left: 1920, top: 30, right: 3840, bottom: 1080 },
        });

        let mut cfg = TopbarCfg::default();
        cfg.adaptive_maximized_color = true;
        cfg.adaptive_color_exclude = vec!["code.exe".into()];

        // Monitor 1001 有最大化 Chrome 且未被排除，即使前台瞬态变为 0 或系统浮窗，仍保持融合 Chrome
        assert_eq!(App::bar_fusion_target(&snap, 1001, &cfg), Some(5001));
        // Monitor 1002 为排除列表内的 VS Code，返回 None
        assert_eq!(App::bar_fusion_target(&snap, 1002, &cfg), None);
        // 无最大化窗口的显示器返回 None
        assert_eq!(App::bar_fusion_target(&snap, 9999, &cfg), None);

        // 全屏或关闭自适应融合开关时应统一退回玻璃色
        snap.fullscreen = true;
        assert_eq!(App::bar_fusion_target(&snap, 1001, &cfg), None);
        snap.fullscreen = false;
        cfg.adaptive_maximized_color = false;
        assert_eq!(App::bar_fusion_target(&snap, 1001, &cfg), None);
    }

    #[test]
    fn desktop_and_tray_classes_are_filtered_from_foreground_actions() {
        assert!(is_desktop_class("WinDockTopBar"));
        assert!(is_desktop_class("WinDockContextMenu"));
        assert!(!is_desktop_class(crate::settings::CLASS_SETTINGS));
        assert!(is_desktop_class("#32768"));
        assert!(is_desktop_class("Windows.UI.Input.InputSite.WindowClass"));
        assert!(is_desktop_class("TopLevelWindowForOverflowXamlIsland"));
        assert!(is_desktop_class("Xaml_WindowedPopupClass"));
        assert!(!is_desktop_class("Chrome_WidgetWin_1"));
    }

    #[test]
    fn hold_app_restores_nested_reentrancy_depth() {
        assert!(!handler_busy());
        hold_app(|| {
            assert!(handler_busy());
            hold_app(|| {
                assert!(handler_busy());
            });
            assert!(handler_busy());
        });
        assert!(!handler_busy());
    }

    #[test]
    fn restart_item_is_placed_directly_above_exit_in_menus() {
        assert_eq!(App::taskbar_menu_label_for(true, false), "显示 Windows 任务栏");
        assert_eq!(App::taskbar_menu_label_for(true, true), "重新隐藏 Windows 任务栏");
        assert_eq!(App::taskbar_menu_label_for(false, false), "隐藏 Windows 任务栏");

        let product = App::product_menu_items(true, true, "显示 Windows 任务栏");
        // 产品菜单每个动作都有独立图标，分隔线不占图标。
        let mut icons = std::collections::HashSet::new();
        for item in product.iter().filter(|it| !it.separator) {
            assert!(!item.icon.is_empty() && icons.insert(item.icon));
        }
        let exit_idx = product.iter().position(|it| !it.separator && it.id == M_EXIT).unwrap();
        assert_eq!(exit_idx, product.len() - 1);
        assert_eq!(product[exit_idx - 1].id, M_RESTART_APP);
        assert_eq!(product[exit_idx - 1].label, "重启 WinDock");
        assert!(!product[exit_idx - 1].danger);
        assert!(product[exit_idx].danger);

        let tray = App::tray_menu_items(true, true, "显示 Windows 任务栏", MenuItem::normal(M_STARTUP, "开机自启"));
        let tray_exit_idx = tray.iter().position(|it| !it.separator && it.id == M_EXIT).unwrap();
        assert_eq!(tray_exit_idx, tray.len() - 1);
        assert_eq!(tray[tray_exit_idx - 1].id, M_RESTART_APP);
        assert_eq!(tray[tray_exit_idx - 1].label, "重启 WinDock");
        assert!(!tray[tray_exit_idx - 1].danger);
    }

    #[test]
    fn restart_wait_args_include_guard_pid_only_when_nonzero() {
        assert_eq!(
            App::restart_wait_args(1234, 0),
            vec!["--restart-wait", "--parent-pid", "1234"]
        );
        assert_eq!(
            App::restart_wait_args(1234, 5678),
            vec!["--restart-wait", "--parent-pid", "1234", "--guard-pid", "5678"]
        );
    }

    #[test]
    fn dock_rightmost_settings_entry_uses_product_name() {
        let mut with_trash = Vec::new();
        App::append_builtin_right_entries(&mut with_trash, true);
        assert_eq!(with_trash.len(), 2);
        assert_eq!(with_trash[0].kind, FuncKind::Trash);
        assert_eq!(with_trash[0].label, "回收站");
        assert_eq!(with_trash[1].kind, FuncKind::Settings);
        assert_eq!(with_trash[1].label, "WinDock 设置");

        let mut without_trash = Vec::new();
        App::append_builtin_right_entries(&mut without_trash, false);
        assert_eq!(without_trash.len(), 1);
        assert_eq!(without_trash[0].kind, FuncKind::Settings);
        assert_eq!(without_trash[0].label, "WinDock 设置");
    }

    #[test]
    fn topbar_right_click_suppresses_only_source_icon_tooltip_and_allows_other_icons() {
        use crate::config::Appearance;
        let mon = crate::win32::primary_monitor().unwrap_or(MonitorInfo {
            hmonitor: windows::Win32::Graphics::Gdi::HMONITOR::default(),
            rect: RECT { left: 0, top: 0, right: 1920, bottom: 1080 },
            work: RECT { left: 0, top: 0, right: 1920, bottom: 1080 },
            dpi: 96,
            primary: true,
        });
        let cfg = TopbarCfg::default();
        let app_cfg = Appearance::default();
        let mut bar = TopBar::new(std::ptr::null_mut(), mon, &cfg, &app_cfg)
            .expect("TopBar test window should create");
        let mk_item = |key: &str, name: &str, tip: &str| TrayItem {
            key: key.into(),
            name: name.into(),
            native_tip: Some(tip.into()),
            uia_key: Some(key.into()),
            registration: None,
            legacy_slot: None,
            legacy_keys: Vec::new(),
            overflow: false,
            app_exe: None,
            app_icon_key: None,
            owner_pid: None,
            app_hwnds: Vec::new(), callback_hwnd: None, callback_uid: None, owner_pids: Vec::new(),
        };
        let items = vec![
            mk_item("k_a", "App A", "应用 A 状态"),
            mk_item("k_b", "App B", "应用 B 状态"),
        ];
        bar.tray_items = items.clone();
        bar.pinned = vec!["k_a".into(), "k_b".into()];
        bar.layout(&cfg);

        let mut popover = Popover::new(std::ptr::null_mut(), bar.dpi)
            .expect("Popover test window should create");
        popover.items = items;
        popover.visible = true;
        let pop_hwnd = popover.hwnd;
        bar.popover = Some(popover);

        let topbars = [bar];
        let bar_hwnd = topbars[0].hwnd;
        let rect_a = topbars[0].rect_of(&Hit::TrayIcon("k_a".into())).unwrap();
        let rect_b = topbars[0].rect_of(&Hit::TrayIcon("k_b".into())).unwrap();
        let center_of = |r: RECT| ((r.left + r.right) / 2, (r.top + r.bottom) / 2);
        let (ax, ay) = center_of(rect_a);
        let (bx, by) = center_of(rect_b);

        let pop_ref = topbars[0].popover.as_ref().unwrap();
        let pop_rect_a = pop_ref.cell_rect(0).unwrap();
        let pop_rect_b = pop_ref.cell_rect(1).unwrap();
        let (pax, pay) = center_of(pop_rect_a);
        let (pbx, pby) = center_of(pop_rect_b);

        let menu_hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST,
                w!("Static"),
                w!(""),
                WS_POPUP | WS_VISIBLE,
                0,
                0,
                120,
                80,
                None,
                None,
                crate::win32::hinstance(),
                None,
            )
            .unwrap()
        };

        let mut gate = TrayTipGate::default();
        // 1) 无右键菜单时，顶部栏与收纳格的各图标都能正常解析出悬浮提示
        let (t, _, _, _) = App::resolve_tray_tip_target(&topbars, &gate, bar_hwnd, ax, ay);
        assert_eq!(t.as_ref().map(|v| v.key.as_str()), Some("k_a"));
        let (t, _, _, _) = App::resolve_tray_tip_target(&topbars, &gate, pop_hwnd, pax, pay);
        assert_eq!(t.as_ref().map(|v| v.key.as_str()), Some("k_a"));

        // 2) 顶部栏图标 k_a 弹出右键菜单期间：鼠标留在 k_a 不显示，移动到 k_b 正常显示
        gate.context = Some(TrayContext {
            owner: bar_hwnd,
            key: "k_a".into(),
            is_popover: false,
            menu: Some(menu_hwnd),
            anchor: None,
            settle_until: None,
        });
        assert!(!gate.is_popover_owner(pop_hwnd));
        let (t_a, _, _, hk_a) = App::resolve_tray_tip_target(&topbars, &gate, bar_hwnd, ax, ay);
        assert!(t_a.is_none());
        assert_eq!(hk_a.as_deref(), Some("k_a"));
        let (t_b, _, _, hk_b) = App::resolve_tray_tip_target(&topbars, &gate, bar_hwnd, bx, by);
        assert_eq!(t_b.as_ref().map(|v| v.key.as_str()), Some("k_b"));
        assert_eq!(hk_b.as_deref(), Some("k_b"));
        // 同名图标在收纳格（不同宿主窗口）不受顶部栏右键菜单影响
        let (t_pop_a, _, _, _) = App::resolve_tray_tip_target(&topbars, &gate, pop_hwnd, pax, pay);
        assert_eq!(t_pop_a.as_ref().map(|v| v.key.as_str()), Some("k_a"));

        // 3) 菜单关闭后清理上下文，原图标恢复正常悬浮预览
        unsafe {
            let _ = ShowWindow(menu_hwnd, SW_HIDE);
        }
        assert!(!taskbar::is_visible(menu_hwnd));
        gate.context = None;
        let (t_a_after, _, _, _) = App::resolve_tray_tip_target(&topbars, &gate, bar_hwnd, ax, ay);
        assert_eq!(t_a_after.as_ref().map(|v| v.key.as_str()), Some("k_a"));

        // 4) 收纳格图标 k_a 弹出右键菜单期间：留在 k_a 不显示，移动到 k_b 正常显示
        unsafe {
            let _ = ShowWindow(menu_hwnd, SW_SHOWNA);
        }
        gate.context = Some(TrayContext {
            owner: pop_hwnd,
            key: "k_a".into(),
            is_popover: true,
            menu: Some(menu_hwnd),
            anchor: None,
            settle_until: None,
        });
        assert!(gate.is_popover_owner(pop_hwnd));
        let (t_pa, from_pop, _, _) = App::resolve_tray_tip_target(&topbars, &gate, pop_hwnd, pax, pay);
        assert!(from_pop);
        assert!(t_pa.is_none());
        let (t_pb, _, _, _) = App::resolve_tray_tip_target(&topbars, &gate, pop_hwnd, pbx, pby);
        assert_eq!(t_pb.as_ref().map(|v| v.key.as_str()), Some("k_b"));

        // 5) 未捕获到菜单窗口句柄的兜底抑制：停留在 k_a 抑制，移动到 k_b 正常显示并解除旧抑制
        gate.context = None;
        gate.suppressed = Some((bar_hwnd, "k_a".into()));
        let (t_sup_a, _, _, hk_sup_a) = App::resolve_tray_tip_target(&topbars, &gate, bar_hwnd, ax, ay);
        assert!(t_sup_a.is_none());
        gate.update_hover(bar_hwnd, hk_sup_a.as_deref());
        assert!(gate.suppressed.is_some());
        let (t_sup_b, _, _, hk_sup_b) = App::resolve_tray_tip_target(&topbars, &gate, bar_hwnd, bx, by);
        assert_eq!(t_sup_b.as_ref().map(|v| v.key.as_str()), Some("k_b"));
        gate.update_hover(bar_hwnd, hk_sup_b.as_deref());
        assert!(gate.suppressed.is_none());

        // 6) 验证 TrayTooltip::track 与 target_id 在抑制和恢复路径下的真实状态联动
        let mut tip = TrayTooltip::default();
        tip.track(bar_hwnd, t_a_after, false);
        assert_eq!(tip.target_id(), Some((bar_hwnd, "k_a")));
        tip.track(bar_hwnd, t_a, false);
        assert_eq!(tip.target_id(), None);
        tip.track(bar_hwnd, t_b, false);
        assert_eq!(tip.target_id(), Some((bar_hwnd, "k_b")));
        tip.clear(bar_hwnd);
        assert_eq!(tip.target_id(), None);

        unsafe {
            let _ = DestroyWindow(menu_hwnd);
        }
        for mut b in topbars {
            b.destroy();
        }
    }

    #[test]
    fn non_activating_overlay_mouse_hook_routes_clicks_wheel_and_slider_drag() {
        let card = RECT { left: 1600, top: 34, right: 1880, bottom: 260 };
        let toggle = RECT { left: 1700, top: 0, right: 1740, bottom: 30 };
        let dock_cap = RECT { left: 500, top: 1000, right: 1400, bottom: 1070 };
        let mut st = OverlayHookState {
            main_hwnd: 100,
            generation: 7,
            overlay_rects: vec![card],
            topbar_toggle_rects: vec![toggle],
            dock_rects: vec![dock_cap],
            popover_rect: Some(card),
            context_menu_open: false,
            context_menu_has_hover: false,
            panel_dragging_slider: false,
            panel_win_rect: Some(RECT { left: 1600, top: 30, right: 1880, bottom: 260 }),
            tray_menu_active: false,
        };

        // 点击浮层卡片内部、顶部栏切换按钮及单击预览期间的 Dock 左键不提前关闭，点空白或外部应用则关闭
        assert_eq!(eval_mouse_ll(&st, WM_LBUTTONDOWN, POINT { x: 1700, y: 100 }, 0), MouseHookDecision::PassThrough);
        assert_eq!(eval_mouse_ll(&st, WM_LBUTTONDOWN, POINT { x: 1720, y: 15 }, 0), MouseHookDecision::PassThrough);
        assert_eq!(eval_mouse_ll(&st, WM_LBUTTONDOWN, POINT { x: 700, y: 1030 }, 0), MouseHookDecision::PassThrough);
        assert_eq!(eval_mouse_ll(&st, WM_RBUTTONDOWN, POINT { x: 700, y: 1030 }, 0), MouseHookDecision::DismissOverlay);
        assert_eq!(eval_mouse_ll(&st, WM_LBUTTONDOWN, POINT { x: 1700, y: 31 }, 0), MouseHookDecision::DismissOverlay);
        assert_eq!(eval_mouse_ll(&st, WM_RBUTTONDOWN, POINT { x: 400, y: 500 }, 0), MouseHookDecision::DismissOverlay);

        // 收纳浮层悬停滚轮直接转发并消费，外部滚轮透传
        assert_eq!(eval_mouse_ll(&st, WM_MOUSEWHEEL, POINT { x: 1700, y: 100 }, -120), MouseHookDecision::ConsumePopoverWheel(-120));
        assert_eq!(eval_mouse_ll(&st, WM_MOUSEWHEEL, POINT { x: 500, y: 500 }, -120), MouseHookDecision::PassThrough);

        // 原生托盘右键菜单接管期间放行外部点击与滚轮，避免误关收纳格
        st.tray_menu_active = true;
        assert_eq!(eval_mouse_ll(&st, WM_LBUTTONDOWN, POINT { x: 400, y: 500 }, 0), MouseHookDecision::PassThrough);
        assert_eq!(eval_mouse_ll(&st, WM_MOUSEWHEEL, POINT { x: 1700, y: 100 }, 120), MouseHookDecision::PassThrough);

        // 滑块拖拽期间鼠标移出面板范围仍补传移动与抬起，移回面板内部则走窗口原生消息
        st.tray_menu_active = false;
        st.panel_dragging_slider = true;
        assert_eq!(eval_mouse_ll(&st, WM_MOUSEMOVE, POINT { x: 1900, y: 120 }, 0), MouseHookDecision::ForwardPanelDragMove);
        assert_eq!(eval_mouse_ll(&st, WM_MOUSEMOVE, POINT { x: 1700, y: 120 }, 0), MouseHookDecision::PassThrough);
        assert_eq!(eval_mouse_ll(&st, WM_LBUTTONUP, POINT { x: 1900, y: 120 }, 0), MouseHookDecision::ForwardPanelDragUp);
    }

    #[test]
    fn non_activating_overlay_keyboard_hook_routes_escape_win_and_menu_nav() {
        let mut st = OverlayHookState {
            main_hwnd: 100,
            generation: 3,
            overlay_rects: vec![RECT { left: 10, top: 34, right: 200, bottom: 200 }],
            topbar_toggle_rects: Vec::new(),
            dock_rects: Vec::new(),
            popover_rect: Some(RECT { left: 10, top: 34, right: 200, bottom: 200 }),
            context_menu_open: false,
            context_menu_has_hover: false,
            panel_dragging_slider: false,
            panel_win_rect: None,
            tray_menu_active: false,
        };

        // 非菜单浮层仅拦截 Esc，并允许 Win 键在收起浮层后继续打开系统开始菜单
        assert_eq!(eval_keyboard_ll(&st, WM_KEYDOWN, VK_ESCAPE.0 as u32, false), KeyHookDecision::ConsumeAndDispatch(VK_ESCAPE.0 as u32));
        assert_eq!(eval_keyboard_ll(&st, WM_KEYDOWN, VK_DOWN.0 as u32, false), KeyHookDecision::PassThrough);
        assert_eq!(eval_keyboard_ll(&st, WM_KEYDOWN, VK_LWIN.0 as u32, false), KeyHookDecision::PassAndDismiss);
        assert_eq!(eval_keyboard_ll(&st, WM_SYSKEYDOWN, VK_RWIN.0 as u32, false), KeyHookDecision::PassAndDismiss);
        assert_eq!(eval_keyboard_ll(&st, WM_KEYUP, VK_ESCAPE.0 as u32, false), KeyHookDecision::PassThrough);

        // 下拉菜单打开后拦截上下/回车，但保留 Alt 组合键；原生托盘菜单接管期间完全放行
        st.context_menu_open = true;
        assert_eq!(eval_keyboard_ll(&st, WM_KEYDOWN, VK_DOWN.0 as u32, false), KeyHookDecision::ConsumeAndDispatch(VK_DOWN.0 as u32));
        assert_eq!(eval_keyboard_ll(&st, WM_KEYDOWN, VK_UP.0 as u32, false), KeyHookDecision::ConsumeAndDispatch(VK_UP.0 as u32));
        assert_eq!(eval_keyboard_ll(&st, WM_KEYDOWN, VK_RETURN.0 as u32, false), KeyHookDecision::ConsumeAndDispatch(VK_RETURN.0 as u32));
        assert_eq!(eval_keyboard_ll(&st, WM_SYSKEYDOWN, VK_RETURN.0 as u32, true), KeyHookDecision::PassThrough);
        st.tray_menu_active = true;
        assert_eq!(eval_keyboard_ll(&st, WM_KEYDOWN, VK_ESCAPE.0 as u32, false), KeyHookDecision::PassThrough);
    }

    #[test]
    fn topbar_toggle_hits_point_packing_and_ll_hooks_work() {
        for hit in [
            Hit::ProductMenu,
            Hit::AppMenu,
            Hit::MenuFile,
            Hit::MenuWindow,
            Hit::MenuGo,
            Hit::TrayToggle,
            Hit::Ime,
            Hit::Network,
            Hit::Brightness,
            Hit::Volume,
            Hit::Battery,
            Hit::Control,
            Hit::Clock,
        ] {
            assert!(is_topbar_overlay_toggle_hit(&hit));
        }
        assert!(!is_topbar_overlay_toggle_hit(&Hit::TrayIcon("k".into())));

        let packed = pack_point_lparam(-1920, -300);
        assert_eq!(crate::win32::get_x_lparam(packed), -1920);
        assert_eq!(crate::win32::get_y_lparam(packed), -300);

        unsafe {
            let mh = SetWindowsHookExW(WH_MOUSE_LL, Some(overlay_mouse_ll_proc), None, 0)
                .expect("WH_MOUSE_LL hook should install");
            let kh = SetWindowsHookExW(WH_KEYBOARD_LL, Some(overlay_keyboard_ll_proc), None, 0)
                .expect("WH_KEYBOARD_LL hook should install");
            assert!(UnhookWindowsHookEx(mh).is_ok());
            assert!(UnhookWindowsHookEx(kh).is_ok());
        }
    }

    #[test]
    fn bottom_taskbar_zone_matches_monitor_dpi_and_bounds() {
        let primary = MonitorInfo {
            hmonitor: windows::Win32::Graphics::Gdi::HMONITOR::default(),
            rect: RECT { left: 0, top: 0, right: 2560, bottom: 1600 },
            work: RECT { left: 0, top: 0, right: 2560, bottom: 1600 },
            dpi: 144, // 150% DPI -> 96dp = 144px
            primary: true,
        };
        assert!(cursor_in_bottom_taskbar_zone(POINT { x: 1200, y: 1599 }, primary));
        assert!(cursor_in_bottom_taskbar_zone(POINT { x: 1200, y: 1456 }, primary));
        assert!(!cursor_in_bottom_taskbar_zone(POINT { x: 1200, y: 1455 }, primary));
        assert!(!cursor_in_bottom_taskbar_zone(POINT { x: -1, y: 1580 }, primary));

        let left_monitor = MonitorInfo {
            hmonitor: windows::Win32::Graphics::Gdi::HMONITOR::default(),
            rect: RECT { left: -1920, top: 0, right: 0, bottom: 1080 },
            work: RECT { left: -1920, top: 0, right: 0, bottom: 1080 },
            dpi: 96, // 100% DPI -> 96dp = 96px
            primary: false,
        };
        assert!(cursor_in_bottom_taskbar_zone(POINT { x: -500, y: 984 }, left_monitor));
        assert!(!cursor_in_bottom_taskbar_zone(POINT { x: -500, y: 983 }, left_monitor));
    }

    #[test]
    fn dock_drop_planning_prevents_accidental_file_pins() {
        let plain = [DropPathKind::PlainFile];
        let app_pkg = [DropPathKind::App];
        let folder = [DropPathKind::Folder];

        // 胶囊外（如上方透明留白）或受阻图标上拒绝拖放
        assert_eq!(plan_dock_drop(false, false, false, None, false, &plain), DockDropAction::Reject);
        assert_eq!(plan_dock_drop(true, false, false, Some(0), true, &plain), DockDropAction::Reject);
        assert_eq!(plan_dock_drop(true, true, false, None, true, &app_pkg), DockDropAction::Reject);

        // 普通文档落在左侧应用图标上应触发由该应用打开，落在左侧空白/间隙则拒绝固定
        assert_eq!(plan_dock_drop(true, false, false, Some(2), false, &plain), DockDropAction::OpenWithApp(2));
        assert_eq!(plan_dock_drop(true, false, false, None, false, &plain), DockDropAction::Reject);

        // 普通文档仅在分隔线右侧有效功能区才允许固定，拖到回收站则移入回收站
        assert_eq!(plan_dock_drop(true, true, false, None, false, &plain), DockDropAction::PinToRight);
        assert_eq!(plan_dock_drop(true, true, true, None, false, &plain), DockDropAction::MoveToTrash);

        // 可执行程序/快捷方式与文件夹仍可在胶囊上固定
        assert_eq!(plan_dock_drop(true, false, false, None, false, &app_pkg), DockDropAction::PinAppsOrFolders);
        assert_eq!(plan_dock_drop(true, false, false, None, false, &folder), DockDropAction::PinAppsOrFolders);
        assert_eq!(classify_drop_path("C:\\Demo\\RecipeRopSetpointDO.java"), DropPathKind::PlainFile);
        assert_eq!(classify_drop_path("C:\\Demo\\idea64.exe"), DropPathKind::App);
    }

    #[test]
    fn collects_only_uncaptured_pinned_overflow_items_once() {
        let mk_item = |key: &str, uia: &str, overflow: bool| TrayItem {
            key: key.into(),
            name: key.into(),
            native_tip: None,
            uia_key: Some(uia.into()),
            registration: Some(1),
            legacy_slot: None,
            legacy_keys: Vec::new(),
            overflow,
            app_exe: None,
            app_icon_key: None,
            owner_pid: None,
            app_hwnds: Vec::new(), callback_hwnd: None, callback_uid: None, owner_pids: Vec::new(),
        };
        let items = vec![
            mk_item("tray:qq", "tray:qq", true),
            mk_item("tray:pixpin", "tray:pixpin", true),
            mk_item("tray:weixin", "tray:weixin", false),
            mk_item("tray:unpinned", "tray:unpinned", true),
        ];
        let pinned = vec![
            "tray:qq".to_string(),
            "tray:pixpin".to_string(),
            "tray:weixin".to_string(),
        ];
        let mut attempts = HashMap::new();
        let mut live_set: HashSet<&str> = ["tray:pixpin"].into_iter().collect();

        // 1. 仅有未采集实时图像的固定溢出项（tray:qq）会被纳入补采计划
        let first = App::collect_uncaptured_pinned_overflow_keys(&pinned, &items, &attempts, |k| live_set.contains(k));
        assert_eq!(first, vec!["tray:qq".to_string()]);

        // 2. 被取消时不得消耗重试次数，后续防抖结束后应继续补采
        App::settle_overflow_live_attempts(&mut attempts, &first, true, false, |k| live_set.contains(k));
        assert!(attempts.is_empty());
        assert_eq!(
            App::collect_uncaptured_pinned_overflow_keys(&pinned, &items, &attempts, |k| live_set.contains(k)),
            vec!["tray:qq".to_string()]
        );

        // 3. 未取消但未稳定采图时按上限（3 次）退避计数，达到上限后停止自动补采
        for expected in 1..=MAX_OVERFLOW_LIVE_ATTEMPTS {
            App::settle_overflow_live_attempts(&mut attempts, &first, false, false, |k| live_set.contains(k));
            assert_eq!(attempts.get("tray:qq").copied(), Some(expected));
        }
        assert!(App::collect_uncaptured_pinned_overflow_keys(&pinned, &items, &attempts, |k| live_set.contains(k)).is_empty());

        // 4. 若已完成稳定采图但仍未升级为 Live，立即收敛为上限不再反复打扰；已升级 Live 的项则清除计数
        attempts.clear();
        App::settle_overflow_live_attempts(&mut attempts, &first, false, true, |k| live_set.contains(k));
        assert_eq!(attempts.get("tray:qq").copied(), Some(MAX_OVERFLOW_LIVE_ATTEMPTS));
        assert!(App::collect_uncaptured_pinned_overflow_keys(&pinned, &items, &attempts, |k| live_set.contains(k)).is_empty());

        live_set.insert("tray:qq");
        App::settle_overflow_live_attempts(&mut attempts, &first, false, true, |k| live_set.contains(k));
        assert!(!attempts.contains_key("tray:qq"));
    }

    #[test]
    fn entries_equal_detects_window_count_and_title_changes() {
        use crate::dock::items::{Entry, EntryList};
        let mk_list = |wins: Vec<(isize, &str)>| EntryList {
            apps: vec![Entry {
                id: "explorer".into(),
                pinned: Some(0),
                running_exe: Some(r"c:\windows\explorer.exe".into()),
                label: "文件管理器".into(),
                icon_key: r"C:\Windows\explorer.exe".into(),
                windows: wins.into_iter().map(|(h, t)| (h, t.to_string())).collect(),
            }],
            right: Vec::new(),
        };

        let one = mk_list(vec![(101, "mysql - 文件资源管理器")]);
        let three = mk_list(vec![
            (101, "mysql - 文件资源管理器"),
            (102, "mysql - 文件资源管理器"),
            (103, "WinLaunchpad - 文件资源管理器"),
        ]);
        let renamed = mk_list(vec![
            (101, "mysql - 文件资源管理器"),
            (102, "WinDock - 文件资源管理器"),
            (103, "WinLaunchpad - 文件资源管理器"),
        ]);

        // 窗口数量从 1 变成 3 或标题变更时：结构未变（无需重排胶囊），但条目数据必须判为变化以刷新预览与点击行为
        assert!(entries_same_structure(&one, &three));
        assert!(!entries_equal(&one, &three));
        assert!(entries_same_structure(&three, &renamed));
        assert!(!entries_equal(&three, &renamed));
        assert!(entries_equal(&three, &three));
    }

    #[test]
    fn window_preview_eval_plan_respects_click_pin_and_hover_timeout() {
        let mk = |pinned_by_click: bool| PreviewEvalInput {
            overlay_blocking: false,
            show_hover_preview: true,
            preview_visible: true,
            preview_target: Some((0, 1)),
            pinned_by_click,
            hover_target: None,
            in_preview_rect: false,
            leave_elapsed_ms: None,
        };

        // 悬停预览：220ms 后未回到预览区内则关闭；回到区内则清除计时
        assert_eq!(plan_window_preview_eval(mk(false)), PreviewEvalAction::StartLeaveTimer);
        assert_eq!(
            plan_window_preview_eval(PreviewEvalInput { leave_elapsed_ms: Some(220), ..mk(false) }),
            PreviewEvalAction::Close
        );
        assert_eq!(
            plan_window_preview_eval(PreviewEvalInput {
                in_preview_rect: true,
                leave_elapsed_ms: Some(300),
                ..mk(false)
            }),
            PreviewEvalAction::ClearLeaveTimer
        );

        // 单击固定展开态：即使鼠标移出 Dock/预览区，或设置中关闭了悬停预览，也绝不自动关闭
        assert_eq!(
            plan_window_preview_eval(PreviewEvalInput { leave_elapsed_ms: Some(500), ..mk(true) }),
            PreviewEvalAction::ClearLeaveTimer
        );
        assert_eq!(
            plan_window_preview_eval(PreviewEvalInput {
                show_hover_preview: false,
                leave_elapsed_ms: Some(500),
                ..mk(true)
            }),
            PreviewEvalAction::Keep
        );
        assert_eq!(
            plan_window_preview_eval(PreviewEvalInput { show_hover_preview: false, ..mk(false) }),
            PreviewEvalAction::Close
        );

        // 悬停同槽位保持当前状态，悬停到另一运行应用槽位则切换预览，菜单遮挡时立即关闭
        assert_eq!(
            plan_window_preview_eval(PreviewEvalInput { hover_target: Some((0, 1)), ..mk(true) }),
            PreviewEvalAction::ClearLeaveTimer
        );
        assert_eq!(
            plan_window_preview_eval(PreviewEvalInput { hover_target: Some((0, 2)), ..mk(true) }),
            PreviewEvalAction::ShowHover(0, 2)
        );
        assert_eq!(
            plan_window_preview_eval(PreviewEvalInput {
                overlay_blocking: true,
                in_preview_rect: true,
                ..mk(true)
            }),
            PreviewEvalAction::Close
        );
    }

    #[test]
    fn clicking_multi_window_dock_entry_opens_preview_instead_of_context_menu() {
        use crate::dock::items::{Entry, EntryList};

        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().to_path_buf());
        let taskbar = TaskbarController::new(Store::new(dir.path().to_path_buf()));
        let dummy_hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW,
                w!("Static"),
                w!(""),
                WS_POPUP,
                0,
                0,
                1,
                1,
                None,
                None,
                crate::win32::hinstance(),
                None,
            )
            .expect("dummy app hwnd")
        };
        let mon = crate::win32::primary_monitor().unwrap_or(MonitorInfo {
            hmonitor: windows::Win32::Graphics::Gdi::HMONITOR::default(),
            rect: RECT { left: 0, top: 0, right: 1920, bottom: 1080 },
            work: RECT { left: 0, top: 30, right: 1920, bottom: 1080 },
            dpi: 96,
            primary: true,
        });
        let cfg = Config::default();
        let mut dock = Dock::new(std::ptr::null_mut(), mon, &cfg.dock, &cfg.appearance)
            .expect("Dock test window should create");
        // 在虚拟屏幕外创建可见窗口，覆盖真实点击时对已关闭和隐藏句柄的过滤。
        struct TestWindows(Vec<HWND>);
        impl Drop for TestWindows {
            fn drop(&mut self) {
                for hwnd in self.0.drain(..) {
                    unsafe { let _ = DestroyWindow(hwnd); }
                }
            }
        }
        let mut test_windows = TestWindows(Vec::new());
        let titles = ["mysql - 文件资源管理器", "mysql - 文件资源管理器", "WinLaunchpad - 文件资源管理器"];
        for title in titles {
            let wide_title = wide(title);
            let hwnd = unsafe { CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE, w!("Static"), PCWSTR(wide_title.as_ptr()),
                WS_POPUP | WS_VISIBLE, -30000, -30000, 100, 100, None, None, crate::win32::hinstance(), None,
            ) }.expect("应用窗口夹具应创建成功");
            test_windows.0.push(hwnd);
        }
        let explorer_entry = Entry {
            id: "explorer".into(),
            pinned: Some(0),
            running_exe: Some(r"c:\windows\explorer.exe".into()),
            label: "文件管理器".into(),
            icon_key: "special:settings".into(),
            windows: test_windows.0.iter().zip(titles).map(|(hwnd, title)| (hwnd.0 as isize, title.into())).collect(),
        };
        dock.set_entries(EntryList {
            apps: vec![
                Entry {
                    id: "idle".into(),
                    pinned: Some(1),
                    running_exe: None,
                    label: "空闲应用".into(),
                    icon_key: "special:settings".into(),
                    windows: Vec::new(),
                },
                explorer_entry,
            ],
            right: Vec::new(),
        });
        dock.relayout(&cfg.dock, &cfg.appearance);

        let icon_worker = IconWorker::start(HWND::default(), dir.path().join("icons"));
        let app = App {
            hwnd: dummy_hwnd,
            mutex: HANDLE::default(),
            store,
            config: cfg,
            dock_items: DockItems::default(),
            icons: Arc::new(IconCache::default()),
            icon_worker,
            tray_icons: Arc::new(TrayIconCache::default()),
            text_scratch: DibTarget::default(),
            tray: Tray::new(dummy_hwnd, crate::win32::hinstance()),
            taskbar,
            heartbeat: None,
            guard_handle: None,
            docks: vec![dock],
            topbars: Vec::new(),
            topbar_work_area: WorkAreaWindows::default(),
            settings: None,
            context_menu: ContextMenu::default(),
            status_panel: StatusPanel::default(),
            topbar_menu: None,
            status_panel_bar: None,
            overlay_generation: 0,
            overlay_fg: None,
            window_preview: WindowPreview::default(),
            preview_leave_at: None,
            preview_suppressed_hover: None,
            snap: MonitorState::default(),
            recent_app_windows: HashMap::new(),
            pending_window_restore: None,
            dock_visible: true,
            topbar_visible: true,
            dock_revealed: false,
            mouse_in_dock: false,
            edge_since: None,
            hide_at: None,
            trash_full: false,
            trash_empty_worker: None,
            last_frame: Instant::now(),
            frame_on: false,
            edge_timer_on: false,
            topbar_timer_on: false,
            slow_ticks: 0,
            last_clock: String::new(),
            last_ime: String::new(),
            tray_raw_items: Vec::new(),
            tray_snapshot_generation: 0,
            last_tray_refresh: None,
            last_tray_details: None,
            tray_details_pending: false,
            tray_last_canceled: false,
            tray_cancel_streak: 0,
            tray_urgent_pending: false,
            tray_force_capture: false,
            last_forced_tray_refresh: None,
            pending_evaluate: HashMap::new(),
            pending_learn: HashMap::new(),
            last_attention_log: None,
            click_trace: None,
            last_tray_click: None,
            topbar_press_at: None,
            shell_hook_registered: false,
            known_running_exes: Vec::new(),
            tray_promotions: crate::topbar::tray_registry::TrayPromotionController::new(std::process::id()),
            tray_work: None,
            tray_seed: TraySeed::Ready,
            tray_gate: TrayTipGate::default(),
            tray_tip: TrayTooltip::default(),
            topbar_leave_sync: None,
            temp_show_until: None,
            display_dirty_at: None,
            cursor_monitor: 0,
            color_sampling: None,
            color_token: 0,
            color_busy: false,
            last_caption_probe: None,
            dock_color_token: 0,
            dock_color_busy: false,
            last_beat: Instant::now(),
            menu_ctx: MenuCtx::None,
            update: updates::UpdateState::new(Instant::now()),
            exiting: false,
        };

        struct Cleanup(App);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                unsafe {
                    let _ = KillTimer(self.0.hwnd, TIMER_FRAME);
                    let _ = KillTimer(self.0.hwnd, TIMER_EDGE);
                    let _ = KillTimer(self.0.hwnd, TIMER_TOPBAR_SYNC);
                    let _ = KillTimer(self.0.hwnd, TIMER_IME_RECHECK);
                }
                uninstall_overlay_hooks();
                self.0.window_preview.destroy();
                self.0.context_menu.destroy();
                for d in &mut self.0.docks {
                    d.destroy();
                }
                unsafe {
                    let _ = DestroyWindow(self.0.hwnd);
                }
            }
        }
        let mut guard = Cleanup(app);
        let app = &mut guard.0;

        let cap = app.docks[0].capsule_rect();
        let slot1 = app.docks[0].layout.slots[1];
        let sx = cap.left as f32 + slot1.center_x;
        let sy = cap.top as f32 + slot1.center_y;
        let dock_hwnd = app.docks[0].hwnd_overlay;

        // 1. 左键单击多窗口应用：应打开缩略图预览浮窗，绝不弹出图1式文字列表菜单
        app.dock_lbutton_down(dock_hwnd, sx, sy);
        app.dock_lbutton_up(dock_hwnd, sx, sy);
        assert!(!app.context_menu.is_open(), "多窗口应用单击不得打开文字菜单");
        assert!(app.window_preview.visible, "多窗口应用单击应打开缩略图预览窗");
        assert!(app.window_preview.is_click_open());
        assert!(app.window_preview.matches_target(0, 1));
        assert!(app.has_open_overlay());

        // 2. 光标移到屏幕外且关闭悬停预览开关时，单击展开的预览依然保持可见
        app.preview_leave_at = Some(Instant::now() - Duration::from_secs(1));
        app.eval_window_preview(POINT { x: -9999, y: -9999 });
        assert!(app.window_preview.visible);
        app.config.dock.show_window_preview = false;
        app.eval_window_preview(POINT { x: -9999, y: -9999 });
        assert!(app.window_preview.visible);
        app.config.dock.show_window_preview = true;

        // 3. 再次单击同一 Dock 图标：切换收起预览并抑制原位悬停立即重开
        app.dock_lbutton_down(dock_hwnd, sx, sy);
        app.dock_lbutton_up(dock_hwnd, sx, sy);
        assert!(!app.window_preview.visible);
        assert_eq!(app.preview_suppressed_hover, Some((0, 1)));
        app.docks[0].mouse_in = true;
        app.docks[0].hover = Some(1);
        app.docks[0].hover_since = Some(Instant::now() - Duration::from_secs(1));
        app.eval_window_preview(POINT { x: 0, y: 0 });
        assert!(!app.window_preview.visible);

        // 4. 先悬停打开预览，再单击同一图标：平滑升级为单击固定态且不关闭
        app.preview_suppressed_hover = None;
        app.open_window_preview_for_entry(0, 1, false);
        assert!(app.window_preview.visible);
        assert!(!app.window_preview.is_click_open());
        app.dock_lbutton_down(dock_hwnd, sx, sy);
        app.dock_lbutton_up(dock_hwnd, sx, sy);
        assert!(app.window_preview.visible);
        assert!(app.window_preview.is_click_open());

        // 5. 按 Esc 可收起单击展开的预览浮窗
        let gen = app.overlay_generation;
        app.on_overlay_key(gen, VK_ESCAPE.0 as u32);
        assert!(!app.window_preview.visible);

        // 6. 右键菜单点击「打开」同样打开缩略图预览而非文字列表菜单
        app.dock_menu_action(M_APP_OPEN, MenuCtx::DockEntry(0, 1));
        assert!(!app.context_menu.is_open());
        assert!(app.window_preview.visible);
        assert!(app.window_preview.is_click_open());

        // 7. 若运行窗口全部关闭，同步方法应自动收起预览浮窗
        app.docks[0].entries.apps[1].windows.clear();
        app.sync_open_window_preview();
        assert!(!app.window_preview.visible);
    }

    #[test]
    fn startup_capture_reuses_only_its_own_visible_tray_snapshot() {
        let seed = TraySeed::PendingCapture { generation: 7, since: Instant::now() };
        assert_eq!(seed.reusable_generation(7, true, true), Some(7));
        // 其他刷新已完成、底部交互阻止采样、固定项全部刚从折叠区提升，均需读取新布局。
        assert_eq!(seed.reusable_generation(8, true, true), None);
        assert_eq!(seed.reusable_generation(7, false, true), None);
        assert_eq!(seed.reusable_generation(7, true, false), None);
        assert_eq!(TraySeed::Ready.reusable_generation(7, true, true), None);
    }

    #[test]
    fn tray_refresh_interval_only_tracks_icon_freshness() {
        // 提醒已由事件驱动，刷新间隔只区分"有固定图标需要同步"与"任务栏是否可见"。
        assert_eq!(App::tray_refresh_interval(true, false), TRAY_ICON_REFRESH_MS);
        assert_eq!(App::tray_refresh_interval(false, true), Duration::from_secs(2));
        assert_eq!(App::tray_refresh_interval(false, false), Duration::from_secs(6));
    }

    #[test]
    fn cancel_streak_backs_off_unless_urgent_wake_pending() {
        // 首次取消保持 350ms 较快复查，连续取消 >=2 次退避到 750ms
        assert_eq!(
            App::calc_effective_tray_refresh_interval(false, true, 1, true, false),
            TRAY_CANCELED_RETRY_DELAY
        );
        assert_eq!(
            App::calc_effective_tray_refresh_interval(false, true, 2, true, false),
            TRAY_CANCELED_STREAK_DELAY
        );
        assert_eq!(
            App::calc_effective_tray_refresh_interval(false, true, 5, true, false),
            TRAY_CANCELED_STREAK_DELAY
        );

        // 托盘提升状态变化后的加速刷新无视连续取消状态保持 0ms 优先级
        assert_eq!(
            App::calc_effective_tray_refresh_interval(true, true, 5, true, false),
            Duration::ZERO
        );

        // 非取消路径遵循标准周期
        assert_eq!(
            App::calc_effective_tray_refresh_interval(false, false, 3, true, false),
            TRAY_ICON_REFRESH_MS
        );
    }
}
