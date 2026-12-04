//! Windows 11 通知区的只读元数据，用于首屏图标和托盘进程定位。

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use windows::core::{w, GUID, PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, BOOL, ERROR_NO_MORE_ITEMS, FILETIME, HWND, LPARAM, RECT, WIN32_ERROR};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_WICPixelFormat32bppPBGRA, IWICImagingFactory,
    WICBitmapDitherTypeNone, WICBitmapInterpolationModeFant, WICBitmapPaletteTypeCustom,
    WICDecodeMetadataCacheOnDemand,
};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
use windows::Win32::System::Registry::*;
use windows::Win32::System::Threading::{GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
use windows::Win32::UI::Shell::{
    SHCreateMemStream, SHGetKnownFolderPath, Shell_NotifyIconGetRect, KF_FLAG_DONT_VERIFY,
    NOTIFYICONIDENTIFIER,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, FindWindowExW, IsHungAppWindow, HWND_MESSAGE,
};

use crate::taskbar::{canonical_exe_lower, process_image, window_pid};
use crate::ui::IconPixels;
use crate::win32::from_wide;

const SETTINGS: PCWSTR = w!("Control Panel\\NotifyIconSettings");
const MAX_SETTINGS: u32 = 512;
const MAX_ICON_BYTES: u32 = 256 * 1024;

/// 注册项和当前屏幕位置都有效时才使用该项，历史记录不会出现在顶部栏中。
pub(super) struct Registration {
    pub id: u64,
    pub settings_id: u64,
    pub exe: String,
    pub names: Vec<String>,
    pub initial_tip: Option<String>,
    pub pids: Vec<u32>,
    pub owner_pid: Option<u32>,
    pub rect: RECT,
    pub overflow: bool,
    pub order: Option<usize>,
    pub pixels: Option<IconPixels>,
    pub snapshot_hash: Option<u64>,
    pub identity: (isize, u32, GUID),
}

impl Registration {
    pub fn key(&self) -> String {
        format!("tray:{}", self.id)
    }

    /// 旧式 UID 图标同时保留 Windows 的设置键和当前回调的实例键，供顶部固定位置恢复。
    pub fn legacy_slot(&self) -> Option<(u64, u64)> {
        let (hwnd, _, guid) = self.identity;
        let pid = self.owner_pid?;
        (hwnd != 0 && guid == GUID::zeroed())
            .then(|| (self.settings_id, legacy_instance_id(self.settings_id, (hwnd, pid))))
    }

    pub fn title(&self) -> &str {
        self.names
            .first()
            .map(String::as_str)
            .unwrap_or("Windows 通知区域")
    }

    pub fn system(&self) -> bool {
        self.exe
            .rsplit(['\\', '/'])
            .next()
            .is_some_and(|name| name.eq_ignore_ascii_case("explorer.exe"))
    }

    /// 实时查询当前图标在 Shell 中的最新屏幕矩形（用于溢出面板展开后按几何坐标精确对齐）。
    pub fn live_rect(&self) -> Option<RECT> {
        let (hwnd, uid, guid) = self.identity;
        let hwnd = HWND(hwnd as *mut _);
        if !hwnd.0.is_null() && Some(window_pid(hwnd)) != self.owner_pid {
            return None;
        }
        active_rect(hwnd, uid, guid)
    }

    /// 点击时直接核对目标的 Shell 坐标与显隐设置，防止使用已经调整过的旧槽位。
    pub fn current_placement(&self) -> Option<(RECT, bool)> {
        let rect = self.live_rect()?;
        let key = settings()?;
        let child: Vec<_> = self.settings_id.to_string().encode_utf16().chain([0]).collect();
        let overflow = self.id != self.settings_id
            || dword(key.0, PCWSTR(child.as_ptr()), w!("IsPromoted")) != Some(1);
        Some((rect, overflow))
    }
}

/// 映射 Windows 11 系统托盘常见内置 GUID 的本地化/英文显示名称，弥补注册表 InitialTooltip 为空的场景。
fn known_guid_names(guid: &GUID) -> &'static [&'static str] {
    match guid.to_u128() {
        0x6DA68F06_00F1_4E6E_8158_7F1FFD4F9DB9 => &["蓝牙设备", "Bluetooth Devices", "Bluetooth"],
        0x7820AE78_23E3_4229_82C1_E41CB67D5B9C => &[
            "安全删除硬件并弹出媒体",
            "安全删除硬件",
            "Safely Remove Hardware and Eject Media",
        ],
        0x16D5471A_2359_44B0_9585_E95E189DBB3F => &["打印机", "Printers", "正在打印"],
        0xBA82E2DC_F405_47AD_B032_CF0FAA0E3933 => &["Windows 安全中心", "Windows Security"],
        0x7820AE81_23E3_4229_82C1_E41CB67D5B9C => &["Windows 更新", "Windows Update"],
        0x7820AE74_23E3_4229_82C1_E41CB67D5B9C => &["电源", "Power"],
        0x7820AE73_23E3_4229_82C1_E41CB67D5B9C => &["网络", "Network"],
        0x7820AE75_23E3_4229_82C1_E41CB67D5B9C => &["音量", "Volume"],
        0x7820AE76_23E3_4229_82C1_E41CB67D5B9C => &["通知", "Notifications"],
        _ => &[],
    }
}

