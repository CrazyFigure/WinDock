//! 事件源线程：UIA 属性变更订阅 + 进程外 WinEvent 钩子。
//!
//! 实测结论（Win11 22H2+）：
//! * 托盘图标位图变化不产生任何 WinEvent，也不产生 UIA 结构变更；
//! * 但应用每次调用 `Shell_NotifyIcon(NIM_MODIFY)` 都会让 Explorer 在对应
//!   `NotifyItemIcon` 元素上抛出 UIA `Name` 属性变更事件，图标空闲时零事件；
//! * 因此 `Name` 属性变更事件就是"该图标刚被更新"的事件驱动信号。
//!
//! 回调内只做过滤与 `PostMessageW`，不抓图、不访问主线程状态。

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use windows::core::{implement, Interface};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomation2, IUIAutomationElement,
    IUIAutomationPropertyChangedEventHandler, IUIAutomationPropertyChangedEventHandler_Impl,
    TreeScope_Subtree, UIA_ControlTypePropertyId, UIA_HelpTextPropertyId, UIA_ItemStatusPropertyId,
    UIA_NamePropertyId, UIA_PROPERTY_ID, SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetAncestor, GetWindowRect,
    GetWindowThreadProcessId, IsWindowVisible, PeekMessageW, PostMessageW, RegisterClassExW,
    EVENT_OBJECT_DESTROY, EVENT_OBJECT_SHOW, EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_MINIMIZESTART,
    GA_ROOT, HWND_MESSAGE, MSG, PM_REMOVE, WM_APP, WNDCLASSEXW, WS_EX_TOOLWINDOW, WS_POPUP,
    WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS,
};

use crate::win32::{hinstance, wide_static};

/// 投递给主窗口的原始事件。
pub const WM_APP_ATTENTION_EVENT: u32 = WM_APP + 66;
/// watcher 线程控制窗口的消息（重订阅 / 停止）。
const WM_APP_ATTENTION_CONTROL: u32 = WM_APP + 67;
const CONTROL_RESUBSCRIBE: usize = 1;
const CONTROL_STOP: usize = 2;

const CLASS_WATCH: &str = "WinDockAttentionWatch";
/// 托盘按钮的 UIA 自动化 ID，与 `tray_mirror::enumerate_surface` 保持一致。
const NOTIFY_ITEM_ID: &str = "NotifyItemIcon";
/// 重订阅最小间隔，避免 Explorer 连续重建时反复重建订阅。
const RESUBSCRIBE_INTERVAL: Duration = Duration::from_millis(500);

/// 需要关注的已固定托盘项（由托盘刷新线程发布）。
#[derive(Clone, Debug)]
pub struct Target {
    /// 注册表标题（`Registration::title()`）。
    pub name: String,
    /// 实时 UIA 提示文字，可能与注册表标题不同，也可能为空。
    pub live_tip: Option<String>,
    /// 元素实例身份（`IUIAutomationElement::GetRuntimeId`），实例级唯一。
    pub runtime_id: Vec<i32>,
}

/// watcher 线程投递给主线程的事件。
#[derive(Clone, Debug)]
pub enum RawEvent {
    /// 某个已固定托盘图标的原生按钮刚被应用触碰。
    ///
    /// 事件**不定位实例**：同名多开实例无法靠名称/矩形可靠区分，定位正是串台的源头。
    /// `value_changed` 为 false 表示 Explorer 重绘导致的同值重抛，只用于刷新像素。
    TrayIconUpdated { value_changed: bool },
    /// 某个窗口进入前台（任意激活路径：Alt+Tab / 任务栏 / 开始菜单 / Win+Tab / Dock / 托盘 / 通知点击）。
    Foreground { hwnd: isize, pid: u32 },
    /// 某个应用窗口变为可见（被还原、重新显示）。上层窗口最小化或关闭后，
    /// 下层应用会"露出来"但不一定拿到焦点，因此必须单独捕获。
    Revealed { hwnd: isize, pid: u32 },
    /// 窗口栈发生变化（上层窗口最小化或销毁），需要重新确认当前最上层的可见应用。
    StackChanged,
}

