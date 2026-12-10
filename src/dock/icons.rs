//! Dock 图标：WIC/Shell 图标提取（短时 `--worker-icons` 子进程）、LRU 8MB 内存缓存、
//! 回收站/文件夹/托盘截图等特例图标，代次丢弃。
//!
//! 提取算法复用 WinLaunchpad：内容边界归一化、尖角矩形圆角化、纯暗色透明图标自动衬浅色卡片。

use std::collections::{HashSet, VecDeque};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use windows::core::{Interface, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDIBits, GetObjectW,
    BitBlt, GetDC, ReleaseDC, SRCCOPY, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIBSECTION,
    DIB_RGB_COLORS, HBITMAP, HGDIOBJ,
};
use windows::Win32::System::Com::{
    CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
};
use windows::Win32::UI::Shell::{
    IShellItem, IShellItemImageFactory, SHCreateItemFromParsingName, SHDefExtractIconW,
    SIIGBF_ICONONLY, SIIGBF_RESIZETOFIT,
};
use windows::Win32::UI::WindowsAndMessaging::{HICON, PostMessageW};

use crate::ui::IconPixels;
use crate::win32::{exe_path, fnv1a64, wide};

pub const WM_APP_ICON: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 3;
// 图标合成比例变更后，使用新版本重建磁盘上的旧位图。
const ICON_CACHE_VERSION: &str = "wdf5";
const ICON_CACHE_MAGIC: &[u8; 4] = b"WDF5";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// 图标像素缓存字节预算（8 MB）。
pub const ICON_BUDGET_BYTES: usize = 8 * 1024 * 1024;
/// Dock 图标统一高清源图尺寸（悬停放大不跨档重提，杜绝退回字母块闪烁）。
pub const DOCK_ICON_SRC_SIZE: u32 = 128;
const IMAGE_RESOURCE_PREFIX: &str = "image-resource:";
const PACKAGED_IMAGE_PREFIX: &str = "packaged-image:";

pub type IconKey = (String, u32);

/// 提取结果（通过 WM_APP_ICON 投递到 UI 线程，lParam 为 Box::into_raw 指针）。
pub struct IconResult {
    pub key: String,
    pub size: u32,
    pub pixels: Option<Arc<Vec<u8>>>,
    pub w: u32,
    pub h: u32,
}

struct Queue {
    items: VecDeque<IconKey>,
    pending: HashSet<IconKey>,
}

/// 后台提取调度器：命中磁盘缓存直接回传，未命中交给短时子进程提取。
pub struct IconWorker {
    queue: Arc<(Mutex<Queue>, Condvar)>,
    cache_dir: PathBuf,
}

impl IconWorker {
    pub fn start(hwnd: HWND, cache_dir: PathBuf) -> Arc<IconWorker> {
        let _ = std::fs::create_dir_all(&cache_dir);
        let queue = Arc::new((
            Mutex::new(Queue {
                items: VecDeque::new(),
                pending: HashSet::new(),
            }),
            Condvar::new(),
        ));
        let q = queue.clone();
        let dir = cache_dir.clone();
        let hwnd_raw = hwnd.0 as isize;
        std::thread::Builder::new()
            .name("icon-worker".into())
            .spawn(move || icon_thread(q, hwnd_raw, dir))
            .ok();
        Arc::new(IconWorker { queue, cache_dir })
    }

    /// 归一化缓存尺寸档位：统一使用 128px 高清源图，悬停放大时直接高质量双线性缩放。
    pub fn bucket_size(_size: u32) -> u32 {
        DOCK_ICON_SRC_SIZE
    }

    pub fn cache_path(cache_dir: &Path, key: &str, size: u32) -> PathBuf {
        let bucket = Self::bucket_size(size);
        let sig = format!("{ICON_CACHE_VERSION}|{}|{bucket}", key.to_lowercase());
        let h = fnv1a64(sig.as_bytes());
        cache_dir.join(format!("{ICON_CACHE_VERSION}_{h:016x}_{bucket}.icache"))
    }

    /// 清空磁盘图标缓存。
    pub fn clear_disk_cache(cache_dir: &Path) {
        let Ok(rd) = std::fs::read_dir(cache_dir) else { return };
        for ent in rd.flatten() {
            if ent.path().extension().map(|e| e.eq_ignore_ascii_case("icache")).unwrap_or(false) {
                let _ = std::fs::remove_file(ent.path());
            }
        }
    }

    /// 请求一个图标；已在队列/提取中的请求会合并。
    pub fn request(&self, key: &str, size: u32) {
        if key.is_empty() {
            return;
        }
        let bucket = Self::bucket_size(size);
        let k = (key.to_string(), bucket);
        let (lock, cv) = &*self.queue;
        let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
        if q.pending.insert(k.clone()) {
            q.items.push_back(k);
            cv.notify_one();
        }
    }

    /// 清空尚未开始的请求（固定项变化后丢弃过期任务）。
    pub fn clear(&self) {
        let (lock, _) = &*self.queue;
        let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
        q.items.clear();
        q.pending.clear();
    }
}

fn read_cache_file(path: &Path) -> Option<(Vec<u8>, u32, u32)> {
    let data = std::fs::read(path).ok()?;
    if data.len() < 12 || &data[0..4] != ICON_CACHE_MAGIC {
        return None;
    }
    let w = u32::from_le_bytes(data[4..8].try_into().ok()?);
    let h = u32::from_le_bytes(data[8..12].try_into().ok()?);
    let need = (w as usize).checked_mul(h as usize)?.checked_mul(4)?;
    if w == 0 || h == 0 || data.len() != 12 + need {
        return None;
    }
    Some((data[12..].to_vec(), w, h))
}

fn write_cache_file(path: &Path, px: &[u8], w: u32, h: u32) {
    let mut buf = Vec::with_capacity(12 + px.len());
    buf.extend_from_slice(ICON_CACHE_MAGIC);
    buf.extend_from_slice(&w.to_le_bytes());
    buf.extend_from_slice(&h.to_le_bytes());
    buf.extend_from_slice(px);
    let tmp = path.with_extension("tmp");
    if std::fs::write(&tmp, &buf).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
}

fn post_icon(hwnd: HWND, key: String, size: u32, extracted: Option<(Vec<u8>, u32, u32)>) {
    let result = Box::new(IconResult {
        key,
        size,
        pixels: extracted.as_ref().map(|e| Arc::new(e.0.clone())),
        w: extracted.as_ref().map(|e| e.1).unwrap_or(0),
        h: extracted.as_ref().map(|e| e.2).unwrap_or(0),
    });
    unsafe {
        let _ = PostMessageW(
            hwnd,
            WM_APP_ICON,
            WPARAM(0),
            LPARAM(Box::into_raw(result) as isize),
        );
    }
}

/// 清理旧版本遗留的 `.icache` 文件，触发升级后自动按新算法重建并避免占用额外磁盘。
fn cleanup_legacy_cache(cache_dir: &Path) {
    let Ok(rd) = std::fs::read_dir(cache_dir) else { return };
    let current_prefix = format!("{ICON_CACHE_VERSION}_");
    for ent in rd.flatten() {
        let p = ent.path();
        let Some(name) = p.file_name().and_then(|s| s.to_str()) else { continue };
        if p.extension().is_some_and(|e| e.eq_ignore_ascii_case("icache"))
            && !name.starts_with(&current_prefix)
        {
            let _ = std::fs::remove_file(&p);
        }
    }
}

fn icon_thread(queue: Arc<(Mutex<Queue>, Condvar)>, hwnd_raw: isize, cache_dir: PathBuf) {
    let hwnd = HWND(hwnd_raw as *mut _);
    cleanup_legacy_cache(&cache_dir);
    loop {
        let mut batch: Vec<IconKey> = Vec::new();
        {
            let (lock, cv) = &*queue;
            let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
            while q.items.is_empty() {
                q = cv.wait(q).unwrap_or_else(|e| e.into_inner());
            }
            if q.items.len() < 16 {
                let (nq, _) = cv
                    .wait_timeout(q, Duration::from_millis(12))
                    .unwrap_or_else(|e| e.into_inner());
                q = nq;
            }
            while batch.len() < 32 {
                if let Some(k) = q.items.pop_front() {
                    batch.push(k);
                } else {
                    break;
                }
            }
        }

        let mut misses: Vec<(String, u32, PathBuf)> = Vec::new();
        for (key, size) in &batch {
            let p = IconWorker::cache_path(&cache_dir, key, *size);
            if let Some(hit) = read_cache_file(&p) {
                post_icon(hwnd, key.clone(), *size, Some(hit));
            } else {
                misses.push((key.clone(), *size, p));
            }
        }

        if !misses.is_empty() {
            run_worker_icons(&misses);
            for (key, size, path) in misses {
                let loaded = read_cache_file(&path);
                post_icon(hwnd, key, size, loaded);
            }
        }

        {
            let (lock, _) = &*queue;
            let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
            for k in batch {
                q.pending.remove(&k);
            }
        }
    }
}

/// 启动短时 `--worker-icons` 子进程批量提取缺失图标（超时 15 秒自动回收）。
fn run_worker_icons(items: &[(String, u32, PathBuf)]) {
    let Some(first_dir) = items.first().and_then(|x| x.2.parent()) else {
        return;
    };
    let req_path = first_dir.join(format!("req_{}.txt", std::process::id()));
    let mut lines = String::new();
    for (key, size, out) in items {
        let clean_key = key.replace(['\r', '\n', '\t'], " ");
        lines.push_str(&format!("{}\t{}\t{}\n", clean_key, size, out.display()));
    }
    if std::fs::write(&req_path, lines.as_bytes()).is_err() {
        return;
    }
    let exe = exe_path();
    if let Ok(mut child) = std::process::Command::new(exe)
        .arg("--worker-icons")
        .arg(&req_path)
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
    {
        let start = Instant::now();
        loop {
            match child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) => {
                    if start.elapsed() > Duration::from_secs(15) {
                        let _ = child.kill();
                        let _ = child.wait();
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
                Err(_) => break,
            }
        }
    }
    let _ = std::fs::remove_file(&req_path);
}

/// 短时工作进程入口：读取请求清单并提取所有图标落盘。
pub fn worker_extract_from_file(req_path: &Path) {
    let Ok(text) = std::fs::read_to_string(req_path) else {
        return;
    };
    let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
    let need_uninit = hr.is_ok();
    for line in text.lines() {
        let mut parts = line.splitn(3, '\t');
        let Some(key) = parts.next() else { continue };
        let Some(sz_str) = parts.next() else { continue };
        let Some(out_str) = parts.next() else { continue };
        let size = sz_str.parse::<u32>().unwrap_or(96);
        let out_path = Path::new(out_str);
        // 文件存在但内容不完整时也要重新提取，否则同一个缓存键每次请求都会落回占位图标。
        if read_cache_file(out_path).is_some() {
            continue;
        }
        if let Some((px, w, h)) = std::panic::catch_unwind(|| extract(key, size)).ok().flatten() {
            write_cache_file(out_path, &px, w, h);
        }
    }
    if need_uninit {
        unsafe { CoUninitialize() };
    }
}

/// 读取 .lnk 的目标路径（不解析网络路径）。
pub fn read_lnk_target(path: &Path) -> Option<String> {
    crate::win32::read_lnk(path)
        .map(|info| info.target)
        .filter(|target| !target.is_empty())
}

/// 非 .exe 的运行映像优先读取内嵌资源，使用独立缓存键避开旧的文件类型图标。
pub fn running_image_key(path: &str) -> String {
    if Path::new(path).extension().is_some_and(|ext| ext.eq_ignore_ascii_case("exe")) {
        path.to_owned()
    } else {
        format!("{IMAGE_RESOURCE_PREFIX}{path}")
    }
}

/// 同时保留包标识和映像路径：优先读应用资产，Shell 无法解析时仍可尝试原映像。
pub fn running_app_icon_key(path: &str, aumid: Option<&str>) -> String {
    aumid.map_or_else(|| running_image_key(path), |id| format!("{PACKAGED_IMAGE_PREFIX}{id}|{path}"))
}

/// 在 XML 片段中按词边界读取指定属性的值（自动跳过引号内部与注释干扰）。
fn xml_attr_value(fragment: &str, attr_name: &str) -> Option<String> {
    let bytes = fragment.as_bytes();
    let name_bytes = attr_name.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'"' || bytes[i] == b'\'' {
            let q = bytes[i];
            i += 1;
            while i < bytes.len() && bytes[i] != q {
                i += 1;
            }
            i += 1;
            continue;
        }
        let boundary_ok = i == 0 || bytes[i - 1].is_ascii_whitespace();
        if boundary_ok
            && i + name_bytes.len() <= bytes.len()
            && bytes[i..i + name_bytes.len()].eq_ignore_ascii_case(name_bytes)
        {
            let mut j = i + name_bytes.len();
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'=' {
                j += 1;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j < bytes.len() && (bytes[j] == b'"' || bytes[j] == b'\'') {
                    let q = bytes[j];
                    let val_start = j + 1;
                    let mut k = val_start;
                    while k < bytes.len() && bytes[k] != q {
                        k += 1;
                    }
                    if k < bytes.len() {
                        return Some(fragment[val_start..k].to_owned());
                    }
                }
            }
        }
        i += 1;
    }
    None
}

/// 规范化 AppxManifest 中的相对路径（去除前导 `./`、`.\`、`/`、`\` 并统一为反斜杠）。
fn normalize_manifest_rel_path(path: &str) -> String {
    let mut s = path.trim().replace('/', "\\");
    loop {
        if let Some(rest) = s.strip_prefix(".\\") {
            s = rest.to_string();
        } else if let Some(rest) = s.strip_prefix('\\') {
            s = rest.to_string();
        } else {
            break;
        }
    }
    s
}

/// 大小写不敏感查找 ASCII 标签结束位置，返回相对起点的字节偏移。
fn find_ascii_tag_ignore_case(haystack: &str, needle: &str) -> Option<usize> {
    let hb = haystack.as_bytes();
    let nb = needle.as_bytes();
    if nb.is_empty() || hb.len() < nb.len() {
        return None;
    }
    hb.windows(nb.len())
        .position(|win| win.eq_ignore_ascii_case(nb))
}

/// 在 AppxManifest.xml 中查找与包内相对可执行文件路径匹配且可见的 Application/@Id。
fn find_manifest_app_id(manifest_xml: &str, rel_exe: &str) -> Option<String> {
    let target_rel = normalize_manifest_rel_path(rel_exe);
    if target_rel.is_empty() {
        return None;
    }
    let bytes = manifest_xml.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i..].starts_with(b"<!--") {
            if let Some(end) = manifest_xml[i + 4..].find("-->") {
                i = i + 4 + end + 3;
                continue;
            }
            break;
        }
        let tag_pat = b"<Application";
        if i + tag_pat.len() < bytes.len()
            && bytes[i..i + tag_pat.len()].eq_ignore_ascii_case(tag_pat)
            && bytes[i + tag_pat.len()].is_ascii_whitespace()
        {
            let open_attr_start = i + tag_pat.len();
            let mut j = open_attr_start;
            let mut self_closing = false;
            while j < bytes.len() {
                if bytes[j] == b'"' || bytes[j] == b'\'' {
                    let q = bytes[j];
                    j += 1;
                    while j < bytes.len() && bytes[j] != q {
                        j += 1;
                    }
                    j += 1;
                    continue;
                }
                if bytes[j] == b'>' {
                    self_closing = j > open_attr_start && bytes[j - 1] == b'/';
                    break;
                }
                j += 1;
            }
            if j >= bytes.len() {
                break;
            }
            let open_tag_end = if self_closing { j - 1 } else { j };
            let open_tag = &manifest_xml[open_attr_start..open_tag_end];
            let (block, next_i) = if self_closing {
                (open_tag, j + 1)
            } else if let Some(rel_close) = find_ascii_tag_ignore_case(&manifest_xml[j + 1..], "</Application>") {
                let close_idx = j + 1 + rel_close;
                (&manifest_xml[i..close_idx], close_idx + "</Application>".len())
            } else {
                (&manifest_xml[i..], bytes.len())
            };
            i = next_i;
            // 跳过标记为不在应用列表显示（后台辅助进程）的入口，避免错配辅助项
            if xml_attr_value(block, "AppListEntry").is_some_and(|v| v.eq_ignore_ascii_case("none")) {
                continue;
            }
            if let Some(exec) = xml_attr_value(open_tag, "Executable") {
                let exec_norm = normalize_manifest_rel_path(&exec);
                if exec_norm.eq_ignore_ascii_case(&target_rel) {
                    if let Some(id) = xml_attr_value(open_tag, "Id").filter(|id| !id.is_empty()) {
                        return Some(id);
                    }
                }
            }
            continue;
        }
        i += 1;
    }
    None
}

