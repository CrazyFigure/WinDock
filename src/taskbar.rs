//! Win11 多屏任务栏发现、显隐、防回弹 Hook、恢复记录读写。
//!
//! 安全策略：先创建双栏与守护进程并落盘 `taskbar_recovery.json`，再隐藏任务栏；
//! 退出/崩溃/卡死时按记录 100% 还原任务栏可见性与原始 `ABS_AUTOHIDE` 状态。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use windows::core::w;
use windows::Win32::Foundation::{
    GetLastError, SetLastError, BOOL, COLORREF, ERROR_ACCESS_DENIED, ERROR_SUCCESS, HWND, LPARAM, RECT, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    CreateRectRgn, DeleteObject, GetWindowRgnBox, MonitorFromWindow, RedrawWindow, SetWindowRgn,
    HRGN, MONITOR_DEFAULTTONULL, NULLREGION, RDW_ALLCHILDREN, RDW_FRAME, RDW_INVALIDATE, SIMPLEREGION,
};
use windows::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY};
use windows::Win32::Storage::FileSystem::GetLongPathNameW;
use windows::Win32::Storage::Packaging::Appx::{GetApplicationUserModelId, APPLICATION_USER_MODEL_ID_MAX_LENGTH};
use windows::Win32::System::Threading::{
    OpenProcess, OpenProcessToken, PROCESS_NAME_FORMAT, PROCESS_QUERY_LIMITED_INFORMATION,
    QueryFullProcessImageNameW,
};
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::WindowsAndMessaging::WINEVENT_OUTOFCONTEXT;
use windows::Win32::UI::Shell::{
    SHAppBarMessage, ABM_GETSTATE, ABM_SETSTATE, APPBARDATA, ABS_AUTOHIDE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowExW, FindWindowW, GetClientRect, GetLayeredWindowAttributes, GetWindowLongPtrW, GetWindowRect,
    GetWindowThreadProcessId, IsWindow, IsWindowVisible, PostMessageW, SetLayeredWindowAttributes,
    SetWindowLongPtrW, SetWindowPos,
    ShowWindowAsync, EVENT_OBJECT_SHOW, GWL_EXSTYLE, LAYERED_WINDOW_ATTRIBUTES_FLAGS, LWA_ALPHA,
    SWP_ASYNCWINDOWPOS, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSENDCHANGING, SWP_NOSIZE,
    SWP_NOZORDER, SWP_SHOWWINDOW, SW_HIDE, SW_SHOWNA, WINDOW_EX_STYLE, WS_EX_LAYERED,
};

use crate::config::Store;
use crate::log;
use crate::win32::class_name;

pub const WM_APP_TASKBAR_RESHOW: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 20;

/// 当前处于「隐藏态」的任务栏句柄（防回弹 Hook 依据）。
static HIDDEN: Mutex<Vec<isize>> = Mutex::new(Vec::new());
static HOOK: Mutex<Option<isize>> = Mutex::new(None);
static MAIN_HWND: Mutex<isize> = Mutex::new(0);
/// 隐藏所有权门禁：只有 WinDock 仍处于「隐藏任务栏模式」时才允许隐藏。
///
/// 卡住的点击线程、遮罩线程与看门狗都可能在 `restore_all()` 之后才收尾并调用 `hide_window`，
/// 把已经还原的任务栏再次隐藏且无人还原（表现为退出 WinDock 后原生任务栏不出现）。
static HIDE_ALLOWED: AtomicBool = AtomicBool::new(false);
/// 门禁拒绝隐藏只记一次日志，避免刷屏。
static HIDE_REFUSED_LOGGED: AtomicBool = AtomicBool::new(false);
/// 进程正在退出：后台线程不得再借用任务栏或创建遮罩。
static EXITING: AtomicBool = AtomicBool::new(false);

/// 标记进程正在退出：立即交出隐藏所有权，并阻止后台线程继续借用任务栏。
pub fn mark_exiting() {
    EXITING.store(true, Ordering::SeqCst);
    HIDE_ALLOWED.store(false, Ordering::SeqCst);
}

/// 进程是否正在退出。
pub fn is_exiting() -> bool {
    EXITING.load(Ordering::SeqCst)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RecoveryRecord {
    pub session_id: String,
    pub main_pid: u32,
    pub explorer_pid: u32,
    pub original_autohide_state: u32,
    // 旧版记录都按全局任务栏状态恢复，保留这条兼容规则。
    #[serde(default = "legacy_restore_autohide")]
    restore_autohide: bool,
    pub hidden_hwnds: Vec<isize>,
    /// 记录 WinDock 接管的副屏绘制区域和分层样式，供退出或崩溃时恢复。
    #[serde(default)]
    secondary_clips: Vec<SecondaryClip>,
    pub hidden_at_unix: u64,
    #[serde(default)]
    pub abnormal_pause: bool,
}

/// 保存副屏任务栏可恢复的原始区域，以及 WinDock 是否拥有新增的分层样式。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct SecondaryClip {
    hwnd: isize,
    full_region: bool,
    #[serde(default)]
    preserve_region: bool,
    #[serde(default)]
    added_layer: bool,
}

/// 兼容尚未区分局部接管和全局自动隐藏的恢复记录。
fn legacy_restore_autohide() -> bool {
    true
}

pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 进程映像原始路径（保留大小写），失败返回空串。
pub fn process_image_raw(pid: u32) -> String {
    if pid == 0 {
        return String::new();
    }
    unsafe {
        let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return String::new();
        };
        let mut buf = [0u16; 1024];
        let mut size = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            h,
            PROCESS_NAME_FORMAT(0),
            windows::core::PWSTR(buf.as_mut_ptr()),
            &mut size,
        )
        .is_ok();
        let _ = windows::Win32::Foundation::CloseHandle(h);
        if !ok {
            return String::new();
        }
        crate::win32::from_wide(&buf[..size as usize])
    }
}

/// 查询进程的 Windows 应用标识，系统组件、商店应用和其他安装位置的包使用同一入口。
pub(crate) fn process_app_user_model_id(pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }
    // 返回的长度包含结尾空字符，普通 Win32 进程没有包应用标识。
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buffer = [0u16; APPLICATION_USER_MODEL_ID_MAX_LENGTH as usize + 1];
        let mut len = buffer.len() as u32;
        let status = GetApplicationUserModelId(process, &mut len, windows::core::PWSTR(buffer.as_mut_ptr()));
        let _ = windows::Win32::Foundation::CloseHandle(process);
        status.ok().ok()?;
        let id = crate::win32::from_wide(&buffer);
        (!id.is_empty()).then_some(id)
    }
}