/// 为内置子模块托盘进程（如百度网盘同步辅助进程）补充主程序友好展示名与匹配别名。
fn companion_tray_aliases(file_lower: &str) -> &'static [&'static str] {
    match file_lower {
        "baidunetdiskunite.exe" => &["百度网盘", "BaiduNetdisk"],
        _ => &[],
    }
}

/// 为注册项组装稳定展示名称与 UIA 匹配候选名列表。
fn build_registration_names(
    initial_tip: Option<&str>,
    guid: Option<&GUID>,
    exe: &str,
    file_lower: &str,
) -> Vec<String> {
    let mut names = Vec::new();
    let mut push_unique = |candidate: String| {
        let trimmed = candidate.trim();
        if !trimmed.is_empty() && !names.iter().any(|existing: &String| existing == trimmed) {
            names.push(trimmed.to_string());
        }
    };
    if let Some(tip) = initial_tip {
        push_unique(tip.to_string());
    }
    if let Some(guid) = guid {
        for &alias in known_guid_names(guid) {
            push_unique(alias.to_string());
        }
    }
    if file_lower != "explorer.exe" {
        for &alias in companion_tray_aliases(file_lower) {
            push_unique(alias.to_string());
        }
        push_unique(crate::monitor::exe_display_name(exe));
        push_unique(file_lower.trim_end_matches(".exe").to_string());
    }
    names
}

struct RegistryKey(HKEY);

impl Drop for RegistryKey {
    fn drop(&mut self) {
        unsafe {
            let _ = RegCloseKey(self.0);
        }
    }
}

fn settings() -> Option<RegistryKey> {
    let mut key = HKEY::default();
    unsafe {
        RegOpenKeyExW(HKEY_CURRENT_USER, SETTINGS, 0, KEY_READ, &mut key)
            .ok()
            .ok()?
    };
    Some(RegistryKey(key))
}

fn string(key: HKEY, child: PCWSTR, value: PCWSTR) -> Option<String> {
    let mut buffer = [0u16; 1024];
    let mut size = (buffer.len() * 2) as u32;
    unsafe {
        RegGetValueW(
            key,
            child,
            value,
            RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ,
            None,
            Some(buffer.as_mut_ptr().cast()),
            Some(&mut size),
        )
        .ok()
        .ok()?;
    }
    Some(from_wide(&buffer[..size as usize / 2]))
}

