//! Win32 小工具：宽字符串、错误信息、路径、DPI、显示器、消息参数拆分等。

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use windows::core::{w, HRESULT, PCWSTR, PWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromPoint, MonitorFromWindow, HDC, HMONITOR, MONITORINFO,
    MONITOR_DEFAULTTONEAREST, MONITOR_FROM_FLAGS,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Diagnostics::Debug::{
    FormatMessageW, FORMAT_MESSAGE_FROM_SYSTEM, FORMAT_MESSAGE_IGNORE_INSERTS,
};
use windows::Win32::UI::Shell::{FOLDERID_LocalAppData, SHGetKnownFolderPath};

/// Windows 文件管理器在 Dock、顶部栏和设置页中的统一显示名。
pub const FILE_MANAGER_NAME: &str = "文件管理器";

/// 只迁移 Explorer 入口曾经使用过的默认名称，保留自定义名称。
pub fn is_legacy_file_manager_label(target: &str, label: &str) -> bool {
    target
        .rsplit(['\\', '/'])
        .next()
        .is_some_and(|file| file.eq_ignore_ascii_case("explorer.exe"))
        && matches!(label, "访达" | "应用管理器")
}

/// 转为以 0 结尾的 UTF-16。
pub fn wide(s: impl AsRef<OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain(std::iter::once(0)).collect()
}

/// 从以 0 结尾的缓冲区取字符串。
pub fn from_wide(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

/// 把静态字符串转为常驻的以 0 结尾 UTF-16 指针（窗口类名等需在调用后仍有效的场景，按内容缓存）。
pub fn wide_static(s: &'static str) -> PCWSTR {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<&'static str, &'static [u16]>>> = std::sync::OnceLock::new();
    let cache = CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    let mut map = cache.lock().unwrap_or_else(|e| e.into_inner());
    PCWSTR(map.entry(s).or_insert_with(|| Box::leak(wide(s).into_boxed_slice())).as_ptr())
}

/// PWSTR -> String，并释放 Shell 分配的内存。
pub fn take_pwstr(p: PWSTR) -> String {
    let s = if p.0.is_null() {
        String::new()
    } else {
        unsafe { p.to_string().unwrap_or_default() }
    };
    unsafe { CoTaskMemFree(Some(p.0 as *const _)) };
    s
}

/// 把系统错误码转成可读文本。
pub fn error_text(err: u32) -> String {
    unsafe {
        let mut buf: [u16; 1024] = [0; 1024];
        let n = FormatMessageW(
            FORMAT_MESSAGE_FROM_SYSTEM | FORMAT_MESSAGE_IGNORE_INSERTS,
            None,
            err,
            0,
            PWSTR(buf.as_mut_ptr()),
            buf.len() as u32,
            None,
        );
        if n == 0 {
            return format!("错误 {err}");
        }
        from_wide(&buf).trim().to_string()
    }
}

pub fn hresult_text(hr: HRESULT) -> String {
    if hr.is_ok() {
        return String::new();
    }
    let code = hr.0 as u32;
    if (code & 0xFFFF_0000) == 0x8007_0000 {
        error_text(code & 0xFFFF)
    } else {
        format!("HRESULT 0x{code:08X}")
    }
}

pub fn error_string(e: windows::core::Error) -> String {
    hresult_text(e.code())
}

pub fn last_error_text() -> String {
    error_text(unsafe { GetLastError().0 })
}

/// 当前模块实例句柄。
pub fn hinstance() -> HINSTANCE {
    HINSTANCE(unsafe { windows::Win32::System::LibraryLoader::GetModuleHandleW(None) }
        .map(|m| m.0)
        .unwrap_or(std::ptr::null_mut()))
}

/// 当前可执行文件路径。
pub fn exe_path() -> PathBuf {
    unsafe {
        let mut buf = [0u16; 1024];
        let n = windows::Win32::System::LibraryLoader::GetModuleFileNameW(None, &mut buf);
        PathBuf::from(String::from_utf16_lossy(&buf[..n as usize]))
    }
}

/// %LOCALAPPDATA%
pub fn local_app_data() -> PathBuf {
    unsafe {
        match SHGetKnownFolderPath(&FOLDERID_LocalAppData, Default::default(), None) {
            Ok(p) => PathBuf::from(take_pwstr(p)),
            Err(_) => std::env::var_os("LOCALAPPDATA")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(".")),
        }
    }
}

/// 将旧版 `%LOCALAPPDATA%\WinDockFinder` 的用户配置与图标缓存一次性迁移到 `%LOCALAPPDATA%\WinDock`。
/// 仅在目标目录尚无配置文件时复制配置与图标缓存，跳过日志、恢复锁及临时更新目录，并保留原目录作为备份。
pub fn migrate_legacy_data_dir_in(base: &Path) {
    let legacy = base.join("WinDockFinder");
    let target = base.join("WinDock");
    if !legacy.is_dir() {
        return;
    }
    if target.join("config.json").is_file() || target.join("dock_items.json").is_file() {
        return;
    }
    if std::fs::create_dir_all(&target).is_err() {
        return;
    }
    for file in ["config.json", "config.json.bak", "dock_items.json", "dock_items.json.bak"] {
        let src = legacy.join(file);
        let dst = target.join(file);
        if src.is_file() && !dst.exists() {
            let _ = std::fs::copy(&src, &dst);
        }
    }
    let legacy_icons = legacy.join("icons");
    if legacy_icons.is_dir() {
        let target_icons = target.join("icons");
        if std::fs::create_dir_all(&target_icons).is_ok() {
            if let Ok(entries) = std::fs::read_dir(&legacy_icons) {
                for ent in entries.flatten() {
                    let src = ent.path();
                    if src.is_file() {
                        let dst = target_icons.join(ent.file_name());
                        if !dst.exists() {
                            let _ = std::fs::copy(&src, &dst);
                        }
                    }
                }
            }
        }
    }
}

/// 应用数据目录：%LOCALAPPDATA%\WinDock
pub fn data_dir() -> PathBuf {
    let base = local_app_data();
    #[cfg(not(test))]
    {
        static MIGRATED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
        MIGRATED.get_or_init(|| migrate_legacy_data_dir_in(&base));
    }
    base.join("WinDock")
}

/// 读取窗口类名。
pub fn class_name(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    let n = unsafe { windows::Win32::UI::WindowsAndMessaging::GetClassNameW(hwnd, &mut buf) };
    from_wide(&buf[..n.max(0) as usize])
}

/// 读取窗口标题。
pub fn window_text(hwnd: HWND) -> String {
    let mut buf = [0u16; 512];
    let n = unsafe { windows::Win32::UI::WindowsAndMessaging::GetWindowTextW(hwnd, &mut buf) };
    from_wide(&buf[..n.max(0) as usize])
}

/// 取窗口 DPI（未就绪时回退 96）。
pub fn window_dpi(hwnd: HWND) -> u32 {
    let d = unsafe { windows::Win32::UI::HiDpi::GetDpiForWindow(hwnd) };
    if d == 0 { 96 } else { d }
}

/// 显示器信息。
#[derive(Clone, Copy, Debug)]
pub struct MonitorInfo {
    pub hmonitor: HMONITOR,
    pub rect: RECT,
    pub work: RECT,
    pub primary: bool,
    pub dpi: u32,
}

impl MonitorInfo {
    pub fn width(&self) -> i32 {
        self.rect.right - self.rect.left
    }
    pub fn height(&self) -> i32 {
        self.rect.bottom - self.rect.top
    }
}

pub fn monitor_info(hmonitor: HMONITOR) -> Option<MonitorInfo> {
    unsafe {
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(hmonitor, &mut mi).as_bool() {
            return None;
        }
        let mut dx = 96u32;
        let mut dy = 96u32;
        let _ = windows::Win32::UI::HiDpi::GetDpiForMonitor(
            hmonitor,
            windows::Win32::UI::HiDpi::MDT_EFFECTIVE_DPI,
            &mut dx,
            &mut dy,
        );
        Some(MonitorInfo {
            hmonitor,
            rect: mi.rcMonitor,
            work: mi.rcWork,
            primary: mi.dwFlags & 1 != 0,
            dpi: dx,
        })
    }
}

/// 枚举所有显示器（按设备名顺序）。
pub fn all_monitors() -> Vec<MonitorInfo> {
    let mut out: Vec<MonitorInfo> = Vec::new();
    unsafe {
        let ctx = &mut out as *mut Vec<MonitorInfo> as *mut _;
        let _ = windows::Win32::Graphics::Gdi::EnumDisplayMonitors(
            None,
            None,
            Some(enum_cb),
            windows::Win32::Foundation::LPARAM(ctx as isize),
        );
    }
    out
}

unsafe extern "system" fn enum_cb(
    hmonitor: HMONITOR,
    _hdc: HDC,
    _rect: *mut RECT,
    data: LPARAM,
) -> BOOL {
    let out = &mut *(data.0 as *mut Vec<MonitorInfo>);
    if let Some(m) = monitor_info(hmonitor) {
        out.push(m);
    }
    BOOL::from(true)
}

/// 主显示器。
pub fn primary_monitor() -> Option<MonitorInfo> {
    let h = unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTONEAREST) };
    monitor_info(h)
}