/// 统一归一化可执行文件路径为小写长路径（展开 `WPSOFF~1` 等 8.3 短路径并剥离 `\\?\` 前缀）。
pub fn canonical_exe_lower(path: &str) -> String {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let resolved = if trimmed.contains('~') {
        let wide_in = crate::win32::wide(trimmed);
        let mut buf = [0u16; 1024];
        let n = unsafe {
            GetLongPathNameW(
                windows::core::PCWSTR(wide_in.as_ptr()),
                Some(&mut buf),
            )
        };
        if n > 0 && (n as usize) < buf.len() {
            crate::win32::from_wide(&buf[..n as usize])
        } else {
            trimmed.to_string()
        }
    } else {
        trimmed.to_string()
    };
    resolved
        .strip_prefix(r"\\?\")
        .unwrap_or(&resolved)
        .to_lowercase()
}

/// 进程映像文件名（小写长路径），失败返回空串。
pub fn process_image(pid: u32) -> String {
    canonical_exe_lower(&process_image_raw(pid))
}

/// 判断目标进程是否处于管理员提权（或受 UIPI 保护）状态，用于决定点击后的光标提前归位策略。
pub fn is_process_elevated(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    unsafe {
        let handle = match OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
            Ok(h) => h,
            Err(err) => return err.code() == ERROR_ACCESS_DENIED.to_hresult(),
        };
        let mut token = windows::Win32::Foundation::HANDLE::default();
        let elevated = if OpenProcessToken(handle, TOKEN_QUERY, &mut token).is_ok() {
            let mut info = TOKEN_ELEVATION::default();
            let mut size = 0u32;
            let ok = GetTokenInformation(
                token,
                TokenElevation,
                Some((&mut info as *mut TOKEN_ELEVATION).cast()),
                std::mem::size_of::<TOKEN_ELEVATION>() as u32,
                &mut size,
            )
            .is_ok();
            let _ = windows::Win32::Foundation::CloseHandle(token);
            ok && info.TokenIsElevated != 0
        } else {
            false
        };
        let _ = windows::Win32::Foundation::CloseHandle(handle);
        elevated
    }
}

pub fn window_pid(hwnd: HWND) -> u32 {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    pid
}

/// 枚举本会话 Explorer 的全部任务栏窗口（主屏 Shell_TrayWnd + 副屏 Shell_SecondaryTrayWnd）。
pub fn find_taskbars() -> Vec<HWND> {
    let mut out = Vec::new();
    if let Some(main) = primary_taskbar() {
        out.push(main);
    }
    unsafe {
        let list = &mut out as *mut Vec<HWND> as isize;
        let _ = windows::Win32::UI::WindowsAndMessaging::EnumWindows(Some(enum_secondary), LPARAM(list));
    }
    out
}

/// 原生通知区所在的主任务栏，确认它属于当前 Explorer。
pub fn primary_taskbar() -> Option<HWND> {
    let hwnd = unsafe { FindWindowW(w!("Shell_TrayWnd"), None).ok()? };
    is_explorer_window(hwnd).then_some(hwnd)
}

unsafe extern "system" fn enum_secondary(hwnd: HWND, lparam: LPARAM) -> BOOL {
    if class_name(hwnd) == "Shell_SecondaryTrayWnd" && is_explorer_window(hwnd) {
        let list = &mut *(lparam.0 as *mut Vec<HWND>);
        list.push(hwnd);
    }
    BOOL::from(true)
}

/// 校验窗口归属进程确为本会话 explorer.exe。
pub fn is_explorer_window(hwnd: HWND) -> bool {
    let img = process_image(window_pid(hwnd));
    img.ends_with("\\explorer.exe")
}

pub fn abm_state() -> u32 {
    unsafe {
        let mut data = APPBARDATA {
            cbSize: std::mem::size_of::<APPBARDATA>() as u32,
            ..Default::default()
        };
        SHAppBarMessage(ABM_GETSTATE, &mut data) as u32
    }
}

/// 设置任务栏自动隐藏（ABS_AUTOHIDE），返回是否改变。
pub fn set_autohide(enable: bool) -> bool {
    let cur = abm_state();
    let want = if enable { ABS_AUTOHIDE } else { 0 };
    if (cur & ABS_AUTOHIDE) == want {
        return false;
    }
    let Some(hwnd) = primary_taskbar() else { return false };
    unsafe {
        let mut data = APPBARDATA {
            cbSize: std::mem::size_of::<APPBARDATA>() as u32,
            hWnd: hwnd,
            lParam: LPARAM(((cur & !ABS_AUTOHIDE) | want) as isize),
            ..Default::default()
        };
        SHAppBarMessage(ABM_SETSTATE, &mut data);
    }
    true
}

pub fn hide_window(hwnd: HWND) {
    // 与所有权变更共用锁，防止后台线程在某块屏交还 Explorer 后补发隐藏请求。
    let owned = HIDDEN.lock().unwrap_or_else(|e| e.into_inner());
    if !HIDE_ALLOWED.load(Ordering::SeqCst) {
        if !HIDE_REFUSED_LOGGED.swap(true, Ordering::SeqCst) {
            log::log("任务栏隐藏门禁: 已恢复或正在退出，拒绝迟到的隐藏请求");
        }
        return;
    }
    if !owned.contains(&(hwnd.0 as isize)) {
        // 借用主任务栏时打开的托盘折叠窗也需要收尾，它有自己的窗口句柄。
        let popup = matches!(class_name(hwnd).as_str(),
            "TopLevelWindowForOverflowXamlIsland" | "NotifyIconOverflowWindow" | "Xaml_WindowedPopupClass");
        if !popup || !primary_taskbar().is_some_and(|tray| {
            owned.contains(&(tray.0 as isize)) && window_pid(hwnd) == window_pid(tray)
        }) {
            return;
        }
    }
    unsafe {
        let _ = ShowWindowAsync(hwnd, SW_HIDE);
    }
}

