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
    CUIAutomation8, IUIAutomation, IUIAutomation2, IUIAutomationElement, IUIAutomationElement3, IUIAutomationInvokePattern, TreeScope_Descendants,
    UIA_AutomationIdPropertyId, UIA_BoundingRectanglePropertyId, UIA_ButtonControlTypeId,
    UIA_ControlTypePropertyId, UIA_ImageControlTypeId, UIA_IsOffscreenPropertyId,
    UIA_InvokePatternId, UIA_NamePropertyId,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP, MOUSEINPUT,
    MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
    VIRTUAL_KEY, VK_B, VK_LWIN,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, CopyIcon, FindWindowExW, GetAncestor, GetClassLongPtrW, GetCursorPos,
    EnumWindows, GetForegroundWindow, GetWindowRect, IsIconic, IsWindow, IsWindowVisible, PostMessageW,
    SendMessageTimeoutW, SetForegroundWindow, ShowWindowAsync, WindowFromPoint, GA_ROOT, GCLP_HICON,
    GCLP_HICONSM, HICON, ICON_BIG, ICON_SMALL, ICON_SMALL2, PW_RENDERFULLCONTENT, SMTO_ABORTIFHUNG,
    SW_SHOWNOACTIVATE, WM_GETICON,
};
use windows::Win32::Graphics::Gdi::{RedrawWindow, RDW_ALLCHILDREN, RDW_INVALIDATE};

use crate::ui::{DibTarget, IconPixels};
use crate::win32::fnv1a64;
use crate::taskbar::{canonical_exe_lower, is_process_elevated, primary_taskbar, TrayPeek};
use super::tray_popup::{self, CancelSignal, CoverContext, CursorMove, DesktopCover, MenuPlacement};
use super::tray_registry::{self, Registration};

pub const WM_APP_TRAY_ITEMS: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 31;
pub const WM_APP_TRAY_ICONS_CHANGED: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 56;
pub const WM_APP_TRAY_INVOKED: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 57;
pub const WM_APP_TRAY_SEED: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 58;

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
    /// 应用静态资源的共享缓存键，独立于用来匹配托盘归属的映像路径。
    pub app_icon_key: Option<String>,
    /// 已确认的回调窗口进程。GUID 图标不一定能从 Shell 查询到进程。
    pub owner_pid: Option<u32>,
    pub app_hwnds: Vec<isize>,
    /// 注册项的回调窗口句柄（旧式 UID 图标），用于区分同名多开实例。
    pub callback_hwnd: Option<isize>,
    /// 注册项的图标 UID（旧式 UID 图标）。
    pub callback_uid: Option<u32>,
    /// 注册项归属的全部进程（GUID 图标可能是多进程）。
    pub owner_pids: Vec<u32>,
}

impl TrayItem {
    /// 该实例是否精确归属指定窗口（回调窗口或已确认的应用窗口）。
    pub fn belongs_to_hwnd(&self, hwnd: isize) -> bool {
        self.callback_hwnd == Some(hwnd) || self.app_hwnds.contains(&hwnd)
    }
}

/// 托盘各视图共用像素优先级，只有原生与窗口图标都缺失时才读应用的静态资源。
pub fn shelf_icon_pixels(
    item: &TrayItem,
    app_icons: &crate::dock::icons::IconCache,
    tray_icons: &TrayIconCache,
) -> Option<IconPixels> {
    item.uia_key.as_deref().and_then(|key| tray_icons.get(key))
        .or_else(|| tray_icons.get(&format!("win:{}", item.key)))
        .or_else(|| tray_icons.get(&item.key))
        .or_else(|| {
            let key = item.app_icon_key.as_deref()?;
            app_icons.pixels(key, crate::dock::icons::DOCK_ICON_SRC_SIZE)
        })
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

/// 先在所有注册项中判定唯一归属，调用方再检查是否固定，避免把折叠区实例的提醒送到固定项。
pub(crate) fn resolve_attention_owner(
    items: &[TrayItem],
    pid: u32,
    hwnd: Option<isize>,
    exe: impl FnOnce() -> String,
) -> Option<&TrayItem> {
    let registered = || items.iter().filter(|item| item.registration.is_some());
    if let Some(hwnd) = hwnd {
        let mut exact = registered().filter(|item| {
            item.owner_pid.is_none_or(|owner| owner == pid) && item.belongs_to_hwnd(hwnd)
        });
        if let Some(item) = exact.next().filter(|_| exact.next().is_none()) {
            return Some(item);
        }
    }
    let mut exact = registered().filter(|item| item.owner_pid == Some(pid));
    if let Some(item) = exact.next() {
        return exact.next().is_none().then_some(item);
    }
    let mut owners = registered().filter(|item| item.owner_pid.is_none() && item.owner_pids.contains(&pid));
    if let Some(item) = owners.next() {
        return owners.next().is_none().then_some(item);
    }
    let exe = exe();
    if exe.is_empty() {
        return None;
    }
    let mut matches = registered().filter(|item| {
        item.app_exe.as_deref().is_some_and(|path| canonical_exe_lower(path) == exe)
    });
    // 已知属于其他进程的图标不能只凭相同 exe 冒领事件。
    matches.next().filter(|item| {
        item.owner_pid.is_none() && item.owner_pids.is_empty() && matches.next().is_none()
    })
}

/// 原生托盘只有唯一入口时，允许跟踪同一安装目录中的主程序和托盘辅助进程。
pub(crate) fn tray_entry_is_unique(item: &TrayItem, entries: &[TrayItem]) -> bool {
    let (Some(id), Some(exe)) = (item.registration, item.app_exe.as_deref()) else { return false };
    let exe = canonical_exe_lower(exe);
    !exe.is_empty() && entries.iter().any(|entry| entry.registration == Some(id))
        && !entries.iter().any(|other| {
        other.registration.is_some_and(|other_id| other_id != id)
            && other.app_exe.as_deref().is_some_and(|path| {
                let path = canonical_exe_lower(path);
                path == exe || tray_popup::same_app_bundle(&path, &exe)
            })
    })
}

/// 同一个进程可注册多个图标，此时只有前后窗口差异或此前确认的句柄能区分具体入口。
pub(crate) fn tray_owner_is_shared(item: &TrayItem, entries: &[TrayItem]) -> bool {
    let Some(owner) = item.owner_pid.or_else(|| {
        (item.owner_pids.len() == 1).then(|| item.owner_pids[0])
    }) else { return false };
    entries.iter().any(|other| {
        other.registration.is_some() && other.registration != item.registration
            && (other.owner_pid == Some(owner)
                || (other.owner_pid.is_none() && other.owner_pids.contains(&owner)))
    })
}

/// 按实时 PID 验证窗口归属。多个原生入口并存时仅允许明确的实例关联。
pub(crate) fn tray_owns_window(item: &TrayItem, pid: u32, exe: &str, unique_entry: bool) -> bool {
    if pid == 0 {
        return false;
    }
    if item.owner_pid == Some(pid) || (item.owner_pid.is_none() && item.owner_pids.as_slice() == [pid]) {
        return true;
    }
    if exe.is_empty() || (!unique_entry && item.registration.is_some()) {
        return false;
    }
    item.app_exe.as_deref().is_some_and(|path| {
        let path = canonical_exe_lower(path);
        path == exe || (unique_entry && !path.is_empty() && tray_popup::same_app_bundle(&path, exe))
    })
}

/// 去掉提示文字里的状态前后缀，只保留应用基础名。
pub(crate) fn stable_tray_base_name(name: &str) -> &str {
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
    // 主界面可能在安装目录下的子模块中。只合并同一安装树内名称相符、双向唯一的窗口和托盘入口。
    // 共享目录、多个同名实例和已有独立托盘的主程序均保留各自入口。
    let mut companions = HashMap::new();
    for app in apps.iter().filter(|app| !app.key.is_empty() && !registered_paths.contains(&app.key)) {
        let label = app.label.trim().to_lowercase();
        if label.chars().count() < 2 {
            continue;
        }
        let mut candidates = uia_items.iter().filter(|tray| {
            tray.registration.is_some() && tray.name.trim().to_lowercase().starts_with(&label)
                && tray.app_exe.as_deref().is_some_and(|exe| tray_popup::same_app_bundle(&canonical_exe_lower(exe), &app.key))
        });
        if let Some(tray) = candidates.next().filter(|tray| candidates.next().is_none() && tray_entry_is_unique(tray, uia_items)) {
            companions.entry(&tray.key).and_modify(|slot| *slot = None).or_insert(Some(app));
        }
    }
    let mut icons_by_pid = HashMap::new();
    for pid in uia_items.iter().filter(|item| item.app_exe.is_some()).filter_map(|item| item.owner_pid) {
        *icons_by_pid.entry(pid).or_insert(0) += 1;
    }
    let mut items: Vec<_> = apps.iter().filter(|app| {
        !app.key.is_empty() && !registered_paths.contains(&canonical_exe_lower(&app.exe))
            && !companions.values().flatten().any(|other| other.key == app.key)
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
        app_icon_key: Some(app.icon_key()),
        owner_pid: None,
        app_hwnds: app.windows.iter().map(|w| w.hwnd.0 as isize).collect(),
        callback_hwnd: None,
        callback_uid: None,
        owner_pids: Vec::new(),
    }).collect();
    let app_count = items.len();
    for tray in uia_items {
        if tray.registration.is_some() {
            // 只有进程和图标可以一一对应时才切换应用窗口，其他情况交给原生按钮处理。
            let mut item = tray.clone();
            if let (Some(pid), Some(exe)) = (tray.owner_pid.filter(|pid| icons_by_pid.get(pid) == Some(&1)), tray.app_exe.as_deref()) {
                let exe = canonical_exe_lower(exe);
                if let Some(app) = apps.iter().find(|app| app.key == exe) {
                    item.app_hwnds.extend(app.windows.iter().filter(|window| window.pid == pid)
                        .map(|window| window.hwnd.0 as isize));
                    if !item.app_hwnds.is_empty() {
                        item.app_icon_key = Some(app.icon_key());
                    }
                }
            }
            if let Some(Some(app)) = companions.get(&tray.key) {
                // 保留原生回调和菜单身份，同时让原先固定的窗口键跟随托盘入口。
                item.legacy_keys.push(format!("app:{}", app.key));
                item.app_hwnds.extend(app.windows.iter().map(|window| window.hwnd.0 as isize));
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
    pub(crate) generation: u64,
    icons_changed: bool,
    /// 本轮刷新是否因取消信号提前中止。
    pub(crate) canceled: bool,
    /// 本轮是否完成过溢出面板的稳定抓图。
    pub(crate) overflow_captured: bool,
    /// 本轮确实抓到、位置也经过复核的注册图标及其原生控件身份。
    pub(crate) attention_samples: HashMap<String, Vec<i32>>,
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
                            legacy_slot: fallback.legacy_slot,
                            // 实例身份必须跟随注册项刷新，否则多开实例会沿用上一轮的错误归属。
                            callback_hwnd: fallback.callback_hwnd, callback_uid: fallback.callback_uid,
                            owner_pids: fallback.owner_pids.clone(), app_exe: fallback.app_exe.clone(),
                            app_icon_key: fallback.app_icon_key.clone(), ..old.clone() })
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
    Native(TrayItem, Option<TrayActivation>),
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


/// 托盘回调后新显示的窗口，等借用归还后再决定是否切到前台。
pub struct TrayActivation {
    handle: isize,
    pid: u32,
    previous_foreground: isize,
    explorer_pid: u32,
    input_tick: u32,
}

impl TrayActivation {
    pub fn apply(self, input_unchanged: Option<bool>) {
        let hwnd = HWND(self.handle as *mut _);
        let active = unsafe { GetForegroundWindow() };
        let explorer_handoff = crate::taskbar::window_pid(active) == self.explorer_pid
            && crate::monitor::is_transient_tray_or_popup_class(&crate::win32::class_name(active));
        // 钩子不可用时退回保守的会话输入检查。
        if !input_unchanged.unwrap_or_else(|| tray_popup::last_input_tick() == Some(self.input_tick))
            || (active.0 as isize != self.previous_foreground && !active.0.is_null() && !explorer_handoff)
            || crate::taskbar::window_pid(hwnd) != self.pid
            || !visible_interactive_app_window(hwnd)
        {
            return;
        }
        crate::dock::items::activate_visible_window(hwnd);
    }
}

pub struct TrayRefreshRequest {
    /// 仅首屏接续注册扫描时复用实例身份，位置始终向 Explorer 实时核对。
    pub seed_generation: Option<u64>,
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
    /// 元素实例身份，用于提醒事件精确区分同名多开实例。
    runtime_id: Vec<i32>,
    attention_sampled: bool,
}

const OVERFLOW_CLASSES: &[&str] = &["TopLevelWindowForOverflowXamlIsland", "NotifyIconOverflowWindow", "Xaml_WindowedPopupClass"];
/// 抓图前判定目标窗口是否在响应的探活超时。
const PRINT_PROBE_TIMEOUT_MS: u32 = 120;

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
        let uia: IUIAutomation = CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER).ok()?;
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
            read_registrations(tray, &cache, generation, || false, None)
        }).flatten();
        post_result(HWND(target as *mut _), WM_APP_TRAY_SEED, TraySnapshot {
            registered: registrations_as_items(registered.as_deref()),
            generation, ..Default::default()
        });
    }).is_ok()
}

