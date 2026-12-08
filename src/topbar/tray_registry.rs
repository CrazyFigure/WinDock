//! Windows 11 通知区的只读元数据，用于首屏图标和托盘进程定位。

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use windows::core::{w, GUID, PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, BOOL, ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_ITEMS, ERROR_SUCCESS, FILETIME, HWND,
    LPARAM, RECT, WIN32_ERROR,
};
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
    EnumWindows, FindWindowExW, HWND_MESSAGE,
};

use crate::taskbar::{canonical_exe_lower, process_image, window_pid};
use crate::ui::IconPixels;
use crate::win32::from_wide;

const SETTINGS: PCWSTR = w!("Control Panel\\NotifyIconSettings");
const MAX_SETTINGS: u32 = 512;
const MAX_ICON_BYTES: u32 = 256 * 1024;
/// 判定任务栏是否在响应的探活超时：足够区分繁忙与正常，又不会把扫描线程拖住。
const TRAY_PROBE_TIMEOUT_MS: u32 = 120;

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
///
/// 索引只在后台线程里构建一次再整体交给调用方，句柄本身可跨线程传递。
unsafe impl Send for WindowIndex {}

unsafe extern "system" fn collect_window_pid(hwnd: HWND, data: LPARAM) -> BOOL {
    let windows = &mut *(data.0 as *mut HashMap<u32, Vec<HWND>>);
    windows.entry(window_pid(hwnd)).or_default().push(hwnd);
    true.into()
}

/// 一次扫描/点击内复用的窗口索引。
///
/// 历史实现里 `active_registrations` 与每次 `exe_pids` 调用都会各自重新枚举全桌面窗口、
/// 并对每个进程查询一次映像路径；一次托盘点击可能触发多轮，是点击明显变慢的主要来源。
pub(super) struct WindowIndex {
    /// 小写规范化 exe 路径 → 该 exe 拥有的全部窗口（含消息窗口）。
    by_exe: HashMap<String, Vec<HWND>>,
    /// 窗口句柄 → 进程 ID，避免重复 `GetWindowThreadProcessId`。
    pid_of: HashMap<isize, u32>,
}

impl WindowIndex {
    /// 枚举当前会话全部顶层窗口与消息窗口，并按进程映像归组。
    pub(super) fn capture() -> Self {
        let mut by_pid = HashMap::<u32, Vec<HWND>>::new();
        unsafe {
            let data = LPARAM(&mut by_pid as *mut _ as isize);
            let _ = EnumWindows(Some(collect_window_pid), data);
            let mut previous = HWND::default();
            while let Ok(hwnd) = FindWindowExW(HWND_MESSAGE, previous, None, None) {
                let _ = collect_window_pid(hwnd, data);
                previous = hwnd;
            }
        }
        let mut by_exe = HashMap::<String, Vec<HWND>>::new();
        let mut pid_of = HashMap::<isize, u32>::new();
        for (pid, windows) in by_pid {
            let exe = process_image(pid);
            if exe.is_empty() {
                continue;
            }
            for &hwnd in &windows {
                pid_of.insert(hwnd.0 as isize, pid);
            }
            by_exe.entry(exe).or_default().extend(windows);
        }
        Self { by_exe, pid_of }
    }

    /// 指定 exe 当前拥有的全部窗口。
    pub(super) fn windows(&self, exe: &str) -> &[HWND] {
        self.by_exe.get(&canonical_exe_lower(exe)).map(Vec::as_slice).unwrap_or_default()
    }

    /// 指定 exe 当前拥有的全部进程 ID（去重排序）。
    pub(super) fn exe_pids(&self, exe: &str) -> Vec<u32> {
        let mut pids: Vec<u32> = self
            .windows(exe)
            .iter()
            .filter_map(|hwnd| self.pid_of.get(&(hwnd.0 as isize)).copied())
            .filter(|&pid| pid != 0)
            .collect();
        pids.sort_unstable();
        pids.dedup();
        pids
    }