/// 窗口所在显示器。
pub fn monitor_of_window(hwnd: HWND) -> Option<MonitorInfo> {
    let h = unsafe { MonitorFromWindow(hwnd, MONITOR_FROM_FLAGS(0)) };
    monitor_info(h)
}

/// 鼠标所在显示器。
pub fn monitor_at_cursor() -> Option<MonitorInfo> {
    let mut pt = POINT::default();
    unsafe {
        let _ = windows::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut pt);
        monitor_info(MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST))
    }
}

/// dp -> 像素。
#[inline]
pub fn dp(v: i32, dpi: u32) -> i32 {
    ((v as i64 * dpi as i64 + 48) / 96) as i32
}

#[inline]
pub fn scale(dpi: u32) -> f32 {
    dpi as f32 / 96.0
}

// ---------- lParam / wParam 拆分 ----------

pub fn loword(v: usize) -> u16 {
    (v & 0xFFFF) as u16
}
pub fn hiword(v: usize) -> u16 {
    ((v >> 16) & 0xFFFF) as u16
}
pub fn get_x_lparam(l: isize) -> i32 {
    (l & 0xFFFF) as u16 as i16 as i32
}
pub fn get_y_lparam(l: isize) -> i32 {
    ((l >> 16) & 0xFFFF) as u16 as i16 as i32
}
pub fn get_wheel_delta(w: usize) -> i16 {
    hiword(w) as i16
}

