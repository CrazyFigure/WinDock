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
    GetForegroundWindow, GetWindowRect, IsHungAppWindow, IsIconic, IsWindow, IsWindowVisible, PostMessageW,
    SendMessageTimeoutW, SetForegroundWindow, ShowWindowAsync, WindowFromPoint, GA_ROOT, GCLP_HICON,
    GCLP_HICONSM, HICON, ICON_BIG, ICON_SMALL, ICON_SMALL2, PW_RENDERFULLCONTENT, SMTO_ABORTIFHUNG,
    SW_SHOWNOACTIVATE, WM_GETICON,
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
    /// 旧式 UID 图标的 Windows 设置 ID 和回调实例 ID。
    pub legacy_slot: Option<(u64, u64)>,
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

    /// 返回该托盘项在 Windows `NotifyIconSettings` 中对应的设置键 ID。
    pub fn settings_id(&self) -> Option<u64> {
        self.legacy_slot.map(|(settings_id, _)| settings_id).or(self.registration)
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
        legacy_slot: None,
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

/// 已固定的 UID 回调保留自己的实例键。能确认接替原位置的 GUID 则提供旧键用于一次性迁移。
pub fn restore_legacy_pin_slots(items: &mut [TrayItem], saved_keys: &[String], apps: &[crate::monitor::RuntimeApp]) {
    let mut vacant = HashMap::new();
    for item in items.iter_mut() {
        let (Some((settings_id, instance_id)), Some(exe)) = (item.legacy_slot, item.app_exe.as_deref()) else { continue };
        let instance_key = format!("tray:{instance_id}");
        if saved_keys.contains(&instance_key) {
            item.key = instance_key;
        }
        let original_key = format!("tray:{settings_id}");
        if item.key != original_key && saved_keys.contains(&original_key) {
            vacant.insert(original_key, canonical_exe_lower(exe));
        }
    }
    // 只有一个待恢复的位置与一个独立注册项对应时才替换。同路径的其他 UID 回调保留各自身份。
    for (key, exe) in &vacant {
        if items.iter().any(|item| &item.key == key) || vacant.values().filter(|path| *path == exe).count() != 1 {
            continue;
        }
        let same_app = |item: &TrayItem| item.registration.is_some()
            && item.app_exe.as_deref().is_some_and(|path| canonical_exe_lower(path) == *exe);
        let registered: Vec<_> = items.iter().filter(|item| same_app(item)).collect();
        // 原有独立固定项接回 GUID 后，只有两张原生图标和两组窗口一一对应时才直接关联未占用的进程。
        let remaining_windows = if let [first, second] = registered.as_slice() {
            let known = first.owner_pid.or(second.owner_pid);
            known.and_then(|pid| {
                let app = apps.iter().find(|app| &app.key == exe)?;
                let mut candidates = app.windows.iter().filter(|window| window.pid != pid);
                let remaining = candidates.next()?.pid;
                (app.windows.iter().any(|window| window.pid == pid)
                    && candidates.all(|window| window.pid == remaining)).then(|| {
                    app.windows.iter().filter(|window| window.pid == remaining)
                        .map(|window| window.hwnd.0 as isize).collect::<Vec<_>>()
                })
            })
        } else { None };
        let mut matches = items.iter_mut().filter(|item| same_app(item) && item.legacy_slot.is_none());
        if let Some(item) = matches.next().filter(|_| matches.next().is_none()) {
            // 已独立固定的 GUID 保留自己的位置。迁移旧键时写入真实注册键，另一实例退出后仍然有效。
            if !saved_keys.contains(&item.key) {
                item.legacy_keys.push(key.clone());
            }
            if item.owner_pid.is_none() {
                item.app_hwnds.extend(remaining_windows.into_iter().flatten());
            }
        }
    }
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
    /// 本轮刷新是否因取消信号提前中止。
    pub(crate) canceled: bool,
    /// 本轮是否完成过溢出面板的稳定抓图。
    pub(crate) overflow_captured: bool,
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
                        .map(|old| TrayItem { overflow: fallback.overflow, owner_pid: fallback.owner_pid,
                            legacy_slot: fallback.legacy_slot, ..old.clone() })
                        .unwrap_or(fallback);
                    next.push(item);
                }
            }
        } else {
            next.extend(items.iter().filter(|item| item.registration.is_some()).cloned());
        }
        // 无文本的按钮可以参与几何匹配。归属未确认时不单独显示匿名图标。
        next.retain(|item| item.registration.is_some() || !item.name.trim().is_empty());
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
    pub sample_flash: bool,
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
        let TrayRefreshRequest { peek, cancel, overflow: read_overflow, sample_flash, pinned, cover: cover_ctx } = request;
        let stop = || cancel.is_canceled();
        let generation = bump_generation();
        let snapshot = with_uia(|uia| {
            let Some(tray) = primary_taskbar() else { return TraySnapshot::default() };
            let tray_pid = crate::taskbar::window_pid(tray);
            // 常规周期轮询复用 4 秒内的新鲜注册快照，避免每轮重复遍历全桌面进程与 WIC 解码
            let registered = if !read_overflow {
                cache.fresh_registrations(tray_pid)
            } else {
                None
            }
            .or_else(|| read_registrations(tray, &cache, generation, stop));
            if stop() {
                return TraySnapshot { canceled: true, ..Default::default() };
            }
            let reveal = if let Some(peek) = peek {
                // 后台采样遮罩不启用鼠标透传，并绑定取消信号以在鼠标移入底部时瞬间退出。
                let Some(reveal) = TrayReveal::start(peek, true, false, cover_ctx.clone(), Some(cancel.clone())) else {
                    return TraySnapshot { canceled: stop(), ..Default::default() };
                };
                wait_until_cancel(&cancel, || unsafe { IsWindowVisible(tray).as_bool() });
                if stop() {
                    return TraySnapshot { canceled: true, ..Default::default() };
                }
                if let Some(cover) = reveal.cover.as_ref() {
                    cover.sync_zorder();
                }
                Some(reveal)
            } else {
                None
            };
            let (mut main, mut overflow) = if !surface_on_screen(tray) {
                if let Some(cover) = reveal.as_ref().and_then(|display| display.cover.as_ref()) {
                    if cover.wake_without_focus() {
                        wait_for_buttons(
                            uia,
                            tray,
                            Duration::from_millis(1000),
                            Some(&cancel),
                            |main, _| stop() || main.is_some_and(|buttons| !buttons.is_empty()),
                        )
                    } else {
                        scan_buttons(uia, tray)
                    }
                } else {
                    scan_buttons(uia, tray)
                }
            } else {
                let (mut main, mut overflow) = scan_buttons(uia, tray);
                if !stop() && main.as_ref().is_none_or(Vec::is_empty) {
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
                (main, overflow)
            };
            if stop() {
                return TraySnapshot { canceled: true, ..Default::default() };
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
                return TraySnapshot { canceled: true, ..Default::default() };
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
                (!read_overflow).then_some(&pinned),
            );
            let mut hidden = None;
            // 后台周期轮询绝不再借用/展开原生折叠面板，仅显式刷新时才允许读取未打开的溢出面板
            if read_overflow && overflow.as_ref().is_none_or(Vec::is_empty) && !stop() {
                if let Some((popup, buttons, overflow_captured, live_changed)) = read_hidden_overflow(
                    uia, tray, registered.as_deref(), &cache, generation, cover_ctx, &cancel, read_overflow,
                )
                {
                    snapshot.overflow_captured |= overflow_captured;
                    snapshot.icons_changed |= live_changed;
                    snapshot.overflow = Some(buttons.iter().map(|button| button.item.clone()).collect());
                    hidden = Some(popup);
                    overflow = Some(buttons);
                }
            }
            if sample_flash && !stop() {
                let panel = hidden.as_ref().map(|popup| popup.window).or(overflow_win);
                sample_flashing(
                    HWND(target as *mut _), main.as_deref().unwrap_or_default(), panel.zip(overflow.as_deref()),
                    &pinned, &cache, &cancel, generation,
                );
            }
            if stop() {
                snapshot.canceled = true;
            }
            snapshot
        }).unwrap_or_else(|| TraySnapshot { canceled: stop(), ..Default::default() });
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
            TrayTarget::Shelf(item) => invoke_item(item, anchor, peek, &cache, cover, None, true),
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
    let mut result = invoke_item(item.clone(), None, peek, cache, cover, registered, false);
    if result.snapshot.registered.is_none() {
        result.snapshot.registered = snapshot.registered;
        result.snapshot.generation = result.snapshot.generation.max(generation);
    }
    result
}