fn dword(key: HKEY, child: PCWSTR, value: PCWSTR) -> Option<u32> {
    let mut data = 0u32;
    let mut size = std::mem::size_of::<u32>() as u32;
    unsafe {
        RegGetValueW(
            key,
            child,
            value,
            RRF_RT_REG_DWORD,
            None,
            Some((&mut data as *mut u32).cast()),
            Some(&mut size),
        )
        .ok()
        .ok()?;
    }
    Some(data)
}

fn binary(key: HKEY, child: PCWSTR, value: PCWSTR, limit: u32) -> Option<Vec<u8>> {
    let mut size = 0;
    unsafe {
        RegGetValueW(
            key,
            child,
            value,
            RRF_RT_REG_BINARY,
            None,
            None,
            Some(&mut size),
        )
        .ok()
        .ok()?;
        if size == 0 || size > limit {
            return None;
        }
        let mut data = vec![0; size as usize];
        RegGetValueW(
            key,
            child,
            value,
            RRF_RT_REG_BINARY,
            None,
            Some(data.as_mut_ptr().cast()),
            Some(&mut size),
        )
        .ok()
        .ok()?;
        data.truncate(size as usize);
        Some(data)
    }
}

fn parse_guid(text: &str) -> Option<GUID> {
    let hex: String = text
        .trim_matches(['{', '}'])
        .chars()
        .filter(|&c| c != '-')
        .collect();
    if hex.len() != 32 {
        return None;
    }
    Some(GUID::from_u128(u128::from_str_radix(&hex, 16).ok()?))
}

/// 部分应用使用 Windows 已知目录 GUID 存储可执行路径，展开后才能与实际进程路径比较。
fn executable_path(raw: String) -> String {
    let Some((guid, relative)) = raw
        .strip_prefix('{')
        .and_then(|value| value.split_once("}\\"))
        .and_then(|(guid, relative)| parse_guid(guid).map(|guid| (guid, relative)))
    else {
        return raw;
    };
    let path = unsafe { SHGetKnownFolderPath(&guid, KF_FLAG_DONT_VERIFY, None) };
    path.map(|path| {
        std::path::Path::new(&crate::win32::take_pwstr(path))
            .join(relative)
            .to_string_lossy()
            .into_owned()
    })
    .unwrap_or(raw)
}

/// 通知图标的回调窗口可以是普通隐藏窗或消息窗。每个进程只查一次实际映像路径。
fn windows_by_exe() -> HashMap<String, Vec<HWND>> {
    unsafe extern "system" fn collect(hwnd: HWND, data: LPARAM) -> BOOL {
        let windows = &mut *(data.0 as *mut HashMap<u32, Vec<HWND>>);
        windows.entry(window_pid(hwnd)).or_default().push(hwnd);
        true.into()
    }
    let mut by_pid = HashMap::<u32, Vec<HWND>>::new();
    unsafe {
        let data = LPARAM(&mut by_pid as *mut _ as isize);
        let _ = EnumWindows(Some(collect), data);
        let mut previous = HWND::default();
        while let Ok(hwnd) = FindWindowExW(HWND_MESSAGE, previous, None, None) {
            let _ = collect(hwnd, data);
            previous = hwnd;
        }
    }
    let mut paths = HashMap::<String, Vec<HWND>>::new();
    for (pid, windows) in by_pid {
        let exe = process_image(pid);
        if !exe.is_empty() {
            paths.entry(exe).or_default().extend(windows);
        }
    }
    paths
}

/// 按可执行文件路径收集当前拥有窗口的进程 ID，供未绑定注册项的托盘回退识别归属。
pub(super) fn exe_pids(exe: &str) -> Vec<u32> {
    let key = canonical_exe_lower(exe);
    let mut pids: Vec<u32> = windows_by_exe()
        .get(&key)
        .into_iter()
        .flatten()
        .map(|&hwnd| window_pid(hwnd))
        .filter(|&pid| pid != 0)
        .collect();
    pids.sort_unstable();
    pids.dedup();
    pids
}