/// 同步原生图标。需要实时图像时，在静止画面的遮罩后借用任务栏。
pub fn spawn_refresh(target: HWND, cache: Arc<TrayIconCache>, request: TrayRefreshRequest) -> bool {
    if IN_FLIGHT.swap(true, Ordering::SeqCst) {
        return false;
    }
    let target = target.0 as isize;
    let spawn = thread::Builder::new().name("tray-uia".into()).spawn(move || {
        let TrayRefreshRequest { seed_generation, peek, cancel, overflow: read_overflow, pinned, cover: cover_ctx } = request;
        let stop = || cancel.is_canceled();
        let generation = bump_generation();
        let snapshot = with_uia(|uia| {
            let Some(tray) = primary_taskbar() else { return TraySnapshot::default() };
            let tray_pid = crate::taskbar::window_pid(tray);
            // 常规周期轮询复用 4 秒内的新鲜注册快照，避免每轮重复遍历全桌面进程与 WIC 解码
            let registered = if !read_overflow {
                seed_generation.and_then(|generation| cache.seed_registrations(tray_pid, generation))
                    .or_else(|| cache.fresh_registrations(tray_pid))
            } else {
                None
            }
            .or_else(|| read_registrations_within(tray, &cache, generation, REFRESH_SCAN_TIMEOUT, &cancel));
            if stop() {
                return TraySnapshot { canceled: true, ..Default::default() };
            }
            if peek.is_none() && !surface_on_screen(tray) && !read_overflow {
                // 隐藏时没有可用的桌面像素。保留已有图标关联，并同步应用提交到 Shell 的注册快照。
                return TraySnapshot {
                    registered: registrations_as_items(registered.as_deref()),
                    generation,
                    ..Default::default()
                };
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
                            false,
                            |main, _| stop() || main.is_some_and(|buttons| !buttons.is_empty()),
                        )
                    } else {
                        scan_buttons(uia, tray, false)
                    }
                } else {
                    scan_buttons(uia, tray, false)
                }
            } else {
                let (mut main, mut overflow) = scan_buttons(uia, tray, false);
                if !stop() && main.as_ref().is_none_or(Vec::is_empty) {
                    if let Some(cover) = reveal.as_ref().and_then(|display| display.cover.as_ref()) {
                        if cover.wake_without_focus() {
                            (main, overflow) = wait_for_buttons(
                                uia,
                                tray,
                                Duration::from_millis(1000),
                                Some(&cancel),
                                false,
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
            // 借用被隐藏的任务栏时走 PrintWindow，它对尚未重绘的窗口会返回上一帧。
            // 抓图前强制重绘并等待合成，避免顶部栏长期停留在旧画面。
            if covered {
                unsafe {
                    let _ = RedrawWindow(
                        tray,
                        None,
                        None,
                        RDW_INVALIDATE | RDW_ALLCHILDREN,
                    );
                    let _ = DwmFlush();
                }
                // 分片等待并响应取消信号，避免遮罩长时间悬挂。
                for _ in 0..4 {
                    if cancel.wait_timeout(Duration::from_millis(10)) {
                        break;
                    }
                }
                unsafe {
                    let _ = DwmFlush();
                }
            }
            let overflow_win = overflow.as_ref().and_then(|_| overflow_window(tray, true));
            let mut snapshot = collect_snapshot(
                uia,
                main.as_deref_mut(),
                overflow.as_deref_mut(),
                overflow_win,
                &cache,
                generation,
                covered,
                registered.as_deref(),
            );
            // 后台周期轮询绝不再借用/展开原生折叠面板，仅显式刷新时才允许读取未打开的溢出面板
            if read_overflow && overflow.as_ref().is_none_or(Vec::is_empty) && !stop() {
                if let Some((_popup, buttons, overflow_captured, live_changed)) = read_hidden_overflow(
                    uia, tray, registered.as_deref(), &cache, generation, cover_ctx, &cancel, read_overflow,
                )
                {
                    snapshot.overflow_captured |= overflow_captured;
                    snapshot.icons_changed |= live_changed;
                    snapshot.overflow = Some(buttons.iter().map(|button| button.item.clone()).collect());
                    overflow = Some(buttons);
                }
            }
            if !stop() {
                publish_attention_targets(main.as_deref(), overflow.as_deref(), &pinned);
                snapshot.attention_samples = main.iter().chain(overflow.iter()).flatten()
                    .filter(|button| button.attention_sampled && pinned.contains(&button.item.key))
                    .map(|button| (button.item.key.clone(), button.runtime_id.clone()))
                    .collect();
            }
            if stop() {
                snapshot.canceled = true;
            }
            snapshot
        }).unwrap_or_else(|| TraySnapshot { canceled: stop(), ..Default::default() });
        IN_FLIGHT.store(false, Ordering::SeqCst);
        post_result(HWND(target as *mut _), WM_APP_TRAY_ITEMS, (cancel, snapshot));
    });
    if spawn.is_err() {
        IN_FLIGHT.store(false, Ordering::SeqCst);
    }
    spawn.is_ok()
}

/// 单次托盘点击的总时长上限：超出后不再探索溢出面板等慢路径，按当前最优候选派发。
const CLICK_BUDGET: Duration = Duration::from_millis(1500);
/// 单阶段耗时超过该值才写日志，避免正常点击刷屏。
const CLICK_STAGE_LOG_MS: u128 = 200;
/// 整次点击耗时超过该值才写日志。
const CLICK_TOTAL_LOG_MS: u128 = 800;

/// 记录点击阶段耗时：只有超过阈值才落盘，用于定位残余慢点而不刷屏。
fn log_click_stage(stage: &str, elapsed: Duration) {
    if elapsed.as_millis() > CLICK_STAGE_LOG_MS {
        crate::log::log(&format!("托盘点击阶段 {stage} 耗时 {}ms", elapsed.as_millis()));
    }
}

/// 按刚刚扫描到的原生按钮执行点击，并把临时显示期间看到的图标同步给顶部栏。
pub fn spawn_invocation(
    target: HWND,
    request: TrayTarget,
    anchor: Option<RECT>,
    peek: Option<TrayPeek>,
    cache: Arc<TrayIconCache>,
    cover: CoverContext,
    cancel: Arc<CancelSignal>,
) -> bool {
    let target = target.0 as isize;
    thread::Builder::new().name("tray-click".into()).spawn(move || {
        let started = Instant::now();
        let result = match request {
            TrayTarget::Shelf(item) => invoke_item(item, anchor, peek, &cache, cover, None, &cancel),
            TrayTarget::Dock { exe, recent_window } => {
                invoke_dock_tray(&exe, recent_window, peek, &cache, cover, &cancel)
            }
        };
        let elapsed = started.elapsed();
        if elapsed.as_millis() > CLICK_TOTAL_LOG_MS {
            crate::log::log(&format!("托盘点击总耗时 {}ms", elapsed.as_millis()));
        }
        post_result(HWND(target as *mut _), WM_APP_TRAY_INVOKED, (cancel, result));
    }).is_ok()
}

/// Dock 的后台检查无需先显示任务栏。只有确认存在原生图标时才借用任务栏执行点击。
fn invoke_dock_tray(
    exe: &str, recent: Option<(isize, u32)>, peek: Option<TrayPeek>, cache: &Arc<TrayIconCache>, cover: CoverContext,
    cancel: &Arc<CancelSignal>,
) -> TrayInvocation {
    let generation = bump_generation();
    // Dock 侧必须先确认存在原生图标才能点击；扫描限时等待，超时按"无注册项"处理而不是卡住。
    let scan_started = Instant::now();
    let registered = primary_taskbar()
                .and_then(|tray| {
            cache.fresh_registrations(crate::taskbar::window_pid(tray))
                .or_else(|| read_registrations_within(tray, cache, generation, CLICK_SCAN_TIMEOUT, cancel))
        });
    log_click_stage("注册扫描", scan_started.elapsed());
    let snapshot = TraySnapshot { registered: registrations_as_items(registered.as_deref()), generation, ..Default::default() };
    let entries = snapshot.registered.as_deref();
    let item = entries.and_then(|entries| select_registered_item(entries, exe, recent.map(|(_, pid)| pid)));
    if cancel.is_canceled() {
        return TrayInvocation { outcome: TrayOutcome::Unavailable, snapshot, menu: None };
    }
    // 托盘注册无法区分多开实例时，只还原此前真实使用过的同一进程窗口。
    // 没有托盘的应用也可以从 Dock 恢复此前记录的隐藏窗口。
    if let Some((handle, pid)) = recent {
        let hwnd = HWND(handle as *mut _);
        let ambiguous = item.is_none() || (item.is_some_and(|item| item.owner_pid != Some(pid))
            && entries.is_some_and(|entries| entries.iter().filter(|other| other.app_exe.as_deref()
                .is_some_and(|path| canonical_exe_lower(path) == exe)).count() > 1));
        if ambiguous
            && crate::taskbar::window_pid(hwnd) == pid
            && crate::taskbar::process_image(pid) == exe
            && crate::monitor::is_restorable_app_window(hwnd)
            && !unsafe { IsWindowVisible(hwnd).as_bool() }
        {
            return TrayInvocation { outcome: TrayOutcome::DockHiddenWindow(handle, pid), snapshot, menu: None };
        }
    }
    let Some(item) = item else {
        let outcome = if entries.is_some() { TrayOutcome::DockWithoutTray } else { TrayOutcome::Unavailable };
        return TrayInvocation { outcome, snapshot, menu: None };
    };
    invoke_item(item.clone(), None, peek, cache, cover, registered, cancel)
}

/// 普通窗口由 Dock 管理，原生图标始终交由 Explorer 派发。
fn invoke_item(
    item: TrayItem, anchor: Option<RECT>, peek: Option<TrayPeek>, cache: &Arc<TrayIconCache>,
    cover: CoverContext, registered: Option<Arc<[Registration]>>, cancel: &Arc<CancelSignal>,
) -> TrayInvocation {
    if item.uia_key.is_none() {
        return TrayInvocation { outcome: TrayOutcome::Window(item), snapshot: TraySnapshot::default(), menu: None };
    }
    let (snapshot, menu, activation) = with_uia(|uia| invoke(uia, &item, anchor, peek, cache, cover, registered, cancel))
        .unwrap_or_default();
    TrayInvocation { outcome: TrayOutcome::Native(item, activation), snapshot, menu }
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
        // 退出过程中不再借用任务栏：否则后台线程会在还原之后又把任务栏显示出来并留下遮罩。
        if crate::taskbar::is_exiting() {
            return None;
        }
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
            cover.hide_borrowed_on_cancel(move || {
                borrowed.set_visible(false)
            });
        }
        Some(Self { peek, cover, overflow_cover: None, opened_overflow: None })
    }
}

