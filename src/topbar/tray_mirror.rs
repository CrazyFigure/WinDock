//! 系统托盘 UIA 发现、图标缓存、点击/右键透传、展开/固定状态管理。
//!
//! 零注入方案：不向 Explorer 注入 DLL，通过 UI Automation 枚举本会话
//! `Shell_TrayWnd`（TrayNotifyWnd）与溢出窗口中的托盘按钮；遍历在受控工作线程
//! 执行。任务栏由 WinDock 隐藏时，后台在遮罩后短暂读取原生托盘。

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use windows::core::{w, Interface, VARIANT};
use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::DwmFlush;
use windows::Win32::Graphics::Gdi::GdiFlush;
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED};
use windows::Win32::Storage::Xps::{PrintWindow, PRINT_WINDOW_FLAGS};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomation2, IUIAutomationElement, IUIAutomationElement3, IUIAutomationInvokePattern, TreeScope_Descendants,
    UIA_AutomationIdPropertyId, UIA_ButtonControlTypeId, UIA_ControlTypePropertyId, UIA_ImageControlTypeId,
    UIA_InvokePatternId, UIA_NamePropertyId,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    mouse_event, GetAsyncKeyState, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP,
    MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
    VIRTUAL_KEY, VK_B, VK_F10, VK_LWIN, VK_RBUTTON, VK_SHIFT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, CopyIcon, FindWindowExW, GetAncestor, GetClassLongPtrW, GetCursorPos,
    GetForegroundWindow, GetWindowRect, IsHungAppWindow, IsWindow, IsWindowVisible, PostMessageW,
    SendMessageTimeoutW, SetForegroundWindow, WindowFromPoint, GA_ROOT, GCLP_HICON,
    GCLP_HICONSM, HICON, ICON_BIG, ICON_SMALL, ICON_SMALL2, PW_RENDERFULLCONTENT, SMTO_ABORTIFHUNG,
    WM_GETICON,
};

use crate::ui::{DibTarget, IconPixels};
use crate::win32::fnv1a64;
use crate::taskbar::{canonical_exe_lower, is_process_elevated, primary_taskbar, TrayPeek};
use super::tray_popup::{self, CancelSignal, CoverContext, CursorMove, DesktopCover, MenuPlacement};
use super::tray_registry::{self, Registration};

pub const WM_APP_TRAY_ITEMS: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 31;
pub const WM_APP_LIVE_ICON_CHANGED: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 56;
pub const WM_APP_TRAY_INVOKED: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 57;
pub const WM_APP_TRAY_SEED: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 58;
/// 采样线程发现固定图标的画面变化，直接通知顶部栏重绘。
pub const WM_APP_TRAY_FLASH_CHANGED: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 65;

/// 收纳项只保存可跨线程传递的标识，点击时重新定位当前的原生控件。
#[derive(Clone, PartialEq, Eq)]
pub struct TrayItem {
    pub key: String,
    pub name: String,
    pub native_tip: Option<String>,
    pub uia_key: Option<String>,
    pub registration: Option<u64>,
    pub legacy_keys: Vec<String>,
    pub overflow: bool,
    pub app_exe: Option<String>,
    /// 已确认的回调窗口进程。GUID 图标不一定能从 Shell 查询到进程。
    pub owner_pid: Option<u32>,
    pub app_hwnds: Vec<isize>,
}

impl TrayItem {
    pub fn hint(&self) -> &str {
        self.native_tip.as_deref().filter(|text| !text.trim().is_empty()).unwrap_or(&self.name)
    }

    /// 未注册的旧式托盘按钮用首行应用名排序，忽略提示文字里的状态后缀。
    pub fn sort_name(&self) -> &str {
        if self.registration.is_none() && self.app_exe.is_none() {
            stable_tray_base_name(&self.name)
        } else {
            self.name.trim()
        }
    }
}

fn stable_tray_base_name(name: &str) -> &str {
    let line = name.lines().map(str::trim).find(|s| !s.is_empty()).unwrap_or("");
    let base = line.split(" - ").next().unwrap_or(line).trim();
    if base.is_empty() { line } else { base }
}

/// 允许托盘提示带状态前后缀，只匹配完整的应用名称，避免将相似名称的应用合并。
fn name_match(tooltip: &str, label: &str) -> Option<(bool, usize)> {
    let label = label.trim().to_lowercase();
    if label.is_empty() {
        return None;
    }
    if stable_tray_base_name(tooltip).to_lowercase() == label {
        return Some((true, label.len()));
    }
    if label.chars().count() < 2 {
        return None;
    }
    let tooltip = tooltip.lines().find(|line| !line.trim().is_empty())?.to_lowercase();
    tooltip.match_indices(&label).any(|(start, matched)| {
        !tooltip[..start].ends_with(char::is_alphanumeric)
            && !tooltip[start + matched.len()..].starts_with(char::is_alphanumeric)
    }).then_some((false, label.len()))
}

/// 选择唯一的最佳匹配。同名或同优先级的候选无法可靠区分，保留各自入口。
fn unique_best<T>(candidates: impl Iterator<Item = (T, (bool, usize))>) -> Option<T> {
    let mut best = None;
    let mut score = None;
    for (candidate, rank) in candidates {
        if score.is_none_or(|current| rank > current) {
            score = Some(rank);
            best = Some(candidate);
        } else if score == Some(rank) {
            best = None;
        }
    }
    best
}

/// 原生图标始终使用自己的注册键，只关联能确认属于该实例的窗口。
pub fn build_shelf_items(apps: &[crate::monitor::RuntimeApp], uia_items: &[TrayItem]) -> Vec<TrayItem> {
    let registered_paths: HashSet<_> = uia_items.iter().filter_map(|item| {
        item.registration?;
        item.app_exe.as_deref().map(canonical_exe_lower)
    }).collect();
    let mut icons_by_pid = HashMap::new();
    for pid in uia_items.iter().filter(|item| item.app_exe.is_some()).filter_map(|item| item.owner_pid) {
        *icons_by_pid.entry(pid).or_insert(0) += 1;
    }
    let mut items: Vec<_> = apps.iter().filter(|app| {
        !app.key.is_empty() && !registered_paths.contains(&canonical_exe_lower(&app.exe))
    }).map(|app| TrayItem {
        key: format!("app:{}", app.key),
        name: app.label.clone(),
        native_tip: None,
        uia_key: None,
        registration: None,
        legacy_keys: Vec::new(),
        overflow: false,
        app_exe: Some(app.exe.clone()),
        owner_pid: None,
        app_hwnds: app.windows.iter().map(|w| w.hwnd.0 as isize).collect(),
    }).collect();
    let app_count = items.len();
    for tray in uia_items {
        if tray.registration.is_some() {
            // 只有进程和图标可以一一对应时才切换应用窗口，其他情况交给原生按钮处理。
            let mut item = tray.clone();
            if let (Some(pid), Some(exe)) = (tray.owner_pid.filter(|pid| icons_by_pid.get(pid) == Some(&1)), tray.app_exe.as_deref()) {
                let exe = canonical_exe_lower(exe);
                item.app_hwnds.extend(apps.iter().filter(|app| app.key == exe)
                    .flat_map(|app| &app.windows).filter(|window| window.pid == pid)
                    .map(|window| window.hwnd.0 as isize));
            }
            items.push(item);
            continue;
        }
        // 未注册的旧式按钮仍可通过唯一的应用名称关联普通窗口。
        let match_index = unique_best(items[..app_count].iter().enumerate().filter_map(|(index, app)| {
            name_match(&tray.name, &app.name).map(|rank| (index, rank))
        }));
        if let Some(app) = match_index.map(|index| &mut items[index]).filter(|app| app.uia_key.is_none()) {
            app.uia_key = tray.uia_key.clone();
            app.native_tip.clone_from(&tray.native_tip);
            app.legacy_keys.clone_from(&tray.legacy_keys);
            app.legacy_keys.push(tray.key.clone());
            app.overflow = tray.overflow;
        } else {
            items.push(tray.clone());
        }
    }
    items
}

/// 按保存顺序迁移能唯一匹配的旧键，同一图标出现多次时保留首次固定的位置。
pub fn resolve_pinned_keys(saved_keys: &[String], items: &[TrayItem]) -> Vec<String> {
    let mut pins = Vec::new();
    for saved in saved_keys {
        let mut matches = items.iter().filter(|item| item.legacy_keys.contains(saved));
        let key = if items.iter().any(|item| &item.key == saved) {
            saved
        } else {
            // 旧版窗口键也可能使用未归一化的进程路径，只迁移当前可确认的入口。
            let app_key = saved.strip_prefix("app:").map(|exe| format!("app:{}", canonical_exe_lower(exe)));
            // 旧版应用键指向 Windows 的注册项，额外回调的实例键不参与迁移。
            app_key.as_ref().and_then(|key| items.iter().filter(|item| item.registration.is_some() && item.legacy_keys.contains(key))
                .min_by_key(|item| item.registration)
                .or_else(|| items.iter().find(|item| &item.key == key)))
                .or_else(|| matches.next().filter(|_| matches.next().is_none()))
                .map_or(saved, |item| &item.key)
        };
        if !pins.contains(key) {
            pins.push(key.clone());
        }
    }
    pins
}

/// 选择同一路径的原生图标，优先恢复最近使用且能确认归属的实例。
fn select_registered_item<'a>(items: &'a [TrayItem], exe: &str, pid: Option<u32>) -> Option<&'a TrayItem> {
    items.iter().filter(|item| item.registration.is_some() && item.app_exe.as_deref()
        .is_some_and(|path| canonical_exe_lower(path) == exe))
        .min_by_key(|item| (pid.is_none() || item.owner_pid != pid, item.registration))
}

static GENERATION: AtomicU64 = AtomicU64::new(0);
static IN_FLIGHT: AtomicBool = AtomicBool::new(false);
static LIVE_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

fn bump_generation() -> u64 {
    GENERATION.fetch_add(1, Ordering::SeqCst) + 1
}

fn tray_key(name: &str, ordinal: usize) -> String {
    let clean: String = stable_tray_base_name(name).chars().filter(|c| !c.is_control()).take(64).collect();
    let hash = fnv1a64(clean.as_bytes());
    if ordinal == 0 { format!("{hash:016x}") } else { format!("{hash:016x}#{ordinal}") }
}

/// 主托盘和溢出区独立更新。Windows 隐藏其中一个时，保留它上一次可见的条目。
#[derive(Default)]
pub struct TraySnapshot {
    main: Option<Vec<TrayItem>>,
    overflow: Option<Vec<TrayItem>>,
    registered: Option<Vec<TrayItem>>,
    generation: u64,
    icons_changed: bool,
}

impl TraySnapshot {
    /// 忽略晚到的旧扫描，只有列表或原生像素有变化时才刷新 UI。
    pub fn apply(self, items: &mut Vec<TrayItem>, generation: &mut u64) -> bool {
        if self.generation < *generation || (self.main.is_none() && self.overflow.is_none() && self.registered.is_none()) {
            return false;
        }
        *generation = self.generation;
        let refreshing_main = self.main.is_some();
        let refreshing_overflow = self.overflow.is_some();
        let mut next = Vec::new();
        next.extend(self.main.into_iter().flatten());
        next.extend(self.overflow.into_iter().flatten());
        if let Some(registered) = self.registered {
            let ids: std::collections::HashSet<_> = registered.iter().filter_map(|item| item.registration).collect();
            next.retain(|item| item.registration.is_none_or(|id| ids.contains(&id)));
            for fallback in registered {
                if !next.iter().any(|item| item.key == fallback.key) {
                    // 未打开的区域沿用上次看到的提示文字，同时更新其注册布局。
                    let item = items.iter().find(|item| item.key == fallback.key)
                        .map(|old| TrayItem { overflow: fallback.overflow, owner_pid: fallback.owner_pid, ..old.clone() })
                        .unwrap_or(fallback);
                    next.push(item);
                }
            }
        } else {
            next.extend(items.iter().filter(|item| item.registration.is_some()).cloned());
        }
        let extra: Vec<TrayItem> = items
            .iter()
            .filter(|item| {
                if item.registration.is_some() {
                    return false;
                }
                let area_idle = if item.overflow { !refreshing_overflow } else { !refreshing_main };
                if !area_idle {
                    return false;
                }
                // 若旧未绑定项已被本轮已注册项通过动态提示或旧键认领，不再保留重复残留条目
                !next.iter().any(|bound| {
                    bound.registration.is_some()
                        && (bound.legacy_keys.contains(&item.key)
                            || bound.native_tip.as_deref().is_some_and(|tip| tip == item.name))
                })
            })
            .cloned()
            .collect();
        next.extend(extra);
        next.sort_by_key(|item| item.overflow);
        let mut keys = std::collections::HashSet::new();
        next.retain(|item| keys.insert(item.key.clone()));
        let changed = self.icons_changed || *items != next;
        *items = next;
        changed
    }
}

pub enum TrayTarget {
    Shelf(TrayItem),
    Dock { exe: String, recent_window: Option<(isize, u32)> },
}

pub enum TrayOutcome {
    Native(TrayItem),
    Window(TrayItem),
    DockWithoutTray,
    DockHiddenWindow(isize, u32),
    Unavailable,
}

pub struct TrayInvocation {
    pub outcome: TrayOutcome,
    pub snapshot: TraySnapshot,
    pub menu: Option<isize>,
}

pub struct TrayRefreshRequest {
    pub peek: Option<TrayPeek>,
    pub cancel: Arc<CancelSignal>,
    pub overflow: bool,
    pub pinned: HashSet<String>,
    pub cover: CoverContext,
}

struct NativeButton {
    item: TrayItem,
    element: IUIAutomationElement,
    root: HWND,
    button_rect: RECT,
    image_rect: RECT,
    owner_pids: Vec<u32>,
}

const OVERFLOW_CLASSES: &[&str] = &["TopLevelWindowForOverflowXamlIsland", "NotifyIconOverflowWindow", "Xaml_WindowedPopupClass"];

fn with_com<T>(run: impl FnOnce() -> T) -> Option<T> {
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok().ok()?;
        struct ComGuard;
        impl Drop for ComGuard {
            fn drop(&mut self) {
                unsafe { CoUninitialize() };
            }
        }
        let _com = ComGuard;
        Some(run())
    }
}

/// 使用线程本地的 COM 客户端，避免跨线程调用已失效的 UIA 元素。
fn with_uia<T>(run: impl FnOnce(&IUIAutomation) -> T) -> Option<T> {
    with_com(|| unsafe {
        let uia: IUIAutomation = CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).ok()?;
        // Explorer 无响应时限制单次 UIA 请求的等待，避免任务栏长时间留在临时显示状态。
        if let Ok(client) = uia.cast::<IUIAutomation2>() {
            let _ = client.SetConnectionTimeout(1000);
            let _ = client.SetTransactionTimeout(1000);
        }
        Some(run(&uia))
    }).flatten()
}