fn invoke_item(
    item: TrayItem, anchor: Option<RECT>, peek: Option<TrayPeek>, cache: &TrayIconCache,
    cover: CoverContext, registered: Option<Arc<[Registration]>>, toggle_window: bool,
) -> TrayInvocation {
    let (ordinary_window, snapshot, menu) = with_uia(|uia| invoke(uia, &item, anchor, peek, cache, cover, registered, toggle_window))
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
            Some(tray_popup::taskbar_cover(peek.hwnd(), pass_through, cover_ctx, cancel.clone())?)
        } else {
            None
        };
        if cancel.as_ref().is_some_and(|signal| signal.is_canceled()) || !peek.set_visible(true) {
            return None;
        }
        if let Some(cover) = cover.as_ref().filter(|_| cancel.is_some()) {
            let borrowed = peek.clone();
            cover.hide_borrowed_on_cancel(move || borrowed.set_visible(false));
        }
        Some(Self { peek, cover, overflow_cover: None, opened_overflow: None })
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
    let tray_monitor = crate::win32::monitor_of_window(tray).map(|m| m.rect);
    let mut fallback = None;
    for &class in OVERFLOW_CLASSES {
        // 通用 XAML 弹窗类只用于已经显示的溢出面板，不绑定隐藏的其他 Shell 弹窗。
        if !visible && class == "Xaml_WindowedPopupClass" {
            continue;
        }
        let mut previous = HWND::default();
        while let Ok(hwnd) = unsafe { FindWindowExW(None, previous, crate::win32::wide_static(class), None) } {
            if crate::taskbar::window_pid(hwnd) == pid && (!visible || surface_on_screen(hwnd)) {
                let same_monitor = tray_monitor.is_none_or(|tr| {
                    crate::win32::monitor_of_window(hwnd).is_some_and(|m| m.rect == tr)
                });
                let non_empty = visible || {
                    let mut rc = RECT::default();
                    let ok = unsafe { GetWindowRect(hwnd, &mut rc).is_ok() };
                    ok && rc.right > rc.left && rc.bottom > rc.top
                };
                if same_monitor && non_empty {
                    return Some(hwnd);
                }
                fallback.get_or_insert(hwnd);
            }
            previous = hwnd;
        }
    }
    fallback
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
            // QQ 等应用可能未提供提示文字，仍需保留其控件以便按原生槽位注册。
            if lower_name.contains("windock")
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
            let item = TrayItem { key: key.clone(), native_tip: Some(name.clone()), name, uia_key: Some(key), registration: None, legacy_slot: None, legacy_keys: Vec::new(),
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
        legacy_slot: entry.legacy_slot(),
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
    if latest.as_ref().is_none_or(|(_, current, _, _)| *current <= generation) {
        *latest = Some((crate::taskbar::window_pid(tray), generation, Instant::now(), registered.clone()));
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

/// 校验溢出面板内按钮矩形有效且基本落入面板可视边界，替代依赖 Shell 逻辑坐标的易失判定。
fn overflow_button_inside_panel(button: RECT, panel: RECT) -> bool {
    button.right > button.left
        && button.bottom > button.top
        && panel.right > panel.left
        && panel.bottom > panel.top
        && button.left >= panel.left - 4
        && button.top >= panel.top - 4
        && button.right <= panel.right + 4
        && button.bottom <= panel.bottom + 4
}

/// 仅首屏/用户主动刷新允许触发原生折叠箭头，后台周期轮询禁止主动点击展开面板。
fn allow_overflow_chevron_invoke(explicit: bool) -> bool {
    explicit
}

fn read_hidden_overflow(
    uia: &IUIAutomation,
    tray: HWND,
    registered: Option<&[Registration]>,
    cache: &TrayIconCache,
    generation: u64,
    cover_ctx: CoverContext,
    cancel: &Arc<CancelSignal>,
    explicit: bool,
) -> Option<(HiddenOverflow, Vec<NativeButton>, bool, bool)> {
    // 后台周期复用若近期曾因空壳/未就绪或范围不足失败，先退避数秒再试，避免每 750ms 高频惊动 Explorer
    if !explicit && !cache.can_reuse_overflow() {
        return None;
    }
    if explicit {
        cache.clear_overflow_reuse_backoff();
    }
    let expected = registered.map_or(1, |entries| entries.iter().filter(|entry| entry.overflow).count().max(1));
    let open = |activate| {
        let popup = HiddenOverflow::open(uia, tray, cache, cover_ctx.clone(), Some(cancel.clone()), activate)?;
        // 只有真正调用了 Explorer 的展开动作，才等待滑入动画。
        if activate && wait_cancelable(Some(cancel), 110) {
            return None;
        }
        // Explorer 一显示面板就把焦点交回应用，后续枚举和抓图可以在后台完成。
        popup.restore_foreground();
        let buttons = wait_for_buttons(
            uia, tray, Duration::from_millis(if activate { 500 } else { 220 }), Some(cancel),
            |_, overflow| cancel.is_canceled() || overflow.is_some_and(|buttons| buttons.len() >= expected),
        ).1?;
        if cancel.is_canceled() || buttons.is_empty() {
            return None;
        }
        let mut panel_bounds = RECT::default();
        let has_bounds = unsafe { GetWindowRect(popup.window, &mut panel_bounds).is_ok() }
            && panel_bounds.right > panel_bounds.left
            && panel_bounds.bottom > panel_bounds.top;
        if has_bounds {
            cache.record_overflow_rect(panel_bounds);
        }
        // 仅显示 HWND 有时只会得到空的 XAML 外壳；直接用面板与按钮的真实几何包含关系校验已加载就绪，并复核遮罩覆盖完整。
        if !activate {
            if !has_bounds
                || !tray_popup::rect_covered_by(panel_bounds, popup.cover_bounds, 0)
                || !buttons.iter().any(|button| overflow_button_inside_panel(button.button_rect, panel_bounds))
            {
                return None;
            }
        }
        popup._cover.sync_zorder();
        Some((popup, buttons))
    };
    // 后台轮询严格走无焦点复用；仅首屏或用户主动刷新才允许单次调用原生折叠箭头初始化面板。
    let (popup, mut buttons) = open(false)
        .inspect(|_| cache.clear_overflow_reuse_backoff())
        .or_else(|| {
            if cancel.is_canceled() {
                return None;
            }
            if !allow_overflow_chevron_invoke(explicit) {
                cache.note_overflow_reuse_failed();
                return None;
            }
            open(true)
        })?;
    popup.restore_foreground();
    let live_rects = registered
        .map(|entries| collect_overflow_live_rects(Some(popup.window), entries))
        .unwrap_or_default();
    if let Some(registered) = registered {
        let tips = cache.learned_tips_snapshot();
        associate_buttons(None, Some(&mut buttons), registered, &live_rects, &tips);
        cache.record_learned_tips(&buttons);
    }
    // 主动刷新稳定采一张全图；后台通知采样路径则先刷新一次最新图片坐标避免滑入动画坐标偏移。
    let (overflow_captured, live_changed) = if explicit {
        capture_overflow_buttons(uia, popup.window, &mut buttons, cache, generation, Some(cancel), None)
    } else {
        refresh_button_image_rects(uia, &mut buttons);
        (false, false)
    };
    Some((popup, buttons, overflow_captured, live_changed))
}

/// 悬停读取隐藏区时用遮罩挡住系统面板，并在 Explorer 接管焦点后归还给原窗口。
struct HiddenOverflow {
    tray: HWND,
    window: HWND,
    foreground: HWND,
    restore_focus: bool,
    shown_at: Instant,
    invoked_at: Option<Instant>,
    ever_visible: bool,
    cover_bounds: RECT,
    _cover: DesktopCover,
}

impl HiddenOverflow {
    fn open(
        uia: &IUIAutomation,
        tray: HWND,
        cache: &TrayIconCache,
        cover_ctx: CoverContext,
        cancel: Option<Arc<CancelSignal>>,
        explicit: bool,
    ) -> Option<Self> {
        let window = overflow_window(tray, false)?;
        let foreground = unsafe { GetForegroundWindow() };
        let (cover, cover_bounds) = tray_popup::overflow_cover(
            window,
            tray,
            cache.last_overflow_rect(),
            false,
            cover_ctx,
            cancel.clone(),
        )?;
        if cancel.as_ref().is_some_and(|signal| signal.is_canceled()) {
            return None;
        }
        let shown_at = Instant::now();
        let invoked_at = if explicit {
            if !invoke_element(&overflow_chevron(uia, tray)?) {
                return None;
            }
            Some(Instant::now())
        } else {
            // 周期性采样只借用已创建的面板窗口，避免把键盘焦点交给 Explorer。
            if !unsafe { ShowWindowAsync(window, SW_SHOWNOACTIVATE).as_bool() } {
                return None;
            }
            None
        };
        // 无焦点复用提前构建守卫结构并绑定取消冲刷，确保任何早退都会在遮罩下等异步显示收敛并彻底隐藏。
        if cancel.is_some() && !explicit {
            let borrowed = window.0 as isize;
            let tray = tray.0 as isize;
            cover.hide_borrowed_on_cancel_after(Duration::from_millis(140), move || {
                let tray_hwnd = HWND(tray as *mut _);
                let borrowed_hwnd = HWND(borrowed as *mut _);
                crate::taskbar::hide_window(borrowed_hwnd);
                if let Some(active) = overflow_window(tray_hwnd, true).filter(|&w| w != borrowed_hwnd) {
                    crate::taskbar::hide_window(active);
                }
                tray_popup::flush_window_queue(borrowed_hwnd, 80);
                true
            });
        }
        let mut popup = Self {
            tray,
            window,
            foreground,
            restore_focus: explicit,
            shown_at,
            invoked_at,
            ever_visible: false,
            cover_bounds,
            _cover: cover,
        };
        if !explicit {
            let became_visible = wait_until_timeout(
                cancel.as_deref(),
                Duration::from_millis(140),
                || crate::taskbar::is_visible(window),
            );
            if became_visible {
                popup.ever_visible = true;
                popup._cover.sync_zorder();
                let mut actual = RECT::default();
                if unsafe { GetWindowRect(window, &mut actual).is_ok() } {
                    cache.record_overflow_rect(actual);
                    if !tray_popup::rect_covered_by(actual, popup.cover_bounds, 0) {
                        return None;
                    }
                }
            }
        }
        Some(popup)
    }

    fn restore_foreground(&self) {
        // 无焦点借用没有接管前台，采样中用户主动切到 Explorer 时保留其焦点。
        if self.restore_focus {
            restore_tray_foreground(self.tray, self.foreground);
        }
    }
}

/// 只归还 Explorer 托盘借用的焦点。用户主动切换到的文件管理器窗口不受影响。
fn restore_tray_foreground(tray: HWND, previous: HWND) {
    let active = unsafe { GetForegroundWindow() };
    if active != previous && !previous.0.is_null()
        && crate::taskbar::window_pid(active) == crate::taskbar::window_pid(tray)
        && crate::monitor::is_transient_tray_or_popup_class(&crate::win32::class_name(active))
    {
        unsafe { let _ = SetForegroundWindow(previous); }
    }
}

impl Drop for HiddenOverflow {
    fn drop(&mut self) {
        self.restore_foreground();
        let hide_all = || {
            crate::taskbar::hide_window(self.window);
            if let Some(active) = overflow_window(self.tray, true).filter(|&w| w != self.window) {
                crate::taskbar::hide_window(active);
            }
        };
        hide_all();
        tray_popup::flush_window_queue(self.window, 100);
        if let Some(invoked_at) = self.invoked_at {
            // 异步展开可能滞后到达：在遮罩持续覆盖下短暂守候并拦截任何延迟冒头的溢出窗
            let settle_deadline = invoked_at + Duration::from_millis(240);
            while Instant::now() < settle_deadline {
                if crate::taskbar::is_visible(self.window) || overflow_window(self.tray, true).is_some() {
                    self.restore_foreground();
                    hide_all();
                    tray_popup::flush_window_queue(self.window, 60);
                }
                thread::sleep(Duration::from_millis(15));
            }
        } else if !self.ever_visible {
            // SW_SHOWNOACTIVATE 发出后若在可见前即取消/早退，守候至最短收敛窗口结束，拦截滞后闪现
            let settle_deadline = self.shown_at + Duration::from_millis(140);
            while Instant::now() < settle_deadline {
                if crate::taskbar::is_visible(self.window) || overflow_window(self.tray, true).is_some() {
                    hide_all();
                    tray_popup::flush_window_queue(self.window, 60);
                }
                thread::sleep(Duration::from_millis(15));
            }
        }
        wait_until(|| !crate::taskbar::is_visible(self.window) && overflow_window(self.tray, true).is_none());
        unsafe {
            let _ = DwmFlush();
            let _ = DwmFlush();
        }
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

    // 空提示图标仅信任当前屏幕坐标，不能用剩余项或顺序猜测 QQ 实例的归属。
    for ((name, rect), index) in button_names.iter().zip(button_rects).zip(&mut assigned) {
        if name.trim().is_empty() && index.is_some_and(|ri| {
            !live_rects.get(&registered[ri].id).is_some_and(|slot| same_overflow_slot(*slot, *rect))
        }) {
            *index = None;
        }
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

/// 同时刷新按钮与图像矩形，避免动画期间用两个不同时间点的坐标采样。
fn refresh_button_image_rects(uia: &IUIAutomation, buttons: &mut [NativeButton]) {
    let Ok(image_cond) = (unsafe {
        uia.CreatePropertyCondition(UIA_ControlTypePropertyId, &VARIANT::from(UIA_ImageControlTypeId.0))
    }) else {
        return;
    };
    for button in buttons {
        if let Ok(rect) = unsafe { button.element.CurrentBoundingRectangle() } {
            button.button_rect = rect;
        }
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
/// 返回 `(captured_stable_frame, icons_changed)`。
fn capture_overflow_buttons(
    uia: &IUIAutomation,
    overflow_hwnd: HWND,
    buttons: &mut [NativeButton],
    cache: &TrayIconCache,
    generation: u64,
    cancel: Option<&CancelSignal>,
    sampled_keys: Option<&HashSet<String>>,
) -> (bool, bool) {
    if buttons.is_empty() || overflow_hwnd.0.is_null() {
        return (false, false);
    }
    if cancel.is_some_and(|sig| sig.is_canceled()) {
        return (false, false);
    }
    let mut bounds = RECT::default();
    if unsafe { GetWindowRect(overflow_hwnd, &mut bounds).is_err() }
        || bounds.right <= bounds.left
        || bounds.bottom <= bounds.top
    {
        return (false, false);
    }

    // 短暂缓冲后连续比对两帧画面，确保溢出区已过淡入动画且不拖延首屏同步。
    if wait_cancelable(cancel, 35) {
        return (false, false);
    }
    let mut captured = None;
    let mut prev_hash = None;
    let mut prev_bounds = None;
    let mut stable_bounds = 0u8;
    let mut last_valid = None;
    for step in 0..6 {
        if cancel.is_some_and(|sig| sig.is_canceled()) || !surface_on_screen(overflow_hwnd) {
            return (false, false);
        }
        refresh_button_image_rects(uia, buttons);
        if unsafe { GetWindowRect(overflow_hwnd, &mut bounds).is_ok() }
            && bounds.right > bounds.left && bounds.bottom > bounds.top
        {
            if prev_bounds == Some(bounds) {
                stable_bounds = stable_bounds.saturating_add(1);
            } else {
                prev_bounds = Some(bounds);
                stable_bounds = 1;
            }
            let frame = tray_popup::capture_screen_excluding_own(bounds).map(|dib| (bounds, dib))
                .or_else(|| print_surface(overflow_hwnd));
            if let Some((bounds, dib)) = frame {
                let hash = sample_buttons_surface_hash(&bounds, &dib, buttons);
                if prev_hash == Some(hash) && hash != 0 {
                    captured = Some((bounds, dib));
                    break;
                }
                prev_hash = Some(hash);
                last_valid = Some((bounds, dib));
            }
        }
        if step < 5 && wait_cancelable(cancel, 35) {
            return (false, false);
        }
    }
    // 若溢出区存在持续闪烁图标导致整面哈希未连续相等，窗口位置已连续稳定两拍时仍采用最新有效帧提取各静态图标
    let Some((bounds, dib)) = captured.or_else(|| (stable_bounds >= 2).then_some(last_valid).flatten()) else {
        return (false, false);
    };

    let mut icons_changed = false;
    let mut completed = true;
    for button in buttons.iter() {
        if cancel.is_some_and(|sig| sig.is_canceled()) {
            completed = false;
            break;
        }
        if sampled_keys.is_some_and(|keys| keys.contains(&button.item.key)) {
            continue;
        }
        let icon = button.image_rect;
        let width = icon.right - icon.left;
        let height = icon.bottom - icon.top;
        if !(8..=128).contains(&width) || !(8..=128).contains(&height) {
            continue;
        }
        let Some(area) = complete_overflow_icon_area(icon, button.button_rect, bounds) else { continue };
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
    (completed, icons_changed)
}

/// 图像与一像素背景边界必须完整落在面板内，UIA 返回滑动中的半截图像时跳过采样。
fn complete_overflow_icon_area(icon: RECT, button: RECT, surface: RECT) -> Option<RECT> {
    let contains = |outer: RECT, inner: RECT| inner.left >= outer.left && inner.top >= outer.top
        && inner.right <= outer.right && inner.bottom <= outer.bottom;
    let area = RECT { left: icon.left - 1, top: icon.top - 1, right: icon.right + 1, bottom: icon.bottom + 1 };
    (contains(button, icon) && contains(surface, area)).then_some(area)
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
    sampled_keys: Option<&HashSet<String>>,
) -> TraySnapshot {
    let mut icons_changed = false;
    let main = main.map(|buttons| {
        let mut printed = None;
        buttons
            .iter()
            .map(|button| {
                // 通知采样接管固定项，避免先把单次快照作为独立的闪烁帧绘制。
                if sampled_keys.is_some_and(|keys| keys.contains(&button.item.key)) {
                    return button.item.clone();
                }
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
    let mut overflow_captured = false;
    if let (Some(buttons), Some(hwnd)) = (overflow.as_deref_mut(), overflow_win) {
        let (captured, changed) = capture_overflow_buttons(uia, hwnd, buttons, cache, generation, None, sampled_keys);
        overflow_captured |= captured;
        icons_changed |= changed;
    }
    let overflow = overflow.map(|buttons| buttons.iter().map(|b| b.item.clone()).collect());
    TraySnapshot {
        main,
        overflow,
        registered: registrations_as_items(registered),
        generation,
        icons_changed,
        canceled: false,
        overflow_captured,
    }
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

/// 每个采样周期共用一次任务栏抓图。静止图标约 750ms 早退，活跃闪烁最长采到 1375ms。
const FLASH_SAMPLE_STEP: Duration = Duration::from_millis(125);
const FLASH_SAMPLE_TICKS: u32 = 11;
/// 未观测到变化且尚未出现闪烁时的最早退步数（6 * 125ms = 750ms）。
const FLASH_IDLE_EARLY_EXIT_TICK: u32 = 6;
/// 活跃闪烁在复查中需连续静止达到该时长及有效帧数后才认定已停止闪烁。
const FLASH_STOP_HOLD_MIN: Duration = Duration::from_millis(900);
const FLASH_STOP_MIN_FRAMES: u32 = 6;
/// 防止 125ms 采样量化低估原始切换间隔，导致在同一轮采样内刚建好的动画又被判定失效。
#[cfg_attr(not(test), allow(dead_code))]
const FLASH_MIN_CONFIRM_INTERVAL: Duration = Duration::from_millis(450);
/// 顶部栏的通知图标共用半周期，第一张有效通知帧作为整组的相位起点。
const FLASH_PHASE_MS: u32 = 500;
/// 延长闪烁重放有效期至 12 秒，跨过 8 秒溢出冷却与用户连续操作间隙，避免断断续续。
const FLASH_REPLAY_LIMIT: Duration = Duration::from_secs(12);

#[derive(Clone)]
struct FlashFrame {
    pixels: IconPixels,
    hash: u64,
    since: Instant,
    blank: bool,
}

/// 比较两张图标像素在视觉上是否实质一致（容忍抗锯齿边缘或半透明底色抠图造成的极少数像素微差）。
fn pixels_similar(a: &IconPixels, b: &IconPixels) -> bool {
    if a.w != b.w || a.h != b.h {
        return false;
    }
    let pixel_count = (a.w as usize).saturating_mul(a.h as usize);
    if pixel_count < 16 {
        return a.px == b.px;
    }
    let len = pixel_count.saturating_mul(4);
    if a.px.len() < len || b.px.len() < len {
        return a.px == b.px;
    }
    let mut changed_pixels = 0usize;
    let mut total_diff = 0usize;
    for (pa, pb) in a.px[..len].chunks_exact(4).zip(b.px[..len].chunks_exact(4)) {
        let diff = pa[0].abs_diff(pb[0]) as u16
            + pa[1].abs_diff(pb[1]) as u16
            + pa[2].abs_diff(pb[2]) as u16
            + pa[3].abs_diff(pb[3]) as u16;
        if diff >= 48 {
            changed_pixels += 1;
            total_diff += diff as usize;
        }
    }
    let max_changed = (pixel_count / 100).max(1);
    let max_total_diff = pixel_count * 2;
    changed_pixels <= max_changed && total_diff < max_total_diff
}

/// 判断两个采样帧是否视觉一致（空帧只与空帧相似，非空帧先走快速哈希再回退像素容差）。
fn frames_similar(a: &FlashFrame, b: &FlashFrame) -> bool {
    if a.blank != b.blank {
        return false;
    }
    if a.blank {
        return true;
    }
    if a.hash == b.hash {
        return true;
    }
    pixels_similar(&a.pixels, &b.pixels)
}

struct FlashPattern {
    latest: FlashFrame,
    alternate: FlashFrame,
    #[cfg_attr(not(test), allow(dead_code))]
    interval: Duration,
}

/// 每个应用保留自己的两张原生画面，只共享切换时间。
struct FlashAnimation {
    normal: FlashFrame,
    alert: FlashFrame,
    expires: Instant,
}

#[derive(Default)]
struct FlashDisplay {
    epoch: Option<Instant>,
    showing_alert: bool,
    animations: HashMap<String, FlashAnimation>,
}

impl FlashAnimation {
    fn frame(&self, showing_alert: bool) -> &FlashFrame {
        if showing_alert { &self.alert } else { &self.normal }
    }
}

impl FlashDisplay {
    /// 空帧统一放在普通相位。有静态图或历史配对时，用视觉相似度区分默认图标和提醒图标。
    fn update(&mut self, key: &str, pattern: &FlashPattern, static_icon: Option<&IconPixels>) -> bool {
        let previous = self.animations.get(key);
        let latest = &pattern.latest;
        let alternate = &pattern.alternate;
        let latest_is_normal = if latest.blank != alternate.blank {
            latest.blank
        } else if let Some(previous) = previous.filter(|p| {
            frames_similar(&p.normal, latest) || frames_similar(&p.normal, alternate)
        }) {
            frames_similar(&previous.normal, latest)
        } else if let Some(previous) = previous.filter(|p| {
            frames_similar(&p.alert, latest) || frames_similar(&p.alert, alternate)
        }) {
            frames_similar(&previous.alert, alternate)
        } else {
            !latest.blank && static_icon.is_some_and(|s| pixels_similar(s, &latest.pixels))
        };
        let (normal, alert) = if latest_is_normal { (latest, alternate) } else { (alternate, latest) };
        if self.epoch.is_none() {
            if normal.blank && !alert.blank {
                // “图标 ↔ 空白”闪烁进入前顶栏一直显示实心图标，首帧立即切到空白相位，0ms 给出视觉反馈
                if let Some(shifted) = latest.since.checked_sub(Duration::from_millis(u64::from(FLASH_PHASE_MS))) {
                    self.epoch = Some(shifted);
                    self.showing_alert = false;
                } else {
                    self.epoch = Some(latest.since);
                    self.showing_alert = true;
                }
            } else {
                self.epoch = Some(latest.since);
                self.showing_alert = true;
            }
        }
        let animation = FlashAnimation {
            normal: normal.clone(),
            alert: alert.clone(),
            expires: latest.since + FLASH_REPLAY_LIMIT,
        };
        let changed = previous.is_none_or(|old| {
            !frames_similar(old.frame(self.showing_alert), animation.frame(self.showing_alert))
        });
        self.animations.insert(key.into(), animation);
        changed
    }

    fn is_active(&self, key: &str) -> bool {
        self.animations.contains_key(key)
    }

    fn has_active(&self) -> bool {
        !self.animations.is_empty()
    }

    /// 活跃动画在复查期间只需观测到一次与当前双帧相符的切换即可无感续命，不打断原有相位节奏。
    fn renew_if_matches(&mut self, key: &str, prev: &FlashFrame, latest: &FlashFrame) -> bool {
        let Some(anim) = self.animations.get_mut(key) else {
            return false;
        };
        let matches = (frames_similar(prev, &anim.normal) && frames_similar(latest, &anim.alert))
            || (frames_similar(prev, &anim.alert) && frames_similar(latest, &anim.normal));
        if matches {
            anim.expires = latest.since + FLASH_REPLAY_LIMIT;
        }
        matches
    }

    fn remove(&mut self, key: &str) -> bool {
        let removed = self.animations.remove(key).is_some();
        if self.animations.is_empty() {
            self.epoch = None;
        }
        removed
    }

    fn clear(&mut self) -> bool {
        if self.animations.is_empty() && self.epoch.is_none() {
            return false;
        }
        self.animations.clear();
        self.epoch = None;
        true
    }

    /// 只在主线程一次性更新整组的可见相位，避免同一帧绘制中各图标跨过不同的时间点。
    fn advance(&mut self, now: Instant) -> (Option<u32>, bool) {
        let count = self.animations.len();
        self.animations.retain(|_, animation| now < animation.expires);
        let removed = count != self.animations.len();
        if self.animations.is_empty() {
            self.epoch = None;
            return (None, removed);
        }
        let elapsed = now.saturating_duration_since(self.epoch.unwrap_or(now)).as_millis();
        let phase_ms = u128::from(FLASH_PHASE_MS);
        let showing_alert = (elapsed / phase_ms).is_multiple_of(2);
        let changed = removed || showing_alert != self.showing_alert;
        self.showing_alert = showing_alert;
        (Some(FLASH_PHASE_MS - (elapsed % phase_ms) as u32), changed)
    }
}

#[derive(Default)]
struct FlashSample {
    previous: Option<FlashFrame>,
    latest: Option<FlashFrame>,
    pattern: Option<FlashPattern>,
    last_visible: Option<IconPixels>,
    /// 连续两拍出现同一有效非空帧时的像素哈希，用于提前升级 Live 缓存。
    stable_visible_hash: Option<u64>,
    first_observed: Option<Instant>,
    valid_frames: u32,
    ever_changed: bool,
    renewed: bool,
}

impl FlashSample {
    /// 只记录画面实际切换的时刻。确认 A、B、A 后加入顶栏的统一节奏。
    fn observe(&mut self, pixels: IconPixels, blank: bool, since: Instant) -> Option<&FlashPattern> {
        self.valid_frames = self.valid_frames.saturating_add(1);
        self.first_observed.get_or_insert(since);
        let hash = fnv1a64(&pixels.px);
        let frame = FlashFrame { pixels, hash, since, blank };
        if self.latest.as_ref().is_some_and(|last| frames_similar(last, &frame)) {
            if !blank && self.latest.as_ref().is_some_and(|last| !last.blank) {
                self.stable_visible_hash = Some(hash);
            } else {
                self.stable_visible_hash = None;
            }
            return None;
        }
        if self.latest.is_some() {
            self.ever_changed = true;
        }
        self.stable_visible_hash = None;
        if !blank {
            self.last_visible = Some(frame.pixels.clone());
        }
        self.pattern = self.previous.as_ref().filter(|previous| frames_similar(previous, &frame))
            .zip(self.latest.as_ref()).map(|(_, alternate)| FlashPattern {
                latest: frame.clone(),
                alternate: alternate.clone(),
                interval: since.duration_since(alternate.since),
            });
        self.previous = self.latest.replace(frame);
        self.pattern.as_ref()
    }

    /// 判断当前是否已连续两拍稳定观测到同一有效非空图标。
    fn is_stable_visible(&self) -> bool {
        self.stable_visible_hash.is_some()
    }

    /// 判断处于活跃闪烁中的图标在本轮是否已连续静止超过停闪阈值且采到足够非空帧。
    fn should_stop_flashing(&self, now: Instant) -> bool {
        if self.renewed || self.ever_changed || self.valid_frames < FLASH_STOP_MIN_FRAMES {
            return false;
        }
        let Some(first) = self.first_observed else {
            return false;
        };
        now.saturating_duration_since(first) >= FLASH_STOP_HOLD_MIN
            && self.latest.as_ref().is_some_and(|frame| !frame.blank)
    }

    /// 针对“图标 ↔ 空白”型闪烁提供两段快路径：采到一次清晰反差即可立即起闪，无需苦等第 3 段。
    fn fast_blank_pattern(&self, has_known_icon: bool) -> Option<FlashPattern> {
        let (Some(prev), Some(latest)) = (self.previous.as_ref(), self.latest.as_ref()) else {
            return None;
        };
        if prev.blank == latest.blank {
            return None;
        }
        if latest.blank || has_known_icon {
            Some(FlashPattern {
                latest: latest.clone(),
                alternate: prev.clone(),
                interval: latest.since.duration_since(prev.since),
            })
        } else {
            None
        }
    }

    /// 当前画面持续超过预期切换时刻时，说明本轮看到的动画已停下。
    #[cfg(test)]
    fn confirmed(&self, now: Instant) -> Option<&FlashPattern> {
        self.pattern.as_ref().filter(|pattern| {
            let hold = pattern.interval.max(FLASH_MIN_CONFIRM_INTERVAL) + FLASH_SAMPLE_STEP;
            now.saturating_duration_since(pattern.latest.since) <= hold
        })
    }
}

/// 在受控借用期间确认原生动画，让主托盘和折叠区的固定图标加入同一个相位。
fn sample_flashing(
    target: HWND,
    buttons: &[NativeButton],
    overflow: Option<(HWND, &[NativeButton])>,
    pinned: &HashSet<String>,
    cache: &TrayIconCache,
    cancel: &CancelSignal,
    generation: u64,
) {
    let mut samples: Vec<_> = buttons.iter().chain(overflow.into_iter().flat_map(|(_, buttons)| buttons))
        .filter(|button| pinned.contains(&button.item.key))
        .map(|button| {
            (
                button,
                cache.is_flashing(&button.item.key),
                cache.get(&button.item.key).is_some(),
                FlashSample::default(),
            )
        })
        .collect();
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
        let mut panel_frame = None;
        let mut changed = false;
        for (button, was_flashing, has_known_icon, sample) in &mut samples {
            let raw = if button.item.overflow {
                overflow.and_then(|(window, _)| {
                    let (bounds, dib) = panel_frame.get_or_insert_with(|| {
                        let mut bounds = RECT::default();
                        if !surface_on_screen(window) || unsafe { GetWindowRect(window, &mut bounds).is_err() } {
                            return None;
                        }
                        tray_popup::capture_screen_excluding_own(bounds)
                            .map(|dib| (bounds, dib))
                            .or_else(|| print_surface(window))
                    }).as_ref()?;
                    let area = complete_overflow_icon_area(button.image_rect, button.button_rect, *bounds)?;
                    if tray_popup::is_occluded_by_external_window(window, area) {
                        return None;
                    }
                    icon_from_surface(bounds, dib, area)
                })
            } else {
                capture_button(button, true, &mut printed)
            };
            let Some(raw) = raw else { continue };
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
            let pattern_updated = if let Some(pattern) = sample.observe(pixels.clone(), is_blank, Instant::now()) {
                changed |= cache.update_flash_pattern(&button.item.key, pattern);
                // 闪烁图标在首轮捕获到双帧时同步将可见帧升级为 Live，避免反复触发首屏溢出补采
                let live_px = if !pattern.latest.blank {
                    Some(pattern.latest.pixels.clone())
                } else if !pattern.alternate.blank {
                    Some(pattern.alternate.pixels.clone())
                } else {
                    None
                };
                if let Some(px) = live_px {
                    changed |= cache.insert_live_if_changed(&button.item.key, px, generation);
                }
                sample.renewed = true;
                true
            } else if *was_flashing && !sample.renewed {
                if let (Some(prev), Some(latest)) = (sample.previous.as_ref(), sample.latest.as_ref()) {
                    if cache.renew_flash_if_matches(&button.item.key, prev, latest) {
                        sample.renewed = true;
                    }
                }
                false
            } else if !*was_flashing && !sample.renewed {
                if let Some(pattern) = sample.fast_blank_pattern(*has_known_icon) {
                    changed |= cache.update_flash_pattern(&button.item.key, &pattern);
                    let live_px = if !pattern.latest.blank {
                        Some(pattern.latest.pixels.clone())
                    } else if !pattern.alternate.blank {
                        Some(pattern.alternate.pixels.clone())
                    } else {
                        None
                    };
                    if let Some(px) = live_px {
                        changed |= cache.insert_live_if_changed(&button.item.key, px, generation);
                    }
                    sample.renewed = true;
                    true
                } else {
                    false
                }
            } else {
                false
            };
            if !pattern_updated && !is_blank && sample.is_stable_visible() && !cache.is_live(&button.item.key) {
                // 连续两拍有效画面一致且尚未拥有实时图时立即升级为 Live，避免等待整轮结束或中途取消丢失
                changed |= cache.insert_live_if_changed(&button.item.key, pixels, generation);
            }
        }
        if changed {
            unsafe { let _ = PostMessageW(target, WM_APP_TRAY_FLASH_CHANGED, WPARAM(0), LPARAM(0)); }
        }
        let now = Instant::now();
        // 静止图标在 750ms 后尽早结束；活跃闪烁图标确认续命或连续静止达标后再结束，避免半周期前段误杀。
        if samples.iter().all(|(_, was_flashing, _, sample)| {
            if *was_flashing {
                sample.renewed || sample.should_stop_flashing(now)
            } else {
                sample.renewed || (tick >= FLASH_IDLE_EARLY_EXIT_TICK && !sample.ever_changed)
            }
        }) {
            break;
        }
    }
    if cancel.is_canceled() {
        return;
    }
    let now = Instant::now();
    let mut changed = false;
    for (button, was_flashing, _, mut sample) in samples {
        if sample.renewed || sample.ever_changed {
            // 已确认续命或本轮观测到画面变化时保留闪烁动画，等待下一轮复查。
            if !cache.is_live(&button.item.key) {
                if let Some(pixels) = sample.last_visible.take() {
                    changed |= cache.insert_live_if_changed(&button.item.key, pixels, generation);
                }
            }
            continue;
        }
        if was_flashing {
            // 仅当本轮持续采到足够非空稳定帧且跨过阈值时，才判定原生闪烁已经停止。
            if sample.should_stop_flashing(now) {
                if let Some(pixels) = sample.last_visible.take() {
                    changed |= cache.insert_live_if_changed(&button.item.key, pixels, generation);
                }
                changed |= cache.finish_flash_sample(&button.item.key);
            }
            continue;
        }
        // 原本静止且整轮无变化，刷新静态实时缓存。
        if let Some(pixels) = sample.last_visible.take() {
            changed |= cache.insert_live_if_changed(&button.item.key, pixels, generation);
        }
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
    let _ = wait_until_timeout(Some(cancel), Duration::from_millis(500), test);
}

fn wait_until_timeout(cancel: Option<&CancelSignal>, timeout: Duration, test: impl Fn() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if test() {
            return true;
        }
        if cancel.is_some_and(CancelSignal::is_canceled) || Instant::now() >= deadline {
            return false;
        }
        let step = deadline.saturating_duration_since(Instant::now()).min(Duration::from_millis(8));
        if let Some(sig) = cancel {
            if sig.wait_timeout(step) {
                return test();
            }
        } else {
            thread::sleep(step);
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

/// 等待原生托盘的点击点稳定并实际位于对应窗口内。
fn settle_live_point(root: HWND, live_point: &impl Fn() -> Option<POINT>) -> Option<POINT> {
    let deadline = Instant::now() + Duration::from_millis(200);
    let mut last = None;
    loop {
        if let Some(point) = live_point().filter(|point| belongs_to(root, *point)) {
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

/// 复核当前命中窗口后再发送物理鼠标动作，可用于 UIA 按钮或 Shell 确认的注册槽位。
fn click_live_point(root: HWND, live_point: impl Fn() -> Option<POINT>, right: bool) -> (bool, Option<CursorMove>) {
    if let Some(mut point) = settle_live_point(root, &live_point) {
        unsafe {
            let mut old = POINT::default();
            // 使用经 DPI 校准确认的落点移动光标，避免跨缩放屏幕首次 SetCursorPos 落偏导致后续还原失灵。
            if GetCursorPos(&mut old).is_ok() && tray_popup::move_cursor_verified(point).is_some() {
                thread::sleep(Duration::from_millis(16));
                // 发送输入前再次校验坐标，若刚刚微移则跟进一次。
                let latest = live_point();
                if let Some(latest) = latest.filter(|latest| *latest != point && belongs_to(root, *latest)) {
                    if tray_popup::move_cursor_verified(latest).is_some() {
                        point = latest;
                        thread::sleep(Duration::from_millis(16));
                    }
                }
                if live_point() == Some(point) && belongs_to(root, point) {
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
    (false, None)
}

/// 原生按钮能命中时透传同一鼠标动作。被遮住的按钮可用焦点键盘菜单。
fn click_button(button: &NativeButton, right: bool) -> (bool, Option<CursorMove>) {
    if !right && invoke_element(&button.element) {
        return (true, None);
    }
    let live_point = || unsafe { button.element.CurrentBoundingRectangle().ok() }
        .filter(|rect| rect.right > rect.left && rect.bottom > rect.top).map(center);
    let clicked = click_live_point(button.root, live_point, right);
    if clicked.0 {
        return clicked;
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

/// 已展开的原生面板能通过 Shell 找到每个注册的确切位置，避免受空提示或 UIA 漏枚举影响。
fn click_registered_overflow(wnd: HWND, registration: &Registration, entries: &[Registration]) -> bool {
    let live_point = || {
        let point = center(registration.live_rect()?);
        let bounds = crate::win32::window_rect(wnd)?;
        // 折叠时 Shell 会返回同一个箭头位置，只有实际面板内部的独立槽位才能点击。
        (point.x >= bounds.left && point.x < bounds.right && point.y >= bounds.top && point.y < bounds.bottom)
            .then_some(point)
    };
    let Some(point) = live_point() else { return false };
    let overlaps = entries.iter().filter(|other| other.id != registration.id).any(|other| {
        other.live_rect().map(center).is_some_and(|other| other.x.abs_diff(point.x) <= 4 && other.y.abs_diff(point.y) <= 4)
    });
    !overlaps && click_live_point(wnd, live_point, false).0
}

fn invoke(
    uia: &IUIAutomation,
    item: &TrayItem,
    anchor: Option<RECT>,
    peek: Option<TrayPeek>,
    cache: &TrayIconCache,
    cover_ctx: CoverContext,
    registered: Option<Arc<[Registration]>>,
    toggle_window: bool,
) -> (bool, TraySnapshot, Option<isize>) {
    let Some(tray) = primary_taskbar() else { return (item.uia_key.is_none(), TraySnapshot::default(), None) };
    let right = anchor.is_some();
    let generation = bump_generation();
    let pid = crate::taskbar::window_pid(tray);
    let registered = registered.or_else(|| {
        let cached = cache.registrations.lock().unwrap_or_else(|error| error.into_inner()).as_ref()
            .filter(|(owner, _, _, _)| *owner == pid).map(|(_, _, _, entries)| entries.clone());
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
        let Some(reveal) = TrayReveal::start(peek, true, true, cover_ctx.clone(), None) else {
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
    let mut opened_overflow = None;
    if find_target(item, main.iter().flatten().chain(overflow.iter().flatten())).is_none()
        && overflow.as_ref().is_none_or(Vec::is_empty)
    {
        // 溢出列表只有展开时才发布 UIA 元素，使用原生箭头打开并重新枚举。
        if let Some(display) = reveal.as_mut().filter(|display| display.cover.is_some()) {
            display.overflow_cover = overflow_window(tray, false)
                .and_then(|w| tray_popup::overflow_cover(w, tray, cache.last_overflow_rect(), true, cover_ctx.clone(), None))
                .map(|(cover, _)| cover);
        }
        // 后台曾无焦点借用面板时，第一次调用箭头可能只清理 Explorer 的旧展开状态。
        for attempt in 0..2 {
            if !overflow_chevron(uia, tray).is_some_and(|chevron| invoke_element(&chevron)) {
                break;
            }
            let expected = registered.as_ref().map_or(1, |entries| entries.iter().filter(|entry| entry.overflow).count().max(1));
            let registration = registered.as_deref().and_then(|entries| entries.iter().find(|entry| Some(entry.id) == item.registration));
            (main, overflow) = wait_for_buttons(uia, tray, Duration::from_millis(if attempt == 0 { 290 } else { 500 }), None, |_, overflow| {
                overflow.is_some_and(|buttons| {
                    // 动画中 Shell 的实际槽位与 UIA 坐标可能差一整行，等两者对齐后再派发。
                    if let Some(rect) = registration.and_then(Registration::live_rect) {
                        return buttons.iter().any(|button| same_overflow_slot(rect, button.button_rect));
                    }
                    buttons.len() >= expected || find_target(item, buttons.iter()).is_some()
                })
            });
            opened_overflow = overflow_window(tray, true);
            if let Some(display) = reveal.as_mut() {
                // 只隐藏 WinDock 为当前交互打开的面板，遮罩在窗口隐藏前持续覆盖。
                display.opened_overflow = opened_overflow;
            }
            // 借用过的 XAML 面板可能仍存在，却没有可点击的按钮。让 Explorer 重开后再匹配。
            if opened_overflow.is_none() || overflow.as_ref().is_none_or(Vec::is_empty) {
                continue;
            }
            if let Some(registered) = registered.as_deref() {
                let live_rects = collect_overflow_live_rects(opened_overflow, registered);
                let tips = cache.learned_tips_snapshot();
                associate_buttons(main.as_deref_mut(), overflow.as_deref_mut(), registered, &live_rects, &tips);
                if let Some(buttons) = overflow.as_deref() {
                    cache.record_learned_tips(buttons);
                }
            }
            break;
        }
    }

    // 先发点击。抓图与任务栏重绘不能挡在窗口恢复之前。
    let snapshot = if right {
        TraySnapshot::default()
    } else {
        TraySnapshot {
            main: main.as_ref().map(|buttons| buttons.iter().map(|button| button.item.clone()).collect()),
            overflow: overflow.as_ref().map(|buttons| buttons.iter().map(|button| button.item.clone()).collect()),
            registered: registrations_as_items(registered.as_deref()),
            generation,
            ..Default::default()
        }
    };
    let target = find_target(item, main.iter().flatten().chain(overflow.iter().flatten()));
    let mut cursor = POINT::default();
    let click_cursor = right && unsafe { GetCursorPos(&mut cursor).is_ok() };
    let mut menu = None;
    let foreground_before_click = unsafe { GetForegroundWindow() };
    // Explorer 为打开溢出区临时接管前台。只有原生按钮确实重新激活原窗口，才将这次顶栏点击视为最小化。
    let dispatch_from_shell = crate::taskbar::window_pid(foreground_before_click) == pid;
    let reactivating_foreground = !right && toggle_window && item.registration.is_some() && dispatch_from_shell
        && foreground_before_click != foreground
        && crate::monitor::is_restorable_app_window(foreground)
        && item.app_exe.as_deref().is_some_and(|exe| {
            crate::taskbar::process_image(crate::taskbar::window_pid(foreground)) == canonical_exe_lower(exe)
        });
    let clicked_overflow = !right && item.app_exe.is_some() && registered.as_deref().is_some_and(|entries| {
        let entry = entries.iter().find(|entry| Some(entry.id) == item.registration
            && item.owner_pid.is_none_or(|pid| entry.owner_pid == Some(pid)));
        entry.zip(overflow_window(tray, true)).is_some_and(|(entry, window)| click_registered_overflow(window, entry, entries))
    });
    let invoked = clicked_overflow || target.is_some_and(|button| {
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
    // 左键已交给 Windows 时立即撤掉借用面板，再等待应用恢复。旧桌面的截图不应覆盖新前台。
    if !right {
        if let Some(reveal) = reveal.take() {
            drop(reveal);
        } else if let Some(window) = opened_overflow {
            crate::taskbar::hide_window(window);
        }
        opened_overflow = None;
    }
    if invoked {
        if !right {
            // 左键后留出应用更新通知图标的时间。
            thread::sleep(Duration::from_millis(180));
            let learn_window = dispatch_from_shell && item.registration.is_some() && item.app_exe.is_some();
            if reactivating_foreground || learn_window {
                wait_until(|| {
                    let active = unsafe { GetForegroundWindow() };
                    !active.0.is_null() && crate::taskbar::window_pid(active) != pid
                });
            }
            // Explorer 交回前台后核对实际应用与回调进程，记住本次真正恢复的窗口。
            if learn_window {
                let active = unsafe { GetForegroundWindow() };
                let owner = crate::taskbar::window_pid(active);
                if let (Some(id), Some(exe)) = (item.registration, item.app_exe.as_deref()) {
                    if unsafe { IsWindowVisible(active).as_bool() } && owner != pid
                        && item.owner_pid.is_none_or(|expected| expected == owner)
                        && crate::taskbar::process_image(owner) == canonical_exe_lower(exe)
                    {
                        cache.remember_invoked_window(id, active.0 as isize, owner);
                    }
                }
            }
            if reactivating_foreground {
                if unsafe { GetForegroundWindow() == foreground && IsWindowVisible(foreground).as_bool()
                    && !IsIconic(foreground).as_bool() }
                {
                    crate::dock::items::minimize_window(foreground);
                }
            }
        }
    } else {
        if revealed {
            unsafe { let _ = SetForegroundWindow(foreground); }
        }
    }
    // 任务栏原本可见时也必须收好本次展开的面板，同时保留用户已打开的原生面板。
    if reveal.is_none() {
        if let Some(window) = opened_overflow {
            crate::taskbar::hide_window(window);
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

/// 注册缓存有效期：常规非溢出轮询复用该缓存，避免每次都枚举全部进程与解码注册表图标。
const REGISTRATION_CACHE_TTL: Duration = Duration::from_secs(4);
/// 溢出面板被 Explorer 释放后的初始化冷却（仅显式同步使用，防止反复借用）。
#[cfg_attr(not(test), allow(dead_code))]
const OVERFLOW_INIT_COOLDOWN: Duration = Duration::from_secs(8);
/// 无焦点复用溢出面板失败（空壳/未就绪/越界）后的重试退避时间。
const OVERFLOW_REUSE_BACKOFF: Duration = Duration::from_secs(6);

/// 图标像素缓存（托盘镜像与窗口实时图标，预算 2 MB）。
pub struct TrayIconCache {
    inner: std::sync::Mutex<std::collections::HashMap<String, (IconPixels, u64, u64, IconSource)>>,
    bytes: std::sync::atomic::AtomicUsize,
    mouse_menus: Mutex<HashSet<String>>,
    registrations: Mutex<Option<(u32, u64, Instant, Arc<[Registration]>)>>,
    /// 同路径同 UID 的图标各自保留对应的回调窗口，完整扫描成功后才更新。
    legacy_owners: Mutex<HashMap<u64, (isize, u32)>>,
    flashes: Mutex<FlashDisplay>,
    /// 注册表 `IconSnapshot` 原始字节哈希（id -> (hash, generation)），用于感知图标动态更新并避免重复 WIC 解码。
    snapshot_hashes: Mutex<HashMap<u64, (u64, u64)>>,
    /// 上一次扫描仍然活跃的注册 ID 集合，用于在应用退出重启后重置 `Live` 标记。
    active_reg_ids: Mutex<HashSet<u64>>,
    /// 溢出区已成功认领的动态提示缓存（reg_id -> 最近绑定的 UIA 文本），协助后续扫描直接按提示对齐。
    learned_tips: Mutex<HashMap<u64, String>>,
    /// 托盘注册最近一次确认的应用窗口。图标注销时同步清除。
    invoked_windows: Mutex<HashMap<u64, (isize, u32)>>,
    last_overflow_initialization: Mutex<Option<Instant>>,
    /// 最近一次观测到的有效原生溢出面板屏幕矩形，供下次隐藏态预先完整遮罩。
    last_overflow_rect: Mutex<Option<RECT>>,
    /// 无焦点复用溢出面板失败后的冷却截止时间。
    overflow_reuse_backoff_until: Mutex<Option<Instant>>,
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
            invoked_windows: Default::default(),
            last_overflow_initialization: Default::default(),
            last_overflow_rect: Default::default(),
            overflow_reuse_backoff_until: Default::default(),
        }
    }
}

impl TrayIconCache {
    /// 获取 TTL 内仍然新鲜的注册表扫描结果，减少常规轮询的前置耗时。
    fn fresh_registrations(&self, tray_pid: u32) -> Option<Arc<[Registration]>> {
        self.fresh_registrations_at(tray_pid, Instant::now())
    }

    fn fresh_registrations_at(&self, tray_pid: u32, now: Instant) -> Option<Arc<[Registration]>> {
        let guard = self.registrations.lock().unwrap_or_else(|error| error.into_inner());
        guard.as_ref().and_then(|(owner, _, saved_at, entries)| {
            (*owner == tray_pid && now.saturating_duration_since(*saved_at) < REGISTRATION_CACHE_TTL)
                .then(|| entries.clone())
        })
    }

    /// 运行应用列表变动或 Explorer 重建时主动使注册缓存失效，确保新托盘图标立即可见。
    pub fn invalidate_registrations(&self) {
        *self.registrations.lock().unwrap_or_else(|error| error.into_inner()) = None;
    }

    /// 读取最近一次已确认的有效溢出面板矩形。
    pub(crate) fn last_overflow_rect(&self) -> Option<RECT> {
        *self.last_overflow_rect.lock().unwrap_or_else(|error| error.into_inner())
    }

    /// 记录尺寸达到有效阈值的原生溢出面板屏幕矩形。
    pub(crate) fn record_overflow_rect(&self, rect: RECT) {
        if rect.right - rect.left >= 48 && rect.bottom - rect.top >= 48 {
            *self.last_overflow_rect.lock().unwrap_or_else(|error| error.into_inner()) = Some(rect);
        }
    }

    /// 判断当前是否允许无焦点复用原生溢出面板（退避期内跳过）。
    pub(crate) fn can_reuse_overflow(&self) -> bool {
        self.overflow_reuse_backoff_until
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .is_none_or(|until| Instant::now() >= until)
    }

    /// 记录无焦点复用溢出面板失败，进入 6 秒退避期避免高频重复闪屏。
    pub(crate) fn note_overflow_reuse_failed(&self) {
        *self.overflow_reuse_backoff_until.lock().unwrap_or_else(|error| error.into_inner()) =
            Some(Instant::now() + OVERFLOW_REUSE_BACKOFF);
    }

    /// 清除无焦点复用退避（供显式刷新或紧急通知事件立即重查）。
    pub fn clear_overflow_reuse_backoff(&self) {
        *self.overflow_reuse_backoff_until.lock().unwrap_or_else(|error| error.into_inner()) = None;
    }

    /// 判断溢出面板是否已过冷却期，允许后台按需初始化（不提前写入冷却时间）。
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn can_initialize_overflow(&self) -> bool {
        let last = self.last_overflow_initialization.lock().unwrap_or_else(|error| error.into_inner());
        last.is_none_or(|time| time.elapsed() >= OVERFLOW_INIT_COOLDOWN)
    }

    /// 记录一次未被取消的溢出面板初始化尝试，限制后续后台借用焦点的频率。
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn mark_overflow_initialized(&self) {
        let mut last = self.last_overflow_initialization.lock().unwrap_or_else(|error| error.into_inner());
        *last = Some(Instant::now());
    }

    pub(crate) fn remember_invoked_window(&self, id: u64, handle: isize, pid: u32) {
        let hwnd = HWND(handle as *mut _);
        // 原生菜单可以与应用窗口共用一个进程。只记录实际可见的普通窗口。
        if !unsafe { IsWindowVisible(hwnd).as_bool() } || !crate::monitor::is_restorable_app_window(hwnd) {
            return;
        }
        self.invoked_windows.lock().unwrap_or_else(|error| error.into_inner()).insert(id, (handle, pid));
    }

    /// 只返回上次确认过且仍属于同一进程的窗口，供顶部栏跳过原生面板。
    pub fn invoked_window(&self, id: u64) -> Option<(HWND, u32)> {
        let (handle, pid) = self.invoked_windows.lock().unwrap_or_else(|error| error.into_inner()).get(&id).copied()?;
        let hwnd = HWND(handle as *mut _);
        (crate::taskbar::window_pid(hwnd) == pid && crate::monitor::is_restorable_app_window(hwnd)).then_some((hwnd, pid))
    }

    fn sync_active_ids(&self, active_ids: &HashSet<u64>) {
        let prev = {
            let mut guard = self.active_reg_ids.lock().unwrap_or_else(|error| error.into_inner());
            std::mem::replace(&mut *guard, active_ids.clone())
        };
        let disappeared: Vec<u64> = prev.difference(active_ids).copied().collect();
        if disappeared.is_empty() {
            return;
        }
        self.invoked_windows.lock().unwrap_or_else(|error| error.into_inner())
            .retain(|id, _| active_ids.contains(id));
        // 已退出应用的注册项再次启动时，解除旧 Live 锁并清理快照哈希，允许重新拉取最新注册快照与实时画面
        let mut hashes = self.snapshot_hashes.lock().unwrap_or_else(|error| error.into_inner());
        let mut map = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        let mut flashes = self.flashes.lock().unwrap_or_else(|error| error.into_inner());
        for id in disappeared {
            hashes.remove(&id);
            let key = format!("tray:{id}");
            flashes.remove(&key);
            if let Some(entry) = map.get_mut(&key) {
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
        let display = self.flashes.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(animation) = display.animations.get(key) {
            return Some(animation.frame(display.showing_alert).pixels.clone());
        }
        drop(display);
        self.get(key)
    }

    /// 判断指定图标当前是否正处于通知闪烁动画中。
    pub fn is_flashing(&self, key: &str) -> bool {
        self.flashes.lock().unwrap_or_else(|error| error.into_inner()).is_active(key)
    }

    /// 判断当前是否存在任意正在闪烁的通知图标。
    pub fn has_active_flashes(&self) -> bool {
        self.flashes.lock().unwrap_or_else(|error| error.into_inner()).has_active()
    }

    /// 原生采样只更新参与提醒的图标内容与有效期，相位由顶栏统一推进。
    fn update_flash_pattern(&self, key: &str, pattern: &FlashPattern) -> bool {
        let static_icon = self.inner.lock().unwrap_or_else(|error| error.into_inner())
            .get(key).map(|(px, _, _, _)| px.clone());
        self.flashes.lock().unwrap_or_else(|error| error.into_inner()).update(key, pattern, static_icon.as_ref())
    }

    /// 活跃闪烁图标在复查中只要观察到一次匹配原双帧的切换即可续命，保持既有相位不断闪。
    fn renew_flash_if_matches(&self, key: &str, prev: &FlashFrame, latest: &FlashFrame) -> bool {
        self.flashes.lock().unwrap_or_else(|error| error.into_inner()).renew_if_matches(key, prev, latest)
    }

    /// 停止单个图标的提醒，其余图标继续沿用当前节奏。
    fn finish_flash_sample(&self, key: &str) -> bool {
        self.stop_flash(key)
    }

    /// 供外部事件驱动停止单个托盘图标的闪烁提醒（如用户点击图标或切入应用前台窗口）。
    pub fn stop_flash(&self, key: &str) -> bool {
        self.flashes.lock().unwrap_or_else(|error| error.into_inner()).remove(key)
    }

    /// 为极少数仍留在溢出区、无法直接像素采样的固定项，通过外部 Shell 事件直接驱动闪烁提醒。
    pub fn trigger_external_flash(&self, key: &str) -> bool {
        if self.is_flashing(key) {
            return false;
        }
        let Some(icon) = self.get(key) else {
            return false;
        };
        let now = Instant::now();
        let icon_pixels = if icon.w == 32 && icon.h == 32 {
            icon
        } else {
            let Some(norm) = normalize_square(&icon, 32) else {
                return false;
            };
            norm
        };
        let blank = IconPixels { w: 32, h: 32, px: Arc::new(vec![0; 32 * 32 * 4]) };
        let icon_frame = FlashFrame {
            hash: fnv1a64(&icon_pixels.px),
            pixels: icon_pixels,
            since: now.checked_sub(Duration::from_millis(500)).unwrap_or(now),
            blank: false,
        };
        let blank_frame = FlashFrame {
            hash: fnv1a64(&blank.px),
            pixels: blank,
            since: now,
            blank: true,
        };
        let pattern = FlashPattern {
            latest: blank_frame,
            alternate: icon_frame,
            interval: Duration::from_millis(500),
        };
        self.update_flash_pattern(key, &pattern)
    }

    /// 清空所有闪烁状态（如 Explorer 重建后重置托盘动画与溢出窗口几何缓存）。
    pub fn clear_flashes(&self) -> bool {
        *self.last_overflow_rect.lock().unwrap_or_else(|error| error.into_inner()) = None;
        self.clear_overflow_reuse_backoff();
        self.flashes.lock().unwrap_or_else(|error| error.into_inner()).clear()
    }

    /// 返回整组下一次切换还需等待的毫秒数，以及本次是否需要重绘。
    pub fn advance_flash_frames(&self) -> (Option<u32>, bool) {
        self.flashes.lock().unwrap_or_else(|error| error.into_inner()).advance(Instant::now())
    }

    pub fn len(&self) -> usize {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).len()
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
            legacy_slot: None,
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
        assert!(sample.observe(flash_pixels(1), false, start).is_none());
        assert!(sample.observe(flash_pixels(2), false, start + Duration::from_millis(150)).is_none());
        assert!(sample.observe(flash_pixels(2), false, start + Duration::from_millis(300)).is_none());
        assert!(sample.confirmed(start + Duration::from_millis(300)).is_none());
        assert!(sample.observe(flash_pixels(1), false, start + Duration::from_millis(600)).is_some());
        let pattern = sample.confirmed(start + Duration::from_millis(600)).unwrap();
        assert_eq!(pattern.latest.pixels.px[0], 1);
        assert_eq!(pattern.alternate.pixels.px[0], 2);
        assert_eq!(pattern.interval, Duration::from_millis(450));
        // 同一画面持续超过一个预计的切换间隔时，采样结束便不再重放。
        let stopped = start + Duration::from_millis(1200);
        assert!(sample.observe(flash_pixels(1), false, stopped).is_none());
        assert!(sample.confirmed(stopped).is_none());
    }

    #[test]
    fn different_native_intervals_and_late_arrivals_share_the_same_phase() {
        let cache = TrayIconCache::default();
        let start = Instant::now();
        let before = |ms| start - Duration::from_millis(ms);
        let after = |ms| start + Duration::from_millis(ms);
        let advance = |now| cache.flashes.lock().unwrap().advance(now);
        let shown = |key| cache.displayed_icon(key).unwrap().px[0];

        // 第一项原生节奏每 300 ms 切换一次，普通相位使用原来的应用图标。
        cache.insert_live_if_changed("first", flash_pixels(1), 1);
        let mut first = FlashSample::default();
        first.observe(flash_pixels(2), false, before(600));
        first.observe(flash_pixels(1), false, before(300));
        assert!(cache.update_flash_pattern("first", first.observe(flash_pixels(2), false, start).unwrap()));
        assert_eq!(shown("first"), 2);
        assert_eq!(advance(after(500)), (Some(500), true));

        // 第二项在普通相位加入，原生节奏为 750 ms，空帧和第一项的默认图标共用相位。
        let mut second = FlashSample::default();
        second.observe(flash_pixels(0), true, before(900));
        second.observe(flash_pixels(3), false, before(150));
        assert!(cache.update_flash_pattern("second", second.observe(flash_pixels(0), true, after(600)).unwrap()));
        assert_eq!((shown("first"), shown("second")), (1, 0));
        assert_eq!(advance(after(999)), (Some(1), false));
        assert_eq!(advance(after(1000)), (Some(500), true));
        assert_eq!((shown("first"), shown("second")), (2, 3));

        // 新一轮采到相反顺序，仍沿用已有相位。单项停止时不重置整组时钟。
        assert!(!cache.update_flash_pattern("first", first.observe(flash_pixels(1), false, after(1100)).unwrap()));
        cache.insert_live_if_changed("first", flash_pixels(4), 2);
        assert!(cache.finish_flash_sample("first"));
        assert_eq!(shown("first"), 4);
        assert_eq!(advance(after(1500)), (Some(500), true));
        assert_eq!(shown("second"), 0);
        assert_eq!(advance(after(2000)), (Some(500), true));
        assert_eq!(shown("second"), 3);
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
    fn a_restarted_guid_icon_reclaims_the_old_slot_without_moving_the_surviving_uid() {
        let exe = r"C:\apps\example.exe";
        // WinDock 重启后只枚举到仍在运行的 UID 回调，它已在另外一个位置固定。
        let survivor = TrayItem { legacy_slot: Some((42, 99)), owner_pid: Some(10), ..registered_tray_item(exe, 42) };
        let replacement = registered_tray_item(exe, 55);
        let saved = ["tray:42", "neighbor", "tray:99"].map(String::from);
        let windows = [(10, 1), (20, 2)].into_iter().map(|(pid, handle)| WinInfo {
            hwnd: HWND(handle as *mut _), pid, exe: exe.to_lowercase(), exe_raw: exe.into(),
            title: "Example".into(), display_name: "Example".into(), minimized: true,
        }).collect();
        let apps = [RuntimeApp { key: exe.to_lowercase(), exe: exe.into(), label: "Example".into(), windows }];
        let mut items = [survivor.clone(), replacement.clone()];
        restore_legacy_pin_slots(&mut items, &saved, &apps);
        let pins = resolve_pinned_keys(&saved, &items);
        assert_eq!(pins, ["tray:55", "neighbor", "tray:99"]);
        assert_eq!(items[0].key, "tray:99");
        assert_eq!(items[0].registration, Some(42));
        assert_eq!(items[1].key, "tray:55");
        assert_eq!(items[1].uia_key.as_deref(), Some("tray:55"));
        assert_eq!(items[1].app_hwnds, [2]);

        // 两种退出顺序均从新的 Shell 快照重建，剩下的实例用已保存的键继续显示在顶栏。
        for (item, expected) in [(survivor.clone(), "tray:99"), (replacement.clone(), "tray:55")] {
            let mut remaining = [item];
            restore_legacy_pin_slots(&mut remaining, &pins, &[]);
            assert_eq!(remaining[0].key, expected);
            assert_eq!(resolve_pinned_keys(&pins, &remaining), pins);
            assert!(pins.contains(&remaining[0].key));
        }

        // 单独固定的兄弟实例保留自己的位置，原有空位等待原实例回来。
        let direct_pins = ["tray:42", "neighbor", "tray:99", "tray:55"].map(String::from);
        let mut already_pinned = [survivor.clone(), replacement.clone()];
        restore_legacy_pin_slots(&mut already_pinned, &direct_pins, &apps);
        assert_eq!(resolve_pinned_keys(&direct_pins, &already_pinned), direct_pins);

        // 多个 GUID 均可能接替时保留原键，避免把另一个实例移到原位置。
        let mut ambiguous = [survivor, replacement, registered_tray_item(exe, 56)];
        restore_legacy_pin_slots(&mut ambiguous, &saved, &apps);
        assert_eq!(ambiguous[1].key, "tray:55");
        assert!(ambiguous[1].app_hwnds.is_empty());
        assert_eq!(resolve_pinned_keys(&saved, &ambiguous), saved);
    }

    #[test]
    fn overflow_capture_requires_the_full_image_and_background_margin() {
        let surface = RECT { left: 200, top: 300, right: 500, bottom: 600 };
        let button = RECT { left: 220, top: 320, right: 300, bottom: 400 };
        let icon = RECT { left: 244, top: 344, right: 276, bottom: 376 };
        assert!(complete_overflow_icon_area(icon, button, surface).is_some());
        assert!(complete_overflow_icon_area(icon, RECT { top: 374, ..button }, surface).is_none());
        assert!(complete_overflow_icon_area(icon, button, RECT { bottom: 376, ..surface }).is_none());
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

        // QQ 两个实例可能均无提示文字。有实时独立槽位时仍能定位，单靠顺序时保留未匹配。
        let unnamed = ["", ""];
        let exact = HashMap::from([(10, rects[1]), (20, rects[0])]);
        assert_eq!(match_overflow_indices(&unnamed, &rects[..2], &[&r0, &r1], &exact, &learned), [Some(1), Some(0)]);
        assert_eq!(match_overflow_indices(&unnamed[..1], &rects[..1], &[&r0], &HashMap::new(), &learned), [None]);
    }

    #[test]
    fn snapshot_apply_drops_superseded_unbound_overflow_phantom() {
        let mut items = vec![TrayItem {
            key: tray_key("同步成功", 0),
            name: "同步成功".into(),
            native_tip: Some("同步成功".into()),
            uia_key: Some(tray_key("同步成功", 0)),
            registration: None,
            legacy_slot: None,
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
            legacy_slot: None,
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
            ..Default::default()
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

    #[test]
    fn flash_sample_marks_two_consecutive_visible_frames_as_stable_without_triggering_on_blank() {
        let start = Instant::now();
        let mut sample = FlashSample::default();
        let blank = flash_pixels(0);
        let icon_a = flash_pixels(10);
        let icon_b = flash_pixels(20);

        // 连续两帧空帧不触发稳定有效图标判定
        assert!(sample.observe(blank.clone(), true, start).is_none());
        assert!(!sample.is_stable_visible());
        assert!(sample.observe(blank, true, start + Duration::from_millis(125)).is_none());
        assert!(!sample.is_stable_visible());

        // 单帧有效画面尚未稳定，连续两拍相同有效画面立即判定稳定
        assert!(sample.observe(icon_a.clone(), false, start + Duration::from_millis(250)).is_none());
        assert!(!sample.is_stable_visible());
        assert!(sample.observe(icon_a.clone(), false, start + Duration::from_millis(375)).is_none());
        assert!(sample.is_stable_visible());

        // 图标切换到另一帧（闪烁或状态变更）时清除稳定标记，直到新画面连续两拍稳定
        assert!(sample.observe(icon_b.clone(), false, start + Duration::from_millis(500)).is_none());
        assert!(!sample.is_stable_visible());
        assert!(sample.observe(icon_b, false, start + Duration::from_millis(625)).is_none());
        assert!(sample.is_stable_visible());
    }

    #[test]
    fn overflow_initialization_cooldown_only_activates_after_explicit_mark() {
        let cache = TrayIconCache::default();
        assert!(cache.can_initialize_overflow());
        // 仅检查状态不会进入冷却（模拟被取消的初始化尝试）
        assert!(cache.can_initialize_overflow());
        cache.mark_overflow_initialized();
        assert!(!cache.can_initialize_overflow());
    }

    fn solid_icon_32(bgra: [u8; 4]) -> IconPixels {
        let mut px = vec![0u8; 32 * 32 * 4];
        for chunk in px.chunks_exact_mut(4) {
            chunk.copy_from_slice(&bgra);
        }
        IconPixels { w: 32, h: 32, px: Arc::new(px) }
    }

    #[test]
    fn flash_sample_tolerates_subtle_pixel_jitter_and_detects_small_badge() {
        let icon_a1 = solid_icon_32([30, 180, 60, 255]);
        let mut icon_a2 = icon_a1.clone();
        // 仅在 2 个边缘像素加入 3 个通道轻微抗锯齿抖动（总量远低于 1% 与 2048 阈值）
        let mut buf2 = (*icon_a2.px).clone();
        for idx in [0usize, 4usize] {
            buf2[idx] = buf2[idx].saturating_add(20);
            buf2[idx + 1] = buf2[idx + 1].saturating_sub(18);
            buf2[idx + 2] = buf2[idx + 2].saturating_add(16);
        }
        icon_a2.px = Arc::new(buf2);
        assert!(pixels_similar(&icon_a1, &icon_a2));

        // 4x4 红色未读角标（16 个像素大幅变色）必须被准确识别为不同帧
        let mut with_badge = (*icon_a1.px).clone();
        for y in 0..4usize {
            for x in 28..32usize {
                let i = (y * 32 + x) * 4;
                with_badge[i..i + 4].copy_from_slice(&[30, 30, 240, 255]);
            }
        }
        let icon_badge = IconPixels { w: 32, h: 32, px: Arc::new(with_badge) };
        assert!(!pixels_similar(&icon_a1, &icon_badge));

        // 验证 A1 -> Blank -> A2 在存在边缘微差时仍可稳定识别为完整闪烁周期
        let start = Instant::now();
        let blank = solid_icon_32([0, 0, 0, 0]);
        let mut sample = FlashSample::default();
        assert!(sample.observe(icon_a1.clone(), false, start).is_none());
        assert!(sample.observe(blank, true, start + Duration::from_millis(500)).is_none());
        // 即使先看到与 A1 仅有轻微像素抖动的 A2，也不会误判静止或丢失 A-B-A 模式
        let pattern = sample.observe(icon_a2, false, start + Duration::from_millis(1000));
        assert!(pattern.is_some());
        let mut check_stable = FlashSample::default();
        assert!(check_stable.observe(icon_a1.clone(), false, start).is_none());
        assert!(check_stable.observe(icon_a1, false, start + Duration::from_millis(125)).is_none());
        assert!(!check_stable.ever_changed);
    }

    #[test]
    fn slow_flash_and_quantized_interval_do_not_falsely_stop_animation() {
        let start = Instant::now();
        let icon_a = solid_icon_32([20, 160, 50, 255]);
        let icon_b = solid_icon_32([0, 0, 0, 0]);

        // 活跃闪烁图标在半周期前段（500ms、5 帧）未见切换，绝不误判停闪
        let mut holding = FlashSample::default();
        for tick in 0..=4u64 {
            holding.observe(icon_a.clone(), false, start + Duration::from_millis(tick * 125));
        }
        assert!(!holding.should_stop_flashing(start + Duration::from_millis(500)));

        // 连续静止超过 900ms 且有效帧数 >= 6 后才允许判定停闪
        for tick in 5..=8u64 {
            holding.observe(icon_a.clone(), false, start + Duration::from_millis(tick * 125));
        }
        assert!(holding.should_stop_flashing(start + Duration::from_millis(1000)));

        // 125ms 采样步长量化出短 interval 时，依靠最小保底确认窗口不会在同轮立刻失效
        let mut fast = FlashSample::default();
        assert!(fast.observe(icon_a.clone(), false, start).is_none());
        assert!(fast.observe(icon_b, true, start + Duration::from_millis(125)).is_none());
        let pattern = fast.observe(icon_a, false, start + Duration::from_millis(250)).unwrap();
        assert_eq!(pattern.interval, Duration::from_millis(125));
        assert!(fast.confirmed(start + Duration::from_millis(625)).is_some());
        assert!(fast.confirmed(start + Duration::from_millis(900)).is_none());
    }

    #[test]
    fn active_flash_renews_on_single_matching_transition_without_resetting_phase() {
        let cache = TrayIconCache::default();
        let key = "tray:1";
        let mut active = HashSet::new();
        active.insert(1);
        cache.sync_active_ids(&active);

        let icon_a = solid_icon_32([40, 180, 70, 255]);
        let mut icon_a_jitter = (*icon_a.px).clone();
        icon_a_jitter[0] = icon_a_jitter[0].saturating_add(25);
        let icon_a_jitter = IconPixels { w: 32, h: 32, px: Arc::new(icon_a_jitter) };
        let blank = solid_icon_32([0, 0, 0, 0]);
        cache.insert_live_if_changed(key, icon_a.clone(), 1);

        let start = Instant::now();
        let mut initial = FlashSample::default();
        initial.observe(icon_a.clone(), false, start);
        initial.observe(blank.clone(), true, start + Duration::from_millis(500));
        let pat = initial.observe(icon_a.clone(), false, start + Duration::from_millis(1000)).unwrap();
        assert!(cache.update_flash_pattern(key, pat));
        let initial_epoch = cache.flashes.lock().unwrap().epoch;
        let initial_showing_alert = cache.flashes.lock().unwrap().showing_alert;

        // 复查只采到一次 A'(微抖) -> 空帧 切换即可续命，且不重置相位起点、不互换 normal/alert
        let prev_frame = FlashFrame {
            pixels: icon_a_jitter.clone(),
            hash: fnv1a64(&icon_a_jitter.px),
            since: start + Duration::from_millis(2500),
            blank: false,
        };
        let next_frame = FlashFrame {
            pixels: blank.clone(),
            hash: fnv1a64(&blank.px),
            since: start + Duration::from_millis(3000),
            blank: true,
        };
        assert!(cache.renew_flash_if_matches(key, &prev_frame, &next_frame));
        {
            let guard = cache.flashes.lock().unwrap();
            assert_eq!(guard.epoch, initial_epoch);
            assert_eq!(guard.showing_alert, initial_showing_alert);
            let anim = guard.animations.get(key).unwrap();
            assert!(anim.normal.blank);
            assert!(!anim.alert.blank);
        }

        // 12 秒续命覆盖 10 秒时刻仍保持活跃；注册项注销后立即清除闪烁状态
        assert!(cache.flashes.lock().unwrap().advance(start + Duration::from_secs(10)).0.is_some());
        assert!(cache.is_flashing(key));
        cache.sync_active_ids(&HashSet::new());
        assert!(!cache.is_flashing(key));
    }

    #[test]
    fn fast_blank_pattern_triggers_immediately_and_starts_on_blank_phase() {
        let start = Instant::now();
        let icon_a = solid_icon_32([30, 175, 65, 255]);
        let blank = solid_icon_32([0, 0, 0, 0]);

        // 1. 已知图标从 实心 -> 空白，仅需 2 段即可触发 fast_blank_pattern，无需等第 3 段
        let mut s1 = FlashSample::default();
        assert!(s1.observe(icon_a.clone(), false, start).is_none());
        assert!(s1.fast_blank_pattern(true).is_none());
        assert!(s1.observe(blank.clone(), true, start + Duration::from_millis(125)).is_none());
        let p1 = s1.fast_blank_pattern(true).expect("图标转空白应立刻触发快路径");
        assert!(p1.latest.blank);
        assert!(!p1.alternate.blank);

        // 2. 空白 -> 实心：未知图标（冷启动）不误触发，已知图标立刻触发
        let mut s2 = FlashSample::default();
        assert!(s2.observe(blank.clone(), true, start).is_none());
        assert!(s2.observe(icon_a.clone(), false, start + Duration::from_millis(125)).is_none());
        assert!(s2.fast_blank_pattern(false).is_none());
        let p2 = s2.fast_blank_pattern(true).expect("已知图标从空白恢复应立刻触发快路径");
        assert!(!p2.latest.blank);
        assert!(p2.alternate.blank);

        // 3. FlashDisplay 新建空白型闪烁时首帧即进入空白相位（0ms 视觉反馈），500ms 后翻到亮图标
        let cache = TrayIconCache::default();
        let key = "tray:77";
        cache.insert_live_if_changed(key, icon_a.clone(), 1);
        let t0 = start + Duration::from_millis(125);
        assert!(cache.update_flash_pattern(key, &p1));
        assert!(cache.displayed_icon(key).unwrap().px == blank.px);
        assert_eq!(cache.flashes.lock().unwrap().advance(t0), (Some(500), false));
        assert_eq!(cache.flashes.lock().unwrap().advance(t0 + Duration::from_millis(500)), (Some(500), true));
        assert!(cache.displayed_icon(key).unwrap().px == icon_a.px);
    }

    #[test]
    fn registration_cache_reuses_fresh_entries_and_invalidates_on_demand() {
        let cache = TrayIconCache::default();
        let now = Instant::now();
        let entries: Arc<[Registration]> = Vec::new().into();
        *cache.registrations.lock().unwrap() = Some((42, 1, now, entries));

        assert!(cache.fresh_registrations_at(42, now + Duration::from_secs(2)).is_some());
        assert!(cache.fresh_registrations_at(99, now + Duration::from_secs(2)).is_none());
        assert!(cache.fresh_registrations_at(42, now + REGISTRATION_CACHE_TTL).is_none());

        cache.invalidate_registrations();
        assert!(cache.fresh_registrations_at(42, now).is_none());
    }

    #[test]
    fn background_overflow_never_invokes_chevron_and_validates_panel_buttons() {
        assert!(!allow_overflow_chevron_invoke(false));
        assert!(allow_overflow_chevron_invoke(true));

        let panel = RECT { left: 1000, top: 800, right: 1200, bottom: 960 };
        let inside = RECT { left: 1016, top: 820, right: 1056, bottom: 860 };
        let edge_tolerable = RECT { left: 997, top: 820, right: 1037, bottom: 860 };
        let outside = RECT { left: 900, top: 820, right: 940, bottom: 860 };
        let empty = RECT { left: 1016, top: 820, right: 1016, bottom: 860 };

        assert!(overflow_button_inside_panel(inside, panel));
        assert!(overflow_button_inside_panel(edge_tolerable, panel));
        assert!(!overflow_button_inside_panel(outside, panel));
        assert!(!overflow_button_inside_panel(empty, panel));
    }

    #[test]
    fn overflow_rect_cache_and_reuse_backoff_behave_consistently() {
        let cache = TrayIconCache::default();
        assert!(cache.last_overflow_rect().is_none());
        assert!(cache.can_reuse_overflow());

        // 过小/空壳矩形不记录，只有有效溢出面板尺寸才会被缓存
        cache.record_overflow_rect(RECT { left: 100, top: 100, right: 120, bottom: 120 });
        assert!(cache.last_overflow_rect().is_none());

        let valid = RECT { left: 1500, top: 820, right: 1800, bottom: 1000 };
        cache.record_overflow_rect(valid);
        assert_eq!(cache.last_overflow_rect(), Some(valid));

        // 复用失败进入退避期；显式清除或清理闪烁状态可立刻解除退避
        cache.note_overflow_reuse_failed();
        assert!(!cache.can_reuse_overflow());
        cache.clear_overflow_reuse_backoff();
        assert!(cache.can_reuse_overflow());

        cache.note_overflow_reuse_failed();
        assert!(!cache.can_reuse_overflow());
        cache.clear_flashes();
        assert!(cache.can_reuse_overflow());
        assert!(cache.last_overflow_rect().is_none());
    }

    #[test]
    fn tray_item_settings_id_and_external_flash_work_without_opening_overflow() {
        let base = TrayItem {
            key: "tray:100".into(),
            name: "WeChat".into(),
            native_tip: None,
            uia_key: Some("tray:100".into()),
            registration: Some(100),
            legacy_slot: None,
            legacy_keys: Vec::new(),
            overflow: true,
            app_exe: None,
            owner_pid: None,
            app_hwnds: Vec::new(),
        };
        // GUID / 单开项直接取 registration
        assert_eq!(base.settings_id(), Some(100));
        // 多开旧式 UID 实例优先取设置键 ID
        let multi = TrayItem {
            key: "tray:999".into(),
            uia_key: Some("tray:999".into()),
            registration: Some(999),
            legacy_slot: Some((200, 999)),
            ..base.clone()
        };
        assert_eq!(multi.settings_id(), Some(200));
        // 纯运行窗口项无设置键
        let window_only = TrayItem {
            key: "app:demo".into(),
            uia_key: None,
            registration: None,
            legacy_slot: None,
            ..base
        };
        assert_eq!(window_only.settings_id(), None);

        // 外部 Shell 事件驱动溢出项立刻切入空白相位闪烁，并支持点击/激活后停闪
        let cache = TrayIconCache::default();
        let key = "tray:100";
        assert!(!cache.trigger_external_flash(key));
        let icon = solid_icon_32([30, 175, 65, 255]);
        cache.insert_if_changed(key, icon.clone(), 1);
        assert!(cache.trigger_external_flash(key));
        assert!(cache.is_flashing(key));
        assert!(!cache.trigger_external_flash(key));
        assert!(cache.displayed_icon(key).unwrap().px.iter().all(|&b| b == 0));

        assert!(cache.stop_flash(key));
        assert!(!cache.is_flashing(key));
        assert_eq!(cache.displayed_icon(key).unwrap().px, icon.px);
    }
}