pub fn show_window(hwnd: HWND) {
    unsafe {
        let _ = ShowWindowAsync(hwnd, SW_SHOWNA);
    }
}

pub fn is_visible(hwnd: HWND) -> bool {
    unsafe { IsWindow(hwnd).as_bool() && IsWindowVisible(hwnd).as_bool() }
}

/// 窗口区域坐标以窗口左上角为原点，任务栏尺寸可能随显示设置变更。
fn full_window_region(hwnd: HWND) -> Option<RECT> {
    let mut bounds = RECT::default();
    unsafe { GetWindowRect(hwnd, &mut bounds) }.ok()?;
    Some(RECT { left: 0, top: 0, right: bounds.right - bounds.left, bottom: bounds.bottom - bounds.top })
}

/// Win11 默认高度的任务栏挤满后，开始按钮会从约 45×48 缩到 33×48。
/// 用同一窗口的宽高比识别紧凑布局，避免把不同 DPI 或整体变矮的小任务栏当成异常。
fn compact_buttons(start: RECT) -> bool {
    start.right > 0 && start.right * 4 < start.bottom * 3
}

/// Explorer 会异步撤销托盘图标的临时提升。窗口已显示时，通知区仍可能占用旧宽度。
fn notify_area_width(tray: HWND) -> Option<i32> {
    let notify = unsafe { FindWindowExW(tray, None, w!("TrayNotifyWnd"), None) }.ok()?;
    full_window_region(notify).map(|r| r.right).filter(|&width| width > 0)
}

/// 隐藏期间托盘和应用按钮可能挤满主屏，空间释放后 Explorer 仍沿用紧凑布局。
/// 只让 XAML 内容重新测量一次宽松布局，再按实际可用宽度排版，由系统决定最终图标大小。
fn refresh_primary_buttons(tray: HWND, previous_width: Option<i32>) {
    unsafe {
        let Ok(start) = FindWindowExW(tray, None, w!("Start"), None) else { return };
        if !full_window_region(start).is_some_and(compact_buttons) {
            return;
        }
        // 等通知区缩小且连续两次读数稳定。没有临时提升或宽度未变时，最多额外等待半秒。
        if let Some(before) = previous_width {
            let mut last = notify_area_width(tray);
            for _ in 0..10 {
                std::thread::sleep(Duration::from_millis(50));
                if !full_window_region(start).is_some_and(compact_buttons) {
                    return;
                }
                let Some(width) = notify_area_width(tray) else { break };
                if width < before && last == Some(width) {
                    break;
                }
                last = Some(width);
            }
        }
        let Ok(content) = FindWindowExW(tray, None, w!("Windows.UI.Composition.DesktopWindowContentBridge"), None)
            else { return };
        let pid = window_pid(tray);
        let mut client = RECT::default();
        if window_pid(content) != pid || GetClientRect(tray, &mut client).is_err()
            || client.right <= client.bottom || client.bottom <= 0 || full_window_region(content) != Some(client)
            || !crate::win32::window_responsive(content, 80)
        {
            return;
        }
        // 留出从紧凑按钮恢复到常规按钮的宽度差。只调整内容子窗，不改变任务栏和工作区。
        let flags = SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS;
        let width = client.right + client.right / 2;
        if SetWindowPos(content, None, 0, 0, width, client.bottom, flags).is_err() {
            return;
        }
        // 同一帧内连续改宽会合并为一次布局。若此时发生切屏，按最新客户区归位。
        std::thread::sleep(Duration::from_millis(50));
        if window_pid(content) == pid && window_pid(tray) == pid {
            let mut current = RECT::default();
            if GetClientRect(tray, &mut current).is_ok() && current.right > 0 && current.bottom > 0 {
                client = current;
            }
            if SetWindowPos(content, None, 0, 0, client.right, client.bottom, flags).is_ok() {
                // 异步归位后按钮通常再过一帧才更新。确实需要小图标时尊重 Explorer 的决定。
                for _ in 0..4 {
                    std::thread::sleep(Duration::from_millis(25));
                    if full_window_region(content) == Some(client) && !full_window_region(start).is_some_and(compact_buttons) {
                        break;
                    }
                }
            }
        }
    }
}

/// Explorer 有时用完整矩形表示无裁剪。更复杂的原生区域留给 Explorer 管理。
fn unclipped_region(hwnd: HWND) -> Option<bool> {
    let mut bounds = RECT::default();
    let kind = unsafe { GetWindowRgnBox(hwnd, &mut bounds) };
    let full_region = kind == SIMPLEREGION && full_window_region(hwnd) == Some(bounds);
    (kind.0 == 0 || full_region).then_some(full_region)
}

/// 扩展样式可以合法地为零，用 LastError 区分零值和调用失败。
fn window_ex_style(hwnd: HWND) -> Option<WINDOW_EX_STYLE> {
    unsafe {
        SetLastError(ERROR_SUCCESS);
        let style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        (style != 0 || GetLastError() == ERROR_SUCCESS).then_some(WINDOW_EX_STYLE(style as u32))
    }
}

fn set_window_ex_style(hwnd: HWND, style: WINDOW_EX_STYLE) -> bool {
    unsafe {
        SetLastError(ERROR_SUCCESS);
        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, style.0 as isize) != 0 || GetLastError() == ERROR_SUCCESS
    }
}

/// 只匹配 WinDock 写入的纯全透明样式，保留原有的半透明或色键分层。
fn has_hidden_layer(hwnd: HWND) -> bool {
    let mut alpha = 0;
    let mut key = COLORREF::default();
    let mut flags = LAYERED_WINDOW_ATTRIBUTES_FLAGS::default();
    unsafe { GetLayeredWindowAttributes(hwnd, Some(&mut key), Some(&mut alpha), Some(&mut flags)) }
        .is_ok() && flags == LWA_ALPHA && alpha == 0 && key == COLORREF(0)
}