static MAIN_HWND: AtomicIsize = AtomicIsize::new(0);
static CONTROL_HWND: AtomicIsize = AtomicIsize::new(0);
static RUNNING: AtomicBool = AtomicBool::new(false);
static STOP: AtomicBool = AtomicBool::new(false);
static RESUBSCRIBE: AtomicBool = AtomicBool::new(false);
static TARGETS: Mutex<Vec<Target>> = Mutex::new(Vec::new());
static WATCHED_NAMES: std::sync::LazyLock<Mutex<HashSet<String>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashSet::new()));
/// (元素身份, 属性 ID) → 上一次观测到的值，用于过滤"值未变化"的重抛事件。
static LAST_VALUES: std::sync::LazyLock<Mutex<HashMap<(Vec<i32>, i32), String>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));
/// 值缓存容量上限：超出后整体清空，避免长时间运行无限增长。
const VALUE_CACHE_LIMIT: usize = 512;

/// 发布当前需要关注的已固定托盘项（托盘刷新线程调用）。
pub fn update_targets(targets: Vec<Target>) {
    // 同时登记完整名、实时提示与基础名：回调里的实时提示文字可能带未读数等状态后缀。
    let mut names: HashSet<String> = HashSet::new();
    for target in &targets {
        for text in [Some(target.name.as_str()), target.live_tip.as_deref()].into_iter().flatten() {
            names.insert(text.to_string());
            names.insert(crate::topbar::tray_mirror::stable_tray_base_name(text).to_string());
        }
    }
    // 只保留仍在目标集合中的元素身份，避免缓存随图标增删无限增长。
    let ids: HashSet<Vec<i32>> =
        targets.iter().map(|target| target.runtime_id.clone()).filter(|id| !id.is_empty()).collect();
    if !ids.is_empty() {
        LAST_VALUES
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(id, _), _| ids.contains(id));
    }
    *TARGETS.lock().unwrap_or_else(|e| e.into_inner()) = targets;
    *WATCHED_NAMES.lock().unwrap_or_else(|e| e.into_inner()) = names;
}

/// 清空值缓存（Explorer 重建后旧元素身份全部失效）。
pub fn clear_value_cache() {
    LAST_VALUES.lock().unwrap_or_else(|e| e.into_inner()).clear();
}

/// 记录属性当前值；值确实发生变化时返回 true。
/// 元素身份无法识别时不做过滤，避免漏报真实更新。
fn note_value(runtime_id: &[i32], property: i32, value: &str) -> bool {
    if runtime_id.is_empty() {
        return true;
    }
    let mut cache = LAST_VALUES.lock().unwrap_or_else(|e| e.into_inner());
    if cache.len() >= VALUE_CACHE_LIMIT {
        cache.clear();
    }
    let key = (runtime_id.to_vec(), property);
    if cache.get(&key).is_some_and(|previous| previous == value) {
        return false;
    }
    cache.insert(key, value.to_string());
    true
}

/// 限流记录"值未变化、仅用于刷新像素"的事件，避免高频重绘刷屏日志。
fn note_repaint_only() {
    static LAST: std::sync::Mutex<Option<Instant>> = std::sync::Mutex::new(None);
    let now = Instant::now();
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if last.is_some_and(|at| now.saturating_duration_since(at) < Duration::from_secs(60)) {
        return;
    }
    *last = Some(now);
    crate::log::log("attention: 收到值未变化的托盘属性事件，仅用于刷新图标像素");
}

fn post(event: RawEvent) {
    let target = MAIN_HWND.load(Ordering::SeqCst);
    if target == 0 {
        return;
    }
    let ptr = Box::into_raw(Box::new(event));
    unsafe {
        if PostMessageW(HWND(target as *mut _), WM_APP_ATTENTION_EVENT, WPARAM(0), LPARAM(ptr as isize)).is_err() {
            drop(Box::from_raw(ptr));
        }
    }
}

#[implement(IUIAutomationPropertyChangedEventHandler)]
struct TrayPropertyWatcher;