    /// 窗口句柄对应的进程 ID；索引里没有时回退到实时查询。
    pub(super) fn pid_of(&self, hwnd: HWND) -> u32 {
        self.pid_of.get(&(hwnd.0 as isize)).copied().unwrap_or_else(|| window_pid(hwnd))
    }
}

/// 限时构建窗口索引；超时返回 `None`，调用方按"无索引"降级。
///
/// 索引要枚举全桌面窗口并对每个进程查询映像路径，进程繁忙时可能明显变慢，
/// 直接在点击线程上执行会把点击拖住，因此放到辅助线程并限时等待。
pub(super) fn capture_within(timeout: std::time::Duration) -> Option<WindowIndex> {
    let (sender, receiver) = std::sync::mpsc::channel();
    let spawned = std::thread::Builder::new().name("tray-winindex".into()).spawn(move || {
        let _ = sender.send(WindowIndex::capture());
    });
    if spawned.is_err() {
        return None;
    }
    receiver.recv_timeout(timeout).ok()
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
///
/// `windows_index` 由调用方在一次扫描/点击内构建一次并复用，避免重复全量枚举窗口与进程映像。
pub(super) fn active_registrations(
    tray: HWND,
    windows_index: &WindowIndex,
    legacy_owners: &mut HashMap<u64, (isize, u32)>,
    snapshot_unchanged: impl Fn(u64, u64) -> bool,
    canceled: impl Fn() -> bool,
) -> Option<Vec<Registration>> {
    // 短超时探活替代 IsHungAppWindow：后者会等 Explorer 响应，繁忙时单次即可阻塞数秒，
    // 直接拖长注册扫描（点击线程与后台采样都在这条路径上）。
    if !crate::win32::window_responsive(tray, TRAY_PROBE_TIMEOUT_MS) {
        return None;
    }
    let key = settings()?;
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
        let windows = windows_index.windows(&exe);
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
            let mut pids: Vec<_> = windows.iter().map(|&hwnd| windows_index.pid_of(hwnd)).filter(|&pid| pid != 0).collect();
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
                let pid = windows_index.pid_of(hwnd);
                let rect = active_rect(hwnd, uid, GUID::zeroed())?;
                let handle = hwnd.0 as isize;
                (pid != 0 && seen.insert((handle, u128::from(uid)))).then_some(((handle, pid), rect))
            }).collect();
            if callbacks.is_empty() {
                continue;
            }
            active_legacy_ids.insert(id);
            // 原固定键跟随"仍然存活的最早实例"：记录在案的 primary 一旦退出（多开实例被关掉一个），
            // 必须从当前存活的回调里重新选举，否则原固定键会指向已死实例，点击只能走溢出面板慢路径。
            let elect = || {
                if callbacks.len() == 1 {
                    return callbacks[0].0;
                }
                callbacks.iter().map(|&(owner, _)| owner)
                    .min_by_key(|&(hwnd, pid)| (process_started_at(pid), pid, hwnd)).unwrap()
            };
            let primary = match legacy_owners.get(&id).copied() {
                Some(existing) if callbacks.iter().any(|&(owner, _)| owner == existing) => existing,
                _ => {
                    let elected = elect();
                    legacy_owners.insert(id, elected);
                    elected
                }
            };
            callbacks.into_iter().map(|(owner @ (hwnd, pid), rect)| {
                // 首个实例退出后原固定键改绑到存活实例，直到这组回调全部注销。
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

/// 托盘项在临时提升前于 Windows `NotifyIconSettings` 中记录的原始 `IsPromoted` 状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum OriginalPromoted {
    /// 原本不存在 `IsPromoted` 键值（还原时需删除该键值）。
    Missing,
    /// 原本已存在具体的 DWORD 数值（还原时写回原值）。
    Value(u32),
}

/// 单条被 WinDock 临时提升到主托盘区的注册项记录。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromotedEntry {
    pub settings_id: u64,
    pub pinned_key: String,
    pub original: OriginalPromoted,
}