/// 任务栏区域会被 Explorer 重设。窗口的全局透明度独立于区域和显示状态。
fn set_secondary_transparent(hwnd: HWND, hidden: bool) -> bool {
    let Some(style) = window_ex_style(hwnd) else { return false };
    let layered = style.contains(WS_EX_LAYERED);
    if (hidden && layered && has_hidden_layer(hwnd)) || (!hidden && !layered) {
        return true;
    }
    // 修改跨进程窗口样式前先确认 Explorer 仍可处理消息。
    if !crate::win32::window_responsive(hwnd, 80) {
        return false;
    }
    if !hidden {
        // 先撤销全透明，再退出分层，避免合成器沿用最后一帧的零透明度。
        unsafe { let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA); }
        if !set_window_ex_style(hwnd, WINDOW_EX_STYLE(style.0 & !WS_EX_LAYERED.0)) {
            return false;
        }
        // 退出分层后请 Explorer 重新绘制原生窗口及其子窗口，保留当前其他扩展样式。
        unsafe {
            let _ = SetWindowPos(hwnd, None, 0, 0, 0, 0, SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE
                | SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS);
            let _ = RedrawWindow(hwnd, None, None, RDW_INVALIDATE | RDW_FRAME | RDW_ALLCHILDREN);
        }
        return window_ex_style(hwnd).is_some_and(|style| !style.contains(WS_EX_LAYERED));
    }
    if !layered && !set_window_ex_style(hwnd, style | WS_EX_LAYERED) {
        return false;
    }
    if unsafe { SetLayeredWindowAttributes(hwnd, COLORREF(0), 0, LWA_ALPHA) }.is_ok() {
        return true;
    }
    // 设置透明度失败时撤销新增样式，后续保持原来的区域遮蔽。
    let _ = set_secondary_transparent(hwnd, false);
    false
}

impl SecondaryClip {
    /// 上次退出可能只恢复了窗口区域，不能把遗留的全透明层记作 Explorer 的原始样式。
    fn from_window(hwnd: HWND) -> Option<Self> {
        let region = unclipped_region(hwnd);
        let added_layer = window_ex_style(hwnd).is_some_and(|style| !style.contains(WS_EX_LAYERED) || has_hidden_layer(hwnd));
        (region.is_some() || added_layer).then_some(Self {
            hwnd: hwnd.0 as isize,
            full_region: region.unwrap_or(false),
            preserve_region: region.is_none(),
            added_layer,
        })
    }

    /// 先设透明度再维护窗口区域。恢复时先还原区域，最后恢复正常绘制。
    fn apply(self, clip: bool) -> bool {
        let hwnd = HWND(self.hwnd as *mut _);
        if clip {
            let transparent = self.added_layer && set_secondary_transparent(hwnd, true);
            let clipped = !self.preserve_region && self.apply_region(true);
            transparent || clipped
        } else {
            let region_restored = self.preserve_region || self.apply_region(false);
            // 兼容已把残留全透明层误记为 added_layer=false 的旧记录。
            let layer_restored = (!self.added_layer && !has_hidden_layer(hwnd)) || set_secondary_transparent(hwnd, false);
            region_restored && layer_restored
        }
    }

    fn apply_region(self, clip: bool) -> bool {
        let hwnd = HWND(self.hwnd as *mut _);
        let kind = unsafe { GetWindowRgnBox(hwnd, &mut RECT::default()) };
        if (clip && (kind == NULLREGION || unclipped_region(hwnd).is_none()))
            || (!clip && kind != NULLREGION)
        {
            return true;
        }
        if !crate::win32::window_responsive(hwnd, 80) {
            return false;
        }
        unsafe {
            if !clip && !self.full_region {
                return SetWindowRgn(hwnd, HRGN::default(), true) != 0;
            }
            let bounds = if clip { RECT::default() } else {
                let Some(bounds) = full_window_region(hwnd) else { return false };
                bounds
            };
            let region = CreateRectRgn(bounds.left, bounds.top, bounds.right, bounds.bottom);
            if region.is_invalid() {
                return false;
            }
            if SetWindowRgn(hwnd, region, true) == 0 {
                // 成功后 GDI 对象由 Windows 接管，只有失败才由调用方释放。
                let _ = DeleteObject(region);
                return false;
            }
        }
        true
    }

    /// 显示事件和 AppBar 状态切换都可能再次改变区域，需读取实际结果。
    fn released(self) -> bool {
        let hwnd = HWND(self.hwnd as *mut _);
        (self.preserve_region || unsafe { GetWindowRgnBox(hwnd, &mut RECT::default()) } != NULLREGION)
            && window_ex_style(hwnd).is_some_and(|style| {
                !style.contains(WS_EX_LAYERED) || (!self.added_layer && !has_hidden_layer(hwnd))
            })
    }
}

/// 常驻任务栏偶尔仍停在自动隐藏位置，只露出屏幕边缘。仅在同一屏底部已有匹配的
/// 工作区预留时归位，避免误移动上下排列的其他屏幕、侧边任务栏或其他 AppBar。
fn bottom_restore_top(bar: RECT, screen: RECT, work: RECT) -> Option<i32> {
    let height = bar.bottom - bar.top;
    (height > 0 && bar.left == screen.left && bar.right == screen.right
        && screen.bottom - work.bottom == height
        && bar.top > work.bottom && bar.top <= screen.bottom).then_some(work.bottom)
}

/// 从自动隐藏切回常驻时，WS_VISIBLE 并不保证任务栏已滑回屏幕。
fn secondary_in_place(hwnd: HWND, monitors: &[crate::win32::MonitorInfo]) -> bool {
    let mut bar = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut bar) }.is_err() || bar.right <= bar.left || bar.bottom <= bar.top {
        return false;
    }
    // 工作区可能比窗口位置晚更新。只剩边缘可见时继续等待预留生效，不能提前清除恢复记录。
    let center_x = bar.left + (bar.right - bar.left) / 2;
    let center_y = bar.top + (bar.bottom - bar.top) / 2;
    let mut on_screen = false;
    for monitor in monitors {
        let screen = monitor.rect;
        on_screen |= (screen.left..screen.right).contains(&center_x)
            && (screen.top..screen.bottom).contains(&center_y);
        if let Some(top) = bottom_restore_top(bar, screen, monitor.work) {
            // 防止 Explorer 在 WM_WINDOWPOSCHANGING 中又套用尚未刷新的缩回坐标。
            unsafe {
                let _ = SetWindowPos(hwnd, None, bar.left, top, 0, 0,
                    SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOSENDCHANGING | SWP_ASYNCWINDOWPOS);
            }
            // 跨线程移动异步完成，下一轮再核实。
            return false;
        }
    }
    on_screen
}