/// 将工作线程结果交给主窗口，若窗口已退出则由本线程释放。
fn post_result<T>(target: HWND, message: u32, result: T) {
    let ptr = Box::into_raw(Box::new(result));
    unsafe {
        if PostMessageW(target, message, WPARAM(0), LPARAM(ptr as isize)).is_err() {
            drop(Box::from_raw(ptr));
        }
    }
}

/// 在主窗口初始化时并行读取注册图标，首屏无需等待 Explorer 的任务栏动画。
pub fn spawn_seed(target: HWND, cache: Arc<TrayIconCache>) -> bool {
    let target = target.0 as isize;
    thread::Builder::new().name("tray-seed".into()).spawn(move || {
        let generation = bump_generation();
        let registered = with_com(|| {
            let tray = primary_taskbar()?;
            read_registrations(tray, &cache, generation, || false)
        }).flatten();
        post_result(HWND(target as *mut _), WM_APP_TRAY_SEED, TraySnapshot {
            registered: registrations_as_items(registered.as_deref()),
            generation, ..Default::default()
        });
    }).is_ok()
}

/// 采集原生图标。WinDock 持有隐藏任务栏时，在遮罩后用无焦点提示完成采样。
pub fn spawn_refresh(target: HWND, cache: Arc<TrayIconCache>, request: TrayRefreshRequest) -> bool {
    if IN_FLIGHT.swap(true, Ordering::SeqCst) {
        return false;
    }
    let target = target.0 as isize;
    let spawn = thread::Builder::new().name("tray-uia".into()).spawn(move || {
        let TrayRefreshRequest { peek, cancel, overflow: read_overflow, pinned, cover: cover_ctx } = request;
        let stop = || cancel.is_canceled();
        let generation = bump_generation();
        let snapshot = with_uia(|uia| {
            let Some(tray) = primary_taskbar() else { return TraySnapshot::default() };
            let registered = read_registrations(tray, &cache, generation, stop);
            if stop() {
                return TraySnapshot::default();
            }
            let reveal = if let Some(peek) = peek {
                // 后台采样遮罩不启用鼠标透传，并绑定取消信号以在鼠标移入底部时瞬间退出。
                let Some(reveal) = TrayReveal::start(peek, true, false, cover_ctx.clone(), Some(cancel.clone())) else {
                    return TraySnapshot::default();
                };
                wait_until_cancel(&cancel, || unsafe { IsWindowVisible(tray).as_bool() });
                if stop() {
                    return TraySnapshot::default();
                }
                if let Some(cover) = reveal.cover.as_ref() {
                    cover.sync_zorder();
                }
                Some(reveal)
            } else {
                None
            };
            let (mut main, mut overflow) = scan_buttons(uia, tray);
            if stop() {
                return TraySnapshot::default();
            }
            if main.as_ref().is_none_or(Vec::is_empty) {
                if let Some(cover) = reveal.as_ref().and_then(|display| display.cover.as_ref()) {
                    if cover.wake_without_focus() {
                        (main, overflow) = wait_for_buttons(
                            uia,
                            tray,
                            Duration::from_millis(1000),
                            Some(&cancel),
                            |main, _| stop() || main.is_some_and(|buttons| !buttons.is_empty()),
                        );
                    }
                }
            }
            if stop() {
                return TraySnapshot::default();
            }
            if let Some(registered) = registered.as_deref() {
                let overflow_win = overflow_window(tray, true);
                let live_rects = overflow.as_ref().map(|_| collect_overflow_live_rects(overflow_win, registered)).unwrap_or_default();
                let tips = cache.learned_tips_snapshot();
                associate_buttons(main.as_deref_mut(), overflow.as_deref_mut(), registered, &live_rects, &tips);
                if let Some(buttons) = overflow.as_deref() {
                    cache.record_learned_tips(buttons);
                }
            }
            if stop() {
                return TraySnapshot::default();
            }
            let covered = reveal.is_some();
            let overflow_win = overflow.as_ref().and_then(|_| overflow_window(tray, true));
            let mut snapshot = collect_snapshot(
                uia,
                main.as_deref(),
                overflow.as_deref_mut(),
                overflow_win,
                &cache,
                generation,
                covered,
                registered.as_deref(),
            );
            if read_overflow && overflow.is_none() && !stop() {
                if let Some((buttons, live_changed)) =
                    read_hidden_overflow(uia, tray, registered.as_deref(), &cache, generation, cover_ctx.clone(), &cancel)
                {
                    snapshot.icons_changed |= live_changed;
                    snapshot.overflow = Some(buttons.into_iter().map(|button| button.item).collect());
                }
            }
            if !read_overflow && !stop() {
                sample_flashing(HWND(target as *mut _), main.as_deref().unwrap_or_default(), &pinned, &cache, &cancel, generation);
            }
            snapshot
        }).unwrap_or_default();
        IN_FLIGHT.store(false, Ordering::SeqCst);
        post_result(HWND(target as *mut _), WM_APP_TRAY_ITEMS, snapshot);
    });
    if spawn.is_err() {
        IN_FLIGHT.store(false, Ordering::SeqCst);
    }
    spawn.is_ok()
}

/// 按刚刚扫描到的原生按钮执行点击，并把临时显示期间看到的图标同步给顶部栏。
pub fn spawn_invocation(
    target: HWND,
    request: TrayTarget,
    anchor: Option<RECT>,
    peek: Option<TrayPeek>,
    cache: Arc<TrayIconCache>,
    cover: CoverContext,
) -> bool {
    let target = target.0 as isize;
    thread::Builder::new().name("tray-click".into()).spawn(move || {
        let result = match request {
            TrayTarget::Shelf(item) => invoke_item(item, anchor, peek, &cache, cover, None),
            TrayTarget::Dock { exe, recent_window } => {
                invoke_dock_tray(&exe, recent_window, peek, &cache, cover)
            }
        };
        post_result(HWND(target as *mut _), WM_APP_TRAY_INVOKED, result);
    }).is_ok()
}

/// Dock 的后台检查无需先显示任务栏。只有确认存在原生图标时才借用任务栏执行点击。
fn invoke_dock_tray(
    exe: &str, recent: Option<(isize, u32)>, peek: Option<TrayPeek>, cache: &TrayIconCache, cover: CoverContext,
) -> TrayInvocation {
    let generation = bump_generation();
    let registered = with_com(|| read_registrations(primary_taskbar()?, cache, generation, || false)).flatten();
    let snapshot = TraySnapshot { registered: registrations_as_items(registered.as_deref()), generation, ..Default::default() };
    let Some(entries) = snapshot.registered.as_deref() else {
        return TrayInvocation { outcome: TrayOutcome::Unavailable, snapshot, menu: None };
    };
    let Some(item) = select_registered_item(entries, exe, recent.map(|(_, pid)| pid)) else {
        return TrayInvocation { outcome: TrayOutcome::DockWithoutTray, snapshot, menu: None };
    };
    // 多开且 GUID 图标无法查到回调进程时，优先显示此前实际用过、仍存在的隐藏窗口。
    if let Some((handle, pid)) = recent {
        let hwnd = HWND(handle as *mut _);
        if item.owner_pid != Some(pid)
            && entries.iter().any(|other| other.key != item.key && other.app_exe.as_deref()
                .is_some_and(|path| canonical_exe_lower(path) == exe))
            && crate::taskbar::window_pid(hwnd) == pid
            && crate::taskbar::process_image(pid) == exe
            && !unsafe { IsWindowVisible(hwnd).as_bool() }
        {
            return TrayInvocation { outcome: TrayOutcome::DockHiddenWindow(handle, pid), snapshot, menu: None };
        }
    }
    let mut result = invoke_item(item.clone(), None, peek, cache, cover, registered);
    if result.snapshot.registered.is_none() {
        result.snapshot.registered = snapshot.registered;
        result.snapshot.generation = result.snapshot.generation.max(generation);
    }
    result
}

fn invoke_item(
    item: TrayItem, anchor: Option<RECT>, peek: Option<TrayPeek>, cache: &TrayIconCache,
    cover: CoverContext, registered: Option<Arc<[Registration]>>,
) -> TrayInvocation {
    let (ordinary_window, snapshot, menu) = with_uia(|uia| invoke(uia, &item, anchor, peek, cache, cover, registered))
        .unwrap_or_else(|| (item.uia_key.is_none(), TraySnapshot::default(), None));
    let outcome = if ordinary_window { TrayOutcome::Window(item) } else { TrayOutcome::Native(item) };
    TrayInvocation { outcome, snapshot, menu }
}

/// 在 DWM 确认遮罩后借用主任务栏，恢复隐藏后才移除遮罩。
struct TrayReveal {
    peek: TrayPeek,
    cover: Option<DesktopCover>,
    overflow_cover: Option<DesktopCover>,
    opened_overflow: Option<HWND>,
}

impl TrayReveal {
    fn start(
        peek: TrayPeek,
        conceal: bool,
        pass_through: bool,
        cover_ctx: CoverContext,
        cancel: Option<Arc<CancelSignal>>,
    ) -> Option<Self> {
        let cover = if conceal {
            Some(tray_popup::taskbar_cover(peek.hwnd(), pass_through, cover_ctx, cancel)?)
        } else {
            None
        };
        peek.set_visible(true).then_some(Self { peek, cover, overflow_cover: None, opened_overflow: None })
    }
}

impl Drop for TrayReveal {
    fn drop(&mut self) {
        if self.peek.set_visible(false) {
            if let Some(opened) = self.opened_overflow {
                crate::taskbar::hide_window(opened);
            }
            wait_until(|| {
                !crate::taskbar::is_visible(self.peek.hwnd())
                    && self.opened_overflow.is_none_or(|hwnd| !crate::taskbar::is_visible(hwnd))
            });
            if self.cover.is_some() {
                unsafe { let _ = DwmFlush(); }
            }
        }
    }
}

/// 自动隐藏时窗口有时仍被标记为可见，但实际仅剩屏幕边缘的唤出条。
fn surface_on_screen(hwnd: HWND) -> bool {
    let mut bounds = RECT::default();
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() || GetWindowRect(hwnd, &mut bounds).is_err() {
            return false;
        }
    }
    let Some(monitor) = crate::win32::monitor_of_window(hwnd) else { return false };
    let r = monitor.rect;
    let width = bounds.right - bounds.left;
    let height = bounds.bottom - bounds.top;
    let visible_width = bounds.right.min(r.right) - bounds.left.max(r.left);
    let visible_height = bounds.bottom.min(r.bottom) - bounds.top.max(r.top);
    width > 0 && height > 0 && visible_width >= width / 2 && visible_height >= height / 2
}

fn overflow_window(tray: HWND, visible: bool) -> Option<HWND> {
    let pid = crate::taskbar::window_pid(tray);
    for &class in OVERFLOW_CLASSES {
        // 通用 XAML 弹窗类只用于已经显示的溢出面板，不绑定隐藏的其他 Shell 弹窗。
        if !visible && class == "Xaml_WindowedPopupClass" {
            continue;
        }
        let mut previous = HWND::default();
        while let Ok(hwnd) = unsafe { FindWindowExW(None, previous, crate::win32::wide_static(class), None) } {
            if crate::taskbar::window_pid(hwnd) == pid && (!visible || surface_on_screen(hwnd)) {
                return Some(hwnd);
            }
            previous = hwnd;
        }
    }
    None
}

/// 只调用 Explorer 的隐藏图标箭头，避免误触输入法、快捷设置等同级控件。
fn overflow_chevron(uia: &IUIAutomation, tray: HWND) -> Option<IUIAutomationElement> {
    unsafe {
        let root = uia.ElementFromHandle(tray).ok()?;
        ["显示隐藏的图标", "隐藏的图标菜单", "Show hidden icons"].iter().find_map(|name| {
            let condition = uia.CreatePropertyCondition(UIA_NamePropertyId, &VARIANT::from(*name)).ok()?;
            root.FindFirst(TreeScope_Descendants, &condition).ok()
        })
    }
}

/// Win11 XAML 托盘位于任务栏的另一棵子树。以控件 ID 识别通知图标，旧版才回退到通知工具栏。
fn scan_buttons(uia: &IUIAutomation, tray: HWND) -> (Option<Vec<NativeButton>>, Option<Vec<NativeButton>>) {
    let mut ordinals = HashMap::new();
    let main = surface_on_screen(tray).then(|| enumerate_surface(uia, tray, false, &mut ordinals)).flatten();
    let overflow = overflow_window(tray, true).and_then(|hwnd| enumerate_surface(uia, hwnd, true, &mut ordinals));
    (main, overflow)
}

/// 任务栏的位置可能已更新，但 XAML 子树仍在加载。等实际通知项出现后再决定是否切换到溢出区。
fn wait_for_buttons(
    uia: &IUIAutomation,
    tray: HWND,
    timeout: Duration,
    cancel: Option<&CancelSignal>,
    ready: impl Fn(Option<&[NativeButton]>, Option<&[NativeButton]>) -> bool,
) -> (Option<Vec<NativeButton>>, Option<Vec<NativeButton>>) {
    let deadline = Instant::now() + timeout;
    loop {
        let buttons = scan_buttons(uia, tray);
        if ready(buttons.0.as_deref(), buttons.1.as_deref()) || Instant::now() >= deadline {
            return buttons;
        }
        if let Some(sig) = cancel {
            if sig.wait_timeout(Duration::from_millis(12)) {
                return buttons;
            }
        } else {
            thread::sleep(Duration::from_millis(12));
        }
    }
}

