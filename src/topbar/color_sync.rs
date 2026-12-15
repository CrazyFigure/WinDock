//! 最大化窗口标题栏微条带采样、色彩平滑插值与对比度文字适配。
//!
//! 窗口切换时取色，应用内操作后限频复查前台窗口的可见条带，空闲时仅低频校对。
//! 采样区域避开顶部栏下沿、右侧标题栏按钮区与左侧菜单图标区。

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

use windows::core::PCWSTR;
use windows::Win32::Foundation::{COLORREF, GENERIC_READ, HWND, POINT, RECT};
use windows::Win32::Graphics::Dwm::{
    DwmGetWindowAttribute, DWMWA_CAPTION_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE,
};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, BitBlt, GdiFlush, GetDC, GetSysColor, ReleaseDC,
    SelectObject, SRCCOPY, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, COLOR_BACKGROUND, DIB_RGB_COLORS, HDC, HBITMAP, HGDIOBJ,
};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_WICPixelFormat32bppBGRA, IWICImagingFactory,
    WICBitmapDitherTypeNone, WICBitmapInterpolationModeFant, WICBitmapPaletteTypeCustom,
    WICDecodeMetadataCacheOnDemand,
};
use windows::Win32::Storage::Xps::{PrintWindow, PRINT_WINDOW_FLAGS};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, CLSCTX_INPROC_SERVER,
    COINIT_APARTMENTTHREADED,
};
use windows::Win32::UI::Shell::{
    DesktopWallpaper, IDesktopWallpaper, DESKTOP_WALLPAPER_POSITION, DWPOS_CENTER, DWPOS_FILL,
    DWPOS_FIT, DWPOS_SPAN, DWPOS_STRETCH, DWPOS_TILE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetAncestor, GetWindowRect, IsChild, SystemParametersInfoW, WindowFromPoint, GA_ROOT,
    PW_RENDERFULLCONTENT, SPI_GETDESKWALLPAPER, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rgb {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl Rgb {
    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }

    /// WCAG 相对亮度。
    pub fn luminance(&self) -> f32 {
        let lin = |c: u8| {
            let v = c as f32 / 255.0;
            if v <= 0.03928 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * lin(self.r) + 0.7152 * lin(self.g) + 0.0722 * lin(self.b)
    }

    /// 背景亮度 > 0.45 用深色字 #1D1D1F，否则浅色字 #F5F5F7。
    pub fn use_dark_text(&self) -> bool {
        self.luminance() > 0.45
    }

    pub fn lerp(a: Rgb, b: Rgb, t: f32) -> Rgb {
        let t = t.clamp(0.0, 1.0);
        Rgb {
            r: (a.r as f32 + (b.r as f32 - a.r as f32) * t).round() as u8,
            g: (a.g as f32 + (b.g as f32 - a.g as f32) * t).round() as u8,
            b: (a.b as f32 + (b.b as f32 - a.b as f32) * t).round() as u8,
        }
    }
}

fn dib_section(w: i32, h: i32) -> Option<(HDC, HBITMAP, HGDIOBJ, *mut std::ffi::c_void)> {
    unsafe {
        let hdc = CreateCompatibleDC(None);
        if hdc.is_invalid() {
            return None;
        }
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
        let Ok(bmp) = CreateDIBSection(hdc, &bi, DIB_RGB_COLORS, &mut ptr, None, 0) else {
            let _ = DeleteDC(hdc);
            return None;
        };
        if ptr.is_null() {
            let _ = DeleteObject(HGDIOBJ(bmp.0));
            let _ = DeleteDC(hdc);
            return None;
        }
        let old = SelectObject(hdc, bmp);
        Some((hdc, bmp, old, ptr))
    }
}

/// 判断屏幕坐标点是否直接落在目标最大化窗口及其子控件上，自动剔除菜单/浮窗/气泡等顶层遮挡。
unsafe fn point_belongs_to_window(hwnd: HWND, screen_x: i32, screen_y: i32) -> bool {
    if hwnd.0.is_null() {
        return true;
    }
    let pt_hwnd = WindowFromPoint(POINT {
        x: screen_x,
        y: screen_y,
    });
    if pt_hwnd.0.is_null() {
        return false;
    }
    pt_hwnd == hwnd || GetAncestor(pt_hwnd, GA_ROOT) == hwnd || IsChild(hwnd, pt_hwnd).as_bool()
}

/// 从抓取到的标题栏像素条带中按右/左分区归桶提取主色，并跳过被顶层浮窗遮挡的采样列（纯函数，便于单测）。
fn extract_dominant_strip_color(slice: &[u32], w: i32, h: i32, col_visible: &[bool]) -> Option<Rgb> {
    if w <= 0 || h <= 0 || slice.len() < (w * h) as usize || col_visible.len() < w as usize {
        return None;
    }
    // 跳过最左侧菜单与应用名；优先在右侧空白标题栏区域（60%..100%）查找，避免左侧标签栏干扰
    let mid_split = (w as f32 * 0.60) as i32;
    let ranges = [(mid_split, w), (0, mid_split)];
    for (x0, x1) in ranges {
        let mut bins: HashMap<(u8, u8, u8), (u32, u64, u64, u64)> = HashMap::new();
        let step = ((x1 - x0) / 80).max(1);
        for y in 0..h {
            let mut x = x0;
            while x < x1 {
                if col_visible[x as usize] {
                    let p = slice[(y * w + x) as usize];
                    let b = (p & 0xFF) as u8;
                    let g = ((p >> 8) & 0xFF) as u8;
                    let r = ((p >> 16) & 0xFF) as u8;
                    // 按 8 级量化归桶，精准抓出占大面积的纯色标题栏背景，自动忽略细字与图标噪点
                    let key = (r >> 3, g >> 3, b >> 3);
                    let e = bins.entry(key).or_insert((0, 0, 0, 0));
                    e.0 += 1;
                    e.1 += r as u64;
                    e.2 += g as u64;
                    e.3 += b as u64;
                }
                x += step;
            }
        }
        if let Some((_, &(cnt, sr, sg, sb))) = bins.iter().max_by_key(|(_, v)| v.0) {
            if cnt >= 24 {
                return Some(Rgb::new(
                    (sr / cnt as u64) as u8,
                    (sg / cnt as u64) as u8,
                    (sb / cnt as u64) as u8,
                ));
            }
        }
    }
    None
}

/// 主路径：仅截取目标最大化窗口顶部栏紧下方未受遮挡的标题栏条带（兼容 GPU 加速软件并避免采到浮窗黑底）。
pub fn sample_below_topbar_for_window(hwnd: HWND, mon: RECT, topbar_h: i32) -> Option<Rgb> {
    let mon_w = (mon.right - mon.left).clamp(128, 8192);
    let x_start = (mon_w as f32 * 0.30) as i32;
    let x_end = (mon_w as f32 * 0.84) as i32;
    let w = (x_end - x_start).max(64);
    // 跳过最顶部 3px 窗口细边，采样 y = topbar_h + 4 .. topbar_h + 14 的 10px 条带
    let y_start = mon.top + topbar_h.max(1) + 4;
    let h = 10;
    unsafe {
        // 先创建离线 DIB，避免 GetDC 后提前返回造成桌面 DC 泄漏
        let (hdc, bmp, old, ptr) = dib_section(w, h)?;
        let screen = GetDC(None);
        if screen.is_invalid() {
            let _ = SelectObject(hdc, old);
            let _ = DeleteObject(HGDIOBJ(bmp.0));
            let _ = DeleteDC(hdc);
            return None;
        }
        let ok = BitBlt(hdc, 0, 0, w, h, screen, mon.left + x_start, y_start, SRCCOPY).is_ok();
        ReleaseDC(None, screen);
        let _ = GdiFlush();
        let result = if ok {
            let mut col_visible = vec![false; w as usize];
            let mid_split = (w as f32 * 0.60) as i32;
            for (x0, x1) in [(mid_split, w), (0, mid_split)] {
                let step = ((x1 - x0) / 80).max(1);
                let mut x = x0;
                while x < x1 {
                    let sx = mon.left + x_start + x;
                    col_visible[x as usize] =
                        point_belongs_to_window(hwnd, sx, y_start)
                            && point_belongs_to_window(hwnd, sx, y_start + h - 1);
                    x += step;
                }
            }
            let slice = std::slice::from_raw_parts(ptr as *const u32, (w * h) as usize);
            extract_dominant_strip_color(slice, w, h, &col_visible)
        } else {
            None
        };
        let _ = SelectObject(hdc, old);
        let _ = DeleteObject(HGDIOBJ(bmp.0));
        let _ = DeleteDC(hdc);
        result
    }
}

/// 辅助路径：PrintWindow(PW_RENDERFULLCONTENT) 渲染窗口顶部条带并取中位色。
pub fn sample_caption(hwnd: HWND) -> Option<Rgb> {
    unsafe {
        let mut r = RECT::default();
        GetWindowRect(hwnd, &mut r).ok()?;
        let w = (r.right - r.left).clamp(64, 4096);
        let h = 20;
        let (hdc, bmp, old, ptr) = dib_section(w, h)?;
        // 先填洋红作为“未渲染”哨兵
        let slice = std::slice::from_raw_parts_mut(ptr as *mut u32, (w * h) as usize);
        slice.fill(0xFFFF00FF);
        let ok = PrintWindow(hwnd, hdc, PRINT_WINDOW_FLAGS(PW_RENDERFULLCONTENT)).as_bool();
        // 必须先刷新 GDI 并读取完像素，再释放 DIB 位图内存，防止访问已释放指针触发 0xC0000005
        let _ = GdiFlush();
        let result = if ok {
            let x0 = (w as f32 * 0.2) as i32;
            let x1 = (w as f32 * 0.8) as i32;
            let mut rs = Vec::new();
            let mut gs = Vec::new();
            let mut bs = Vec::new();
            for y in 4..14 {
                for x in x0..x1 {
                    let p = slice[(y * w + x) as usize];
                    if (p & 0x00FF00FF) == 0x00FF00FF && (p >> 16) & 0xFF == 0xFF {
                        continue; // 哨兵：未渲染
                    }
                    let b = (p & 0xFF) as u8;
                    let g = ((p >> 8) & 0xFF) as u8;
                    let rr = ((p >> 16) & 0xFF) as u8;
                    rs.push(rr);
                    gs.push(g);
                    bs.push(b);
                }
            }
            if rs.len() < 32 {
                None
            } else {
                rs.sort_unstable();
                gs.sort_unstable();
                bs.sort_unstable();
                let m = rs.len() / 2;
                Some(Rgb::new(rs[m], gs[m], bs[m]))
            }
        } else {
            None
        };
        let _ = SelectObject(hdc, old);
        let _ = DeleteObject(HGDIOBJ(bmp.0));
        let _ = DeleteDC(hdc);
        result
    }
}

/// 读取 DWM 窗口自身声明的标题栏色或深浅模式属性（不含系统全局降级，便于区分单窗提示与 OS 主题）。
fn dwm_window_color_hint(hwnd: HWND) -> Option<Rgb> {
    if hwnd.0.is_null() {
        return None;
    }
    unsafe {
        let mut color = 0u32;
        if DwmGetWindowAttribute(hwnd, DWMWA_CAPTION_COLOR, &mut color as *mut u32 as *mut _, 4).is_ok() {
            if color != 0xFFFF_FFFF {
                let c = COLORREF(color);
                return Some(Rgb::new((c.0 & 0xFF) as u8, ((c.0 >> 8) & 0xFF) as u8, ((c.0 >> 16) & 0xFF) as u8));
            }
        }
        let mut dark = 0u32;
        if DwmGetWindowAttribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, &mut dark as *mut u32 as *mut _, 4).is_ok() {
            return Some(if dark != 0 { Rgb::new(0x20, 0x20, 0x20) } else { Rgb::new(0xF3, 0xF3, 0xF3) });
        }
    }
    None
}

/// 兜底路径：读取窗口 DWMWA_CAPTION_COLOR / 深色模式属性。
pub fn caption_color_fallback(hwnd: HWND) -> Option<Rgb> {
    if let Some(c) = dwm_window_color_hint(hwnd) {
        return Some(c);
    }
    if crate::win32::system_uses_dark_theme() {
        Some(Rgb::new(0x20, 0x20, 0x20))
    } else {
        Some(Rgb::new(0xF3, 0xF3, 0xF3))
    }
}

/// 综合取色：优先采顶部栏紧下方未受遮挡的真实标题栏条带，失败再回退 PrintWindow 与 DWM 属性。
pub fn caption_color(hwnd: HWND, mon: Option<RECT>, topbar_h: i32) -> Rgb {
    mon.and_then(|r| sample_below_topbar_for_window(hwnd, r, topbar_h))
        .or_else(|| sample_caption(hwnd))
        .or_else(|| caption_color_fallback(hwnd))
        .unwrap_or(Rgb::new(0xF3, 0xF3, 0xF3))
}

/// 判断屏幕坐标是否归属于目标背后应用窗口集合之一。
unsafe fn point_belongs_to_any(roots: &[HWND], screen_x: i32, screen_y: i32) -> bool {
    let pt_hwnd = WindowFromPoint(POINT {
        x: screen_x,
        y: screen_y,
    });
    if pt_hwnd.0.is_null() {
        return false;
    }
    let root = GetAncestor(pt_hwnd, GA_ROOT);
    roots.iter().any(|&hwnd| {
        !hwnd.0.is_null() && (pt_hwnd == hwnd || root == hwnd || IsChild(hwnd, pt_hwnd).as_bool())
    })
}

/// 从已过滤后的 BGRA 像素样本中提取主色：先按 8 级量化取占比最高纯色背景，若纹理复杂则取居中 60% 均值。
fn dominant_bgra_color(pixels: &[u32], min_count: usize) -> Option<Rgb> {
    if pixels.len() < min_count {
        return None;
    }
    let mut bins: HashMap<(u8, u8, u8), (u32, u64, u64, u64)> = HashMap::new();
    for &p in pixels {
        let b = (p & 0xFF) as u8;
        let g = ((p >> 8) & 0xFF) as u8;
        let r = ((p >> 16) & 0xFF) as u8;
        let e = bins.entry((r >> 3, g >> 3, b >> 3)).or_insert((0, 0, 0, 0));
        e.0 += 1;
        e.1 += r as u64;
        e.2 += g as u64;
        e.3 += b as u64;
    }
    // 阴影渐变常有多个并列最高频灰阶。仅采信唯一主色，并列时走下方截尾均值，
    // 避免每次重建 HashMap 后由随机遍历顺序决定玻璃底色与明暗极性。
    let peak = bins.values().map(|v| v.0).max()?;
    let mut winners = bins.values().filter(|v| v.0 == peak);
    if let (Some(&(cnt, sr, sg, sb)), None) = (winners.next(), winners.next()) {
        if cnt as usize >= (min_count / 2).max(1) && (cnt as usize * 3 >= pixels.len() || cnt >= 12) {
            return Some(Rgb::new(
                (sr / cnt as u64) as u8,
                (sg / cnt as u64) as u8,
                (sb / cnt as u64) as u8,
            ));
        }
    }
    // 对半透明磨砂/壁纸照片背景：按亮度排序后裁去极端文字/按钮高光，保留中段 60% 求平均
    let mut sorted: Vec<(u16, u8, u8, u8)> = pixels
        .iter()
        .map(|&p| {
            let b = (p & 0xFF) as u8;
            let g = ((p >> 8) & 0xFF) as u8;
            let r = ((p >> 16) & 0xFF) as u8;
            let luma_fast = (r as u16 * 77 + g as u16 * 150 + b as u16 * 29) >> 8;
            (luma_fast, r, g, b)
        })
        .collect();
    sorted.sort_unstable();
    let trim = sorted.len() / 5;
    let mid = &sorted[trim..sorted.len().saturating_sub(trim).max(trim + 1)];
    let (mut sr, mut sg, mut sb) = (0u64, 0u64, 0u64);
    for &(_, r, g, b) in mid {
        sr += r as u64;
        sg += g as u64;
        sb += b as u64;
    }
    let cnt = mid.len() as u64;
    Some(Rgb::new((sr / cnt) as u8, (sg / cnt) as u8, (sb / cnt) as u8))
}

/// Dock 液态玻璃背景条带（低分辨率双层预烘焙：柔焦主体层 + 边缘折射微锐层，严格控制常驻内存）。
#[derive(Clone, Debug)]
pub struct DockGlassStrip {
    /// 可见态胶囊位置与外围采样点的原始 RGB。壁纸和隐藏首帧没有外围样本。
    pub visible_samples: Option<(RECT, Vec<Rgb>)>,
    pub screen_rect: RECT,
    pub w: i32,
    pub h: i32,
    /// 主模糊层（0xFFRRGGBB），供玻璃主体透射
    pub blur_bgra: Vec<u32>,
    /// 轻模糊微锐层（0xFFRRGGBB），供玻璃曲率边缘产生折射弯曲与色散
    pub refract_bgra: Vec<u32>,
}

impl DockGlassStrip {
    /// 仅复用同一位置、同一组外围像素的结果，避免窗口命中测试波动改变整条玻璃。
    pub fn same_visible_source(&self, other: &Self) -> bool {
        let (Some((cap, old)), Some((next_cap, new))) = (&self.visible_samples, &other.visible_samples) else {
            return false;
        };
        // 逐点与上次实际显示的背景比较，忽略 8 位通道的微小抖动，缓慢变化仍能累积触发更新。
        const TOLERANCE: u8 = 4;
        self.screen_rect == other.screen_rect && cap == next_cap && !old.is_empty() && old.len() == new.len()
            && old.iter().zip(new).all(|(a, b)| {
                a.r.abs_diff(b.r) <= TOLERANCE && a.g.abs_diff(b.g) <= TOLERANCE && a.b.abs_diff(b.b) <= TOLERANCE
            })
    }

    /// 目标网格尺寸（2× 降采样并封顶，单条带约 50~150 KB）。
    pub fn target_grid_size(rect: RECT) -> (usize, usize) {
        let rw = (rect.right - rect.left).max(16);
        let rh = (rect.bottom - rect.top).max(8);
        let w = (rw / 2).clamp(96, 480) as usize;
        let h = (rh / 2).clamp(24, 64) as usize;
        (w, h)
    }
}

/// 抓取指定屏幕区域到临时 Vec<u32>（仅在有外部窗口遮挡时按需调用，用完即释放）。
fn capture_screen_bgra(rect: RECT) -> Option<(i32, i32, Vec<u32>)> {
    let w = (rect.right - rect.left).clamp(0, 4096);
    let h = (rect.bottom - rect.top).clamp(0, 512);
    if w < 4 || h < 2 {
        return None;
    }
    unsafe {
        let (hdc, bmp, old, ptr) = dib_section(w, h)?;
        let screen = GetDC(None);
        if screen.is_invalid() {
            let _ = SelectObject(hdc, old);
            let _ = DeleteObject(HGDIOBJ(bmp.0));
            let _ = DeleteDC(hdc);
            return None;
        }
        let ok = BitBlt(hdc, 0, 0, w, h, screen, rect.left, rect.top, SRCCOPY).is_ok();
        ReleaseDC(None, screen);
        let _ = GdiFlush();
        let out = if ok {
            let slice = std::slice::from_raw_parts(ptr as *const u32, (w * h) as usize);
            Some((w, h, slice.to_vec()))
        } else {
            None
        };
        let _ = SelectObject(hdc, old);
        let _ = DeleteObject(HGDIOBJ(bmp.0));
        let _ = DeleteDC(hdc);
        out
    }
}

/// 将线性 RGB 缓冲打包为带微饱和度增强的 `DockGlassStrip`（避免模糊后灰暗失真）。
fn build_dock_glass_from_linear(
    screen_rect: RECT,
    gw: usize,
    gh: usize,
    raw_lin: Vec<[f32; 3]>,
) -> DockGlassStrip {
    let total = gw * gh;
    let mut refract_lin = raw_lin.clone();
    let mut blur_lin = raw_lin;
    // 边缘折射层仅做轻微柔化，保留桌面/窗口光影轮廓以便边缘曲率弯折
    separable_box_blur_3x(&mut refract_lin, gw, gh, 2, 1);
    // 主体模糊层采用中大半径三遍盒式模糊，呈现顺滑通透的液态玻璃质感
    separable_box_blur_3x(&mut blur_lin, gw, gh, 8, 4);

    let mut refract_bgra = Vec::with_capacity(total);
    let mut blur_bgra = Vec::with_capacity(total);

    let encode_vivid = |lin: [f32; 3]| -> u32 {
        let srgb = [
            linear_to_srgb(lin[0]),
            linear_to_srgb(lin[1]),
            linear_to_srgb(lin[2]),
        ];
        // 轻量色彩保鲜，避免模糊后色彩发泥
        let vib = boost_vibrancy_srgb(srgb, 1.18);
        let rgb = Rgb::new(
            (vib[0] * 255.0).round().clamp(0.0, 255.0) as u8,
            (vib[1] * 255.0).round().clamp(0.0, 255.0) as u8,
            (vib[2] * 255.0).round().clamp(0.0, 255.0) as u8,
        );
        pack_opaque_rgb(rgb)
    };

    for i in 0..total {
        refract_bgra.push(encode_vivid(refract_lin[i]));
        blur_bgra.push(encode_vivid(blur_lin[i]));
    }

    DockGlassStrip {
        visible_samples: None,
        screen_rect,
        w: gw as i32,
        h: gh as i32,
        blur_bgra,
        refract_bgra,
    }
}

/// 将 32bpp 抓屏缓冲降采样为线性 RGB 网格，并用最近/边界夹紧映射填满 `(gw, gh)`。
fn downsample_bgra_to_linear(src: &[u32], sw: i32, sh: i32, gw: usize, gh: usize) -> Vec<[f32; 3]> {
    let mut out = vec![[0.0f32; 3]; gw * gh];
    let swu = sw.max(1) as usize;
    let shu = sh.max(1) as usize;
    for y in 0..gh {
        let sy0 = (y * shu) / gh;
        let sy1 = (((y + 1) * shu) / gh).max(sy0 + 1).min(shu);
        for x in 0..gw {
            let sx0 = (x * swu) / gw;
            let sx1 = (((x + 1) * swu) / gw).max(sx0 + 1).min(swu);
            let mut acc = [0.0f32; 3];
            let mut cnt = 0.0f32;
            for sy in sy0..sy1 {
                let row = sy * swu;
                for sx in sx0..sx1 {
                    let p = src[row + sx];
                    acc[0] += srgb_to_linear(((p >> 16) & 0xFF) as f32 / 255.0);
                    acc[1] += srgb_to_linear(((p >> 8) & 0xFF) as f32 / 255.0);
                    acc[2] += srgb_to_linear((p & 0xFF) as f32 / 255.0);
                    cnt += 1.0;
                }
            }
            let inv = 1.0 / cnt.max(1.0);
            out[y * gw + x] = [acc[0] * inv, acc[1] * inv, acc[2] * inv];
        }
    }
    out
}

#[derive(Clone, Copy, Debug)]
enum BackdropCol {
    /// 命中背后应用窗口的真实像素
    Window([f32; 3]),
    /// 确认未遮挡且露出了真实桌面表面（半屏窗+露桌面混排时使用壁纸色）
    Desktop([f32; 3]),
    /// 被 Dock 自身 Tooltip 或非 `roots` 上层浮窗遮挡（由邻近已命中列插值，严禁漏出壁纸）
    Occluded,
}

/// 纯网格背景重建：优先横向插值填补偶发遮挡缺口，顶部缺乏连续样本时用侧翼水平渐入，确保永不误混入桌面壁纸。
fn compose_window_backdrop_linear(
    gw: usize,
    gh: usize,
    cols: &[BackdropCol],
    left_flank: &[Option<[f32; 3]>],
    right_flank: &[Option<[f32; 3]>],
    window_base_lin: [f32; 3],
) -> Vec<[f32; 3]> {
    let resolved: Vec<Option<[f32; 3]>> = cols
        .iter()
        .map(|&c| match c {
            BackdropCol::Window(lin) | BackdropCol::Desktop(lin) => Some(lin),
            BackdropCol::Occluded => None,
        })
        .collect();

    // 单列命中不足以推断整条背景。至少需要相邻两列相互印证，才启用横向重建。
    let has_span = resolved.windows(2).any(|pair| pair.iter().all(Option::is_some));
    let flank_edge_avg = |flank: &[Option<[f32; 3]>]| -> Option<[f32; 3]> {
        let mut acc = [0.0f32; 3];
        let mut cnt = 0.0f32;
        for c in flank.iter().flatten() {
            acc[0] += c[0];
            acc[1] += c[1];
            acc[2] += c[2];
            cnt += 1.0;
        }
        (cnt > 0.0).then_some([acc[0] / cnt, acc[1] / cnt, acc[2] / cnt])
    };
    let left_avg = flank_edge_avg(left_flank);
    let right_avg = flank_edge_avg(right_flank);

    let mut grid = vec![window_base_lin; gw * gh];
    if has_span {
        let filled: Vec<[f32; 3]> = (0..gw)
            .map(|gx| {
                if let Some(c) = resolved[gx] {
                    return c;
                }
                let li = (0..gx).rev().find(|&i| resolved[i].is_some());
                let ri = ((gx + 1)..gw).find(|&i| resolved[i].is_some());
                match (li, ri) {
                    (Some(l), Some(r)) => {
                        let lc = resolved[l].unwrap();
                        let rc = resolved[r].unwrap();
                        let t = (gx - l) as f32 / (r - l) as f32;
                        [
                            lc[0] * (1.0 - t) + rc[0] * t,
                            lc[1] * (1.0 - t) + rc[1] * t,
                            lc[2] * (1.0 - t) + rc[2] * t,
                        ]
                    }
                    (Some(l), None) => {
                        let lc = resolved[l].unwrap();
                        let target = right_avg.unwrap_or(lc);
                        let span = (gw - 1 - l).max(1) as f32;
                        let t = (gx - l) as f32 / span;
                        [
                            lc[0] * (1.0 - t) + target[0] * t,
                            lc[1] * (1.0 - t) + target[1] * t,
                            lc[2] * (1.0 - t) + target[2] * t,
                        ]
                    }
                    (None, Some(r)) => {
                        let rc = resolved[r].unwrap();
                        let source = left_avg.unwrap_or(rc);
                        let span = r.max(1) as f32;
                        let t = gx as f32 / span;
                        [
                            source[0] * (1.0 - t) + rc[0] * t,
                            source[1] * (1.0 - t) + rc[1] * t,
                            source[2] * (1.0 - t) + rc[2] * t,
                        ]
                    }
                    (None, None) => window_base_lin,
                }
            })
            .collect();

        for gy in 0..gh {
            for gx in 0..gw {
                grid[gy * gw + gx] = filled[gx];
            }
        }
        // 在两端柔合侧翼垂直色彩变化（跳过确认露出真实桌面壁纸的列）
        let reach = (gw / 5).max(8).min(gw);
        for gy in 0..gh {
            if let Some(edge_c) = left_flank.get(gy).copied().flatten() {
                for dx in 0..reach {
                    if matches!(cols[dx], BackdropCol::Desktop(_)) {
                        continue;
                    }
                    let t = (1.0 - dx as f32 / reach as f32) * 0.42;
                    let dst = &mut grid[gy * gw + dx];
                    dst[0] = dst[0] * (1.0 - t) + edge_c[0] * t;
                    dst[1] = dst[1] * (1.0 - t) + edge_c[1] * t;
                    dst[2] = dst[2] * (1.0 - t) + edge_c[2] * t;
                }
            }
            if let Some(edge_c) = right_flank.get(gy).copied().flatten() {
                for dx in 0..reach {
                    let gx = gw - 1 - dx;
                    if matches!(cols[gx], BackdropCol::Desktop(_)) {
                        continue;
                    }
                    let t = (1.0 - dx as f32 / reach as f32) * 0.42;
                    let dst = &mut grid[gy * gw + gx];
                    dst[0] = dst[0] * (1.0 - t) + edge_c[0] * t;
                    dst[1] = dst[1] * (1.0 - t) + edge_c[1] * t;
                    dst[2] = dst[2] * (1.0 - t) + edge_c[2] * t;
                }
            }
        }
    } else {
        // 顶部没有连续可见区域时：以 `window_base_lin` 铺底，再从左右侧翼宽幅平滑渐入
        let reach = (gw / 2).max(10).min(gw);
        for gy in 0..gh {
            if let Some(edge_c) = left_flank.get(gy).copied().flatten() {
                for dx in 0..reach {
                    let t = (1.0 - dx as f32 / reach as f32) * 0.94;
                    let dst = &mut grid[gy * gw + dx];
                    dst[0] = dst[0] * (1.0 - t) + edge_c[0] * t;
                    dst[1] = dst[1] * (1.0 - t) + edge_c[1] * t;
                    dst[2] = dst[2] * (1.0 - t) + edge_c[2] * t;
                }
            }
            if let Some(edge_c) = right_flank.get(gy).copied().flatten() {
                for dx in 0..reach {
                    let gx = gw - 1 - dx;
                    let t = (1.0 - dx as f32 / reach as f32) * 0.94;
                    let dst = &mut grid[gy * gw + gx];
                    dst[0] = dst[0] * (1.0 - t) + edge_c[0] * t;
                    dst[1] = dst[1] * (1.0 - t) + edge_c[1] * t;
                    dst[2] = dst[2] * (1.0 - t) + edge_c[2] * t;
                }
            }
        }
    }
    grid
}

#[inline]
fn bgra_to_linear(p: u32) -> [f32; 3] {
    [
        srgb_to_linear(((p >> 16) & 0xFF) as f32 / 255.0),
        srgb_to_linear(((p >> 8) & 0xFF) as f32 / 255.0),
        srgb_to_linear((p & 0xFF) as f32 / 255.0),
    ]
}

/// 在 Dock 可见且背后存在应用窗口时，单次采集无自遮挡外围环带，同时提取背后主色与重构连续液态玻璃条带。
fn sample_visible_dock_strips(
    roots: &[HWND],
    zone_rect: RECT,
    cap_screen: RECT,
    dock_win_rect: RECT,
    mon_rect: RECT,
    above_y_hint: Option<i32>,
    flank_x_bounds: (i32, i32),
    need_glass: bool,
) -> (Option<Rgb>, Option<DockGlassStrip>) {
    let (gw, gh) = DockGlassStrip::target_grid_size(zone_rect);
    let zw = (zone_rect.right - zone_rect.left).max(1);
    let zh = (zone_rect.bottom - zone_rect.top).max(1);

    // 1. 一次抓取左右侧翼（提取背后主色 + 可选行向渐变）
    let left_end = flank_x_bounds.0.max(mon_rect.left);
    let right_start = flank_x_bounds.1.min(mon_rect.right);
    let flank_rects = [
        RECT {
            left: (left_end - 88).max(mon_rect.left),
            top: cap_screen.top.max(mon_rect.top),
            right: left_end,
            bottom: cap_screen.bottom.min(mon_rect.bottom),
        },
        RECT {
            left: right_start,
            top: cap_screen.top.max(mon_rect.top),
            right: (right_start + 88).min(mon_rect.right),
            bottom: cap_screen.bottom.min(mon_rect.bottom),
        },
    ];
    // 在 WindowFromPoint 过滤之前记录采样输入。GDI 的保留字节不表示颜色，不能参与比较。
    // 两侧各约 11 列，上方 3 行，仅保存参与计算的点，不保存整张截图。
    let mut samples = Vec::with_capacity(if need_glass { 22 * gh + 3 * gw } else { 0 });
    let mut record = |p: u32| samples.push(Rgb::new((p >> 16) as u8, (p >> 8) as u8, p as u8));
    let mut flank_pixels = Vec::with_capacity(128);
    let mut left_rows = vec![None; gh];
    let mut right_rows = vec![None; gh];
    for (idx, frect) in flank_rects.iter().enumerate() {
        let Some((fw, fh, f_buf)) = capture_screen_bgra(*frect) else { continue };
        let dst_rows = if idx == 0 { &mut left_rows } else { &mut right_rows };
        if need_glass {
            for gy in 0..gh {
                let sy = zone_rect.top + ((gy as f32 + 0.5) / gh as f32 * zh as f32) as i32;
                let fy = (sy - frect.top).clamp(0, fh - 1);
                let mut acc = [0.0f32; 3];
                let mut cnt = 0.0f32;
                let step = (fw / 10).max(1);
                let mut fx = step / 2;
                while fx < fw {
                    let p = f_buf[(fy * fw + fx) as usize];
                    record(p);
                    if unsafe { point_belongs_to_any(roots, frect.left + fx, frect.top + fy) } {
                        if gy % 4 == 0 {
                            flank_pixels.push(p);
                        }
                        let c = bgra_to_linear(p);
                        acc[0] += c[0];
                        acc[1] += c[1];
                        acc[2] += c[2];
                        cnt += 1.0;
                    }
                    fx += step;
                }
                if cnt > 0.0 {
                    dst_rows[gy] = Some([acc[0] / cnt, acc[1] / cnt, acc[2] / cnt]);
                }
            }
        } else {
            let step_x = (fw / 14).max(1);
            let step_y = (fh / 4).max(1);
            let mut fy = step_y / 2;
            while fy < fh {
                let mut fx = step_x / 2;
                while fx < fw {
                    if unsafe { point_belongs_to_any(roots, frect.left + fx, frect.top + fy) } {
                        flank_pixels.push(f_buf[(fy * fw + fx) as usize]);
                    }
                    fx += step_x;
                }
                fy += step_y;
            }
        }
    }

    // 2. 紧邻胶囊上方（或未悬停失败时退到窗口顶部）采样，按列归类应用窗 / 真实露出桌面 / 被挡缺口
    let above_bottom = above_y_hint
        .unwrap_or(dock_win_rect.top - 4)
        .clamp(mon_rect.top + 4, mon_rect.bottom);
    let above_rect = RECT {
        left: zone_rect.left.max(mon_rect.left),
        top: (above_bottom - 14).max(mon_rect.top),
        right: zone_rect.right.min(mon_rect.right),
        bottom: above_bottom,
    };

    let mut above_pixels = Vec::with_capacity(128);
    let mut cols = vec![BackdropCol::Occluded; gw];
    let mut wallpaper_cols: Option<Vec<[f32; 3]>> = None;

    if need_glass || flank_pixels.len() < 12 {
        if let Some((aw, ah, a_buf)) = capture_screen_bgra(above_rect) {
            let sample_rows: [i32; 3] = [
                (1).min(ah - 1),
                ah / 2,
                (ah - 2).max(0),
            ];
            let col_step = if need_glass { 1 } else { (gw / 28).max(1) };
            let mut gx = 0;
            while gx < gw {
                let sx = zone_rect.left + ((gx as f32 + 0.5) / gw as f32 * zw as f32) as i32;
                let ax = (sx - above_rect.left).clamp(0, aw - 1);
                let screen_x = above_rect.left + ax;
                let mut win_acc = [0.0f32; 3];
                let mut win_cnt = 0.0f32;
                let mut desk_hits = 0u8;
                for &ay in &sample_rows {
                    let screen_y = above_rect.top + ay;
                    let p = a_buf[(ay * aw + ax) as usize];
                    if need_glass {
                        record(p);
                    }
                    if unsafe { point_belongs_to_any(roots, screen_x, screen_y) } {
                        if gx % 8 == 0 && ay == sample_rows[1] {
                            above_pixels.push(p);
                        }
                        let c = bgra_to_linear(p);
                        win_acc[0] += c[0];
                        win_acc[1] += c[1];
                        win_acc[2] += c[2];
                        win_cnt += 1.0;
                    } else if need_glass && unsafe { crate::monitor::is_desktop_surface_point(screen_x, screen_y) } {
                        desk_hits += 1;
                    }
                }
                if win_cnt > 0.0 {
                    cols[gx] = BackdropCol::Window([
                        win_acc[0] / win_cnt,
                        win_acc[1] / win_cnt,
                        win_acc[2] / win_cnt,
                    ]);
                } else if need_glass && desk_hits >= 2 {
                    // 仅当同一列多个探测点均确认真正直达 Windows 桌面表面时，才延迟提取壁纸对应列色
                    let wp = wallpaper_cols.get_or_insert_with(|| {
                        let wp_grid = dock_wallpaper_zone_linear(mon_rect, zone_rect, gw, gh);
                        let mut avg_cols = vec![[0.0f32; 3]; gw];
                        for x in 0..gw {
                            let mut s = [0.0f32; 3];
                            for y in 0..gh {
                                let p = wp_grid[y * gw + x];
                                s[0] += p[0];
                                s[1] += p[1];
                                s[2] += p[2];
                            }
                            let inv = 1.0 / gh.max(1) as f32;
                            avg_cols[x] = [s[0] * inv, s[1] * inv, s[2] * inv];
                        }
                        avg_cols
                    });
                    cols[gx] = BackdropCol::Desktop(wp[gx]);
                }
                gx += col_step;
            }
        }
    }

    let dom = dominant_bgra_color(&flank_pixels, 12)
        .or_else(|| {
            if flank_pixels.is_empty() {
                dominant_bgra_color(&above_pixels, 10)
            } else {
                let mut combined = flank_pixels;
                combined.extend_from_slice(&above_pixels);
                dominant_bgra_color(&combined, 10)
            }
        })
        .or_else(|| dwm_window_color_hint(roots[0]));

    let glass = if need_glass {
        let base_rgb = dom.unwrap_or_else(|| {
            if crate::win32::system_uses_dark_theme() {
                Rgb::new(0x20, 0x20, 0x20)
            } else {
                Rgb::new(0xF3, 0xF3, 0xF3)
            }
        });
        let window_base_lin = rgb_to_linear([
            base_rgb.r as f32 / 255.0,
            base_rgb.g as f32 / 255.0,
            base_rgb.b as f32 / 255.0,
        ]);
        let lin = compose_window_backdrop_linear(
            gw,
            gh,
            &cols,
            &left_rows,
            &right_rows,
            window_base_lin,
        );
        let mut strip = build_dock_glass_from_linear(zone_rect, gw, gh, lin);
        strip.visible_samples = Some((cap_screen, samples));
        Some(strip)
    } else {
        None
    };
    (dom, glass)
}

/// 常驻时固定使用桌面，临时浮出时根据窗口是否已显示选择采样方式。
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DockBackdrop {
    Wallpaper,
    BeforeShow,
    Visible,
}

impl DockBackdrop {
    /// 首帧和后续刷新必须遵守相同的壁纸策略。
    pub fn for_mode(mode: &str, visible: bool) -> Self {
        match (mode, visible) {
            ("always", _) => Self::Wallpaper,
            (_, false) => Self::BeforeShow,
            (_, true) => Self::Visible,
        }
    }
}

/// 单次统一采集 Dock 背后主色与（可选）液态玻璃双层预烘焙条带。
///
/// - 纯桌面态零抓屏开销：直接复用缓存的显示器底部壁纸几何映射；
/// - 隐藏态弹出首帧：单次小区域 `BitBlt` 同时提取主色与精确玻璃背景（零自遮挡）；
/// - 可见态被应用窗遮挡：单次采集无自遮挡外围环带并按应用窗语义重建（绝不泄出被遮挡桌面壁纸）。
pub fn sample_dock_backdrop_bundle(
    zone_rect: RECT,
    cap_screen: RECT,
    dock_win_rect: RECT,
    mon_rect: RECT,
    source: DockBackdrop,
    need_glass: bool,
    above_y_hint: Option<i32>,
    flank_x_bounds: (i32, i32),
) -> (Option<Rgb>, Option<DockGlassStrip>) {
    let clamped_zone = RECT {
        left: zone_rect.left.max(mon_rect.left),
        top: zone_rect.top.max(mon_rect.top),
        right: zone_rect.right.min(mon_rect.right),
        bottom: zone_rect.bottom.min(mon_rect.bottom),
    };
    // 常驻底栏固定使用本屏壁纸，忽略跨越工作区边界的浮窗和临时弹窗。
    let roots = if source == DockBackdrop::Wallpaper { Vec::new() } else { crate::monitor::dock_backdrop_windows(cap_screen) };
    if roots.is_empty() {
        let glass = if need_glass {
            Some(dock_wallpaper_glass_strip(mon_rect, clamped_zone))
        } else {
            None
        };
        return (None, glass);
    }

    if source == DockBackdrop::BeforeShow {
        // Dock 尚未显示：单次局部抓屏同时提取背后窗口主色与完整玻璃条带
        if let Some((zw, zh, z_buf)) = capture_screen_bgra(clamped_zone) {
            let mut pixels = Vec::with_capacity(256);
            let max_cols = 28i32;
            let max_rows = 5i32;
            let cw = (cap_screen.right - cap_screen.left).max(1);
            let ch = (cap_screen.bottom - cap_screen.top).max(1);
            let step_x = (cw / max_cols).max(1);
            let step_y = (ch / max_rows).max(1);
            let mut sy = cap_screen.top + step_y / 2;
            while sy < cap_screen.bottom {
                let mut sx = cap_screen.left + step_x / 2;
                while sx < cap_screen.right {
                    if unsafe { point_belongs_to_any(&roots, sx, sy) } {
                        let lx = (sx - clamped_zone.left).clamp(0, zw - 1);
                        let ly = (sy - clamped_zone.top).clamp(0, zh - 1);
                        pixels.push(z_buf[(ly * zw + lx) as usize]);
                    }
                    sx += step_x;
                }
                sy += step_y;
            }
            let dom = dominant_bgra_color(&pixels, 12).or_else(|| dwm_window_color_hint(roots[0]));
            let glass = if need_glass {
                let (gw, gh) = DockGlassStrip::target_grid_size(clamped_zone);
                let lin = downsample_bgra_to_linear(&z_buf, zw, zh, gw, gh);
                Some(build_dock_glass_from_linear(clamped_zone, gw, gh, lin))
            } else {
                None
            };
            return (dom, glass);
        }
    }

    sample_visible_dock_strips(
        &roots,
        clamped_zone,
        cap_screen,
        dock_win_rect,
        mon_rect,
        above_y_hint,
        flank_x_bounds,
        need_glass,
    )
}

/// 根据背后色彩或回退策略生成和谐的 Dock 胶囊明暗极性与上下渐变 RGB（含防抖滞回区间）。
pub fn harmonize_dock_backdrop(bg: Option<Rgb>, prev_dark: bool, fallback_dark: bool) -> (bool, Rgb, Rgb) {
    let canonical_light = (Rgb::new(227, 231, 237), Rgb::new(209, 214, 224));
    let canonical_dark = (Rgb::new(36, 38, 46), Rgb::new(23, 25, 33));
    let Some(raw) = bg else {
        let (t, b) = if fallback_dark { canonical_dark } else { canonical_light };
        return (fallback_dark, t, b);
    };

    let luma = raw.luminance();
    // 滞回区间 0.24..0.33（约 sRGB 52%..61% 灰）：避免中灰画面滚过 Dock 边缘时明暗频繁跳变
    let dark = if luma < 0.24 {
        true
    } else if luma > 0.33 {
        false
    } else {
        prev_dark
    };

    let gray = 0.299 * raw.r as f32 + 0.587 * raw.g as f32 + 0.114 * raw.b as f32;
    let desat = |c: u8| -> f32 { gray + (c as f32 - gray) * 0.42 };
    let (dr, dg, db) = (desat(raw.r), desat(raw.g), desat(raw.b));

    if dark {
        let max_c = dr.max(dg).max(db);
        let scale = if max_c > 76.0 { 76.0 / max_c } else { 1.0 };
        let muted = Rgb::new(
            (dr * scale).clamp(14.0, 76.0).round() as u8,
            (dg * scale).clamp(14.0, 76.0).round() as u8,
            (db * scale).clamp(14.0, 76.0).round() as u8,
        );
        (
            true,
            Rgb::lerp(canonical_dark.0, muted, 0.34),
            Rgb::lerp(canonical_dark.1, muted, 0.34),
        )
    } else {
        let muted = Rgb::new(
            dr.clamp(192.0, 248.0).round() as u8,
            dg.clamp(192.0, 248.0).round() as u8,
            db.clamp(192.0, 248.0).round() as u8,
        );
        (
            false,
            Rgb::lerp(canonical_light.0, muted, 0.36),
            Rgb::lerp(canonical_light.1, muted, 0.36),
        )
    }
}

/// 判断应用是否位于最大化自动取色排除名单中。
pub fn is_excluded(exe: &str, exclude: &[String]) -> bool {
    let lower = exe.to_lowercase();
    exclude.iter().any(|e| {
        let e = e.trim().to_lowercase();
        !e.is_empty() && (lower.contains(&e) || exe.to_lowercase().contains(&e))
    })
}

/// 桌面壁纸采样调色板：用于生成桌面态统一不刺眼的顶部栏颜色及 Dock 明暗基调。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DesktopPalette {
    pub topbar_rgb: Rgb,
    pub overall_luma: f32,
}