impl RecoveryRecord {
    pub fn load(store: &Store) -> Option<Self> {
        let text = std::fs::read_to_string(store.recovery_path()).ok()?;
        match serde_json::from_str::<RecoveryRecord>(&text) {
            Ok(r) => Some(r),
            Err(e) => {
                log::log(&format!("恢复记录解析失败: {e}"));
                None
            }
        }
    }

    pub fn save(&self, store: &Store) -> bool {
        serde_json::to_vec_pretty(self)
            .is_ok_and(|bytes| crate::config::write_atomic(&store.recovery_path(), &bytes, false))
    }

    pub fn clear(store: &Store) {
        let _ = std::fs::remove_file(store.recovery_path());
    }

    /// 独立恢复入口：按记录还原任务栏可见性与原始自动隐藏状态（不依赖主进程状态）。
    pub fn restore(&self) -> bool {
        HIDDEN.lock().unwrap_or_else(|e| e.into_inner()).clear();
        // Explorer 已重建时新窗口由系统管理，旧句柄可能已被其他窗口复用。
        let bars: Vec<_> = find_taskbars().into_iter().filter(|&hwnd| {
            self.hidden_hwnds.contains(&(hwnd.0 as isize)) && window_pid(hwnd) == self.explorer_pid
        }).collect();
        // 先记录通知区宽度并撤销副屏遮蔽，让 Explorer 在原生样式下完成自动隐藏切换和布局。
        let primary = bars.iter().copied().find(|&hwnd| class_name(hwnd) == "Shell_TrayWnd");
        let notify_width = primary.and_then(notify_area_width);
        let clip_for = |hwnd: HWND| self.secondary_clips.iter().find(|clip| clip.hwnd == hwnd.0 as isize);
        for &hwnd in &bars {
            if let Some(clip) = clip_for(hwnd) {
                clip.apply(false);
            }
        }
        for &hwnd in &bars {
            show_window(hwnd);
        }
        let autohide = if self.restore_autohide {
            let original = self.original_autohide_state & ABS_AUTOHIDE != 0;
            set_autohide(original);
            original
        } else {
            abm_state() & ABS_AUTOHIDE != 0
        };
        if bars.is_empty() {
            return !self.restore_autohide || (abm_state() & ABS_AUTOHIDE != 0) == autohide;
        }
        // 所有屏幕共用超时，连续两次确认可绘制后才清除记录。原本自动隐藏时允许窗口缩回。
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut ready_last_check = false;
        loop {
            std::thread::sleep(Duration::from_millis(100));
            let state_ready = !self.restore_autohide || (abm_state() & ABS_AUTOHIDE != 0) == autohide;
            let mut ready = state_ready;
            for &hwnd in &bars {
                if window_pid(hwnd) != self.explorer_pid {
                    continue;
                }
                if let Some(clip) = clip_for(hwnd).filter(|clip| !clip.released()) {
                    ready = false;
                    clip.apply(false);
                }
                if autohide {
                    continue;
                }
                if !is_visible(hwnd) {
                    ready = false;
                    show_window(hwnd);
                } else if state_ready && class_name(hwnd) == "Shell_SecondaryTrayWnd" {
                    ready &= secondary_in_place(hwnd, &crate::win32::all_monitors());
                }
            }
            if ready && ready_last_check {
                // 必须在任务栏切回原有显示状态、通知区释放空间后再触发布局。
                if let Some(tray) = primary.filter(|&hwnd| window_pid(hwnd) == self.explorer_pid) {
                    refresh_primary_buttons(tray, notify_width);
                }
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            ready_last_check = ready;
        }
    }
}

/// 安装防回弹 Hook：隐藏态下 Explorer 偷偷把任务栏设回可见时通知主窗口重隐藏。
pub fn install_hook(main_hwnd: HWND) {
    *MAIN_HWND.lock().unwrap_or_else(|e| e.into_inner()) = main_hwnd.0 as isize;
    let mut guard = HOOK.lock().unwrap_or_else(|e| e.into_inner());
    if guard.is_some() {
        return;
    }
    unsafe {
        let h = SetWinEventHook(
            EVENT_OBJECT_SHOW,
            EVENT_OBJECT_SHOW,
            None,
            Some(on_show_event),
            0,
            0,
            WINEVENT_OUTOFCONTEXT,
        );
        if !h.is_invalid() {
            *guard = Some(h.0 as isize);
        }
    }
}

pub fn uninstall_hook() {
    let mut guard = HOOK.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(h) = guard.take() {
        unsafe {
            let _ = UnhookWinEvent(HWINEVENTHOOK(h as *mut _));
        }
    }
}

unsafe extern "system" fn on_show_event(
    _hook: HWINEVENTHOOK,
    _event: u32,
    hwnd: HWND,
    id_object: i32,
    id_child: i32,
    _thread: u32,
    _time: u32,
) {
    if id_object != 0 || id_child != 0 || hwnd.0.is_null() {
        return;
    }
    let hidden = HIDDEN.lock().unwrap_or_else(|e| e.into_inner());
    if hidden.contains(&(hwnd.0 as isize)) {
        let main = *MAIN_HWND.lock().unwrap_or_else(|e| e.into_inner());
        if main != 0 {
            let _ = PostMessageW(HWND(main as *mut _), WM_APP_TASKBAR_RESHOW, WPARAM(0), LPARAM(hwnd.0 as isize));
        }
    }
}

pub fn is_hidden(hwnd: HWND) -> bool {
    HIDDEN.lock().unwrap_or_else(|e| e.into_inner()).contains(&(hwnd.0 as isize))
}

/// 任务栏控制器：负责隐藏/恢复、临时显示、防回弹熔断。
pub struct TaskbarController {
    pub store: Store,
    pub record: Option<RecoveryRecord>,
    /// 本会话是否处于异常暂停（上次未正常恢复），需用户手动重新开启。
    pub paused: bool,
    temp_show: bool,
    tray_peek: Option<TrayPeek>,
    rehide_count: u32,
    rehide_window_start: u64,
}

impl TaskbarController {
    pub fn new(store: Store) -> Self {
        Self {
            store,
            record: None,
            paused: false,
            temp_show: false,
            tray_peek: None,
            rehide_count: 0,
            rehide_window_start: 0,
        }
    }