impl Drop for TrayReveal {
    fn drop(&mut self) {
        // 借用撤销后显隐已由 TaskbarController 接管，旧线程只能退出。
        let hidden = self.peek.set_visible(false);

        if let Some(opened) = self.opened_overflow.filter(|_| hidden) {
            crate::taskbar::hide_window(opened);
        }
        wait_until(|| {
            (!hidden || !crate::taskbar::is_visible(self.peek.hwnd()))
                && (!hidden || self.opened_overflow.is_none_or(|hwnd| !crate::taskbar::is_visible(hwnd)))
        });
        if self.cover.is_some() {
            unsafe { let _ = DwmFlush(); }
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

/// 提醒事件订阅需要覆盖的托盘窗口：主任务栏与溢出面板（隐藏时也要订阅）。
pub(crate) fn attention_roots() -> Vec<HWND> {
    let mut roots = Vec::new();
    if let Some(tray) = primary_taskbar() {
        roots.push(tray);
        if let Some(overflow) = overflow_window(tray, false) {
            roots.push(overflow);
        }
    }
    roots
}

/// 把已固定图标的原生按钮发布给提醒子系统，用于把 UIA 事件定位到具体条目。
fn publish_attention_targets(
    main: Option<&[NativeButton]>,
    overflow: Option<&[NativeButton]>,
    pinned: &HashSet<String>,
) {
    let targets = main
        .into_iter()
        .chain(overflow)
        .flatten()
        .filter(|button| button.item.registration.is_some() && pinned.contains(&button.item.key))
        .map(|button| crate::attention::Target {
            key: button.item.key.clone(),
            runtime_id: button.runtime_id.clone(),
        })
        .collect();
    crate::attention::update_targets(targets);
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
///
/// `for_click` 为真时只读取点击必需的属性，跳过抓图与提醒用的 `Image` 子树与 runtime ID：
/// 这些都是跨进程往返，Explorer 繁忙时会逐个阻塞，点击路径不需要它们。
fn scan_buttons(uia: &IUIAutomation, tray: HWND, for_click: bool) -> (Option<Vec<NativeButton>>, Option<Vec<NativeButton>>) {
    let mut ordinals = HashMap::new();
    let main = surface_on_screen(tray).then(|| enumerate_surface(uia, tray, false, &mut ordinals, for_click)).flatten();
    let overflow = overflow_window(tray, true).and_then(|hwnd| enumerate_surface(uia, hwnd, true, &mut ordinals, for_click));
    (main, overflow)
}

/// 任务栏的位置可能已更新，但 XAML 子树仍在加载。等实际通知项出现后再决定是否切换到溢出区。
fn wait_for_buttons(
    uia: &IUIAutomation,
    tray: HWND,
    timeout: Duration,
    cancel: Option<&CancelSignal>,
    for_click: bool,
    ready: impl Fn(Option<&[NativeButton]>, Option<&[NativeButton]>) -> bool,
) -> (Option<Vec<NativeButton>>, Option<Vec<NativeButton>>) {
    let deadline = Instant::now() + timeout;
    loop {
        let buttons = scan_buttons(uia, tray, for_click);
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
    for_click: bool,
) -> Option<Vec<NativeButton>> {
    unsafe {
        let root = uia.ElementFromHandle(hwnd).ok()?;
        let notify_id = uia.CreatePropertyCondition(UIA_AutomationIdPropertyId, &VARIANT::from("NotifyItemIcon")).ok()?;
        // 一次跨进程读取返回整个按钮列表与定位属性，避免每个按钮单独查询三次。
        let properties = uia.CreateCacheRequest().ok()?;
        for property in [UIA_NamePropertyId, UIA_IsOffscreenPropertyId, UIA_BoundingRectanglePropertyId] {
            properties.AddProperty(property).ok()?;
        }
        let mut buttons = root.FindAllBuildCache(TreeScope_Descendants, &notify_id, &properties).ok()?;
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
                buttons = root.FindAllBuildCache(TreeScope_Descendants, &condition, &properties).ok()?;
            }
        }

        let image_cond = uia.CreatePropertyCondition(UIA_ControlTypePropertyId, &VARIANT::from(UIA_ImageControlTypeId.0)).ok()?;
        let mut items = Vec::new();
        for i in 0..buttons.Length().ok()? {
            let Ok(element) = buttons.GetElement(i) else { continue };
            let name = element.CachedName().unwrap_or_default().to_string();
            let lower_name = name.to_lowercase();
            // QQ 等应用可能未提供提示文字，仍需保留其控件以便按原生槽位注册。
            if lower_name.contains("windock")
                || element.CachedIsOffscreen().map_or(true, |hidden| hidden.as_bool())
            {
                continue;
            }
            let button_rect = element.CachedBoundingRectangle().unwrap_or_default();
            if button_rect.right <= button_rect.left || button_rect.bottom <= button_rect.top {
                continue;
            }
            // 高 DPI 下按钮远大于图标。只采样其中的 Image，旧工具栏按钮则使用自身范围。
            // 点击路径不需要抓图范围，省掉这次跨进程子树查询。
            let image_rect = if for_click {
                button_rect
            } else {
                element.FindFirst(TreeScope_Descendants, &image_cond)
                    .and_then(|image| image.CurrentBoundingRectangle()).unwrap_or(button_rect)
            };
            let base = stable_tray_base_name(&name).to_string();
            let ordinal = ordinals.entry(base).or_default();
            let key = tray_key(&name, *ordinal);
            *ordinal += 1;
            // runtime ID 供提醒事件区分同名多开实例，点击路径不需要，同样省掉一次跨进程读取。
            let runtime_id = if for_click { Vec::new() } else { crate::attention::element_runtime_id(&element) };
            let item = TrayItem { key: key.clone(), native_tip: Some(name.clone()), name, uia_key: Some(key), registration: None, legacy_slot: None, legacy_keys: Vec::new(),
                overflow, app_exe: None, app_icon_key: None, owner_pid: None, app_hwnds: Vec::new(),
                callback_hwnd: None, callback_uid: None, owner_pids: Vec::new() };
            items.push(NativeButton { item, element, root: hwnd, button_rect, image_rect, owner_pids: Vec::new(), runtime_id, attention_sampled: false });
        }
        Some(items)
    }
}

fn registration_item(entry: &Registration) -> TrayItem {
    let key = entry.key();
    let app_exe = (!entry.system()).then(|| entry.exe.clone());
    let app_icon_key = app_exe.as_deref().map(crate::dock::icons::running_image_key);
    let mut legacy_keys: Vec<_> = entry.names.iter().map(|name| tray_key(name, 0)).collect();
    if entry.id == entry.settings_id {
        if let Some(exe) = &app_exe {
            legacy_keys.push(format!("app:{}", canonical_exe_lower(exe)));
        }
    }
    let (callback_hwnd, callback_uid, _) = entry.identity;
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
        app_icon_key,
        owner_pid: entry.owner_pid,
        app_hwnds: Vec::new(),
        // 实例身份：同名多开实例靠回调窗口 + uid + 进程集合区分。
        callback_hwnd: (callback_hwnd != 0).then_some(callback_hwnd),
        callback_uid: (callback_hwnd != 0).then_some(callback_uid),
        owner_pids: entry.pids.clone(),
    }
}

fn read_registrations(
    tray: HWND,
    cache: &TrayIconCache,
    generation: u64,
    canceled: impl Fn() -> bool,
    windows_index: Option<&tray_registry::WindowIndex>,
) -> Option<Arc<[Registration]>> {
    let mut legacy_owners = cache.legacy_owners.lock().unwrap_or_else(|error| error.into_inner());
    let mut next_owners = legacy_owners.clone();
    let owned_index;
    let windows_index = match windows_index {
        Some(index) => index,
        None => {
            owned_index = tray_registry::WindowIndex::capture();
            &owned_index
        }
    };
    let mut registered = tray_registry::active_registrations(
        tray,
        windows_index,
        &mut next_owners,
        |id, snap_hash| cache.snapshot_unchanged(id, snap_hash),
        canceled,
    )?;
    *legacy_owners = next_owners;
    let active_ids: HashSet<u64> = registered.iter().map(|entry| entry.id).collect();
    cache.sync_active_ids(&active_ids);
    let mut icons_changed = false;
    for entry in &mut registered {
        let key = entry.key();
        if let Some(pixels) = entry.pixels.take() {
            icons_changed |= cache.insert_if_changed(&key, pixels, generation);
            if let Some(hash) = entry.snapshot_hash {
                cache.record_snapshot_hash(entry.id, hash, generation);
            }
        }
    }
    let registered: Arc<[Registration]> = registered.into();
    let mut latest = cache.registrations.lock().unwrap_or_else(|error| error.into_inner());
    if latest.as_ref().is_none_or(|(_, current, _, _)| *current <= generation) {
        *latest = Some((crate::taskbar::window_pid(tray), generation, Some(Instant::now()), registered.clone()));
    }
    drop(latest);
    // 扫描可能在调用者超时后才完成，图标变化仍要独立通知 UI，避免旧占位一直留在浮层。
    if icons_changed && cache.notify_window != 0 {
        unsafe {
            let target = HWND(cache.notify_window as *mut _);
            let _ = PostMessageW(target, WM_APP_TRAY_ICONS_CHANGED, WPARAM(0), LPARAM(0));
        }
    }
    Some(registered)
}

/// 点击线程等待注册扫描的上限：超时沿用缓存注册项继续派发。
const CLICK_SCAN_TIMEOUT: Duration = Duration::from_millis(800);
/// 后台采样等待注册扫描的上限。
const REFRESH_SCAN_TIMEOUT: Duration = Duration::from_millis(2000);
/// 点击线程构建窗口索引的上限。
const WINDOW_INDEX_TIMEOUT: Duration = Duration::from_millis(400);
/// 同一时刻只允许一个注册扫描在途，避免辅助线程堆积互相等锁。
static SCAN_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

/// 在限定时间内完成注册扫描；超时返回 `None`，调用方沿用缓存注册项继续派发点击。
///
/// 全量扫描会对每个注册项做跨进程 `Shell_NotifyIconGetRect`（最多 512 次），Explorer 繁忙时
/// 可能阻塞数秒到数十秒；直接在点击线程上执行会把整条点击链路拖死（实测曾导致点击排队 47 秒）。
/// 扫描放在辅助线程里跑：超时后调用方立刻放弃等待，扫描结果晚到仍会写入缓存。
fn read_registrations_within(
    tray: HWND,
    cache: &Arc<TrayIconCache>,
    generation: u64,
    timeout: Duration,
    cancel: &CancelSignal,
) -> Option<Arc<[Registration]>> {
    if cancel.is_canceled() {
        return None;
    }
    if SCAN_IN_FLIGHT.swap(true, Ordering::SeqCst) {
        crate::log::log("注册扫描: 已有扫描在途，本次沿用缓存");
        return None;
    }
    let cache = cache.clone();
    let tray = tray.0 as isize;
    let (sender, receiver) = std::sync::mpsc::channel();
    let spawned = std::thread::Builder::new().name("tray-scan".into()).spawn(move || {
        // 扫描线程自己初始化 COM（WIC 解码注册表图标需要）。
        let tray = HWND(tray as *mut _);
        let result = with_com(|| read_registrations(tray, &cache, generation, || false, None)).flatten();
        SCAN_IN_FLIGHT.store(false, Ordering::SeqCst);
        let _ = sender.send(result);
    });
    if spawned.is_err() {
        SCAN_IN_FLIGHT.store(false, Ordering::SeqCst);
        crate::log::log("注册扫描: 辅助线程创建失败，放弃本次扫描");
        return None;
    }
    wait_for_scan(receiver, timeout, cancel).flatten()
}

/// 排队的点击会取消采样。只中止等待，让唯一的扫描线程继续填充缓存，避免下次点击重复冷启动。
fn wait_for_scan<T>(
    receiver: std::sync::mpsc::Receiver<T>, timeout: Duration, cancel: &CancelSignal,
) -> Option<T> {
    use std::sync::mpsc::RecvTimeoutError;
    let deadline = Instant::now() + timeout;
    while !cancel.is_canceled() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            crate::log::log(&format!("注册扫描超时 {}ms，沿用缓存注册项", timeout.as_millis()));
            break;
        }
        // 每帧左右检查一次取消，正常结果到达时通道会立即唤醒。
        match receiver.recv_timeout(remaining.min(Duration::from_millis(16))) {
            Ok(result) => return Some(result),
            Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => continue,
        }
    }
    None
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
            uia, tray, Duration::from_millis(if activate { 500 } else { 220 }), Some(cancel), false,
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
        capture_overflow_buttons(uia, popup.window, &mut buttons, cache, generation, Some(cancel), true, registered)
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
    // 每个回调单独按 Shell 坐标绑定。折叠箭头与通知图标是不同控件，不会作为通知按钮被枚举。
    let mut main_ids = HashSet::new();
    if let Some(buttons) = main {
        let horizontal = buttons.first().is_none_or(|button| horizontal_tray(button.root));
        let main_slots: Vec<_> = registered.iter()
            .filter_map(|entry| entry.live_rect().map(|rect| (entry, rect))).collect();
        // UIA 与 Shell 分开枚举，重排时两个按钮可能暂时指向同一槽位。只提交双向唯一的绑定。
        let candidates: Vec<_> = buttons.iter().map(|button| {
            let mut matches = main_slots.iter().enumerate()
                .filter(|(_, (_, rect))| same_slot(*rect, button.button_rect, horizontal));
            matches.next().filter(|_| matches.next().is_none()).map(|(index, _)| index)
        }).collect();
        let mut assigned = vec![None; buttons.len()];
        commit_unique_candidates(&candidates, &mut assigned, &mut vec![false; main_slots.len()]);
        for (button, slot) in buttons.iter_mut().zip(assigned) {
            if let Some((entry, _)) = slot.map(|index| main_slots[index]) {
                bind_button(button, entry);
                main_ids.insert(entry.id);
            }
        }
    }
    if let Some(buttons) = overflow {
        let registered: Vec<_> = registered.iter().filter(|entry| {
            !main_ids.contains(&entry.id) && (entry.overflow || live_rects.contains_key(&entry.id))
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
        // 短超时探活替代 IsHungAppWindow：后者会等目标响应，繁忙时单次即可阻塞数秒。
        if !crate::win32::window_responsive(hwnd, PRINT_PROBE_TIMEOUT_MS) {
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
    covered: bool,
    registered: Option<&[Registration]>,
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
            // 遮罩上方的桌面像素包含遮罩本身，单独取 Explorer 窗口可以保持远控画面不受影响。
            let frame = (!covered).then(|| tray_popup::capture_desktop_region(bounds)).flatten()
                .map(|dib| (bounds, dib, true))
                .or_else(|| print_surface(overflow_hwnd).map(|(bounds, dib)| (bounds, dib, false)));
            if let Some((bounds, dib, from_screen)) = frame {
                let hash = sample_buttons_surface_hash(&bounds, &dib, buttons);
                if prev_hash == Some(hash) && hash != 0 {
                    captured = Some((bounds, dib, from_screen));
                    break;
                }
                prev_hash = Some(hash);
                last_valid = Some((bounds, dib, from_screen));
            }
        }
        if step < 5 && wait_cancelable(cancel, 35) {
            return (false, false);
        }
    }
    // 若溢出区存在持续闪烁图标导致整面哈希未连续相等，窗口位置已连续稳定两拍时仍采用最新有效帧提取各静态图标
    let Some((bounds, dib, from_screen)) = captured.or_else(|| (stable_bounds >= 2).then_some(last_valid).flatten()) else {
        return (false, false);
    };

    let mut icons_changed = false;
    let mut completed = true;
    let mut unobstructed = None;
    for button in buttons.iter_mut() {
        if cancel.is_some_and(|sig| sig.is_canceled()) {
            completed = false;
            break;
        }
        let icon = button.image_rect;
        let width = icon.right - icon.left;
        let height = icon.bottom - icon.top;
        if !(8..=128).contains(&width) || !(8..=128).contains(&height) {
            continue;
        }
        let Some(area) = complete_overflow_icon_area(icon, button.button_rect, bounds) else { continue };
        // 桌面截图会混入遮挡窗口，必要时复用一张单独的 Explorer 窗口截图。
        // PrintWindow 已绕开外部遮挡，按图标样本本身的完整性判定即可。
        let raw = if from_screen && tray_popup::is_occluded_by_external_window(overflow_hwnd, area) {
            unobstructed.get_or_insert_with(|| print_surface(overflow_hwnd)).as_ref()
                .and_then(|(bounds, dib)| icon_from_surface(bounds, dib, area))
        } else {
            icon_from_surface(&bounds, &dib, area)
        };
        if let Some(pixels) = raw
            .as_ref()
            .and_then(crop_opaque)
            .filter(|cropped| looks_like_real_icon(cropped))
            .and_then(|p| normalize_square(&p, 32))
        {
            button.attention_sampled = verified_sample_owner(button, registered);
            icons_changed |= cache.insert_live_if_changed(&button.item.key, pixels, generation);
        }
    }
    (completed, icons_changed)
}

/// 图像与一像素背景边界必须完整落在面板内，UIA 返回滑动中的半截图像时跳过采样。
fn complete_overflow_icon_area(icon: RECT, button: RECT, surface: RECT) -> Option<RECT> {
    let area = RECT { left: icon.left - 1, top: icon.top - 1, right: icon.right + 1, bottom: icon.bottom + 1 };
    (rect_contains(button, icon) && rect_contains(surface, area)).then_some(area)
}

/// 确认采样范围属于对应控件，避免子图像尚未就位时采到相邻控件。
fn rect_contains(outer: RECT, inner: RECT) -> bool {
    inner.left >= outer.left && inner.top >= outer.top && inner.right <= outer.right && inner.bottom <= outer.bottom
}

/// 截图后再次向 Explorer 核对该注册项的原生槽位，防止重绘、折叠和重排时读到旁边的图标。
fn verified_sample_owner(button: &NativeButton, registered: Option<&[Registration]>) -> bool {
    if button.runtime_id.is_empty() {
        return false;
    }
    let Some(entry) = registered.and_then(|entries| {
        entries.iter().find(|entry| button.item.registration == Some(entry.id))
    }) else { return false };
    if unsafe { button.element.CurrentBoundingRectangle() }.ok() != Some(button.button_rect) {
        return false;
    }
    entry.live_rect().is_some_and(|rect| {
        if button.item.overflow {
            same_overflow_slot(rect, button.button_rect)
        } else {
            same_slot(rect, button.button_rect, horizontal_tray(button.root))
        }
    })
}

fn collect_snapshot(
    uia: &IUIAutomation,
    main: Option<&mut [NativeButton]>,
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
            .iter_mut()
            .map(|button| {
                if let Some(pixels) = capture_button(button, covered, &mut printed)
                    .as_ref()
                    .and_then(crop_opaque)
                    .filter(|cropped| looks_like_real_icon(cropped))
                    .and_then(|p| normalize_square(&p, 32))
                {
                    button.attention_sampled = verified_sample_owner(button, registered);
                    let first_live = !cache.is_live(&button.item.key);
                    let changed = cache.insert_live_if_changed(&button.item.key, pixels, generation);
                    if let Some(id) = button.item.registration.filter(|_| first_live && changed) {
                        crate::log::log(&format!("托盘图标已从 Explorer 同步实时图像：{id}"));
                    }
                    icons_changed |= changed;
                }
                button.item.clone()
            })
            .collect()
    });
    let mut overflow_captured = false;
    if let (Some(buttons), Some(hwnd)) = (overflow.as_deref_mut(), overflow_win) {
        let (captured, changed) = capture_overflow_buttons(uia, hwnd, buttons, cache, generation, None, covered, registered);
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
        attention_samples: HashMap::new(),
    }
}