/// 将 `uwp:<aumid>` 或 `WindowsApps` 包内可执行文件路径解析为 `shell:AppsFolder\<AUMID>`，
/// 优先通过 AppxManifest 资产获取高清矢量/单色图标（如 ChatGPT 的 lightunplated 资产）。
fn resolve_packaged_app_icon_key(key: &str) -> Option<String> {
    if let Some(aumid) = key.strip_prefix("uwp:") {
        let aumid = aumid.trim();
        if !aumid.is_empty() {
            return Some(format!("shell:AppsFolder\\{aumid}"));
        }
    }
    let comps: Vec<std::path::Component<'_>> = Path::new(key).components().collect();
    let wa_idx = comps.iter().position(|c| {
        matches!(c, std::path::Component::Normal(s) if s.to_str().is_some_and(|n| n.eq_ignore_ascii_case("WindowsApps")))
    })?;
    let pkg_dir = match comps.get(wa_idx + 1)? {
        std::path::Component::Normal(s) => s.to_str()?,
        _ => return None,
    };
    if comps.len() <= wa_idx + 2 {
        return None;
    }
    // 包目录全名形如 `<Name>_<Version>_<Arch>_<ResourceId>_<PublisherId>`，PFN 为 `<Name>_<PublisherId>`
    let parts: Vec<&str> = pkg_dir.split('_').collect();
    if parts.len() < 5 {
        return None;
    }
    let pkg_name = parts[..parts.len() - 4].join("_");
    let pub_id = parts[parts.len() - 1];
    if pkg_name.is_empty() || pub_id.is_empty() {
        return None;
    }
    let pfn = format!("{pkg_name}_{pub_id}");

    let mut pkg_root = PathBuf::new();
    for c in &comps[..=wa_idx + 1] {
        pkg_root.push(c.as_os_str());
    }
    let mut rel_parts = Vec::new();
    for c in &comps[wa_idx + 2..] {
        if let std::path::Component::Normal(s) = c {
            rel_parts.push(s.to_str()?);
        }
    }
    if rel_parts.is_empty() {
        return None;
    }
    let rel_exe = rel_parts.join("\\");
    let manifest_xml = std::fs::read_to_string(pkg_root.join("AppxManifest.xml")).ok()?;
    let app_id = find_manifest_app_id(&manifest_xml, &rel_exe)?;
    Some(format!("shell:AppsFolder\\{pfn}!{app_id}"))
}

/// 按键提取未归一化的原始图标位图（`uwp:` / `WindowsApps` 优先走 `shell:AppsFolder`，`.lnk` 兼顾打包目标与自身图标）。
fn extract_raw_icon(key: &str, fetch_sz: u32) -> Option<(Vec<u8>, u32, u32)> {
    if let Some((aumid, path)) = key.strip_prefix(PACKAGED_IMAGE_PREFIX).and_then(|key| key.split_once('|')) {
        return extract_item(&format!("shell:AppsFolder\\{aumid}"), fetch_sz)
            .or_else(|| extract_raw_icon(&running_image_key(path), fetch_sz));
    }
    // 便携应用可能用 .dat 承载可执行映像，Shell 按扩展名只会返回文件类型图标。
    if let Some(path) = key.strip_prefix(IMAGE_RESOURCE_PREFIX) {
        if let Some(app_key) = resolve_packaged_app_icon_key(path) {
            if let Some(img) = extract_item(&app_key, fetch_sz) {
                return Some(img);
            }
        }
        let mut icon = HICON::default();
        let status = unsafe {
            SHDefExtractIconW(PCWSTR(wide(path).as_ptr()), 0, 0, Some(&mut icon), None, fetch_sz)
        };
        if status.is_ok() && !icon.is_invalid() {
            if let Some(img) = hicon_to_straight_bgra(icon, fetch_sz) {
                return Some(img);
            }
        }
        return extract_item(path, fetch_sz);
    }
    if let Some(app_key) = resolve_packaged_app_icon_key(key) {
        return extract_item(&app_key, fetch_sz).or_else(|| extract_item(key, fetch_sz));
    }
    // 指向 WindowsApps 打包应用的快捷方式优先尝试 AppsFolder 资产，普通快捷方式保留自身定制图标优先。
    if Path::new(key).extension().is_some_and(|e| e.eq_ignore_ascii_case("lnk")) {
        let lnk_target = read_lnk_target(Path::new(key));
        if let Some(ref target_path) = lnk_target {
            if let Some(app_key) = resolve_packaged_app_icon_key(target_path) {
                if let Some(img) = extract_item(&app_key, fetch_sz) {
                    return Some(img);
                }
            }
        }
        if let Some(img) = extract_item(key, fetch_sz) {
            return Some(img);
        }
        if let Some(target_path) = lnk_target {
            if Path::new(&target_path).exists() {
                return extract_item(&target_path, fetch_sz);
            }
        }
        return None;
    }
    extract_item(key, fetch_sz)
}

/// 返回 (归一化预乘 BGRA 像素, 宽, 高)。仅在工作进程中调用。
pub fn extract(key: &str, size: u32) -> Option<(Vec<u8>, u32, u32)> {
    let target = size.clamp(32, 192);
    // 请求 256px 高清原图后再经精确 Lanczos3 重采样缩小，显著提升细节锐度与抗锯齿质量
    let fetch_sz = target.max(256);
    let raw = extract_raw_icon(key, fetch_sz)?;
    Some(normalize_and_premultiply(raw.0, raw.1, raw.2, target))
}

fn extract_item(key: &str, size: u32) -> Option<(Vec<u8>, u32, u32)> {
    let size = size.clamp(16, 256) as i32;
    unsafe {
        let w = wide(key);
        let item: IShellItem = SHCreateItemFromParsingName(PCWSTR(w.as_ptr()), None).ok()?;
        let fac: IShellItemImageFactory = item.cast().ok()?;
        let hbm = fac
            .GetImage(SIZE { cx: size, cy: size }, SIIGBF_ICONONLY | SIIGBF_RESIZETOFIT)
            .or_else(|_| fac.GetImage(SIZE { cx: size, cy: size }, SIIGBF_ICONONLY))
            .ok()?;
        let out = hbitmap_to_bgra(HBITMAP(hbm.0), true);
        let _ = DeleteObject(HGDIOBJ(hbm.0));
        out
    }
}

/// HBITMAP → BGRA 像素；兼容 DIBSECTION 与 GetIconInfo 返回的 DDB 位图。
pub fn hbitmap_to_bgra(hbm: HBITMAP, fill_alpha: bool) -> Option<(Vec<u8>, u32, u32)> {
    unsafe {
        let mut dib = DIBSECTION::default();
        let got = GetObjectW(
            HGDIOBJ(hbm.0),
            std::mem::size_of::<DIBSECTION>() as i32,
            Some(&mut dib as *mut _ as *mut _),
        );
        if got == 0 {
            return None;
        }
        // DDB 位图仅填充 dsBm，dsBmih 为 0；优先取 dsBmih，缺失时回退 dsBm
        let w = if dib.dsBmih.biWidth > 0 { dib.dsBmih.biWidth } else { dib.dsBm.bmWidth };
        let h = if dib.dsBmih.biHeight != 0 { dib.dsBmih.biHeight.abs() } else { dib.dsBm.bmHeight.abs() };
        if w <= 0 || h <= 0 {
            return None;
        }
        let bpp = if dib.dsBmih.biBitCount != 0 { dib.dsBmih.biBitCount } else { dib.dsBm.bmBitsPixel };
        let has_alpha = bpp == 32;
        let hdc = CreateCompatibleDC(windows::Win32::Graphics::Gdi::HDC::default());
        let mut bi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0 as u32,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut px = vec![0u8; (w * h * 4) as usize];
        let lines = GetDIBits(
            hdc,
            hbm,
            0,
            h as u32,
            Some(px.as_mut_ptr() as *mut _),
            &mut bi,
            DIB_RGB_COLORS,
        );
        let _ = DeleteDC(hdc);
        if lines == 0 {
            return None;
        }
        let mut any_alpha = false;
        for p in px.chunks_exact_mut(4) {
            if p[3] != 0 {
                any_alpha = true;
                break;
            }
        }
        if fill_alpha && (!has_alpha || !any_alpha) {
            for p in px.chunks_exact_mut(4) {
                p[3] = 255;
            }
        }
        Some((px, w as u32, h as u32))
    }
}

/// 通过 SHGetImageList(SHIL_JUMBO 256px) 提取高清系统内置图标（如回收站），失败回退 SHGSI_LARGEICON。
pub fn extract_stock_icon_hd(stock_id: windows::Win32::UI::Shell::SHSTOCKICONID, target: u32) -> Option<IconPixels> {
    use windows::Win32::UI::Controls::{IImageList, ILD_TRANSPARENT};
    use windows::Win32::UI::Shell::{
        SHGetImageList, SHGetStockIconInfo, SHGSI_ICON, SHGSI_LARGEICON, SHGSI_SYSICONINDEX,
        SHSTOCKICONINFO, SHIL_EXTRALARGE, SHIL_JUMBO,
    };
    unsafe {
        let mut info = SHSTOCKICONINFO {
            cbSize: std::mem::size_of::<SHSTOCKICONINFO>() as u32,
            ..Default::default()
        };
        if SHGetStockIconInfo(stock_id, SHGSI_SYSICONINDEX, &mut info).is_ok() {
            for list_id in [SHIL_JUMBO, SHIL_EXTRALARGE] {
                if let Ok(list) = SHGetImageList::<IImageList>(list_id as i32) {
                    if let Ok(hicon) = list.GetIcon(info.iSysImageIndex, ILD_TRANSPARENT.0) {
                        let raw_sz = if list_id == SHIL_JUMBO { 256 } else { 48 };
                        // 直接提取未预乘源像素再归一化，杜绝双重预乘导致的边缘黑边与粗糙锯齿
                        if let Some((raw_px, rw, rh)) = hicon_to_straight_bgra(hicon, raw_sz) {
                            let (norm, w, h) = normalize_and_premultiply(raw_px, rw, rh, target);
                            return Some(IconPixels { w, h, px: Arc::new(norm) });
                        }
                    }
                }
            }
        }
        if SHGetStockIconInfo(stock_id, SHGSI_ICON | SHGSI_LARGEICON, &mut info).is_ok() {
            if let Some((raw_px, rw, rh)) = hicon_to_straight_bgra(info.hIcon, target) {
                let (norm, w, h) = normalize_and_premultiply(raw_px, rw, rh, target);
                return Some(IconPixels { w, h, px: Arc::new(norm) });
            }
        }
    }
    None
}