fn active_rect(hwnd: HWND, uid: u32, guid: GUID) -> Option<RECT> {
    let id = NOTIFYICONIDENTIFIER {
        cbSize: std::mem::size_of::<NOTIFYICONIDENTIFIER>() as u32,
        hWnd: hwnd,
        uID: uid,
        guidItem: guid,
    };
    let rect = unsafe { Shell_NotifyIconGetRect(&id).ok()? };
    (rect.right > rect.left && rect.bottom > rect.top).then_some(rect)
}

/// 使用 Windows 保存的真实托盘图像。只解码有尺寸上限的 PNG，并保存预乘透明像素。
fn decode_snapshot(factory: &IWICImagingFactory, data: &[u8]) -> Option<IconPixels> {
    if !data.starts_with(b"\x89PNG\r\n\x1a\n") {
        return None;
    }
    unsafe {
        let stream = SHCreateMemStream(Some(data))?;
        let decoder = factory
            .CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand)
            .ok()?;
        let frame = decoder.GetFrame(0).ok()?;
        let (mut w, mut h) = (0, 0);
        frame.GetSize(&mut w, &mut h).ok()?;
        if !(1..=512).contains(&w) || !(1..=512).contains(&h) {
            return None;
        }
        let scale = w.max(h);
        let (w, h) = if scale > 64 {
            ((w * 64 / scale).max(1), (h * 64 / scale).max(1))
        } else {
            (w, h)
        };
        let scaler = factory.CreateBitmapScaler().ok()?;
        scaler
            .Initialize(&frame, w, h, WICBitmapInterpolationModeFant)
            .ok()?;
        let converter = factory.CreateFormatConverter().ok()?;
        converter
            .Initialize(
                &scaler,
                &GUID_WICPixelFormat32bppPBGRA,
                WICBitmapDitherTypeNone,
                None,
                0.0,
                WICBitmapPaletteTypeCustom,
            )
            .ok()?;
        let mut pixels = vec![0; (w * h * 4) as usize];
        converter
            .CopyPixels(std::ptr::null(), w * 4, &mut pixels)
            .ok()?;
        pixels
            .chunks_exact(4)
            .any(|px| px[3] > 0)
            .then(|| {
                crate::dock::icons::defringe_white_matte_edges(IconPixels {
                    w,
                    h,
                    px: Arc::new(pixels),
                })
            })
    }
}