/// 持久化落盘的托盘提升恢复记录，用于异常退出/崩溃时由新实例或守护进程还原。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromotionRecoveryRecord {
    pub main_pid: u32,
    pub entries: Vec<PromotedEntry>,
}

fn open_setting_key(settings_id: u64, access: REG_SAM_FLAGS) -> Option<RegistryKey> {
    let subkey: Vec<u16> = format!("Control Panel\\NotifyIconSettings\\{settings_id}")
        .encode_utf16()
        .chain([0])
        .collect();
    let mut key = HKEY::default();
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            0,
            access,
            &mut key,
        )
    };
    if status == ERROR_SUCCESS {
        Some(RegistryKey(key))
    } else {
        None
    }
}

/// 将指定托盘项临时提升至 Windows 主托盘区（`IsPromoted = 1`）。
/// 仅当原值不为 `1` 且写入成功时返回其原始状态，用户本已置顶或注册表子键不存在则返回 `None`。
pub fn promote_setting(settings_id: u64) -> Option<OriginalPromoted> {
    let key = open_setting_key(settings_id, KEY_READ | KEY_SET_VALUE)?;
    let mut current = 0u32;
    let mut size = std::mem::size_of::<u32>() as u32;
    let status = unsafe {
        RegGetValueW(
            key.0,
            PCWSTR::null(),
            w!("IsPromoted"),
            RRF_RT_REG_DWORD,
            None,
            Some((&mut current as *mut u32).cast()),
            Some(&mut size),
        )
    };
    let original = if status == ERROR_SUCCESS {
        if current == 1 {
            return None;
        }
        OriginalPromoted::Value(current)
    } else if status == ERROR_FILE_NOT_FOUND {
        OriginalPromoted::Missing
    } else {
        return None;
    };
    let promoted = 1u32.to_le_bytes();
    let write_status = unsafe {
        RegSetValueExW(
            key.0,
            w!("IsPromoted"),
            0,
            REG_DWORD,
            Some(&promoted),
        )
    };
    (write_status == ERROR_SUCCESS).then_some(original)
}

/// 将指定托盘项的 `IsPromoted` 还原为临时提升前的原始状态。
pub fn restore_setting(settings_id: u64, original: OriginalPromoted) {
    let Some(key) = open_setting_key(settings_id, KEY_SET_VALUE) else {
        return;
    };
    unsafe {
        match original {
            OriginalPromoted::Value(val) => {
                let bytes = val.to_le_bytes();
                let _ = RegSetValueExW(key.0, w!("IsPromoted"), 0, REG_DWORD, Some(&bytes));
            }
            OriginalPromoted::Missing => {
                let _ = RegDeleteValueW(key.0, w!("IsPromoted"));
            }
        }
    }
}

/// 管理当前会话内因固定到顶部栏而被临时提升的原生托盘项，支持运行期实时对齐与异常退出还原。
pub struct TrayPromotionController {
    main_pid: u32,
    active: HashMap<u64, PromotedEntry>,
}

impl TrayPromotionController {
    pub fn new(main_pid: u32) -> Self {
        Self {
            main_pid,
            active: HashMap::new(),
        }
    }

    fn persist(&self, store: &crate::config::Store) {
        let path = store.tray_promotion_recovery_path();
        if self.active.is_empty() {
            let _ = std::fs::remove_file(path);
            return;
        }
        let mut entries: Vec<PromotedEntry> = self.active.values().cloned().collect();
        entries.sort_by_key(|entry| entry.settings_id);
        let record = PromotionRecoveryRecord {
            main_pid: self.main_pid,
            entries,
        };
        if let Ok(json) = serde_json::to_string_pretty(&record) {
            crate::config::write_atomic(&path, json.as_bytes(), false);
        }
    }