/// 读取 HICON 原始未预乘 BGRA 像素：32bpp 含真 Alpha 时直接读取 hbmColor 保留原生抗锯齿；
/// 无内置 Alpha 的传统图标统一交由 DrawIconEx 合成，确保掩码与各类窗口图标 100% 兼容。
/// 调用后自动销毁传入的 `hicon`。
fn hicon_to_straight_bgra(hicon: windows::Win32::UI::WindowsAndMessaging::HICON, fallback_size: u32) -> Option<(Vec<u8>, u32, u32)> {
    use windows::Win32::UI::WindowsAndMessaging::{DestroyIcon, DrawIconEx, GetIconInfo, DI_NORMAL, ICONINFO};
    unsafe {
        let mut ii = ICONINFO::default();
        if GetIconInfo(hicon, &mut ii).is_ok() {
            let color_res = if !ii.hbmColor.is_invalid() {
                hbitmap_to_bgra(ii.hbmColor, false)
            } else {
                None
            };
            if !ii.hbmColor.is_invalid() {
                let _ = DeleteObject(HGDIOBJ(ii.hbmColor.0));
            }
            if !ii.hbmMask.is_invalid() {
                let _ = DeleteObject(HGDIOBJ(ii.hbmMask.0));
            }
            if let Some((px, w, h)) = color_res {
                // 仅当位图自带真实 Alpha 通道（含有效可见像素）时直出，否则交由 DrawIconEx 处理掩码
                let has_alpha = px.chunks_exact(4).any(|p| p[3] > 0);
                let has_transparent = px.chunks_exact(4).any(|p| p[3] < 255);
                if has_alpha && has_transparent && w >= 8 && h >= 8 {
                    let _ = DestroyIcon(hicon);
                    return Some((px, w, h));
                }
            }
        }

        // 回退路径：DrawIconEx 绘制到 32bpp DIB
        let size = fallback_size.max(16);
        let hdc = CreateCompatibleDC(windows::Win32::Graphics::Gdi::HDC::default());
        let bi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: size as i32,
                biHeight: -(size as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0 as u32,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut ptr: *mut std::ffi::c_void = std::ptr::null_mut();
        let Ok(bmp) = CreateDIBSection(hdc, &bi, DIB_RGB_COLORS, &mut ptr, windows::Win32::Foundation::HANDLE::default(), 0) else {
            // 分配失败时仍须释放已取得的设备上下文和图标句柄。
            let _ = DeleteDC(hdc);
            let _ = DestroyIcon(hicon);
            return None;
        };
        let old = windows::Win32::Graphics::Gdi::SelectObject(hdc, bmp);
        let ok = DrawIconEx(hdc, 0, 0, hicon, size as i32, size as i32, 0, windows::Win32::Graphics::Gdi::HBRUSH::default(), DI_NORMAL).is_ok();
        let _ = windows::Win32::Graphics::Gdi::SelectObject(hdc, old);
        let _ = DeleteDC(hdc);
        if !ok || ptr.is_null() {
            let _ = DeleteObject(HGDIOBJ(bmp.0));
            let _ = DestroyIcon(hicon);
            return None;
        }
        let slice = std::slice::from_raw_parts(ptr as *const u8, (size * size * 4) as usize);
        let mut px = slice.to_vec();
        let any_alpha = px.chunks_exact(4).any(|p| p[3] != 0);
        if !any_alpha {
            for p in px.chunks_exact_mut(4) {
                p[3] = 255;
            }
        }
        let _ = DeleteObject(HGDIOBJ(bmp.0));
        let _ = DestroyIcon(hicon);
        Some((px, size, size))
    }
}

/// HICON → 预乘 BGRA 正方形像素（托盘/窗口实时图标使用）。
pub fn hicon_to_pixels(hicon: windows::Win32::UI::WindowsAndMessaging::HICON, size: u32) -> Option<IconPixels> {
    let (raw, rw, rh) = hicon_to_straight_bgra(hicon, size)?;
    let target = size.clamp(16, 256);
    if rw == target && rh == target {
        let mut px = raw;
        let is_straight = detect_straight_alpha(&px);
        for p in px.chunks_exact_mut(4) {
            let a = p[3] as u32;
            if is_straight {
                p[0] = ((p[0] as u32 * a + 127) / 255).min(a) as u8;
                p[1] = ((p[1] as u32 * a + 127) / 255).min(a) as u8;
                p[2] = ((p[2] as u32 * a + 127) / 255).min(a) as u8;
            } else {
                p[0] = p[0].min(p[3]);
                p[1] = p[1].min(p[3]);
                p[2] = p[2].min(p[3]);
            }
        }
        return Some(defringe_white_matte_edges(IconPixels { w: rw, h: rh, px: Arc::new(px) }));
    }
    let premul = to_premul_f32(&raw);
    let mut out = vec![0u8; (target * target * 4) as usize];
    for y in 0..target as i32 {
        let sy0 = (y as f32 / target as f32) * rh as f32;
        let sy1 = ((y + 1) as f32 / target as f32) * rh as f32;
        for x in 0..target as i32 {
            let sx0 = (x as f32 / target as f32) * rw as f32;
            let sx1 = ((x + 1) as f32 / target as f32) * rw as f32;
            let [b, g, r, a] = sample_area_premul(&premul, rw as i32, rh as i32, 0, 0, rw as i32 - 1, rh as i32 - 1, sx0, sy0, sx1, sy1);
            let oi = ((y as u32 * target + x as u32) * 4) as usize;
            let ai = (a * 255.0).round().clamp(0.0, 255.0) as u8;
            out[oi] = (b * 255.0).round().clamp(0.0, ai as f32) as u8;
            out[oi + 1] = (g * 255.0).round().clamp(0.0, ai as f32) as u8;
            out[oi + 2] = (r * 255.0).round().clamp(0.0, ai as f32) as u8;
            out[oi + 3] = ai;
        }
    }
    Some(defringe_white_matte_edges(IconPixels { w: target, h: target, px: Arc::new(out) }))
}

/// 截取屏幕矩形为预乘 BGRA 像素（用于托盘图标镜像）。
pub fn capture_screen_rect(x: i32, y: i32, w: i32, h: i32) -> Option<IconPixels> {
    if w <= 0 || h <= 0 || w > 256 || h > 256 {
        return None;
    }
    unsafe {
        let screen = GetDC(HWND::default());
        if screen.is_invalid() {
            return None;
        }
        let hdc = CreateCompatibleDC(windows::Win32::Graphics::Gdi::HDC::default());
        let bi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0 as u32,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut ptr: *mut std::ffi::c_void = std::ptr::null_mut();
        let bmp = CreateDIBSection(hdc, &bi, DIB_RGB_COLORS, &mut ptr, windows::Win32::Foundation::HANDLE::default(), 0).ok()?;
        let old = windows::Win32::Graphics::Gdi::SelectObject(hdc, bmp);
        let ok = BitBlt(hdc, 0, 0, w, h, screen, x, y, SRCCOPY).is_ok();
        let _ = windows::Win32::Graphics::Gdi::SelectObject(hdc, old);
        let _ = DeleteDC(hdc);
        ReleaseDC(HWND::default(), screen);
        if !ok {
            let _ = DeleteObject(HGDIOBJ(bmp.0));
            return None;
        }
        let slice = std::slice::from_raw_parts(ptr as *const u8, (w * h * 4) as usize);
        let px = slice.to_vec();
        let _ = DeleteObject(HGDIOBJ(bmp.0));
        key_out_icon_background(px, w, h)
    }
}

/// 从 1px 外圈边缘计算稳健背景色与波动幅度（按通道取中位数以抗单边亮线/亚克力噪点）。
fn sample_perimeter_background(px: &[u8], w: usize, h: usize) -> Option<(u8, u8, u8, u16)> {
    if w == 0 || h == 0 || px.len() < w * h * 4 {
        return None;
    }
    let mut bs = Vec::with_capacity(w * 2 + h * 2);
    let mut gs = Vec::with_capacity(w * 2 + h * 2);
    let mut rs = Vec::with_capacity(w * 2 + h * 2);
    for y in 0..h {
        for x in 0..w {
            if y == 0 || y + 1 == h || x == 0 || x + 1 == w {
                let i = (y * w + x) * 4;
                bs.push(px[i]);
                gs.push(px[i + 1]);
                rs.push(px[i + 2]);
            }
        }
    }
    if bs.is_empty() {
        return None;
    }
    bs.sort_unstable();
    gs.sort_unstable();
    rs.sort_unstable();
    let mid = bs.len() / 2;
    let (kb, kg, kr) = (bs[mid], gs[mid], rs[mid]);

    // 取外圈色差的 75% 分位衡量背景平滑度，忽略顶部细线等局部离群边缘像素
    let mut dists = Vec::with_capacity(bs.len());
    for y in 0..h {
        for x in 0..w {
            if y == 0 || y + 1 == h || x == 0 || x + 1 == w {
                let i = (y * w + x) * 4;
                let d = px[i].abs_diff(kb) as u16
                    + px[i + 1].abs_diff(kg) as u16
                    + px[i + 2].abs_diff(kr) as u16;
                dists.push(d);
            }
        }
    }
    dists.sort_unstable();
    let spread = dists[(dists.len() * 3) / 4];
    Some((kb, kg, kr, spread))
}

/// 计算像素到背景参考色的曼哈顿色差。
#[inline]
fn bg_manhattan_dist(px: &[u8], idx: usize, kb: u8, kg: u8, kr: u8) -> u16 {
    let off = idx * 4;
    px[off].abs_diff(kb) as u16 + px[off + 1].abs_diff(kg) as u16 + px[off + 2].abs_diff(kr) as u16
}

/// 阶段 A：从外圈 1px 边界向内执行 4-连通泛洪，仅标记与外部相连的托盘背景，避免误抠前景内部白色/深色区域。
fn flood_outer_tray_background(
    px: &[u8],
    wu: usize,
    hu: usize,
    kb: u8,
    kg: u8,
    kr: u8,
    outer_tol: u16,
) -> (Vec<u8>, bool) {
    let total = wu * hu;
    let mut state = vec![0u8; total];
    let mut queue = VecDeque::new();
    let mut any_outer = false;

    for y in 0..hu {
        for x in 0..wu {
            if y == 0 || y + 1 == hu || x == 0 || x + 1 == wu {
                let idx = y * wu + x;
                if bg_manhattan_dist(px, idx, kb, kg, kr) <= outer_tol {
                    state[idx] = 1;
                    queue.push_back(idx);
                    any_outer = true;
                }
            }
        }
    }

    let step_tol = outer_tol + 8;
    while let Some(cur) = queue.pop_front() {
        let cx = cur % wu;
        let cy = cur / wu;
        let co = cur * 4;
        let neighbors = [
            (cx > 0).then(|| cur - 1),
            (cx + 1 < wu).then(|| cur + 1),
            (cy > 0).then(|| cur - wu),
            (cy + 1 < hu).then(|| cur + wu),
        ];
        for n_opt in neighbors {
            let Some(n) = n_opt else { continue };
            if state[n] != 0 || bg_manhattan_dist(px, n, kb, kg, kr) > outer_tol {
                continue;
            }
            let no = n * 4;
            let step_diff = px[co].abs_diff(px[no]) as u16
                + px[co + 1].abs_diff(px[no + 1]) as u16
                + px[co + 2].abs_diff(px[no + 2]) as u16;
            if step_diff <= step_tol {
                state[n] = 1;
                queue.push_back(n);
            }
        }
    }

    (state, any_outer)
}

/// 阶段 B：仅针对无彩色单色线稿图标（如 Seer / PixPin），抠除被封闭线稿围住且均值高度吻合外围背景的透明空洞。
fn clear_monochrome_enclosed_holes(
    px: &[u8],
    wu: usize,
    hu: usize,
    kb: u8,
    kg: u8,
    kr: u8,
    spread: u16,
    edge_tol: u16,
    state: &mut [u8],
) {
    let total = wu * hu;
    let mut fg_cnt = 0usize;
    let mut color_cnt = 0usize;
    for i in 0..total {
        if state[i] == 0 && bg_manhattan_dist(px, i, kb, kg, kr) > edge_tol {
            fg_cnt += 1;
            let off = i * 4;
            let sat = px[off].max(px[off + 1]).max(px[off + 2]) - px[off].min(px[off + 1]).min(px[off + 2]);
            if sat >= 48 {
                color_cnt += 1;
            }
        }
    }
    // 彩色图标（微信、QQ、9宫格等）一律跳过内部空洞检测，确保内部白色/浅色图案完整保留
    if fg_cnt == 0 || color_cnt * 100 >= fg_cnt * 8 {
        return;
    }

    let hole_tol = (spread + 8).clamp(10, 20);
    let hole_mean_tol = (spread + 6).clamp(8, 16);
    let mut visited = vec![false; total];
    let mut queue = VecDeque::new();
    let mut comp = Vec::new();

    for start in 0..total {
        if state[start] != 0 || visited[start] || bg_manhattan_dist(px, start, kb, kg, kr) > hole_tol {
            continue;
        }
        visited[start] = true;
        queue.clear();
        comp.clear();
        queue.push_back(start);

        let mut touches_canvas_edge = false;
        let mut touches_outer_bg = false;
        let mut sum_b = 0u64;
        let mut sum_g = 0u64;
        let mut sum_r = 0u64;
        let mut border_total = 0usize;
        let mut border_strong_fg = 0usize;

        while let Some(cur) = queue.pop_front() {
            comp.push(cur);
            let cx = cur % wu;
            let cy = cur / wu;
            if cx == 0 || cx + 1 == wu || cy == 0 || cy + 1 == hu {
                touches_canvas_edge = true;
            }
            let co = cur * 4;
            sum_b += px[co] as u64;
            sum_g += px[co + 1] as u64;
            sum_r += px[co + 2] as u64;

            let neighbors = [
                (cx > 0).then(|| cur - 1),
                (cx + 1 < wu).then(|| cur + 1),
                (cy > 0).then(|| cur - wu),
                (cy + 1 < hu).then(|| cur + wu),
            ];
            for n_opt in neighbors {
                let Some(n) = n_opt else { continue };
                if state[n] == 1 {
                    touches_outer_bg = true;
                    border_total += 1;
                    continue;
                }
                let nd = bg_manhattan_dist(px, n, kb, kg, kr);
                if nd <= hole_tol {
                    if !visited[n] {
                        visited[n] = true;
                        queue.push_back(n);
                    }
                } else {
                    border_total += 1;
                    if nd > edge_tol {
                        border_strong_fg += 1;
                    }
                }
            }
        }

        if touches_canvas_edge || touches_outer_bg || comp.is_empty() || border_total == 0 {
            continue;
        }
        let len = comp.len() as u64;
        let mb = (sum_b / len) as u8;
        let mg = (sum_g / len) as u8;
        let mr = (sum_r / len) as u8;
        let mean_dist = mb.abs_diff(kb) as u16 + mg.abs_diff(kg) as u16 + mr.abs_diff(kr) as u16;
        if mean_dist <= hole_mean_tol && border_strong_fg * 100 >= border_total * 70 {
            for idx in &comp {
                state[*idx] = 1;
            }
        }
    }
}

/// 按 8-邻域距离背景像素的层数对像素分级：0=背景，1=紧邻背景第1圈，2=第2圈，3=深层内部前景。
fn compute_foreground_rings(is_bg: &[bool], wu: usize, hu: usize) -> Vec<u8> {
    let total = wu * hu;
    let has_match_neighbor = |idx: usize, predicate: &dyn Fn(usize) -> bool| -> bool {
        let cx = idx % wu;
        let cy = idx / wu;
        for dy in -1i32..=1 {
            let ny = cy as i32 + dy;
            if ny < 0 || ny >= hu as i32 {
                continue;
            }
            for dx in -1i32..=1 {
                if dx == 0 && dy == 0 {
                    continue;
                }
                let nx = cx as i32 + dx;
                if nx < 0 || nx >= wu as i32 {
                    continue;
                }
                if predicate(ny as usize * wu + nx as usize) {
                    return true;
                }
            }
        }
        false
    };

    let mut ring = vec![0u8; total];
    for i in 0..total {
        if !is_bg[i] {
            ring[i] = if has_match_neighbor(i, &|ni| is_bg[ni]) { 1 } else { 3 };
        }
    }
    for i in 0..total {
        if ring[i] == 3 && has_match_neighbor(i, &|ni| ring[ni] == 1) {
            ring[i] = 2;
        }
    }
    ring
}

/// 在指定邻域半径内寻找满足层级要求且距背景参考色最远的前景像素。
fn find_keyed_ref_color(
    px: &[u8],
    wu: usize,
    hu: usize,
    idx: usize,
    radius: i32,
    kb: u8,
    kg: u8,
    kr: u8,
    ring: &[u8],
    min_ring: u8,
) -> Option<[f32; 3]> {
    let cx = idx % wu;
    let cy = idx / wu;
    let mut best: Option<(u16, [f32; 3])> = None;
    for dy in -radius..=radius {
        let ny = cy as i32 + dy;
        if ny < 0 || ny >= hu as i32 {
            continue;
        }
        for dx in -radius..=radius {
            if dx == 0 && dy == 0 {
                continue;
            }
            let nx = cx as i32 + dx;
            if nx < 0 || nx >= wu as i32 {
                continue;
            }
            let ni = ny as usize * wu + nx as usize;
            if ring[ni] < min_ring {
                continue;
            }
            let dist = bg_manhattan_dist(px, ni, kb, kg, kr);
            if best.is_none_or(|(bd, _)| dist > bd) {
                let no = ni * 4;
                best = Some((dist, [px[no] as f32, px[no + 1] as f32, px[no + 2] as f32]));
            }
        }
    }
    best.map(|(_, col)| col)
}

/// 阶段 C：基于前景/背景状态图执行两层外轮廓颜色线反混合抗锯齿并生成预乘 BGRA 像素。
fn compose_keyed_icon(
    px: &[u8],
    wu: usize,
    hu: usize,
    kb: u8,
    kg: u8,
    kr: u8,
    outer_tol: u16,
    edge_tol: u16,
    state: &[u8],
) -> Vec<u8> {
    let total = wu * hu;
    let is_bg: Vec<bool> = (0..total).map(|i| state[i] == 1).collect();
    let ring = compute_foreground_rings(&is_bg, wu, hu);

    let mut out = vec![0u8; total * 4];
    let bg_f = [kb as f32, kg as f32, kr as f32];
    let ramp_span = (edge_tol.saturating_sub(outer_tol)).max(1) as f32;

    for i in 0..total {
        let off = i * 4;
        if ring[i] == 0 {
            continue;
        }
        if ring[i] == 3 {
            out[off] = px[off];
            out[off + 1] = px[off + 1];
            out[off + 2] = px[off + 2];
            out[off + 3] = 255;
            continue;
        }

        // 外沿第 1 圈优先向 5×5 内的第 3 层纯内部像素找参考色；第 2 圈仅严格参照第 3 层执行温和反混合
        let (f_ref_opt, t_min, t_max, max_perp) = if ring[i] == 1 {
            let r = find_keyed_ref_color(px, wu, hu, i, 2, kb, kg, kr, &ring, 3)
                .or_else(|| find_keyed_ref_color(px, wu, hu, i, 1, kb, kg, kr, &ring, 1));
            (r, 0.04f32, 0.96f32, 28.0f32)
        } else {
            let r = find_keyed_ref_color(px, wu, hu, i, 1, kb, kg, kr, &ring, 3);
            (r, 0.12f32, 0.88f32, 18.0f32)
        };

        let mut handled = false;
        if let Some(f_ref) = f_ref_opt {
            let v = [f_ref[0] - bg_f[0], f_ref[1] - bg_f[1], f_ref[2] - bg_f[2]];
            let len2 = v[0] * v[0] + v[1] * v[1] + v[2] * v[2];
            if len2 >= 36.0 * 36.0 {
                let u = [
                    px[off] as f32 - bg_f[0],
                    px[off + 1] as f32 - bg_f[1],
                    px[off + 2] as f32 - bg_f[2],
                ];
                let t = (u[0] * v[0] + u[1] * v[1] + u[2] * v[2]) / len2;
                if t > t_min && t < t_max {
                    let perp = (px[off] as f32 - (bg_f[0] + t * v[0])).abs()
                        .max((px[off + 1] as f32 - (bg_f[1] + t * v[1])).abs())
                        .max((px[off + 2] as f32 - (bg_f[2] + t * v[2])).abs());
                    if perp <= max_perp {
                        let a = (t * 255.0).round().clamp(1.0, 255.0);
                        out[off] = (f_ref[0] * t).round().clamp(0.0, a) as u8;
                        out[off + 1] = (f_ref[1] * t).round().clamp(0.0, a) as u8;
                        out[off + 2] = (f_ref[2] * t).round().clamp(0.0, a) as u8;
                        out[off + 3] = a as u8;
                        handled = true;
                    }
                }
            }
        }

        if handled {
            continue;
        }

        let dist = bg_manhattan_dist(px, i, kb, kg, kr);
        if ring[i] == 1 && dist < edge_tol {
            let t = (dist.saturating_sub(outer_tol) as f32 / ramp_span).clamp(0.0, 1.0);
            let a = (t * 255.0).round().clamp(1.0, 255.0);
            let inv = 1.0 - t;
            out[off] = (px[off] as f32 - inv * bg_f[0]).round().clamp(0.0, a) as u8;
            out[off + 1] = (px[off + 1] as f32 - inv * bg_f[1]).round().clamp(0.0, a) as u8;
            out[off + 2] = (px[off + 2] as f32 - inv * bg_f[2]).round().clamp(0.0, a) as u8;
            out[off + 3] = a as u8;
        } else {
            out[off] = px[off];
            out[off + 1] = px[off + 1];
            out[off + 2] = px[off + 2];
            out[off + 3] = 255;
        }
    }

    out
}

/// 按白底混色模型 $C = (1 - \beta) F_{\text{ref}} + \beta W$ 反解单像素的保留不透明度、还原纯前景色与投影残差。
fn solve_white_matte(c: [f32; 3], f_ref: [f32; 3]) -> Option<(f32, [f32; 3], f32, f32)> {
    let luma_ref = (0.114 * f_ref[0] + 0.587 * f_ref[1] + 0.299 * f_ref[2]) / 255.0;
    // 内部参考本身已是白色/极浅色（如白卡/白纸/纯白图标）时直接跳过，避免误伤
    if luma_ref > 0.78 {
        return None;
    }
    let v = [255.0 - f_ref[0], 255.0 - f_ref[1], 255.0 - f_ref[2]];
    let len2 = v[0] * v[0] + v[1] * v[1] + v[2] * v[2];
    if len2 < 45.0 * 45.0 {
        return None;
    }
    let u = [c[0] - f_ref[0], c[1] - f_ref[1], c[2] - f_ref[2]];
    let beta = (u[0] * v[0] + u[1] * v[1] + u[2] * v[2]) / len2;
    let luma_c = (0.114 * c[0] + 0.587 * c[1] + 0.299 * c[2]) / 255.0;
    if luma_c - luma_ref < 0.08 || !(0.16..=0.98).contains(&beta) {
        return None;
    }
    let perp = (c[0] - (f_ref[0] + beta * v[0])).abs()
        .max((c[1] - (f_ref[1] + beta * v[1])).abs())
        .max((c[2] - (f_ref[2] + beta * v[2])).abs());
    if perp > 26.0 {
        return None;
    }
    let keep = (1.0 - beta).clamp(0.0, 0.88);
    let clean_fg = if beta <= 0.65 {
        let denom = (1.0 - beta).max(0.35);
        [
            (((c[0] - beta * 255.0) / denom).clamp(0.0, 255.0)) * 0.65 + f_ref[0] * 0.35,
            (((c[1] - beta * 255.0) / denom).clamp(0.0, 255.0)) * 0.65 + f_ref[1] * 0.35,
            (((c[2] - beta * 255.0) / denom).clamp(0.0, 255.0)) * 0.65 + f_ref[2] * 0.35,
        ]
    } else {
        f_ref
    };
    Some((keep, clean_fg, beta, perp))
}

/// 在 5×5 邻域中为指定外沿像素搜索最小投影残差的白底混色反解（优先选用深层第 3 圈参考像素）。
fn best_white_matte_match(
    straight: &[[f32; 3]],
    alpha: &[u8],
    ring: &[u8],
    wu: usize,
    hu: usize,
    idx: usize,
    target_ring: u8,
    min_alpha: u8,
    max_perp: f32,
    min_beta: f32,
) -> Option<(f32, [f32; 3], f32)> {
    let cx = idx % wu;
    let cy = idx / wu;
    let mut best: Option<(f32, f32, [f32; 3], f32)> = None;
    for dy in -2i32..=2 {
        let ny = cy as i32 + dy;
        if ny < 0 || ny >= hu as i32 {
            continue;
        }
        for dx in -2i32..=2 {
            if dx == 0 && dy == 0 {
                continue;
            }
            let nx = cx as i32 + dx;
            if nx < 0 || nx >= wu as i32 {
                continue;
            }
            let ni = ny as usize * wu + nx as usize;
            if ring[ni] < target_ring || alpha[ni] < min_alpha {
                continue;
            }
            if let Some((keep, clean_fg, beta, perp)) = solve_white_matte(straight[idx], straight[ni]) {
                if perp <= max_perp && beta >= min_beta && best.is_none_or(|(bp, _, _, _)| perp < bp) {
                    best = Some((perp, keep, clean_fg, beta));
                }
            }
        }
    }
    best.map(|(_, keep, clean_fg, beta)| (keep, clean_fg, beta))
}

/// 面向自带浅色/白底抗锯齿毛边的透明异形图标（如旧式 `.ico` / 浅色画布导出图标）做通用外轮廓反混合清理。
/// 通过全轮廓比例门槛与内部亮度检查，100% 保护白底卡片、干净彩色图标、单色图标与局部白色高光。
pub fn defringe_white_matte_edges(icon: IconPixels) -> IconPixels {
    let (wu, hu) = (icon.w as usize, icon.h as usize);
    let Some(total) = wu.checked_mul(hu) else { return icon };
    if wu < 8 || hu < 8 || icon.px.len() < total * 4 {
        return icon;
    }
    let src = icon.px.as_slice();
    let mut alpha = Vec::with_capacity(total);
    let mut straight = Vec::with_capacity(total);
    let mut is_bg = Vec::with_capacity(total);
    let mut trans = 0usize;
    for i in 0..total {
        let off = i * 4;
        let a = src[off + 3];
        alpha.push(a);
        if a <= 20 {
            trans += 1;
            is_bg.push(true);
            straight.push([0.0, 0.0, 0.0]);
        } else {
            is_bg.push(false);
            let af = a as f32 / 255.0;
            straight.push([
                (src[off] as f32 / af).clamp(0.0, 255.0),
                (src[off + 1] as f32 / af).clamp(0.0, 255.0),
                (src[off + 2] as f32 / af).clamp(0.0, 255.0),
            ]);
        }
    }
    // 满幅实心卡片（透明留白不足 12%）直接跳过
    if trans * 100 < total * 12 {
        return icon;
    }

    let ring = compute_foreground_rings(&is_bg, wu, hu);
    let mut r1_matches: Vec<Option<(f32, [f32; 3], f32)>> = vec![None; total];
    let mut edge_cnt = 0usize;
    let mut fringe_cnt = 0usize;

    for i in 0..total {
        if ring[i] != 1 {
            continue;
        }
        edge_cnt += 1;
        let matched = best_white_matte_match(&straight, &alpha, &ring, wu, hu, i, 3, 200, 26.0, 0.16)
            .or_else(|| best_white_matte_match(&straight, &alpha, &ring, wu, hu, i, 2, 200, 26.0, 0.16));
        if matched.is_some() {
            fringe_cnt += 1;
            r1_matches[i] = matched;
        }
    }

    // 仅当至少 24% 的外轮廓系统性出现白底混色时才清理，避免局部高光误触发
    if edge_cnt < 8 || fringe_cnt * 100 < edge_cnt * 24 {
        return icon;
    }

    let mut out = icon.px.as_ref().clone();
    let mut cleaned_r1 = vec![false; total];
    let mut cleaned_r1_fg: Vec<Option<[f32; 3]>> = vec![None; total];

    let write_premul = |buf: &mut [u8], idx: usize, fg: [f32; 3], new_a: u8| {
        let off = idx * 4;
        if new_a <= 20 {
            buf[off..off + 4].fill(0);
        } else {
            let af = new_a as f32 / 255.0;
            let a_max = new_a as f32;
            buf[off] = (fg[0] * af).round().clamp(0.0, a_max) as u8;
            buf[off + 1] = (fg[1] * af).round().clamp(0.0, a_max) as u8;
            buf[off + 2] = (fg[2] * af).round().clamp(0.0, a_max) as u8;
            buf[off + 3] = new_a;
        }
    };

    // 1. 清理第 1 圈命中白底混色的外沿像素
    for i in 0..total {
        if let Some((keep, clean_fg, _)) = r1_matches[i] {
            let new_a = (alpha[i] as f32 * keep).round().clamp(0.0, 255.0) as u8;
            write_premul(&mut out, i, clean_fg, new_a);
            cleaned_r1[i] = true;
            if new_a > 20 {
                cleaned_r1_fg[i] = Some(clean_fg);
            }
        }
    }

    // 2. 柔化或清除紧邻已清理白边的孤立浅灰白外沿碎渣
    for i in 0..total {
        if ring[i] != 1 || cleaned_r1[i] {
            continue;
        }
        let c = straight[i];
        let luma = (0.114 * c[0] + 0.587 * c[1] + 0.299 * c[2]) / 255.0;
        let sat = (c[0].max(c[1]).max(c[2]) - c[0].min(c[1]).min(c[2])) / 255.0;
        if luma <= 0.76 || sat >= 0.14 {
            continue;
        }
        let cx = i % wu;
        let cy = i / wu;
        let mut adj_cleaned = false;
        let mut ref_fg: Option<[f32; 3]> = None;
        for dy in -1i32..=1 {
            let ny = cy as i32 + dy;
            if ny < 0 || ny >= hu as i32 {
                continue;
            }
            for dx in -1i32..=1 {
                if dx == 0 && dy == 0 {
                    continue;
                }
                let nx = cx as i32 + dx;
                if nx < 0 || nx >= wu as i32 {
                    continue;
                }
                let ni = ny as usize * wu + nx as usize;
                if cleaned_r1[ni] {
                    adj_cleaned = true;
                    if ref_fg.is_none() {
                        ref_fg = cleaned_r1_fg[ni];
                    }
                }
            }
        }
        if adj_cleaned {
            if let Some(fg) = ref_fg {
                let new_a = (alpha[i] as f32 * 0.35).round().clamp(0.0, 255.0) as u8;
                write_premul(&mut out, i, fg, new_a);
            } else {
                out[i * 4..i * 4 + 4].fill(0);
            }
        }
    }

    // 3. 对紧邻已清理第 1 圈的第 2 圈外沿做严格反混合，收敛 2px 浅白残留圈
    for i in 0..total {
        if ring[i] != 2 {
            continue;
        }
        let cx = i % wu;
        let cy = i / wu;
        let mut adj_cleaned = false;
        'chk: for dy in -1i32..=1 {
            let ny = cy as i32 + dy;
            if ny < 0 || ny >= hu as i32 {
                continue;
            }
            for dx in -1i32..=1 {
                if dx == 0 && dy == 0 {
                    continue;
                }
                let nx = cx as i32 + dx;
                if nx < 0 || nx >= wu as i32 {
                    continue;
                }
                if cleaned_r1[ny as usize * wu + nx as usize] {
                    adj_cleaned = true;
                    break 'chk;
                }
            }
        }
        if !adj_cleaned {
            continue;
        }
        if let Some((_, clean_fg, beta)) = best_white_matte_match(&straight, &alpha, &ring, wu, hu, i, 3, 220, 20.0, 0.22) {
            let new_a = (alpha[i] as f32 * (1.0 - beta * 0.85)).round().clamp(1.0, 255.0) as u8;
            write_premul(&mut out, i, clean_fg, new_a);
        }
    }

    IconPixels { w: icon.w, h: icon.h, px: Arc::new(out) }
}