/// 从 Explorer 的设置读取候选项，再由 Shell 查询实际注册状态，避免把历史图标当成活动项。
pub(super) fn active_registrations(
    tray: HWND,
    legacy_owners: &mut HashMap<u64, (isize, u32)>,
    snapshot_unchanged: impl Fn(u64, u64) -> bool,
    canceled: impl Fn() -> bool,
) -> Option<Vec<Registration>> {
    if unsafe { IsHungAppWindow(tray).as_bool() } {
        return None;
    }
    let key = settings()?;
    let by_exe = windows_by_exe();
    let order: HashMap<_, _> = binary(key.0, PCWSTR::null(), w!("UIOrderList"), MAX_SETTINGS * 8)
        .unwrap_or_default()
        .chunks_exact(8)
        .enumerate()
        .map(|(index, bytes)| (u64::from_le_bytes(bytes.try_into().unwrap()), index))
        .collect();
    let factory: Option<IWICImagingFactory> =
        unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok() };
    let mut seen = HashSet::new();
    let mut active_legacy_ids = HashSet::new();
    let mut registered = Vec::new();
    for index in 0..MAX_SETTINGS {
        if canceled() {
            return None;
        }
        let mut subkey = [0u16; 32];
        let mut len = subkey.len() as u32;
        let status = unsafe {
            RegEnumKeyExW(
                key.0,
                index,
                PWSTR(subkey.as_mut_ptr()),
                &mut len,
                None,
                PWSTR::null(),
                None,
                None,
            )
        };
        if status == ERROR_NO_MORE_ITEMS {
            break;
        }
        if status != WIN32_ERROR(0) {
            continue;
        }
        let Ok(id) = from_wide(&subkey).parse::<u64>() else {
            continue;
        };
        let child = PCWSTR(subkey.as_ptr());
        let Some(exe) = string(key.0, child, w!("ExecutablePath"))
            .filter(|s| !s.is_empty())
            .map(executable_path)
        else {
            continue;
        };
        let exe_key = canonical_exe_lower(&exe);
        let file = exe_key.rsplit(['\\', '/']).next().unwrap_or(&exe_key);
        if matches!(file, "windock.exe" | "windockfinder.exe") {
            continue;
        }
        let windows = by_exe.get(&exe_key).map(Vec::as_slice).unwrap_or_default();
        let parsed_guid = string(key.0, child, w!("IconGuid"))
            .as_deref()
            .and_then(parse_guid)
            .filter(|guid| *guid != GUID::zeroed());
        let icons = if let Some(guid) = parsed_guid {
            let Some(rect) = active_rect(HWND::default(), 0, guid) else {
                continue;
            };
            if !seen.insert((0, u128::from(guid))) {
                continue;
            }
            let mut pids: Vec<_> = windows.iter().map(|&hwnd| window_pid(hwnd)).filter(|&pid| pid != 0).collect();
            pids.sort_unstable();
            pids.dedup();
            let owner = pids.first().copied().filter(|_| pids.len() == 1);
            vec![(id, rect, pids, owner, (0, 0, guid))]
        } else {
            let Some(uid) = dword(key.0, child, w!("UID")) else {
                continue;
            };
            // 同路径的多开进程可能共用一条 UID 设置，Shell 通过回调 HWND 区分实际图标。
            let callbacks: Vec<_> = windows.iter().filter_map(|&hwnd| {
                let pid = window_pid(hwnd);
                let rect = active_rect(hwnd, uid, GUID::zeroed())?;
                let handle = hwnd.0 as isize;
                (pid != 0 && seen.insert((handle, u128::from(uid)))).then_some(((handle, pid), rect))
            }).collect();
            if callbacks.is_empty() {
                continue;
            }
            active_legacy_ids.insert(id);
            let primary = *legacy_owners.entry(id).or_insert_with(|| {
                // 首次扫描已存在多个实例时，将原固定项交给最早启动的实例。
                if callbacks.len() == 1 {
                    return callbacks[0].0;
                }
                callbacks.iter().map(|&(owner, _)| owner)
                    .min_by_key(|&(hwnd, pid)| (process_started_at(pid), pid, hwnd)).unwrap()
            });
            callbacks.into_iter().map(|(owner @ (hwnd, pid), rect)| {
                // 首个实例退出后保留原固定键的归属，直到这组回调全部注销。
                let key = legacy_icon_id(id, primary, owner);
                (key, rect, vec![pid], Some(pid), (hwnd, uid, GUID::zeroed()))
            }).collect()
        };
        let initial_tip = string(key.0, child, w!("InitialTooltip")).filter(|tip| !tip.trim().is_empty());
        let names = build_registration_names(
            initial_tip.as_deref(),
            parsed_guid.as_ref(),
            &exe,
            file,
        );
        // 仅当注册表 IconSnapshot 原始字节哈希发生变化时重新解码，兼顾低开销与图标动态刷新
        let snapshot = binary(key.0, child, w!("IconSnapshot"), MAX_ICON_BYTES)
            .map(|data| (crate::win32::fnv1a64(&data), data));
        let overflow = dword(key.0, child, w!("IsPromoted")) != Some(1);
        for (icon_id, rect, pids, owner_pid, identity) in icons {
            let snapshot_hash = snapshot.as_ref().map(|(hash, _)| *hash);
            let pixels = snapshot.as_ref().filter(|(hash, _)| !snapshot_unchanged(icon_id, *hash))
                .and_then(|(_, data)| factory.as_ref().and_then(|factory| decode_snapshot(factory, data)));
            registered.push(Registration {
                id: icon_id,
                settings_id: id,
                exe: exe.clone(),
                names: names.clone(),
                initial_tip: initial_tip.clone(),
                pids,
                owner_pid,
                rect,
                // 额外回调没有独立的提升设置与排序，交给实时 Shell 槽位定位。
                overflow: overflow || icon_id != id,
                order: (icon_id == id).then(|| order.get(&id).copied()).flatten(),
                pixels,
                snapshot_hash,
                identity,
            });
        }
    }
    legacy_owners.retain(|id, _| active_legacy_ids.contains(id));
    registered.sort_by_key(|item| (item.overflow, item.order.unwrap_or(usize::MAX), item.id));
    Some(registered)
}