    /// 核对当前顶部栏开关、固定键列表及托盘候选列表，同步执行临时提升或原样还原。
    fn reconcile_with<P, R>(
        &mut self,
        enabled: bool,
        pinned_keys: &[String],
        candidates: &[(u64, String, bool)],
        mut promote_fn: P,
        mut restore_fn: R,
    ) -> bool
    where
        P: FnMut(u64) -> Option<OriginalPromoted>,
        R: FnMut(u64, OriginalPromoted),
    {
        let mut changed = false;
        if !enabled {
            let drained: Vec<(u64, PromotedEntry)> = self.active.drain().collect();
            for (settings_id, entry) in drained {
                restore_fn(settings_id, entry.original);
                changed = true;
            }
            return changed;
        }

        // 先筛选仍处于固定状态且应保留临时提升的记录，其余（如取消固定）立即还原
        let mut to_restore = Vec::new();
        for (&settings_id, entry) in &mut self.active {
            if pinned_keys.iter().any(|k| k == &entry.pinned_key) {
                continue;
            }
            if let Some((_, matched_key, _)) = candidates.iter().find(|&&(cid, ref key, _)| {
                cid == settings_id && pinned_keys.iter().any(|p| p == key)
            }) {
                entry.pinned_key.clone_from(matched_key);
                continue;
            }
            to_restore.push(settings_id);
        }
        for settings_id in to_restore {
            if let Some(entry) = self.active.remove(&settings_id) {
                restore_fn(settings_id, entry.original);
                changed = true;
            }
        }

        // 再对位于溢出区且已固定到顶部栏的候选项执行临时提升
        for &(settings_id, ref item_key, overflow) in candidates {
            if !overflow
                || self.active.contains_key(&settings_id)
                || !pinned_keys.iter().any(|k| k == item_key)
            {
                continue;
            }
            if let Some(original) = promote_fn(settings_id) {
                self.active.insert(
                    settings_id,
                    PromotedEntry {
                        settings_id,
                        pinned_key: item_key.clone(),
                        original,
                    },
                );
                changed = true;
            }
        }
        changed
    }

    /// 根据当前状态同步系统注册表并持久化恢复清单；若实际修改了系统设置则返回 `true`。
    pub fn sync(
        &mut self,
        store: &crate::config::Store,
        enabled: bool,
        pinned_keys: &[String],
        candidates: &[(u64, String, bool)],
    ) -> bool {
        let changed = self.reconcile_with(
            enabled,
            pinned_keys,
            candidates,
            promote_setting,
            restore_setting,
        );
        if changed {
            self.persist(store);
        }
        changed
    }

    /// 退出或关闭时无条件还原全部临时提升项并删除恢复文件。
    pub fn restore_all(&mut self, store: &crate::config::Store) {
        if !self.active.is_empty() {
            let drained: Vec<(u64, PromotedEntry)> = self.active.drain().collect();
            for (settings_id, entry) in drained {
                restore_setting(settings_id, entry.original);
            }
        }
        let _ = std::fs::remove_file(store.tray_promotion_recovery_path());
    }
}

fn load_promotion_recovery(store: &crate::config::Store) -> Option<PromotionRecoveryRecord> {
    let text = std::fs::read_to_string(store.tray_promotion_recovery_path()).ok()?;
    serde_json::from_str::<PromotionRecoveryRecord>(&text).ok()
}

/// 判断是否存在属于指定主进程的未清理托盘提升记录（供守护进程监测异常退出）。
pub fn has_promotion_recovery_for_pid(store: &crate::config::Store, target_pid: u32) -> bool {
    load_promotion_recovery(store).is_some_and(|rec| rec.main_pid == target_pid)
}

/// 启动时检查并还原非当前进程遗留的托盘提升设置（崩溃/强杀兜底）。
pub fn recover_stale_promotions(store: &crate::config::Store, current_pid: u32) {
    let Some(rec) = load_promotion_recovery(store) else {
        return;
    };
    if rec.main_pid == current_pid {
        return;
    }
    for entry in rec.entries {
        restore_setting(entry.settings_id, entry.original);
    }
    let _ = std::fs::remove_file(store.tray_promotion_recovery_path());
}