/// 将不透明的原生托盘截图转为带透明背景的预乘图标像素（外围连通泛洪抠图、单色封闭空洞清理、两层抗锯齿反混合与白底去毛边）。
pub fn key_out_icon_background(mut px: Vec<u8>, w: i32, h: i32) -> Option<IconPixels> {
    let (wu, hu) = (usize::try_from(w).ok()?, usize::try_from(h).ok()?);
    let total = wu.checked_mul(hu)?;
    if px.len() < total.checked_mul(4)? {
        return None;
    }
    let (kb, kg, kr, spread) = sample_perimeter_background(&px, wu, hu)?;
    let outer_tol = (spread + 10).clamp(12, 26);
    let edge_tol = (outer_tol + 24).min(56);

    let (mut state, any_outer) = flood_outer_tray_background(&px, wu, hu, kb, kg, kr, outer_tol);
    if !any_outer {
        for pixel in px.chunks_exact_mut(4).take(total) {
            pixel[3] = 255;
        }
        return Some(IconPixels { w: w as u32, h: h as u32, px: Arc::new(px) });
    }

    clear_monochrome_enclosed_holes(&px, wu, hu, kb, kg, kr, spread, edge_tol, &mut state);
    let out = compose_keyed_icon(&px, wu, hu, kb, kg, kr, outer_tol, edge_tol, &state);
    Some(defringe_white_matte_edges(IconPixels { w: w as u32, h: h as u32, px: Arc::new(out) }))
}

/// 检测 32bpp BGRA 像素缓冲是否为未预乘（straight alpha）。
/// 若存在任意半透明像素的 RGB 明显大于 Alpha，则必为 straight alpha。
fn detect_straight_alpha(px: &[u8]) -> bool {
    let mut has_semi = false;
    for p in px.chunks_exact(4) {
        let a = p[3];
        if a > 0 && a < 252 {
            has_semi = true;
            if p[0] > a.saturating_add(2) || p[1] > a.saturating_add(2) || p[2] > a.saturating_add(2) {
                return true;
            }
        }
    }
    // 纯二值透明图标（全 0 或全 255）视为 straight（等价且保证透明像素 RGB 归零）
    !has_semi
}

/// 将 32bpp BGRA（自动识别 straight 或已预乘）转为统一浮点预乘 BGRA `[b, g, r, a]`（0..1）。
fn to_premul_f32(px: &[u8]) -> Vec<[f32; 4]> {
    let straight = detect_straight_alpha(px);
    let mut out = Vec::with_capacity(px.len() / 4);
    for p in px.chunks_exact(4) {
        let a = p[3] as f32 / 255.0;
        if a <= 0.0 {
            out.push([0.0, 0.0, 0.0, 0.0]);
        } else if straight {
            out.push([
                (p[0] as f32 / 255.0) * a,
                (p[1] as f32 / 255.0) * a,
                (p[2] as f32 / 255.0) * a,
                a,
            ]);
        } else {
            out.push([
                (p[0] as f32 / 255.0).min(a),
                (p[1] as f32 / 255.0).min(a),
                (p[2] as f32 / 255.0).min(a),
                a,
            ]);
        }
    }
    out
}