/// 判断屏幕或客户区坐标点是否落在半开矩形 `[left, right) × [top, bottom)` 内。
#[inline]
pub fn rect_contains(r: RECT, x: i32, y: i32) -> bool {
    x >= r.left && x < r.right && y >= r.top && y < r.bottom
}

/// 读取窗口在屏幕坐标系中的外框矩形（句柄无效或查询失败时返回 None）。
pub fn window_rect(hwnd: HWND) -> Option<RECT> {
    if hwnd.0.is_null() {
        return None;
    }
    let mut r = RECT::default();
    unsafe { windows::Win32::UI::WindowsAndMessaging::GetWindowRect(hwnd, &mut r).ok()? };
    Some(r)
}

/// 找出当前 Z 序最上层的可见普通应用窗口。
///
/// 上层窗口最小化或销毁后，下层应用会露出来但不一定成为前台，
/// 需要按 Z 序重新确认"用户此刻看得到哪个应用"。
pub fn topmost_visible_app_window() -> Option<HWND> {
    unsafe extern "system" fn scan(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let slot = lparam.0 as *mut Option<HWND>;
        if crate::monitor::is_restorable_app_window(hwnd) {
            // EnumWindows 按 Z 序从最上层开始枚举，命中第一个即可停止。
            unsafe { *slot = Some(hwnd) };
            return BOOL(0);
        }
        BOOL(1)
    }
    let mut found: Option<HWND> = None;
    unsafe {
        let _ = windows::Win32::UI::WindowsAndMessaging::EnumWindows(
            Some(scan),
            LPARAM(&mut found as *mut Option<HWND> as isize),
        );
    }
    found
}