/// 守护进程专用：仅当恢复记录属于目标父进程时执行还原并清理文件，避免误清重启后的新实例记录。
pub fn recover_promotions_for_pid(store: &crate::config::Store, target_pid: u32) {
    let Some(rec) = load_promotion_recovery(store) else {
        return;
    };
    if rec.main_pid != target_pid {
        return;
    }
    for entry in rec.entries {
        restore_setting(entry.settings_id, entry.original);
    }
    let _ = std::fs::remove_file(store.tray_promotion_recovery_path());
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

    #[test]
    fn promotion_controller_reconciles_pins_and_restores_cleanly() {
        let mut ctrl = TrayPromotionController::new(4321);
        let mut promoted_log = Vec::new();
        let mut restored_log = Vec::new();

        let candidates = vec![
            (101, "tray:101".to_string(), true),
            (102, "tray:102".to_string(), false),
            (103, "tray:103".to_string(), true),
        ];
        let mut pinned = vec!["tray:101".to_string(), "tray:102".to_string(), "tray:103".to_string()];

        // 1. 仅对溢出区且原值不为 1 的固定项写入记录；promote 返回 None（如用户原本就设为 1）的不纳入托管
        let changed = ctrl.reconcile_with(
            true,
            &pinned,
            &candidates,
            |id| {
                promoted_log.push(id);
                match id {
                    101 => Some(OriginalPromoted::Value(0)),
                    103 => None,
                    _ => unreachable!(),
                }
            },
            |id, orig| restored_log.push((id, orig)),
        );
        assert!(changed);
        assert_eq!(promoted_log, vec![101, 103]);
        assert!(restored_log.is_empty());
        assert_eq!(ctrl.active.get(&101).map(|e| e.original), Some(OriginalPromoted::Value(0)));
        assert!(!ctrl.active.contains_key(&103));

        // 2. 应用暂时退出导致 candidates 为空，但只要仍固定在 pinned_keys 内就不得误还原
        let changed_empty = ctrl.reconcile_with(
            true,
            &pinned,
            &[],
            |_| unreachable!(),
            |id, orig| restored_log.push((id, orig)),
        );
        assert!(!changed_empty);
        assert!(restored_log.is_empty());
        assert!(ctrl.active.contains_key(&101));

        // 3. 用户取消固定后立即按原值还原
        pinned.retain(|k| k != "tray:101");
        let changed_unpin = ctrl.reconcile_with(
            true,
            &pinned,
            &[],
            |_| unreachable!(),
            |id, orig| restored_log.push((id, orig)),
        );
        assert!(changed_unpin);
        assert_eq!(restored_log, vec![(101, OriginalPromoted::Value(0))]);
        assert!(ctrl.active.is_empty());

        // 4. 关闭顶部栏时全量还原当前仍处于托管的条目（含原键值缺失场景）
        pinned.push("tray:202".to_string());
        ctrl.reconcile_with(
            true,
            &pinned,
            &[(202, "tray:202".to_string(), true)],
            |_| Some(OriginalPromoted::Missing),
            |id, orig| restored_log.push((id, orig)),
        );
        restored_log.clear();
        let changed_disable = ctrl.reconcile_with(
            false,
            &pinned,
            &[],
            |_| unreachable!(),
            |id, orig| restored_log.push((id, orig)),
        );
        assert!(changed_disable);
        assert_eq!(restored_log, vec![(202, OriginalPromoted::Missing)]);
        assert!(ctrl.active.is_empty());
    }

    #[test]
    fn promotion_recovery_record_round_trips_json_safely() {
        let record = PromotionRecoveryRecord {
            main_pid: 8899,
            entries: vec![
                PromotedEntry {
                    settings_id: 11,
                    pinned_key: "tray:11".into(),
                    original: OriginalPromoted::Missing,
                },
                PromotedEntry {
                    settings_id: 22,
                    pinned_key: "tray:999".into(),
                    original: OriginalPromoted::Value(0),
                },
            ],
        };
        let json = serde_json::to_string_pretty(&record).unwrap();
        let parsed: PromotionRecoveryRecord = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, record);
    }
}