/// 共享设置中的额外回调在当前实例存活期间使用独立的托盘键。
fn legacy_icon_id(id: u64, primary: (isize, u32), owner: (isize, u32)) -> u64 {
    if owner == primary {
        return id;
    }
    legacy_instance_id(id, owner)
}

/// 同一回调即使成为当前唯一的 UID 图标，也能认领之前保存的实例键。
fn legacy_instance_id(id: u64, owner: (isize, u32)) -> u64 {
    crate::win32::fnv1a64(format!("tray-callback:{id}:{}:{}", owner.0, owner.1).as_bytes())
}

/// 使用进程创建时间排序，查询受限时回退到稳定的 PID 和窗口句柄顺序。
fn process_started_at(pid: u32) -> u64 {
    unsafe {
        let Ok(process) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else { return u64::MAX };
        let (mut created, mut exited, mut kernel, mut user) = (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
        let result = GetProcessTimes(process, &mut created, &mut exited, &mut kernel, &mut user);
        let _ = CloseHandle(process);
        result.map_or(u64::MAX, |_| (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_uid_callbacks_keep_distinct_pin_ids() {
        let primary = (101, 10);
        let secondary = (202, 20);
        assert_eq!(legacy_icon_id(42, primary, primary), 42);
        let secondary_id = legacy_icon_id(42, primary, secondary);
        assert_ne!(secondary_id, 42);
        assert_ne!(secondary_id, legacy_icon_id(42, primary, (secondary.0, 30)));
        assert_ne!(secondary_id, legacy_icon_id(42, primary, (303, secondary.1)));
    }

    #[test]
    fn expands_the_known_folder_in_packaged_application_paths() {
        let raw = r"{6D809377-6AF0-444B-8957-A3773F02200E}\WindowsApps\Example\Tray.exe";
        let exe = executable_path(raw.into());
        assert!(std::path::Path::new(&exe).is_absolute());
        assert!(exe.ends_with(r"WindowsApps\Example\Tray.exe"));
    }

    #[test]
    fn maps_known_system_guids_and_companion_exes_to_friendly_names() {
        let bt_guid = parse_guid("{6DA68F06-00F1-4E6E-8158-7F1FFD4F9DB9}").unwrap();
        let bt_names = build_registration_names(None, Some(&bt_guid), r"C:\Windows\explorer.exe", "explorer.exe");
        assert_eq!(bt_names.first().map(String::as_str), Some("蓝牙设备"));
        assert!(bt_names.iter().any(|n| n == "Bluetooth Devices"));

        let usb_guid = parse_guid("{7820AE78-23E3-4229-82C1-E41CB67D5B9C}").unwrap();
        let usb_names = build_registration_names(None, Some(&usb_guid), r"C:\Windows\explorer.exe", "explorer.exe");
        assert_eq!(usb_names.first().map(String::as_str), Some("安全删除硬件并弹出媒体"));

        let baidu_names = build_registration_names(
            None,
            None,
            r"C:\Users\demo\AppData\Roaming\baidu\BaiduNetdisk\module\BrowserEngine\BaiduNetdiskUnite.exe",
            "baidunetdiskunite.exe",
        );
        assert_eq!(baidu_names.first().map(String::as_str), Some("百度网盘"));
        assert!(baidu_names.iter().any(|n| n == "BaiduNetdisk"));
    }
}