/// 在预乘浮点图像上执行精确区域重采样（缩小用精确像素足迹盒滤，放大用预乘双线性插值），杜绝锯齿与黑边。
#[allow(clippy::too_many_arguments)]
fn sample_area_premul(
    premul: &[[f32; 4]],
    iw: i32,
    _ih: i32,
    min_x: i32,
    min_y: i32,
    max_x: i32,
    max_y: i32,
    sx0: f32,
    sy0: f32,
    sx1: f32,
    sy1: f32,
) -> [f32; 4] {
    let span_x = (sx1 - sx0).max(1e-4);
    let span_y = (sy1 - sy0).max(1e-4);
    // 放大或近似 1:1：使用预乘双线性插值保证平滑
    if span_x <= 1.05 && span_y <= 1.05 {
        let cx = (sx0 + sx1) * 0.5 - 0.5;
        let cy = (sy0 + sy1) * 0.5 - 0.5;
        let x0 = (cx.floor() as i32).clamp(min_x, max_x);
        let x1 = (x0 + 1).min(max_x);
        let y0 = (cy.floor() as i32).clamp(min_y, max_y);
        let y1 = (y0 + 1).min(max_y);
        let tx = (cx - x0 as f32).clamp(0.0, 1.0);
        let ty = (cy - y0 as f32).clamp(0.0, 1.0);
        let p00 = premul[(y0 * iw + x0) as usize];
        let p10 = premul[(y0 * iw + x1) as usize];
        let p01 = premul[(y1 * iw + x0) as usize];
        let p11 = premul[(y1 * iw + x1) as usize];
        let w00 = (1.0 - tx) * (1.0 - ty);
        let w10 = tx * (1.0 - ty);
        let w01 = (1.0 - tx) * ty;
        let w11 = tx * ty;
        return [
            p00[0] * w00 + p10[0] * w10 + p01[0] * w01 + p11[0] * w11,
            p00[1] * w00 + p10[1] * w10 + p01[1] * w01 + p11[1] * w11,
            p00[2] * w00 + p10[2] * w10 + p01[2] * w01 + p11[2] * w11,
            p00[3] * w00 + p10[3] * w10 + p01[3] * w01 + p11[3] * w11,
        ];
    }

    // 缩小：按目标像素在源图像上的精确覆盖面积加权积分（避免 2x2 双线性跳点混叠）
    let ix0 = (sx0.floor() as i32).clamp(min_x, max_x);
    let ix1 = ((sx1 - 1e-4).floor() as i32).clamp(min_x, max_x);
    let iy0 = (sy0.floor() as i32).clamp(min_y, max_y);
    let iy1 = ((sy1 - 1e-4).floor() as i32).clamp(min_y, max_y);
    let mut sb = 0.0f32;
    let mut sg = 0.0f32;
    let mut sr = 0.0f32;
    let mut sa = 0.0f32;
    let mut wsum = 0.0f32;
    for iy in iy0..=iy1 {
        let wy = ((iy as f32 + 1.0).min(sy1) - (iy as f32).max(sy0)).max(0.0);
        if wy <= 0.0 {
            continue;
        }
        let row = (iy * iw) as usize;
        for ix in ix0..=ix1 {
            let wx = ((ix as f32 + 1.0).min(sx1) - (ix as f32).max(sx0)).max(0.0);
            let w = wx * wy;
            if w <= 0.0 {
                continue;
            }
            let p = premul[row + ix as usize];
            sb += p[0] * w;
            sg += p[1] * w;
            sr += p[2] * w;
            sa += p[3] * w;
            wsum += w;
        }
    }
    if wsum <= 1e-6 {
        return [0.0; 4];
    }
    let inv = 1.0 / wsum;
    [sb * inv, sg * inv, sr * inv, sa * inv]
}

#[inline]
fn lanczos3(x: f32) -> f32 {
    let ax = x.abs();
    if ax < 1e-5 {
        return 1.0;
    }
    if ax >= 3.0 {
        return 0.0;
    }
    let pi_x = std::f32::consts::PI * ax;
    (pi_x.sin() / pi_x) * ((pi_x / 3.0).sin() / (pi_x / 3.0))
}

/// 在预乘 f32 BGRA 缓冲上执行 2-pass 自适应支撑 Lanczos3 重采样，
/// 并根据 `clamp_edge` 决定边缘外插方式（实心方卡钳位、非矩形零填充，消除十字突刺）。
fn resample_premul_f32(
    premul: &[[f32; 4]],
    sw: i32,
    sh: i32,
    min_x: i32,
    min_y: i32,
    max_x: i32,
    max_y: i32,
    dw: u32,
    dh: u32,
    clamp_edge: bool,
) -> Vec<[f32; 4]> {
    let dw = dw.max(1) as usize;
    let dh = dh.max(1) as usize;
    let cw_i = (max_x - min_x + 1).max(1);
    let ch_i = (max_y - min_y + 1).max(1);
    let cw = cw_i as f32;
    let ch = ch_i as f32;

    // 预计算一维 Lanczos3 抽头权重表，大幅降低逐像素重采样时的三角函数调用
    let build_taps = |dst_len: usize, src_min: i32, src_len: f32| -> Vec<(Vec<(i32, f32)>, f32)> {
        let src_max = src_min + src_len as i32 - 1;
        let scale = dst_len as f32 / src_len;
        let inv_scale = if scale < 1.0 { scale } else { 1.0 };
        let radius = (3.0 / inv_scale).ceil() as i32;
        (0..dst_len)
            .map(|d| {
                let center = src_min as f32 + ((d as f32 + 0.5) / dst_len as f32) * src_len - 0.5;
                let base = center.floor() as i32;
                let mut taps = Vec::with_capacity((radius * 2 + 2) as usize);
                let mut wsum = 0.0f32;
                for s in (base - radius)..=(base + radius + 1) {
                    let w = lanczos3((center - s as f32) * inv_scale);
                    if w.abs() < 1e-6 {
                        continue;
                    }
                    wsum += w;
                    if clamp_edge {
                        taps.push((s.clamp(src_min, src_max), w));
                    } else if s >= src_min && s <= src_max {
                        taps.push((s, w));
                    }
                }
                (taps, wsum)
            })
            .collect()
    };

    let x_taps = build_taps(dw, min_x, cw);
    let y_taps = build_taps(dh, min_y, ch);
    let mut horiz = vec![[0.0f32; 4]; dw * ch_i as usize];
    for sy_off in 0..ch_i {
        let sy = (min_y + sy_off).clamp(0, sh - 1);
        let row_src = (sy * sw) as usize;
        let row_dst = sy_off as usize * dw;
        for (dx, (taps, wsum)) in x_taps.iter().enumerate() {
            if *wsum <= 1e-6 {
                continue;
            }
            let [mut sb, mut sg, mut sr, mut sa] = [0.0f32; 4];
            for &(sx, w) in taps {
                let p = premul[row_src + sx.clamp(0, sw - 1) as usize];
                sb += p[0] * w;
                sg += p[1] * w;
                sr += p[2] * w;
                sa += p[3] * w;
            }
            let inv = 1.0 / *wsum;
            let a = (sa * inv).clamp(0.0, 1.0);
            horiz[row_dst + dx] = [
                (sb * inv).clamp(0.0, a),
                (sg * inv).clamp(0.0, a),
                (sr * inv).clamp(0.0, a),
                a,
            ];
        }
    }

    let mut out = vec![[0.0f32; 4]; dw * dh];
    for (dy, (taps, wsum)) in y_taps.iter().enumerate() {
        if *wsum <= 1e-6 {
            continue;
        }
        let inv = 1.0 / *wsum;
        let row_dst = dy * dw;
        for dx in 0..dw {
            let [mut sb, mut sg, mut sr, mut sa] = [0.0f32; 4];
            for &(sy, w) in taps {
                let sy_off = (sy - min_y).clamp(0, ch_i - 1) as usize;
                let p = horiz[sy_off * dw + dx];
                sb += p[0] * w;
                sg += p[1] * w;
                sr += p[2] * w;
                sa += p[3] * w;
            }
            let a = (sa * inv).clamp(0.0, 1.0);
            out[row_dst + dx] = [
                (sb * inv).clamp(0.0, a),
                (sg * inv).clamp(0.0, a),
                (sr * inv).clamp(0.0, a),
                a,
            ];
        }
    }
    out
}