fn enumerate_surface(
    uia: &IUIAutomation,
    hwnd: HWND,
    overflow: bool,
    ordinals: &mut HashMap<String, usize>,
) -> Option<Vec<NativeButton>> {
    unsafe {
        let root = uia.ElementFromHandle(hwnd).ok()?;
        let notify_id = uia.CreatePropertyCondition(UIA_AutomationIdPropertyId, &VARIANT::from("NotifyItemIcon")).ok()?;
        let mut buttons = root.FindAll(TreeScope_Descendants, &notify_id).ok()?;
        if buttons.Length().ok()? == 0 {
            let legacy = if overflow {
                (crate::win32::class_name(hwnd) == "NotifyIconOverflowWindow").then_some(hwnd)
            } else {
                let notify = FindWindowExW(hwnd, None, w!("TrayNotifyWnd"), None).ok();
                notify.filter(|notify| {
                    let pager = FindWindowExW(*notify, None, w!("SysPager"), None).ok();
                    FindWindowExW(pager.unwrap_or(*notify), None, w!("ToolbarWindow32"), None).is_ok()
                })
            };
            if let Some(legacy) = legacy {
                let root = uia.ElementFromHandle(legacy).ok()?;
                let condition = uia.CreatePropertyCondition(UIA_ControlTypePropertyId, &VARIANT::from(UIA_ButtonControlTypeId.0)).ok()?;
                buttons = root.FindAll(TreeScope_Descendants, &condition).ok()?;
            }
        }

        let image_cond = uia.CreatePropertyCondition(UIA_ControlTypePropertyId, &VARIANT::from(UIA_ImageControlTypeId.0)).ok()?;
        let mut items = Vec::new();
        for i in 0..buttons.Length().ok()? {
            let Ok(element) = buttons.GetElement(i) else { continue };
            let name = element.CurrentName().unwrap_or_default().to_string();
            let lower_name = name.to_lowercase();
            if name.trim().is_empty() || lower_name.contains("windock")
                || element.CurrentIsOffscreen().map_or(true, |hidden| hidden.as_bool())
            {
                continue;
            }
            let button_rect = element.CurrentBoundingRectangle().unwrap_or_default();
            if button_rect.right <= button_rect.left || button_rect.bottom <= button_rect.top {
                continue;
            }
            // 高 DPI 下按钮远大于图标。只采样其中的 Image，旧工具栏按钮则使用自身范围。
            let image_rect = element.FindFirst(TreeScope_Descendants, &image_cond)
                .and_then(|image| image.CurrentBoundingRectangle()).unwrap_or(button_rect);
            let base = stable_tray_base_name(&name).to_string();
            let ordinal = ordinals.entry(base).or_default();
            let key = tray_key(&name, *ordinal);
            *ordinal += 1;
            let item = TrayItem { key: key.clone(), native_tip: Some(name.clone()), name, uia_key: Some(key), registration: None, legacy_keys: Vec::new(),
                overflow, app_exe: None, owner_pid: None, app_hwnds: Vec::new() };
            items.push(NativeButton { item, element, root: hwnd, button_rect, image_rect, owner_pids: Vec::new() });
        }
        Some(items)
    }
}

fn registration_item(entry: &Registration) -> TrayItem {
    let key = entry.key();
    let app_exe = (!entry.system()).then(|| entry.exe.clone());
    let mut legacy_keys: Vec<_> = entry.names.iter().map(|name| tray_key(name, 0)).collect();
    if entry.id == entry.settings_id {
        if let Some(exe) = &app_exe {
            legacy_keys.push(format!("app:{}", canonical_exe_lower(exe)));
        }
    }
    TrayItem {
        key: key.clone(),
        name: entry.title().to_string(),
        native_tip: entry.initial_tip.clone(),
        uia_key: Some(key),
        registration: Some(entry.id),
        legacy_keys,
        overflow: entry.overflow,
        app_exe,
        owner_pid: entry.owner_pid,
        app_hwnds: Vec::new(),
    }
}

fn read_registrations(tray: HWND, cache: &TrayIconCache, generation: u64, canceled: impl Fn() -> bool) -> Option<Arc<[Registration]>> {
    let mut legacy_owners = cache.legacy_owners.lock().unwrap_or_else(|error| error.into_inner());
    let mut next_owners = legacy_owners.clone();
    let mut registered = tray_registry::active_registrations(
        tray,
        &mut next_owners,
        |id, snap_hash| cache.snapshot_unchanged(id, snap_hash),
        canceled,
    )?;
    *legacy_owners = next_owners;
    let active_ids: HashSet<u64> = registered.iter().map(|entry| entry.id).collect();
    cache.sync_active_ids(&active_ids);
    for entry in &mut registered {
        let key = entry.key();
        if let Some(pixels) = entry.pixels.take() {
            cache.insert_if_changed(&key, pixels, generation);
            if let Some(hash) = entry.snapshot_hash {
                cache.record_snapshot_hash(entry.id, hash, generation);
            }
        }
    }
    let registered: Arc<[Registration]> = registered.into();
    let mut latest = cache.registrations.lock().unwrap_or_else(|error| error.into_inner());
    if latest.as_ref().is_none_or(|(_, current, _)| *current <= generation) {
        *latest = Some((crate::taskbar::window_pid(tray), generation, registered.clone()));
    }
    Some(registered)
}

/// 采集当前已展开溢出面板窗口内各注册项的实时屏幕坐标（若系统仅返回统一折叠箭头则自动过滤失效结果）。
fn collect_overflow_live_rects(overflow_hwnd: Option<HWND>, registered: &[Registration]) -> HashMap<u64, RECT> {
    let Some(hwnd) = overflow_hwnd else {
        return HashMap::new();
    };
    let mut bounds = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut bounds) }.is_err() {
        return HashMap::new();
    }
    let mut inside = Vec::new();
    for entry in registered {
        if let Some(rect) = entry.live_rect() {
            let c = center(rect);
            if c.x >= bounds.left && c.x < bounds.right && c.y >= bounds.top && c.y < bounds.bottom {
                inside.push((entry.id, rect));
            }
        }
    }
    // 只采用面板内唯一的坐标。多个图标共用折叠箭头坐标时不能据此绑定实例。
    inside.iter().copied().filter(|&(id, rect)| {
        !inside.iter().any(|&(other, slot)| other != id && same_overflow_slot(rect, slot))
    }).collect()
}

fn read_hidden_overflow(
    uia: &IUIAutomation,
    tray: HWND,
    registered: Option<&[Registration]>,
    cache: &TrayIconCache,
    generation: u64,
    cover_ctx: CoverContext,
    cancel: &Arc<CancelSignal>,
) -> Option<(Vec<NativeButton>, bool)> {
    let popup = HiddenOverflow::open(uia, tray, cover_ctx, Some(cancel.clone()))?;
    let expected = registered.map_or(1, |entries| entries.iter().filter(|entry| entry.overflow).count().max(1));
    let mut overflow = wait_for_buttons(
        uia,
        tray,
        Duration::from_millis(500),
        Some(cancel),
        |_, overflow| cancel.is_canceled() || overflow.is_some_and(|buttons| buttons.len() >= expected),
    )
    .1;
    if cancel.is_canceled() {
        drop(popup);
        return None;
    }
    let live_rects = registered
        .map(|entries| collect_overflow_live_rects(Some(popup.window), entries))
        .unwrap_or_default();
    if let Some(registered) = registered {
        let tips = cache.learned_tips_snapshot();
        associate_buttons(None, overflow.as_deref_mut(), registered, &live_rects, &tips);
        if let Some(buttons) = overflow.as_deref() {
            cache.record_learned_tips(buttons);
        }
    }
    // 趁原生溢出面板已在遮罩后展开，先等 XAML 淡入稳定再穿透遮罩采集真实图标像素，替换注册表陈旧快照
    let live_changed = if let Some(buttons) = overflow.as_deref_mut() {
        capture_overflow_buttons(uia, popup.window, buttons, cache, generation, true, Some(cancel))
    } else {
        false
    };
    drop(popup);
    overflow.map(|buttons| (buttons, live_changed))
}

/// 悬停读取隐藏区时用遮罩挡住系统面板，并在 Explorer 接管焦点后归还给原窗口。
struct HiddenOverflow {
    tray: HWND,
    window: HWND,
    foreground: HWND,
    _cover: DesktopCover,
}

impl HiddenOverflow {
    fn open(
        uia: &IUIAutomation,
        tray: HWND,
        cover_ctx: CoverContext,
        cancel: Option<Arc<CancelSignal>>,
    ) -> Option<Self> {
        let window = overflow_window(tray, false)?;
        let foreground = unsafe { GetForegroundWindow() };
        let cover = tray_popup::taskbar_cover(window, false, cover_ctx, cancel)?;
        let chevron = overflow_chevron(uia, tray)?;
        invoke_element(&chevron).then_some(Self { tray, window, foreground, _cover: cover })
    }

}

impl Drop for HiddenOverflow {
    fn drop(&mut self) {
        let foreground = unsafe { GetForegroundWindow() };
        if crate::taskbar::window_pid(foreground) == crate::taskbar::window_pid(self.tray) {
            unsafe { let _ = SetForegroundWindow(self.foreground); }
        }
        crate::taskbar::hide_window(self.window);
        wait_until(|| !crate::taskbar::is_visible(self.window));
        unsafe { let _ = DwmFlush(); }
    }
}

fn registrations_as_items(registered: Option<&[Registration]>) -> Option<Vec<TrayItem>> {
    registered.map(|entries| entries.iter().map(registration_item).collect())
}

fn bind_button(button: &mut NativeButton, entry: &Registration) {
    let mut item = registration_item(entry);
    button.owner_pids.clone_from(&entry.pids);
    // 注册名称用于稳定排列，实时原生文字单独用于悬停提示。
    item.native_tip = button.item.native_tip.take();
    if let Some(legacy) = button.item.uia_key.take().filter(|key| !item.legacy_keys.contains(key)) {
        item.legacy_keys.push(legacy);
    }
    item.overflow = button.item.overflow;
    button.item = item;
}

/// 主托盘的 Shell 坐标与 UIA 坐标只在边框处差一像素。忽略自动隐藏时移动的短边。
fn same_slot(registration: RECT, button: RECT, horizontal: bool) -> bool {
    let close = |a: i32, b: i32| a.abs_diff(b) <= 3;
    let a = center(registration);
    let b = center(button);
    (if horizontal { close(a.x, b.x) } else { close(a.y, b.y) })
        && close(registration.right - registration.left, button.right - button.left)
        && close(registration.bottom - registration.top, button.bottom - button.top)
}

/// 溢出面板网格为二维排布，同时核对横纵中心坐标与控件尺寸。
fn same_overflow_slot(registration: RECT, button: RECT) -> bool {
    let close = |a: i32, b: i32| a.abs_diff(b) <= 4;
    let a = center(registration);
    let b = center(button);
    close(a.x, b.x)
        && close(a.y, b.y)
        && close(registration.right - registration.left, button.right - button.left)
        && close(registration.bottom - registration.top, button.bottom - button.top)
}

fn horizontal_tray(tray: HWND) -> bool {
    let mut bounds = RECT::default();
    let _ = unsafe { GetWindowRect(tray, &mut bounds) };
    bounds.right - bounds.left >= bounds.bottom - bounds.top
}

/// 在仅允许 1-to-1 唯一匹配的约束下，把候选映射提交到 `assigned` 与 `used_regs`。
fn commit_unique_candidates(
    candidates: &[Option<usize>],
    assigned: &mut [Option<usize>],
    used_regs: &mut [bool],
) {
    for (bi, &cand) in candidates.iter().enumerate() {
        let Some(ri) = cand else { continue };
        if assigned[bi].is_some() || used_regs[ri] {
            continue;
        }
        if candidates.iter().filter(|c| **c == Some(ri)).count() == 1 {
            assigned[bi] = Some(ri);
            used_regs[ri] = true;
        }
    }
}

/// 溢出区多阶段绑定：依次尝试实时网格坐标、注册表名称/别名、历史已学动态提示、有序锚点对齐与全局唯一残差消元。
fn match_overflow_indices(
    button_names: &[&str],
    button_rects: &[RECT],
    registered: &[&Registration],
    live_rects: &HashMap<u64, RECT>,
    learned_tips: &HashMap<u64, String>,
) -> Vec<Option<usize>> {
    let b_len = button_names.len();
    let r_len = registered.len();
    let mut assigned = vec![None; b_len];
    let mut used_regs = vec![false; r_len];

    // 1. 实时溢出槽位坐标匹配（无视动态变更的提示文案）
    if !live_rects.is_empty() {
        let mut rect_cands = vec![None; b_len];
        for (bi, &rect) in button_rects.iter().enumerate() {
            let mut hits = registered.iter().enumerate().filter(|(ri, entry)| {
                !used_regs[*ri]
                    && live_rects
                        .get(&entry.id)
                        .is_some_and(|lr| same_overflow_slot(*lr, rect))
            });
            if let Some((ri, _)) = hits.next().filter(|_| hits.next().is_none()) {
                rect_cands[bi] = Some(ri);
            }
        }
        commit_unique_candidates(&rect_cands, &mut assigned, &mut used_regs);
    }

    // 2. 主候选名称/系统 GUID 别名匹配
    let mut name_cands = vec![None; b_len];
    for (bi, &bname) in button_names.iter().enumerate() {
        if assigned[bi].is_some() {
            continue;
        }
        name_cands[bi] = unique_best(registered.iter().enumerate().filter_map(|(ri, entry)| {
            if used_regs[ri] {
                return None;
            }
            entry
                .names
                .iter()
                .filter_map(|name| name_match(bname, name))
                .max()
                .map(|rank| (ri, rank))
        }));
    }
    commit_unique_candidates(&name_cands, &mut assigned, &mut used_regs);

    // 3. 历史已认领的动态提示文案匹配（如多次出现的“同步成功”）
    if !learned_tips.is_empty() {
        let mut tip_cands = vec![None; b_len];
        for (bi, &bname) in button_names.iter().enumerate() {
            if assigned[bi].is_some() {
                continue;
            }
            tip_cands[bi] = unique_best(registered.iter().enumerate().filter_map(|(ri, entry)| {
                if used_regs[ri] {
                    return None;
                }
                learned_tips
                    .get(&entry.id)
                    .and_then(|tip| name_match(bname, tip))
                    .map(|rank| (ri, rank))
            }));
        }
        commit_unique_candidates(&tip_cands, &mut assigned, &mut used_regs);
    }

    // 4. 校验排序一致性：全体等长且无逆序时按序补齐；否则在单调锚点之间做等长区间对齐
    if registered.iter().all(|entry| entry.order.is_some())
        && verified_overflow_order(&assigned, r_len)
    {
        for bi in 0..b_len {
            if assigned[bi].is_none() && !used_regs[bi] {
                assigned[bi] = Some(bi);
                used_regs[bi] = true;
            }
        }
    } else {
        let anchors: Vec<(usize, usize)> = assigned
            .iter()
            .enumerate()
            .filter_map(|(bi, ri)| ri.map(|r| (bi, r)))
            .collect();
        let strictly_monotonic = anchors.len() >= 2
            && anchors.windows(2).all(|w| w[0].0 < w[1].0 && w[0].1 < w[1].1);
        if strictly_monotonic {
            for win in anchors.windows(2) {
                let (b0, r0) = win[0];
                let (b1, r1) = win[1];
                let b_gap = b1 - b0 - 1;
                let r_gap = r1 - r0 - 1;
                if b_gap > 0
                    && b_gap == r_gap
                    && (1..=b_gap).all(|k| {
                        assigned[b0 + k].is_none()
                            && !used_regs[r0 + k]
                            && registered[r0 + k].order.is_some()
                    })
                {
                    for k in 1..=b_gap {
                        assigned[b0 + k] = Some(r0 + k);
                        used_regs[r0 + k] = true;
                    }
                }
            }
        }
    }

    // 5. 全局唯一残差消元：当所有可识别图标绑定后仅余 1 个按钮与 1 个未用注册项时，构成唯一双射
    let rem_b: Vec<usize> = (0..b_len).filter(|&bi| assigned[bi].is_none()).collect();
    let rem_r: Vec<usize> = (0..r_len).filter(|&ri| !used_regs[ri]).collect();
    if rem_b.len() == 1 && rem_r.len() == 1 {
        assigned[rem_b[0]] = Some(rem_r[0]);
    }

    assigned
}