/// 读取事件对应属性的当前值。
///
/// 事件回调的 `newvalue` 是无类型 `VARIANT`，这里改用元素上的强类型属性读取，
/// 语义等价（都是"变更后的当前值"）且类型确定，避免误判。
unsafe fn property_value(element: &IUIAutomationElement, propertyid: UIA_PROPERTY_ID) -> String {
    if propertyid == UIA_NamePropertyId {
        element.CurrentName().map(|value| value.to_string()).unwrap_or_default()
    } else if propertyid == UIA_HelpTextPropertyId {
        element.CurrentHelpText().map(|value| value.to_string()).unwrap_or_default()
    } else if propertyid == UIA_ItemStatusPropertyId {
        element.CurrentItemStatus().map(|value| value.to_string()).unwrap_or_default()
    } else {
        element.CurrentControlType().map(|value| value.0.to_string()).unwrap_or_default()
    }
}

impl IUIAutomationPropertyChangedEventHandler_Impl for TrayPropertyWatcher_Impl {
    fn HandlePropertyChangedEvent(
        &self,
        sender: Option<&IUIAutomationElement>,
        propertyid: UIA_PROPERTY_ID,
        _newvalue: &windows::core::VARIANT,
    ) -> windows::core::Result<()> {
        // 只有名称/提示/状态变化才代表应用更新了图标，其余属性与提醒无关。
        if propertyid != UIA_NamePropertyId
            && propertyid != UIA_HelpTextPropertyId
            && propertyid != UIA_ItemStatusPropertyId
            && propertyid != UIA_ControlTypePropertyId
        {
            return Ok(());
        }
        let Some(sender) = sender else { return Ok(()) };
        unsafe {
            let id = sender.CurrentAutomationId().map(|value| value.to_string()).unwrap_or_default();
            if id != NOTIFY_ITEM_ID {
                return Ok(());
            }
            let runtime_id = crate::attention::element_runtime_id(sender);
            let name = sender.CurrentName().map(|value| value.to_string()).unwrap_or_default();
            // 未固定的图标事件量很大：先按元素身份判断，身份未登记才退回名称集合过滤。
            let known_by_id = !runtime_id.is_empty()
                && TARGETS
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .iter()
                    .any(|target| target.runtime_id == runtime_id);
            if !known_by_id {
                let watched = WATCHED_NAMES.lock().unwrap_or_else(|e| e.into_inner());
                if !watched.contains(&name)
                    && !watched.contains(crate::topbar::tray_mirror::stable_tray_base_name(&name))
                {
                    return Ok(());
                }
            }
            // Explorer 重绘通知区时会对多个按钮抛出值未变化的事件。这类事件不能用于起闪，
            // 但图标位图可能已经变了，所以仍要投递以刷新像素。
            let value = property_value(sender, propertyid);
            let value_changed = note_value(&runtime_id, propertyid.0, &value);
            if !value_changed {
                note_repaint_only();
            }
            post(RawEvent::TrayIconUpdated { value_changed });
        }
        Ok(())
    }
}

unsafe extern "system" fn on_foreground(
    _hook: HWINEVENTHOOK,
    _event: u32,
    hwnd: HWND,
    _id_object: i32,
    _id_child: i32,
    _thread: u32,
    _time: u32,
) {
    if hwnd.0.is_null() {
        return;
    }
    let mut pid = 0u32;
    GetWindowThreadProcessId(hwnd, Some(&mut pid));
    if pid != 0 {
        // 带上事件原始窗口句柄：主线程靠它做实例级精确匹配，比事后按 Z 序反查可靠。
        post(RawEvent::Foreground { hwnd: hwnd.0 as isize, pid });
    }
}

/// 窗口显示/最小化/销毁事件：上层窗口消失后下层应用会露出来，但它不一定成为前台。
unsafe extern "system" fn on_window_event(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    id_child: i32,
    _thread: u32,
    _time: u32,
) {
    // 只关心顶层窗口本身，子控件与无窗口对象数量巨大。
    if hwnd.0.is_null() || id_object != 0 || id_child != 0 {
        return;
    }
    if event == EVENT_SYSTEM_MINIMIZESTART || event == EVENT_OBJECT_DESTROY {
        // 上层窗口消失：由主线程重新确认当前最上层的可见应用。
        // 窗口销毁可能连续触发，限流避免主线程反复做 Z 序扫描。
        if note_stack_change() {
            post(RawEvent::StackChanged);
        }
        return;
    }
    if event != EVENT_OBJECT_SHOW {
        return;
    }
    // 必须过滤成"真正可见的普通应用窗口"，否则提示框、菜单、控件会刷爆事件。
    if !IsWindowVisible(hwnd).as_bool() || GetAncestor(hwnd, GA_ROOT) != hwnd {
        return;
    }
    let mut rect = RECT::default();
    if GetWindowRect(hwnd, &mut rect).is_err()
        || rect.right - rect.left < 80
        || rect.bottom - rect.top < 60
    {
        return;
    }
    if !crate::monitor::is_restorable_app_window(hwnd) {
        return;
    }
    let mut pid = 0u32;
    GetWindowThreadProcessId(hwnd, Some(&mut pid));
    if pid == 0 || pid == std::process::id() {
        return;
    }
    // 同一进程短时间内重复显示只投递一次，避免事件风暴。
    if !note_reveal(pid) {
        return;
    }
    post(RawEvent::Revealed { hwnd: hwnd.0 as isize, pid });
}