fn capture_button(button: &NativeButton, covered: bool, printed: &mut Option<Option<(RECT, DibTarget)>>) -> Option<IconPixels> {
    let icon = button.image_rect;
    let width = icon.right - icon.left;
    let height = icon.bottom - icon.top;
    if !(8..=128).contains(&width) || !(8..=128).contains(&height) || !rect_contains(button.button_rect, icon) {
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
    let (bounds, dib) = printed.get_or_insert_with(|| print_surface(button.root)).as_ref()?;
    icon_from_surface(bounds, dib, area)
}

fn invoke_element(element: &IUIAutomationElement) -> bool {
    unsafe {
        element.GetCurrentPattern(UIA_InvokePatternId)
            .and_then(|pattern| pattern.cast::<IUIAutomationInvokePattern>())
            .and_then(|pattern| pattern.Invoke()).is_ok()
    }
}

/// 一次发送组合键的按下和释放事件，以保持修饰键状态完整。
#[allow(dead_code)]
fn send_chord(modifier: VIRTUAL_KEY, action: VIRTUAL_KEY) -> bool {
    let key = |vk: VIRTUAL_KEY, flags| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 { ki: KEYBDINPUT {
            wVk: vk, dwFlags: flags,
            dwExtraInfo: tray_popup::TRAY_INPUT_EXTRA_INFO,
            ..Default::default()
        } },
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

/// 注册项命中规则：归属进程精确命中优先；否则该注册项只剩唯一候选时按注册项兜底。
///
/// 多开实例关掉一个后，固定项记录的归属进程可能已经失效，此时若直接判为"找不到目标"，
/// 就会掉进"展开原生溢出面板再枚举"的慢路径，点击因此明显变慢。
fn pick_registered_candidate<T>(
    candidates: impl Iterator<Item = (T, Option<u32>)> + Clone,
    owner_pid: Option<u32>,
) -> Option<T> {
    let exact = candidates.clone().find(|(_, pid)| owner_pid.is_none_or(|expected| *pid == Some(expected)));
    if exact.is_some() {
        return exact.map(|(found, _)| found);
    }
    let mut rest = candidates;
    rest.next().map(|(found, _)| found).filter(|_| rest.next().is_none())
}

fn find_target<'a>(
    item: &TrayItem,
    buttons: impl Iterator<Item = &'a NativeButton> + Clone,
) -> Option<&'a NativeButton> {
    if let Some(id) = item.registration {
        return pick_registered_candidate(
            buttons.filter(|button| button.item.registration == Some(id))
                .map(|button| (button, button.item.owner_pid)),
            item.owner_pid,
        );
    }
    // 实例未按实时位置绑定时，只接受先前已确认的 UIA 键，不能选同名邻居。
    let mut aliases = buttons.clone().filter(|button| {
        button.item.registration.is_none()
            && (item.uia_key.as_deref() == Some(button.item.key.as_str())
                || item.legacy_keys.contains(&button.item.key))
    });
    if let Some(button) = aliases.next().filter(|_| aliases.next().is_none()) {
        return Some(button);
    }
    item.app_exe.as_deref()?;
    unique_best(buttons.filter(|button| button.item.registration.is_none())
        .filter_map(|button| name_match(&button.item.name, &item.name).map(|rank| (button, rank))))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TrayMouseAction {
    Left,
    DoubleLeft,
    Right,
}

/// 在 UIA 未提供动作时，把一组完整鼠标事件交给仍在该位置的原生按钮。
fn click_button(button: &NativeButton, action: TrayMouseAction, cancel: &CancelSignal) -> (bool, Option<CursorMove>) {
    let Some(rect) = (unsafe { button.element.CurrentBoundingRectangle().ok() }) else {
        return (false, None);
    };
    let point = center(rect);
    // UIA 关联结果与当前布局必须一致，且点击前不得有尚未释放的用户按键。
    if rect != button.button_rect || !belongs_to(button.root, point)
        || crate::topbar::any_mouse_button_down() || cancel.is_canceled()
    {
        return (false, None);
    }

    let mut origin = POINT::default();
    if unsafe { GetCursorPos(&mut origin) }.is_err() {
        return (false, None);
    }
    let _cursor = tray_popup::SyntheticCursorGuard::enter();
    let Some(moved_to) = tray_popup::move_cursor_verified(point) else {
        return (false, None);
    };
    let cursor_move = CursorMove { restore_to: origin, moved_to };
    let sent = if moved_to == point && belongs_to(button.root, point)
        && !crate::topbar::any_mouse_button_down() && !cancel.is_canceled()
    {
        if action == TrayMouseAction::Right {
            MenuPlacement::set_live_source(point);
        }
        send_tray_mouse_click(action)
    } else {
        false
    };
    if sent && action == TrayMouseAction::Right {
        (true, Some(cursor_move))
    } else {
        // 用户已移动光标时保留其新位置。
        tray_popup::restore_cursor_near(origin, moved_to, 2);
        (sent, None)
    }
}

/// 按下与抬起在同一批次入队，标记用于阻止 WinDock 消费自己的合成点击。
fn send_tray_mouse_click(action: TrayMouseAction) -> bool {
    // 双击必须在同一批输入中完成，避免分次移动光标后第二击落到别处。
    let (down, up) = if action == TrayMouseAction::Right { (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP) }
        else { (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP) };
    let events = [down, up, down, up].map(|flags| INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 { mi: MOUSEINPUT {
            dwFlags: flags,
            dwExtraInfo: tray_popup::TRAY_INPUT_EXTRA_INFO,
            ..Default::default()
        } },
    });
    let events = if action == TrayMouseAction::DoubleLeft { &events[..] } else { &events[..2] };
    let sent = unsafe { SendInput(events, std::mem::size_of::<INPUT>() as i32) } as usize;
    if sent % 2 == 1 {
        // 部分提交时结束本次合成按键，不在稍后检查或修改用户的物理按键。
        unsafe { SendInput(&events[1..2], std::mem::size_of::<INPUT>() as i32); }
    }
    sent == events.len()
}

/// 只有明确知道托盘归属时才交接一次前台权限。
fn grant_tray_foreground(item: &TrayItem, button: &NativeButton) {
    let owner = item.owner_pid.or(button.item.owner_pid).or_else(|| {
        (button.owner_pids.len() == 1).then(|| button.owner_pids[0])
    });
    if let Some(pid) = owner {
        unsafe { let _ = AllowSetForegroundWindow(pid); }
    }
}


/// 前台接管仅使用已经显示且可以接收输入的普通应用窗口。
fn visible_interactive_app_window(hwnd: HWND) -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;

    (unsafe { IsWindowVisible(hwnd).as_bool() && IsWindowEnabled(hwnd).as_bool() && !IsIconic(hwnd).as_bool() })
        && crate::monitor::is_restorable_app_window(hwnd)
}

/// 根据托盘入口的归属枚举当前已显示的普通应用窗口。
fn visible_tray_windows<F: Fn(u32) -> bool>(owns_pid: F) -> HashSet<(isize, u32)> {
    struct Scan<F> {
        owns_pid: F,
        windows: HashSet<(isize, u32)>,
    }
    unsafe extern "system" fn collect<F: Fn(u32) -> bool>(hwnd: HWND, data: LPARAM) -> windows::Win32::Foundation::BOOL {
        let scan = &mut *(data.0 as *mut Scan<F>);
        if visible_interactive_app_window(hwnd) {
            let pid = crate::taskbar::window_pid(hwnd);
            if (scan.owns_pid)(pid) {
                scan.windows.insert((hwnd.0 as isize, pid));
            }
        }
        true.into()
    }
    let mut scan = Scan { owns_pid, windows: HashSet::new() };
    unsafe { let _ = EnumWindows(Some(collect::<F>), LPARAM(&mut scan as *mut Scan<F> as isize)); }
    scan.windows
}

fn one_new_tray_window(
    before: &HashSet<(isize, u32)>,
    after: &HashSet<(isize, u32)>,
) -> Option<(isize, u32)> {
    let mut shown = after.difference(before);
    shown.next().copied().filter(|_| shown.next().is_none())
}

/// 仅当原生回调本身就是隐藏的普通主窗口时，才有依据在单击无响应后尝试双击。
/// 消息窗口、工具窗和已经可见的窗口都不能作为补发依据。
fn hidden_callback_window(item: &TrayItem) -> bool {
    let (Some(handle), Some(pid)) = (item.callback_hwnd, item.owner_pid) else { return false };
    let hwnd = HWND(handle as *mut _);
    crate::taskbar::window_pid(hwnd) == pid && !unsafe { IsWindowVisible(hwnd).as_bool() }
        && crate::monitor::is_restorable_app_window(hwnd)
}

/// 只有点击期间未切换应用、未产生新输入且 Shell 槽位仍属于原实例，才能补发鼠标操作。
fn retry_double_click(
    button: &NativeButton, entry: &Registration, foreground: HWND, input_tick: u32, cancel: &CancelSignal,
) -> bool {
    let active = unsafe { GetForegroundWindow() };
    if active != foreground && !(crate::taskbar::window_pid(active) == crate::taskbar::window_pid(button.root)
        && crate::monitor::is_transient_tray_or_popup_class(&crate::win32::class_name(active)))
    {
        return false;
    }
    if !hidden_callback_window(&button.item)
        || !entry.live_rect().is_some_and(|rect| same_overflow_slot(rect, button.button_rect))
        // 单击可能已经打开无激活菜单，避免后续双击把它关掉。
        || tray_popup::popup_windows().into_iter().any(|hwnd| Some(crate::taskbar::window_pid(hwnd)) == entry.owner_pid)
        || !cancel.can_retry_click(input_tick)
    {
        return false;
    }
    click_button(button, TrayMouseAction::DoubleLeft, cancel).0
}