fn bind_overflow(
    buttons: &mut [NativeButton],
    registered: &[&Registration],
    live_rects: &HashMap<u64, RECT>,
    learned_tips: &HashMap<u64, String>,
) {
    let names: Vec<&str> = buttons.iter().map(|b| b.item.name.as_str()).collect();
    let rects: Vec<RECT> = buttons.iter().map(|b| b.button_rect).collect();
    let assigned = match_overflow_indices(&names, &rects, registered, live_rects, learned_tips);
    for (button, matched) in buttons.iter_mut().zip(assigned) {
        if let Some(ri) = matched {
            bind_button(button, registered[ri]);
        }
    }
}

fn verified_overflow_order(assigned: &[Option<usize>], registered_count: usize) -> bool {
    assigned.len() == registered_count
        && assigned.iter().filter(|item| item.is_some()).count() >= 2
        && assigned.iter().enumerate().all(|(index, guess)| guess.is_none_or(|known| known == index))
}

fn associate_buttons(
    main: Option<&mut [NativeButton]>,
    overflow: Option<&mut [NativeButton]>,
    registered: &[Registration],
    live_rects: &HashMap<u64, RECT>,
    learned_tips: &HashMap<u64, String>,
) {
    // 同 UID 的实例可以分别位于两区，注册表共享的提升状态无法描述每个实际槽位。
    let shared_settings: HashSet<_> = registered.iter().filter(|entry| entry.id != entry.settings_id)
        .map(|entry| entry.settings_id).collect();
    let mut main_ids = HashSet::new();
    if let Some(buttons) = main {
        let horizontal = buttons.first().is_none_or(|button| horizontal_tray(button.root));
        let main_slots: Vec<_> = registered.iter().filter(|entry| !entry.overflow || shared_settings.contains(&entry.settings_id))
            .filter_map(|entry| entry.live_rect().map(|rect| (entry, rect))).collect();
        for button in buttons {
            let mut matches = main_slots.iter().filter(|(entry, rect)| !main_ids.contains(&entry.id)
                && same_slot(*rect, button.button_rect, horizontal));
            if let Some((entry, _)) = matches.next().filter(|_| matches.next().is_none()) {
                bind_button(button, entry);
                main_ids.insert(entry.id);
            }
        }
    }
    if let Some(buttons) = overflow {
        let registered: Vec<_> = registered.iter().filter(|entry| {
            !main_ids.contains(&entry.id) && (entry.overflow || shared_settings.contains(&entry.settings_id))
        }).collect();
        bind_overflow(buttons, &registered, live_rects, learned_tips);
    }
}

fn center(rect: RECT) -> POINT {
    POINT { x: rect.left + (rect.right - rect.left) / 2, y: rect.top + (rect.bottom - rect.top) / 2 }
}

/// 屏幕采样和鼠标透传前校验落点仍属于该托盘窗口，避免读到遮挡窗口或误点击。
fn belongs_to(root: HWND, point: POINT) -> bool {
    unsafe { GetAncestor(WindowFromPoint(point), GA_ROOT) == root }
}

/// 托盘被覆盖时，从它自己的窗口取像素，避免采进上方窗口的内容。
fn print_surface(hwnd: HWND) -> Option<(RECT, DibTarget)> {
    let mut bounds = RECT::default();
    unsafe {
        if IsHungAppWindow(hwnd).as_bool() {
            return None;
        }
        GetWindowRect(hwnd, &mut bounds).ok()?;
    }
    let w = bounds.right - bounds.left;
    let h = bounds.bottom - bounds.top;
    let mut dib = DibTarget::default();
    if w <= 0 || h <= 0 || i64::from(w) * i64::from(h) > 2_097_152 || !dib.ensure(w, h) {
        return None;
    }
    unsafe {
        if !PrintWindow(hwnd, dib.mem_dc?, PRINT_WINDOW_FLAGS(PW_RENDERFULLCONTENT)).as_bool() {
            return None;
        }
        let _ = GdiFlush();
    }
    Some((bounds, dib))
}

fn icon_from_surface(bounds: &RECT, dib: &DibTarget, rect: RECT) -> Option<IconPixels> {
    if rect.left < bounds.left || rect.top < bounds.top || rect.right > bounds.right || rect.bottom > bounds.bottom {
        return None;
    }
    let mut pixels = Vec::new();
    let start = (rect.left - bounds.left) as usize * 4;
    let end = (rect.right - bounds.left) as usize * 4;
    let stride = dib.w as usize * 4;
    let src = unsafe { std::slice::from_raw_parts(dib.ptr as *const u8, stride * dib.h as usize) };
    for y in (rect.top - bounds.top)..(rect.bottom - bounds.top) {
        let offset = y as usize * stride;
        pixels.extend_from_slice(&src[offset + start..offset + end]);
    }
    crate::dock::icons::key_out_icon_background(pixels, rect.right - rect.left, rect.bottom - rect.top)
}

/// 刷新原生按钮内 `Image` 控件的最新屏幕矩形，兼容 XAML 溢出浮层滑入动画导致的短暂坐标漂移。
fn refresh_button_image_rects(uia: &IUIAutomation, buttons: &mut [NativeButton]) {
    let Ok(image_cond) = (unsafe {
        uia.CreatePropertyCondition(UIA_ControlTypePropertyId, &VARIANT::from(UIA_ImageControlTypeId.0))
    }) else {
        return;
    };
    for button in buttons {
        let updated = unsafe {
            button
                .element
                .FindFirst(TreeScope_Descendants, &image_cond)
                .and_then(|image| image.CurrentBoundingRectangle())
                .or_else(|_| button.element.CurrentBoundingRectangle())
        };
        if let Ok(rect) = updated {
            if rect.right > rect.left && rect.bottom > rect.top {
                button.image_rect = rect;
            }
        }
    }
}

/// 采样所有按钮图像区域的像素哈希，用于判定 XAML 溢出浮层淡入动画是否已静止就绪。
fn sample_buttons_surface_hash(bounds: &RECT, dib: &DibTarget, buttons: &[NativeButton]) -> u64 {
    let Some(ptr) = (!dib.ptr.is_null()).then_some(dib.ptr) else {
        return 0;
    };
    let stride = dib.w as usize * 4;
    let src = unsafe { std::slice::from_raw_parts(ptr as *const u8, stride * dib.h as usize) };
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for button in buttons {
        let r = button.image_rect;
        let x0 = (r.left - bounds.left).clamp(0, dib.w);
        let y0 = (r.top - bounds.top).clamp(0, dib.h);
        let x1 = (r.right - bounds.left).clamp(x0, dib.w);
        let y1 = (r.bottom - bounds.top).clamp(y0, dib.h);
        for y in y0..y1 {
            let row = y as usize * stride;
            for b in &src[row + x0 as usize * 4..row + x1 as usize * 4] {
                hash ^= u64::from(*b);
                hash = hash.wrapping_mul(0x1000_0000_01b3);
            }
        }
    }
    hash
}

fn wait_cancelable(cancel: Option<&CancelSignal>, ms: u64) -> bool {
    let dur = Duration::from_millis(ms);
    if let Some(sig) = cancel {
        sig.wait_timeout(dur)
    } else {
        thread::sleep(dur);
        false
    }
}

/// 截取溢出区原生图标像素并更新为 `Live` 缓存：通过排除 WinDock 自有遮罩窗口零闪烁直采屏幕上的真实 XAML 图标。
fn capture_overflow_buttons(
    uia: &IUIAutomation,
    overflow_hwnd: HWND,
    buttons: &mut [NativeButton],
    cache: &TrayIconCache,
    generation: u64,
    settle: bool,
    cancel: Option<&CancelSignal>,
) -> bool {
    if buttons.is_empty() || overflow_hwnd.0.is_null() {
        return false;
    }
    if cancel.is_some_and(|sig| sig.is_canceled()) {
        return false;
    }
    let mut bounds = RECT::default();
    if unsafe { GetWindowRect(overflow_hwnd, &mut bounds).is_err() }
        || bounds.right <= bounds.left
        || bounds.bottom <= bounds.top
    {
        return false;
    }

    let mut captured: Option<(RECT, DibTarget)> = None;
    if settle {
        // 先等待 Win11 XAML 溢出浮层完成大部分淡入再连续对比两帧，确认透明度与坐标已稳定
        if wait_cancelable(cancel, 110) {
            return false;
        }
        let mut prev_hash: Option<u64> = None;
        for step in 0..3 {
            if cancel.is_some_and(|sig| sig.is_canceled()) {
                return false;
            }
            refresh_button_image_rects(uia, buttons);
            if unsafe { GetWindowRect(overflow_hwnd, &mut bounds).is_ok() }
                && bounds.right > bounds.left
                && bounds.bottom > bounds.top
            {
                if let Some(dib) = tray_popup::capture_screen_excluding_own(bounds) {
                    let h = sample_buttons_surface_hash(&bounds, &dib, buttons);
                    captured = Some((bounds, dib));
                    if prev_hash == Some(h) && h != 0 {
                        break;
                    }
                    prev_hash = Some(h);
                }
            }
            if step < 2 && wait_cancelable(cancel, 40) {
                return false;
            }
        }
    } else if let Some(dib) = tray_popup::capture_screen_excluding_own(bounds) {
        captured = Some((bounds, dib));
    }

    // 兜底：若屏幕直采失败（如无有效屏幕上下文），对经典溢出窗口尝试 PrintWindow
    if captured.is_none() {
        captured = print_surface(overflow_hwnd);
    }
    let Some((bounds, dib)) = captured else {
        return false;
    };

    let mut icons_changed = false;
    for button in buttons.iter() {
        if cancel.is_some_and(|sig| sig.is_canceled()) {
            break;
        }
        let icon = button.image_rect;
        let width = icon.right - icon.left;
        let height = icon.bottom - icon.top;
        if !(8..=128).contains(&width) || !(8..=128).contains(&height) {
            continue;
        }
        let area = RECT {
            left: (icon.left - 1).max(bounds.left),
            top: (icon.top - 1).max(bounds.top),
            right: (icon.right + 1).min(bounds.right),
            bottom: (icon.bottom + 1).min(bounds.bottom),
        };
        if area.right - area.left < 8 || area.bottom - area.top < 8 {
            continue;
        }
        if tray_popup::is_occluded_by_external_window(overflow_hwnd, area) {
            continue;
        }
        if let Some(pixels) = icon_from_surface(&bounds, &dib, area)
            .as_ref()
            .and_then(crop_opaque)
            .filter(|cropped| looks_like_real_icon(cropped))
            .and_then(|p| normalize_square(&p, 32))
        {
            icons_changed |= cache.insert_live_if_changed(&button.item.key, pixels, generation);
        }
    }
    icons_changed
}

fn collect_snapshot(
    uia: &IUIAutomation,
    main: Option<&[NativeButton]>,
    mut overflow: Option<&mut [NativeButton]>,
    overflow_win: Option<HWND>,
    cache: &TrayIconCache,
    generation: u64,
    covered: bool,
    registered: Option<&[Registration]>,
) -> TraySnapshot {
    let mut icons_changed = false;
    let main = main.map(|buttons| {
        let mut printed = None;
        buttons
            .iter()
            .map(|button| {
                if let Some(pixels) = capture_button(button, covered, &mut printed)
                    .as_ref()
                    .and_then(crop_opaque)
                    .filter(|cropped| looks_like_real_icon(cropped))
                    .and_then(|p| normalize_square(&p, 32))
                {
                    icons_changed |= cache.insert_live_if_changed(&button.item.key, pixels, generation);
                }
                button.item.clone()
            })
            .collect()
    });
    if let Some(buttons) = overflow.as_deref_mut() {
        let target_hwnd = overflow_win.or_else(|| buttons.first().map(|b| b.root));
        if let Some(hwnd) = target_hwnd {
            icons_changed |= capture_overflow_buttons(uia, hwnd, buttons, cache, generation, false, None);
        }
    }
    let overflow = overflow.map(|buttons| buttons.iter().map(|b| b.item.clone()).collect());
    TraySnapshot { main, overflow, registered: registrations_as_items(registered), generation, icons_changed }
}

fn capture_button(button: &NativeButton, covered: bool, printed: &mut Option<Option<(RECT, DibTarget)>>) -> Option<IconPixels> {
    let icon = button.image_rect;
    let width = icon.right - icon.left;
    let height = icon.bottom - icon.top;
    if !(8..=128).contains(&width) || !(8..=128).contains(&height) {
        return None;
    }
    // 多取一像素作为原生背景色键，避免用图标内部像素作为背景色。
    let area = RECT { left: icon.left - 1, top: icon.top - 1, right: icon.right + 1, bottom: icon.bottom + 1 };
    if !covered && belongs_to(button.root, center(icon)) {
        return crate::dock::icons::capture_screen_rect(area.left, area.top, width + 2, height + 2);
    }
    if button.item.overflow {
        return None;
    }
    if let Some((bounds, dib)) = printed.get_or_insert_with(|| print_surface(button.root)).as_ref() {
        if let Some(px) = icon_from_surface(bounds, dib, area) {
            return Some(px);
        }
    }
    // 若 PrintWindow 失败或表面不可用且未被外部应用遮挡，则排除 WinDock 自有遮罩后直接屏幕采样兜底
    if !tray_popup::is_occluded_by_external_window(button.root, area) {
        if let Some(dib) = tray_popup::capture_screen_excluding_own(area) {
            return icon_from_surface(&area, &dib, area);
        }
    }
    None
}

/// 每个采样周期共用一次任务栏抓图。无变化时约半秒退还任务栏。
const FLASH_SAMPLE_STEP: Duration = Duration::from_millis(125);
const FLASH_SAMPLE_TICKS: u32 = 9;
/// 无法及时重新读取原生任务栏时，只在短时间内沿用上次确认的节奏。
const FLASH_REPLAY_LIMIT: Duration = Duration::from_secs(3);

#[derive(Clone)]
struct FlashFrame {
    pixels: IconPixels,
    hash: u64,
    since: Instant,
}

struct FlashPattern {
    latest: FlashFrame,
    alternate: FlashFrame,
    interval: Duration,
    presented: Option<u64>,
}

/// 抓图期间直接显示原生画面，只在两轮之间重放已确认的交替帧。
enum FlashDisplay {
    Sampled(FlashFrame),
    Replay(FlashPattern),
}

#[derive(Default)]
struct FlashSample {
    previous: Option<FlashFrame>,
    latest: Option<FlashFrame>,
    pattern: Option<FlashPattern>,
    last_visible: Option<IconPixels>,
}