/// 限流同一进程的"窗口变为可见"事件。
fn note_reveal(pid: u32) -> bool {
    static LAST: std::sync::Mutex<Option<(u32, Instant)>> = std::sync::Mutex::new(None);
    let now = Instant::now();
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if last.is_some_and(|(last_pid, at)| last_pid == pid && now.saturating_duration_since(at) < Duration::from_millis(400)) {
        return false;
    }
    *last = Some((pid, now));
    true
}

/// 限流窗口栈变化事件，避免连续销毁窗口时主线程反复做 Z 序扫描。
fn note_stack_change() -> bool {
    static LAST: std::sync::Mutex<Option<Instant>> = std::sync::Mutex::new(None);
    let now = Instant::now();
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if last.is_some_and(|at| now.saturating_duration_since(at) < Duration::from_millis(250)) {
        return false;
    }
    *last = Some(now);
    true
}

unsafe extern "system" fn watch_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if msg == WM_APP_ATTENTION_CONTROL && wparam.0 == CONTROL_STOP {
        STOP.store(true, Ordering::SeqCst);
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

/// 订阅主任务栏与溢出面板的 UIA 子树。图标可能落在任一区域，必须同时覆盖。
unsafe fn subscribe(uia: &IUIAutomation) -> usize {
    let _ = uia.RemoveAllEventHandlers();
    let mut count = 0;
    for hwnd in crate::topbar::tray_mirror::attention_roots() {
        let Ok(root) = uia.ElementFromHandle(hwnd) else { continue };
        let property_handler: IUIAutomationPropertyChangedEventHandler = TrayPropertyWatcher.into();
        let properties = [
            UIA_NamePropertyId,
            UIA_HelpTextPropertyId,
            UIA_ItemStatusPropertyId,
            UIA_ControlTypePropertyId,
        ];
        if uia
            .AddPropertyChangedEventHandlerNativeArray(&root, TreeScope_Subtree, None, &property_handler, &properties)
            .is_ok()
        {
            count += 1;
        }
    }
    count
}

fn run() {
    // 无论正常退出还是 panic，都必须复位运行标记，否则 start() 会永久拒绝重启线程。
    struct RunGuard;
    impl Drop for RunGuard {
        fn drop(&mut self) {
            CONTROL_HWND.store(0, Ordering::SeqCst);
            RUNNING.store(false, Ordering::SeqCst);
        }
    }
    let _guard = RunGuard;
    unsafe {
        if CoInitializeEx(None, COINIT_MULTITHREADED).is_err() {
            crate::log::log("attention: COM 初始化失败，事件订阅不可用");
            return;
        }
        let hinst = hinstance();
        let class = wide_static(CLASS_WATCH);
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(watch_proc),
            hInstance: hinst,
            lpszClassName: class,
            ..Default::default()
        };
        let _ = RegisterClassExW(&wc);
        let control = CreateWindowExW(
            WS_EX_TOOLWINDOW,
            class,
            wide_static("WinDock attention"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            None,
            hinst,
            None,
        )
        .unwrap_or_default();
        CONTROL_HWND.store(control.0 as isize, Ordering::SeqCst);

        let uia: Option<IUIAutomation> = CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).ok();
        if let Some(client) = uia.as_ref().and_then(|client| client.cast::<IUIAutomation2>().ok()) {
            // Explorer 无响应时限制单次 UIA 请求的等待，避免回调线程被拖死。
            let _ = client.SetConnectionTimeout(1000);
            let _ = client.SetTransactionTimeout(1000);
        }
        let subscribed = uia.as_ref().map(|client| subscribe(client)).unwrap_or(0);
        crate::log::log(&format!("attention: 事件订阅根节点数={subscribed}"));

        let foreground_hook = SetWinEventHook(
            EVENT_SYSTEM_FOREGROUND,
            EVENT_SYSTEM_FOREGROUND,
            None,
            Some(on_foreground),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        );
        if foreground_hook.is_invalid() {
            crate::log::log("attention: EVENT_SYSTEM_FOREGROUND 钩子安装失败");
        }

        // 上层窗口最小化/关闭后，下层应用会露出来但不一定成为前台，必须单独捕获。
        let show_hook = SetWinEventHook(
            EVENT_OBJECT_DESTROY,
            EVENT_OBJECT_SHOW,
            None,
            Some(on_window_event),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        );
        let minimize_hook = SetWinEventHook(
            EVENT_SYSTEM_MINIMIZESTART,
            EVENT_SYSTEM_MINIMIZESTART,
            None,
            Some(on_window_event),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        );
        if show_hook.is_invalid() || minimize_hook.is_invalid() {
            crate::log::log("attention: 窗口显示/最小化钩子安装失败，被看见的窗口可能无法触发刷新");
        }

        let mut msg = MSG::default();
        let mut last_resubscribe = Instant::now();
        while !STOP.load(Ordering::SeqCst) {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                DispatchMessageW(&msg);
            }
            // 请求在节流期内保留标志，等间隔满足后再执行，避免连续重建时丢失重订阅。
            if RESUBSCRIBE.load(Ordering::SeqCst) && last_resubscribe.elapsed() >= RESUBSCRIBE_INTERVAL {
                RESUBSCRIBE.store(false, Ordering::SeqCst);
                last_resubscribe = Instant::now();
                let count = uia.as_ref().map(|client| subscribe(client)).unwrap_or(0);
                crate::log::log(&format!("attention: 重新订阅根节点数={count}"));
            }
            thread::sleep(Duration::from_millis(16));
        }

        if let Some(client) = uia.as_ref() {
            let _ = client.RemoveAllEventHandlers();
        }
        if !foreground_hook.is_invalid() {
            let _ = UnhookWinEvent(foreground_hook);
        }
        if !show_hook.is_invalid() {
            let _ = UnhookWinEvent(show_hook);
        }
        if !minimize_hook.is_invalid() {
            let _ = UnhookWinEvent(minimize_hook);
        }
        if !control.0.is_null() {
            let _ = DestroyWindow(control);
        }
        CoUninitialize();
    }
    crate::log::log("attention: 事件线程已退出");
}