/// 使用带超时的空消息判断目标是否仍能处理跨线程请求。
pub fn window_responsive(hwnd: HWND, timeout_ms: u32) -> bool {
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::WindowsAndMessaging::*;
    if hwnd.0.is_null() {
        return false;
    }
    unsafe {
        if !IsWindow(hwnd).as_bool() {
            return false;
        }
        // 本线程自己的窗口由当前消息循环处理，直接视为响应，避免自己等自己。
        if GetWindowThreadProcessId(hwnd, None) == GetCurrentThreadId() {
            return true;
        }
        let mut result = 0usize;
        SendMessageTimeoutW(
            hwnd,
            WM_NULL,
            WPARAM(0),
            LPARAM(0),
            SMTO_ABORTIFHUNG,
            timeout_ms,
            Some(&mut result),
        )
        .0 != 0
    }
}

/// 请求 Windows 将焦点交给目标窗口，由系统处理跨线程激活及输入队列。
pub fn bring_to_front(hwnd: HWND) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::*;
    unsafe {
        IsWindow(hwnd).as_bool()
            && (GetForegroundWindow() == hwnd || SetForegroundWindow(hwnd).as_bool())
    }
}

/// 仅当临时窗口仍在前台时才归还焦点，保留用户随后选中的窗口。

pub fn restore_foreground_if_owned(popup: HWND, prev_fg: HWND) {
    unsafe {
        use windows::Win32::UI::WindowsAndMessaging::*;
        if popup.0.is_null() || prev_fg.0.is_null() || prev_fg == popup {
            return;
        }
        if GetForegroundWindow() == popup
            && IsWindow(prev_fg).as_bool()
            && IsWindowVisible(prev_fg).as_bool()
            && !IsIconic(prev_fg).as_bool()
        {
            let _ = SetForegroundWindow(prev_fg);
        }
    }
}

/// 在资源管理器中打开路径（文件、目录、shell: 路径）。
pub fn open_shell_path(verb: &str, file: &str, params: Option<&str>) -> bool {
    use windows::core::PCWSTR;
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    unsafe {
        let wv = wide(verb);
        let wf = wide(file);
        let wp = params.map(wide);
        let r = ShellExecuteW(
            None,
            PCWSTR(wv.as_ptr()),
            PCWSTR(wf.as_ptr()),
            wp.as_ref().map(|v| PCWSTR(v.as_ptr())).unwrap_or(PCWSTR::null()),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
        r.0 as isize > 32
    }
}

/// 打开文件选择对话框（支持多选），返回所选路径；用户取消时为空。
pub fn pick_files(owner: HWND, filter: &str, title: &str) -> Vec<PathBuf> {
    use windows::core::PWSTR;
    use windows::Win32::UI::Controls::Dialogs::{
        GetOpenFileNameW, OFN_ALLOWMULTISELECT, OFN_EXPLORER, OFN_FILEMUSTEXIST, OFN_HIDEREADONLY,
        OFN_PATHMUSTEXIST, OPENFILENAMEW,
    };
    let mut buf = vec![0u16; 16384];
    // 对话框关闭前必须保留标题的 UTF-16 缓冲区。
    let title = wide(title);
    let wfilter: Vec<u16> = format!("{filter}\0\0").encode_utf16().collect();
    let mut ofn = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: owner,
        lpstrFilter: PCWSTR(wfilter.as_ptr()),
        lpstrFile: PWSTR(buf.as_mut_ptr()),
        nMaxFile: buf.len() as u32,
        lpstrTitle: PCWSTR(title.as_ptr()),
        Flags: OFN_EXPLORER | OFN_ALLOWMULTISELECT | OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_HIDEREADONLY,
        ..Default::default()
    };
    unsafe {
        if !GetOpenFileNameW(&mut ofn).as_bool() {
            return Vec::new();
        }
    }
    // 多选缓冲区：首个为目录，其后为文件名，以双 0 结尾；单选时仅一个完整路径
    let mut parts = Vec::new();
    let mut start = 0usize;
    for i in 0..buf.len() {
        if buf[i] == 0 {
            if i == start {
                break;
            }
            parts.push(from_wide(&buf[start..i]));
            start = i + 1;
        }
    }
    match parts.len() {
        0 => Vec::new(),
        1 => vec![PathBuf::from(&parts[0])],
        _ => {
            let dir = PathBuf::from(&parts[0]);
            parts[1..].iter().map(|name| dir.join(name)).collect()
        }
    }
}