impl FlashSample {
    /// 只记录画面实际切换的时刻。确认 A、B、A 后才允许在抓图间隔重放。
    fn observe(&mut self, pixels: IconPixels, blank: bool, since: Instant) -> Option<&FlashFrame> {
        let hash = fnv1a64(&pixels.px);
        if self.latest.as_ref().is_some_and(|last| last.hash == hash) {
            return None;
        }
        if !blank {
            self.last_visible = Some(pixels.clone());
        }
        let frame = FlashFrame { pixels, hash, since };
        self.pattern = self.previous.as_ref().filter(|previous| previous.hash == hash)
            .zip(self.latest.as_ref()).map(|(_, alternate)| FlashPattern {
                latest: frame.clone(),
                alternate: alternate.clone(),
                interval: since.duration_since(alternate.since),
                presented: None,
            });
        self.previous = self.latest.replace(frame);
        // 孤立空帧可能来自任务栏淡入。先看到真实图标后才显示后续空帧。
        self.latest.as_ref().filter(|_| self.last_visible.is_some())
    }

    /// 当前画面持续超过预期切换时刻时，说明本轮看到的动画已停下。
    fn replay(&self, now: Instant) -> Option<&FlashPattern> {
        self.pattern.as_ref().filter(|pattern| {
            now.saturating_duration_since(pattern.latest.since) <= pattern.interval + FLASH_SAMPLE_STEP
        })
    }
}

/// 在受控借用期间逐帧同步固定图标，归还任务栏时按每个图标的最近观测决定是否续播。
fn sample_flashing(
    target: HWND,
    buttons: &[NativeButton],
    pinned: &HashSet<String>,
    cache: &TrayIconCache,
    cancel: &CancelSignal,
    generation: u64,
) {
    let mut samples: Vec<_> = buttons.iter().filter(|button| pinned.contains(&button.item.key))
        .map(|button| (button, FlashSample::default())).collect();
    if samples.is_empty() {
        return;
    }
    let started = Instant::now();
    let blank = IconPixels { w: 32, h: 32, px: Arc::new(vec![0; 32 * 32 * 4]) };
    for tick in 0..=FLASH_SAMPLE_TICKS {
        let next = started + FLASH_SAMPLE_STEP * tick;
        let wait = next.saturating_duration_since(Instant::now());
        if cancel.wait_timeout(wait) {
            break;
        }
        // 每拍复用一张任务栏截图，过滤隐藏动画产生的细线等无效画面。
        let mut printed = None;
        let mut changed = false;
        for (button, sample) in &mut samples {
            let Some(raw) = capture_button(button, true, &mut printed) else { continue };
            if cancel.is_canceled() {
                break;
            }
            let cropped = crop_opaque(&raw);
            let is_blank = cropped.is_none();
            let pixels = match cropped {
                None => blank.clone(),
                Some(icon) if looks_like_real_icon(&icon) => {
                    let Some(pixels) = normalize_square(&icon, 32) else { continue };
                    pixels
                }
                Some(_) => continue,
            };
            if let Some(frame) = sample.observe(pixels, is_blank, Instant::now()) {
                changed |= cache.show_sampled_flash_frame(&button.item.key, frame);
            }
        }
        if changed {
            unsafe { let _ = PostMessageW(target, WM_APP_TRAY_FLASH_CHANGED, WPARAM(0), LPARAM(0)); }
        }
        let now = Instant::now();
        // 两种不同画面可能正在交替，给它们时间确认或停稳。静止图标尽早结束采样。
        if tick >= 4 && samples.iter().all(|(_, sample)| {
            sample.previous.is_none() || (sample.pattern.is_some() && sample.replay(now).is_none())
        }) {
            break;
        }
    }
    let now = Instant::now();
    let mut changed = false;
    for (button, mut sample) in samples {
        // 抓图完全失败时保留短期重放。成功读取的静止空帧也能结束旧动画。
        if sample.latest.is_none() {
            continue;
        }
        // 空帧只参与本轮闪烁，静态缓存始终使用最后一次有效图标。
        if let Some(pixels) = sample.last_visible.take() {
            cache.insert_live_if_changed(&button.item.key, pixels, generation);
        }
        let replay = if cancel.is_canceled() || sample.replay(now).is_none() {
            None
        } else {
            sample.pattern
        };
        changed |= cache.finish_flash_sample(&button.item.key, replay);
    }
    if changed {
        unsafe { let _ = PostMessageW(target, WM_APP_TRAY_FLASH_CHANGED, WPARAM(0), LPARAM(0)); }
    }
}

fn invoke_element(element: &IUIAutomationElement) -> bool {
    unsafe {
        element.GetCurrentPattern(UIA_InvokePatternId)
            .and_then(|pattern| pattern.cast::<IUIAutomationInvokePattern>())
            .and_then(|pattern| pattern.Invoke()).is_ok()
    }
}

/// 一次发送组合键的按下和释放事件，以保持修饰键状态完整。
fn send_chord(modifier: VIRTUAL_KEY, action: VIRTUAL_KEY) -> bool {
    let key = |vk: VIRTUAL_KEY, flags| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: vk, dwFlags: flags, ..Default::default() } },
    };
    let down = KEYBD_EVENT_FLAGS(0);
    let input = [key(modifier, down), key(action, down), key(action, KEYEVENTF_KEYUP), key(modifier, KEYEVENTF_KEYUP)];
    unsafe { SendInput(&input, std::mem::size_of::<INPUT>() as i32) as usize == input.len() }
}

fn wait_until(test: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_millis(500);
    while !test() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(8));
    }
}

fn wait_until_cancel(cancel: &CancelSignal, test: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_millis(500);
    while !cancel.is_canceled() && !test() && Instant::now() < deadline {
        if cancel.wait_timeout(Duration::from_millis(8)) {
            break;
        }
    }
}

fn find_target<'a>(
    item: &TrayItem,
    buttons: impl Iterator<Item = &'a NativeButton> + Clone,
) -> Option<&'a NativeButton> {
    if let Some(id) = item.registration {
        return buttons.filter(|button| button.item.registration == Some(id)
            && item.owner_pid.is_none_or(|pid| button.item.owner_pid == Some(pid))).next();
    }
    if let Some(key) = item.uia_key.as_deref() {
        let mut matches = buttons.clone().filter(|button| {
            (button.item.key == key || button.item.legacy_keys.iter().any(|old| old == key)) && button.item.overflow == item.overflow
        });
        if let Some(button) = matches.next().filter(|_| matches.next().is_none()) {
            return Some(button);
        }
    }
    item.app_exe.as_deref()?;
    unique_best(buttons.filter(|button| button.item.registration.is_none())
        .filter_map(|button| name_match(&button.item.name, &item.name).map(|rank| (button, rank))))
}

/// 等待原生托盘按钮在任务栏/溢出面板动画完成后稳定下来再移动光标。
fn settle_live_point(button: &NativeButton) -> Option<POINT> {
    let live_point = || unsafe { button.element.CurrentBoundingRectangle().ok() }
        .filter(|rect| rect.right > rect.left && rect.bottom > rect.top)
        .map(center);
    let deadline = Instant::now() + Duration::from_millis(200);
    let mut last = None;
    loop {
        if let Some(point) = live_point().filter(|point| belongs_to(button.root, *point)) {
            if last == Some(point) || Instant::now() >= deadline {
                return Some(point);
            }
            last = Some(point);
        } else if Instant::now() >= deadline {
            return None;
        } else {
            last = None;
        }
        thread::sleep(Duration::from_millis(25));
    }
}

/// 原生按钮能命中时透传同一鼠标动作。被遮住的按钮可用焦点键盘菜单。
fn click_button(button: &NativeButton, right: bool) -> (bool, Option<CursorMove>) {
    if !right && invoke_element(&button.element) {
        return (true, None);
    }
    // 旧实现可能没有 UIA 上下文动作，先等原生按钮位置稳定后再发送鼠标动作。
    let live_point = || unsafe { button.element.CurrentBoundingRectangle().ok() }
        .filter(|rect| rect.right > rect.left && rect.bottom > rect.top).map(center);
    if let Some(mut point) = settle_live_point(button) {
        unsafe {
            let mut old = POINT::default();
            // 使用经 DPI 校准确认的落点移动光标，避免跨缩放屏幕首次 SetCursorPos 落偏导致后续还原失灵。
            if GetCursorPos(&mut old).is_ok() && tray_popup::move_cursor_verified(point).is_some() {
                thread::sleep(Duration::from_millis(16));
                // 发送输入前再次校验坐标，若刚刚微移则跟进一次。
                let latest = live_point();
                if let Some(latest) = latest.filter(|latest| *latest != point && belongs_to(button.root, *latest)) {
                    if tray_popup::move_cursor_verified(latest).is_some() {
                        point = latest;
                        thread::sleep(Duration::from_millis(16));
                    }
                }
                if live_point() == Some(point) && belongs_to(button.root, point) {
                    let mut actual_moved = point;
                    let _ = GetCursorPos(&mut actual_moved);
                    if right {
                        MenuPlacement::set_live_source(actual_moved);
                    }
                    let (down, up) = if right { (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP) }
                        else { (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP) };
                    mouse_event(down, 0, 0, 0, 0);
                    thread::sleep(Duration::from_millis(25));
                    mouse_event(up, 0, 0, 0, 0);
                    if !right {
                        thread::sleep(Duration::from_millis(35));
                        let _ = tray_popup::move_cursor_verified(old);
                    }
                    return (
                        true,
                        right.then_some(CursorMove {
                            restore_to: old,
                            moved_to: actual_moved,
                        }),
                    );
                }
                let _ = tray_popup::move_cursor_verified(old);
            }
        }
    }
    if right && unsafe { button.element.SetFocus().is_ok() } {
        let focused = || unsafe { button.element.CurrentHasKeyboardFocus().is_ok_and(|focus| focus.as_bool()) };
        wait_until(focused);
        if focused() && send_chord(VK_SHIFT, VK_F10) {
            return (true, None);
        }
    }
    (false, None)
}

fn invoke(
    uia: &IUIAutomation,
    item: &TrayItem,
    anchor: Option<RECT>,
    peek: Option<TrayPeek>,
    cache: &TrayIconCache,
    cover_ctx: CoverContext,
    registered: Option<Arc<[Registration]>>,
) -> (bool, TraySnapshot, Option<isize>) {
    let Some(tray) = primary_taskbar() else { return (item.uia_key.is_none(), TraySnapshot::default(), None) };
    let right = anchor.is_some();
    let generation = bump_generation();
    let pid = crate::taskbar::window_pid(tray);
    let registered = registered.or_else(|| {
        let cached = cache.registrations.lock().unwrap_or_else(|error| error.into_inner()).as_ref()
            .filter(|(owner, _, _)| *owner == pid).map(|(_, _, entries)| entries.clone());
        cached.filter(|entries| item.registration.is_some_and(|id| {
            entries.iter().find(|entry| entry.id == id).is_some_and(|entry| {
                entry.current_placement().is_some_and(|(rect, overflow)| {
                    overflow == entry.overflow && (overflow || same_slot(entry.rect, rect, horizontal_tray(tray)))
                })
            })
        }))
    }).or_else(|| read_registrations(tray, cache, generation, || false));
    if right {
        // 顶部栏在按下时收到点击，交接前等待物理右键释放，避免释放消息关掉原生菜单。
        wait_until(|| unsafe { GetAsyncKeyState(i32::from(VK_RBUTTON.0)) >= 0 });
    }
    let foreground = unsafe { GetForegroundWindow() };
    let mut reveal = if let Some(peek) = peek {
        let Some(reveal) = TrayReveal::start(peek, right, true, cover_ctx.clone(), None) else {
            return (false, TraySnapshot::default(), None);
        };
        Some(reveal)
    } else {
        None
    };
    // 等待异步显示生效，再处理系统的自动隐藏状态。
    wait_until(|| unsafe { IsWindowVisible(tray).as_bool() });
    if let Some(cover) = reveal.as_ref().and_then(|display| display.cover.as_ref()) {
        cover.sync_zorder();
    }
    let mut buttons = scan_buttons(uia, tray);
    let revealed = buttons.0.as_ref().is_none_or(Vec::is_empty) || (right && reveal.is_some());
    if revealed {
        // Win+B 让 Explorer 展开自动隐藏的任务栏。
        send_chord(VK_LWIN, VK_B);
        buttons = wait_for_buttons(uia, tray, Duration::from_millis(500), None, |main, _| {
            main.is_some_and(|buttons| !buttons.is_empty())
        });
        if let Some(cover) = reveal.as_ref().and_then(|display| display.cover.as_ref()) {
            cover.sync_zorder();
        }
    }
    let (mut main, mut overflow) = buttons;
    if let Some(registered) = registered.as_deref() {
        let overflow_win = overflow_window(tray, true);
        let live_rects = overflow.as_ref().map(|_| collect_overflow_live_rects(overflow_win, registered)).unwrap_or_default();
        let tips = cache.learned_tips_snapshot();
        associate_buttons(main.as_deref_mut(), overflow.as_deref_mut(), registered, &live_rects, &tips);
        if let Some(buttons) = overflow.as_deref() {
            cache.record_learned_tips(buttons);
        }
    }
    let mut chevron = None;
    if find_target(item, main.iter().flatten().chain(overflow.iter().flatten())).is_none() && overflow.is_none() {
        // 溢出列表只有展开时才发布 UIA 元素，使用原生箭头打开并重新枚举。
        if let Some(display) = reveal.as_mut().filter(|display| display.cover.is_some()) {
            display.overflow_cover = overflow_window(tray, false)
                .and_then(|w| tray_popup::taskbar_cover(w, true, cover_ctx.clone(), None));
        }
        chevron = overflow_chevron(uia, tray).filter(invoke_element);
        if chevron.is_some() {
            let expected = registered.as_ref().map_or(1, |entries| entries.iter().filter(|entry| entry.overflow).count().max(1));
            (main, overflow) = wait_for_buttons(uia, tray, Duration::from_millis(500), None, |_, overflow| {
                overflow.is_some_and(|buttons| buttons.len() >= expected
                    || find_target(item, buttons.iter()).is_some()
                    || item.registration.is_some_and(|id| registered.as_deref().and_then(|entries| entries.iter().find(|entry| entry.id == id))
                        .is_some_and(|entry| buttons.iter().any(|button| entry.names.iter().any(|name| {
                            name_match(button.item.hint(), name).is_some_and(|(exact, _)| exact)
                        })))))
            });
            let opened_overflow = overflow_window(tray, true);
            if let Some(display) = reveal.as_mut() {
                // 只隐藏 WinDock 为当前交互打开的面板，遮罩在窗口隐藏前持续覆盖。
                display.opened_overflow = opened_overflow;
            }
            if let Some(registered) = registered.as_deref() {
                let live_rects = collect_overflow_live_rects(opened_overflow, registered);
                let tips = cache.learned_tips_snapshot();
                associate_buttons(main.as_deref_mut(), overflow.as_deref_mut(), registered, &live_rects, &tips);
                if let Some(buttons) = overflow.as_deref() {
                    cache.record_learned_tips(buttons);
                }
            }
        }
    }

    let covered = reveal.as_ref().is_some_and(|display| display.cover.is_some());
    let overflow_win = overflow.as_ref().and_then(|_| overflow_window(tray, true));
    // 右键路径只派发菜单，定期刷新继续负责图像采集。
    let mut snapshot = if right {
        TraySnapshot::default()
    } else {
        collect_snapshot(
            uia,
            main.as_deref(),
            overflow.as_deref_mut(),
            overflow_win,
            cache,
            generation,
            covered,
            registered.as_deref(),
        )
    };
    let target = find_target(item, main.iter().flatten().chain(overflow.iter().flatten()));
    let mut cursor = POINT::default();
    let click_cursor = right && unsafe { GetCursorPos(&mut cursor).is_ok() };
    let mut menu = None;
    let invoked = target.is_some_and(|button| {
        let Some(anchor) = anchor else { return click_button(button, false).0 };
        let exe_hint = item.app_exe.as_deref().or(button.item.app_exe.as_deref());
        let fallback_pids = if button.owner_pids.is_empty() {
            exe_hint.map(tray_registry::exe_pids).unwrap_or_default()
        } else {
            Vec::new()
        };
        let owner_pids = if button.owner_pids.is_empty() { &fallback_pids } else { &button.owner_pids };
        for &owner_pid in owner_pids {
            unsafe {
                let _ = AllowSetForegroundWindow(owner_pid);
            }
        }
        // 汇总注册表、应用窗口和托盘按钮的可执行路径，兼容多进程架构及子进程弹出自绘菜单的场景。
        let mut owner_exes = Vec::new();
        for candidate in [item.app_exe.as_ref(), button.item.app_exe.as_ref()].into_iter().flatten() {
            if !owner_exes.contains(candidate) {
                owner_exes.push(candidate.clone());
            }
        }
        if let Some(reg_id) = item.registration.or(button.item.registration) {
            if let Some(entries) = registered.as_deref() {
                if let Some(entry) = entries.iter().find(|e| e.id == reg_id) {
                    if !owner_exes.contains(&entry.exe) {
                        owner_exes.push(entry.exe.clone());
                    }
                }
            }
        }
        let target_elevated = owner_pids.iter().any(|&p| is_process_elevated(p));
        let source = center(button.button_rect);
        let opened = MenuPlacement::new(
            anchor,
            source,
            click_cursor.then_some(cursor),
            &item.app_hwnds,
            owner_pids,
            &owner_exes,
            target_elevated,
        )
        .open_at(
            cache.menu_uses_mouse(&button.item.key),
            // 让 Explorer 对这个通知图标发出原生上下文动作，光标可留在顶部栏。
            || unsafe { button.element.cast::<IUIAutomationElement3>().and_then(|el| el.ShowContextMenu()).is_ok() },
            || click_button(button, true),
        );
        if let Some(window) = opened.window {
            menu = Some(window.0 as isize);
            cache.remember_menu_input(&button.item.key, opened.used_mouse);
        }
        opened.dispatched
    });
    if invoked {
        if !right {
            // 左键后留出应用更新通知图标的时间。
            thread::sleep(Duration::from_millis(180));
            let (mut main, mut overflow) = scan_buttons(uia, tray);
            if let Some(registered) = registered.as_deref() {
                let overflow_win = overflow_window(tray, true);
                let live_rects = overflow.as_ref().map(|_| collect_overflow_live_rects(overflow_win, registered)).unwrap_or_default();
                let tips = cache.learned_tips_snapshot();
                associate_buttons(main.as_deref_mut(), overflow.as_deref_mut(), registered, &live_rects, &tips);
                if let Some(buttons) = overflow.as_deref() {
                    cache.record_learned_tips(buttons);
                }
            }
            let overflow_win = overflow.as_ref().and_then(|_| overflow_window(tray, true));
            let after = collect_snapshot(
                uia,
                main.as_deref(),
                overflow.as_deref_mut(),
                overflow_win,
                cache,
                bump_generation(),
                covered,
                registered.as_deref(),
            );
            if after.main.is_some() || after.overflow.is_some() {
                snapshot.icons_changed |= after.icons_changed;
                snapshot.generation = after.generation;
                snapshot.main = after.main.or(snapshot.main);
                snapshot.overflow = after.overflow.or(snapshot.overflow);
            }
        }
    } else {
        if let Some(chevron) = chevron.filter(|_| overflow_window(tray, true).is_some()) {
            invoke_element(&chevron);
        }
        if revealed {
            unsafe { let _ = SetForegroundWindow(foreground); }
        }
    }
    // 找到原生托盘时，即使系统拒绝派发输入，也不以窗口系统菜单代替托盘菜单。
    (target.is_none() && item.uia_key.is_none(), snapshot, menu)
}