fn post_control(code: usize) {
    let target = CONTROL_HWND.load(Ordering::SeqCst);
    if target == 0 {
        return;
    }
    unsafe {
        let _ = PostMessageW(HWND(target as *mut _), WM_APP_ATTENTION_CONTROL, WPARAM(code), LPARAM(0));
    }
}

/// 启动事件源线程（主窗口创建后调用一次）。
pub fn start(main: HWND) {
    MAIN_HWND.store(main.0 as isize, Ordering::SeqCst);
    STOP.store(false, Ordering::SeqCst);
    if RUNNING.swap(true, Ordering::SeqCst) {
        return;
    }
    if thread::Builder::new().name("attention-watch".into()).spawn(run).is_err() {
        RUNNING.store(false, Ordering::SeqCst);
        crate::log::log("attention: 事件线程创建失败");
    }
}

/// 通知 watcher 重新订阅（Explorer 重建后托盘窗口与 UIA 树全部失效）。
/// 直接置原子标志，即使控制窗口尚未创建或线程正在节流期内也不会丢失。
pub fn resubscribe() {
    // 旧元素身份全部失效，值缓存必须清空，否则重建后元素被复用会永久过滤真实更新。
    clear_value_cache();
    RESUBSCRIBE.store(true, Ordering::SeqCst);
    post_control(CONTROL_RESUBSCRIBE);
}

/// 停止事件源线程（退出前调用）。
pub fn stop() {
    MAIN_HWND.store(0, Ordering::SeqCst);
    STOP.store(true, Ordering::SeqCst);
    post_control(CONTROL_STOP);
}