    pub fn active(&self) -> bool {
        self.record.is_some()
    }

    /// 启动时检查上次残留记录并修复；若非正常退出则本会话暂停隐藏。
    pub fn recover_previous(&mut self, current_pid: u32) {
        let Some(rec) = RecoveryRecord::load(&self.store) else { return };
        if rec.main_pid == current_pid {
            return;
        }
        log::log(&format!("发现残留恢复记录（pid {}），执行任务栏修复", rec.main_pid));
        let restored = rec.restore();
        self.paused = rec.abnormal_pause || !restored;
        if restored {
            RecoveryRecord::clear(&self.store);
        } else {
            self.record = Some(rec);
        }
    }

    /// 标记异常暂停（供设置页提示）。
    pub fn mark_abnormal(&mut self) {
        if let Some(r) = &mut self.record {
            r.abnormal_pause = true;
            r.save(&self.store);
        }
    }

    /// 根据实际已创建的桌面入口交接任务栏。设置、切屏和 Explorer 重建共用这条路径。
    pub fn sync(&mut self, covered_monitors: &[isize], all_covered: bool, autohide: bool) {
        let bars = find_taskbars();
        let mut wanted: Vec<_> = bars.iter().copied().filter(|&hwnd| {
            let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONULL) };
            covered_monitors.contains(&(monitor.0 as isize))
        }).map(|hwnd| hwnd.0 as isize).collect();
        wanted.sort_unstable();
        if wanted.is_empty() {
            if self.active() {
                self.restore_all();
            }
            return;
        }
        let explorer_pid = window_pid(bars[0]);
        // Windows 的自动隐藏同时影响所有屏，即使 Explorer 尚未创建新副屏的任务栏也要先交还该设置。
        let use_autohide = autohide && all_covered && wanted.len() == bars.len() && !self.temp_show;
        let old = self.record.as_ref();
        let had_autohide = old.is_some_and(|record| record.restore_autohide);
        let already_hidden = HIDE_ALLOWED.load(Ordering::SeqCst);
        let main_pid = std::process::id();
        let old_bars = old.filter(|record| record.explorer_pid == explorer_pid)
            .map_or_else(Vec::new, |record| record.hidden_hwnds.clone());
        let old_clipped = old.filter(|record| record.explorer_pid == explorer_pid)
            .map_or(&[][..], |record| record.secondary_clips.as_slice());
        let mut clipped = Vec::new();
        if !self.temp_show {
            clipped.extend(bars.iter().copied().filter_map(|hwnd| {
                let handle = hwnd.0 as isize;
                if !wanted.contains(&handle) || class_name(hwnd) != "Shell_SecondaryTrayWnd" {
                    return None;
                }
                old_clipped.iter().find(|clip| clip.hwnd == handle).copied()
                    .or_else(|| SecondaryClip::from_window(hwnd))
            }));
        }
        clipped.sort_unstable_by_key(|clip| clip.hwnd);
        if old_bars == wanted && old_clipped == clipped && had_autohide == use_autohide
            && already_hidden != self.temp_show
        {
            // Explorer 更新窗口区域时可能没有发显示事件，依托低频校对补回遮蔽区域。
            for clip in clipped {
                clip.apply(true);
            }
            return;
        }
        let original_state = old.filter(|record| record.restore_autohide)
            .map_or_else(abm_state, |record| record.original_autohide_state);
        let mut record = RecoveryRecord {
            session_id: format!("{main_pid}-{}", now_unix()),
            main_pid,
            explorer_pid,
            original_autohide_state: original_state,
            restore_autohide: had_autohide || use_autohide,
            hidden_hwnds: wanted.clone(),
            secondary_clips: clipped.clone(),
            hidden_at_unix: now_unix(),
            abnormal_pause: false,
        };
        // 先落盘新旧所有权并集，守护进程可以恢复区域、分层样式和全局设置。
        record.hidden_hwnds.extend_from_slice(&old_bars);
        record.hidden_hwnds.sort_unstable();
        record.hidden_hwnds.dedup();
        record.secondary_clips.extend_from_slice(old_clipped);
        record.secondary_clips.sort_unstable_by_key(|clip| clip.hwnd);
        record.secondary_clips.dedup_by_key(|clip| clip.hwnd);
        if !record.save(&self.store) {
            self.restore_all();
            return;
        }
        HIDE_ALLOWED.store(!self.temp_show, Ordering::SeqCst);
        HIDE_REFUSED_LOGGED.store(false, Ordering::SeqCst);
        HIDDEN.lock().unwrap_or_else(|e| e.into_inner()).clone_from(&wanted);
        self.end_tray_peek();
        for clip in &clipped {
            // Explorer 切换自动隐藏时会重绘任务栏，先设透明度挡住接管时的窗口重绘。
            clip.apply(true);
        }
        if use_autohide {
            set_autohide(true);
        } else if had_autohide {
            set_autohide(original_state & ABS_AUTOHIDE != 0);
        }
        let mut clips_released = true;
        for clip in &record.secondary_clips {
            if !clipped.contains(clip) && bars.contains(&HWND(clip.hwnd as *mut _)) {
                clips_released &= clip.apply(false);
            }
        }
        for hwnd in bars {
            let handle = hwnd.0 as isize;
            if wanted.contains(&handle) {
                if self.temp_show {
                    show_window(hwnd);
                } else if !already_hidden || !old_bars.contains(&handle) || is_visible(hwnd) {
                    hide_window(hwnd);
                }
            } else if old_bars.contains(&handle) {
                show_window(hwnd);
            }
        }
        // 正常交接完成后，恢复记录只保留仍归 WinDock 接管的任务栏。
        if clips_released && (record.hidden_hwnds != wanted || record.secondary_clips != clipped || record.restore_autohide != use_autohide) {
            let current = RecoveryRecord {
                hidden_hwnds: wanted, secondary_clips: clipped, restore_autohide: use_autohide, ..record.clone()
            };
            if current.save(&self.store) {
                record = current;
            }
        }
        self.record = Some(record);
    }

    /// 恢复任务栏：撤销隐藏、还原原始自动隐藏状态、清除记录。
    pub fn restore_all(&mut self) {
        // 必须先交出隐藏所有权：`end_tray_peek` 与后台线程的迟到隐藏都不得再把任务栏藏起来。
        HIDE_ALLOWED.store(false, Ordering::SeqCst);
        self.end_tray_peek();
        if let Some(rec) = self.record.take().or_else(|| RecoveryRecord::load(&self.store)) {
            if rec.restore() {
                RecoveryRecord::clear(&self.store);
            } else {
                self.record = Some(rec);
                log::log("Windows 任务栏尚未完成恢复，保留恢复记录以便重试");
            }
        }
        HIDDEN.lock().unwrap_or_else(|e| e.into_inner()).clear();
        self.temp_show = false;
    }

    /// 切换临时显示意图，由下一次同步按当前显示器范围应用。
    pub fn set_temporary_show(&mut self, show: bool) {
        if self.active() {
            self.temp_show = show;
        }
    }

    pub fn temporary_show(&self) -> bool {
        self.temp_show
    }

    /// 仅为一次托盘交互暂停主任务栏的防回弹，其他任务栏继续隐藏。
    pub fn begin_tray_peek(&mut self) -> Option<TrayPeek> {
        if !self.active() || self.temp_show {
            return None;
        }
        let hwnd = primary_taskbar()?;
        if !is_hidden(hwnd) {
            return None;
        }
        let peek = TrayPeek { hwnd: hwnd.0 as isize, active: Arc::new(Mutex::new(true)) };
        self.tray_peek = Some(peek.clone());
        Some(peek)
    }

    /// 用户切换显隐或 Explorer 重启时，撤销后台借用，新的显隐选择优先。
    ///
    /// 撤销时必须补一次隐藏：借用句柄一旦停用，`TrayPeek::set_visible(false)` 就会直接返回 false，
    /// 依赖它收尾的遮罩/交互线程会漏掉隐藏，导致任务栏残留可见并置顶挡住应用窗口。
    pub fn end_tray_peek(&mut self) {
        if let Some(peek) = self.tray_peek.take() {
            *peek.active.lock().unwrap_or_else(|error| error.into_inner()) = false;
            if !self.temp_show && is_visible(peek.hwnd()) {
                log::log("托盘借用结束: 任务栏仍可见，补一次隐藏");
                hide_window(peek.hwnd());
            }
        }
    }

    /// 防回弹只处理发出事件且仍由 WinDock 接管的那个窗口，避开正在借用的主任务栏。
    pub fn run_rehide(&mut self, hwnd: HWND) {
        let Some(record) = &self.record else { return };
        if self.temp_show || !is_hidden(hwnd) || !is_visible(hwnd) || window_pid(hwnd) != record.explorer_pid
            || self.tray_peek.as_ref().is_some_and(|peek| peek.hwnd() == hwnd)
        {
            return;
        }
        if let Some(clip) = record.secondary_clips.iter().find(|clip| clip.hwnd == hwnd.0 as isize) {
            clip.apply(true);
        }
        let now = now_unix();
        if self.rehide_window_start == 0 || now.saturating_sub(self.rehide_window_start) > 10 {
            self.rehide_window_start = now;
            self.rehide_count = 0;
        }
        self.rehide_count += 1;
        if self.rehide_count > 60 {
            // 熔断：10 秒内超过 60 次说明系统持续对抗，放弃重隐藏并记录。
            log::log("任务栏防回弹触发熔断，暂时停止重隐藏");
            return;
        }
        hide_window(hwnd);
    }

}