/// 稳定的 FNV-1a 64 位哈希。
pub fn fnv1a64(data: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in data {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// 查询 Windows 系统浅/深色主题设置（优先 AppsUseLightTheme，缺失时回退 SystemUsesLightTheme）；
/// 仅在系统注册表键均无法读取时返回 None，以便调用方继续降级到壁纸亮度等兜底策略。
pub fn system_theme_dark() -> Option<bool> {
    use windows::Win32::System::Registry::{
        RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD, REG_VALUE_TYPE,
    };
    for value_name in [w!("AppsUseLightTheme"), w!("SystemUsesLightTheme")] {
        let mut data = 0u32;
        let mut size = 4u32;
        let r = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                w!(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"),
                value_name,
                RRF_RT_REG_DWORD,
                Some(&mut REG_VALUE_TYPE(0)),
                Some(&mut data as *mut u32 as *mut _),
                Some(&mut size),
            )
        };
        if r.is_ok() {
            return Some(data == 0);
        }
    }
    None
}

/// 系统深色模式（AppsUseLightTheme=0 即深色）。
pub fn system_uses_dark_theme() -> bool {
    system_theme_dark().unwrap_or(false)
}

/// 等待指定进程退出；若进程已退出或句柄不可打开则直接视为已退出。
pub fn wait_process(pid: u32, timeout: std::time::Duration) -> bool {
    use windows::Win32::System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE};
    if pid == 0 {
        return true;
    }
    unsafe {
        let Ok(h) = OpenProcess(PROCESS_SYNCHRONIZE, BOOL::from(false), pid) else {
            return true;
        };
        let ok = WaitForSingleObject(h, timeout.as_millis().min(u32::MAX as u128) as u32) == WAIT_OBJECT_0;
        let _ = CloseHandle(h);
        ok
    }
}

/// 确保当前线程已初始化 COM，并在离开作用域时按需释放。
pub struct ComGuard(bool);

impl ComGuard {
    pub fn enter() -> Self {
        use windows::Win32::System::Com::{
            CoInitializeEx, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
        };
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
        Self(hr.is_ok())
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe { windows::Win32::System::Com::CoUninitialize() };
        }
    }
}

/// 快捷方式解析结果（目标路径与参数）。
#[derive(Clone, Debug, Default)]
pub struct LnkInfo {
    pub target: String,
    pub args: String,
}

/// 展开 `%ProgramFiles%` 等环境变量。
pub fn expand_env(s: &str) -> String {
    use windows::Win32::System::Environment::ExpandEnvironmentStringsW;
    if !s.contains('%') {
        return s.to_string();
    }
    unsafe {
        let w = wide(s);
        let mut buf = vec![0u16; 1024];
        let n = ExpandEnvironmentStringsW(PCWSTR(w.as_ptr()), Some(&mut buf));
        if n == 0 || n as usize > buf.len() {
            return s.to_string();
        }
        from_wide(&buf)
    }
}