/// 图标内容边界归一化：裁剪透明留白、尖角矩形圆角化、
/// 纯暗色透明图标自动衬 macOS 浅色圆角卡片、全预乘 Lanczos3 重采样（绝不双重预乘）。
pub fn normalize_and_premultiply(px: Vec<u8>, w: u32, h: u32, target: u32) -> (Vec<u8>, u32, u32) {
    let target = target.max(1);
    let expected = (w as usize).saturating_mul(h as usize).saturating_mul(4);
    if w == 0 || h == 0 || expected == 0 || px.len() < expected {
        return (vec![0u8; (target * target * 4) as usize], target, target);
    }
    let iw = w as i32;
    let ih = h as i32;
    let premul = to_premul_f32(&px[..expected]);
    // 边界钳位访问，防止 1×1 等极小位图在角点/边距探测时越界
    let at = |x: i32, y: i32| -> [u8; 4] {
        let cx = x.clamp(0, iw - 1);
        let cy = y.clamp(0, ih - 1);
        let i = ((cy * iw + cx) * 4) as usize;
        [px[i], px[i + 1], px[i + 2], px[i + 3]]
    };

    let (mut cmin_x, mut cmin_y, mut cmax_x, mut cmax_y) = (iw, ih, -1i32, -1i32);
    let (mut lmin_x, mut lmin_y, mut lmax_x, mut lmax_y) = (iw, ih, -1i32, -1i32);
    for y in 0..ih {
        for x in 0..iw {
            let a = at(x, y)[3];
            if a >= 170 {
                cmin_x = cmin_x.min(x);
                cmin_y = cmin_y.min(y);
                cmax_x = cmax_x.max(x);
                cmax_y = cmax_y.max(y);
            }
            if a > 18 {
                lmin_x = lmin_x.min(x);
                lmin_y = lmin_y.min(y);
                lmax_x = lmax_x.max(x);
                lmax_y = lmax_y.max(y);
            }
        }
    }
    let (mut min_x, mut min_y, mut max_x, mut max_y) = if cmax_x >= cmin_x && cmax_y >= cmin_y {
        (
            (cmin_x - 1).max(0),
            (cmin_y - 1).max(0),
            (cmax_x + 1).min(iw - 1),
            (cmax_y + 1).min(ih - 1),
        )
    } else if lmax_x >= lmin_x && lmax_y >= lmin_y {
        (lmin_x, lmin_y, lmax_x, lmax_y)
    } else {
        (0, 0, iw - 1, ih - 1)
    };

    let cw0 = (max_x - min_x + 1).max(1);
    let ch0 = (max_y - min_y + 1).max(1);
    let inset_c = (cw0.min(ch0) / 24).max(1);
    let sharp_corners = [
        at(min_x + inset_c, min_y + inset_c)[3] > 200,
        at(max_x - inset_c, min_y + inset_c)[3] > 200,
        at(min_x + inset_c, max_y - inset_c)[3] > 200,
        at(max_x - inset_c, max_y - inset_c)[3] > 200,
    ];
    // 严格要求四角均为实心不透明才判定为方卡，避免缺角/对话气泡类图标被误裁
    let is_sharp_rect = sharp_corners.iter().filter(|&&b| b).count() == 4;

    if is_sharp_rect && cw0 > 24 && ch0 > 24 {
        let is_white_ring = |d: i32| -> bool {
            let samples = [
                at(min_x + d, min_y + ch0 / 2),
                at(max_x - d, min_y + ch0 / 2),
                at(min_x + cw0 / 2, min_y + d),
                at(min_x + cw0 / 2, max_y - d),
            ];
            samples
                .iter()
                .all(|p| p[3] > 235 && p[0] > 240 && p[1] > 240 && p[2] > 240)
        };
        let inner = at(min_x + cw0 / 4, min_y + ch0 / 4);
        let inner_not_white = inner[0] < 230 || inner[1] < 230 || inner[2] < 230;
        if inner_not_white && is_white_ring(0) && is_white_ring(1) && !is_white_ring(4) {
            min_x += 2;
            min_y += 2;
            max_x -= 2;
            max_y -= 2;
        }
    }

    let cw_i = (max_x - min_x + 1).max(1);
    let ch_i = (max_y - min_y + 1).max(1);
    let cw = cw_i as f32;
    let ch = ch_i as f32;
    let edge_opaque = at(min_x + cw_i / 2, min_y + 2)[3] > 200 && at(min_x + 2, min_y + ch_i / 2)[3] > 200;

    // 同步统计全可见像素与高不透明主干核心像素（a >= 0.70）的亮度与色彩占比，
    // 既覆盖纯黑剪影，也识别“深色主体 + 半透明浅白外发光”的内嵌桌面版图标（如 ChatGPT.exe）
    let mut trans_px = 0usize;
    let mut vis_weight = 0.0f32;
    let mut bright_or_color_weight = 0.0f32;
    let mut color_weight = 0.0f32;
    let mut luma_sum = 0.0f32;
    let mut core_weight = 0.0f32;
    let mut core_bright_weight = 0.0f32;
    let mut core_luma_sum = 0.0f32;
    for y in min_y..=max_y {
        for x in min_x..=max_x {
            let p = premul[(y * iw + x) as usize];
            let a = p[3];
            if a <= 0.08 {
                trans_px += 1;
            } else if a >= 0.16 {
                let b = (p[0] / a).clamp(0.0, 1.0);
                let g = (p[1] / a).clamp(0.0, 1.0);
                let r = (p[2] / a).clamp(0.0, 1.0);
                let luma = 0.114 * b + 0.587 * g + 0.299 * r;
                let sat = b.max(g).max(r) - b.min(g).min(r);
                let is_bright_or_color = luma > 0.42 || sat > 0.26;
                vis_weight += a;
                luma_sum += luma * a;
                if is_bright_or_color {
                    bright_or_color_weight += a;
                }
                if sat > 0.25 {
                    color_weight += a;
                }
                if a >= 0.70 {
                    core_weight += a;
                    core_luma_sum += luma * a;
                    if is_bright_or_color {
                        core_bright_weight += a;
                    }
                }
            }
        }
    }
    let total_box = (cw_i * ch_i).max(1) as f32;
    let trans_ratio = trans_px as f32 / total_box;
    let avg_luma = if vis_weight > 0.0 { luma_sum / vis_weight } else { 1.0 };
    let bright_ratio = if vis_weight > 0.0 { bright_or_color_weight / vis_weight } else { 1.0 };
    let color_ratio = if vis_weight > 0.0 { color_weight / vis_weight } else { 1.0 };
    let core_frac = if vis_weight > 0.0 { core_weight / vis_weight } else { 0.0 };
    let core_avg_luma = if core_weight > 0.0 { core_luma_sum / core_weight } else { 1.0 };
    let core_bright_ratio = if core_weight > 0.0 { core_bright_weight / core_weight } else { 1.0 };

    // 实心正圆含 1px 抗锯齿缓冲框后透明角占比约 0.22~0.28，故纯暗色剪影采用 > 0.30 避开深色实心圆盘；
    // 若外围包裹半透明白色光晕（core_frac < 0.88，如 ChatGPT.exe），按核心不透明像素检测主干深浅。
    let base_dark = trans_ratio > 0.30 && avg_luma < 0.34 && bright_ratio < 0.18;
    let core_dark_with_halo = trans_ratio > 0.12
        && color_ratio < 0.16
        && core_frac >= 0.25
        && core_frac < 0.88
        && core_avg_luma < 0.34
        && core_bright_ratio < 0.18;
    // 非实心方卡且主体为极暗无彩色透明图标（无论是否带外发光）自动衬上浅银渐变圆角卡片
    let needs_light_card = !is_sharp_rect && (base_dark || core_dark_with_halo);

    let mut out = vec![0u8; (target * target * 4) as usize];
    if needs_light_card {
        let card_sz = (target as f32 * 0.86).round().max(16.0);
        let card_x0 = (target as f32 - card_sz) * 0.5;
        let card_y0 = (target as f32 - card_sz) * 0.5;
        let card_rcx = card_x0 + card_sz * 0.5;
        let card_rcy = card_y0 + card_sz * 0.5;
        // 采用与 macOS 原生图标一致的 22% 柔和圆角卡片
        let card_rad = (card_sz * 0.22).max(4.0);
        let card_hw = card_sz * 0.5 - card_rad;
        let card_hh = card_sz * 0.5 - card_rad;
        // 暗色主体最长边占卡片的 68%，减少四周留白并保留圆角处的间距。
        let inner_fit = card_sz * 0.68;
        let iscale = (inner_fit / cw).min(inner_fit / ch);
        let dw_i = (cw * iscale).round().clamp(1.0, target as f32) as i32;
        let dh_i = (ch * iscale).round().clamp(1.0, target as f32) as i32;
        let dx0_i = ((target as f32 - dw_i as f32) * 0.5).round() as i32;
        let dy0_i = ((target as f32 - dh_i as f32) * 0.5).round() as i32;
        let fg_px = resample_premul_f32(
            &premul,
            iw,
            ih,
            min_x,
            min_y,
            max_x,
            max_y,
            dw_i as u32,
            dh_i as u32,
            false,
        );
        for y in 0..target as i32 {
            let fy = y as f32 + 0.5;
            let grad_t = ((fy - card_y0) / card_sz).clamp(0.0, 1.0);
            // 浅银白渐变 (#FAFAFD -> #E6EBF3) 与轻微边缘高光，避免在深色 Dock 下沉没或过曝
            let base_r = (250.0 - 20.0 * grad_t) / 255.0;
            let base_g = (250.0 - 15.0 * grad_t) / 255.0;
            let base_b = (253.0 - 10.0 * grad_t) / 255.0;
            for x in 0..target as i32 {
                let fx = x as f32 + 0.5;
                let qx = (fx - card_rcx).abs() - card_hw;
                let qy = (fy - card_rcy).abs() - card_hh;
                let sd = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt() + qx.max(qy).min(0.0) - card_rad;
                let card_cov = (0.5 - sd).clamp(0.0, 1.0);
                if card_cov <= 0.0 {
                    continue;
                }
                let rim = if sd > -1.3 && sd < 0.2 {
                    1.0 - ((sd + 0.55).abs() / 0.85).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let mut r = base_r + (1.0 - base_r) * rim * 0.45;
                let mut g = base_g + (1.0 - base_g) * rim * 0.45;
                let mut b = base_b + (1.0 - base_b) * rim * 0.45;
                let lx = x - dx0_i;
                let ly = y - dy0_i;
                if lx >= 0 && lx < dw_i && ly >= 0 && ly < dh_i {
                    let fg = fg_px[(ly * dw_i + lx) as usize];
                    let inv_a = 1.0 - fg[3].clamp(0.0, 1.0);
                    // 标准预乘 Porter-Duff OVER：前景已预乘，直接叠加在卡片底色上
                    b = fg[0] + b * inv_a;
                    g = fg[1] + g * inv_a;
                    r = fg[2] + r * inv_a;
                }
                let oi = ((y as u32 * target + x as u32) * 4) as usize;
                let ai = (card_cov * 255.0).round().clamp(0.0, 255.0) as u8;
                out[oi] = (b * card_cov * 255.0).round().clamp(0.0, ai as f32) as u8;
                out[oi + 1] = (g * card_cov * 255.0).round().clamp(0.0, ai as f32) as u8;
                out[oi + 2] = (r * card_cov * 255.0).round().clamp(0.0, ai as f32) as u8;
                out[oi + 3] = ai;
            }
        }
        return (out, target, target);
    }

    let fill_ratio = if is_sharp_rect || edge_opaque { 0.86 } else { 0.90 };
    let fit = target as f32 * fill_ratio;
    let scale = (fit / cw).min(fit / ch);
    let dw_i = (cw * scale).round().clamp(1.0, target as f32) as i32;
    let dh_i = (ch * scale).round().clamp(1.0, target as f32) as i32;
    let dw = dw_i as f32;
    let dh = dh_i as f32;
    let dx0_i = ((target as f32 - dw) * 0.5).round() as i32;
    let dy0_i = ((target as f32 - dh) * 0.5).round() as i32;
    let dx0 = dx0_i as f32;
    let dy0 = dy0_i as f32;
    let fg_px = resample_premul_f32(
        &premul,
        iw,
        ih,
        min_x,
        min_y,
        max_x,
        max_y,
        dw_i as u32,
        dh_i as u32,
        is_sharp_rect,
    );
    // macOS 风格柔和圆润圆角（约 22% 边长），避免 Windows 尖角方卡显得生硬
    let rad = (dw.min(dh) * 0.22).max(4.0);
    let half_w = dw * 0.5 - rad;
    let half_h = dh * 0.5 - rad;
    let rcx = dx0 + dw * 0.5;
    let rcy = dy0 + dh * 0.5;

    for ly in 0..dh_i {
        let y = dy0_i + ly;
        if y < 0 || y >= target as i32 {
            continue;
        }
        let fy_out = y as f32 + 0.5;
        let row_src = ly as usize * dw_i as usize;
        for lx in 0..dw_i {
            let x = dx0_i + lx;
            if x < 0 || x >= target as i32 {
                continue;
            }
            let fx_out = x as f32 + 0.5;
            let [mut b, mut g, mut r, mut a] = fg_px[row_src + lx as usize];
            if is_sharp_rect {
                let qx = (fx_out - rcx).abs() - half_w;
                let qy = (fy_out - rcy).abs() - half_h;
                let sd = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt() + qx.max(qy).min(0.0) - rad;
                let cov = (0.5 - sd).clamp(0.0, 1.0);
                b *= cov;
                g *= cov;
                r *= cov;
                a *= cov;
            }
            let ai = (a * 255.0).round().clamp(0.0, 255.0) as u8;
            let oi = ((y as u32 * target + x as u32) * 4) as usize;
            // b/g/r 已处于预乘空间，直接写出不再二次乘以 alpha
            out[oi] = (b * 255.0).round().clamp(0.0, ai as f32) as u8;
            out[oi + 1] = (g * 255.0).round().clamp(0.0, ai as f32) as u8;
            out[oi + 2] = (r * 255.0).round().clamp(0.0, ai as f32) as u8;
            out[oi + 3] = ai;
        }
    }
    (out, target, target)
}

// ---------- 内存 LRU 缓存 ----------

static GENERATION: AtomicU64 = AtomicU64::new(1);

pub fn current_generation() -> u64 {
    GENERATION.load(Ordering::SeqCst)
}

pub fn bump_generation() {
    GENERATION.fetch_add(1, Ordering::SeqCst);
}

struct CacheInner {
    map: std::collections::HashMap<IconKey, (Arc<Vec<u8>>, u32, u32, u64)>,
    order: VecDeque<IconKey>,
    bytes: usize,
}

/// 带字节预算的 LRU 图标缓存（预算 8 MB）。
pub struct IconCache {
    inner: Mutex<CacheInner>,
    budget: usize,
}

impl Default for IconCache {
    fn default() -> Self {
        Self::new(ICON_BUDGET_BYTES)
    }
}

impl IconCache {
    pub fn new(budget: usize) -> Self {
        Self {
            inner: Mutex::new(CacheInner {
                map: std::collections::HashMap::new(),
                order: VecDeque::new(),
                bytes: 0,
            }),
            budget,
        }
    }

    pub fn insert(&self, key: &str, size: u32, px: Arc<Vec<u8>>, w: u32, h: u32, generation: u64) {
        let k: IconKey = (key.to_string(), IconWorker::bucket_size(size));
        let cost = px.len() + 64;
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(old) = inner.map.remove(&k) {
            inner.bytes = inner.bytes.saturating_sub(old.0.len() + 64);
            inner.order.retain(|x| x != &k);
        }
        inner.bytes += cost;
        inner.map.insert(k.clone(), (px, w, h, generation));
        inner.order.push_back(k);
        while inner.bytes > self.budget {
            match inner.order.pop_front() {
                Some(evict) => {
                    if let Some(old) = inner.map.remove(&evict) {
                        inner.bytes = inner.bytes.saturating_sub(old.0.len() + 64);
                    }
                }
                None => break,
            }
        }
    }

    pub fn get(&self, key: &str, size: u32) -> Option<Arc<Vec<u8>>> {
        let k: IconKey = (key.to_string(), IconWorker::bucket_size(size));
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let v = inner.map.get(&k)?.clone();
        // 刷新 LRU
        inner.order.retain(|x| x != &k);
        inner.order.push_back(k);
        Some(v.0)
    }

    pub fn pixels(&self, key: &str, size: u32) -> Option<IconPixels> {
        let k: IconKey = (key.to_string(), IconWorker::bucket_size(size));
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let v = inner.map.get(&k)?;
        Some(IconPixels {
            w: v.1,
            h: v.2,
            px: v.0.clone(),
        })
    }

    pub fn bytes(&self) -> usize {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).bytes
    }

    /// 降载：淘汰旧代次条目直至达到目标字节。
    pub fn trim_to(&self, target: usize, keep_generation: u64) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        while inner.bytes > target {
            let Some(evict) = inner.order.pop_front() else { break };
            let is_old = inner.map.get(&evict).map(|v| v.3 != keep_generation).unwrap_or(true);
            if is_old {
                if let Some(old) = inner.map.remove(&evict) {
                    inner.bytes = inner.bytes.saturating_sub(old.0.len() + 64);
                }
            } else {
                inner.order.push_back(evict);
                // 所有条目均为当前代次：强制淘汰队首
                if let Some(evict) = inner.order.pop_front() {
                    if let Some(old) = inner.map.remove(&evict) {
                        inner.bytes = inner.bytes.saturating_sub(old.0.len() + 64);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 将系统 PE 改用 .dat 后缀，验证应用资源图标和普通文件图标使用不同缓存。
    #[test]
    fn running_image_extracts_embedded_icon_from_dat() {
        let dir = tempfile::tempdir().unwrap();
        let explorer = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("explorer.exe");
        let image = dir.path().join("portable.dat");
        std::fs::copy(explorer, &image).unwrap();

        let path = image.to_str().unwrap();
        let key = running_image_key(path);
        let cache_path = IconWorker::cache_path(dir.path(), &key, DOCK_ICON_SRC_SIZE);
        assert_ne!(
            cache_path,
            IconWorker::cache_path(dir.path(), path, DOCK_ICON_SRC_SIZE)
        );
        // 模拟缓存写坏后再次请求，工作进程应覆盖旧文件并恢复真实图标。
        std::fs::write(&cache_path, ICON_CACHE_MAGIC).unwrap();
        let request = dir.path().join("request");
        std::fs::write(&request, format!("{key}\t{DOCK_ICON_SRC_SIZE}\t{}\n", cache_path.display())).unwrap();
        worker_extract_from_file(&request);
        let (px, w, h) = read_cache_file(&cache_path).expect("应修复损坏缓存并提取 .dat 中的应用图标");
        assert_eq!((w, h), (DOCK_ICON_SRC_SIZE, DOCK_ICON_SRC_SIZE));
        assert!(px.chunks_exact(4).any(|p| p[3] > 200 && p[2].abs_diff(p[0]) > 60));
    }

    #[test]
    fn lru_respects_budget() {
        let cache = IconCache::new(4096);
        let data = Arc::new(vec![1u8; 2048]);
        for i in 0..10 {
            cache.insert(&format!("k{i}"), 64, data.clone(), 64, 64, 1);
        }
        assert!(cache.bytes() <= 4096);
        assert!(cache.pixels("k9", 64).is_some());
        assert!(cache.pixels("k0", 64).is_none());
        cache.trim_to(0, 1);
        assert_eq!(cache.bytes(), 0);
    }

    #[test]
    fn normalize_keeps_alpha_premultiplied() {
        let sz = 32u32;
        let mut px = vec![0u8; (sz * sz * 4) as usize];
        for y in 0..sz {
            for x in 0..sz {
                let i = ((y * sz + x) * 4) as usize;
                px[i + 2] = 200;
                px[i + 3] = 255;
            }
        }
        let (out, w, h) = normalize_and_premultiply(px, sz, sz, 48);
        assert_eq!((w, h), (48, 48));
        for p in out.chunks_exact(4) {
            assert!(p[2] <= p[3]);
        }
    }

    #[test]
    fn dark_monochrome_transparent_icon_gets_light_card_backdrop() {
        // 模拟 ChatGPT / Seer 类纯黑线稿透明图标（中心画黑色环形，其余全透明）
        let sz = DOCK_ICON_SRC_SIZE;
        let src_center = (sz as f32 - 1.0) * 0.5;
        let mut px = vec![0u8; (sz * sz * 4) as usize];
        for y in 0..sz {
            for x in 0..sz {
                let dx = x as f32 - src_center;
                let dy = y as f32 - src_center;
                let dist = (dx * dx + dy * dy).sqrt();
                if (24.0..=40.0).contains(&dist) {
                    let i = ((y * sz + x) * 4) as usize;
                    px[i] = 20;
                    px[i + 1] = 20;
                    px[i + 2] = 20;
                    px[i + 3] = 255;
                }
            }
        }
        let (out, w, h) = normalize_and_premultiply(px, sz, sz, sz);
        assert_eq!((w, h), (sz, sz));
        // 卡片中心透明镂空处应已被衬上柔和浅乳白底色，在深色 Dock 上清晰可见
        let middle_row = (h / 2 * w * 4) as usize;
        let center = middle_row + (w / 2 * 4) as usize;
        assert!(out[center + 3] > 240);
        assert!(out[center + 2] > 220 && out[center + 1] > 220 && out[center] > 220);
        // 从中心行实测主体和卡片的像素宽度，容许重采样保留的抗锯齿边缘。
        let row = &out[middle_row..middle_row + (w * 4) as usize];
        let card_width = row.chunks_exact(4).filter(|p| p[3] >= 128).count();
        let mut dark_x = row.chunks_exact(4)
            .enumerate()
            .filter_map(|(x, p)| (p[3] >= 240 && p[0] < 128).then_some(x));
        let first = dark_x.next().expect("卡片上应有暗色主体");
        let last = dark_x.next_back().expect("暗色主体应跨越多个像素");
        let ratio = (last - first + 1) as f32 / card_width as f32;
        assert!((0.65..=0.70).contains(&ratio), "实测主体比例为 {ratio:.2}");
    }

    #[test]
    fn tiny_and_stock_icons_never_panic() {
        let (out, w, h) = normalize_and_premultiply(vec![10, 20, 30, 255], 1, 1, 32);
        assert_eq!((w, h), (32, 32));
        assert_eq!(out.len(), 32 * 32 * 4);

        // 验证系统内置回收站图标（DDB HICON）可正常高清提取且不崩溃
        let stock = extract_stock_icon_hd(
            windows::Win32::UI::Shell::SHSTOCKICONID(windows::Win32::UI::Shell::SIID_RECYCLER.0),
            DOCK_ICON_SRC_SIZE,
        )
        .expect("应成功提取回收站高清图标");
        assert_eq!((stock.w, stock.h), (DOCK_ICON_SRC_SIZE, DOCK_ICON_SRC_SIZE));
        assert!(stock.px.chunks_exact(4).any(|p| p[3] > 200));
    }

    #[test]
    fn key_out_icon_background_uses_perimeter_median_and_preserves_dark_foreground() {
        // 模拟深色 Win11 托盘背景 (32, 32, 36)，首行带有一条灰白顶部边线噪点，中心为彩色+纯黑前景图标
        let (w, h) = (18, 18);
        let mut raw = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let i = ((y * w + x) * 4) as usize;
                if y == 0 {
                    // 顶部边线离群像素不应干扰背景色键
                    raw[i..i + 4].copy_from_slice(&[220, 220, 220, 255]);
                } else {
                    raw[i..i + 4].copy_from_slice(&[36, 32, 32, 255]);
                }
            }
        }
        // 中心绘制纯黑机身与彩色围巾像素，以及外圈抗锯齿过渡像素
        for y in 4..14 {
            for x in 4..14 {
                let i = ((y * w + x) * 4) as usize;
                if y >= 9 && y <= 11 {
                    raw[i..i + 4].copy_from_slice(&[40, 40, 220, 255]); // 红色
                } else {
                    raw[i..i + 4].copy_from_slice(&[4, 4, 4, 255]); // 纯黑机身
                }
            }
        }
        // 右侧抗锯齿过渡像素（略偏离背景但未完全不透明）
        let edge = ((8 * w + 14) * 4) as usize;
        raw[edge..edge + 4].copy_from_slice(&[24, 22, 22, 255]);

        let keyed = key_out_icon_background(raw, w, h).expect("应成功抠出托盘图标背景");
        let px = keyed.px.as_slice();
        // 背景底角应全透明
        assert_eq!(px[((17 * w + 17) * 4 + 3) as usize], 0);
        // 纯黑与红色图标主体保持完全不透明
        assert_eq!(px[((6 * w + 8) * 4 + 3) as usize], 255);
        assert_eq!(px[((10 * w + 8) * 4 + 3) as usize], 255);
        // 所有像素严格满足预乘 Alpha 不变量
        for p in px.chunks_exact(4) {
            assert!(p[0] <= p[3] && p[1] <= p[3] && p[2] <= p[3]);
        }
    }

    #[test]
    fn dark_core_with_translucent_white_halo_gets_light_card_backdrop() {
        // 模拟桌面版 ChatGPT.exe 内嵌图标：暗灰石板主体线稿 + 半透明白色外发光（a=95）
        let sz = 128u32;
        let mut px = vec![0u8; (sz * sz * 4) as usize];
        for y in 0..sz {
            for x in 0..sz {
                let dx = x as f32 - 63.5;
                let dy = y as f32 - 63.5;
                let dist = (dx * dx + dy * dy).sqrt();
                let i = ((y * sz + x) * 4) as usize;
                if (22.0..=36.0).contains(&dist) {
                    // 高不透明暗色主体
                    px[i..i + 4].copy_from_slice(&[34, 28, 25, 255]);
                } else if (16.0..22.0).contains(&dist) || (36.0..=42.0).contains(&dist) {
                    // 围绕主体的半透明浅白外发光（非预乘 straight BGRA）
                    px[i..i + 4].copy_from_slice(&[255, 250, 248, 95]);
                }
            }
        }
        let (out, w, h) = normalize_and_premultiply(px, sz, sz, DOCK_ICON_SRC_SIZE);
        assert_eq!((w, h), (DOCK_ICON_SRC_SIZE, DOCK_ICON_SRC_SIZE));
        // 卡片中心透明镂空处应自动衬上柔和浅银白底色
        let center = ((64 * w + 64) * 4) as usize;
        assert!(out[center + 3] > 240);
        assert!(out[center] > 220 && out[center + 1] > 220 && out[center + 2] > 220);
        // 画布最外角应保持透明，说明卡片自带圆角与外留白
        assert_eq!(out[3], 0);
        for p in out.chunks_exact(4) {
            assert!(p[0] <= p[3] && p[1] <= p[3] && p[2] <= p[3]);
        }
    }

    #[test]
    fn bright_and_colorful_transparent_icons_keep_transparent_background() {
        let sz = 64u32;
        // 1) 纯白线稿透明图标不应再叠加白色卡片
        let mut white_glyph = vec![0u8; (sz * sz * 4) as usize];
        // 2) 高饱和彩色透明图标不应叠加白色卡片
        let mut color_glyph = vec![0u8; (sz * sz * 4) as usize];
        for y in 0..sz {
            for x in 0..sz {
                let dx = x as f32 - 31.5;
                let dy = y as f32 - 31.5;
                let dist = (dx * dx + dy * dy).sqrt();
                if (14.0..=22.0).contains(&dist) {
                    let i = ((y * sz + x) * 4) as usize;
                    white_glyph[i..i + 4].copy_from_slice(&[248, 246, 245, 255]);
                    color_glyph[i..i + 4].copy_from_slice(&[240, 140, 30, 255]);
                }
            }
        }
        let (w_out, _, _) = normalize_and_premultiply(white_glyph, sz, sz, 64);
        let (c_out, _, _) = normalize_and_premultiply(color_glyph, sz, sz, 64);
        let center = ((32 * 64 + 32) * 4 + 3) as usize;
        assert_eq!(w_out[center], 0);
        assert_eq!(c_out[center], 0);
    }

    #[test]
    fn three_corner_icon_is_not_clipped_as_sharp_rect() {
        // 右下角斜切缺角图标（只有 3 个尖角为实心）不应被当作 4 角方卡裁剪圆角
        let sz = 64u32;
        let mut px = vec![0u8; (sz * sz * 4) as usize];
        for y in 0..sz {
            for x in 0..sz {
                if x + y < 96 {
                    let i = ((y * sz + x) * 4) as usize;
                    px[i..i + 4].copy_from_slice(&[40, 130, 240, 255]);
                }
            }
        }
        let (out, w, h) = normalize_and_premultiply(px, sz, sz, 64);
        assert_eq!((w, h), (64, 64));
        // edge_opaque=true 时 fill_ratio=0.86，dx0=5, dw=55；若误判为 4 角方卡则会按 ~12px 圆角半径把 (6, 6) 切空
        let tl = ((6 * w + 6) * 4 + 3) as usize;
        assert!(out[tl] > 200, "三尖角图标左上角不应被圆角 SDF 误切: alpha={}", out[tl]);
    }

    #[test]
    fn circular_edge_touching_icon_has_no_cardinal_protrusions() {
        // 贴满四边的正圆图标在重采样时四方向（上下左右）与对角线方向半径应保持一致
        let sz = 128u32;
        let mut px = vec![0u8; (sz * sz * 4) as usize];
        let c = 63.5f32;
        let r_in = 63.0f32;
        for y in 0..sz {
            for x in 0..sz {
                let dist = ((x as f32 - c).powi(2) + (y as f32 - c).powi(2)).sqrt();
                if dist <= r_in {
                    let cov = ((r_in - dist).clamp(0.0, 1.0) * 255.0).round() as u8;
                    let i = ((y * sz + x) * 4) as usize;
                    px[i..i + 4].copy_from_slice(&[235, 130, 30, cov.max(255)]);
                }
            }
        }
        let (out, w, h) = normalize_and_premultiply(px, sz, sz, DOCK_ICON_SRC_SIZE);
        assert_eq!((w, h), (DOCK_ICON_SRC_SIZE, DOCK_ICON_SRC_SIZE));
        let oc = (w as f32 - 1.0) * 0.5;
        let max_rad_along = |dx: f32, dy: f32| -> f32 {
            let mut best = 0.0f32;
            for step in 0..(w * 2) {
                let t = step as f32 * 0.5;
                let x = (oc + dx * t).round() as i32;
                let y = (oc + dy * t).round() as i32;
                if x >= 0 && x < w as i32 && y >= 0 && y < h as i32 {
                    let a = out[((y as u32 * w + x as u32) * 4 + 3) as usize];
                    if a > 64 {
                        best = best.max(t);
                    }
                }
            }
            best
        };
        let d45 = std::f32::consts::FRAC_1_SQRT_2;
        let cardinal = [
            max_rad_along(1.0, 0.0),
            max_rad_along(-1.0, 0.0),
            max_rad_along(0.0, 1.0),
            max_rad_along(0.0, -1.0),
        ];
        let diagonal = [
            max_rad_along(d45, d45),
            max_rad_along(-d45, d45),
            max_rad_along(d45, -d45),
            max_rad_along(-d45, -d45),
        ];
        let avg_diag = diagonal.iter().sum::<f32>() / 4.0;
        for r in cardinal {
            assert!((r - avg_diag).abs() <= 2.0, "正方向半径 {r} 与对角方向均值 {avg_diag} 偏差过大");
        }
        for p in out.chunks_exact(4) {
            assert!(p[0] <= p[3] && p[1] <= p[3] && p[2] <= p[3]);
        }
    }

    #[test]
    fn packaged_windowsapps_manifest_resolves_to_appsfolder_aumid() {
        assert_eq!(
            resolve_packaged_app_icon_key("uwp:OpenAI.Codex_2p2nqsd0c76g0!App").as_deref(),
            Some("shell:AppsFolder\\OpenAI.Codex_2p2nqsd0c76g0!App")
        );

        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<Package>
  <Applications>
    <Application Id="HelperHidden" Executable="app/ChatGPT.exe">
      <uap:VisualElements DisplayName="Helper" AppListEntry="none" />
    </Application>
    <Application Id="App" Executable="./app/ChatGPT.exe" EntryPoint="Windows.FullTrustApplication">
      <uap:VisualElements DisplayName="ChatGPT" Square44x44Logo="assets\Logo.png" />
    </application>
  </Applications>
</Package>"#;
        assert_eq!(find_manifest_app_id(xml, r"app\ChatGPT.exe").as_deref(), Some("App"));

        let dir = tempfile::tempdir().unwrap();
        let pkg_dir = dir
            .path()
            .join("WindowsApps")
            .join("Demo.Pkg_1.0.0.0_x64__abc123def4560");
        std::fs::create_dir_all(pkg_dir.join("app")).unwrap();
        std::fs::write(
            pkg_dir.join("AppxManifest.xml"),
            r#"<Package><Applications><Application Id="Main" Executable="app\Demo.exe"><uap:VisualElements DisplayName="Demo"/></Application></Applications></Package>"#,
        )
        .unwrap();
        let exe_path = pkg_dir.join("app").join("Demo.exe");
        assert_eq!(
            resolve_packaged_app_icon_key(exe_path.to_str().unwrap()).as_deref(),
            Some("shell:AppsFolder\\Demo.Pkg_abc123def4560!Main")
        );
    }

    #[test]
    fn cleanup_legacy_cache_removes_only_legacy_prefixes() {
        let dir = tempfile::tempdir().unwrap();
        let legacy2 = dir.path().join("wdf2_1111_128.icache");
        let legacy3 = dir.path().join("wdf3_2222_128.icache");
        let legacy4 = dir.path().join("wdf4_3333_128.icache");
        let current = IconWorker::cache_path(dir.path(), "current", DOCK_ICON_SRC_SIZE);
        let other = dir.path().join("keep.txt");
        std::fs::write(&legacy2, b"old2").unwrap();
        std::fs::write(&legacy3, b"old3").unwrap();
        std::fs::write(&legacy4, b"old4").unwrap();
        std::fs::write(&current, b"current").unwrap();
        std::fs::write(&other, b"keep").unwrap();

        cleanup_legacy_cache(dir.path());
        assert!(!legacy2.exists());
        assert!(!legacy3.exists());
        assert!(!legacy4.exists());
        assert!(current.exists());
        assert!(other.exists());
    }

    #[test]
    fn dark_solid_disc_with_small_emblem_is_not_wrapped_in_card() {
        // 实心黑色圆盘内嵌少量白色徽标（四角透明约 21.5%，无半透明外发光）不应被缩小包进白卡
        let sz = 64u32;
        let mut px = vec![0u8; (sz * sz * 4) as usize];
        let c = 31.5f32;
        for y in 0..sz {
            for x in 0..sz {
                let dx = x as f32 - c;
                let dy = y as f32 - c;
                let dist = (dx * dx + dy * dy).sqrt();
                if dist <= 29.0 {
                    let i = ((y * sz + x) * 4) as usize;
                    if dist <= 8.0 {
                        px[i..i + 4].copy_from_slice(&[245, 245, 245, 255]);
                    } else {
                        px[i..i + 4].copy_from_slice(&[18, 18, 22, 255]);
                    }
                }
            }
        }
        let (out, w, h) = normalize_and_premultiply(px, sz, sz, 64);
        assert_eq!((w, h), (64, 64));
        // 最外角仍保持透明，且靠圆盘边缘（如 (32, 6)）保持原有深色盘面而不是白卡底色
        assert_eq!(out[3], 0);
        let rim_pt = ((6 * w + 32) * 4) as usize;
        assert!(out[rim_pt + 3] > 200 && out[rim_pt] < 60 && out[rim_pt + 2] < 60);
    }

    #[test]
    fn packaged_uwp_chatgpt_extract_when_installed() {
        let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
        let Some((px, w, h)) = extract("uwp:OpenAI.Codex_2p2nqsd0c76g0!App", DOCK_ICON_SRC_SIZE) else {
            return;
        };
        assert_eq!((w, h), (DOCK_ICON_SRC_SIZE, DOCK_ICON_SRC_SIZE));
        let center = ((64 * w + 64) * 4) as usize;
        assert!(px[center + 3] > 240, "中心应铺设不透明浅银白圆角卡片");
        assert!(px[center] > 220 && px[center + 1] > 220 && px[center + 2] > 220);
        assert_eq!(px[3], 0, "画布外角应保持透明");
        for p in px.chunks_exact(4) {
            assert!(p[0] <= p[3] && p[1] <= p[3] && p[2] <= p[3]);
        }
    }

    #[test]
    #[ignore = "需要在当前 Windows 桌面打开系统设置窗口"]
    fn running_system_settings_uses_the_registered_app_asset() {
        // 从真实窗口开始，检查 Dock 运行条目是否将 Windows 的包标识交给图标提取器。
        let _com = crate::win32::ComGuard::enter();
        crate::monitor::refresh();
        let apps = crate::monitor::running_apps();
        let app = apps.iter().find(|app| app.windows.iter().any(|window| {
            window.aumid.as_deref().is_some_and(|id| id.contains("immersivecontrolpanel"))
        })).expect("请先打开 Windows 设置，确保可从该会话读取应用身份");
        let entries = crate::dock::items::build_entries(&crate::config::DockItems::default(), &apps, true);
        let entry = entries.apps.iter().find(|entry| entry.running_exe.as_deref() == Some(app.key.as_str()))
            .expect("已识别的窗口应出现在 Dock 的运行条目中");
        let (aumid, path) = entry.icon_key.strip_prefix(PACKAGED_IMAGE_PREFIX)
            .and_then(|key| key.split_once('|')).expect("Dock 应优先请求包应用图标");
        assert!(!path.is_empty(), "同一个键应保留原映像路径供回退");
        let expected = extract(&format!("uwp:{aumid}"), DOCK_ICON_SRC_SIZE).expect("Windows 应返回已注册的图标");
        let actual = extract(&entry.icon_key, DOCK_ICON_SRC_SIZE).expect("运行条目的图标应可提取");
        assert!(actual == expected, "运行条目应显示同一份 Windows 应用图标");
    }

    #[test]
    fn key_out_preserves_enclosed_white_on_light_background() {
        // 1. 浅色任务栏背景 (244, 244, 246) 下的微信：绿色主体 + 50% 边缘抗锯齿 + 内部纯白气泡
        let (w, h) = (22i32, 22i32);
        let bg = [246u8, 244, 244, 255]; // BGRA
        let green = [96u8, 214, 10, 255];
        let mut wechat = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                if (3..=18).contains(&x) && (3..=18).contains(&y) {
                    if x == 3 || x == 18 || y == 3 || y == 18 {
                        // 50% 与浅色背景混合的抗锯齿绿边
                        wechat.extend_from_slice(&[
                            ((bg[0] as u16 + green[0] as u16) / 2) as u8,
                            ((bg[1] as u16 + green[1] as u16) / 2) as u8,
                            ((bg[2] as u16 + green[2] as u16) / 2) as u8,
                            255,
                        ]);
                    } else if (8..=13).contains(&x) && (8..=13).contains(&y) {
                        // 内部纯白聊天气泡
                        wechat.extend_from_slice(&[255, 255, 255, 255]);
                    } else {
                        wechat.extend_from_slice(&green);
                    }
                } else {
                    wechat.extend_from_slice(&bg);
                }
            }
        }
        let keyed_wc = key_out_icon_background(wechat, w, h).expect("应成功抠出浅色背景微信");
        let wpx = keyed_wc.px.as_slice();
        assert_eq!(wpx[3], 0, "外围浅色背景应完全透明");
        let bubble = ((10 * w + 10) * 4) as usize;
        assert_eq!(wpx[bubble + 3], 255, "微信内部白色气泡不得被浅色色键抠穿");
        assert!(wpx[bubble] > 245 && wpx[bubble + 1] > 245 && wpx[bubble + 2] > 245);
        // 50% 边缘像素应反混合为纯绿半透明（无明显发白杂边）
        let edge = ((3 * w + 10) * 4) as usize;
        assert!(wpx[edge + 3] > 90 && wpx[edge + 3] < 180);
        assert!(wpx[edge + 2] < 20, "边缘红色分量应已剥离浅白背景: {:?}", &wpx[edge..edge + 4]);
        for p in wpx.chunks_exact(4) {
            assert!(p[0] <= p[3] && p[1] <= p[3] && p[2] <= p[3]);
        }

        // 2. 浅色背景下的 QQ：纯黑轮廓 + 红围巾 + 内部纯白肚皮
        let mut qq = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                if (4..=17).contains(&x) && (3..=18).contains(&y) {
                    if (6..=15).contains(&x) && y == 10 {
                        qq.extend_from_slice(&[35, 35, 230, 255]); // 红围巾
                    } else if (7..=14).contains(&x) && (11..=16).contains(&y) {
                        qq.extend_from_slice(&[255, 255, 255, 255]); // 纯白肚皮
                    } else {
                        qq.extend_from_slice(&[12, 12, 14, 255]); // 纯黑机身轮廓
                    }
                } else {
                    qq.extend_from_slice(&bg);
                }
            }
        }
        let keyed_qq = key_out_icon_background(qq, w, h).expect("应成功抠出浅色背景 QQ");
        let qpx = keyed_qq.px.as_slice();
        assert_eq!(qpx[3], 0);
        let belly = ((13 * w + 10) * 4) as usize;
        assert_eq!(qpx[belly + 3], 255, "QQ 白肚皮应保持完全不透明");
        assert!(qpx[belly] > 245 && qpx[belly + 1] > 245 && qpx[belly + 2] > 245);
        for p in qpx.chunks_exact(4) {
            assert!(p[0] <= p[3] && p[1] <= p[3] && p[2] <= p[3]);
        }
    }

    #[test]
    fn key_out_clears_monochrome_hollow_interior_and_unmixes_edges() {
        // 分别测试浅色背景 (242,242,242) 与深紫蓝亚克力背景 (52,49,136) 下的 Seer 黑框+黑点（含 50% 混合边）
        let (w, h) = (22i32, 22i32);
        let line = [12u8, 12, 14, 255]; // 纯黑线稿 (BGRA)
        for bg in [[242u8, 242, 242, 255], [136u8, 49, 52, 255]] {
            let mut raw = Vec::with_capacity((w * h * 4) as usize);
            for y in 0..h {
                for x in 0..w {
                    let on_outer_ring = ((x == 4 || x == 17) && (4..=17).contains(&y))
                        || ((y == 4 || y == 17) && (4..=17).contains(&x));
                    let on_aa_halo = ((x == 3 || x == 18 || x == 5 || x == 16) && (4..=17).contains(&y))
                        || ((y == 3 || y == 18 || y == 5 || y == 16) && (4..=17).contains(&x));
                    let in_dot = (10..=11).contains(&x) && (10..=11).contains(&y);
                    if on_outer_ring || in_dot {
                        raw.extend_from_slice(&line);
                    } else if on_aa_halo {
                        raw.extend_from_slice(&[
                            ((bg[0] as u16 + line[0] as u16) / 2) as u8,
                            ((bg[1] as u16 + line[1] as u16) / 2) as u8,
                            ((bg[2] as u16 + line[2] as u16) / 2) as u8,
                            255,
                        ]);
                    } else {
                        raw.extend_from_slice(&bg);
                    }
                }
            }
            let keyed = key_out_icon_background(raw, w, h).expect("应成功抠出 Seer 线稿及空洞");
            let px = keyed.px.as_slice();
            // 外围与框内空洞均应清零
            assert_eq!(px[3], 0, "外围背景应清零");
            assert_eq!(px[((7 * w + 7) * 4 + 3) as usize], 0, "Seer 封闭框内透明空洞应清零");
            // 黑线主体保持不透明
            let stroke = ((4 * w + 10) * 4) as usize;
            assert_eq!(px[stroke + 3], 255);
            assert!(px[stroke] < 30 && px[stroke + 1] < 30 && px[stroke + 2] < 30);
            // 抗锯齿边还原为干净半透明暗像素（无高饱和蓝紫或灰白杂边）
            let halo = ((3 * w + 10) * 4) as usize;
            assert!(px[halo + 3] > 60 && px[halo + 3] < 200);
            let af = px[halo + 3] as f32;
            assert!(
                px[halo] as f32 / af < 0.25 && px[halo + 1] as f32 / af < 0.25 && px[halo + 2] as f32 / af < 0.25,
                "抗锯齿边缘应还原为纯暗前景: {:?}",
                &px[halo..halo + 4]
            );
            assert!(
                crate::ui::is_dark_monochrome_icon(&keyed),
                "反混合后的 Seer 图标应被识别为深色单色线稿"
            );
        }
    }

    #[test]
    fn key_out_preserves_white_card_on_light_gray_background() {
        // 浅灰任务栏 (240, 240, 242) 下的白底圆角卡片图标（如喜鹊 / 百度网盘）
        let (w, h) = (22i32, 22i32);
        let bg = [242u8, 240, 240, 255];
        let mut raw = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                if (3..=18).contains(&x) && (3..=18).contains(&y) {
                    if x == 3 || x == 18 || y == 3 || y == 18 {
                        // 与背景有微弱分隔轮廓线的白卡边框
                        raw.extend_from_slice(&[205, 205, 210, 255]);
                    } else if (8..=13).contains(&x) && (8..=13).contains(&y) {
                        // 卡片内深色图案
                        raw.extend_from_slice(&[25, 25, 28, 255]);
                    } else {
                        // 卡片纯白底面
                        raw.extend_from_slice(&[255, 255, 255, 255]);
                    }
                } else {
                    raw.extend_from_slice(&bg);
                }
            }
        }
        let keyed = key_out_icon_background(raw, w, h).expect("应成功抠出白卡外围背景");
        let px = keyed.px.as_slice();
        assert_eq!(px[3], 0, "外部浅灰背景应透明");
        let card_white = ((5 * w + 5) * 4) as usize;
        assert_eq!(px[card_white + 3], 255, "白卡内部纯白区域应保持不透明");
        assert!(px[card_white] > 245 && px[card_white + 1] > 245 && px[card_white + 2] > 245);
    }

    #[test]
    fn defringe_removes_white_matte_halo_on_irregular_colorful_icon() {
        // 构造带透明留白与 1~2px 不透明白底混色毛边的异形彩色图标（深青主体 #5e7c6f + 暖黄头部 #c3ae6d）
        let (w, h) = (26u32, 26u32);
        let teal = [0x6f, 0x7c, 0x5e, 255]; // BGRA
        let gold = [0x6d, 0xae, 0xc3, 255];
        let mix_white = |c: [u8; 4], beta: f32| -> [u8; 4] {
            [
                (c[0] as f32 * (1.0 - beta) + 255.0 * beta).round() as u8,
                (c[1] as f32 * (1.0 - beta) + 255.0 * beta).round() as u8,
                (c[2] as f32 * (1.0 - beta) + 255.0 * beta).round() as u8,
                255,
            ]
        };
        let mut px = vec![0u8; (w * h * 4) as usize];
        for y in 4..=21 {
            for x in 5..=20 {
                let i = ((y * w + x) * 4) as usize;
                let base = if y <= 10 { gold } else { teal };
                let on_r1 = x == 5 || x == 20 || y == 4 || y == 21;
                let on_r2 = !on_r1 && (x == 6 || x == 19 || y == 5 || y == 20);
                let col = if on_r1 {
                    mix_white(base, 0.55)
                } else if on_r2 {
                    mix_white(base, 0.30)
                } else {
                    base
                };
                px[i..i + 4].copy_from_slice(&col);
            }
        }
        let cleaned = defringe_white_matte_edges(IconPixels { w, h, px: Arc::new(px) });
        let out = cleaned.px.as_slice();
        // 1. 第 1 圈毛边像素应剥离白底并降至半透明过渡区间（约 80..175）
        let r1_teal = ((15 * w + 5) * 4) as usize;
        assert!((80..=175).contains(&out[r1_teal + 3]), "青色外沿第 1 圈应降为半透明: {:?}", &out[r1_teal..r1_teal + 4]);
        let r1_gold = ((4 * w + 12) * 4) as usize;
        assert!((80..=175).contains(&out[r1_gold + 3]), "暖黄外沿第 1 圈应降为半透明: {:?}", &out[r1_gold..r1_gold + 4]);
        // 2. 第 2 圈白边也应得到收敛，同时内部深层主体保持原色不透明
        let r2_teal = ((15 * w + 6) * 4) as usize;
        assert!(out[r2_teal + 3] < 230, "第 2 圈混白过渡应温和收敛: {:?}", &out[r2_teal..r2_teal + 4]);
        let inner_teal = ((15 * w + 12) * 4) as usize;
        assert_eq!(&out[inner_teal..inner_teal + 4], &teal);
        let inner_gold = ((7 * w + 12) * 4) as usize;
        assert_eq!(&out[inner_gold..inner_gold + 4], &gold);
        // 3. 严格满足预乘 Alpha 不变量
        for p in out.chunks_exact(4) {
            assert!(p[0] <= p[3] && p[1] <= p[3] && p[2] <= p[3]);
        }
    }

    #[test]
    fn defringe_preserves_white_cards_clean_colorful_icons_and_local_highlights() {
        let (w, h) = (24u32, 24u32);
        // 1. 白底圆角方卡（如喜鹊 / 百度网盘）必须逐字节原样保留
        let mut white_card = vec![0u8; (w * h * 4) as usize];
        for y in 4..20 {
            for x in 4..20 {
                let i = ((y * w + x) * 4) as usize;
                if (9..15).contains(&x) && (9..15).contains(&y) {
                    white_card[i..i + 4].copy_from_slice(&[20, 20, 22, 255]);
                } else {
                    white_card[i..i + 4].copy_from_slice(&[250, 250, 252, 255]);
                }
            }
        }
        let res_card = defringe_white_matte_edges(IconPixels { w, h, px: Arc::new(white_card.clone()) });
        assert_eq!(res_card.px.as_slice(), white_card.as_slice());

        // 2. 干净无白边的纯绿方块 & 纯白单色线稿必须逐字节原样保留
        let mut green_clean = vec![0u8; (w * h * 4) as usize];
        let mut white_mono = vec![0u8; (w * h * 4) as usize];
        for y in 4..20 {
            for x in 4..20 {
                let i = ((y * w + x) * 4) as usize;
                green_clean[i..i + 4].copy_from_slice(&[90, 210, 12, 255]);
                if x == 4 || x == 19 || y == 4 || y == 19 {
                    white_mono[i..i + 4].copy_from_slice(&[248, 248, 250, 255]);
                }
            }
        }
        let res_green = defringe_white_matte_edges(IconPixels { w, h, px: Arc::new(green_clean.clone()) });
        assert_eq!(res_green.px.as_slice(), green_clean.as_slice());
        let res_mono = defringe_white_matte_edges(IconPixels { w, h, px: Arc::new(white_mono.clone()) });
        assert_eq!(res_mono.px.as_slice(), white_mono.as_slice());

        // 3. 仅左上角 4px 含局部白色高光的彩色图标（占比远低于 24%）必须原样保留
        let mut local_hl = vec![0u8; (w * h * 4) as usize];
        for y in 4..20 {
            for x in 4..20 {
                let i = ((y * w + x) * 4) as usize;
                if x < 7 && y == 4 {
                    local_hl[i..i + 4].copy_from_slice(&[225, 235, 220, 255]);
                } else {
                    local_hl[i..i + 4].copy_from_slice(&[50, 120, 40, 255]);
                }
            }
        }
        let res_hl = defringe_white_matte_edges(IconPixels { w, h, px: Arc::new(local_hl.clone()) });
        assert_eq!(res_hl.px.as_slice(), local_hl.as_slice());
    }

    #[test]
    fn key_out_handles_two_pixel_light_antialiased_fringe() {
        // 浅色任务栏背景 (244,244,246) 下含 2px 浅白过渡带的彩色图标
        let (w, h) = (26i32, 26i32);
        let bg = [246u8, 244, 244, 255];
        let body = [110u8, 125, 92, 255];
        let mix = |beta: f32| -> [u8; 4] {
            [
                (body[0] as f32 * (1.0 - beta) + bg[0] as f32 * beta).round() as u8,
                (body[1] as f32 * (1.0 - beta) + bg[1] as f32 * beta).round() as u8,
                (body[2] as f32 * (1.0 - beta) + bg[2] as f32 * beta).round() as u8,
                255,
            ]
        };
        let mut raw = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                if (4..=21).contains(&x) && (4..=21).contains(&y) {
                    if x == 4 || x == 21 || y == 4 || y == 21 {
                        raw.extend_from_slice(&mix(0.60));
                    } else if x == 5 || x == 20 || y == 5 || y == 20 {
                        raw.extend_from_slice(&mix(0.32));
                    } else if (10..=15).contains(&x) && (10..=15).contains(&y) {
                        // 内部白色徽标必须保留
                        raw.extend_from_slice(&[255, 255, 255, 255]);
                    } else {
                        raw.extend_from_slice(&body);
                    }
                } else {
                    raw.extend_from_slice(&bg);
                }
            }
        }
        let keyed = key_out_icon_background(raw, w, h).expect("应成功抠出含 2px 浅白过渡带的图标");
        let px = keyed.px.as_slice();
        assert_eq!(px[3], 0);
        // 外圈两层均应反混合剥离浅白底（不会保持 255 不透明白边）
        let ring1 = ((12 * w + 4) * 4) as usize;
        let ring2 = ((12 * w + 5) * 4) as usize;
        assert!(px[ring1 + 3] < 140, "第 1 圈浅白过渡应降为低透明: {:?}", &px[ring1..ring1 + 4]);
        assert!(px[ring2 + 3] < 210, "第 2 圈浅白过渡也应反混合收敛: {:?}", &px[ring2..ring2 + 4]);
        // 内部白色徽标与主体颜色完整保留
        let inner_white = ((12 * w + 12) * 4) as usize;
        assert_eq!(&px[inner_white..inner_white + 4], &[255, 255, 255, 255]);
        let inner_body = ((8 * w + 8) * 4) as usize;
        assert_eq!(&px[inner_body..inner_body + 4], &body);
        for p in px.chunks_exact(4) {
            assert!(p[0] <= p[3] && p[1] <= p[3] && p[2] <= p[3]);
        }
    }
}