/// 一次后台托盘交互的任务栏借用。锁内只排队异步窗口操作，保证手动显隐后不会补发旧操作。
#[derive(Clone)]
pub struct TrayPeek {
    hwnd: isize,
    active: Arc<Mutex<bool>>,
}

impl TrayPeek {
    pub fn hwnd(&self) -> HWND {
        HWND(self.hwnd as *mut _)
    }

    pub fn set_visible(&self, visible: bool) -> bool {
        let active = self.active.lock().unwrap_or_else(|error| error.into_inner());
        if !*active {
            return false;
        }
        if visible {
            // 托盘采样借用窗口时沿用 Explorer 当前 Z 序，避免把它的跟随遮罩抬到 Dock 上方。
            return unsafe {
                SetWindowPos(
                    self.hwnd(), None, 0, 0, 0, 0,
                    SWP_SHOWWINDOW | SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_ASYNCWINDOWPOS,
                ).is_ok()
            };
        }
        hide_window(self.hwnd());
        true
    }
}

/// 独立紧急恢复：不依赖主进程，读取记录还原并清理。
pub fn standalone_restore(store: &Store) -> Result<(), String> {
    match RecoveryRecord::load(store) {
        Some(rec) => {
            if !rec.restore() {
                return Err("Windows 任务栏尚未完成恢复".into());
            }
            RecoveryRecord::clear(store);
            log::log("--restore-taskbar: 已按记录恢复任务栏");
            Ok(())
        }
        None => {
            // 无记录时仍兜底显示全部任务栏并取消自动隐藏以外的影响。
            for hwnd in find_taskbars() {
                show_window(hwnd);
            }
            HIDDEN.lock().unwrap_or_else(|e| e.into_inner()).clear();
            Ok(())
        }
    }
}