/// 托盘图标缓存来源标记：实时屏幕/窗口采集优先级高于注册表 `IconSnapshot` 静态快照。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IconSource {
    Registry,
    Live,
}

/// 图标像素缓存（托盘镜像与窗口实时图标，预算 2 MB）。
pub struct TrayIconCache {
    inner: std::sync::Mutex<std::collections::HashMap<String, (IconPixels, u64, u64, IconSource)>>,
    bytes: std::sync::atomic::AtomicUsize,
    mouse_menus: Mutex<HashSet<String>>,
    registrations: Mutex<Option<(u32, u64, Arc<[Registration]>)>>,
    /// 同路径同 UID 的图标各自保留对应的回调窗口，完整扫描成功后才更新。
    legacy_owners: Mutex<HashMap<u64, (isize, u32)>>,
    flashes: Mutex<HashMap<String, FlashDisplay>>,
    /// 注册表 `IconSnapshot` 原始字节哈希（id -> (hash, generation)），用于感知图标动态更新并避免重复 WIC 解码。
    snapshot_hashes: Mutex<HashMap<u64, (u64, u64)>>,
    /// 上一次扫描仍然活跃的注册 ID 集合，用于在应用退出重启后重置 `Live` 标记。
    active_reg_ids: Mutex<HashSet<u64>>,
    /// 溢出区已成功认领的动态提示缓存（reg_id -> 最近绑定的 UIA 文本），协助后续扫描直接按提示对齐。
    learned_tips: Mutex<HashMap<u64, String>>,
}

pub const TRAY_ICON_BUDGET: usize = 2 * 1024 * 1024;

impl Default for TrayIconCache {
    fn default() -> Self {
        Self {
            inner: std::sync::Mutex::new(std::collections::HashMap::new()),
            bytes: std::sync::atomic::AtomicUsize::new(0),
            mouse_menus: Default::default(),
            registrations: Default::default(),
            legacy_owners: Default::default(),
            flashes: Default::default(),
            snapshot_hashes: Default::default(),
            active_reg_ids: Default::default(),
            learned_tips: Default::default(),
        }
    }
}

impl TrayIconCache {
    fn sync_active_ids(&self, active_ids: &HashSet<u64>) {
        let prev = {
            let mut guard = self.active_reg_ids.lock().unwrap_or_else(|error| error.into_inner());
            std::mem::replace(&mut *guard, active_ids.clone())
        };
        let disappeared: Vec<u64> = prev.difference(active_ids).copied().collect();
        if disappeared.is_empty() {
            return;
        }
        // 已退出应用的注册项再次启动时，解除旧 Live 锁并清理快照哈希，允许重新拉取最新注册快照与实时画面
        let mut hashes = self.snapshot_hashes.lock().unwrap_or_else(|error| error.into_inner());
        let mut map = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        for id in disappeared {
            hashes.remove(&id);
            if let Some(entry) = map.get_mut(&format!("tray:{id}")) {
                entry.3 = IconSource::Registry;
            }
        }
    }

    fn snapshot_unchanged(&self, id: u64, hash: u64) -> bool {
        let has_px = self.get(&format!("tray:{id}")).is_some();
        has_px
            && self
                .snapshot_hashes
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .get(&id)
                .is_some_and(|&(stored_hash, _)| stored_hash == hash)
    }

    fn record_snapshot_hash(&self, id: u64, hash: u64, generation: u64) {
        let mut map = self.snapshot_hashes.lock().unwrap_or_else(|error| error.into_inner());
        if map.get(&id).is_none_or(|&(_, cur_gen)| cur_gen <= generation) {
            map.insert(id, (hash, generation));
        }
    }

    fn learned_tips_snapshot(&self) -> HashMap<u64, String> {
        self.learned_tips.lock().unwrap_or_else(|error| error.into_inner()).clone()
    }

    fn record_learned_tips(&self, buttons: &[NativeButton]) {
        let mut tips = self.learned_tips.lock().unwrap_or_else(|error| error.into_inner());
        for button in buttons {
            let Some(reg_id) = button.item.registration else { continue };
            if let Some(tip) = button.item.native_tip.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
                // 若多个注册项先后声明相同提示，先移除旧认领避免歧义
                let dup_ids: Vec<u64> = tips
                    .iter()
                    .filter(|(&k, v)| k != reg_id && v.as_str() == tip)
                    .map(|(&k, _)| k)
                    .collect();
                for old_id in dup_ids {
                    tips.remove(&old_id);
                }
                tips.insert(reg_id, tip.to_string());
            }
        }
    }

    fn menu_uses_mouse(&self, key: &str) -> bool {
        self.mouse_menus.lock().unwrap_or_else(|error| error.into_inner()).contains(key)
    }

    fn remember_menu_input(&self, key: &str, mouse: bool) {
        let mut keys = self.mouse_menus.lock().unwrap_or_else(|error| error.into_inner());
        if mouse {
            keys.insert(key.to_string());
        } else {
            keys.remove(key);
        }
    }

    fn insert_with_source(&self, key: &str, px: IconPixels, generation: u64, source: IconSource) -> bool {
        let hash = fnv1a64(&px.px);
        let cost = px.px.len() + 64;
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cur) = map.get_mut(key) {
            if cur.1 > generation {
                return false;
            }
            // 已采集的实时屏幕图标不可被注册表陈旧快照（如 QQ 离线灰企鹅）覆盖回退
            if cur.3 == IconSource::Live && source == IconSource::Registry {
                return false;
            }
            if cur.2 == hash {
                cur.1 = generation;
                if source == IconSource::Live {
                    cur.3 = IconSource::Live;
                }
                return false;
            }
        }
        if let Some(old) = map.insert(key.to_string(), (px, generation, hash, source)) {
            let _ = self.bytes.fetch_sub(old.0.px.len() + 64, Ordering::SeqCst);
        }
        let _ = self.bytes.fetch_add(cost, Ordering::SeqCst);
        while self.bytes.load(Ordering::SeqCst) > TRAY_ICON_BUDGET {
            let Some(k) = map.iter().min_by_key(|(_, (_, g, _, _))| *g).map(|(k, _)| k.clone()) else { break };
            if let Some(old) = map.remove(&k) {
                let _ = self.bytes.fetch_sub(old.0.px.len() + 64, Ordering::SeqCst);
            }
        }
        true
    }

    /// 写入静态注册快照或常规图标并在像素哈希变化时返回 true，避免重复触发重绘。
    pub fn insert_if_changed(&self, key: &str, px: IconPixels, generation: u64) -> bool {
        self.insert_with_source(key, px, generation, IconSource::Registry)
    }

    /// 写入实时托盘抓图图标；可覆盖注册表静态快照，像素变化时返回 true。
    pub fn insert_live_if_changed(&self, key: &str, px: IconPixels, generation: u64) -> bool {
        self.insert_with_source(key, px, generation, IconSource::Live)
    }

    /// 判断指定图标键是否已经拥有实时抓图版本（未停留在注册表静态快照）。
    pub fn is_live(&self, key: &str) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(key)
            .is_some_and(|(_, _, _, source)| *source == IconSource::Live)
    }

    pub fn insert(&self, key: &str, px: IconPixels, generation: u64) {
        let _ = self.insert_if_changed(key, px, generation);
    }

    pub fn get(&self, key: &str) -> Option<IconPixels> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).get(key).map(|(p, _, _, _)| p.clone())
    }

    pub fn displayed_icon(&self, key: &str) -> Option<IconPixels> {
        let now = Instant::now();
        match self.flashes.lock().unwrap_or_else(|error| error.into_inner()).get(key) {
            Some(FlashDisplay::Sampled(frame)) => return Some(frame.pixels.clone()),
            Some(FlashDisplay::Replay(pattern)) if pattern.active(now) => {
                return Some(pattern.frame_at(now).pixels.clone());
            }
            _ => {}
        }
        self.get(key)
    }

    /// 用原生抓图接替上一轮的推算帧，同一画面只发布一次。
    fn show_sampled_flash_frame(&self, key: &str, frame: &FlashFrame) -> bool {
        let mut flashes = self.flashes.lock().unwrap_or_else(|error| error.into_inner());
        if matches!(flashes.get(key), Some(FlashDisplay::Sampled(current)) if current.hash == frame.hash) {
            return false;
        }
        flashes.insert(key.to_string(), FlashDisplay::Sampled(frame.clone()));
        true
    }

    /// 采样结束后恢复静态缓存或继续已确认的节奏。清理最后一个闪烁时也立即重绘。
    fn finish_flash_sample(&self, key: &str, replay: Option<FlashPattern>) -> bool {
        let mut flashes = self.flashes.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(pattern) = replay {
            flashes.insert(key.to_string(), FlashDisplay::Replay(pattern));
            return false;
        }
        let removed = flashes.remove(key);
        drop(flashes);
        match removed {
            Some(FlashDisplay::Sampled(frame)) => self.inner.lock().unwrap_or_else(|error| error.into_inner())
                .get(key).is_none_or(|(_, _, hash, _)| *hash != frame.hash),
            Some(FlashDisplay::Replay(_)) => true,
            None => false,
        }
    }

    /// 返回是否还有待重放的动画及是否需要重绘。抓图期间由工作线程推送画面。
    pub fn advance_flash_frames(&self) -> (bool, bool) {
        let now = Instant::now();
        let mut flashes = self.flashes.lock().unwrap_or_else(|error| error.into_inner());
        let mut active = false;
        let mut changed = false;
        flashes.retain(|_, display| {
            let FlashDisplay::Replay(pattern) = display else { return true };
            if !pattern.active(now) {
                changed = true;
                return false;
            }
            active = true;
            let frame = Some(pattern.frame_at(now).hash);
            changed |= pattern.presented != frame;
            pattern.presented = frame;
            true
        });
        (active, changed)
    }

    pub fn len(&self) -> usize {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).len()
    }
}