/// 读取 `.lnk` 快捷方式的目标路径与参数（不解析网络路径）。
pub fn read_lnk(path: &Path) -> Option<LnkInfo> {
    use windows::core::Interface;
    use windows::Win32::System::Com::{CoCreateInstance, IPersistFile, CLSCTX_INPROC_SERVER, STGM_READ};
    use windows::Win32::UI::Shell::{IShellLinkW, ShellLink, SLGP_RAWPATH};
    let _com = ComGuard::enter();
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
        let pf: IPersistFile = link.cast().ok()?;
        if pf.Load(PCWSTR(wide(path).as_ptr()), STGM_READ).is_err() {
            return None;
        }
        let mut buf = [0u16; 1024];
        let target = if link
            .GetPath(&mut buf, std::ptr::null_mut(), SLGP_RAWPATH.0 as u32)
            .is_ok()
        {
            expand_env(from_wide(&buf).trim())
        } else {
            String::new()
        };
        let mut abuf = [0u16; 1024];
        let args = if link.GetArguments(&mut abuf).is_ok() {
            from_wide(&abuf).trim().to_string()
        } else {
            String::new()
        };
        Some(LnkInfo { target, args })
    }
}

/// 通过 Win32 目录项读取文件/目录在磁盘上的真实大小写名称。
pub fn real_file_name(path: &Path) -> Option<String> {
    use windows::Win32::Storage::FileSystem::{FindClose, FindFirstFileW, WIN32_FIND_DATAW};
    let s = path.as_os_str();
    if s.is_empty() {
        return None;
    }
    let w = wide(s);
    let mut data = WIN32_FIND_DATAW::default();
    let handle = unsafe { FindFirstFileW(PCWSTR(w.as_ptr()), &mut data) }.ok()?;
    unsafe {
        let _ = FindClose(handle);
    }
    let name = from_wide(&data.cFileName);
    if name.is_empty() || name == "." || name == ".." {
        None
    } else {
        Some(name)
    }
}

/// 逐级还原本地路径在磁盘上的真实大小写（保留目录连接点前缀，不引入 `\\?\`）。
pub fn real_path_case(path: &str) -> String {
    use std::path::Component;
    let p = Path::new(path);
    if !p.exists() {
        return path.to_string();
    }
    let mut out = PathBuf::new();
    for comp in p.components() {
        match comp {
            Component::Prefix(pre) => {
                if matches!(pre.kind(), std::path::Prefix::Disk(_)) {
                    let s = pre.as_os_str().to_string_lossy();
                    out.push(s.to_ascii_uppercase());
                } else {
                    out.push(pre.as_os_str());
                }
            }
            Component::RootDir => {
                out.push(comp.as_os_str());
            }
            Component::Normal(part) => {
                let next = out.join(part);
                if let Some(real) = real_file_name(&next) {
                    out.push(real);
                } else {
                    out.push(part);
                }
            }
            _ => out.push(comp.as_os_str()),
        }
    }
    let s = out.to_string_lossy().to_string();
    if s.is_empty() { path.to_string() } else { s }
}

/// 判断文本中是否包含中文（CJK 统一汉字）字符。
pub fn has_cjk(s: &str) -> bool {
    s.chars().any(|c| {
        ('\u{4E00}'..='\u{9FFF}').contains(&c)
            || ('\u{3400}'..='\u{4DBF}').contains(&c)
            || ('\u{F900}'..='\u{FAFF}').contains(&c)
    })
}