fn invoke(
    uia: &IUIAutomation,
    item: &TrayItem,
    anchor: Option<RECT>,
    peek: Option<TrayPeek>,
    cache: &Arc<TrayIconCache>,
    cover_ctx: CoverContext,
    registered: Option<Arc<[Registration]>>,
    cancel: &Arc<CancelSignal>,
) -> (TraySnapshot, Option<isize>, Option<TrayActivation>) {
    let Some(tray) = primary_taskbar() else { return Default::default() };
    let deadline = Instant::now() + CLICK_BUDGET;
    let stopped = || cancel.is_canceled() || Instant::now() >= deadline;
    let generation = bump_generation();
    let tray_pid = crate::taskbar::window_pid(tray);
    // 右键只需要定位已显示的图标。复用身份时仍按实时 UIA 按钮匹配，不把旧列表当作新一代刷新结果。
    let registered = registered.or_else(|| cache.fresh_registrations(tray_pid));
    let menu_entries = anchor.filter(|_| registered.is_none())
        .and_then(|_| cache.menu_registrations(tray_pid, item, |entry| entry.live_rect().is_some()));
    let registered = registered.or_else(|| menu_entries.clone())
        .or_else(|| {
            // 未确认目标时保留限时重查，避免 Explorer 重启或应用换实例后沿用旧身份。
            item.registration.and_then(|_| read_registrations_within(tray, cache, generation, CLICK_SCAN_TIMEOUT, cancel))
        })
        .or_else(|| cache.registration_snapshot(tray_pid, None));
    let snapshot = TraySnapshot {
        registered: if menu_entries.is_some() { None } else { registrations_as_items(registered.as_deref()) },
        generation,
        ..Default::default()
    };
    if stopped() {
        return (snapshot, None, None);
    }

    let foreground = unsafe { GetForegroundWindow() };
    let mut reveal = if let Some(peek) = peek {
        let Some(reveal) = TrayReveal::start(peek, true, true, cover_ctx.clone(), Some(cancel.clone())) else {
            return (snapshot, None, None);
        };
        wait_until_cancel(cancel, || unsafe { IsWindowVisible(tray).as_bool() });
        Some(reveal)
    } else {
        None
    };
    if stopped() {
        return (snapshot, None, None);
    }
    if !surface_on_screen(tray) {
        // 仅显式点击时唤出系统自动隐藏的托盘，后台刷新不触发键盘输入。
        let _ = send_chord(VK_LWIN, VK_B);
        let _ = wait_until_timeout(Some(cancel), Duration::from_millis(350), || surface_on_screen(tray));
    }
    if let Some(cover) = reveal.as_ref().and_then(|display| display.cover.as_ref()) {
        cover.sync_zorder();
    }

    let (mut main, mut overflow) = scan_buttons(uia, tray, true);
    let associate = |main: &mut Option<Vec<NativeButton>>, overflow: &mut Option<Vec<NativeButton>>| {
        if let Some(registered) = registered.as_deref() {
            let live = overflow.as_ref().map(|_| collect_overflow_live_rects(overflow_window(tray, true), registered))
                .unwrap_or_default();
            associate_buttons(main.as_deref_mut(), overflow.as_deref_mut(), registered, &live, &cache.learned_tips_snapshot());
        }
    };
    associate(&mut main, &mut overflow);

    // Windows 的提升设置先于 Explorer 重排生效，实际折叠状态以当前面板为准。
    // 主区域未找到的注册项也要检查折叠区，不能只信注册快照上的 overflow。
    let missing_target = |main: &Option<Vec<NativeButton>>, overflow: &Option<Vec<NativeButton>>| {
        find_target(item, main.iter().flatten().chain(overflow.iter().flatten())).is_none()
    };
    if !stopped() && (item.overflow || item.registration.is_some())
        && missing_target(&main, &overflow)
    {
        // 若托盘刚被唤出且 UIA 列表尚未出现，先给 Explorer 一个短暂布局窗口。
        if main.as_ref().is_none_or(Vec::is_empty) {
            (main, overflow) = wait_for_buttons(uia, tray, Duration::from_millis(180), Some(cancel), true,
                |main, _| main.is_some_and(|buttons| !buttons.is_empty()));
            associate(&mut main, &mut overflow);
        }
        if !stopped() && missing_target(&main, &overflow) {
            let already_open = overflow_window(tray, true).is_some();
            let mut opened_by_us = false;
            if !already_open {
                if let Some(display) = reveal.as_mut() {
                    if let Some(window) = overflow_window(tray, false) {
                        display.overflow_cover = tray_popup::overflow_cover(
                            window, tray, cache.last_overflow_rect(), true, cover_ctx, Some(cancel.clone()),
                        ).map(|(cover, _)| cover);
                    }
                }
                if let Some(chevron) = overflow_chevron(uia, tray).filter(|_| !stopped()) {
                    opened_by_us = invoke_element(&chevron);
                }
            }
            if already_open || opened_by_us {
                // 读取到容器不代表目标已完成布局。每次按最新的 Shell 坐标重新匹配。
                while !stopped() {
                    if let Some(display) = reveal.as_mut().filter(|_| opened_by_us) {
                        display.opened_overflow = overflow_window(tray, true).or(display.opened_overflow);
                    }
                    (main, overflow) = scan_buttons(uia, tray, true);
                    associate(&mut main, &mut overflow);
                    if !missing_target(&main, &overflow) || cancel.wait_timeout(Duration::from_millis(20)) {
                        break;
                    }
                }
            }
        }
    }
    let Some(button) = find_target(item, main.iter().flatten().chain(overflow.iter().flatten())).filter(|_| !cancel.is_canceled()) else {
        restore_tray_foreground(tray, foreground);
        crate::log::log(&format!("托盘点击：{} 未匹配到原生按钮（主区 {}、折叠区 {}）",
            item.name, main.as_ref().map_or(0, Vec::len), overflow.as_ref().map_or(0, Vec::len)));
        return (snapshot, None, None);
    };
    grant_tray_foreground(item, button);

    if let Some(anchor) = anchor {
        let mut cursor = POINT::default();
        let cursor = unsafe { GetCursorPos(&mut cursor).is_ok() }.then_some(cursor);
        let mut pids = button.owner_pids.clone();
        pids.extend(item.owner_pids.iter().copied());
        pids.extend(item.owner_pid);
        pids.sort_unstable();
        pids.dedup();
        let exes: Vec<_> = button.item.app_exe.iter().chain(item.app_exe.iter()).cloned().collect();
        let elevated = pids.iter().any(|&pid| is_process_elevated(pid));
        let element = button.element.cast::<IUIAutomationElement3>().ok();
        let mouse_first = cache.menu_uses_mouse(&button.item.key);
        // 无激活自绘菜单依赖原前台，弹出后再隐藏 Explorer 会令它立即失焦关闭。
        // 主区 UIA 控件可以跨显隐使用，先收回借用，再由同一控件打开菜单。
        let borrowed = reveal.as_ref().filter(|_| !button.item.overflow && !mouse_first && element.is_some());
        if let Some(display) = borrowed {
            display.peek.set_visible(false);
            wait_until_cancel(cancel, || !crate::taskbar::is_visible(tray));
        }
        let opened = MenuPlacement::new(anchor, center(button.button_rect), cursor, &item.app_hwnds, &pids, &exes, elevated)
            .open_at(
                mouse_first,
                || element.as_ref().is_some_and(|el| !cancel.is_canceled() && unsafe { el.ShowContextMenu().is_ok() }),
                || {
                    // 旧版控件隐藏后可能失效，仅在 UIA 明确失败时恢复原生按钮并重新校验落点。
                    if let Some(display) = borrowed.filter(|_| !stopped()) {
                        if display.peek.set_visible(true) {
                            wait_until_cancel(cancel, || surface_on_screen(tray));
                        }
                    }
                    if stopped() { (false, None) } else { click_button(button, TrayMouseAction::Right, cancel) }
                },
            );
        if let Some(window) = opened.window {
            cache.remember_menu_input(&button.item.key, opened.used_mouse);
            return (snapshot, Some(window.0 as isize), None);
        }
        if !opened.dispatched {
            restore_tray_foreground(tray, foreground);
        }
    } else if !cancel.is_canceled() {
        // 以刚匹配的注册项为准。单入口应用可以由同一安装树中的辅助进程显示窗口。
        let window_item = if button.item.registration.is_some() { &button.item } else { item };
        let entries = snapshot.registered.as_deref().unwrap_or_default();
        let unique_entry = tray_entry_is_unique(window_item, entries);
        let shared_owner = tray_owner_is_shared(window_item, entries);
        let owns_pid = |pid| {
            let exe = if unique_entry || window_item.registration.is_none() {
                crate::taskbar::process_image(pid)
            } else {
                String::new()
            };
            tray_owns_window(window_item, pid, &exe, unique_entry)
        };
        let before = visible_tray_windows(owns_pid);
        // 优先让 Explorer 发送原生激活通知，应用自行决定创建、恢复或切换哪个窗口。
        let retry_entry = registered.as_deref().and_then(|entries| entries.iter()
            .find(|entry| Some(entry.id) == button.item.registration))
            .filter(|_| before.is_empty() && !shared_owner && hidden_callback_window(window_item));
        let dispatched = invoke_element(&button.element)
            || (!cancel.is_canceled() && click_button(button, TrayMouseAction::Left, cancel).0);
        if dispatched {
            let mut input_tick = tray_popup::last_input_tick();
            // 等应用自行切换到前台，或记录一次确实显示在底层的目标窗口。
            let arrived = || {
                let active = unsafe { GetForegroundWindow() };
                let pid = crate::taskbar::window_pid(active);
                if visible_interactive_app_window(active) && owns_pid(pid)
                    && (!shared_owner || !before.contains(&(active.0 as isize, pid)))
                {
                    if let Some(id) = window_item.registration {
                        cache.remember_invoked_window(id, active.0 as isize, pid);
                    }
                    return true;
                }
                false
            };
            // UIA 成功只说明 Explorer 接收了单击。先留出窗口显示时间，未响应时才补一次原生双击。
            if let (Some(entry), Some(tick)) = (retry_entry, input_tick) {
                if !wait_until_timeout(Some(cancel), Duration::from_millis(350), arrived) && !stopped() {
                    if visible_tray_windows(owns_pid).is_empty()
                        && retry_double_click(button, entry, foreground, tick, cancel)
                    {
                        input_tick = tray_popup::last_input_tick();
                    }
                    let _ = wait_until_timeout(Some(cancel), Duration::from_millis(300), arrived);
                }
            } else {
                let _ = wait_until_timeout(Some(cancel), Duration::from_millis(650), arrived);
            }
            if !cancel.is_canceled() {
                if let Some(input_tick) = input_tick {
                    if let Some((handle, pid)) = one_new_tray_window(&before, &visible_tray_windows(owns_pid)) {
                        if let Some(id) = window_item.registration {
                            cache.remember_invoked_window(id, handle, pid);
                        }
                        return (snapshot, None, Some(TrayActivation {
                            handle,
                            pid,
                            previous_foreground: foreground.0 as isize,
                            explorer_pid: tray_pid,
                            input_tick,
                        }));
                    }
                }
            }
        } else {
            restore_tray_foreground(tray, foreground);
        }
    }
    (snapshot, None, None)
}

/// 托盘图标缓存来源标记：实时屏幕/窗口采集优先级高于注册表 `IconSnapshot` 静态快照。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IconSource {
    Registry,
    Live,
}

/// 某个缓存键的常态图标基线，用于判定图标当前是否处于提醒态。
#[derive(Clone)]
pub struct Baseline {
    pixels: IconPixels,
    /// true = 由"应用稳定在前台时抓到的图标"学习得到，优先于注册表快照。
    learned: bool,
}

/// 当前图标相对常态基线的状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IconState {
    /// 与常态不同：处于提醒态。
    Alert,
    /// 与常态一致：已读。
    Normal,
    /// 缺少基线或当前像素，无法判定。
    Unknown,
}