impl FlashPattern {
    fn active(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.latest.since) < FLASH_REPLAY_LIMIT
    }

    fn frame_at(&self, now: Instant) -> &FlashFrame {
        let phase = now.saturating_duration_since(self.latest.since).as_millis() / self.interval.as_millis().max(1);
        if phase % 2 == 0 { &self.latest } else { &self.alternate }
    }
}

/// 采样应用窗口当前动态 HICON（支持状态变化切换图标的应用，不销毁原窗口图标句柄）。
pub fn capture_window_live_icon(hwnd: HWND) -> Option<IconPixels> {
    unsafe {
        if hwnd.0.is_null() || !IsWindow(hwnd).as_bool() {
            return None;
        }
        let mut hicon = HICON::default();
        for kind in [ICON_BIG, ICON_SMALL2, ICON_SMALL] {
            let mut res = 0usize;
            let ok = SendMessageTimeoutW(
                hwnd,
                WM_GETICON,
                WPARAM(kind as usize),
                LPARAM(0),
                SMTO_ABORTIFHUNG,
                80,
                Some(&mut res),
            );
            if ok.0 != 0 && res != 0 {
                hicon = HICON(res as *mut _);
                break;
            }
        }
        if hicon.is_invalid() || hicon.0.is_null() {
            let cls_big = GetClassLongPtrW(hwnd, GCLP_HICON);
            if cls_big != 0 {
                hicon = HICON(cls_big as *mut _);
            } else {
                let cls_sm = GetClassLongPtrW(hwnd, GCLP_HICONSM);
                if cls_sm != 0 {
                    hicon = HICON(cls_sm as *mut _);
                }
            }
        }
        if hicon.is_invalid() || hicon.0.is_null() {
            return None;
        }
        let Ok(copied) = CopyIcon(hicon) else {
            return None;
        };
        crate::dock::icons::hicon_to_pixels(copied, 32)
    }
}

/// 后台轻量刷新指定运行应用的实时窗口图标；仅像素确实变更时才向主窗口发送重绘通知。
pub fn spawn_live_window_icon_refresh(target: HWND, jobs: Vec<(String, Vec<isize>)>, cache: Arc<TrayIconCache>) {
    if jobs.is_empty() || LIVE_IN_FLIGHT.swap(true, Ordering::SeqCst) {
        return;
    }
    let target_raw = target.0 as isize;
    std::thread::Builder::new()
        .name("live-icons".into())
        .spawn(move || {
            let gen = GENERATION.load(Ordering::SeqCst);
            let mut changed = false;
            for (key, hwnds) in jobs {
                for raw in hwnds {
                    if let Some(px) = capture_window_live_icon(HWND(raw as *mut _)) {
                        changed |= cache.insert_if_changed(&format!("win:{key}"), px, gen);
                        break;
                    }
                }
            }
            LIVE_IN_FLIGHT.store(false, Ordering::SeqCst);
            if changed {
                unsafe {
                    let _ = PostMessageW(HWND(target_raw as *mut _), WM_APP_LIVE_ICON_CHANGED, WPARAM(0), LPARAM(0));
                }
            }
        })
        .ok();
}

/// 过滤掉任务栏隐藏/动画期间误采到的空白边框细线或纯水平灰条，避免覆盖注册表中的真实图标。
fn looks_like_real_icon(cropped: &IconPixels) -> bool {
    let (w, h) = (cropped.w as usize, cropped.h as usize);
    // 过扁的横条（如 20×3 任务栏顶边灰线）或过细的碎片不可能是正常托盘图标
    if w < 6 || h < 6 || w > h * 2 || h > w * 3 {
        return false;
    }
    let data = cropped.px.as_slice();
    if data.len() < w * h * 4 {
        return false;
    }
    // 统计横向相邻像素颜色差异：纯水平渐变条纹/任务栏顶边每行像素几乎全同，无横向图案变化
    let mut pairs = 0usize;
    let mut diff_pairs = 0usize;
    for y in 0..h {
        let row = y * w * 4;
        for x in 1..w {
            let l = row + (x - 1) * 4;
            let r = row + x * 4;
            if data[l + 3] > 32 || data[r + 3] > 32 {
                pairs += 1;
                let d = data[l].abs_diff(data[r]) as u16
                    + data[l + 1].abs_diff(data[r + 1]) as u16
                    + data[l + 2].abs_diff(data[r + 2]) as u16
                    + data[l + 3].abs_diff(data[r + 3]) as u16;
                if d >= 24 {
                    diff_pairs += 1;
                }
            }
        }
    }
    pairs > 0 && diff_pairs * 100 >= pairs * 5
}

fn crop_opaque(px: &IconPixels) -> Option<IconPixels> {
    let (w, h) = (px.w as usize, px.h as usize);
    let data = px.px.as_slice();
    let (mut x0, mut y0, mut x1, mut y1) = (w, h, 0usize, 0usize);
    let mut any = false;
    for y in 0..h {
        for x in 0..w {
            if data[(y * w + x) * 4 + 3] > 40 {
                any = true;
                x0 = x0.min(x);
                y0 = y0.min(y);
                x1 = x1.max(x);
                y1 = y1.max(y);
            }
        }
    }
    if !any {
        return None;
    }
    let (cw, ch) = (x1 - x0 + 1, y1 - y0 + 1);
    let mut out = vec![0u8; cw * ch * 4];
    for y in 0..ch {
        for x in 0..cw {
            let si = ((y0 + y) * w + (x0 + x)) * 4;
            let di = (y * cw + x) * 4;
            out[di..di + 4].copy_from_slice(&data[si..si + 4]);
        }
    }
    Some(IconPixels {
        w: cw as u32,
        h: ch as u32,
        px: Arc::new(out),
    })
}