/// 判断文本是否为纯 ASCII 且所有英文字母均是小写（如 `t3 code (nightly)`、`openidea`）。
pub fn is_all_lowercase_ascii(s: &str) -> bool {
    let trimmed = s.trim();
    !trimmed.is_empty()
        && trimmed.is_ascii()
        && trimmed.chars().any(|c| c.is_ascii_lowercase())
        && !trimmed.chars().any(|c| c.is_ascii_uppercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restore_foreground_handles_null_and_self_safely() {
        restore_foreground_if_owned(HWND::default(), HWND::default());
        let pseudo = HWND(0x1234isize as *mut _);
        restore_foreground_if_owned(pseudo, HWND::default());
        restore_foreground_if_owned(pseudo, pseudo);
    }

    #[test]
    fn window_probe_never_blocks_on_invalid_handles() {
        // 空句柄与已销毁句柄必须立即返回 false，不能等待任何进程响应。
        assert!(!window_responsive(HWND::default(), 80));
        assert!(!window_responsive(HWND(0x1234isize as *mut _), 80));
        // 无效句柄的夺焦同样立即返回，不注入按键、不挂接输入队列。
        assert!(!bring_to_front(HWND::default()));
        assert!(!bring_to_front(HWND(0x1234isize as *mut _)));
    }

    #[test]
    fn own_window_counts_as_responsive() {
        use windows::Win32::UI::WindowsAndMessaging::*;
        unsafe extern "system" fn probe_wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        // 本线程窗口由当前消息循环处理，探活必须直接返回 true，避免自己等自己。
        let class = wide_static("WinDockProbeTest");
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(probe_wndproc),
            hInstance: hinstance(),
            lpszClassName: class,
            ..Default::default()
        };
        unsafe {
            let _ = RegisterClassExW(&wc);
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class,
                PCWSTR::null(),
                WS_POPUP,
                0,
                0,
                0,
                0,
                HWND::default(),
                None,
                hinstance(),
                None,
            )
            .unwrap_or_default();
            if !hwnd.0.is_null() {
                assert!(window_responsive(hwnd, 80));
                let _ = DestroyWindow(hwnd);
            }
        }
    }

    #[test]
    fn wait_process_zero_pid_returns_immediately() {
        assert!(wait_process(0, std::time::Duration::from_millis(10)));
    }

    #[test]
    fn migrates_legacy_windockfinder_data_when_target_empty() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("WinDockFinder");
        let legacy_icons = legacy.join("icons");
        std::fs::create_dir_all(&legacy_icons).unwrap();
        std::fs::write(legacy.join("config.json"), b"{\"schema_version\":1}").unwrap();
        std::fs::write(legacy.join("config.json.bak"), b"{\"bak\":true}").unwrap();
        std::fs::write(legacy.join("dock_items.json"), b"{\"items\":[]}").unwrap();
        std::fs::write(legacy.join("log.txt"), b"old log").unwrap();
        std::fs::write(legacy.join("taskbar_recovery.json"), b"stale").unwrap();
        std::fs::write(legacy_icons.join("app.bin"), b"icon-bytes").unwrap();

        migrate_legacy_data_dir_in(dir.path());

        let target = dir.path().join("WinDock");
        assert_eq!(std::fs::read(target.join("config.json")).unwrap(), b"{\"schema_version\":1}");
        assert_eq!(std::fs::read(target.join("config.json.bak")).unwrap(), b"{\"bak\":true}");
        assert_eq!(std::fs::read(target.join("dock_items.json")).unwrap(), b"{\"items\":[]}");
        assert_eq!(std::fs::read(target.join("icons").join("app.bin")).unwrap(), b"icon-bytes");
        assert!(!target.join("log.txt").exists());
        assert!(!target.join("taskbar_recovery.json").exists());
    }

    #[test]
    fn migration_does_not_overwrite_existing_windock_config() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("WinDockFinder");
        let target = dir.path().join("WinDock");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(legacy.join("config.json"), b"legacy").unwrap();
        std::fs::write(target.join("config.json"), b"current").unwrap();

        migrate_legacy_data_dir_in(dir.path());

        assert_eq!(std::fs::read(target.join("config.json")).unwrap(), b"current");
    }
}