/// 像素级"看起来是否一致"：哈希相等快路径 + 容差比较，容忍抗锯齿边缘与抠图微差。
pub fn icons_look_same(a: &IconPixels, b: &IconPixels) -> bool {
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
    if a.px[..len] == b.px[..len] {
        return true;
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
    // 容忍 1% 像素的抗锯齿/抠图差异，总量上限约为每像素 2。
    changed_pixels <= (pixel_count / 100).max(1) && total_diff < pixel_count * 2
}

/// 当前像素相对基线的偏差度量：明显变化的像素占比（0.0~1.0），仅用于日志核对误闪来源。
pub fn icon_deviation_ratio(a: &IconPixels, b: &IconPixels) -> f32 {
    if a.w != b.w || a.h != b.h {
        return 1.0;
    }
    let pixel_count = (a.w as usize).saturating_mul(a.h as usize);
    let len = pixel_count.saturating_mul(4);
    if pixel_count == 0 || a.px.len() < len || b.px.len() < len {
        return 1.0;
    }
    let changed = a.px[..len]
        .chunks_exact(4)
        .zip(b.px[..len].chunks_exact(4))
        .filter(|(pa, pb)| {
            let diff = pa[0].abs_diff(pb[0]) as u16
                + pa[1].abs_diff(pb[1]) as u16
                + pa[2].abs_diff(pb[2]) as u16
                + pa[3].abs_diff(pb[3]) as u16;
            diff >= 48
        })
        .count();
    changed as f32 / pixel_count as f32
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
    /// 主窗口接收异步像素更新通知，未绑定的缓存可用于单测和初始视图。
    notify_window: isize,
    inner: std::sync::Mutex<std::collections::HashMap<String, (IconPixels, u64, u64, IconSource)>>,
    bytes: std::sync::atomic::AtomicUsize,
    mouse_menus: Mutex<HashSet<String>>,
    registrations: Mutex<Option<(u32, u64, Option<Instant>, Arc<[Registration]>)>>,
    /// 同路径同 UID 的图标各自保留对应的回调窗口，完整扫描成功后才更新。
    legacy_owners: Mutex<HashMap<u64, (isize, u32)>>,
    /// 事件驱动的提醒状态机（取代原有的像素采样闪烁）。
    attention: Mutex<crate::attention::AttentionState>,
    /// 注册表 `IconSnapshot` 原始字节哈希（id -> (hash, generation)），用于感知图标动态更新并避免重复 WIC 解码。
    snapshot_hashes: Mutex<HashMap<u64, (u64, u64)>>,
    /// 每个缓存键上一次观测到的注册表像素哈希，区分重新编码和应用实际换图。
    registry_hashes: Mutex<HashMap<String, u64>>,
    /// 每个缓存键最近一次实时抓图的像素哈希与"连续相同帧"次数，用于基线学习的稳定性门禁。
    live_stable: Mutex<HashMap<String, (u64, u32)>>,
    /// 收到过图标更新事件、等待抓图跟上的键（值为标记时刻，过期后不再怀疑）。
    suspect_keys: Mutex<HashMap<String, Instant>>,
    /// 每个缓存键的常态图标基线，用于判定图标当前是否处于提醒态。
    baselines: Mutex<HashMap<String, Baseline>>,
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
            notify_window: 0,
            inner: std::sync::Mutex::new(std::collections::HashMap::new()),
            bytes: std::sync::atomic::AtomicUsize::new(0),
            mouse_menus: Default::default(),
            registrations: Default::default(),
            legacy_owners: Default::default(),
            attention: Default::default(),
            snapshot_hashes: Default::default(),
            registry_hashes: Default::default(),
            live_stable: Default::default(),
            suspect_keys: Default::default(),
            baselines: Default::default(),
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
    /// 绑定接收异步图标通知的主窗口。
    pub fn new(target: HWND) -> Self {
        Self { notify_window: target.0 as isize, ..Self::default() }
    }

    /// 托盘提升会使注册布局失效，但同一轮启动扫描的回调身份仍可用于匹配主托盘实时槽位。
    /// 不恢复缓存有效期，后续轮询仍会读取提升后的布局。
    fn seed_registrations(&self, tray_pid: u32, generation: u64) -> Option<Arc<[Registration]>> {
        let guard = self.registrations.lock().unwrap_or_else(|error| error.into_inner());
        guard.as_ref().and_then(|(owner, current, _, entries)| {
            (*owner == tray_pid && *current == generation).then(|| entries.clone())
        })
    }

    /// 获取 TTL 内仍然新鲜的注册表扫描结果，减少常规轮询的前置耗时。
    fn fresh_registrations(&self, tray_pid: u32) -> Option<Arc<[Registration]>> {
        self.fresh_registrations_at(tray_pid, Instant::now())
    }

    fn fresh_registrations_at(&self, tray_pid: u32, now: Instant) -> Option<Arc<[Registration]>> {
        self.registration_snapshot(tray_pid, Some(now))
    }

    /// 快照归属于指定的 Explorer。常规刷新要求时效，点击已有图标时可以用旧身份重新核对活动槽位。
    fn registration_snapshot(&self, tray_pid: u32, fresh_at: Option<Instant>) -> Option<Arc<[Registration]>> {
        let guard = self.registrations.lock().unwrap_or_else(|error| error.into_inner());
        guard.as_ref().and_then(|(owner, _, saved_at, entries)| {
            (*owner == tray_pid && fresh_at.is_none_or(|now| {
                saved_at.is_some_and(|saved_at| now.saturating_duration_since(saved_at) < REGISTRATION_CACHE_TTL)
            })).then(|| entries.clone())
        })
    }

    /// 列表过期不代表目标已退出。仅在同一 Explorer、同一实例且 Shell 仍能定位图标时跳过全量扫描。
    fn menu_registrations(
        &self, tray_pid: u32, item: &TrayItem, is_live: impl FnOnce(&Registration) -> bool,
    ) -> Option<Arc<[Registration]>> {
        let id = item.registration?;
        let entries = self.registration_snapshot(tray_pid, None)?;
        let entry = entries.iter().find(|entry| entry.id == id)?;
        let (hwnd, uid, _) = entry.identity;
        if entry.owner_pid != item.owner_pid
            || (hwnd != 0).then_some(hwnd) != item.callback_hwnd
            || (hwnd != 0).then_some(uid) != item.callback_uid
            || !is_live(entry)
        {
            return None;
        }
        Some(entries)
    }

    /// 运行应用列表变动时要求重新扫描，保留已有图标的注册身份供点击与实时槽位核对。
    pub fn invalidate_registrations(&self) {
        if let Some((_, _, saved_at, _)) = self.registrations.lock().unwrap_or_else(|error| error.into_inner()).as_mut() {
            *saved_at = None;
        }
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
        let mut attention = self.attention.lock().unwrap_or_else(|error| error.into_inner());
        for id in disappeared {
            hashes.remove(&id);
            let key = format!("tray:{id}");
            attention.clear(&key);
            if let Some(entry) = map.get_mut(&key) {
                entry.3 = IconSource::Registry;
            }
            // 已退出的图标不会再来写入，派生状态必须一并丢弃，否则随历史图标无限增长。
            self.forget_key(&key);
        }
    }

    /// 隐藏任务栏或用户持续操作时可能长时间不采样。只要像素还在，原始快照未变就不重复解码。
    fn snapshot_unchanged(&self, id: u64, hash: u64) -> bool {
        let key = format!("tray:{id}");
        self.get(&key).is_some()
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
        // "本轮仍然存在"的注册项必须包含主区与溢出区两边：只按传入的 buttons 判定，
        // 会让另一个区域里的同名实例被当作已消失而清除 learned tip，绑定随之偏向某一个实例。
        let mut live_ids: HashSet<u64> = buttons.iter().filter_map(|button| button.item.registration).collect();
        live_ids.extend(self.active_reg_ids.lock().unwrap_or_else(|error| error.into_inner()).iter().copied());
        let mut tips = self.learned_tips.lock().unwrap_or_else(|error| error.into_inner());
        for button in buttons {
            let Some(reg_id) = button.item.registration else { continue };
            if let Some(tip) = button.item.native_tip.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
                let dup_ids: Vec<u64> = tips
                    .iter()
                    .filter(|(&k, v)| k != reg_id && v.as_str() == tip && !live_ids.contains(&k))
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
        let current = map.get_mut(key);
        // 落后代的结果不能污染快照哈希和实时帧稳定性计数。
        if current.as_ref().is_some_and(|cur| cur.1 > generation) {
            return false;
        }
        if source == IconSource::Registry {
            let changed = self.note_registry_hash(key, hash);
            // 采样间隔不能证明应用已切换状态。同一注册项只有快照像素真正变化才允许替换实时图标。
            // 快照追上实时画面时只更新注册表哈希，不能冒充本轮实时采样。
            if current.as_ref().is_some_and(|cur| cur.3 == IconSource::Live && (!changed || cur.2 == hash)) {
                return false;
            }
        } else {
            // 稳定性计数也要覆盖像素未变的重复抓图。
            self.note_live_frame(key, hash);
        }
        if let Some(cur) = current {
            if cur.2 == hash {
                cur.1 = generation;
                cur.3 = source;
                return false;
            }
        }
        if source == IconSource::Registry {
            self.note_registry_baseline(key, &px);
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
            self.forget_key(&k);
        }
        true
    }

    /// 记住最新观测到的注册表快照哈希，返回它相对上次是否确实变化。
    fn note_registry_hash(&self, key: &str, hash: u64) -> bool {
        let mut seen = self.registry_hashes.lock().unwrap_or_else(|e| e.into_inner());
        seen.insert(key.to_string(), hash).is_some_and(|previous| previous != hash)
    }

    /// 丢弃某个键的全部派生状态，避免随历史图标无限增长。
    fn forget_key(&self, key: &str) {
        self.registry_hashes.lock().unwrap_or_else(|e| e.into_inner()).remove(key);
        self.live_stable.lock().unwrap_or_else(|e| e.into_inner()).remove(key);
        self.suspect_keys.lock().unwrap_or_else(|e| e.into_inner()).remove(key);
        // 基线持有完整像素克隆，必须一并释放，否则随历史图标单调增长。
        self.baselines.lock().unwrap_or_else(|e| e.into_inner()).remove(key);
    }

    /// 记录一次实时抓图的像素哈希，累计"连续相同帧"次数。
    ///
    /// 基线学习要求图标已经稳定（连续两帧一致），避免把还在变化的过渡帧学成常态。
    fn note_live_frame(&self, key: &str, hash: u64) {
        let mut frames = self.live_stable.lock().unwrap_or_else(|e| e.into_inner());
        match frames.get_mut(key) {
            Some(entry) if entry.0 == hash => entry.1 = entry.1.saturating_add(1),
            _ => {
                frames.insert(key.to_string(), (hash, 1));
            }
        }
    }

    /// 该键最近连续多少次实时抓图的像素完全一致。
    fn live_stable_frames(&self, key: &str) -> u32 {
        self.live_stable
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(key)
            .map_or(0, |(_, count)| *count)
    }

    /// 以注册表快照作为初始常态基线；已有动态学习值时不得覆盖。
    fn note_registry_baseline(&self, key: &str, pixels: &IconPixels) {
        let mut baselines = self.baselines.lock().unwrap_or_else(|e| e.into_inner());
        if baselines.get(key).is_some_and(|baseline| baseline.learned) {
            return;
        }
        baselines.insert(
            key.to_string(),
            Baseline { pixels: pixels.clone(), learned: false },
        );
    }

    /// 把该键当前缓存的像素学习为常态基线（应用稳定在前台后调用），优先于注册表快照。
    ///
    /// 只学习实时抓图结果：注册表快照可能是陈旧的离线图标，学成基线会永久错误。
    /// 另外两道门禁避免把"提醒态"学成常态：
    /// * 该键正处于提醒态时不学习；
    /// * 最近连续两次实时抓图像素必须一致（图标还在变化时学到的基线不可信）。
    pub fn learn_baseline(&self, key: &str) -> bool {
        if !self.is_live(key) {
            return false;
        }
        if self.is_flashing(key) {
            return false;
        }
        if self.live_stable_frames(key) < 2 {
            return false;
        }
        let Some(pixels) = self.get(key) else { return false };
        {
            let mut baselines = self.baselines.lock().unwrap_or_else(|e| e.into_inner());
            baselines.insert(key.to_string(), Baseline { pixels, learned: true });
        }
        // 基线已刷新，残留的偏差确认计数必须清零，否则下一轮会立刻放行起闪。
        // 注意不能与 baselines 同持：`sync_active_ids` 是 attention → baselines 的顺序。
        self.attention.lock().unwrap_or_else(|e| e.into_inner()).reset_confirm(key);
        true
    }

    /// 当前缓存像素相对常态基线的状态。
    ///
    /// 只有**同源的实时基线**才参与判定：注册表 `IconSnapshot` 与实时抓图不是同一渲染产物，
    /// 拿它当基线会把常态图标判成提醒态，这是红点误闪的直接来源。
    pub fn classify_icon(&self, key: &str) -> IconState {
        // 必须先取出基线并释放锁再读缓存：`insert_with_source` 是 inner → baselines，
        // 这里反过来会构成 AB-BA 死锁（工作线程写图标时主线程正在判定）。
        let baseline = self.baselines.lock().unwrap_or_else(|e| e.into_inner()).get(key).cloned();
        let Some(baseline) = baseline else { return IconState::Unknown };
        if !baseline.learned {
            return IconState::Unknown;
        }
        let Some(current) = self.get(key) else { return IconState::Unknown };
        if icons_look_same(&baseline.pixels, &current) { IconState::Normal } else { IconState::Alert }
    }

    /// 记录一次"当前像素偏离常态"的观测，返回本次是否允许进入提醒态。
    pub fn confirm_alert(&self, key: &str) -> bool {
        self.attention.lock().unwrap_or_else(|error| error.into_inner()).confirm_alert(key)
    }

    /// 观察到常态或用户已读时清零该键的确认计数。
    pub fn reset_alert_confirm(&self, key: &str) {
        self.attention.lock().unwrap_or_else(|error| error.into_inner()).reset_confirm(key);
    }

    /// 该键基线的来源与当前像素偏差，仅用于日志核对误闪来源。
    pub fn baseline_debug(&self, key: &str) -> Option<(&'static str, f32)> {
        let baseline = self.baselines.lock().unwrap_or_else(|e| e.into_inner()).get(key).cloned()?;
        let current = self.get(key)?;
        let source = if baseline.learned { "实时学习" } else { "注册表快照" };
        Some((source, icon_deviation_ratio(&baseline.pixels, &current)))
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

    /// 提醒判定要求缓存仍持有这轮实时采样，防止使用旧帧或其他线程写入的注册表快照。
    pub fn has_live_sample(&self, key: &str, generation: u64) -> bool {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).get(key)
            .is_some_and(|entry| entry.1 == generation && entry.3 == IconSource::Live)
    }

    pub fn insert(&self, key: &str, px: IconPixels, generation: u64) {
        let _ = self.insert_if_changed(key, px, generation);
    }

    pub fn get(&self, key: &str) -> Option<IconPixels> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).get(key).map(|(p, _, _, _)| p.clone())
    }

    /// 提醒视觉状态：处于提醒态时返回当前相位，供渲染层叠加强调色角标。
    pub fn attention_visual(&self, key: &str) -> Option<crate::attention::AttentionVisual> {
        self.attention.lock().unwrap_or_else(|error| error.into_inner()).visual(key)
    }

    /// 记录一次托盘图标更新事件；达到确认次数后进入提醒态。
    /// 直接登记一次图标更新事件进入提醒态（现由基线判定驱动，保留供测试使用）。
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn note_attention_event(&self, key: &str, owner_pid: Option<u32>) -> crate::attention::Outcome {
        self.attention
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .note_event(key, owner_pid, Instant::now())
    }

    /// 由外部事件直接进入提醒态（系统外壳报告该应用窗口正在闪烁）。
    pub fn raise_attention(&self, key: &str, owner_pid: Option<u32>, reason: crate::attention::AttentionReason) -> crate::attention::Outcome {
        self.attention
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .raise(key, owner_pid, reason, Instant::now())
    }

    /// 判断指定图标当前是否正处于提醒态（渲染与停闪都走 `attention_visual` / `stop_flash`）。
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn is_flashing(&self, key: &str) -> bool {
        self.attention.lock().unwrap_or_else(|error| error.into_inner()).is_active(key)
    }

    /// 指定图标进入提醒态的原因（供日志使用）。
    pub fn attention_reason(&self, key: &str) -> Option<crate::attention::AttentionReason> {
        self.attention.lock().unwrap_or_else(|error| error.into_inner()).reason(key)
    }

    /// 判断当前是否存在任意处于提醒态的图标。
    pub fn has_active_flashes(&self) -> bool {
        self.attention.lock().unwrap_or_else(|error| error.into_inner()).has_active()
    }

    /// 供外部事件驱动停止单个托盘图标的提醒（如用户点击图标或切入应用前台窗口）。
    pub fn stop_flash(&self, key: &str) -> bool {
        self.attention.lock().unwrap_or_else(|error| error.into_inner()).clear(key)
    }

    /// 停止归属指定进程的全部提醒（用户已切到该应用）。
    pub fn stop_flash_for_pid(&self, pid: u32) -> bool {
        self.attention.lock().unwrap_or_else(|error| error.into_inner()).clear_for_pid(pid)
    }

    /// 进入全局抑制期：遮罩/临时显示任务栏、主题切换、Explorer 重建期间丢弃所有触发。
    pub fn suppress_attention(&self, duration: Duration) {
        self.attention
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .suppress_for(duration, Instant::now());
    }

    /// 设置闪烁时限，超时后保留常亮红点。
    pub fn set_attention_safety_timeout(&self, timeout: Duration) {
        self.attention
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .set_safety_timeout(timeout);
    }

    /// 清空所有提醒状态（如 Explorer 重建后重置托盘动画与溢出窗口几何缓存）。
    pub fn clear_flashes(&self) -> bool {
        *self.last_overflow_rect.lock().unwrap_or_else(|error| error.into_inner()) = None;
        self.clear_overflow_reuse_backoff();
        self.attention.lock().unwrap_or_else(|error| error.into_inner()).clear_all()
    }

    /// 返回整组下一次切换还需等待的毫秒数，以及本次是否需要重绘。
    pub fn advance_flash_frames(&self) -> (Option<u32>, bool) {
        self.attention.lock().unwrap_or_else(|error| error.into_inner()).advance(Instant::now())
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
                    let _ = PostMessageW(HWND(target_raw as *mut _), WM_APP_TRAY_ICONS_CHANGED, WPARAM(0), LPARAM(0));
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
            app_icon_key: None,
            owner_pid: None,
            app_hwnds: Vec::new(), callback_hwnd: None, callback_uid: None, owner_pids: Vec::new(),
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

    #[test]
    fn attention_does_not_transfer_between_icons_of_the_same_application() {
        let exe = r"c:\apps\chat.exe";
        let mut pinned = registered_tray_item(exe, 1);
        pinned.owner_pid = Some(10);
        pinned.overflow = false;
        let mut neighbor = registered_tray_item(exe, 2);
        neighbor.owner_pid = Some(20);
        neighbor.callback_hwnd = Some(200);

        // 未固定实例发来的闪烁必须仍然归未固定实例，之后才检查固定状态。
        let items = [pinned, neighbor];
        assert_eq!(resolve_attention_owner(&items, 20, Some(200), || exe.into()).unwrap().registration, Some(2));
        assert!(resolve_attention_owner(&items[..1], 20, Some(200), || exe.into()).is_none());

        // 同一进程发出一个没有归属窗口的事件，无法安全选中它的某一个图标。
        let mut items = items;
        items[0].owner_pid = Some(20);
        assert!(resolve_attention_owner(&items, 20, None, || exe.into()).is_none());
        assert_eq!(resolve_attention_owner(&items, 20, Some(200), || exe.into()).unwrap().registration, Some(2));
    }

    #[test]
    fn delayed_shelf_icon_prefers_native_pixels_when_they_arrive() {
        use crate::dock::icons::{running_image_key, IconCache, DOCK_ICON_SRC_SIZE};
        let app_icons = IconCache::default();
        let tray_icons = TrayIconCache::default();
        let path = r"C:\Example\app.dat";
        let key = running_image_key(path);
        let item = TrayItem {
            app_icon_key: Some(key.clone()),
            ..registered_tray_item(path, 1)
        };
        let fallback = solid_icon_32([20, 30, 100, 255]);
        let native = solid_icon_32([30, 170, 40, 255]);

        // 首次绘制可能还没收到像素，之后应能先显示应用资源，再采用同一注册项的原生像素。
        assert!(shelf_icon_pixels(&item, &app_icons, &tray_icons).is_none());
        app_icons.insert(&key, DOCK_ICON_SRC_SIZE, fallback.px.clone(), fallback.w, fallback.h, 1);
        assert_eq!(shelf_icon_pixels(&item, &app_icons, &tray_icons).unwrap().px, fallback.px);
        assert!(tray_icons.insert_if_changed(&item.key, native.clone(), 2));
        assert_eq!(shelf_icon_pixels(&item, &app_icons, &tray_icons).unwrap().px, native.px);
    }

    #[test]
    fn only_the_current_live_frame_can_confirm_an_attention_event() {
        let cache = TrayIconCache::default();
        let icon = solid_icon_32([30, 175, 65, 255]);
        cache.insert_live_if_changed("tray:1", icon.clone(), 4);
        cache.insert_if_changed("tray:2", icon, 5);
        assert!(cache.has_live_sample("tray:1", 4));
        assert!(!cache.has_live_sample("tray:1", 5));
        assert!(!cache.has_live_sample("tray:2", 5));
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
    fn companion_window_and_tray_share_one_entry_and_migrate_the_pin() {
        let exe = r"c:\apps\manager\v1\ui\main.exe";
        let app = RuntimeApp {
            key: exe.into(), exe: exe.into(), label: "电脑管家".into(),
            windows: vec![WinInfo {
                hwnd: HWND(7 as *mut _), pid: 71, title: "电脑管家".into(), exe: exe.into(),
                exe_raw: exe.into(), aumid: None, display_name: "电脑管家".into(), minimized: false,
            }],
        };
        let tray = TrayItem {
            name: "电脑管家实时防护".into(), owner_pid: Some(70), callback_hwnd: Some(6),
            ..registered_tray_item(r"C:\Apps\Manager\v1\tray.exe", 10)
        };
        let shelf = build_shelf_items(std::slice::from_ref(&app), std::slice::from_ref(&tray));
        assert_eq!(shelf.len(), 1);
        assert_eq!(shelf[0].app_hwnds, [7]);
        assert_eq!(shelf[0].callback_hwnd, Some(6));
        assert_eq!(shelf[0].owner_pid, Some(70));
        let old_pin = format!("app:{exe}");
        assert_eq!(resolve_pinned_keys(&[old_pin, tray.key.clone()], &shelf), [tray.key.clone()]);

        // 同一个应用有两份独立注册时不能猜测窗口归属，也不能吞掉同目录的其他工具。
        let second = TrayItem { name: tray.name.clone(), ..registered_tray_item(tray.app_exe.as_ref().unwrap(), 11) };
        assert_eq!(build_shelf_items(std::slice::from_ref(&app), &[tray.clone(), second]).len(), 3);
        let other = RuntimeApp { label: "更新助手".into(), ..app };
        assert_eq!(build_shelf_items(&[other], &[tray]).len(), 2);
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
                aumid: None,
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
                hwnd: HWND(handle as *mut _), pid, exe: exe.into(), exe_raw: exe.into(), aumid: None,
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
            hwnd: HWND(handle as *mut _), pid, exe: exe.to_lowercase(), exe_raw: exe.into(), aumid: None,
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
            app_icon_key: None,
            owner_pid: None,
            app_hwnds: Vec::new(), callback_hwnd: None, callback_uid: None, owner_pids: Vec::new(),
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
            app_icon_key: None,
            owner_pid: Some(42),
            app_hwnds: Vec::new(), callback_hwnd: None, callback_uid: None, owner_pids: Vec::new(),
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

    /// 模拟启动后后台列表失效，只有仍存活且身份一致的目标可以立即右键。
    #[test]
    fn menu_reuses_only_live_registration_from_same_instance() {
        let cache = TrayIconCache::default();
        let entry = Registration {
            id: 7, settings_id: 7, exe: "chat.exe".into(), names: vec!["聊天".into()],
            initial_tip: None, pids: vec![11], owner_pid: Some(11), rect: RECT::default(),
            overflow: false, order: None, pixels: None, snapshot_hash: None,
            identity: (123, 9, windows::core::GUID::zeroed()),
        };
        let mut item = registration_item(&entry);
        *cache.registrations.lock().unwrap() = Some((42, 1, None, vec![entry].into()));
        assert!(cache.fresh_registrations(42).is_none());
        assert!(cache.menu_registrations(42, &item, |_| true).is_some());
        assert!(cache.menu_registrations(42, &item, |_| false).is_none());
        assert!(cache.menu_registrations(43, &item, |_| true).is_none());
        item.owner_pid = Some(12);
        assert!(cache.menu_registrations(42, &item, |_| true).is_none());
        item.owner_pid = Some(11);
        item.callback_hwnd = Some(124);
        assert!(cache.menu_registrations(42, &item, |_| true).is_none());
        item.callback_hwnd = Some(123);
        item.callback_uid = Some(10);
        assert!(cache.menu_registrations(42, &item, |_| true).is_none());
    }

    /// 后台扫描尚未返回时，点击取消应提前结束排队，正常完成的结果仍可直接取走。
    #[test]
    fn scan_wait_yields_to_click_before_timeout() {
        let cancel = Arc::new(CancelSignal::new());
        let signal = cancel.clone();
        let (sender, receiver) = std::sync::mpsc::channel::<u32>();
        let worker = thread::spawn(move || {
            thread::sleep(Duration::from_millis(30));
            signal.cancel();
        });
        let start = Instant::now();
        assert!(wait_for_scan(receiver, REFRESH_SCAN_TIMEOUT, &cancel).is_none());
        worker.join().unwrap();
        assert!(start.elapsed() < Duration::from_millis(500));
        drop(sender);
        let (sender, receiver) = std::sync::mpsc::channel();
        sender.send(42).unwrap();
        assert_eq!(wait_for_scan(receiver, REFRESH_SCAN_TIMEOUT, &CancelSignal::new()), Some(42));
    }

    #[test]
    fn registration_cache_reuses_fresh_entries_and_invalidates_on_demand() {
        let cache = TrayIconCache::default();
        let now = Instant::now();
        let entries: Arc<[Registration]> = Vec::new().into();
        *cache.registrations.lock().unwrap() = Some((42, 1, Some(now), entries));

        assert!(cache.fresh_registrations_at(42, now + Duration::from_secs(2)).is_some());
        assert!(cache.fresh_registrations_at(99, now + Duration::from_secs(2)).is_none());
        assert!(cache.fresh_registrations_at(42, now + REGISTRATION_CACHE_TTL).is_none());

        cache.invalidate_registrations();
        // 固定项提升后仅首轮同进程、同代次的采样能复用身份，不会让旧布局重新生效。
        assert!(cache.seed_registrations(42, 1).is_some());
        assert!(cache.seed_registrations(42, 2).is_none());
        assert!(cache.seed_registrations(99, 1).is_none());
        assert!(cache.fresh_registrations_at(42, now).is_none());
        assert!(cache.registration_snapshot(42, None).is_some());
        assert!(cache.registration_snapshot(99, None).is_none());
    }

    #[test]
    fn tray_window_association_preserves_instances_and_follows_a_single_helper() {
        let main_path = r"c:\apps\manager\tray.exe";
        let window_path = r"c:\apps\manager\qt\window.exe";
        let mut tray = registered_tray_item(main_path, 10);
        tray.owner_pid = Some(70);
        let entries = [tray.clone()];
        let unique = tray_entry_is_unique(&tray, &entries);
        assert!(unique);
        assert!(tray_owns_window(&tray, 71, window_path, unique));
        assert!(tray_owns_window(&tray, 72, main_path, unique));
        assert!(!tray_owns_window(&tray, 73, r"c:\apps\unrelated\tray.exe", unique));

        let mut other = registered_tray_item(main_path, 11);
        other.owner_pid = Some(72);
        let unique = tray_entry_is_unique(&tray, &[tray.clone(), other.clone()]);
        assert!(!unique);
        assert!(tray_owns_window(&tray, 70, main_path, unique));
        assert!(!tray_owns_window(&tray, 72, main_path, unique));
        assert!(!tray_owns_window(&tray, 71, window_path, unique));

        other.owner_pid = Some(70);
        assert!(tray_owner_is_shared(&tray, &[tray.clone(), other]));
        assert!(!tray_entry_is_unique(&tray, &[]));
    }

    #[test]
    fn tray_activation_requires_one_new_window_from_the_instance() {
        let before = HashSet::from([(7, 100)]);
        assert_eq!(one_new_tray_window(&before, &before), None);
        assert_eq!(one_new_tray_window(&before, &HashSet::from([(7, 100), (8, 100)])), Some((8, 100)));
        assert_eq!(one_new_tray_window(&before, &HashSet::from([(7, 100), (8, 100), (9, 100)])), None);
    }

    #[test]
    fn first_tray_activation_raises_a_new_native_window_without_resizing_it() {
        use windows::Win32::UI::WindowsAndMessaging::*;

        let _lock = crate::dock::items::WINDOW_ACTIVATION_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        struct TestWindow(HWND);
        impl Drop for TestWindow {
            fn drop(&mut self) {
                unsafe { let _ = DestroyWindow(self.0); }
            }
        }

        let make_window = |title| {
            TestWindow(unsafe {
                CreateWindowExW(WS_EX_APPWINDOW, w!("Static"), title, WS_OVERLAPPEDWINDOW,
                    30, 30, 180, 140, None, None, crate::win32::hinstance(), None).unwrap()
            })
        };
        let blocker = make_window(w!("Tray activation foreground fixture"));
        let opened = make_window(w!("Tray activation callback fixture"));
        let pid = std::process::id();
        let foreground = unsafe { GetForegroundWindow() };
        let flags = SWP_NOACTIVATE | SWP_SHOWWINDOW | SWP_NOMOVE | SWP_NOSIZE;
        unsafe { SetWindowPos(blocker.0, HWND_TOP, 0, 0, 0, 0, flags).unwrap(); }
        let before = visible_tray_windows(|owner| owner == pid);

        // 仅隐藏且进程身份相符的主窗口可以触发双击补偿，第一次回调显示后立即失效。
        let mut callback = registered_tray_item("demo.exe", 10);
        callback.callback_hwnd = Some(opened.0.0 as isize);
        callback.owner_pid = Some(pid + 1);
        assert!(!hidden_callback_window(&callback));
        callback.owner_pid = Some(pid);
        assert!(hidden_callback_window(&callback));

        // 模拟原生托盘回调把窗口显示在已有窗口后方。
        unsafe { SetWindowPos(opened.0, blocker.0, 0, 0, 0, 0, flags).unwrap(); }
        assert!(!hidden_callback_window(&callback));
        let (handle, owner) = one_new_tray_window(&before, &visible_tray_windows(|owner| owner == pid)).unwrap();
        assert_eq!(handle, opened.0.0 as isize);
        assert_eq!(unsafe { GetWindow(opened.0, GW_HWNDPREV) }.unwrap(), blocker.0);
        let bounds = crate::win32::window_rect(opened.0).unwrap();
        let request = || TrayActivation {
            handle, pid: owner, previous_foreground: foreground.0 as isize,
            explorer_pid: 0, input_tick: 0,
        };

        // 新的点击或按键优先。单独移动鼠标不阻止这次已确认的置前。
        request().apply(Some(false));
        assert_eq!(unsafe { GetWindow(opened.0, GW_HWNDPREV) }.unwrap(), blocker.0);
        request().apply(Some(true));
        assert_eq!(unsafe { GetWindow(blocker.0, GW_HWNDPREV) }.unwrap(), opened.0);
        assert_eq!(crate::win32::window_rect(opened.0), Some(bounds));
        crate::win32::restore_foreground_if_owned(opened.0, foreground);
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
    fn registry_catching_up_to_live_pixels_is_not_a_new_live_frame() {
        let cache = TrayIconCache::default();
        let key = "tray:200";
        let original = solid_icon_32([90, 90, 90, 255]);
        let online = solid_icon_32([30, 175, 65, 255]);

        // 注册表稍后也变为在线图标，此时既不用重绘，也没有采到新的实时帧。
        assert!(cache.insert_if_changed(key, original.clone(), 1));
        assert!(cache.insert_live_if_changed(key, online.clone(), 2));
        assert!(!cache.insert_if_changed(key, online, 3));
        assert!(cache.has_live_sample(key, 2));
        assert!(!cache.has_live_sample(key, 3));

        // 注册表再次变回原始图标才是有效的状态变化。
        assert!(cache.insert_if_changed(key, original.clone(), 4));
        assert_eq!(cache.get(key).unwrap().px, original.px);
    }

    #[test]
    fn changed_registry_snapshot_may_override_a_fresh_live_icon() {
        let cache = TrayIconCache::default();
        let key = "tray:201";
        let avatar = solid_icon_32([200, 40, 40, 255]);
        let first_snapshot = solid_icon_32([10, 10, 10, 255]);
        let second_snapshot = solid_icon_32([20, 20, 20, 255]);

        // 首次见到该键的注册表快照：保留实时优先语义。
        assert!(cache.insert_live_if_changed(key, avatar.clone(), 1));
        assert!(!cache.insert_if_changed(key, first_snapshot.clone(), 2));
        assert_eq!(cache.get(key).unwrap().px, avatar.px);

        // 注册表快照确实变了（应用换了图标）：允许覆盖实时画面。
        assert!(cache.insert_if_changed(key, second_snapshot.clone(), 3));
        assert_eq!(cache.get(key).unwrap().px, second_snapshot.px);
    }

    #[test]
    fn baseline_classifies_alert_and_normal_icons() {
        let cache = TrayIconCache::default();
        let key = "tray:300";
        let normal = solid_icon_32([30, 175, 65, 255]);
        let avatar = solid_icon_32([200, 40, 40, 255]);

        // 尚无基线时无法判定。
        cache.insert_live_if_changed(key, normal.clone(), 1);
        assert_eq!(cache.classify_icon(key), IconState::Unknown);

        // 学习当前图标为常态基线后，一致即已读（基线学习要求连续两帧稳定）。
        assert!(!cache.learn_baseline(key), "图标尚未稳定时不学习基线");
        assert!(!cache.insert_live_if_changed(key, normal.clone(), 2));
        assert!(cache.learn_baseline(key));
        assert_eq!(cache.classify_icon(key), IconState::Normal);

        // 图标换成提醒态：与基线不同即提醒。
        assert!(cache.insert_live_if_changed(key, avatar.clone(), 3));
        assert_eq!(cache.classify_icon(key), IconState::Alert);

        // 图标改回常态：立即回到已读。
        assert!(cache.insert_live_if_changed(key, normal.clone(), 4));
        assert_eq!(cache.classify_icon(key), IconState::Normal);
    }

    #[test]
    fn learned_baseline_wins_over_registry_snapshot() {
        let cache = TrayIconCache::default();
        let key = "tray:301";
        let registry = solid_icon_32([10, 10, 10, 255]);
        let learned = solid_icon_32([20, 20, 20, 255]);

        cache.insert_if_changed(key, registry.clone(), 1);
        // 注册表快照不是判定基线：不同源的像素不能互相比较。
        assert_eq!(cache.classify_icon(key), IconState::Unknown);
        // 动态学习值优先于注册表快照。
        assert!(cache.insert_live_if_changed(key, learned.clone(), 2));
        assert!(!cache.insert_live_if_changed(key, learned.clone(), 3));
        assert!(cache.learn_baseline(key));
        assert_eq!(cache.classify_icon(key), IconState::Normal);
        // 注册表快照不得覆盖已学习的基线。
        assert!(!cache.insert_if_changed(key, registry.clone(), 4));
        assert_eq!(cache.classify_icon(key), IconState::Normal);
    }

    #[test]
    fn a_registry_baseline_never_raises_attention() {
        let cache = TrayIconCache::default();
        let key = "tray:305";
        let registry = solid_icon_32([90, 90, 90, 255]);
        let live = solid_icon_32([30, 175, 65, 255]);

        cache.insert_if_changed(key, registry.clone(), 1);
        cache.insert_live_if_changed(key, live.clone(), 2);
        // 实时画面与注册表快照不同，但快照不参与判定，不能因此起闪。
        assert_eq!(cache.classify_icon(key), IconState::Unknown);
    }

    #[test]
    fn baseline_is_not_learned_while_the_icon_is_alerting() {
        let cache = TrayIconCache::default();
        let key = "tray:306";
        let normal = solid_icon_32([30, 175, 65, 255]);
        let avatar = solid_icon_32([200, 40, 40, 255]);

        cache.insert_live_if_changed(key, avatar.clone(), 1);
        assert!(!cache.insert_live_if_changed(key, avatar.clone(), 2));
        // 提醒态下学习会把角标当成常态，之后常态图标反而被判为提醒。
        cache.raise_attention(key, Some(7), crate::attention::AttentionReason::IconUpdate);
        assert!(!cache.learn_baseline(key));
        cache.stop_flash(key);
        assert!(cache.learn_baseline(key));
        assert_eq!(cache.classify_icon(key), IconState::Normal);
        assert!(cache.insert_live_if_changed(key, normal.clone(), 3));
        assert_eq!(cache.classify_icon(key), IconState::Alert);
    }

    #[test]
    fn registered_candidates_fall_back_to_the_only_surviving_instance() {
        // 归属进程精确命中优先。
        let exact = [(1u32, Some(10u32)), (2, Some(20))];
        assert_eq!(pick_registered_candidate(exact.iter().copied(), Some(20)), Some(2));
        // 多开实例关掉一个后归属失效：该注册项只剩唯一候选时按注册项兜底。
        let survivor = [(2u32, Some(20u32))];
        assert_eq!(pick_registered_candidate(survivor.iter().copied(), Some(10)), Some(2));
        // 仍有多个候选且归属都不匹配时不能乱猜。
        let ambiguous = [(1u32, Some(10u32)), (2, Some(20))];
        assert_eq!(pick_registered_candidate(ambiguous.iter().copied(), Some(30)), None);
        // 归属未知时任意候选都算精确命中。
        assert_eq!(pick_registered_candidate(survivor.iter().copied(), None), Some(2));
        let empty: [(u32, Option<u32>); 0] = [];
        assert_eq!(pick_registered_candidate(empty.iter().copied(), Some(10)), None);
    }

    #[test]
    fn a_stable_icon_is_never_treated_as_a_broken_capture() {
        let cache = TrayIconCache::default();
        let key = "tray:302";
        let stable = solid_icon_32([30, 175, 65, 255]);
        let registry = solid_icon_32([90, 90, 90, 255]);

        assert!(cache.insert_live_if_changed(key, stable.clone(), 1));
        // 抓图持续成功时，即使图标没变也要更新实时采样代次。
        assert!(!cache.insert_live_if_changed(key, stable.clone(), 2));
        assert!(!cache.insert_live_if_changed(key, stable.clone(), 3));
        assert!(cache.has_live_sample(key, 3));
        assert!(!cache.insert_if_changed(key, registry.clone(), 4));
        assert_eq!(cache.get(key).unwrap().px, stable.px);
    }

    #[test]
    fn registry_only_polls_keep_the_last_live_tray_icon() {
        let cache = TrayIconCache::default();
        let key = "tray:303";
        let original = solid_icon_32([90, 90, 90, 255]);
        let online = solid_icon_32([30, 175, 65, 255]);

        // 应用启动时 Shell 保存原始图标，登录后只有 Explorer 的托盘画面更新。
        cache.sync_active_ids(&HashSet::from([303]));
        assert!(cache.insert_if_changed(key, original.clone(), 1));
        cache.record_snapshot_hash(303, 42, 1);
        assert!(cache.snapshot_unchanged(303, 42));
        assert!(cache.insert_live_if_changed(key, online.clone(), 2));

        // 持续操作期间可能只有注册扫描。原始快照即使重新编码也不能覆盖在线状态。
        assert!(cache.snapshot_unchanged(303, 42));
        assert!(!cache.snapshot_unchanged(303, 43));
        assert!(!cache.insert_if_changed(key, original, 3));
        cache.record_snapshot_hash(303, 43, 3);
        assert!(cache.snapshot_unchanged(303, 43));
        assert!(cache.has_live_sample(key, 2));
        assert_eq!(cache.get(key).unwrap().px, online.px);

        // 恢复采样后仍能立即跟随 Explorer 更新。
        let next = solid_icon_32([200, 40, 40, 255]);
        assert!(cache.insert_live_if_changed(key, next.clone(), 4));
        assert_eq!(cache.get(key).unwrap().px, next.px);

        // 注册项注销后，即使重启时快照完全相同也要重新加载。
        cache.sync_active_ids(&HashSet::new());
        assert!(!cache.snapshot_unchanged(303, 43));
    }

    #[test]
    fn baseline_is_never_learned_from_a_registry_snapshot() {
        let cache = TrayIconCache::default();
        let key = "tray:304";
        let registry = solid_icon_32([90, 90, 90, 255]);
        cache.insert_if_changed(key, registry.clone(), 1);
        // 只有实时抓图才能学成基线，避免把陈旧的离线图标当成常态。
        assert!(!cache.learn_baseline(key));
        assert_eq!(cache.classify_icon(key), IconState::Unknown);
    }

    #[test]
    fn icons_look_same_tolerates_minor_antialiasing() {
        let base = solid_icon_32([30, 175, 65, 255]);
        let mut nudged_px = base.px.as_ref().clone();
        nudged_px[0] = nudged_px[0].saturating_add(2);
        let nudged = crate::ui::IconPixels { w: base.w, h: base.h, px: std::sync::Arc::new(nudged_px) };
        let different = solid_icon_32([200, 40, 40, 255]);
        assert!(icons_look_same(&base, &base));
        assert!(icons_look_same(&base, &nudged));
        assert!(!icons_look_same(&base, &different));
    }

    #[test]
    fn instance_identity_distinguishes_same_name_multi_open_items() {
        let make = |key: &str, pid: u32, hwnd: isize| TrayItem {
            key: key.into(),
            name: "微信".into(),
            native_tip: None,
            uia_key: Some(key.into()),
            registration: Some(pid as u64),
            legacy_slot: None,
            legacy_keys: Vec::new(),
            overflow: false,
            app_exe: Some(r"C:\Apps\WeChat\WeChat.exe".into()),
            app_icon_key: None,
            owner_pid: Some(pid),
            app_hwnds: Vec::new(),
            callback_hwnd: Some(hwnd),
            callback_uid: Some(1),
            owner_pids: vec![pid],
        };
        let a = make("tray:1", 1001, 0x1000);
        let b = make("tray:2", 1002, 0x2000);

        // 窗口句柄精确命中，互不干扰。
        assert!(a.belongs_to_hwnd(0x1000));
        assert!(!a.belongs_to_hwnd(0x2000));
        assert!(b.belongs_to_hwnd(0x2000));
        assert!(!b.belongs_to_hwnd(0x1000));

        // 进程与回调窗口都是实例级判别依据。
        assert_ne!(a.callback_hwnd, b.callback_hwnd);
        assert_ne!(a.owner_pid, b.owner_pid);
        assert_ne!(a.owner_pids, b.owner_pids);
    }

    #[test]
    fn shell_badge_stays_visible_after_timeout_and_registry_refresh_until_acknowledged() {
        use crate::attention::AttentionReason;
        use crate::dock::icons::IconCache;
        use crate::ui::Surface;

        let item = registered_tray_item("chat.exe", 100);
        let key = &item.key;
        let cache = TrayIconCache::default();
        let app_icons = IconCache::default();
        let original = solid_icon_32([90, 90, 90, 255]);
        let online = solid_icon_32([30, 175, 65, 255]);
        cache.insert_if_changed(key, original.clone(), 1);
        cache.insert_live_if_changed(key, online.clone(), 2);
        cache.insert_live_if_changed(key, online, 3);

        // 走顶栏实际使用的图标绘制路径，比较右上角红点与未提醒时的像素。
        let render = || {
            let mut pixels = [0u32; 32 * 32];
            let mut sf = Surface { w: 32, h: 32, ptr: pixels.as_mut_ptr(), clip: None };
            crate::topbar::tray_popover::draw_shelf_item_icon_with_attention(
                &mut sf, &mut DibTarget::default(), Default::default(), &item, &app_icons, &cache,
                16.0, 16.0, 16.0, false, 1.0, cache.attention_visual(key),
            );
            pixels
        };
        let normal = render();
        cache.raise_attention(key, Some(7), AttentionReason::ShellHook);
        let alert = render();
        assert_ne!(alert[9 * 32 + 23], normal[9 * 32 + 23]);

        // 模拟十分钟内只有注册表刷新。常亮提醒仍要阻止基线学习，并能被点击清除。
        let later = Instant::now() + Duration::from_secs(600);
        assert_eq!(cache.attention.lock().unwrap().advance(later), (None, true));
        assert!(!cache.insert_if_changed(key, original, 4));
        assert_eq!(render(), alert);
        assert!(!cache.learn_baseline(key));
        assert!(cache.stop_flash(key));
        assert_eq!(render(), normal);
    }

    #[test]
    fn tray_item_settings_id_and_event_driven_attention_work_without_opening_overflow() {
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
            app_icon_key: None,
            owner_pid: None,
            app_hwnds: Vec::new(), callback_hwnd: None, callback_uid: None, owner_pids: Vec::new(),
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

        // 提醒完全由事件驱动：图标缓存与提醒状态互不影响，点击/切入前台后立即停止。
        let cache = TrayIconCache::default();
        let key = "tray:100";
        let icon = solid_icon_32([30, 175, 65, 255]);
        cache.insert_if_changed(key, icon.clone(), 1);
        assert!(!cache.is_flashing(key));
        // 单次真实更新即可起闪（上游已过滤无变化事件）。
        assert_eq!(cache.note_attention_event(key, Some(7)), crate::attention::Outcome::Raised);
        assert_eq!(cache.note_attention_event(key, Some(7)), crate::attention::Outcome::Refreshed);
        assert!(cache.is_flashing(key));
        assert_eq!(cache.attention_reason(key), Some(crate::attention::AttentionReason::IconUpdate));
        // 图标像素不受提醒状态影响，提醒视觉由渲染层叠加。
        assert_eq!(cache.get(key).unwrap().px, icon.px);
        assert!(cache.attention_visual(key).is_some());

        assert!(cache.stop_flash(key));
        assert!(!cache.is_flashing(key));
        assert!(cache.attention_visual(key).is_none());
        // 切入该应用前台同样立即停止。
        cache.raise_attention(key, Some(7), crate::attention::AttentionReason::ShellHook);
        assert!(cache.stop_flash_for_pid(7));
        assert!(!cache.has_active_flashes());
    }
}