/// 双线性缩放为正方形（居中、保持比例）。
fn normalize_square(px: &IconPixels, size: u32) -> Option<IconPixels> {
    let (w, h) = (px.w as usize, px.h as usize);
    if w == 0 || h == 0 {
        return None;
    }
    let k = (size as f32 / w as f32).min(size as f32 / h as f32);
    let dw = ((w as f32 * k).round() as usize).max(1);
    let dh = ((h as f32 * k).round() as usize).max(1);
    let dx = ((size as usize - dw) / 2) as i32;
    let dy = ((size as usize - dh) / 2) as i32;
    let src = px.px.as_slice();
    let mut out = vec![0u8; (size * size * 4) as usize];
    for y in 0..size as usize {
        for x in 0..size as usize {
            let sx = x as i32 - dx;
            let sy = y as i32 - dy;
            if sx < 0 || sy < 0 || sx >= dw as i32 || sy >= dh as i32 {
                continue;
            }
            let fx = (sx as f32 + 0.5) * w as f32 / dw as f32 - 0.5;
            let fy = (sy as f32 + 0.5) * h as f32 / dh as f32 - 0.5;
            let x0 = (fx.floor() as i32).clamp(0, w as i32 - 1);
            let y0 = (fy.floor() as i32).clamp(0, h as i32 - 1);
            let x1 = (x0 + 1).min(w as i32 - 1);
            let y1 = (y0 + 1).min(h as i32 - 1);
            let tx = (fx - x0 as f32).clamp(0.0, 1.0);
            let ty = (fy - y0 as f32).clamp(0.0, 1.0);
            let i00 = ((y0 as usize) * w + x0 as usize) * 4;
            let i10 = ((y0 as usize) * w + x1 as usize) * 4;
            let i01 = ((y1 as usize) * w + x0 as usize) * 4;
            let i11 = ((y1 as usize) * w + x1 as usize) * 4;
            let oi = (y * size as usize + x) * 4;
            for c in 0..4 {
                let v = src[i00 + c] as f32 * (1.0 - tx) * (1.0 - ty)
                    + src[i10 + c] as f32 * tx * (1.0 - ty)
                    + src[i01 + c] as f32 * (1.0 - tx) * ty
                    + src[i11 + c] as f32 * tx * ty;
                out[oi + c] = v.round().clamp(0.0, 255.0) as u8;
            }
            // 保证预乘不变量
            let a = out[oi + 3] as u32;
            for c in 0..3 {
                if out[oi + c] as u32 > a {
                    out[oi + c] = a as u8;
                }
            }
        }
    }
    Some(IconPixels {
        w: size,
        h: size,
        px: Arc::new(out),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::monitor::{RuntimeApp, WinInfo};

    fn tray_item(tooltip: &str, overflow: bool) -> TrayItem {
        let key = tray_key(tooltip, 0);
        TrayItem {
            key: key.clone(),
            name: tooltip.into(),
            native_tip: Some(tooltip.into()),
            uia_key: Some(key),
            registration: None,
            legacy_keys: Vec::new(),
            overflow,
            app_exe: None,
            owner_pid: None,
            app_hwnds: Vec::new(),
        }
    }

    /// 构造带独立原生标识的系统托盘按钮。
    fn registered_tray_item(exe: &str, id: u64) -> TrayItem {
        let key = format!("tray:{id}");
        TrayItem {
            key: key.clone(),
            uia_key: Some(key),
            registration: Some(id),
            app_exe: Some(exe.into()),
            legacy_keys: vec![format!("app:{}", canonical_exe_lower(exe))],
            ..tray_item("微信", true)
        }
    }

    fn flash_pixels(value: u8) -> IconPixels {
        IconPixels { w: 1, h: 1, px: Arc::new(vec![value; 4]) }
    }

    #[test]
    fn flash_needs_a_repeated_native_frame() {
        let start = Instant::now();
        let mut sample = FlashSample::default();
        assert!(sample.observe(flash_pixels(1), false, start).is_some());
        assert!(sample.observe(flash_pixels(2), false, start + Duration::from_millis(150)).is_some());
        assert!(sample.observe(flash_pixels(2), false, start + Duration::from_millis(300)).is_none());
        assert!(sample.replay(start + Duration::from_millis(300)).is_none());
        assert!(sample.observe(flash_pixels(1), false, start + Duration::from_millis(600)).is_some());
        let pattern = sample.replay(start + Duration::from_millis(600)).unwrap();
        assert_eq!(pattern.latest.pixels.px[0], 1);
        assert_eq!(pattern.alternate.pixels.px[0], 2);
        assert_eq!(pattern.interval, Duration::from_millis(450));
        // 同一画面持续超过一个预计的切换间隔时，采样结束便不再重放。
        let stopped = start + Duration::from_millis(1200);
        assert!(sample.observe(flash_pixels(1), false, stopped).is_none());
        assert!(sample.replay(stopped).is_none());
    }

    #[test]
    fn native_frame_replaces_replay_and_restores_the_current_static_icon() {
        let cache = TrayIconCache::default();
        let key = "tray:fixture";
        let start = Instant::now();
        let mut sample = FlashSample::default();
        let _ = sample.observe(flash_pixels(1), false, start - Duration::from_millis(900));
        let _ = sample.observe(flash_pixels(0), true, start - Duration::from_millis(450));
        let _ = sample.observe(flash_pixels(1), false, start);
        cache.insert_live_if_changed(key, flash_pixels(1), 1);
        cache.finish_flash_sample(key, sample.pattern);
        assert!(cache.advance_flash_frames().0);

        let mut next = FlashSample::default();
        assert!(next.observe(flash_pixels(0), true, start).is_none());
        let frame = next.observe(flash_pixels(2), false, start + FLASH_SAMPLE_STEP).unwrap();
        assert!(cache.show_sampled_flash_frame(key, frame));
        assert!(!cache.show_sampled_flash_frame(key, frame));
        assert_eq!(cache.displayed_icon(key).unwrap().px[0], 2);
        assert!(!cache.advance_flash_frames().0);

        cache.insert_live_if_changed(key, next.last_visible.unwrap(), 2);
        assert!(!cache.finish_flash_sample(key, None));
        assert_eq!(cache.displayed_icon(key).unwrap().px[0], 2);
    }

    #[test]
    fn tooltip_status_preserves_the_running_apps_pinned_key() {
        let apps = [RuntimeApp {
            key: "example.exe".into(),
            label: "宝可梦加速器".into(),
            exe: "Example.exe".into(),
            windows: Vec::new(),
        }];
        for tooltip in ["me 宝可梦加速器", "宝可梦加速器 - 已连接", "在线 - 宝可梦加速器"] {
            let tray = tray_item(tooltip, true);
            let results = build_shelf_items(&apps, std::slice::from_ref(&tray));
            assert_eq!(results.len(), 1);
            assert_eq!(results[0].key, "app:example.exe");
            assert_eq!(results[0].uia_key, tray.uia_key);
            assert!(results[0].overflow);
        }
        assert!(name_match("宝可梦加速器助手", "宝可梦加速器").is_none());
    }

    #[test]
    fn merged_window_keeps_the_complete_native_tooltip() {
        let apps = [RuntimeApp {
            key: "magpie.exe".into(), label: "magpie".into(), exe: "magpie.exe".into(), windows: Vec::new(),
        }];
        let items = build_shelf_items(&apps, &[tray_item(" magpie\n今天：还没有请求", true)]);
        assert_eq!(items[0].name, "magpie");
        assert_eq!(items[0].hint(), " magpie\n今天：还没有请求");
    }

    #[test]
    fn scanning_a_visible_tray_retains_the_closed_overflow() {
        let overflow = tray_item("后台应用", true);
        let mut items = vec![tray_item("已退出应用", false), overflow.clone()];
        let mut generation = 1;
        let updated = TraySnapshot { main: Some(Vec::new()), generation: 2, ..Default::default() };
        assert!(updated.apply(&mut items, &mut generation));
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].key, overflow.key);
        let stale = TraySnapshot { overflow: Some(Vec::new()), generation: 1, ..Default::default() };
        assert!(!stale.apply(&mut items, &mut generation));
        assert_eq!(items.len(), 1);
    }

    #[test]
    fn registered_icon_follows_its_process_when_the_tooltip_matches_another_app() {
        let apps = ["first", "second"].map(|app| RuntimeApp {
            key: format!(r"c:\{app}.exe"),
            label: app.into(),
            exe: format!(r"C:\{app}.exe"),
            windows: Vec::new(),
        });
        let raw = TrayItem { native_tip: Some("second".into()), ..registered_tray_item(r"C:\first.exe", 42) };
        let shelf = build_shelf_items(&apps, &[raw]);
        assert_eq!(shelf.len(), 2);
        assert_eq!(shelf.iter().find(|item| item.key == "tray:42").unwrap().registration, Some(42));
        assert_eq!(shelf.iter().find(|item| item.key == r"app:c:\second.exe").unwrap().registration, None);
    }

    #[test]
    fn registered_pin_keeps_its_dragged_position_when_window_closes_and_reopens() {
        let exe = r"C:\Software\Weixin\Weixin.exe";
        let app_key = r"app:c:\software\weixin\weixin.exe";
        let app = RuntimeApp {
            key: exe.to_lowercase(),
            label: "微信".into(),
            exe: exe.into(),
            windows: vec![WinInfo {
                hwnd: HWND(1 as *mut _),
                pid: 1,
                title: "微信".into(),
                exe: exe.to_lowercase(),
                exe_raw: exe.into(),
                display_name: "微信".into(),
                minimized: false,
            }],
        };
        let tray = TrayItem { owner_pid: Some(1), ..registered_tray_item(exe, 42) };
        let neighbor = tray_item("其他托盘图标", false);
        let raw = [tray.clone(), neighbor.clone()];
        let legacy = [app_key.into(), neighbor.key.clone(), tray.key.clone()];
        let legacy_window_key = format!(r"app:\\?\{}", exe.to_lowercase());
        let expected = [tray.key.clone(), neighbor.key];
        let mut pins = legacy.to_vec();

        // 用两种旧版键分别模拟首位，确保回到窗口态后仍是同一个可点击入口。
        for running in [std::slice::from_ref(&app), &[], std::slice::from_ref(&app)] {
            let shelf = build_shelf_items(running, &raw);
            assert_eq!(shelf.len(), 2);
            let icon = shelf.iter().find(|item| item.key == tray.key).unwrap();
            assert_eq!(icon.registration, Some(42));
            assert_eq!(icon.uia_key, tray.uia_key);
            assert_eq!(icon.app_hwnds.is_empty(), running.is_empty());
            assert_eq!(resolve_pinned_keys(&legacy, &shelf), expected);
            assert_eq!(resolve_pinned_keys(&[legacy_window_key.clone(), expected[1].clone()], &shelf), expected);
            assert_eq!(resolve_pinned_keys(&[tray.key.clone(), expected[1].clone()], &shelf), expected);
            pins = resolve_pinned_keys(&pins, &shelf);
            assert_eq!(pins, expected);
        }
    }

    #[test]
    fn same_process_tray_icons_keep_separate_slots_when_scan_order_changes() {
        let exe = r"C:\Software\Weixin\Weixin.exe";
        let primary = registered_tray_item(exe, 42);
        let secondary = registered_tray_item(exe, 99);
        let legacy = [secondary.key.clone(), primary.key.clone()];
        let expected = [secondary.key.clone(), primary.key.clone()];

        // 同一进程的多个注册项仍有各自的固定位置，扫描顺序不决定应用入口。
        for raw in [[primary.clone(), secondary.clone()], [secondary.clone(), primary.clone()]] {
            let shelf = build_shelf_items(&[], &raw);
            assert_eq!(shelf.len(), 2);
            assert_eq!(resolve_pinned_keys(&legacy, &shelf), expected);
            assert_eq!(shelf.iter().find(|item| item.key == expected[1]).unwrap().registration, Some(42));
        }
    }

    #[test]
    fn multi_instance_pins_and_dock_selection_follow_their_registration() {
        let exe = r"c:\apps\example.exe";
        let original = TrayItem { owner_pid: Some(10), ..registered_tray_item(exe, 99) };
        let second = TrayItem { owner_pid: Some(20), legacy_keys: Vec::new(), ..registered_tray_item(exe, 42) };
        let mut app = RuntimeApp { key: exe.into(), exe: exe.into(), label: "Example".into(), windows: vec![] };
        for (pid, handle) in [(20, 2), (10, 1)] {
            app.windows.push(WinInfo {
                hwnd: HWND(handle as *mut _), pid, exe: exe.into(), exe_raw: exe.into(),
                title: "Example".into(), display_name: "Example".into(), minimized: false,
            });
        }
        let apps = std::slice::from_ref(&app);
        let first_shelf = build_shelf_items(apps, std::slice::from_ref(&original));
        let mut pins = resolve_pinned_keys(&[format!("app:{exe}")], &first_shelf);
        pins.push(second.key.clone());
        assert_eq!(pins, ["tray:99", "tray:42"]);
        let raw = [second.clone(), original.clone()];
        let shelf = build_shelf_items(apps, &raw);
        assert_eq!(resolve_pinned_keys(&[format!("app:{exe}")], &shelf), [original.key.clone()]);
        assert_eq!(resolve_pinned_keys(&pins, &shelf), pins);
        assert_eq!(shelf[0].app_hwnds, [2]);
        assert_eq!(shelf[1].app_hwnds, [1]);
        assert_eq!(select_registered_item(&shelf, exe, Some(10)).unwrap().key, original.key);

        // 最小化仍是可切换窗口，关窗到后台和退出则各自保留固定键的归属。
        app.windows[1].minimized = true;
        let shelf = build_shelf_items(std::slice::from_ref(&app), &raw);
        assert_eq!(shelf[1].app_hwnds, [1]);
        app.windows.remove(1);
        let shelf = build_shelf_items(std::slice::from_ref(&app), &raw);
        assert!(shelf[1].app_hwnds.is_empty());
        assert_eq!(resolve_pinned_keys(&pins, &shelf), pins);
        let shelf = build_shelf_items(std::slice::from_ref(&app), std::slice::from_ref(&second));
        assert_eq!(shelf.len(), 1);
        assert_eq!(resolve_pinned_keys(&pins, &shelf), pins);

        // 只有路径的 GUID 图标继续使用自己的原生入口。
        let guid = TrayItem { owner_pid: None, ..second };
        let shelf = build_shelf_items(&[app], &[guid, original]);
        assert!(shelf.iter().all(|item| item.app_hwnds.is_empty()));
        assert_eq!(resolve_pinned_keys(&pins, &shelf), pins);
        assert!(select_registered_item(&shelf, r"c:\apps\other.exe", Some(10)).is_none());
    }

    #[test]
    fn main_slots_remain_distinct_when_the_taskbar_is_already_visible() {
        let saved = RECT { left: 100, top: 1000, right: 164, bottom: 1096 };
        let shifted = RECT { left: 101, top: 904, right: 165, bottom: 1000 };
        let neighbor = RECT { left: 164, right: 228, ..saved };
        assert!(same_slot(saved, shifted, true));
        assert!(!same_slot(saved, neighbor, true));
    }

    #[test]
    fn overflow_order_requires_matching_counts_and_independent_name_anchors() {
        assert!(verified_overflow_order(&[Some(0), None, Some(2)], 3));
        assert!(!verified_overflow_order(&[Some(0), None, Some(2)], 4));
        assert!(!verified_overflow_order(&[Some(2), None, Some(0)], 3));
        assert!(!verified_overflow_order(&[Some(0), None, None], 3));
    }

    #[test]
    fn rejects_taskbar_border_stripes_and_accepts_real_tray_icons() {
        // 1. 扁平 20x3 任务栏顶边细条必须过滤
        let thin_bar = IconPixels {
            w: 20,
            h: 3,
            px: Arc::new(vec![220u8; 20 * 3 * 4]),
        };
        assert!(!looks_like_real_icon(&thin_bar));

        // 2. 20x16 三段水平灰白渐变条带（无横向图案变化）必须过滤
        let mut bands = vec![0u8; 20 * 16 * 4];
        for y in 0..16 {
            let v = if y < 6 { 238 } else if y < 11 { 225 } else { 175 };
            for x in 0..20 {
                let i = (y * 20 + x) * 4;
                bands[i..i + 4].copy_from_slice(&[v, v, v, 255]);
            }
        }
        assert!(!looks_like_real_icon(&IconPixels { w: 20, h: 16, px: Arc::new(bands) }));

        // 3. 20x7 横条仅左上角带 2px 残留噪点也必须过滤
        let mut bar_with_tip = vec![0u8; 20 * 7 * 4];
        for y in 4..7 {
            for x in 0..20 {
                let i = (y * 20 + x) * 4;
                bar_with_tip[i..i + 4].copy_from_slice(&[230, 230, 230, 255]);
            }
        }
        for y in 0..2 {
            for x in 1..3 {
                let i = (y * 20 + x) * 4;
                bar_with_tip[i..i + 4].copy_from_slice(&[180, 180, 180, 255]);
            }
        }
        assert!(!looks_like_real_icon(&IconPixels { w: 20, h: 7, px: Arc::new(bar_with_tip) }));

        // 4. 正常 16x16 圆形彩色图标必须通过
        let mut circle = vec![0u8; 16 * 16 * 4];
        for y in 0..16 {
            for x in 0..16 {
                let dx = x as f32 - 7.5;
                let dy = y as f32 - 7.5;
                if (dx * dx + dy * dy).sqrt() <= 6.0 {
                    let i = (y * 16 + x) * 4;
                    circle[i..i + 4].copy_from_slice(&[240, 140, 40, 255]);
                }
            }
        }
        assert!(looks_like_real_icon(&IconPixels { w: 16, h: 16, px: Arc::new(circle) }));
    }

    #[test]
    fn overflow_binding_handles_dynamic_tooltips_rects_gaps_and_learned_tips() {
        use super::super::tray_registry::Registration;
        let mk_reg = |id: u64, names: &[&str], order: Option<usize>| Registration {
            id,
            settings_id: id,
            exe: format!(r"C:\app{id}.exe"),
            names: names.iter().map(|s| (*s).to_string()).collect(),
            initial_tip: names.first().map(|s| (*s).to_string()),
            pids: vec![id as u32],
            owner_pid: Some(id as u32),
            rect: RECT::default(),
            overflow: true,
            order,
            pixels: None,
            snapshot_hash: None,
            identity: (0, 0, windows::core::GUID::zeroed()),
        };

        let r0 = mk_reg(10, &["PixPin"], Some(0));
        let r1 = mk_reg(20, &["百度网盘", "BaiduNetdiskUnite"], Some(1));
        let r2 = mk_reg(30, &["蓝牙设备", "Bluetooth Devices"], Some(2));
        let regs = [&r0, &r1, &r2];

        // 1. 即使 UIA 顺序与 UIOrderList 不一致，全球唯一残差消元仍能将“同步成功”准确绑定到百度网盘
        let names = ["蓝牙设备", "同步成功", "PixPin"];
        let rects = [
            RECT { left: 0, top: 0, right: 24, bottom: 24 },
            RECT { left: 24, top: 0, right: 48, bottom: 24 },
            RECT { left: 48, top: 0, right: 72, bottom: 24 },
        ];
        let matched = match_overflow_indices(&names, &rects, &regs, &HashMap::new(), &HashMap::new());
        assert_eq!(matched, vec![Some(2), Some(1), Some(0)]);

        // 2. 多个同时改名的动态提示可通过实时槽位坐标或历史已学提示准确识别
        let r3 = mk_reg(40, &["Steam"], Some(3));
        let regs4 = [&r0, &r1, &r2, &r3];
        let names4 = ["PixPin", "同步成功", "蓝牙设备", "正在下载 50%"];
        let rects4 = [
            RECT { left: 0, top: 0, right: 24, bottom: 24 },
            RECT { left: 24, top: 0, right: 48, bottom: 24 },
            RECT { left: 48, top: 0, right: 72, bottom: 24 },
            RECT { left: 72, top: 0, right: 96, bottom: 24 },
        ];
        let mut live_rects = HashMap::new();
        live_rects.insert(20, RECT { left: 25, top: 1, right: 49, bottom: 25 });
        let matched_rect = match_overflow_indices(&names4, &rects4, &regs4, &live_rects, &HashMap::new());
        assert_eq!(matched_rect, vec![Some(0), Some(1), Some(2), Some(3)]);

        let mut learned = HashMap::new();
        learned.insert(20, "同步成功".to_string());
        let matched_learned = match_overflow_indices(&names4, &rects4, &regs4, &HashMap::new(), &learned);
        assert_eq!(matched_learned, vec![Some(0), Some(1), Some(2), Some(3)]);
    }

    #[test]
    fn snapshot_apply_drops_superseded_unbound_overflow_phantom() {
        let mut items = vec![TrayItem {
            key: tray_key("同步成功", 0),
            name: "同步成功".into(),
            native_tip: Some("同步成功".into()),
            uia_key: Some(tray_key("同步成功", 0)),
            registration: None,
            legacy_keys: Vec::new(),
            overflow: true,
            app_exe: None,
            owner_pid: None,
            app_hwnds: Vec::new(),
        }];
        let mut gen = 1;
        let bound = TrayItem {
            key: "tray:2488322188126398822".into(),
            name: "百度网盘".into(),
            native_tip: Some("同步成功".into()),
            uia_key: Some("tray:2488322188126398822".into()),
            registration: Some(2488322188126398822),
            legacy_keys: vec![tray_key("同步成功", 0)],
            overflow: true,
            app_exe: Some(r"C:\BaiduNetdiskUnite.exe".into()),
            owner_pid: Some(42),
            app_hwnds: Vec::new(),
        };
        let snap = TraySnapshot {
            main: Some(Vec::new()),
            overflow: None,
            registered: Some(vec![bound.clone()]),
            generation: 2,
            icons_changed: false,
        };
        assert!(snap.apply(&mut items, &mut gen));
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].key, bound.key);
    }

    #[test]
    fn live_tray_icon_replaces_stale_registry_snapshot_and_resists_registry_downgrade() {
        let cache = TrayIconCache::default();
        let gray_px = IconPixels { w: 2, h: 2, px: Arc::new(vec![128u8; 16]) };
        let color_px = IconPixels { w: 2, h: 2, px: Arc::new(vec![20, 140, 240, 255].repeat(4)) };
        let key = "tray:4445105723402391754";

        let mut active = HashSet::new();
        active.insert(4445105723402391754);
        cache.sync_active_ids(&active);

        // 1. 先载入注册表陈旧灰色快照
        assert!(cache.insert_if_changed(key, gray_px.clone(), 1));
        assert!(!cache.is_live(key));

        // 2. 实时溢出区采集到亮色图标后应覆盖陈旧快照，并升级为 Live
        assert!(cache.insert_live_if_changed(key, color_px.clone(), 2));
        assert!(cache.is_live(key));
        assert_eq!(cache.get(key).unwrap().px.as_slice(), color_px.px.as_slice());

        // 3. 后续注册表再次写入旧快照时不得覆写已采到的 Live 图标
        assert!(!cache.insert_if_changed(key, gray_px.clone(), 3));
        assert!(cache.is_live(key));
        assert_eq!(cache.get(key).unwrap().px.as_slice(), color_px.px.as_slice());

        // 4. 若实时抓图恰好与注册表一致，也应静默升级为 Live 且不触发无意义重绘
        let key2 = "tray:3066566196879058422";
        assert!(cache.insert_if_changed(key2, gray_px.clone(), 3));
        assert!(!cache.is_live(key2));
        assert!(!cache.insert_live_if_changed(key2, gray_px.clone(), 4));
        assert!(cache.is_live(key2));

        // 5. 应用退出后再重启（注册 ID 曾从活跃列表消失），应允许重新拉取注册快照并等待新 Live 同步
        cache.sync_active_ids(&HashSet::new());
        assert!(!cache.is_live(key));
        assert!(cache.insert_if_changed(key, gray_px.clone(), 5));
        assert_eq!(cache.get(key).unwrap().px.as_slice(), gray_px.px.as_slice());
    }
}