impl DesktopPalette {
    /// 壁纸整体偏暗时返回 true（深色桌面应配沉稳深色顶栏与深色 Dock，避免刺眼纯白）。
    pub fn is_dark(&self) -> bool {
        self.overall_luma < 0.40
    }
}

/// 顶部栏桌面态背景条带（经多显示器壁纸几何映射、线性空间高斯模糊与 macOS Vibrancy 调色生成）。
#[derive(Clone, Debug)]
pub struct DesktopTopbarBackdrop {
    pub base_rgb: Rgb,
    pub dark_text: bool,
    pub strip_w: i32,
    pub strip_h: i32,
    pub strip_bgra: Vec<u32>,
}

impl DesktopTopbarBackdrop {
    /// 双线性平滑放大为顶部栏实际像素尺寸，供 `WM_PAINT` 直接高速拷贝。
    pub fn render_to_size(&self, w: i32, h: i32) -> Vec<u32> {
        let w = w.max(1);
        let h = h.max(1);
        let total = (w as usize).saturating_mul(h as usize);
        if self.strip_w <= 1 && self.strip_h <= 1 {
            let px = self.strip_bgra.first().copied().unwrap_or_else(|| pack_opaque_rgb(self.base_rgb));
            return vec![px; total];
        }
        let sw = self.strip_w.max(1);
        let sh = self.strip_h.max(1);
        if self.strip_bgra.len() < (sw as usize) * (sh as usize) {
            return vec![pack_opaque_rgb(self.base_rgb); total];
        }
        let mut x_lut = Vec::with_capacity(w as usize);
        for x in 0..w {
            let fx = (((x as f32 + 0.5) * sw as f32 / w as f32) - 0.5).clamp(0.0, (sw - 1) as f32);
            let x0 = fx.floor() as usize;
            let x1 = (x0 + 1).min((sw - 1) as usize);
            let wx1 = ((fx - x0 as f32) * 256.0).round() as u32;
            x_lut.push((x0, x1, 256 - wx1, wx1));
        }
        let mut out = vec![0u32; total];
        for y in 0..h {
            let fy = (((y as f32 + 0.5) * sh as f32 / h as f32) - 0.5).clamp(0.0, (sh - 1) as f32);
            let y0 = fy.floor() as usize;
            let y1 = (y0 + 1).min((sh - 1) as usize);
            let wy1 = ((fy - y0 as f32) * 256.0).round() as u32;
            let wy0 = 256 - wy1;
            let row0 = y0 * sw as usize;
            let row1 = y1 * sw as usize;
            let dst_row = y as usize * w as usize;
            for (x, &(x0, x1, wx0, wx1)) in x_lut.iter().enumerate() {
                let p00 = self.strip_bgra[row0 + x0];
                let p10 = self.strip_bgra[row0 + x1];
                let p01 = self.strip_bgra[row1 + x0];
                let p11 = self.strip_bgra[row1 + x1];
                // 保留完整的双线性权重，最后统一舍入，避免纯色壁纸缩放后出现暗纹。
                let w00 = wx0 * wy0;
                let w10 = wx1 * wy0;
                let w01 = wx0 * wy1;
                let w11 = wx1 * wy1;
                let channel = |shift: u32| {
                    let sample = |p: u32| (p >> shift) & 0xFF;
                    (sample(p00) * w00 + sample(p10) * w10 + sample(p01) * w01 + sample(p11) * w11 + 32768) >> 16
                };
                let (r, g, b) = (channel(16), channel(8), channel(0));
                out[dst_row + x] = 0xFF00_0000 | (r << 16) | (g << 8) | b;
            }
        }
        out
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WallpaperPosition {
    Center,
    Tile,
    Stretch,
    Fit,
    Fill,
    Span,
}

impl WallpaperPosition {
    fn from_win32(pos: DESKTOP_WALLPAPER_POSITION) -> Self {
        match pos {
            DWPOS_CENTER => Self::Center,
            DWPOS_TILE => Self::Tile,
            DWPOS_STRETCH => Self::Stretch,
            DWPOS_FIT => Self::Fit,
            DWPOS_SPAN => Self::Span,
            DWPOS_FILL => Self::Fill,
            _ => Self::Fill,
        }
    }
}

#[inline]
fn pack_opaque_rgb(c: Rgb) -> u32 {
    0xFF00_0000 | ((c.r as u32) << 16) | ((c.g as u32) << 8) | (c.b as u32)
}

#[inline]
fn srgb_to_linear(v: f32) -> f32 {
    let v = v.clamp(0.0, 1.0);
    if v <= 0.04045 {
        v / 12.92
    } else {
        ((v + 0.055) / 1.055).powf(2.4)
    }
}

#[inline]
fn linear_to_srgb(v: f32) -> f32 {
    let v = v.clamp(0.0, 1.0);
    if v <= 0.0031308 {
        v * 12.92
    } else {
        1.055 * v.powf(1.0 / 2.4) - 0.055
    }
}

#[inline]
fn rgb_to_linear(c: [f32; 3]) -> [f32; 3] {
    [srgb_to_linear(c[0]), srgb_to_linear(c[1]), srgb_to_linear(c[2])]
}

#[inline]
fn linear_luminance(lin: [f32; 3]) -> f32 {
    0.2126 * lin[0] + 0.7152 * lin[1] + 0.0722 * lin[2]
}

/// 色域保护饱和度增强：补偿高斯模糊带来的灰暗衰减，同时避免通道溢出偏色。
fn boost_vibrancy_srgb(srgb: [f32; 3], sat_boost: f32) -> [f32; 3] {
    let luma = 0.299 * srgb[0] + 0.587 * srgb[1] + 0.114 * srgb[2];
    let deltas = [srgb[0] - luma, srgb[1] - luma, srgb[2] - luma];
    let mut eff = sat_boost.max(1.0);
    for (&c, &d) in srgb.iter().zip(deltas.iter()) {
        if d > 1e-5 {
            eff = eff.min((1.0 - c) / d);
        } else if d < -1e-5 {
            eff = eff.min(c / (-d));
        }
    }
    eff = eff.max(1.0);
    [
        (luma + deltas[0] * eff).clamp(0.0, 1.0),
        (luma + deltas[1] * eff).clamp(0.0, 1.0),
        (luma + deltas[2] * eff).clamp(0.0, 1.0),
    ]
}

/// 将单调亮度压缩后的线性 RGB 安全拉回 [0, 1] 色域，同时保持目标相对亮度 `y_out` 严格不变。
fn fit_linear_gamut_preserving_luma(mut lin: [f32; 3], y_out: f32) -> [f32; 3] {
    let max_c = lin[0].max(lin[1]).max(lin[2]);
    if max_c > 1.0 && max_c > y_out + 1e-5 {
        let k = ((1.0 - y_out) / (max_c - y_out)).clamp(0.0, 1.0);
        for c in &mut lin {
            *c = y_out + (*c - y_out) * k;
        }
    }
    let min_c = lin[0].min(lin[1]).min(lin[2]);
    if min_c < 0.0 && y_out > min_c + 1e-5 {
        let k = (y_out / (y_out - min_c)).clamp(0.0, 1.0);
        for c in &mut lin {
            *c = y_out + (*c - y_out) * k;
        }
    }
    [lin[0].clamp(0.0, 1.0), lin[1].clamp(0.0, 1.0), lin[2].clamp(0.0, 1.0)]
}

/// 系统主题直接延续壁纸原色，仅在文字对比度不足时按线性亮度压暗或向白色提亮。
fn wallpaper_topbar_pixel(srgb: [f32; 3], dark_mode: bool) -> Rgb {
    let mut lin = rgb_to_linear(srgb);
    let y = linear_luminance(lin);
    // 给浅色字和深色字均预留至少 5.5:1 的对比度，包含 8 位通道舍入余量。
    if dark_mode && y > 0.12 {
        for c in &mut lin {
            *c *= 0.12 / y;
        }
    } else if !dark_mode && y < 0.30 {
        for c in &mut lin {
            *c += (1.0 - *c) * (0.30 - y) / (1.0 - y);
        }
    }
    let [r, g, b] = lin.map(|c| (linear_to_srgb(c) * 255.0).round() as u8);
    Rgb::new(r, g, b)
}

/// macOS Vibrancy 像素着色：
/// 保留壁纸真实色相与饱和度，深色背景适度提亮告别死黑，同时用平滑膝点曲线约束亮度以确保文字满足 WCAG 对比度。
pub fn vibrant_topbar_pixel(srgb: [f32; 3], avg_srgb: [f32; 3], dark_mode: bool) -> Rgb {
    let sat_boost = if dark_mode { 1.38 } else { 1.25 };
    let vib = boost_vibrancy_srgb(srgb, sat_boost);
    let lin = rgb_to_linear(vib);
    let y = linear_luminance(lin);

    // 构造带壁纸环境色调的磨砂基底，防止极暗像素放大色噪或出现纯黑空洞
    let avg_vib = boost_vibrancy_srgb(avg_srgb, 1.18);
    let avg_lin = rgb_to_linear(avg_vib);
    let avg_y = linear_luminance(avg_lin);
    let base_slate = if dark_mode {
        [0.92f32, 0.96, 1.10]
    } else {
        [0.97f32, 0.985, 1.02]
    };
    let ambient_unit = if avg_y > 0.002 {
        let inv = 1.0 / avg_y;
        [
            base_slate[0] * 0.55 + (avg_lin[0] * inv) * 0.45,
            base_slate[1] * 0.55 + (avg_lin[1] * inv) * 0.45,
            base_slate[2] * 0.55 + (avg_lin[2] * inv) * 0.45,
        ]
    } else {
        base_slate
    };

    let (y_out, chroma_t) = if dark_mode {
        // 深色玻璃：亮度严格限定在 [0.026, 0.105]，既告别 #191B22 死黑，又保证 #F5F5F7 文字 >= 6.4:1 对比度
        const DARK_FLOOR: f32 = 0.026;
        const DARK_CEIL: f32 = 0.105;
        let yo = DARK_FLOOR + (DARK_CEIL - DARK_FLOOR) * (y / (y + 0.16));
        (yo, (y / 0.015).clamp(0.0, 1.0))
    } else {
        // 浅色玻璃：亮度限定在 [0.47, 0.85]，清透保留天空/柔彩质感且保证 #1D1D1F 文字 >= 7.9:1 对比度（始终 > 0.45 阈值）
        const LIGHT_FLOOR: f32 = 0.47;
        const LIGHT_CEIL: f32 = 0.85;
        let yo = LIGHT_FLOOR + (LIGHT_CEIL - LIGHT_FLOOR) * (y / (y + 0.25));
        (yo, (y / 0.020).clamp(0.0, 1.0))
    };

    let unit = if y > 1e-4 {
        let inv = 1.0 / y;
        [
            ambient_unit[0] * (1.0 - chroma_t) + (lin[0] * inv) * chroma_t,
            ambient_unit[1] * (1.0 - chroma_t) + (lin[1] * inv) * chroma_t,
            ambient_unit[2] * (1.0 - chroma_t) + (lin[2] * inv) * chroma_t,
        ]
    } else {
        ambient_unit
    };
    let unit_y = linear_luminance(unit).max(1e-5);
    let scaled = [
        unit[0] * (y_out / unit_y),
        unit[1] * (y_out / unit_y),
        unit[2] * (y_out / unit_y),
    ];
    let fitted = fit_linear_gamut_preserving_luma(scaled, y_out);
    Rgb::new(
        (linear_to_srgb(fitted[0]) * 255.0).round().clamp(0.0, 255.0) as u8,
        (linear_to_srgb(fitted[1]) * 255.0).round().clamp(0.0, 255.0) as u8,
        (linear_to_srgb(fitted[2]) * 255.0).round().clamp(0.0, 255.0) as u8,
    )
}

/// 在线形 RGB 缓冲区上执行三遍可分离盒式模糊（等效高斯模糊，边缘夹紧防止黑边）。
fn separable_box_blur_3x(buf: &mut [[f32; 3]], w: usize, h: usize, rx: usize, ry: usize) {
    if w == 0 || h == 0 || buf.len() < w * h {
        return;
    }
    let mut tmp = vec![[0.0f32; 3]; w * h];
    let norm_x = 1.0 / (2 * rx + 1) as f32;
    let norm_y = 1.0 / (2 * ry + 1) as f32;
    for _ in 0..3 {
        // 水平模糊：buf -> tmp
        if rx > 0 {
            for y in 0..h {
                let row = y * w;
                let mut acc = [0.0f32; 3];
                for dx in -(rx as isize)..=(rx as isize) {
                    let sx = dx.clamp(0, w as isize - 1) as usize;
                    let p = buf[row + sx];
                    acc[0] += p[0];
                    acc[1] += p[1];
                    acc[2] += p[2];
                }
                tmp[row] = [acc[0] * norm_x, acc[1] * norm_x, acc[2] * norm_x];
                for x in 1..w {
                    let add_x = (x + rx).min(w - 1);
                    let sub_x = x.saturating_sub(rx + 1);
                    let pa = buf[row + add_x];
                    let ps = buf[row + sub_x];
                    acc[0] += pa[0] - ps[0];
                    acc[1] += pa[1] - ps[1];
                    acc[2] += pa[2] - ps[2];
                    tmp[row + x] = [acc[0] * norm_x, acc[1] * norm_x, acc[2] * norm_x];
                }
            }
        } else {
            tmp.copy_from_slice(&buf[..w * h]);
        }

        // 垂直模糊：tmp -> buf
        if ry > 0 {
            for x in 0..w {
                let mut acc = [0.0f32; 3];
                for dy in -(ry as isize)..=(ry as isize) {
                    let sy = dy.clamp(0, h as isize - 1) as usize;
                    let p = tmp[sy * w + x];
                    acc[0] += p[0];
                    acc[1] += p[1];
                    acc[2] += p[2];
                }
                buf[x] = [acc[0] * norm_y, acc[1] * norm_y, acc[2] * norm_y];
                for y in 1..h {
                    let add_y = (y + ry).min(h - 1);
                    let sub_y = y.saturating_sub(ry + 1);
                    let pa = tmp[add_y * w + x];
                    let ps = tmp[sub_y * w + x];
                    acc[0] += pa[0] - ps[0];
                    acc[1] += pa[1] - ps[1];
                    acc[2] += pa[2] - ps[2];
                    buf[y * w + x] = [acc[0] * norm_y, acc[1] * norm_y, acc[2] * norm_y];
                }
            }
        } else {
            buf[..w * h].copy_from_slice(&tmp);
        }
    }
}

#[derive(Clone, Copy)]
struct WallpaperLayout {
    mon_w: f32,
    mon_h: f32,
    virt_ox: f32,
    virt_oy: f32,
    virt_w: f32,
    virt_h: f32,
    orig_w: f32,
    orig_h: f32,
    pos: WallpaperPosition,
}

/// 将显示器内相对坐标 `(sx_rel, sy_rel)` 按 Windows 桌面壁纸铺设方式映射到归一化图像坐标 `(u, v)`。
fn map_monitor_strip_uv(sx_rel: f32, sy_rel: f32, l: &WallpaperLayout) -> Option<(f32, f32)> {
    if l.mon_w <= 0.0 || l.mon_h <= 0.0 || l.orig_w <= 0.0 || l.orig_h <= 0.0 {
        return None;
    }
    match l.pos {
        WallpaperPosition::Stretch => Some(((sx_rel / l.mon_w).clamp(0.0, 1.0), (sy_rel / l.mon_h).clamp(0.0, 1.0))),
        WallpaperPosition::Fill => {
            let scale = (l.mon_w / l.orig_w).max(l.mon_h / l.orig_h);
            let sw = l.orig_w * scale;
            let sh = l.orig_h * scale;
            let ox = (l.mon_w - sw) * 0.5;
            let oy = (l.mon_h - sh) * 0.5;
            Some((((sx_rel - ox) / sw).clamp(0.0, 1.0), ((sy_rel - oy) / sh).clamp(0.0, 1.0)))
        }
        WallpaperPosition::Fit => {
            let scale = (l.mon_w / l.orig_w).min(l.mon_h / l.orig_h);
            let sw = l.orig_w * scale;
            let sh = l.orig_h * scale;
            let ox = (l.mon_w - sw) * 0.5;
            let oy = (l.mon_h - sh) * 0.5;
            let u = (sx_rel - ox) / sw;
            let v = (sy_rel - oy) / sh;
            ((0.0..=1.0).contains(&u) && (0.0..=1.0).contains(&v)).then_some((u, v))
        }
        WallpaperPosition::Center => {
            let ox = (l.mon_w - l.orig_w) * 0.5;
            let oy = (l.mon_h - l.orig_h) * 0.5;
            let u = (sx_rel - ox) / l.orig_w;
            let v = (sy_rel - oy) / l.orig_h;
            ((0.0..=1.0).contains(&u) && (0.0..=1.0).contains(&v)).then_some((u, v))
        }
        WallpaperPosition::Tile => {
            let u = (sx_rel / l.orig_w).rem_euclid(1.0);
            let v = (sy_rel / l.orig_h).rem_euclid(1.0);
            Some((u, v))
        }
        WallpaperPosition::Span => {
            let vw = l.virt_w.max(l.mon_w);
            let vh = l.virt_h.max(l.mon_h);
            let scale = (vw / l.orig_w).max(vh / l.orig_h);
            let sw = l.orig_w * scale;
            let sh = l.orig_h * scale;
            let ox = (vw - sw) * 0.5;
            let oy = (vh - sh) * 0.5;
            let vx = l.virt_ox + sx_rel;
            let vy = l.virt_oy + sy_rel;
            Some((((vx - ox) / sw).clamp(0.0, 1.0), ((vy - oy) / sh).clamp(0.0, 1.0)))
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct MonitorStripKey {
    mon_rect: (i32, i32, i32, i32),
    virt_rect: (i32, i32, i32, i32),
    bar_h: i32,
    path: String,
    mtime: Option<SystemTime>,
    file_len: u64,
    pos: WallpaperPosition,
    bg_rgb: Rgb,
}

#[derive(Clone, Debug)]
struct CachedLinearStrip {
    key: MonitorStripKey,
    strip_w: i32,
    strip_h: i32,
    blurred_srgb: Vec<[f32; 3]>,
    avg_srgb: [f32; 3],
    strip_luma: f32,
}

struct CachedWallpaper {
    path: String,
    mtime: Option<SystemTime>,
    file_len: u64,
    palette: DesktopPalette,
}

#[derive(Clone, Debug)]
struct CachedDockBand {
    mon_rect: (i32, i32, i32, i32),
    virt_rect: (i32, i32, i32, i32),
    path: String,
    mtime: Option<SystemTime>,
    file_len: u64,
    pos: WallpaperPosition,
    bg_rgb: Rgb,
    band_top_rel: f32,
    band_h: f32,
    w: usize,
    h: usize,
    raw_lin: Vec<[f32; 3]>,
}

static WALLPAPER_CACHE: OnceLock<Mutex<Option<CachedWallpaper>>> = OnceLock::new();
static STRIP_CACHE: OnceLock<Mutex<Vec<CachedLinearStrip>>> = OnceLock::new();
static DOCK_BAND_CACHE: OnceLock<Mutex<Vec<CachedDockBand>>> = OnceLock::new();
static LAST_WALLPAPER_SIG: OnceLock<Mutex<u64>> = OnceLock::new();

/// 清空桌面壁纸采样与顶栏条带缓存（系统广播壁纸变更时调用）。
pub fn invalidate_wallpaper_cache() {
    if let Some(lock) = WALLPAPER_CACHE.get() {
        *lock.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
    if let Some(lock) = STRIP_CACHE.get() {
        lock.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }
    if let Some(lock) = DOCK_BAND_CACHE.get() {
        lock.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }
}

/// 根据壁纸顶部条带平均色与整体亮度生成和谐且不再死黑的桌面顶部栏配色。
pub fn harmonize_desktop_palette(top_avg: Rgb, overall_luma: f32) -> DesktopPalette {
    let luma = overall_luma.clamp(0.0, 1.0);
    let dark_mode = luma < 0.40;
    let avg_f = [
        top_avg.r as f32 / 255.0,
        top_avg.g as f32 / 255.0,
        top_avg.b as f32 / 255.0,
    ];
    let topbar_rgb = vibrant_topbar_pixel(avg_f, avg_f, dark_mode);
    DesktopPalette {
        topbar_rgb,
        overall_luma: luma,
    }
}

/// 读取当前 Windows 桌面壁纸路径；纯色桌面时返回空字符串。
fn current_wallpaper_path() -> String {
    let mut buf = [0u16; 520];
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETDESKWALLPAPER,
            buf.len() as u32,
            Some(buf.as_mut_ptr() as *mut _),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
        .is_ok()
    };
    if !ok {
        return String::new();
    }
    crate::win32::from_wide(&buf)
}

fn file_meta(path: &str) -> (Option<SystemTime>, u64) {
    if path.is_empty() {
        return (None, 0);
    }
    match std::fs::metadata(path) {
        Ok(m) => (m.modified().ok(), m.len()),
        Err(_) => (None, 0),
    }
}

fn sys_background_rgb() -> Rgb {
    let c = unsafe { GetSysColor(COLOR_BACKGROUND) };
    Rgb::new((c & 0xFF) as u8, ((c >> 8) & 0xFF) as u8, ((c >> 16) & 0xFF) as u8)
}

/// 查询目标显示器当前生效的壁纸路径、铺设方式与系统桌面背景底色。
fn query_monitor_wallpaper(mon_rect: RECT) -> (String, WallpaperPosition, Rgb) {
    let fallback_bg = sys_background_rgb();
    let fallback_path = current_wallpaper_path();
    unsafe {
        let com_hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        struct ComUninit(bool);
        impl Drop for ComUninit {
            fn drop(&mut self) {
                if self.0 {
                    unsafe { CoUninitialize() };
                }
            }
        }
        let _guard = ComUninit(com_hr.is_ok());

        let Ok(dw): windows::core::Result<IDesktopWallpaper> =
            CoCreateInstance(&DesktopWallpaper, None, CLSCTX_ALL)
        else {
            return (fallback_path, WallpaperPosition::Fill, fallback_bg);
        };
        let pos = dw
            .GetPosition()
            .map(WallpaperPosition::from_win32)
            .unwrap_or(WallpaperPosition::Fill);
        let bg_rgb = dw
            .GetBackgroundColor()
            .map(|c| Rgb::new((c.0 & 0xFF) as u8, ((c.0 >> 8) & 0xFF) as u8, ((c.0 >> 16) & 0xFF) as u8))
            .unwrap_or(fallback_bg);
        let count = dw.GetMonitorDevicePathCount().unwrap_or(0);
        for idx in 0..count {
            let Ok(id_pwstr) = dw.GetMonitorDevicePathAt(idx) else { continue };
            let rc = dw.GetMonitorRECT(PCWSTR(id_pwstr.0));
            let matched = rc.is_ok_and(|r| {
                r.left == mon_rect.left
                    && r.top == mon_rect.top
                    && r.right == mon_rect.right
                    && r.bottom == mon_rect.bottom
            });
            if matched {
                let wp = dw
                    .GetWallpaper(PCWSTR(id_pwstr.0))
                    .map(crate::win32::take_pwstr)
                    .unwrap_or_default();
                let _ = crate::win32::take_pwstr(id_pwstr);
                let final_path = if wp.is_empty() { fallback_path } else { wp };
                return (final_path, pos, bg_rgb);
            }
            let _ = crate::win32::take_pwstr(id_pwstr);
        }
        let global_wp = dw
            .GetWallpaper(PCWSTR::null())
            .map(crate::win32::take_pwstr)
            .unwrap_or_default();
        let final_path = if global_wp.is_empty() { fallback_path } else { global_wp };
        (final_path, pos, bg_rgb)
    }
}

fn virtual_desktop_rect(fallback: RECT) -> RECT {
    let mons = crate::win32::all_monitors();
    if mons.is_empty() {
        return fallback;
    }
    let mut r = mons[0].rect;
    for m in &mons[1..] {
        r.left = r.left.min(m.rect.left);
        r.top = r.top.min(m.rect.top);
        r.right = r.right.max(m.rect.right);
        r.bottom = r.bottom.max(m.rect.bottom);
    }
    r
}

/// 轻量检测当前壁纸文件签名是否发生变化（供 5s 定时校对幻灯片/Windows 聚焦自动换壁纸，无需解码图像）。
pub fn check_wallpaper_changed() -> bool {
    let path = current_wallpaper_path();
    let (mtime, len) = file_meta(&path);
    let bg = sys_background_rgb();
    let mut data = Vec::with_capacity(path.len() + 24);
    data.extend_from_slice(path.as_bytes());
    let secs = mtime
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    data.extend_from_slice(&secs.to_le_bytes());
    data.extend_from_slice(&len.to_le_bytes());
    data.extend_from_slice(&[bg.r, bg.g, bg.b]);
    let sig = crate::win32::fnv1a64(&data);
    let lock = LAST_WALLPAPER_SIG.get_or_init(|| Mutex::new(sig));
    let mut prev = lock.lock().unwrap_or_else(|e| e.into_inner());
    if *prev != sig {
        *prev = sig;
        invalidate_wallpaper_cache();
        return true;
    }
    false
}

/// 通过 WIC 将壁纸缩放到紧凑尺寸，输出 (缩略宽, 缩略高, 原图宽, 原图高, BGRA 像素)。
fn decode_scaled_wallpaper(path: &str, max_dim: u32) -> Option<(u32, u32, u32, u32, Vec<u8>)> {
    if path.is_empty() || !std::path::Path::new(path).is_file() {
        return None;
    }
    let wpath = crate::win32::wide(path);
    unsafe {
        // 兼容未初始化 COM 的测试/工作线程；若当前线程已以不同并发模型初始化则沿用现有套间
        let com_hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        struct ComUninit(bool);
        impl Drop for ComUninit {
            fn drop(&mut self) {
                if self.0 {
                    unsafe { CoUninitialize() };
                }
            }
        }
        let _guard = ComUninit(com_hr.is_ok());

        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
        let decoder = factory
            .CreateDecoderFromFilename(
                PCWSTR(wpath.as_ptr()),
                None,
                GENERIC_READ,
                WICDecodeMetadataCacheOnDemand,
            )
            .ok()?;
        let frame = decoder.GetFrame(0).ok()?;
        let mut orig_w = 0u32;
        let mut orig_h = 0u32;
        frame.GetSize(&mut orig_w, &mut orig_h).ok()?;
        if orig_w == 0 || orig_h == 0 {
            return None;
        }
        let long = orig_w.max(orig_h);
        let (sw, sh) = if long <= max_dim {
            (orig_w, orig_h)
        } else {
            let scale = max_dim as f32 / long as f32;
            (
                ((orig_w as f32 * scale).round() as u32).max(16),
                ((orig_h as f32 * scale).round() as u32).max(16),
            )
        };
        let scaler = factory.CreateBitmapScaler().ok()?;
        scaler
            .Initialize(&frame, sw, sh, WICBitmapInterpolationModeFant)
            .ok()?;
        let converter = factory.CreateFormatConverter().ok()?;
        converter
            .Initialize(
                &scaler,
                &GUID_WICPixelFormat32bppBGRA,
                WICBitmapDitherTypeNone,
                None,
                0.0,
                WICBitmapPaletteTypeCustom,
            )
            .ok()?;
        let mut px = vec![0u8; (sw * sh * 4) as usize];
        converter.CopyPixels(std::ptr::null(), sw * 4, &mut px).ok()?;
        Some((sw, sh, orig_w, orig_h, px))
    }
}

/// 在已解码的 BGRA 壁纸上按归一化 UV 做线性空间双线性采样。
fn sample_decoded_wallpaper_lin(img: &(u32, u32, u32, u32, Vec<u8>), u: f32, v: f32) -> [f32; 3] {
    let (sw, sh, _, _, ref px) = *img;
    let fx = (u * (sw - 1) as f32).clamp(0.0, (sw - 1) as f32);
    let fy = (v * (sh - 1) as f32).clamp(0.0, (sh - 1) as f32);
    let x0 = fx.floor() as usize;
    let y0 = fy.floor() as usize;
    let x1 = (x0 + 1).min(sw as usize - 1);
    let y1 = (y0 + 1).min(sh as usize - 1);
    let tx = fx - x0 as f32;
    let ty = fy - y0 as f32;
    let get = |x: usize, y: usize| -> [f32; 3] {
        let off = (y * sw as usize + x) * 4;
        rgb_to_linear([
            px[off + 2] as f32 / 255.0,
            px[off + 1] as f32 / 255.0,
            px[off] as f32 / 255.0,
        ])
    };
    let p00 = get(x0, y0);
    let p10 = get(x1, y0);
    let p01 = get(x0, y1);
    let p11 = get(x1, y1);
    let w00 = (1.0 - tx) * (1.0 - ty);
    let w10 = tx * (1.0 - ty);
    let w01 = (1.0 - tx) * ty;
    let w11 = tx * ty;
    [
        p00[0] * w00 + p10[0] * w10 + p01[0] * w01 + p11[0] * w11,
        p00[1] * w00 + p10[1] * w10 + p01[1] * w01 + p11[1] * w11,
        p00[2] * w00 + p10[2] * w10 + p01[2] * w01 + p11[2] * w11,
    ]
}

/// 构造显示器底部的壁纸铺设布局参数。
fn make_wallpaper_layout(
    mon_rect: RECT,
    virt_rect: RECT,
    orig_w: u32,
    orig_h: u32,
    pos: WallpaperPosition,
) -> WallpaperLayout {
    WallpaperLayout {
        mon_w: (mon_rect.right - mon_rect.left).max(1) as f32,
        mon_h: (mon_rect.bottom - mon_rect.top).max(1) as f32,
        virt_ox: (mon_rect.left - virt_rect.left) as f32,
        virt_oy: (mon_rect.top - virt_rect.top) as f32,
        virt_w: (virt_rect.right - virt_rect.left).max(1) as f32,
        virt_h: (virt_rect.bottom - virt_rect.top).max(1) as f32,
        orig_w: orig_w as f32,
        orig_h: orig_h as f32,
        pos,
    }
}

/// 从已解码壁纸中按屏幕几何映射截取顶部条带，并在线性 RGB 空间执行宽半径高斯模糊。
fn build_blurred_strip(
    img: Option<(u32, u32, u32, u32, Vec<u8>)>,
    mon_rect: RECT,
    virt_rect: RECT,
    bar_h: i32,
    pos: WallpaperPosition,
    bg_rgb: Rgb,
    key: MonitorStripKey,
) -> CachedLinearStrip {
    const STRIP_W: usize = 160;
    const STRIP_H: usize = 12;
    const BLUR_H: usize = 18;
    let bg_srgb = [bg_rgb.r as f32 / 255.0, bg_rgb.g as f32 / 255.0, bg_rgb.b as f32 / 255.0];
    let bg_lin = rgb_to_linear(bg_srgb);

    let Some(img) = img else {
        let luma = linear_luminance(bg_lin);
        return CachedLinearStrip {
            key,
            strip_w: STRIP_W as i32,
            strip_h: STRIP_H as i32,
            blurred_srgb: vec![bg_srgb; STRIP_W * STRIP_H],
            avg_srgb: bg_srgb,
            strip_luma: luma,
        };
    };

    let mon_w = (mon_rect.right - mon_rect.left).max(1) as f32;
    let mon_h = (mon_rect.bottom - mon_rect.top).max(1) as f32;
    let layout = make_wallpaper_layout(mon_rect, virt_rect, img.2, img.3, pos);
    let bar_hf = bar_h.max(12) as f32;

    // 多采样 y = 0..1.5*bar_h，让底部边界在垂直模糊时自然衔接到下方壁纸
    let mut lin_grid = vec![[0.0f32; 3]; STRIP_W * BLUR_H];
    for row in 0..BLUR_H {
        let sy_rel = ((row as f32 + 0.5) / STRIP_H as f32 * bar_hf).min(mon_h - 0.5);
        for col in 0..STRIP_W {
            let sx_rel = (col as f32 + 0.5) / STRIP_W as f32 * mon_w;
            let c = match map_monitor_strip_uv(sx_rel, sy_rel, &layout) {
                Some((u, v)) => sample_decoded_wallpaper_lin(&img, u, v),
                None => bg_lin,
            };
            lin_grid[row * STRIP_W + col] = c;
        }
    }

    // 小范围柔化纹理，避免亮区横向扩散到远处的暗色壁纸。
    separable_box_blur_3x(&mut lin_grid, STRIP_W, BLUR_H, 2, 1);

    let crop_len = STRIP_W * STRIP_H;
    let mut blurred_srgb = Vec::with_capacity(crop_len);
    let mut lumas = Vec::with_capacity(crop_len);
    let mut sum_lin = [0.0f64; 3];
    for &lin in &lin_grid[..crop_len] {
        sum_lin[0] += lin[0] as f64;
        sum_lin[1] += lin[1] as f64;
        sum_lin[2] += lin[2] as f64;
        lumas.push(linear_luminance(lin));
        blurred_srgb.push([
            linear_to_srgb(lin[0]),
            linear_to_srgb(lin[1]),
            linear_to_srgb(lin[2]),
        ]);
    }
    let avg_lin = [
        (sum_lin[0] / crop_len as f64) as f32,
        (sum_lin[1] / crop_len as f64) as f32,
        (sum_lin[2] / crop_len as f64) as f32,
    ];
    let avg_srgb = [
        linear_to_srgb(avg_lin[0]),
        linear_to_srgb(avg_lin[1]),
        linear_to_srgb(avg_lin[2]),
    ];
    lumas.sort_unstable_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let mean_luma = linear_luminance(avg_lin);
    let p75_luma = lumas[(lumas.len() * 3) / 4];
    let strip_luma = mean_luma * 0.65 + p75_luma * 0.35;

    CachedLinearStrip {
        key,
        strip_w: STRIP_W as i32,
        strip_h: STRIP_H as i32,
        blurred_srgb,
        avg_srgb,
        strip_luma,
    }
}

/// 获取指定显示器顶部栏的 macOS Vibrancy 壁纸背景条带（带缓存，切换透明度/主题时零 I/O）。
pub fn desktop_topbar_backdrop(
    mon_rect: RECT,
    bar_h: i32,
    theme: &str,
    opacity: f32,
    force_refresh: bool,
) -> DesktopTopbarBackdrop {
    let virt_rect = virtual_desktop_rect(mon_rect);
    let (path, pos, bg_rgb) = query_monitor_wallpaper(mon_rect);
    let (mtime, file_len) = file_meta(&path);
    let key = MonitorStripKey {
        mon_rect: (mon_rect.left, mon_rect.top, mon_rect.right, mon_rect.bottom),
        virt_rect: (virt_rect.left, virt_rect.top, virt_rect.right, virt_rect.bottom),
        bar_h: bar_h.max(12),
        path: path.clone(),
        mtime,
        file_len,
        pos,
        bg_rgb,
    };

    let cache = STRIP_CACHE.get_or_init(|| Mutex::new(Vec::new()));
    let cached = {
        let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        let existing = if !force_refresh {
            guard.iter().find(|c| c.key == key).cloned()
        } else {
            None
        };
        if let Some(hit) = existing {
            hit
        } else {
            drop(guard);
            let img = decode_scaled_wallpaper(&path, 320);
            let built = build_blurred_strip(img, mon_rect, virt_rect, bar_h, pos, bg_rgb, key.clone());
            let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
            guard.retain(|c| c.key.mon_rect != key.mon_rect);
            if guard.len() >= 8 {
                guard.remove(0);
            }
            guard.push(built.clone());
            built
        }
    };

    shade_desktop_strip(&cached, theme, opacity)
}

/// 依据壁纸条带亮度选取文字颜色，再按不透明度生成桌面态背景。
fn shade_desktop_strip(cached: &CachedLinearStrip, theme: &str, opacity: f32) -> DesktopTopbarBackdrop {
    // 两种文字对比度相近的亮度约为 0.19，避免中亮度壁纸被大幅压暗。
    let dark_mode = match theme {
        "dark" => true,
        "light" => false,
        _ => cached.strip_luma < 0.19,
    };

    // 自动主题按两种文字的可读性选择极性，显式主题仍沿用原有着色。
    let system = theme == "system";
    let colorize = |pixel| {
        if system {
            wallpaper_topbar_pixel(pixel, dark_mode)
        } else {
            vibrant_topbar_pixel(pixel, cached.avg_srgb, dark_mode)
        }
    };
    let base_rgb = colorize(cached.avg_srgb);

    // 依据用户不透明度平滑调节壁纸空间色彩透出度：0.55 通透最贴合壁纸，1.0 过渡到均匀单色
    let op = opacity.clamp(0.2, 1.0);
    let mut spatial_mix = if op >= 0.999 {
        0.0
    } else if system {
        // 默认不透明度 0.78 的 12 次方约为 0.05，仅混入 5% 均色，满值时保持纯色。
        1.0 - op.powi(12)
    } else {
        (1.0 - ((op - 0.55).max(0.0) / 0.45).powf(1.45)).clamp(0.0, 0.92)
    };
    // 强制浅/深主题与壁纸明暗相反时适度提升罩层均色比重，保持克制一体感
    let wallpaper_dark = cached.strip_luma < 0.36;
    if theme != "system" && dark_mode != wallpaper_dark {
        spatial_mix = spatial_mix.min(0.45);
    }

    let mut strip_bgra = Vec::with_capacity(cached.blurred_srgb.len());
    for &px_srgb in &cached.blurred_srgb {
        let final_rgb = if system {
            // 先混合再约束亮度，避免不同色相混合后文字对比度下降。
            let mixed = std::array::from_fn(|i| {
                cached.avg_srgb[i] + (px_srgb[i] - cached.avg_srgb[i]) * spatial_mix
            });
            colorize(mixed)
        } else {
            Rgb::lerp(base_rgb, colorize(px_srgb), spatial_mix)
        };
        strip_bgra.push(pack_opaque_rgb(final_rgb));
    }

    DesktopTopbarBackdrop {
        base_rgb,
        dark_text: !dark_mode,
        strip_w: cached.strip_w,
        strip_h: cached.strip_h,
        strip_bgra,
    }
}

/// 获取或构建显示器底部的缓存壁纸线性色带（280×44，约 147KB，Dock 扩缩或偏移变更零图像解码开销）。
fn cached_dock_wallpaper_band(mon_rect: RECT) -> CachedDockBand {
    const BAND_W: usize = 280;
    const BAND_H: usize = 44;
    let virt_rect = virtual_desktop_rect(mon_rect);
    let (path, pos, bg_rgb) = query_monitor_wallpaper(mon_rect);
    let (mtime, file_len) = file_meta(&path);
    let mon_key = (mon_rect.left, mon_rect.top, mon_rect.right, mon_rect.bottom);
    let virt_key = (virt_rect.left, virt_rect.top, virt_rect.right, virt_rect.bottom);

    let cache = DOCK_BAND_CACHE.get_or_init(|| Mutex::new(Vec::new()));
    {
        let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(hit) = guard.iter().find(|c| {
            c.mon_rect == mon_key
                && c.virt_rect == virt_key
                && c.path == path
                && c.mtime == mtime
                && c.file_len == file_len
                && c.pos == pos
                && c.bg_rgb == bg_rgb
        }) {
            return hit.clone();
        }
    }

    let mon_w = (mon_rect.right - mon_rect.left).max(1) as f32;
    let mon_h = (mon_rect.bottom - mon_rect.top).max(1) as f32;
    let band_h = (mon_h * 0.24).clamp(140.0, 280.0).min(mon_h);
    let band_top_rel = (mon_h - band_h).max(0.0);
    let bg_lin = rgb_to_linear([
        bg_rgb.r as f32 / 255.0,
        bg_rgb.g as f32 / 255.0,
        bg_rgb.b as f32 / 255.0,
    ]);
    let img = decode_scaled_wallpaper(&path, 384);
    let mut raw_lin = vec![bg_lin; BAND_W * BAND_H];
    if let Some(ref decoded) = img {
        let layout = make_wallpaper_layout(mon_rect, virt_rect, decoded.2, decoded.3, pos);
        for row in 0..BAND_H {
            let sy_rel = (band_top_rel + (row as f32 + 0.5) / BAND_H as f32 * band_h).min(mon_h - 0.5);
            for col in 0..BAND_W {
                let sx_rel = (col as f32 + 0.5) / BAND_W as f32 * mon_w;
                if let Some((u, v)) = map_monitor_strip_uv(sx_rel, sy_rel, &layout) {
                    raw_lin[row * BAND_W + col] = sample_decoded_wallpaper_lin(decoded, u, v);
                }
            }
        }
    }

    let built = CachedDockBand {
        mon_rect: mon_key,
        virt_rect: virt_key,
        path,
        mtime,
        file_len,
        pos,
        bg_rgb,
        band_top_rel,
        band_h,
        w: BAND_W,
        h: BAND_H,
        raw_lin,
    };
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    guard.retain(|c| c.mon_rect != mon_key);
    if guard.len() >= 4 {
        guard.remove(0);
    }
    guard.push(built.clone());
    built
}

/// 从缓存的显示器底部壁纸条带裁剪出指定屏幕矩形对应的线性 RGB 网格。
fn dock_wallpaper_zone_linear(mon_rect: RECT, zone_rect: RECT, gw: usize, gh: usize) -> Vec<[f32; 3]> {
    let band = cached_dock_wallpaper_band(mon_rect);
    let mon_w = (mon_rect.right - mon_rect.left).max(1) as f32;
    let zw = (zone_rect.right - zone_rect.left).max(1) as f32;
    let zh = (zone_rect.bottom - zone_rect.top).max(1) as f32;
    let mut out = Vec::with_capacity(gw * gh);
    for gy in 0..gh {
        let sy_rel = (zone_rect.top - mon_rect.top) as f32 + (gy as f32 + 0.5) / gh as f32 * zh;
        let v = ((sy_rel - band.band_top_rel) / band.band_h.max(1.0)).clamp(0.0, 1.0);
        let fy = v * (band.h - 1) as f32;
        let y0 = fy.floor() as usize;
        let y1 = (y0 + 1).min(band.h - 1);
        let ty = fy - y0 as f32;
        for gx in 0..gw {
            let sx_rel = (zone_rect.left - mon_rect.left) as f32 + (gx as f32 + 0.5) / gw as f32 * zw;
            let u = (sx_rel / mon_w).clamp(0.0, 1.0);
            let fx = u * (band.w - 1) as f32;
            let x0 = fx.floor() as usize;
            let x1 = (x0 + 1).min(band.w - 1);
            let tx = fx - x0 as f32;
            let p00 = band.raw_lin[y0 * band.w + x0];
            let p10 = band.raw_lin[y0 * band.w + x1];
            let p01 = band.raw_lin[y1 * band.w + x0];
            let p11 = band.raw_lin[y1 * band.w + x1];
            let w00 = (1.0 - tx) * (1.0 - ty);
            let w10 = tx * (1.0 - ty);
            let w01 = (1.0 - tx) * ty;
            let w11 = tx * ty;
            out.push([
                p00[0] * w00 + p10[0] * w10 + p01[0] * w01 + p11[0] * w11,
                p00[1] * w00 + p10[1] * w10 + p01[1] * w01 + p11[1] * w11,
                p00[2] * w00 + p10[2] * w10 + p01[2] * w01 + p11[2] * w11,
            ]);
        }
    }
    out
}

/// 为指定显示器 Dock 区域生成壁纸态液态玻璃条带（无抓屏、热路径零 I/O）。
pub fn dock_wallpaper_glass_strip(mon_rect: RECT, zone_rect: RECT) -> DockGlassStrip {
    let clamped = RECT {
        left: zone_rect.left.max(mon_rect.left),
        top: zone_rect.top.max(mon_rect.top),
        right: zone_rect.right.min(mon_rect.right),
        bottom: zone_rect.bottom.min(mon_rect.bottom),
    };
    let (gw, gh) = DockGlassStrip::target_grid_size(clamped);
    let lin = dock_wallpaper_zone_linear(mon_rect, clamped, gw, gh);
    build_dock_glass_from_linear(clamped, gw, gh, lin)
}

/// 通过 WIC 将壁纸缩放到 32×18 采样顶部均色与整图平均亮度。
fn sample_wallpaper_file(path: &str) -> Option<DesktopPalette> {
    let (sw, sh, _, _, px) = decode_scaled_wallpaper(path, 64)?;
    let mut luma_sum = 0.0f64;
    let mut top_r = 0u64;
    let mut top_g = 0u64;
    let mut top_b = 0u64;
    let mut top_cnt = 0u64;
    let top_rows = (sh / 4).max(2);
    for y in 0..sh {
        for x in 0..sw {
            let off = ((y * sw + x) * 4) as usize;
            let b = px[off];
            let g = px[off + 1];
            let r = px[off + 2];
            luma_sum += Rgb::new(r, g, b).luminance() as f64;
            if y < top_rows {
                top_r += r as u64;
                top_g += g as u64;
                top_b += b as u64;
                top_cnt += 1;
            }
        }
    }
    let overall_luma = (luma_sum / (sw * sh) as f64) as f32;
    let top_avg = if top_cnt > 0 {
        Rgb::new(
            (top_r / top_cnt) as u8,
            (top_g / top_cnt) as u8,
            (top_b / top_cnt) as u8,
        )
    } else {
        Rgb::new(0x28, 0x2B, 0x35)
    };
    Some(harmonize_desktop_palette(top_avg, overall_luma))
}

/// 纯色桌面或壁纸读取失败时，回退系统桌面背景色 `COLOR_BACKGROUND`。
fn solid_desktop_palette() -> DesktopPalette {
    let bg = sys_background_rgb();
    harmonize_desktop_palette(bg, bg.luminance())
}

/// 获取当前桌面壁纸调色板（按路径 + 修改时间 + 大小自动缓存，热路径零 I/O）。
pub fn desktop_wallpaper_palette(force_refresh: bool) -> DesktopPalette {
    let path = current_wallpaper_path();
    let (mtime, file_len) = file_meta(&path);
    let lock = WALLPAPER_CACHE.get_or_init(|| Mutex::new(None));
    if !force_refresh {
        let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cached) = guard.as_ref() {
            if cached.path == path && cached.mtime == mtime && cached.file_len == file_len {
                return cached.palette;
            }
        }
    }
    let palette = sample_wallpaper_file(&path).unwrap_or_else(solid_desktop_palette);
    *lock.lock().unwrap_or_else(|e| e.into_inner()) = Some(CachedWallpaper {
        path,
        mtime,
        file_len,
        palette,
    });
    palette
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn luminance_and_text_choice() {
        assert!(Rgb::new(255, 255, 255).use_dark_text());
        assert!(!Rgb::new(0x20, 0x20, 0x20).use_dark_text());
        let l = Rgb::lerp(Rgb::new(0, 0, 0), Rgb::new(200, 100, 50), 0.5);
        assert_eq!(l, Rgb::new(100, 50, 25));
    }

    #[test]
    fn exclude_list_matches_path() {
        let ex = vec!["code.exe".to_string()];
        assert!(is_excluded(r"C:\x\Code.EXE", &ex));
        assert!(!is_excluded(r"C:\x\notepad.exe", &ex));
    }

    #[test]
    fn desktop_palette_harmonizes_dark_and_light_wallpapers() {
        // 深色赛博朋克壁纸：应保留紫色氛围、告别纯黑死黑，且保持浅色字高可读性（>= WCAG AA）
        let dark = harmonize_desktop_palette(Rgb::new(160, 80, 220), 0.08);
        assert!(dark.is_dark());
        assert!(!dark.topbar_rgb.use_dark_text());
        assert!(dark.topbar_rgb.b > dark.topbar_rgb.r && dark.topbar_rgb.r > dark.topbar_rgb.g);
        assert!(dark.topbar_rgb.luminance() >= 0.03 && dark.topbar_rgb.luminance() <= 0.12);

        // 纯黑壁纸也应适度提亮为沉稳磨砂深灰，而不是死黑 #000
        let pitch_black = harmonize_desktop_palette(Rgb::new(0, 0, 0), 0.0);
        assert!(pitch_black.is_dark());
        assert!(pitch_black.topbar_rgb.r >= 35 && pitch_black.topbar_rgb.luminance() >= 0.02);

        // 浅色亮壁纸（柔和水彩不过曝，使用深色字）
        let light = harmonize_desktop_palette(Rgb::new(240, 245, 255), 0.78);
        assert!(!light.is_dark());
        assert!(light.topbar_rgb.use_dark_text());
        assert!(light.topbar_rgb.r < 245);

        // 实机壁纸采样不崩溃
        let live = desktop_wallpaper_palette(true);
        assert!((0.0..=1.0).contains(&live.overall_luma));
    }

    #[test]
    fn wallpaper_topbar_keeps_readable_colors_and_limits_glare() {
        // 暗色壁纸不再统一抬灰，浅色壁纸不再被压暗或增强饱和度。
        for (rgb, dark) in [([0, 0, 0], true), ([12, 16, 25], true), ([244, 223, 198], false)] {
            let pixel = wallpaper_topbar_pixel(rgb.map(|v| v as f32 / 255.0), dark);
            assert_eq!(pixel, Rgb::new(rgb[0], rgb[1], rgb[2]));
        }
        // 同一条带内的局部反差仍需保证文字可辨。
        let glare = wallpaper_topbar_pixel([1.0; 3], true);
        let shadow = wallpaper_topbar_pixel([0.0; 3], false);
        assert!((Rgb::new(245, 245, 247).luminance() + 0.05) / (glare.luminance() + 0.05) >= 5.5);
        assert!((shadow.luminance() + 0.05) / (Rgb::new(29, 29, 31).luminance() + 0.05) >= 5.5);
    }

    #[test]
    fn desktop_strip_preserves_local_color_and_solid_opacity() {
        // 用左右不同的暗色壁纸检查实际条带缩放及下沿颜色。
        let rect = RECT { left: 0, top: 0, right: 1920, bottom: 1200 };
        let key = MonitorStripKey {
            mon_rect: (0, 0, 1920, 1200), virt_rect: (0, 0, 1920, 1200),
            bar_h: 32, path: String::new(), mtime: None, file_len: 0,
            pos: WallpaperPosition::Fill, bg_rgb: Rgb::new(0, 0, 0),
        };
        let pixels = (0..320 * 200).flat_map(|i| {
            if i % 320 < 160 { [24, 16, 12, 255] } else { [28, 36, 64, 255] }
        }).collect();
        let img = (320, 200, 1920, 1200, pixels);
        let strip = build_blurred_strip(Some(img), rect, rect, 32, key.pos, key.bg_rgb, key);
        let bar = shade_desktop_strip(&strip, "system", 0.78);
        let frame = bar.render_to_size(1920, 32);
        assert!(!bar.dark_text);
        for (x, expected) in [(480, [12, 16, 24]), (1440, [64, 36, 28])] {
            let pixel = frame[31 * 1920 + x];
            for (shift, value) in [16, 8, 0].into_iter().zip(expected) {
                assert!((((pixel >> shift) & 255u32) as i32 - value).abs() <= 2);
            }
        }
        let solid = shade_desktop_strip(&strip, "system", 1.0);
        assert!(solid.render_to_size(1920, 32).iter().all(|&p| p == pack_opaque_rgb(solid.base_rgb)));
    }

    #[test]
    fn vibrant_topbar_preserves_contrast_and_wallpaper_hues() {
        let white_text_luma = Rgb::new(0xF5, 0xF5, 0xF7).luminance();
        let dark_text_luma = Rgb::new(0x1D, 0x1D, 0x1F).luminance();
        let contrast = |a: f32, b: f32| (a.max(b) + 0.05) / (a.min(b) + 0.05);

        // 赛博朋克左侧霓虹紫 + 右侧青蓝：分别保留各自色相，不发灰不发黑，且均达到 >= 5.5:1 对比度
        let avg = [0.22, 0.20, 0.38];
        let purple = vibrant_topbar_pixel([0.30, 0.16, 0.55], avg, true);
        let teal = vibrant_topbar_pixel([0.07, 0.20, 0.26], avg, true);
        let bright_glare = vibrant_topbar_pixel([0.95, 0.98, 1.0], avg, true);
        assert!(purple.b > purple.r && purple.r > purple.g);
        assert!(teal.b > teal.r && teal.g > teal.r);
        assert!(contrast(white_text_luma, purple.luminance()) >= 5.5);
        assert!(contrast(white_text_luma, teal.luminance()) >= 5.5);
        assert!(contrast(white_text_luma, bright_glare.luminance()) >= 5.5);

        // 浅色模式下遇到暗部像素也能提亮保持深色字高对比度
        let light_shadow = vibrant_topbar_pixel([0.04, 0.05, 0.08], [0.75, 0.80, 0.88], false);
        assert!(light_shadow.use_dark_text());
        assert!(contrast(light_shadow.luminance(), dark_text_luma) >= 6.5);

        // 实机壁纸条带生成（验证对比度与非空输出）
        let live_bd = desktop_topbar_backdrop(
            RECT { left: 0, top: 0, right: 1920, bottom: 1080 },
            30,
            "system",
            0.55,
            true,
        );
        assert_eq!(live_bd.strip_bgra.len(), (live_bd.strip_w * live_bd.strip_h) as usize);
        let fg_luma = if live_bd.dark_text { dark_text_luma } else { white_text_luma };
        assert!(contrast(live_bd.base_rgb.luminance(), fg_luma) >= 5.5);
    }

    #[test]
    fn box_blur_and_strip_mapping_preserve_zones() {
        // 左侧纯紫、右侧纯青图像，经横向高斯模糊后中间形成平滑过渡，首尾保持原色方向
        let w = 40usize;
        let h = 6usize;
        let mut grid = Vec::with_capacity(w * h);
        for _y in 0..h {
            for x in 0..w {
                grid.push(if x < w / 2 { [0.4, 0.1, 0.7] } else { [0.05, 0.35, 0.45] });
            }
        }
        separable_box_blur_3x(&mut grid, w, h, 4, 1);
        assert!(grid[0][2] > grid[0][1]);
        assert!(grid[w - 1][1] > grid[w - 1][0]);
        assert!(grid[w / 2][0] > grid[w - 1][0] && grid[w / 2][0] < grid[0][0]);

        // WallpaperPosition::Fit 在宽屏下左右留边返回 None，Fill 完整铺满返回 Some
        let fit_layout = WallpaperLayout {
            mon_w: 2560.0,
            mon_h: 1080.0,
            virt_ox: 0.0,
            virt_oy: 0.0,
            virt_w: 2560.0,
            virt_h: 1080.0,
            orig_w: 1000.0,
            orig_h: 1000.0,
            pos: WallpaperPosition::Fit,
        };
        let fill_layout = WallpaperLayout { pos: WallpaperPosition::Fill, ..fit_layout };
        assert!(map_monitor_strip_uv(2.0, 10.0, &fit_layout).is_none());
        assert!(map_monitor_strip_uv(2.0, 10.0, &fill_layout).is_some());

        // 条带放大渲染尺寸精确匹配且完全不透明
        let bd = DesktopTopbarBackdrop {
            base_rgb: Rgb::new(48, 36, 92),
            dark_text: false,
            strip_w: 4,
            strip_h: 2,
            strip_bgra: vec![0xFF50_2480; 8],
        };
        let rendered = bd.render_to_size(120, 30);
        assert_eq!(rendered.len(), 120 * 30);
        assert!(rendered.iter().all(|&px| (px >> 24) == 0xFF));
    }

    #[test]
    fn strip_sampling_skips_occluded_columns() {
        let w = 200i32;
        let h = 10i32;
        // 整条标题栏实际为浅白色，但右半区被深色浮窗遮挡；标记右半区为遮挡后应从左中未遮挡区得到白色
        let white_px = 0x00FF_FFFFu32;
        let dark_popup_px = 0x0018_1818u32;
        let mut slice = vec![white_px; (w * h) as usize];
        let mut visible = vec![true; w as usize];
        let split = (w as f32 * 0.60) as i32;
        for x in split..w {
            visible[x as usize] = false;
            for y in 0..h {
                slice[(y * w + x) as usize] = dark_popup_px;
            }
        }
        assert_eq!(
            extract_dominant_strip_color(&slice, w, h, &visible),
            Some(Rgb::new(255, 255, 255))
        );

        // 若整条条带均被浮窗完全遮挡，应返回 None 以触发 PrintWindow 回退而不是返回黑色
        let all_hidden = vec![false; w as usize];
        assert_eq!(extract_dominant_strip_color(&slice, w, h, &all_hidden), None);
        assert!(unsafe { point_belongs_to_window(HWND::default(), 0, 0) });
    }

    #[test]
    fn static_dock_shadow_has_stable_color() {
        // 模拟资源管理器阴影覆盖两侧取样区，每行灰阶各占相同数量的像素。
        let mut pixels: Vec<u32> = [80, 120, 160, 200, 240].into_iter()
            .flat_map(|v| std::iter::repeat_n(v * 0x010101, 22))
            .collect();
        for _ in 0..64 {
            let color = dominant_bgra_color(&pixels, 12);
            assert_eq!(color, Some(Rgb::new(160, 160, 160)));
            pixels.rotate_left(7);
        }
        // 背景真正改变后，仍然跟随新的主色。
        pixels.fill(0x202020);
        assert_eq!(dominant_bgra_color(&pixels, 12), Some(Rgb::new(32, 32, 32)));
    }

    #[test]
    fn dock_backdrop_harmonization_and_sampling() {
        // 1. 无背后窗口时严格按回退极性（Windows 系统主题 -> 壁纸）输出标准亮/暗银黑托盘
        let (d1, t1, _b1) = harmonize_dock_backdrop(None, true, false);
        assert!(!d1);
        assert!(t1.r > 210);
        let (d2, t2, _b2) = harmonize_dock_backdrop(None, false, true);
        assert!(d2);
        assert!(t2.r < 60);

        // 2. 背后为亮白/浅灰应用窗口时应自动切到浅色磨砂托盘
        let (d_light, tl, bl) = harmonize_dock_backdrop(Some(Rgb::new(245, 246, 248)), true, true);
        assert!(!d_light);
        assert!(tl.r > 220 && bl.r > 205);

        // 3. 背后为深色窗口时应切换深色曜石托盘
        let (d_dark, td, bd) = harmonize_dock_backdrop(Some(Rgb::new(26, 28, 34)), false, false);
        assert!(d_dark);
        assert!(td.r < 55 && bd.r < 40);

        // 4. 中灰滞回区（0.24..0.33，例如 #8C8C8C ≈ 0.26）保持原极性不闪烁
        let (d_keep_dark, _, _) = harmonize_dock_backdrop(Some(Rgb::new(0x8C, 0x8C, 0x8C)), true, false);
        assert!(d_keep_dark);
        let (d_keep_light, _, _) = harmonize_dock_backdrop(Some(Rgb::new(0x8C, 0x8C, 0x8C)), false, true);
        assert!(!d_keep_light);

        // 5. 纯色/复杂纹理样本颜色提取
        let bgra_white = vec![0x00F4_F6F8u32; 40];
        assert_eq!(dominant_bgra_color(&bgra_white, 12), Some(Rgb::new(0xF4, 0xF6, 0xF8)));
        // 复杂纹理（色彩分散但亮度偏亮）退化为中段均值仍稳定返回亮色
        let mixed: Vec<u32> = (0..30).map(|i| {
            let v = 210 + (i % 10) * 4;
            ((v as u32) << 16) | ((v as u32) << 8) | (v as u32)
        }).collect();
        let mixed_rgb = dominant_bgra_color(&mixed, 12).unwrap();
        assert!(mixed_rgb.r >= 210 && mixed_rgb.luminance() > 0.6);
        assert_eq!(dominant_bgra_color(&bgra_white[..5], 12), None);
    }

    #[test]
    fn dock_glass_strip_respects_memory_budget_and_preserves_spatial_gradient() {
        // 1. 降采样网格严格封顶（<= 480×64），确保单屏液态玻璃条带内存低于 ~240KB
        let (gw, gh) = DockGlassStrip::target_grid_size(RECT {
            left: 0,
            top: 900,
            right: 2560,
            bottom: 1080,
        });
        assert!(gw <= 480 && gh <= 64);
        assert_eq!(DockGlassStrip::target_grid_size(RECT { left: 0, top: 0, right: 800, bottom: 80 }), (400, 40));

        // 2. 降采样与双层预烘焙应保留左紫右青空间过渡且无零透明度空洞
        let sw = 200i32;
        let sh = 40i32;
        let mut src = Vec::with_capacity((sw * sh) as usize);
        for _y in 0..sh {
            for x in 0..sw {
                src.push(if x < sw / 2 { 0xFF90_30E0 } else { 0xFF10_B0D0 });
            }
        }
        let lin = downsample_bgra_to_linear(&src, sw, sh, 100, 20);
        let strip = build_dock_glass_from_linear(RECT { left: 0, top: 0, right: 200, bottom: 40 }, 100, 20, lin);
        assert_eq!(strip.blur_bgra.len(), 2000);
        assert_eq!(strip.refract_bgra.len(), 2000);
        let left_px = strip.blur_bgra[10 * 100 + 8];
        let right_px = strip.blur_bgra[10 * 100 + 92];
        assert!(((left_px >> 16) & 0xFF) > ((right_px >> 16) & 0xFF));
        assert!(((right_px >> 8) & 0xFF) > ((left_px >> 8) & 0xFF));
        assert!(strip.blur_bgra.iter().all(|&p| (p >> 24) == 0xFF));

        // 3. 实机壁纸液态玻璃条带生成在合理耗时内完成且尺寸非空
        let live = dock_wallpaper_glass_strip(
            RECT { left: 0, top: 0, right: 1920, bottom: 1080 },
            RECT { left: 460, top: 990, right: 1460, bottom: 1076 },
        );
        assert_eq!(live.w, 480);
        assert_eq!(live.h, 43);
        assert_eq!(live.blur_bgra.len(), (live.w * live.h) as usize);
    }

    #[test]
    fn always_visible_dock_uses_wallpaper_for_first_frame_and_refresh() {
        let screen = RECT { left: -1920, top: 0, right: 0, bottom: 1080 };
        let zone = RECT { left: -1460, top: 990, right: -460, bottom: 1076 };
        let wallpaper = dock_wallpaper_glass_strip(screen, zone);
        for visible in [false, true] {
            let source = DockBackdrop::for_mode("always", visible);
            assert!(source == DockBackdrop::Wallpaper);
            let (color, glass) = sample_dock_backdrop_bundle(
                zone, zone, zone, screen, source, true, None, (zone.left, zone.right),
            );
            assert!(color.is_none());
            let glass = glass.unwrap();
            assert_eq!(glass.blur_bgra, wallpaper.blur_bgra);
            assert_eq!(glass.refract_bgra, wallpaper.refract_bgra);
        }
        for mode in ["auto", "smart_maximized"] {
            assert!(DockBackdrop::for_mode(mode, false) == DockBackdrop::BeforeShow);
            assert!(DockBackdrop::for_mode(mode, true) == DockBackdrop::Visible);
        }
    }

    #[test]
    fn isolated_hit_cannot_replace_occluded_glass_gradient() {
        // 前景窗下沿挡住上方采样区，左右仍能看到后方应用及阴影。
        let (gw, gh) = (120, 32);
        let mut cols = vec![BackdropCol::Occluded; gw];
        let flank: Vec<_> = (0..gh).map(|y| Some([if y < 16 { 0.12 } else { 0.55 }; 3])).collect();
        let render = |cols: &[BackdropCol]| {
            let grid = compose_window_backdrop_linear(gw, gh, cols, &flank, &flank, [0.45; 3]);
            build_dock_glass_from_linear(RECT::default(), gw, gh, grid)
        };
        let stable = render(&cols);
        // 只有孤立列瞬时命中时，主体和折射层均不能切换到全宽横向插值。
        cols[gw / 2] = BackdropCol::Window([0.38; 3]);
        let transient = render(&cols);
        assert!(stable.blur_bgra == transient.blur_bgra);
        assert!(stable.refract_bgra == transient.refract_bgra);
        // 连续区域真正露出后应重新采纳窗口色。
        cols.fill(BackdropCol::Window([0.38; 3]));
        assert!(stable.blur_bgra != render(&cols).blur_bgra);
    }

    #[test]
    fn window_backdrop_reconstruction_never_leaks_wallpaper_when_occluded() {
        let gw = 60usize;
        let gh = 10usize;
        let white = [0.98f32, 0.98, 0.98];
        let dark = [0.08f32, 0.10, 0.14];

        // 1. 中央上方被浮窗(Occluded)遮挡、两侧命中白色 Chrome：中间应自动插值为纯净亮白
        let mut cols = vec![BackdropCol::Window(white); gw];
        for c in &mut cols[20..42] {
            *c = BackdropCol::Occluded;
        }
        let flanks = vec![Some(white); gh];
        let g1 = compose_window_backdrop_linear(gw, gh, &cols, &flanks, &flanks, white);
        assert!(g1.iter().all(|p| p[0] > 0.90 && p[1] > 0.90 && p[2] > 0.90));

        // 2. 上方 100% 被前景窗(如终端)遮挡，仅两侧翼命中白色应用：全局以应用主色铺底并渐入，不漏壁纸暗色
        let all_occluded = vec![BackdropCol::Occluded; gw];
        let g2 = compose_window_backdrop_linear(gw, gh, &all_occluded, &flanks, &flanks, white);
        assert!(g2.iter().all(|p| p[0] > 0.90));

        // 3. 左半边深色应用、右半边真实露出桌面暖橙壁纸（半屏混排）：左右分区各自保留原色
        let mut mixed_cols = Vec::with_capacity(gw);
        for x in 0..gw {
            if x < 26 {
                mixed_cols.push(BackdropCol::Window(dark));
            } else if x < 34 {
                mixed_cols.push(BackdropCol::Occluded);
            } else {
                mixed_cols.push(BackdropCol::Desktop([0.85, 0.35, 0.10]));
            }
        }
        let dark_flanks = vec![Some(dark); gh];
        let no_flanks = vec![None; gh];
        let g3 = compose_window_backdrop_linear(gw, gh, &mixed_cols, &dark_flanks, &no_flanks, dark);
        let left_px = g3[5 * gw + 4];
        let right_px = g3[5 * gw + gw - 4];
        assert!(left_px[0] < 0.20 && right_px[0] > 0.70 && right_px[0] > right_px[2]);
    }
}