/// 等待任务栏恢复可见（更新流程用）。
pub fn wait_taskbar_visible(timeout_ms: u32) -> bool {
    let start = std::time::Instant::now();
    while start.elapsed().as_millis() < timeout_ms as u128 {
        if find_taskbars().iter().any(|h| is_visible(*h)) {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn existing_recovery_records_keep_their_original_autohide_behavior() {
        let record: RecoveryRecord = serde_json::from_str(r#"{
            "session_id":"old", "main_pid":12, "explorer_pid":34,
            "original_autohide_state":0, "hidden_hwnds":[56], "hidden_at_unix":78
        }"#).unwrap();
        assert!(record.restore_autohide);
        assert!(record.secondary_clips.is_empty());
        let clip: SecondaryClip = serde_json::from_str(r#"{"hwnd":56,"full_region":true}"#).unwrap();
        assert!(!clip.added_layer);
        assert!(!clip.preserve_region);
    }

    #[test]
    fn compact_buttons_distinguishes_icon_shrink_from_small_taskbar() {
        let button = |right, bottom| RECT { right, bottom, ..Default::default() };
        // 主屏 200% 缩放，图标缩小后任务栏本身高度不变。
        assert!(compact_buttons(button(66, 96)));
        assert!(!compact_buttons(button(90, 96)));
        assert!(compact_buttons(button(41, 60)));
        assert!(!compact_buttons(button(56, 60)));
        assert!(!compact_buttons(button(33, 32)));
        assert!(!compact_buttons(button(0, 0)));
    }

    #[test]
    fn secondary_returns_only_to_its_matching_reserved_bottom() {
        // 左侧副屏 125% 缩放，任务栏缩到边缘仍有两个像素留在屏幕内。
        let screen = RECT { left: -2560, top: 0, right: 0, bottom: 1440 };
        let work = RECT { bottom: 1380, ..screen };
        let hidden = RECT { top: 1438, bottom: 1498, ..screen };
        assert_eq!(bottom_restore_top(hidden, screen, work), Some(1380));
        assert_eq!(bottom_restore_top(RECT { top: 1440, bottom: 1500, ..screen }, screen, work), Some(1380));
        assert_eq!(bottom_restore_top(RECT { top: 1380, ..screen }, screen, work), None);
        // 未预留、其他应用栏占位或另一块屏幕都不能触发纠偏。
        assert_eq!(bottom_restore_top(hidden, screen, screen), None);
        assert_eq!(bottom_restore_top(hidden, screen, RECT { bottom: 1350, ..work }), None);
        assert_eq!(bottom_restore_top(RECT { left: 0, right: 2880, ..hidden }, screen, work), None);
    }

    struct TestWindow(HWND);
    impl Drop for TestWindow {
        fn drop(&mut self) {
            unsafe { let _ = windows::Win32::UI::WindowsAndMessaging::DestroyWindow(self.0); }
        }
    }

    /// 用自己的窗口模拟 Explorer 改回区域，单元测试不接管真实任务栏。
    fn secondary_test_window() -> TestWindow {
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
        };
        TestWindow(unsafe {
            CreateWindowExW(WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE, w!("Static"), None, WS_POPUP,
                -32000, -32000, 64, 24, None, None, crate::win32::hinstance(), None).unwrap()
        })
    }

    #[test]
    fn secondary_reclaims_transparent_layer_even_with_stale_recovery_record() {
        let window = secondary_test_window();
        let before = window_ex_style(window.0).unwrap();
        assert!(set_secondary_transparent(window.0, true));
        // 新会话接管时，上一轮的全透明层已存在，旧记录曾将其误记为系统自带。
        let clip = SecondaryClip::from_window(window.0).unwrap();
        assert!(clip.added_layer);
        let stale = SecondaryClip { added_layer: false, ..clip };
        assert!(!stale.released());
        assert!(stale.apply(false));
        assert!(stale.released());
        assert_eq!(window_ex_style(window.0), Some(before));
    }

    #[test]
    fn secondary_preserves_existing_partial_alpha_and_color_key() {
        use windows::Win32::UI::WindowsAndMessaging::LWA_COLORKEY;
        let window = secondary_test_window();
        let style = window_ex_style(window.0).unwrap() | WS_EX_LAYERED;
        assert!(set_window_ex_style(window.0, style));
        for (alpha, flags) in [(128, LWA_ALPHA), (0, LWA_ALPHA | LWA_COLORKEY)] {
            unsafe { SetLayeredWindowAttributes(window.0, COLORREF(0), alpha, flags).unwrap(); }
            let clip = SecondaryClip::from_window(window.0).unwrap();
            assert!(!clip.added_layer);
            assert!(clip.apply(true));
            assert!(clip.apply(false));
            assert!(clip.released());
            let mut actual = 0;
            let mut actual_flags = LAYERED_WINDOW_ATTRIBUTES_FLAGS::default();
            unsafe { GetLayeredWindowAttributes(window.0, None, Some(&mut actual), Some(&mut actual_flags)).unwrap(); }
            assert_eq!((actual, actual_flags), (alpha, flags));
        }
    }

    #[test]
    fn secondary_transparency_survives_an_explorer_region_reset_and_is_reversible() {
        let window = secondary_test_window();
        let before = window_ex_style(window.0).unwrap();
        let clip = SecondaryClip::from_window(window.0).unwrap();
        assert!(clip.added_layer);
        assert!(clip.apply(true));
        // 窗口已经可见也可能仍被裁空，或在 Explorer 重置区域之后仍然全透明。
        unsafe { let _ = windows::Win32::UI::WindowsAndMessaging::ShowWindow(window.0, SW_SHOWNA); }
        assert!(is_visible(window.0));
        assert!(!clip.released());
        assert_eq!(unsafe { GetWindowRgnBox(window.0, &mut RECT::default()) }, NULLREGION);
        assert_ne!(unsafe { SetWindowRgn(window.0, HRGN::default(), true) }, 0);
        assert!(has_hidden_layer(window.0));
        assert!(!clip.released());
        assert!(clip.apply(false));
        assert!(clip.released());
        assert_eq!(window_ex_style(window.0), Some(before));
        assert_eq!(unclipped_region(window.0), Some(false));

        // 延迟到达的空区域也需要单独修复，不依赖分层样式是否存在。
        assert!(clip.apply_region(true));
        assert!(!clip.released());
        assert!(clip.apply(false));
        assert!(clip.released());

        // 用屏幕外的真实窗口模拟一个尚未完成工作区切换的副屏，不接触用户桌面。
        let rect = RECT { left: -32000, top: -32100, right: -31936, bottom: -31998 };
        let mut monitor = crate::win32::MonitorInfo {
            hmonitor: Default::default(), rect, work: rect, primary: false, dpi: 96,
        };
        assert!(!secondary_in_place(window.0, &[monitor]));
        monitor.work.bottom = rect.bottom - 24;
        assert!(!secondary_in_place(window.0, &[monitor]));
        assert!(secondary_in_place(window.0, &[monitor]));
    }

    #[test]
    fn exe_normalization_and_elevation_checks_work_safely() {
        assert_eq!(canonical_exe_lower(""), "");
        assert_eq!(
            canonical_exe_lower(r"\\?\C:\Software\WeMeet\WeMeetApp.exe"),
            r"c:\software\wemeet\wemeetapp.exe"
        );
        assert!(!is_process_elevated(0));
        assert!(!is_process_elevated(std::process::id()));
    }
}
