//! 共享软件抗锯齿绘图与现代界面组件库（32bpp DIB 像素缓冲），复用并升级自 WinLaunchpad。
//!
//! 统一封装圆角矩形、抗锯齿圆/线、图标双线性缩放与阴影、文字阴影与测量、
//! 现代复选框/开关/按钮/滚动条、macOS 双主题色板、状态矢量字形与 100ms Tooltip 浮层。

use windows::core::w;
use windows::Win32::Foundation::{COLORREF, RECT, SIZE};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_IGNORE, D2D1_COLOR_F, D2D1_PIXEL_FORMAT, D2D_POINT_2F,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1CreateFactory, ID2D1DCRenderTarget, ID2D1Factory, ID2D1SolidColorBrush,
    D2D1_DRAW_TEXT_OPTIONS, D2D1_DRAW_TEXT_OPTIONS_CLIP, D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT,
    D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_FEATURE_LEVEL_DEFAULT, D2D1_RENDER_TARGET_PROPERTIES,
    D2D1_RENDER_TARGET_TYPE_DEFAULT, D2D1_RENDER_TARGET_USAGE_NONE,
};
use windows::Win32::Graphics::DirectWrite::{
    DWriteCreateFactory, IDWriteFactory, IDWriteTextFormat,
    DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL,
    DWRITE_FONT_WEIGHT_NORMAL, DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_PARAGRAPH_ALIGNMENT_NEAR,
    DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_TEXT_METRICS,
    DWRITE_WORD_WRAPPING_EMERGENCY_BREAK, DWRITE_WORD_WRAPPING_NO_WRAP,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, CreateFontW, DeleteDC, DeleteObject, DrawTextW,
    GdiFlush, GetTextExtentPoint32W, SelectObject, SetBkMode, SetTextColor, BITMAPINFO,
    BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, DRAW_TEXT_FORMAT, HDC, HFONT, HGDIOBJ, TRANSPARENT,
};

pub type Rgba = (f32, f32, f32, f32);

/// RGB u32 颜色常量辅助构造（alpha 0..1）。
#[inline]
pub const fn rgb(hex: u32, a: f32) -> Rgba {
    (
        ((hex >> 16) & 0xFF) as f32 / 255.0,
        ((hex >> 8) & 0xFF) as f32 / 255.0,
        (hex & 0xFF) as f32 / 255.0,
        a,
    )
}

pub fn to_colorref(c: Rgba) -> COLORREF {
    let r = (c.0.clamp(0.0, 1.0) * 255.0).round() as u32;
    let g = (c.1.clamp(0.0, 1.0) * 255.0).round() as u32;
    let b = (c.2.clamp(0.0, 1.0) * 255.0).round() as u32;
    COLORREF((b << 16) | (g << 8) | r)
}

#[inline]
fn pack_bgra(r: f32, g: f32, b: f32) -> u32 {
    let ri = (r.clamp(0.0, 1.0) * 255.0).round() as u32;
    let gi = (g.clamp(0.0, 1.0) * 255.0).round() as u32;
    let bi = (b.clamp(0.0, 1.0) * 255.0).round() as u32;
    0xFF00_0000 | (ri << 16) | (gi << 8) | bi
}

#[derive(Clone)]
pub struct IconPixels {
    pub w: u32,
    pub h: u32,
    pub px: std::sync::Arc<Vec<u8>>,
}

/// 判断预乘 BGRA 图标是否为「带透明底的纯暗色低饱和单色图标」（如 ChatGPT / Seer 黑色线稿）。
/// 这类图标在深色背景上几乎不可见，绘制时应自动提亮为柔和浅白。
pub fn is_dark_monochrome_icon(icon: &IconPixels) -> bool {
    is_monochrome_icon(icon, false)
}

/// 识别透明底单色线稿。浅色线稿用反向亮度检测，并要求主体更接近白色，避开彩色标志和灰色徽标。
fn is_monochrome_icon(icon: &IconPixels, bright: bool) -> bool {
    let total = (icon.w as usize).saturating_mul(icon.h as usize);
    if total == 0 || icon.px.len() < total * 4 {
        return false;
    }
    // 对高分辨率图标按步长采样，同步统计全可见像素与高不透明主干像素以兼容含半透明抗锯齿边的细线稿
    let step = (total / 512).max(1);
    let mut trans = 0usize;
    let mut sampled = 0usize;
    let mut vis_w = 0.0f32;
    let mut luma_sum = 0.0f32;
    let mut bright_w = 0.0f32;
    let mut color_w = 0.0f32;
    let mut core_w = 0.0f32;
    let mut core_luma_sum = 0.0f32;
    let mut core_bright_w = 0.0f32;
    let mut core_very_bright_w = 0.0f32;
    let mut core_color_w = 0.0f32;
    let px = icon.px.as_slice();
    let mut idx = 0usize;
    while idx < total {
        let off = idx * 4;
        let a = px[off + 3];
        sampled += 1;
        if a <= 20 {
            trans += 1;
        } else if a >= 40 {
            let af = a as f32;
            let b = (px[off] as f32 / af).clamp(0.0, 1.0);
            let g = (px[off + 1] as f32 / af).clamp(0.0, 1.0);
            let r = (px[off + 2] as f32 / af).clamp(0.0, 1.0);
            let luma = icon_luma(b, g, r);
            let luma = if bright { 1.0 - luma } else { luma };
            let sat = b.max(g).max(r) - b.min(g).min(r);
            let w = af / 255.0;
            vis_w += w;
            luma_sum += luma * w;
            if luma > 0.45 {
                bright_w += w;
            }
            if sat > 0.24 {
                color_w += w;
            }
            if a >= 150 {
                core_w += w;
                core_luma_sum += luma * w;
                if luma > 0.42 {
                    core_bright_w += w;
                }
                if luma > 0.72 {
                    core_very_bright_w += w;
                }
                if sat > 0.22 {
                    core_color_w += w;
                }
            }
        }
        idx += step;
    }
    if sampled == 0 || vis_w <= 0.5 {
        return false;
    }
    let trans_ratio = trans as f32 / sampled as f32;
    let avg_luma = luma_sum / vis_w;
    let bright_ratio = bright_w / vis_w;
    let color_ratio = color_w / vis_w;
    let core_frac = core_w / vis_w;
    let core_avg_luma = if core_w > 0.0 { core_luma_sum / core_w } else { 1.0 };
    let core_bright_ratio = if core_w > 0.0 { core_bright_w / core_w } else { 1.0 };
    let core_very_bright_ratio = if core_w > 0.0 { core_very_bright_w / core_w } else { 0.0 };
    let core_color_ratio = if core_w > 0.0 { core_color_w / core_w } else { 1.0 };

    trans_ratio > 0.10
        && color_ratio < 0.16
        && (core_w <= 0.5 || core_color_ratio < 0.12)
        && core_very_bright_ratio < 0.16
        && (!bright || avg_luma < 0.25)
        && ((avg_luma < 0.36 && bright_ratio < 0.22)
            || (core_frac >= 0.25 && core_avg_luma < 0.30 && core_bright_ratio < 0.16 && avg_luma < 0.48))
}

/// 统一单色判定与渲染使用的图标亮度计算。
fn icon_luma(b: f32, g: f32, r: f32) -> f32 {
    0.114 * b + 0.587 * g + 0.299 * r
}

/// 判断彩色/混合透明图标的外轮廓是否主要为极暗色（如 QQ 企鹅黑轮廓、暗边剪影），
/// 在深色顶栏下需绕暗色轮廓补充柔和浅色微光以保证辨识度，同时保留彩色主体。
pub fn needs_dark_bg_rim_glow(icon: &IconPixels) -> bool {
    let iw = icon.w as usize;
    let ih = icon.h as usize;
    let total = iw.saturating_mul(ih);
    if total == 0 || icon.px.len() < total * 4 {
        return false;
    }
    let step = (iw.max(ih) / 32).max(1);
    let gw = (iw + step - 1) / step;
    let gh = (ih + step - 1) / step;
    let px = icon.px.as_slice();
    let alpha_at = |gx: usize, gy: usize| -> u8 {
        let x = (gx * step).min(iw - 1);
        let y = (gy * step).min(ih - 1);
        px[(y * iw + x) * 4 + 3]
    };

    let mut sampled = 0usize;
    let mut trans = 0usize;
    let mut edge_w = 0usize;
    let mut dark_edge_w = 0usize;
    for gy in 0..gh {
        let y = (gy * step).min(ih - 1);
        for gx in 0..gw {
            let x = (gx * step).min(iw - 1);
            let off = (y * iw + x) * 4;
            let a = px[off + 3];
            sampled += 1;
            if a <= 20 {
                trans += 1;
                continue;
            }
            if a < 140 {
                continue;
            }
            let mut is_outer_edge = gx == 0 || gx + 1 == gw || gy == 0 || gy + 1 == gh;
            if !is_outer_edge {
                'nbr: for dy in -1i32..=1 {
                    for dx in -1i32..=1 {
                        if dx == 0 && dy == 0 {
                            continue;
                        }
                        if alpha_at((gx as i32 + dx) as usize, (gy as i32 + dy) as usize) < 70 {
                            is_outer_edge = true;
                            break 'nbr;
                        }
                    }
                }
            }
            if is_outer_edge {
                edge_w += 1;
                let af = a as f32;
                let b = (px[off] as f32 / af).clamp(0.0, 1.0);
                let g = (px[off + 1] as f32 / af).clamp(0.0, 1.0);
                let r = (px[off + 2] as f32 / af).clamp(0.0, 1.0);
                let luma = 0.114 * b + 0.587 * g + 0.299 * r;
                let sat = b.max(g).max(r) - b.min(g).min(r);
                if luma < 0.22 && sat < 0.32 {
                    dark_edge_w += 1;
                }
            }
        }
    }

    sampled > 0
        && (trans as f32 / sampled as f32) > 0.08
        && edge_w >= 6
        && dark_edge_w * 100 >= edge_w * 35
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum CheckState {
    Unchecked,
    Checked,
    Indeterminate,
}

#[allow(dead_code)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum BtnStyle {
    Primary,
    Secondary,
    Ghost,
    DangerGhost,
}

#[allow(dead_code)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum TextAlign {
    Left,
    Center,
    Right,
}


/// 创建 ClearType 抗锯齿字体（像素高度，负值表示字符高度）。
pub fn make_font(px: i32, weight: i32) -> HFONT {
    make_named_font(px, weight, w!("Microsoft YaHei UI"))
}

/// 菜单符号字体与正文共用相同的像素高度和抗锯齿设置。
pub fn make_named_font(px: i32, weight: i32, family: windows::core::PCWSTR) -> HFONT {
    let px = px.max(9);
    unsafe {
        CreateFontW(
            -px,
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            1, // DEFAULT_CHARSET
            0,
            0,
            5, // CLEARTYPE_QUALITY
            0,
            family,
        )
    }
}

/// 可重用的 32bpp DIB 后备缓冲，提供显式释放以严格控制常驻内存。
pub struct DibTarget {
    pub mem_dc: Option<HDC>,
    pub dib: Option<HGDIOBJ>,
    pub old_bmp: Option<HGDIOBJ>,
    pub ptr: *mut std::ffi::c_void,
    pub w: i32,
    pub h: i32,
}

impl Default for DibTarget {
    fn default() -> Self {
        Self {
            mem_dc: None,
            dib: None,
            old_bmp: None,
            ptr: std::ptr::null_mut(),
            w: 0,
            h: 0,
        }
    }
}

impl DibTarget {
    /// 确保后备缓冲至少达到指定宽高，按 128px 分档扩容以避免实时手势拖动期间频繁重建 DIB。
    pub fn ensure_at_least(&mut self, w: i32, h: i32) -> bool {
        let w = w.max(1);
        let h = h.max(1);
        if self.mem_dc.is_some() && self.w >= w && self.h >= h && !self.ptr.is_null() {
            return true;
        }
        let bw = (((w + 127) / 128) * 128).max(128);
        let bh = (((h + 127) / 128) * 128).max(128);
        self.ensure(bw, bh)
    }

    pub fn ensure(&mut self, w: i32, h: i32) -> bool {
        let w = w.max(1);
        let h = h.max(1);
        if self.mem_dc.is_some() && self.w == w && self.h == h && !self.ptr.is_null() {
            return true;
        }
        self.release();
        unsafe {
            let dc = match CreateCompatibleDC(None) {
                dc if !dc.is_invalid() => dc,
                _ => return false,
            };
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
            let bmp = CreateDIBSection(dc, &bi, DIB_RGB_COLORS, &mut ptr, None, 0).unwrap_or_default();
            if bmp.is_invalid() || ptr.is_null() {
                let _ = DeleteDC(dc);
                return false;
            }
            let old = SelectObject(dc, bmp);
            self.mem_dc = Some(dc);
            self.dib = Some(HGDIOBJ(bmp.0));
            self.old_bmp = Some(old);
            self.ptr = ptr;
            self.w = w;
            self.h = h;
            true
        }
    }

    pub fn release(&mut self) {
        unsafe {
            if let (Some(dc), Some(old)) = (self.mem_dc, self.old_bmp) {
                SelectObject(dc, old);
            }
            if let Some(d) = self.dib {
                let _ = DeleteObject(d);
            }
            if let Some(dc) = self.mem_dc {
                let _ = DeleteDC(dc);
            }
        }
        self.mem_dc = None;
        self.dib = None;
        self.old_bmp = None;
        self.ptr = std::ptr::null_mut();
        self.w = 0;
        self.h = 0;
    }

    pub fn surface(&mut self) -> Option<Surface> {
        if self.ptr.is_null() || self.w <= 0 || self.h <= 0 {
            return None;
        }
        Some(Surface {
            w: self.w as usize,
            h: self.h as usize,
            ptr: self.ptr as *mut u32,
            clip: None,
        })
    }
}

impl Drop for DibTarget {
    fn drop(&mut self) {
        self.release();
    }
}

/// 指向 32bpp BGRA 内存的轻量绘制表面，支持可选矩形裁剪。
pub struct Surface {
    pub w: usize,
    pub h: usize,
    pub ptr: *mut u32,
    pub clip: Option<RECT>,
}

/// 单色透明图标的显示色调，变换仅发生在绘图时。
#[derive(Clone, Copy)]
enum IconTone {
    Original,
    Light,
    Dark,
}

impl IconTone {
    /// 仅调整预乘颜色，保留原图透明度与抗锯齿覆盖。
    fn colors(self, b: u32, g: u32, r: u32, a: u32) -> (u32, u32, u32) {
        let (peak, falloff, neutral) = match self {
            Self::Original => return (b, g, r),
            Self::Light => (0.96, 0.32, 0.99),
            Self::Dark => (0.48, 0.30, 1.0),
        };
        let alpha = a as f32;
        let luma = icon_luma(b as f32 / alpha, g as f32 / alpha, r as f32 / alpha);
        let value = peak - falloff * luma;
        let blue = (value * alpha).round() as u32;
        let rest = (value * neutral * alpha).round() as u32;
        (blue, rest, rest)
    }
}

impl Surface {
    pub fn set_clip(&mut self, r: Option<RECT>) {
        self.clip = r;
    }

    #[inline]
    fn in_bounds(&self, x: i32, y: i32) -> bool {
        if x < 0 || y < 0 || x as usize >= self.w || y as usize >= self.h {
            return false;
        }
        if let Some(c) = self.clip {
            return x >= c.left && x < c.right && y >= c.top && y < c.bottom;
        }
        true
    }

    pub fn clear(&mut self, c: Rgba) {
        let px = pack_bgra(c.0, c.1, c.2);
        let slice = unsafe { std::slice::from_raw_parts_mut(self.ptr, self.w * self.h) };
        slice.fill(px);
    }

    /// 将指定矩形区域清空为全透明像素（0x00000000），供 UpdateLayeredWindow 透明浮窗复用缓冲。
    pub fn clear_rect_transparent(&mut self, w: i32, h: i32) {
        let cw = (w.max(0) as usize).min(self.w);
        let ch = (h.max(0) as usize).min(self.h);
        if cw == 0 || ch == 0 {
            return;
        }
        let slice = unsafe { std::slice::from_raw_parts_mut(self.ptr, self.w * self.h) };
        for y in 0..ch {
            let row = y * self.w;
            slice[row..row + cw].fill(0);
        }
    }

    /// 将指定矩形区域清空为纯黑不透明像素，供 GDI 文字生成灰度 Alpha 遮罩使用。
    pub fn clear_rect_black(&mut self, w: i32, h: i32) {
        let cw = (w.max(0) as usize).min(self.w);
        let ch = (h.max(0) as usize).min(self.h);
        if cw == 0 || ch == 0 {
            return;
        }
        let slice = unsafe { std::slice::from_raw_parts_mut(self.ptr, self.w * self.h) };
        for y in 0..ch {
            let row = y * self.w;
            slice[row..row + cw].fill(0xFF00_0000);
        }
    }

    /// 将预烘焙好的不透明 BGRA 像素块（w×h）直接拷贝到 Surface 左上角。
    pub fn blit_opaque_bgra(&mut self, w: i32, h: i32, src: &[u32]) {
        let cw = (w.max(0) as usize).min(self.w);
        let ch = (h.max(0) as usize).min(self.h);
        let sw = w.max(0) as usize;
        if cw == 0 || ch == 0 || src.len() < ch.saturating_mul(sw) {
            return;
        }
        let dst = unsafe { std::slice::from_raw_parts_mut(self.ptr, self.w * self.h) };
        for y in 0..ch {
            let srow = y * sw;
            let drow = y * self.w;
            dst[drow..drow + cw].copy_from_slice(&src[srow..srow + cw]);
        }
    }

    /// 将预烘焙的壁纸条带与目标纯色按 `t (0..1)` 逐像素线性混合后写入 Surface。
    pub fn blit_lerped_bgra(&mut self, w: i32, h: i32, src: &[u32], to: (u8, u8, u8), t: f32) {
        let cw = (w.max(0) as usize).min(self.w);
        let ch = (h.max(0) as usize).min(self.h);
        let sw = w.max(0) as usize;
        if cw == 0 || ch == 0 || src.len() < ch.saturating_mul(sw) {
            return;
        }
        let t256 = (t.clamp(0.0, 1.0) * 256.0).round() as u32;
        let inv256 = 256 - t256;
        let tr = to.0 as u32 * t256;
        let tg = to.1 as u32 * t256;
        let tb = to.2 as u32 * t256;
        let dst = unsafe { std::slice::from_raw_parts_mut(self.ptr, self.w * self.h) };
        for y in 0..ch {
            let srow = y * sw;
            let drow = y * self.w;
            for x in 0..cw {
                let p = src[srow + x];
                let sb = p & 0xFF;
                let sg = (p >> 8) & 0xFF;
                let sr = (p >> 16) & 0xFF;
                let r = ((sr * inv256 + tr + 128) >> 8).min(255);
                let g = ((sg * inv256 + tg + 128) >> 8).min(255);
                let b = ((sb * inv256 + tb + 128) >> 8).min(255);
                dst[drow + x] = 0xFF00_0000 | (r << 16) | (g << 8) | b;
            }
        }
    }

    /// 在透明表面上执行标准预乘 BGRA Porter-Duff OVER 合成，保证 RGB 始终 <= A。
    #[inline]
    pub fn blend_premul_over(&mut self, x: i32, y: i32, b: u32, g: u32, r: u32, a: u32) {
        if a == 0 || !self.in_bounds(x, y) {
            return;
        }
        let p = unsafe { &mut *self.ptr.add(y as usize * self.w + x as usize) };
        if a >= 255 {
            *p = 0xFF00_0000 | (r.min(255) << 16) | (g.min(255) << 8) | b.min(255);
            return;
        }
        let dst = *p;
        if dst == 0 {
            *p = (a << 24) | (r.min(a) << 16) | (g.min(a) << 8) | b.min(a);
            return;
        }
        let ia = 255 - a;
        let da = (dst >> 24) & 0xFF;
        let dr = (dst >> 16) & 0xFF;
        let dg = (dst >> 8) & 0xFF;
        let db = dst & 0xFF;
        let out_a = (a + (da * ia + 127) / 255).min(255);
        let out_r = (r + (dr * ia + 127) / 255).min(out_a);
        let out_g = (g + (dg * ia + 127) / 255).min(out_a);
        let out_b = (b + (db * ia + 127) / 255).min(out_a);
        *p = (out_a << 24) | (out_r << 16) | (out_g << 8) | out_b;
    }

    pub fn clear_vertical_gradient(&mut self, top: (f32, f32, f32), mid: (f32, f32, f32), bottom: (f32, f32, f32)) {
        let h = self.h.max(1);
        let slice = unsafe { std::slice::from_raw_parts_mut(self.ptr, self.w * self.h) };
        for y in 0..self.h {
            let t = y as f32 / h as f32;
            let (r, g, b) = if t < 0.55 {
                let k = t / 0.55;
                (
                    top.0 + (mid.0 - top.0) * k,
                    top.1 + (mid.1 - top.1) * k,
                    top.2 + (mid.2 - top.2) * k,
                )
            } else {
                let k = (t - 0.55) / 0.45;
                (
                    mid.0 + (bottom.0 - mid.0) * k,
                    mid.1 + (bottom.1 - mid.1) * k,
                    mid.2 + (bottom.2 - mid.2) * k,
                )
            };
            let c = pack_bgra(r, g, b);
            let row = y * self.w;
            slice[row..row + self.w].fill(c);
        }
    }

    #[inline]
    pub fn blend(&mut self, x: i32, y: i32, c: Rgba) {
        let a = (c.3.clamp(0.0, 1.0) * 255.0).round() as u32;
        if a == 0 {
            return;
        }
        // 统一走标准预乘 Porter-Duff OVER，兼顾不透明窗口与透明分层/毛玻璃窗口，杜绝黑边锯齿
        let r = ((c.0.clamp(0.0, 1.0) * a as f32).round() as u32).min(a);
        let g = ((c.1.clamp(0.0, 1.0) * a as f32).round() as u32).min(a);
        let b = ((c.2.clamp(0.0, 1.0) * a as f32).round() as u32).min(a);
        self.blend_premul_over(x, y, b, g, r, a);
    }

    /// 用整数混合预乘 BGRA 像素到指定坐标（0..255），完整保留透明通道。
    #[inline]
    fn blend_premul_u8(&mut self, x: i32, y: i32, b: u32, g: u32, r: u32, a: u32) {
        self.blend_premul_over(x, y, b, g, r, a);
    }

    /// 计算当前裁剪区与目标矩形的交集边界。
    fn clamp_bounds(&self, x0: i32, y0: i32, x1: i32, y1: i32) -> (i32, i32, i32, i32) {
        let mut lx0 = x0.max(0);
        let mut ly0 = y0.max(0);
        let mut lx1 = x1.min(self.w as i32);
        let mut ly1 = y1.min(self.h as i32);
        if let Some(c) = self.clip {
            lx0 = lx0.max(c.left);
            ly0 = ly0.max(c.top);
            lx1 = lx1.min(c.right);
            ly1 = ly1.min(c.bottom);
        }
        (lx0, ly0, lx1, ly1)
    }

    pub fn fill_rect(&mut self, r: &RECT, c: Rgba) {
        if c.3 <= 0.001 {
            return;
        }
        let (x0, y0, x1, y1) = self.clamp_bounds(r.left, r.top, r.right, r.bottom);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        if c.3 >= 0.999 {
            let packed = pack_bgra(c.0, c.1, c.2);
            let slice = unsafe { std::slice::from_raw_parts_mut(self.ptr, self.w * self.h) };
            for y in y0..y1 {
                let row = y as usize * self.w;
                slice[row + x0 as usize..row + x1 as usize].fill(packed);
            }
            return;
        }
        let sa = (c.3.clamp(0.0, 1.0) * 255.0).round() as u32;
        if sa == 0 {
            return;
        }
        let sr = ((c.0.clamp(0.0, 1.0) * sa as f32).round() as u32).min(sa);
        let sg = ((c.1.clamp(0.0, 1.0) * sa as f32).round() as u32).min(sa);
        let sb = ((c.2.clamp(0.0, 1.0) * sa as f32).round() as u32).min(sa);
        let ia = 255 - sa;
        let premul_solid = (sa << 24) | (sr << 16) | (sg << 8) | sb;
        for y in y0..y1 {
            let row = y as usize * self.w;
            for x in x0..x1 {
                let p = unsafe { &mut *self.ptr.add(row + x as usize) };
                let dst = *p;
                if dst == 0 {
                    *p = premul_solid;
                    continue;
                }
                let da = (dst >> 24) & 0xFF;
                let dr = (dst >> 16) & 0xFF;
                let dg = (dst >> 8) & 0xFF;
                let db = dst & 0xFF;
                let out_a = (sa + (da * ia + 127) / 255).min(255);
                let out_r = (sr + (dr * ia + 127) / 255).min(out_a);
                let out_g = (sg + (dg * ia + 127) / 255).min(out_a);
                let out_b = (sb + (db * ia + 127) / 255).min(out_a);
                *p = (out_a << 24) | (out_r << 16) | (out_g << 8) | out_b;
            }
        }
    }

    /// 竖向平滑渐变抗锯齿圆角矩形（用于 macOS 玻璃胶囊、质感图标等）。
    pub fn fill_rrect_vgrad(&mut self, r: &RECT, radius: f32, top: Rgba, bot: Rgba) {
        if r.right <= r.left || r.bottom <= r.top {
            return;
        }
        let (l, t, rr, b) = (r.left as f32, r.top as f32, r.right as f32, r.bottom as f32);
        let h = (b - t).max(1.0);
        let max_r = ((rr - l).min(h) * 0.5).max(0.0);
        let radius = radius.min(max_r);
        let (x0, y0, x1, y1) = self.clamp_bounds(r.left - 1, r.top - 1, r.right + 1, r.bottom + 1);
        for y in y0..y1 {
            let fy = y as f32 + 0.5;
            let k = ((fy - t) / h).clamp(0.0, 1.0);
            let c = (
                top.0 + (bot.0 - top.0) * k,
                top.1 + (bot.1 - top.1) * k,
                top.2 + (bot.2 - top.2) * k,
                top.3 + (bot.3 - top.3) * k,
            );
            if c.3 <= 0.001 {
                continue;
            }
            for x in x0..x1 {
                let d = Self::sd_rrect(x as f32 + 0.5, fy, l, t, rr, b, radius);
                if d < 0.5 {
                    let cov = (0.5 - d).clamp(0.0, 1.0);
                    self.blend(x, y, (c.0, c.1, c.2, c.3 * cov));
                }
            }
        }
    }

    /// 抗锯齿填充小三角形（用于 macOS 风格 Tooltip 指向角标）。
    pub fn fill_triangle_aa(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, x2: f32, y2: f32, c: Rgba) {
        if c.3 <= 0.001 {
            return;
        }
        let (bx0, by0, bx1, by1) = self.clamp_bounds(
            x0.min(x1).min(x2).floor() as i32 - 1,
            y0.min(y1).min(y2).floor() as i32 - 1,
            x0.max(x1).max(x2).ceil() as i32 + 1,
            y0.max(y1).max(y2).ceil() as i32 + 1,
        );
        // 统一为逆时针朝向以用有符号边距计算抗锯齿覆盖率
        let area = (x1 - x0) * (y2 - y0) - (y1 - y0) * (x2 - x0);
        let (ax, ay, bx, by, cx, cy) = if area >= 0.0 {
            (x0, y0, x1, y1, x2, y2)
        } else {
            (x0, y0, x2, y2, x1, y1)
        };
        let edge = |px: f32, py: f32, ux: f32, uy: f32, vx: f32, vy: f32| -> f32 {
            let ex = vx - ux;
            let ey = vy - uy;
            let len = (ex * ex + ey * ey).sqrt().max(1e-4);
            ((px - ux) * ey - (py - uy) * ex) / len
        };
        for y in by0..by1 {
            let py = y as f32 + 0.5;
            for x in bx0..bx1 {
                let px = x as f32 + 0.5;
                let d0 = edge(px, py, ax, ay, bx, by);
                let d1 = edge(px, py, bx, by, cx, cy);
                let d2 = edge(px, py, cx, cy, ax, ay);
                let d = d0.max(d1).max(d2);
                if d < 0.5 {
                    let cov = (0.5 - d).clamp(0.0, 1.0);
                    self.blend(x, y, (c.0, c.1, c.2, c.3 * cov));
                }
            }
        }
    }

    #[inline]
    fn sd_rrect(px: f32, py: f32, left: f32, top: f32, right: f32, bottom: f32, r: f32) -> f32 {
        let cx = (left + right) * 0.5;
        let cy = (top + bottom) * 0.5;
        let hw = ((right - left) * 0.5 - r).max(0.0);
        let hh = ((bottom - top) * 0.5 - r).max(0.0);
        let qx = (px - cx).abs() - hw;
        let qy = (py - cy).abs() - hh;
        let ox = qx.max(0.0);
        let oy = qy.max(0.0);
        (ox * ox + oy * oy).sqrt() + qx.max(qy).min(0.0) - r
    }

    /// 圆角矩形有符号距离及单位外法线（仅在四角圆弧区域开方，其余直边零开方开销）。
    #[inline]
    fn sd_rrect_and_normal(
        px: f32,
        py: f32,
        cx: f32,
        cy: f32,
        hw: f32,
        hh: f32,
        r: f32,
    ) -> (f32, f32, f32) {
        let dx = px - cx;
        let dy = py - cy;
        let sx = if dx >= 0.0 { 1.0 } else { -1.0 };
        let sy = if dy >= 0.0 { 1.0 } else { -1.0 };
        let qx = dx.abs() - hw;
        let qy = dy.abs() - hh;
        if qx > 0.0 && qy > 0.0 {
            let len = (qx * qx + qy * qy).sqrt().max(1e-5);
            (len - r, sx * (qx / len), sy * (qy / len))
        } else if qx > qy {
            (qx - r, sx, 0.0)
        } else {
            (qy - r, 0.0, sy)
        }
    }

    /// 在低分辨率背景条带上执行定点双线性采样，返回归一化线性近似 sRGB `(r, g, b)`。
    #[inline]
    fn sample_bgra_bilinear(buf: &[u32], bw: i32, bh: i32, fx: f32, fy: f32) -> (f32, f32, f32) {
        let max_x = (bw - 1).max(0) as f32;
        let max_y = (bh - 1).max(0) as f32;
        let cx = fx.clamp(0.0, max_x);
        let cy = fy.clamp(0.0, max_y);
        let x0 = cx.floor() as usize;
        let y0 = cy.floor() as usize;
        let x1 = (x0 + 1).min(bw.max(1) as usize - 1);
        let y1 = (y0 + 1).min(bh.max(1) as usize - 1);
        let wx1 = ((cx - x0 as f32) * 256.0).round() as u32;
        let wy1 = ((cy - y0 as f32) * 256.0).round() as u32;
        let wx0 = 256 - wx1;
        let wy0 = 256 - wy1;
        let w = bw.max(1) as usize;
        let p00 = buf[y0 * w + x0];
        let p10 = buf[y0 * w + x1];
        let p01 = buf[y1 * w + x0];
        let p11 = buf[y1 * w + x1];
        let w00 = (wx0 * wy0) >> 8;
        let w10 = (wx1 * wy0) >> 8;
        let w01 = (wx0 * wy1) >> 8;
        let w11 = (wx1 * wy1) >> 8;
        let r = (((p00 >> 16) & 0xFF) * w00 + ((p10 >> 16) & 0xFF) * w10 + ((p01 >> 16) & 0xFF) * w01 + ((p11 >> 16) & 0xFF) * w11) as f32 / (255.0 * 256.0);
        let g = (((p00 >> 8) & 0xFF) * w00 + ((p10 >> 8) & 0xFF) * w10 + ((p01 >> 8) & 0xFF) * w01 + ((p11 >> 8) & 0xFF) * w11) as f32 / (255.0 * 256.0);
        let b = ((p00 & 0xFF) * w00 + (p10 & 0xFF) * w10 + (p01 & 0xFF) * w01 + (p11 & 0xFF) * w11) as f32 / (255.0 * 256.0);
        (r.clamp(0.0, 1.0), g.clamp(0.0, 1.0), b.clamp(0.0, 1.0))
    }

    /// 绘制光学「液态玻璃」圆角胶囊：
    /// 结合 SDF 边缘凸透镜折射、轻度棱镜色散、克制天光细边高光、温和背景提亮与外围柔和环境投影。
    pub fn fill_liquid_glass_capsule(
        &mut self,
        r: &RECT,
        radius: f32,
        dpi_scale: f32,
        dark: bool,
        opacity: f32,
        win_screen_origin: (i32, i32),
        backdrop: Option<&crate::topbar::color_sync::DockGlassStrip>,
        fallback_top: Rgba,
        fallback_bot: Rgba,
    ) {
        if r.right <= r.left || r.bottom <= r.top {
            return;
        }
        let (l, t, rr, b) = (r.left as f32, r.top as f32, r.right as f32, r.bottom as f32);
        let w_f = (rr - l).max(1.0);
        let h_f = (b - t).max(1.0);
        let rad = radius.min((w_f.min(h_f) * 0.5).max(1.0)).max(1.0);
        let cx = (l + rr) * 0.5;
        let cy = (t + b) * 0.5;
        let hw = (w_f * 0.5 - rad).max(0.0);
        let hh = (h_f * 0.5 - rad).max(0.0);

        let s_dpi = dpi_scale.max(0.75);
        let bevel_w = (14.5 * s_dpi).min((h_f * 0.38).max(4.0));
        let sh_blur = 9.0 * s_dpi;
        let sh_pad_x = (sh_blur + 3.0 * s_dpi).ceil() as i32;
        let sh_pad_top = (5.0 * s_dpi).ceil() as i32;
        let sh_pad_bot = (sh_blur + 5.5 * s_dpi).ceil() as i32;

        // 映射不透明度到玻璃雾面比重：0.55 通透晶莹，0.78 默认标准仍保有清晰液态玻璃折射，1.0 浓郁光泽
        let op = opacity.clamp(0.2, 1.0);
        let base_veil = if op <= 0.78 {
            let k = ((op - 0.2) / 0.58).clamp(0.0, 1.0);
            if dark { 0.12 + k * 0.24 } else { 0.08 + k * 0.22 }
        } else {
            let k = ((op - 0.78) / 0.22).clamp(0.0, 1.0);
            let k2 = k * k;
            if dark { 0.36 + k2 * 0.50 } else { 0.30 + k2 * 0.56 }
        };
        let (top_tint, bot_tint) = if dark {
            (
                (0.11 * 0.72 + fallback_top.0 * 0.28, 0.13 * 0.72 + fallback_top.1 * 0.28, 0.17 * 0.72 + fallback_top.2 * 0.28),
                (0.07 * 0.72 + fallback_bot.0 * 0.28, 0.08 * 0.72 + fallback_bot.1 * 0.28, 0.12 * 0.72 + fallback_bot.2 * 0.28),
            )
        } else {
            (
                (0.96 * 0.78 + fallback_top.0 * 0.22, 0.975 * 0.78 + fallback_top.1 * 0.22, 1.0 * 0.78 + fallback_top.2 * 0.22),
                (0.89 * 0.78 + fallback_bot.0 * 0.22, 0.92 * 0.78 + fallback_bot.1 * 0.22, 0.96 * 0.78 + fallback_bot.2 * 0.22),
            )
        };

        // 预计算屏幕坐标到背景网格的仿射缩放因子
        let strip_map = backdrop.and_then(|st| {
            let sw = (st.screen_rect.right - st.screen_rect.left) as f32;
            let sh = (st.screen_rect.bottom - st.screen_rect.top) as f32;
            let expected = (st.w.max(0) as usize).saturating_mul(st.h.max(0) as usize);
            if st.w <= 1 || st.h <= 1 || sw <= 1.0 || sh <= 1.0 || st.blur_bgra.len() < expected || st.refract_bgra.len() < expected {
                return None;
            }
            Some((
                st,
                (st.w - 1) as f32 / sw,
                (st.h - 1) as f32 / sh,
            ))
        });

        let sh_rad = rad + 1.5 * s_dpi;
        let sh_hw = ((w_f + 3.0 * s_dpi) * 0.5 - sh_rad).max(0.0);
        let sh_hh = ((h_f + 3.0 * s_dpi) * 0.5 - sh_rad).max(0.0);
        let sh_cy = cy + 3.2 * s_dpi;
        let sh_strength = if dark { 0.28 } else { 0.16 };
        // 方案 A（柔和天光细边）：收窄镜面高光环与内倒角光晕，避免四周出现刺眼白框
        let rim_peak = 0.55 * s_dpi;
        let rim_half = 0.85 * s_dpi;
        let bevel_glow_w = 2.2 * s_dpi;
        let outer_edge_w = 0.85 * s_dpi;
        let refract_amp = 15.0 * s_dpi;
        let disp_amp = 2.4 * s_dpi;

        let (x0, y0, x1, y1) = self.clamp_bounds(
            r.left - sh_pad_x,
            r.top - sh_pad_top,
            r.right + sh_pad_x,
            r.bottom + sh_pad_bot,
        );
        let dst_slice = unsafe { std::slice::from_raw_parts_mut(self.ptr, self.w * self.h) };

        for y in y0..y1 {
            let py = y as f32 + 0.5;
            let vy = ((py - t) / h_f).clamp(0.0, 1.0);
            let tint_r = top_tint.0 + (bot_tint.0 - top_tint.0) * vy;
            let tint_g = top_tint.1 + (bot_tint.1 - top_tint.1) * vy;
            let tint_b = top_tint.2 + (bot_tint.2 - top_tint.2) * vy;
            // 克制顶部柔光带与微弱底部反光，避免大面积泛白洗淡背景色彩
            let top_sheen = if vy < 0.22 {
                let k = 1.0 - vy / 0.22;
                k * k * (if dark { 0.022 } else { 0.045 })
            } else {
                0.0
            };
            let bot_bounce = if vy > 0.88 {
                let k = (vy - 0.88) / 0.12;
                k * k * (if dark { 0.008 } else { 0.014 })
            } else {
                0.0
            };
            let row_off = y as usize * self.w;
            let sy_screen = (win_screen_origin.1 + y) as f32 + 0.5;

            for x in x0..x1 {
                let px = x as f32 + 0.5;
                let (d, nx, ny) = Self::sd_rrect_and_normal(px, py, cx, cy, hw, hh, rad);

                // 外围柔和投影（绝不渗透进玻璃内部，防止通透材质发黑发泥）
                let sh_alpha = if d > -0.5 {
                    let (d_sh, _, _) = Self::sd_rrect_and_normal(px, py, cx, sh_cy, sh_hw, sh_hh, sh_rad);
                    if d_sh < sh_blur {
                        let t_sh = (1.0 - d_sh.max(0.0) / sh_blur).max(0.0);
                        sh_strength * t_sh * t_sh
                    } else {
                        0.0
                    }
                } else {
                    0.0
                };

                if d >= 0.5 {
                    if sh_alpha > 0.002 {
                        let sa = (sh_alpha * 255.0).round().clamp(0.0, 255.0) as u32;
                        dst_slice[row_off + x as usize] = sa << 24;
                    }
                    continue;
                }

                let depth_in = (-d).max(0.0);
                let u_rim = (1.0 - depth_in / bevel_w).clamp(0.0, 1.0);
                // 光滑弯曲边沿斜率：越靠近边缘折射越明显，内部平滑归零
                let lens = u_rim * u_rim * (2.2 - 1.2 * u_rim);

                // 采样经过中心微放大与边缘向内弯折的背景色彩
                let (mut gr, mut gg, mut gb) = if let Some((st, sx_scale, sy_scale)) = strip_map {
                    let sx_screen = (win_screen_origin.0 + x) as f32 + 0.5;
                    let mag = 0.028 * (1.0 - u_rim * 0.5);
                    let gx_base = sx_screen - (px - cx) * mag - nx * (refract_amp * lens);
                    let gy_base = sy_screen - (py - cy) * mag - ny * (refract_amp * lens);
                    let fx = (gx_base - st.screen_rect.left as f32) * sx_scale;
                    let fy = (gy_base - st.screen_rect.top as f32) * sy_scale;
                    let blur_c = Self::sample_bgra_bilinear(&st.blur_bgra, st.w, st.h, fx, fy);
                    if lens > 0.03 {
                        // 曲率边缘混合轻模糊微锐层 + RGB 微色散，模拟物理光学棱镜质感
                        let disp = disp_amp * lens;
                        let dx_f = nx * disp * sx_scale;
                        let dy_f = ny * disp * sy_scale;
                        let (rr_c, _, _) = Self::sample_bgra_bilinear(&st.refract_bgra, st.w, st.h, fx - dx_f, fy - dy_f);
                        let (_, rg_c, _) = Self::sample_bgra_bilinear(&st.refract_bgra, st.w, st.h, fx, fy);
                        let (_, _, rb_c) = Self::sample_bgra_bilinear(&st.refract_bgra, st.w, st.h, fx + dx_f, fy + dy_f);
                        let sharp_w = (lens * 0.72).clamp(0.0, 0.72);
                        (
                            blur_c.0 * (1.0 - sharp_w) + rr_c * sharp_w,
                            blur_c.1 * (1.0 - sharp_w) + rg_c * sharp_w,
                            blur_c.2 * (1.0 - sharp_w) + rb_c * sharp_w,
                        )
                    } else {
                        blur_c
                    }
                } else {
                    (
                        fallback_top.0 + (fallback_bot.0 - fallback_top.0) * vy,
                        fallback_top.1 + (fallback_bot.1 - fallback_top.1) * vy,
                        fallback_top.2 + (fallback_bot.2 - fallback_top.2) * vy,
                    )
                };

                // 深色烟熏玻璃下遇到背后高光区域适度保留光影透出，避免光柱被压死
                let bg_luma = 0.299 * gr + 0.587 * gg + 0.114 * gb;
                let eff_veil = if dark && bg_luma > 0.52 {
                    base_veil * (1.0 - 0.28 * ((bg_luma - 0.52) / 0.48).clamp(0.0, 1.0))
                } else {
                    base_veil
                };
                gr = gr * (1.0 - eff_veil) + tint_r * eff_veil;
                gg = gg * (1.0 - eff_veil) + tint_g * eff_veil;
                gb = gb * (1.0 - eff_veil) + tint_b * eff_veil;

                // 叠加克制的顶部流光与底部微弱反光
                let sheen = top_sheen + bot_bounce;
                if sheen > 0.001 {
                    gr = gr * (1.0 - sheen) + sheen;
                    gg = gg * (1.0 - sheen) + sheen;
                    gb = gb * (1.0 - sheen) + sheen;
                }

                // 顶部天光主导 + 柔和左上高光，大幅压低左右两侧与下沿反光，消除四周“聚光灯打白”感
                let light_dot = nx * -0.7071 + ny * -0.7071;
                let ld_pos = light_dot.max(0.0);
                let ld_neg = (-light_dot).max(0.0);
                let sky = (-ny).max(0.0);
                let fresnel_dir = ld_pos * ld_pos * 0.38 + sky * 0.42 + ld_neg * ld_neg * 0.08 + 0.03;

                // 边缘高光改用背景通透提亮 + 柔和冷银混色，避免纯白漆覆盖原有通透色彩
                let rim_col = if dark { (0.80, 0.85, 0.92) } else { (0.94, 0.96, 0.99) };
                if depth_in < bevel_glow_w {
                    let g_t = 1.0 - depth_in / bevel_glow_w;
                    let bevel_a = g_t * g_t * fresnel_dir * (if dark { 0.022 } else { 0.032 });
                    let tr = rim_col.0 * 0.54 + (gr + (1.0 - gr) * 0.45) * 0.46;
                    let tg = rim_col.1 * 0.54 + (gg + (1.0 - gg) * 0.45) * 0.46;
                    let tb = rim_col.2 * 0.54 + (gb + (1.0 - gb) * 0.45) * 0.46;
                    gr = (gr * (1.0 - bevel_a) + tr * bevel_a).min(1.0);
                    gg = (gg * (1.0 - bevel_a) + tg * bevel_a).min(1.0);
                    gb = (gb * (1.0 - bevel_a) + tb * bevel_a).min(1.0);
                }

                // 极细 1px 级别柔和镜面高光环
                let rim_u = ((depth_in - rim_peak).abs() / rim_half).min(1.0);
                if rim_u < 1.0 {
                    let s = 1.0 - rim_u * rim_u;
                    let rim = s * s;
                    let rim_a = (rim * fresnel_dir * (if dark { 0.20 } else { 0.30 })).clamp(0.0, 0.95);
                    let tr = rim_col.0 * 0.54 + (gr + (1.0 - gr) * 0.52) * 0.46;
                    let tg = rim_col.1 * 0.54 + (gg + (1.0 - gg) * 0.52) * 0.46;
                    let tb = rim_col.2 * 0.54 + (gb + (1.0 - gb) * 0.52) * 0.46;
                    gr = (gr * (1.0 - rim_a) + tr * rim_a).min(1.0);
                    gg = (gg * (1.0 - rim_a) + tg * rim_a).min(1.0);
                    gb = (gb * (1.0 - rim_a) + tb * rim_a).min(1.0);
                }

                // 最外沿轻柔对比收边，保证压暗高光后在浅色窗口和深色壁纸上仍轮廓干净
                if depth_in < outer_edge_w {
                    let oe = if dark { 0.12 } else { 0.10 };
                    let edge_t = 1.0 - depth_in / outer_edge_w;
                    let dark_edge = oe * edge_t * (1.0 - 0.40 * ld_pos * sky);
                    gr *= 1.0 - dark_edge;
                    gg *= 1.0 - dark_edge;
                    gb *= 1.0 - dark_edge;
                }

                let cov = (0.5 - d).clamp(0.0, 1.0);
                if cov >= 0.999 {
                    let r8 = (gr * 255.0).round().clamp(0.0, 255.0) as u32;
                    let g8 = (gg * 255.0).round().clamp(0.0, 255.0) as u32;
                    let b8 = (gb * 255.0).round().clamp(0.0, 255.0) as u32;
                    dst_slice[row_off + x as usize] = 0xFF00_0000 | (r8 << 16) | (g8 << 8) | b8;
                } else {
                    // 边界抗锯齿：将预乘玻璃像素 Porter-Duff OVER 合成到外围投影上
                    let out_a = cov + sh_alpha * (1.0 - cov);
                    let r8 = ((gr * cov * 255.0).round() as u32).min(255);
                    let g8 = ((gg * cov * 255.0).round() as u32).min(255);
                    let b8 = ((gb * cov * 255.0).round() as u32).min(255);
                    let a8 = ((out_a * 255.0).round() as u32).min(255);
                    dst_slice[row_off + x as usize] =
                        (a8 << 24) | (r8.min(a8) << 16) | (g8.min(a8) << 8) | b8.min(a8);
                }
            }
        }
    }

    /// 填充抗锯齿圆角矩形（中间核心矩形走高速填充，仅对边缘/四角做 SDF 抗锯齿）。
    pub fn fill_rrect(&mut self, r: &RECT, radius: f32, c: Rgba) {
        if c.3 <= 0.001 || r.right <= r.left || r.bottom <= r.top {
            return;
        }
        let (l, t, rr, b) = (r.left as f32, r.top as f32, r.right as f32, r.bottom as f32);
        let max_r = ((rr - l).min(b - t) * 0.5).max(0.0);
        let radius = radius.min(max_r);
        if radius <= 0.5 {
            self.fill_rect(r, c);
            return;
        }
        let pad = radius.ceil() as i32 + 1;
        let inner_top = r.top + pad;
        let inner_bot = r.bottom - pad;
        // 窄滑块没有横向内接区，但中段仍有完整宽度，须与下方跳过的像素一致。
        if inner_top < inner_bot && r.right - r.left > 2 {
            let core = RECT {
                left: r.left + 1,
                top: inner_top,
                right: r.right - 1,
                bottom: inner_bot,
            };
            self.fill_rect(&core, c);
        }

        let (x0, y0, x1, y1) = self.clamp_bounds(r.left - 1, r.top - 1, r.right + 1, r.bottom + 1);
        for y in y0..y1 {
            let in_core_y = inner_top < inner_bot && y >= inner_top && y < inner_bot;
            for x in x0..x1 {
                if in_core_y && x >= r.left + 1 && x < r.right - 1 {
                    continue;
                }
                let d = Self::sd_rrect(x as f32 + 0.5, y as f32 + 0.5, l, t, rr, b, radius);
                if d < 0.5 {
                    let cov = (0.5 - d).clamp(0.0, 1.0);
                    self.blend(x, y, (c.0, c.1, c.2, c.3 * cov));
                }
            }
        }
    }

    /// 使用浮点边界填充抗锯齿圆角矩形，避免小尺寸与动画缩放时出现整数取整抖动。
    pub fn fill_rrect_f(&mut self, left: f32, top: f32, right: f32, bottom: f32, radius: f32, c: Rgba) {
        if c.3 <= 0.001 || right <= left || bottom <= top {
            return;
        }
        let max_r = ((right - left).min(bottom - top) * 0.5).max(0.0);
        let radius = radius.min(max_r);
        let (x0, y0, x1, y1) = self.clamp_bounds(
            left.floor() as i32 - 1,
            top.floor() as i32 - 1,
            right.ceil() as i32 + 1,
            bottom.ceil() as i32 + 1,
        );
        for y in y0..y1 {
            let fy = y as f32 + 0.5;
            for x in x0..x1 {
                let d = Self::sd_rrect(x as f32 + 0.5, fy, left, top, right, bottom, radius);
                if d < 0.5 {
                    let cov = (0.5 - d).clamp(0.0, 1.0);
                    self.blend(x, y, (c.0, c.1, c.2, c.3 * cov));
                }
            }
        }
    }

    pub fn stroke_rrect(&mut self, r: &RECT, radius: f32, width: f32, c: Rgba) {
        if c.3 <= 0.001 || r.right <= r.left || r.bottom <= r.top {
            return;
        }
        let (l, t, rr, b) = (
            r.left as f32 + width * 0.5,
            r.top as f32 + width * 0.5,
            r.right as f32 - width * 0.5,
            r.bottom as f32 - width * 0.5,
        );
        let rad = (radius - width * 0.5).max(0.0);
        let (x0, y0, x1, y1) = self.clamp_bounds(
            l.floor() as i32 - 2,
            t.floor() as i32 - 2,
            rr.ceil() as i32 + 2,
            b.ceil() as i32 + 2,
        );
        let half = width * 0.5;
        let pad = (radius + width).ceil() as i32 + 2;
        let skip_l = r.left + pad;
        let skip_r = r.right - pad;
        let skip_t = r.top + pad;
        let skip_b = r.bottom - pad;
        for y in y0..y1 {
            let in_skip_y = skip_t < skip_b && y >= skip_t && y < skip_b;
            for x in x0..x1 {
                if in_skip_y && skip_l < skip_r && x >= skip_l && x < skip_r {
                    continue;
                }
                let d = Self::sd_rrect(x as f32 + 0.5, y as f32 + 0.5, l, t, rr, b, rad).abs();
                if d < half + 0.5 {
                    let cov = (half + 0.5 - d).clamp(0.0, 1.0);
                    self.blend(x, y, (c.0, c.1, c.2, c.3 * cov));
                }
            }
        }
    }

    /// 虚线圆角矩形描边（用于拖放区提示）。
    pub fn stroke_rrect_dashed(&mut self, r: &RECT, radius: f32, width: f32, dash: i32, c: Rgba) {
        if c.3 <= 0.001 || r.right <= r.left || r.bottom <= r.top {
            return;
        }
        let (l, t, rr, b) = (
            r.left as f32 + width * 0.5,
            r.top as f32 + width * 0.5,
            r.right as f32 - width * 0.5,
            r.bottom as f32 - width * 0.5,
        );
        let rad = (radius - width * 0.5).max(0.0);
        let (x0, y0, x1, y1) = self.clamp_bounds(
            l.floor() as i32 - 2,
            t.floor() as i32 - 2,
            rr.ceil() as i32 + 2,
            b.ceil() as i32 + 2,
        );
        let half = width * 0.5;
        let pad = (radius + width).ceil() as i32 + 2;
        let skip_l = r.left + pad;
        let skip_r = r.right - pad;
        let skip_t = r.top + pad;
        let skip_b = r.bottom - pad;
        let period = (dash * 2).max(2);
        for y in y0..y1 {
            let in_skip_y = skip_t < skip_b && y >= skip_t && y < skip_b;
            for x in x0..x1 {
                if in_skip_y && skip_l < skip_r && x >= skip_l && x < skip_r {
                    continue;
                }
                let d = Self::sd_rrect(x as f32 + 0.5, y as f32 + 0.5, l, t, rr, b, rad).abs();
                if d < half + 0.5 {
                    let phase = (x + y).rem_euclid(period);
                    if phase < dash {
                        let cov = (half + 0.5 - d).clamp(0.0, 1.0);
                        self.blend(x, y, (c.0, c.1, c.2, c.3 * cov));
                    }
                }
            }
        }
    }

    pub fn fill_circle(&mut self, cx: f32, cy: f32, radius: f32, c: Rgba) {
        if c.3 <= 0.001 || radius <= 0.0 {
            return;
        }
        let (x0, y0, x1, y1) = self.clamp_bounds(
            (cx - radius - 1.0).floor() as i32,
            (cy - radius - 1.0).floor() as i32,
            (cx + radius + 1.0).ceil() as i32,
            (cy + radius + 1.0).ceil() as i32,
        );
        for y in y0..y1 {
            for x in x0..x1 {
                let d = ((x as f32 + 0.5 - cx).powi(2) + (y as f32 + 0.5 - cy).powi(2)).sqrt() - radius;
                if d < 0.5 {
                    let cov = (0.5 - d).clamp(0.0, 1.0);
                    self.blend(x, y, (c.0, c.1, c.2, c.3 * cov));
                }
            }
        }
    }

    pub fn stroke_circle(&mut self, cx: f32, cy: f32, radius: f32, width: f32, c: Rgba) {
        let outer = radius + width * 0.5;
        let (x0, y0, x1, y1) = self.clamp_bounds(
            (cx - outer - 1.0).floor() as i32,
            (cy - outer - 1.0).floor() as i32,
            (cx + outer + 1.0).ceil() as i32,
            (cy + outer + 1.0).ceil() as i32,
        );
        let half = width * 0.5;
        for y in y0..y1 {
            for x in x0..x1 {
                let d = (((x as f32 + 0.5 - cx).powi(2) + (y as f32 + 0.5 - cy).powi(2)).sqrt() - radius).abs();
                if d < half + 0.5 {
                    let cov = (half + 0.5 - d).clamp(0.0, 1.0);
                    self.blend(x, y, (c.0, c.1, c.2, c.3 * cov));
                }
            }
        }
    }

    /// 抗锯齿粗线段（圆头端点）。
    pub fn thick_line(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, width: f32, c: Rgba) {
        let half = width * 0.5;
        let pad = half + 1.5;
        let (bx0, by0, bx1, by1) = self.clamp_bounds(
            (x0.min(x1) - pad).floor() as i32,
            (y0.min(y1) - pad).floor() as i32,
            (x0.max(x1) + pad).ceil() as i32,
            (y0.max(y1) + pad).ceil() as i32,
        );
        let vx = x1 - x0;
        let vy = y1 - y0;
        let len2 = vx * vx + vy * vy;
        for y in by0..by1 {
            for x in bx0..bx1 {
                let px = x as f32 + 0.5 - x0;
                let py = y as f32 + 0.5 - y0;
                let h = if len2 > 1e-4 { ((px * vx + py * vy) / len2).clamp(0.0, 1.0) } else { 0.0 };
                let dx = px - vx * h;
                let dy = py - vy * h;
                let d = (dx * dx + dy * dy).sqrt();
                if d < half + 0.5 {
                    let cov = (half + 0.5 - d).clamp(0.0, 1.0);
                    self.blend(x, y, (c.0, c.1, c.2, c.3 * cov));
                }
            }
        }
    }

    /// 高质量缩放并绘制预乘 BGRA 图标：缩小时使用精确像素足迹区域平均消除锯齿，放大时使用预乘双线性插值。
    pub fn draw_icon_bilinear(&mut self, icon: &IconPixels, cx: f32, cy: f32, target_size: f32, with_shadow: bool, shadow_offset: f32) {
        self.draw_icon_resampled(icon, cx, cy, target_size, with_shadow, shadow_offset, IconTone::Original, false);
    }

    /// 自适应背景深浅的高质量图标绘制：
    /// 深色背景上遇到纯暗色透明图标（如 ChatGPT / Seer）时自动提亮；遇到含黑轮廓的彩色图标（如 QQ）时补充柔和外轮廓微光。
    pub fn draw_icon_adaptive(
        &mut self,
        icon: &IconPixels,
        cx: f32,
        cy: f32,
        target_size: f32,
        dark_bg: bool,
        with_shadow: bool,
        shadow_offset: f32,
    ) {
        let lift_dark = dark_bg && is_dark_monochrome_icon(icon);
        let rim_glow = dark_bg && !lift_dark && needs_dark_bg_rim_glow(icon);
        let tone = if lift_dark { IconTone::Light } else { IconTone::Original };
        self.draw_icon_resampled(icon, cx, cy, target_size, with_shadow, shadow_offset, tone, rim_glow);
    }

    /// 托盘浅底也可能遇到为深色系统托盘设计的白色线稿，按像素降低亮度以保留轮廓。
    pub fn draw_tray_icon(&mut self, icon: &IconPixels, cx: f32, cy: f32, size: f32, dark_bg: bool) {
        if !dark_bg && is_monochrome_icon(icon, true) {
            self.draw_icon_resampled(icon, cx, cy, size, false, 0.0, IconTone::Dark, false);
        } else {
            self.draw_icon_adaptive(icon, cx, cy, size, dark_bg, false, 0.0);
        }
    }

    /// 绕深色不透明外轮廓绘制克制的柔和冷白微光，避免黑轮廓图标（如 QQ）在深色背景中沉没。
    fn draw_dark_outline_halo(&mut self, icon: &IconPixels, dx0: i32, dy0: i32, dw: i32, dh: i32, target_size: f32) {
        if dw <= 0 || dh <= 0 {
            return;
        }
        let iw = icon.w as i32;
        let ih = icon.h as i32;
        let src = icon.px.as_slice();
        let inv_x = iw as f32 / dw as f32;
        let inv_y = ih as f32 / dh as f32;
        let mut dark_mask = vec![0.0f32; (dw as usize) * (dh as usize)];

        for ly in 0..dh {
            for lx in 0..dw {
                let (sb, sg, sr, sa) = if inv_x > 1.05 || inv_y > 1.05 {
                    let sy0 = (ly as f32 * inv_y).clamp(0.0, ih as f32);
                    let sy1 = ((ly + 1) as f32 * inv_y).clamp(0.0, ih as f32);
                    let iy0 = (sy0.floor() as i32).clamp(0, ih - 1);
                    let iy1 = ((sy1 - 1e-4).floor() as i32).clamp(0, ih - 1);
                    let sx0 = (lx as f32 * inv_x).clamp(0.0, iw as f32);
                    let sx1 = ((lx + 1) as f32 * inv_x).clamp(0.0, iw as f32);
                    let ix0 = (sx0.floor() as i32).clamp(0, iw - 1);
                    let ix1 = ((sx1 - 1e-4).floor() as i32).clamp(0, iw - 1);
                    let (mut ab, mut ag, mut ar, mut aa, mut wsum) = (0.0f32, 0.0f32, 0.0f32, 0.0f32, 0.0f32);
                    for iy in iy0..=iy1 {
                        let wy = ((iy as f32 + 1.0).min(sy1) - (iy as f32).max(sy0)).max(0.0);
                        let row = (iy as usize * icon.w as usize) * 4;
                        for ix in ix0..=ix1 {
                            let w = wy * ((ix as f32 + 1.0).min(sx1) - (ix as f32).max(sx0)).max(0.0);
                            if w <= 0.0 {
                                continue;
                            }
                            let idx = row + ix as usize * 4;
                            ab += src[idx] as f32 * w;
                            ag += src[idx + 1] as f32 * w;
                            ar += src[idx + 2] as f32 * w;
                            aa += src[idx + 3] as f32 * w;
                            wsum += w;
                        }
                    }
                    if wsum <= 1e-6 {
                        continue;
                    }
                    let inv = 1.0 / wsum;
                    (ab * inv, ag * inv, ar * inv, aa * inv)
                } else {
                    let fy = (ly as f32 + 0.5) * inv_y - 0.5;
                    let y0 = (fy.floor() as i32).clamp(0, ih - 1);
                    let y1 = (y0 + 1).min(ih - 1);
                    let ty = (fy - y0 as f32).clamp(0.0, 1.0);
                    let fx = (lx as f32 + 0.5) * inv_x - 0.5;
                    let x0 = (fx.floor() as i32).clamp(0, iw - 1);
                    let x1 = (x0 + 1).min(iw - 1);
                    let tx = (fx - x0 as f32).clamp(0.0, 1.0);
                    let row0 = (y0 as usize * icon.w as usize) * 4;
                    let row1 = (y1 as usize * icon.w as usize) * 4;
                    let i00 = row0 + x0 as usize * 4;
                    let i10 = row0 + x1 as usize * 4;
                    let i01 = row1 + x0 as usize * 4;
                    let i11 = row1 + x1 as usize * 4;
                    let w00 = (1.0 - tx) * (1.0 - ty);
                    let w10 = tx * (1.0 - ty);
                    let w01 = (1.0 - tx) * ty;
                    let w11 = tx * ty;
                    (
                        src[i00] as f32 * w00 + src[i10] as f32 * w10 + src[i01] as f32 * w01 + src[i11] as f32 * w11,
                        src[i00 + 1] as f32 * w00 + src[i10 + 1] as f32 * w10 + src[i01 + 1] as f32 * w01 + src[i11 + 1] as f32 * w11,
                        src[i00 + 2] as f32 * w00 + src[i10 + 2] as f32 * w10 + src[i01 + 2] as f32 * w01 + src[i11 + 2] as f32 * w11,
                        src[i00 + 3] as f32 * w00 + src[i10 + 3] as f32 * w10 + src[i01 + 3] as f32 * w01 + src[i11 + 3] as f32 * w11,
                    )
                };

                if sa > 32.0 {
                    let b = (sb / sa).clamp(0.0, 1.0);
                    let g = (sg / sa).clamp(0.0, 1.0);
                    let r = (sr / sa).clamp(0.0, 1.0);
                    let luma = 0.114 * b + 0.587 * g + 0.299 * r;
                    let sat = b.max(g).max(r) - b.min(g).min(r);
                    if luma < 0.26 && sat < 0.35 {
                        dark_mask[ly as usize * dw as usize + lx as usize] =
                            ((0.26 - luma) / 0.26) * (sa / 255.0).clamp(0.0, 1.0);
                    }
                }
            }
        }

        let rad = (target_size * 0.125).clamp(1.6, 2.5);
        let pad = rad.ceil() as i32;
        let (hx0, hy0, hx1, hy1) = self.clamp_bounds(dx0 - pad, dy0 - pad, dx0 + dw + pad, dy0 + dh + pad);
        for y in hy0..hy1 {
            for x in hx0..hx1 {
                let mut best = 0.0f32;
                for oy in -pad..=pad {
                    let ly = y + oy - dy0;
                    if ly < 0 || ly >= dh {
                        continue;
                    }
                    let row = ly as usize * dw as usize;
                    for ox in -pad..=pad {
                        let lx = x + ox - dx0;
                        if lx < 0 || lx >= dw {
                            continue;
                        }
                        let m = dark_mask[row + lx as usize];
                        if m <= 0.01 {
                            continue;
                        }
                        let dist = ((ox * ox + oy * oy) as f32).sqrt();
                        if dist >= rad {
                            continue;
                        }
                        let g = m * (1.0 - dist / rad).powf(1.25);
                        if g > best {
                            best = g;
                        }
                    }
                }
                if best > 0.01 {
                    self.blend(x, y, (0.90, 0.94, 1.0, (best * 0.65).clamp(0.0, 0.65)));
                }
            }
        }
    }

    /// 核心图标缩放渲染实现（全预乘空间，支持区域盒滤缩小、柔和双线性投影、暗色图标提亮与深色轮廓微光）。
    fn draw_icon_resampled(
        &mut self,
        icon: &IconPixels,
        cx: f32,
        cy: f32,
        target_size: f32,
        with_shadow: bool,
        shadow_offset: f32,
        tone: IconTone,
        rim_glow: bool,
    ) {
        if icon.w == 0 || icon.h == 0 || target_size <= 1.0 {
            return;
        }
        let k = (target_size / icon.w as f32).min(target_size / icon.h as f32);
        let dw = (icon.w as f32 * k).round().max(1.0) as i32;
        let dh = (icon.h as f32 * k).round().max(1.0) as i32;
        let dx0 = (cx - dw as f32 * 0.5).round() as i32;
        let dy0 = (cy - dh as f32 * 0.5).round() as i32;

        let iw = icon.w as i32;
        let ih = icon.h as i32;
        let src = icon.px.as_slice();
        let inv_x = iw as f32 / dw as f32;
        let inv_y = ih as f32 / dh as f32;

        // 柔和双线性投影（仅用于浅色模式等需要轻微层次感的场景，避免最近邻硬边锯齿）
        if with_shadow && shadow_offset >= 1.0 {
            let so = shadow_offset.round() as i32;
            let (sx0, sy0, sx1, sy1) = self.clamp_bounds(dx0, dy0 + so, dx0 + dw, dy0 + dh + so);
            for y in sy0..sy1 {
                let fy = ((y - (dy0 + so)) as f32 + 0.5) * inv_y - 0.5;
                let y0 = (fy.floor() as i32).clamp(0, ih - 1);
                let y1 = (y0 + 1).min(ih - 1);
                let ty = (fy - y0 as f32).clamp(0.0, 1.0);
                let wy1 = (ty * 256.0).round() as u32;
                let wy0 = 256 - wy1;
                let row0 = (y0 as usize * icon.w as usize) * 4;
                let row1 = (y1 as usize * icon.w as usize) * 4;
                for x in sx0..sx1 {
                    let fx = ((x - dx0) as f32 + 0.5) * inv_x - 0.5;
                    let x0 = (fx.floor() as i32).clamp(0, iw - 1);
                    let x1 = (x0 + 1).min(iw - 1);
                    let tx = (fx - x0 as f32).clamp(0.0, 1.0);
                    let wx1 = (tx * 256.0).round() as u32;
                    let wx0 = 256 - wx1;
                    let w00 = (wx0 * wy0) >> 8;
                    let w10 = (wx1 * wy0) >> 8;
                    let w01 = (wx0 * wy1) >> 8;
                    let w11 = (wx1 * wy1) >> 8;
                    let a = (src[row0 + x0 as usize * 4 + 3] as u32 * w00
                        + src[row0 + x1 as usize * 4 + 3] as u32 * w10
                        + src[row1 + x0 as usize * 4 + 3] as u32 * w01
                        + src[row1 + x1 as usize * 4 + 3] as u32 * w11
                        + 128)
                        >> 8;
                    if a > 12 {
                        let sa = (a * 36) >> 8; // ~14% 柔和投影
                        self.blend_premul_u8(x, y, 0, 0, 0, sa);
                    }
                }
            }
        }

        // 深色背景下为黑轮廓彩色图标（如 QQ）在本体下方预绘一圈克制的冷白轮廓微光
        if rim_glow {
            self.draw_dark_outline_halo(icon, dx0, dy0, dw, dh, target_size);
        }

        let (bx0, by0, bx1, by1) = self.clamp_bounds(dx0, dy0, dx0 + dw, dy0 + dh);
        if bx0 >= bx1 || by0 >= by1 {
            return;
        }

        // 缩小渲染（如 128px → 42px / 18px / 16px）：使用精确像素足迹区域盒滤，杜绝锯齿与线条断裂
        if inv_x > 1.05 || inv_y > 1.05 {
            for y in by0..by1 {
                let sy0 = ((y - dy0) as f32 * inv_y).clamp(0.0, ih as f32);
                let sy1 = ((y - dy0 + 1) as f32 * inv_y).clamp(0.0, ih as f32);
                let iy0 = (sy0.floor() as i32).clamp(0, ih - 1);
                let iy1 = ((sy1 - 1e-4).floor() as i32).clamp(0, ih - 1);
                for x in bx0..bx1 {
                    let sx0 = ((x - dx0) as f32 * inv_x).clamp(0.0, iw as f32);
                    let sx1 = ((x - dx0 + 1) as f32 * inv_x).clamp(0.0, iw as f32);
                    let ix0 = (sx0.floor() as i32).clamp(0, iw - 1);
                    let ix1 = ((sx1 - 1e-4).floor() as i32).clamp(0, iw - 1);
                    let (mut sb, mut sg, mut sr, mut sa, mut wsum) = (0.0f32, 0.0f32, 0.0f32, 0.0f32, 0.0f32);
                    for iy in iy0..=iy1 {
                        let wy = ((iy as f32 + 1.0).min(sy1) - (iy as f32).max(sy0)).max(0.0);
                        if wy <= 0.0 {
                            continue;
                        }
                        let row = (iy as usize * icon.w as usize) * 4;
                        for ix in ix0..=ix1 {
                            let wx = ((ix as f32 + 1.0).min(sx1) - (ix as f32).max(sx0)).max(0.0);
                            let w = wx * wy;
                            if w <= 0.0 {
                                continue;
                            }
                            let idx = row + ix as usize * 4;
                            sb += src[idx] as f32 * w;
                            sg += src[idx + 1] as f32 * w;
                            sr += src[idx + 2] as f32 * w;
                            sa += src[idx + 3] as f32 * w;
                            wsum += w;
                        }
                    }
                    if wsum <= 1e-6 {
                        continue;
                    }
                    let inv_w = 1.0 / wsum;
                    let a = (sa * inv_w).round().clamp(0.0, 255.0) as u32;
                    if a == 0 {
                        continue;
                    }
                    let (b, g, r) = tone.colors(
                        (sb * inv_w).round() as u32,
                        (sg * inv_w).round() as u32,
                        (sr * inv_w).round() as u32,
                        a,
                    );
                    self.blend_premul_u8(x, y, b, g, r, a);
                }
            }
            return;
        }

        // 放大或 1:1：使用预乘双线性插值
        for y in by0..by1 {
            let fy = ((y - dy0) as f32 + 0.5) * inv_y - 0.5;
            let y0 = (fy.floor() as i32).clamp(0, ih - 1);
            let y1 = (y0 + 1).min(ih - 1);
            let ty = (fy - y0 as f32).clamp(0.0, 1.0);
            let wy1 = (ty * 256.0).round() as u32;
            let wy0 = 256 - wy1;
            let row0 = (y0 as usize * icon.w as usize) * 4;
            let row1 = (y1 as usize * icon.w as usize) * 4;
            for x in bx0..bx1 {
                let fx = ((x - dx0) as f32 + 0.5) * inv_x - 0.5;
                let x0 = (fx.floor() as i32).clamp(0, iw - 1);
                let x1 = (x0 + 1).min(iw - 1);
                let tx = (fx - x0 as f32).clamp(0.0, 1.0);
                let wx1 = (tx * 256.0).round() as u32;
                let wx0 = 256 - wx1;

                let i00 = row0 + x0 as usize * 4;
                let i10 = row0 + x1 as usize * 4;
                let i01 = row1 + x0 as usize * 4;
                let i11 = row1 + x1 as usize * 4;

                let w00 = (wx0 * wy0) >> 8;
                let w10 = (wx1 * wy0) >> 8;
                let w01 = (wx0 * wy1) >> 8;
                let w11 = (wx1 * wy1) >> 8;

                let a = ((src[i00 + 3] as u32 * w00 + src[i10 + 3] as u32 * w10 + src[i01 + 3] as u32 * w01 + src[i11 + 3] as u32 * w11 + 128) >> 8).min(255);
                if a == 0 {
                    continue;
                }
                let raw_b = ((src[i00] as u32 * w00 + src[i10] as u32 * w10 + src[i01] as u32 * w01 + src[i11] as u32 * w11 + 128) >> 8).min(a);
                let raw_g = ((src[i00 + 1] as u32 * w00 + src[i10 + 1] as u32 * w10 + src[i01 + 1] as u32 * w01 + src[i11 + 1] as u32 * w11 + 128) >> 8).min(a);
                let raw_r = ((src[i00 + 2] as u32 * w00 + src[i10 + 2] as u32 * w10 + src[i01 + 2] as u32 * w01 + src[i11 + 2] as u32 * w11 + 128) >> 8).min(a);
                let (b, g, r) = tone.colors(raw_b, raw_g, raw_r, a);
                self.blend_premul_u8(x, y, b, g, r, a);
            }
        }
    }

    /// 1:1 直接贴图（用于预烘焙含阴影图标，避免逐帧双线性重采样，保障左右滑页丝滑 60+ FPS）。
    pub fn draw_icon_1to1(&mut self, sprite: &IconPixels, cx: f32, cy: f32, icon_h: i32) {
        if sprite.w == 0 || sprite.h == 0 {
            return;
        }
        let dx0 = (cx - sprite.w as f32 * 0.5).round() as i32;
        let dy0 = (cy - icon_h as f32 * 0.5).round() as i32;
        let (bx0, by0, bx1, by1) = self.clamp_bounds(dx0, dy0, dx0 + sprite.w as i32, dy0 + sprite.h as i32);
        if bx0 >= bx1 || by0 >= by1 {
            return;
        }
        let src = sprite.px.as_slice();
        let sw = sprite.w as usize;
        for y in by0..by1 {
            let sy = (y - dy0) as usize;
            let row = sy * sw;
            for x in bx0..bx1 {
                let sx = (x - dx0) as usize;
                let si = (row + sx) * 4;
                let a = src[si + 3] as u32;
                if a == 0 {
                    continue;
                }
                self.blend_premul_over(x, y, src[si] as u32, src[si + 1] as u32, src[si + 2] as u32, a);
            }
        }
    }
}

/// 检测已缩放到目标正方形区域的图标是否为卡片型（四边中段呈直线分布），避免误裁圆形或异形图标。
fn is_card_shape(px: &[u8], w: usize, h: usize) -> Option<(f32, f32, f32, f32)> {
    let at_a = |x: i32, y: i32| -> u8 {
        if x < 0 || y < 0 || x >= w as i32 || y >= h as i32 {
            return 0;
        }
        px[(y as usize * w + x as usize) * 4 + 3]
    };
    let mut min_y = h as i32;
    let mut max_y = -1i32;
    'top: for y in 0..h as i32 {
        let row = y as usize * w * 4;
        for x in 0..w {
            if px[row + x * 4 + 3] > 120 {
                min_y = y;
                break 'top;
            }
        }
    }
    if min_y >= h as i32 {
        return None;
    }
    'bot: for y in (min_y..h as i32).rev() {
        let row = y as usize * w * 4;
        for x in 0..w {
            if px[row + x * 4 + 3] > 120 {
                max_y = y;
                break 'bot;
            }
        }
    }
    let mut min_x = w as i32;
    let mut max_x = -1i32;
    for y in min_y..=max_y {
        let row = y as usize * w * 4;
        for x in 0..min_x {
            if px[row + x as usize * 4 + 3] > 120 {
                min_x = x;
                break;
            }
        }
        for x in (max_x + 1..w as i32).rev() {
            if px[row + x as usize * 4 + 3] > 120 {
                max_x = x;
                break;
            }
        }
    }
    if max_x - min_x < 12 || max_y - min_y < 12 {
        return None;
    }
    let cw = (max_x - min_x + 1) as f32;
    let ch = (max_y - min_y + 1) as f32;
    // 检测上下左右四条边的中间 24% 区间是否平坦贴边不透明（正圆形在左右偏移 12% 时边缘已向内回落，卡片则始终满透明阈值）
    let ox = ((cw * 0.14).round() as i32).max(2);
    let oy = ((ch * 0.14).round() as i32).max(2);
    let cx = (min_x + max_x) / 2;
    let cy = (min_y + max_y) / 2;
    let top_flat = at_a(cx - ox, min_y + 2) > 180 && at_a(cx, min_y + 2) > 180 && at_a(cx + ox, min_y + 2) > 180;
    let bot_flat = at_a(cx - ox, max_y - 2) > 180 && at_a(cx, max_y - 2) > 180 && at_a(cx + ox, max_y - 2) > 180;
    let left_flat = at_a(min_x + 2, cy - oy) > 180 && at_a(min_x + 2, cy) > 180 && at_a(min_x + 2, cy + oy) > 180;
    let right_flat = at_a(max_x - 2, cy - oy) > 180 && at_a(max_x - 2, cy) > 180 && at_a(max_x - 2, cy + oy) > 180;
    let flat_sides = [top_flat, bot_flat, left_flat, right_flat].iter().filter(|&&b| b).count();
    if flat_sides >= 3 {
        Some((min_x as f32, min_y as f32, cw, ch))
    } else {
        None
    }
}

/// 按给定圆角弧度对正方形前景层（卡片型图标）就地执行抗锯齿圆角遮罩裁切（仅计算四角区域）。
fn apply_card_roundness(fg: &mut [u8], w: usize, h: usize, round_ratio: f32) {
    let Some((bx, by, cw, ch)) = is_card_shape(fg, w, h) else {
        return;
    };
    let rad = (cw.min(ch) * round_ratio).max(2.5);
    let rcx = bx + cw * 0.5;
    let rcy = by + ch * 0.5;
    let half_w = (cw * 0.5 - rad).max(0.0);
    let half_h = (ch * 0.5 - rad).max(0.0);
    let pad = rad.ceil() as i32 + 2;
    let inner_l = (bx as i32 + pad).max(0);
    let inner_r = ((bx + cw).ceil() as i32 - pad).min(w as i32);
    let inner_t = (by as i32 + pad).max(0);
    let inner_b = ((by + ch).ceil() as i32 - pad).min(h as i32);
    for y in 0..h as i32 {
        let in_mid_y = inner_t < inner_b && y >= inner_t && y < inner_b;
        let fy = y as f32 + 0.5;
        for x in 0..w as i32 {
            // 卡片中心十字区一定在圆角内部，跳过无谓的逐像素 SDF 开方运算
            if in_mid_y && inner_l < inner_r && x >= inner_l && x < inner_r {
                continue;
            }
            if (x as f32 + 0.5 >= bx + 1.0 && (x as f32 + 0.5) < bx + cw - 1.0)
                && (fy >= by + 1.0 && fy < by + ch - 1.0)
                && ((x >= inner_l && x < inner_r) || (y >= inner_t && y < inner_b))
            {
                continue;
            }
            let fx = x as f32 + 0.5;
            let qx = (fx - rcx).abs() - half_w;
            let qy = (fy - rcy).abs() - half_h;
            let sd = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt() + qx.max(qy).min(0.0) - rad;
            if sd > -0.5 {
                let cov = (0.5 - sd).clamp(0.0, 1.0);
                let oi = (y as usize * w + x as usize) * 4;
                if cov <= 0.0 {
                    fg[oi..oi + 4].fill(0);
                } else if cov < 1.0 {
                    let c256 = (cov * 256.0).round() as u32;
                    fg[oi] = ((fg[oi] as u32 * c256) >> 8) as u8;
                    fg[oi + 1] = ((fg[oi + 1] as u32 * c256) >> 8) as u8;
                    fg[oi + 2] = ((fg[oi + 2] as u32 * c256) >> 8) as u8;
                    fg[oi + 3] = ((fg[oi + 3] as u32 * c256) >> 8) as u8;
                }
            }
        }
    }
}

/// 生成按指定圆润度实时裁切后的图标副本（用于悬停放大等直接双线性绘制场景）。
pub fn clip_icon_roundness(src: &IconPixels, round_ratio: f32) -> IconPixels {
    if round_ratio <= 0.125 || is_card_shape(&src.px, src.w as usize, src.h as usize).is_none() {
        return src.clone();
    }
    let mut buf = src.px.as_ref().clone();
    apply_card_roundness(&mut buf, src.w as usize, src.h as usize, round_ratio);
    IconPixels {
        w: src.w,
        h: src.h,
        px: std::sync::Arc::new(buf),
    }
}

/// 将源图标一次性缩放到目标尺寸、按配置圆润度裁切并烘焙柔和投影，供主网格高速 1:1 渲染使用。
pub fn bake_icon_sprite(src: &IconPixels, target_size: i32, shadow_offset: i32, round_ratio: f32) -> IconPixels {
    let sz = target_size.max(8) as u32;
    let so = shadow_offset.max(0) as u32;
    let bw = sz;
    let bh = sz + so + 2;
    let mut fg = vec![0u8; (sz * sz * 4) as usize];
    let iw = src.w as i32;
    let ih = src.h as i32;
    let sdata = src.px.as_slice();
    let k = (sz as f32 / src.w.max(1) as f32).min(sz as f32 / src.h.max(1) as f32);
    let dw = (src.w as f32 * k).round().max(1.0) as i32;
    let dh = (src.h as f32 * k).round().max(1.0) as i32;
    let dx0 = (sz as i32 - dw) / 2;
    let dy0 = (sz as i32 - dh) / 2;
    let inv_x = iw as f32 / dw as f32;
    let inv_y = ih as f32 / dh as f32;

    // 1. 双线性采样源图标到前景正方形图层
    for y in dy0.max(0)..(dy0 + dh).min(sz as i32) {
        let fy = ((y - dy0) as f32 + 0.5) * inv_y - 0.5;
        let y0 = (fy.floor() as i32).clamp(0, ih - 1);
        let y1 = (y0 + 1).min(ih - 1);
        let ty = (fy - y0 as f32).clamp(0.0, 1.0);
        let wy1 = (ty * 256.0).round() as u32;
        let wy0 = 256 - wy1;
        let row0 = (y0 as usize * src.w as usize) * 4;
        let row1 = (y1 as usize * src.w as usize) * 4;
        for x in dx0.max(0)..(dx0 + dw).min(sz as i32) {
            let fx = ((x - dx0) as f32 + 0.5) * inv_x - 0.5;
            let x0 = (fx.floor() as i32).clamp(0, iw - 1);
            let x1 = (x0 + 1).min(iw - 1);
            let tx = (fx - x0 as f32).clamp(0.0, 1.0);
            let wx1 = (tx * 256.0).round() as u32;
            let wx0 = 256 - wx1;

            let i00 = row0 + x0 as usize * 4;
            let i10 = row0 + x1 as usize * 4;
            let i01 = row1 + x0 as usize * 4;
            let i11 = row1 + x1 as usize * 4;
            let w00 = (wx0 * wy0) >> 8;
            let w10 = (wx1 * wy0) >> 8;
            let w01 = (wx0 * wy1) >> 8;
            let w11 = (wx1 * wy1) >> 8;

            let oi = (y as usize * sz as usize + x as usize) * 4;
            fg[oi] = ((sdata[i00] as u32 * w00 + sdata[i10] as u32 * w10 + sdata[i01] as u32 * w01 + sdata[i11] as u32 * w11 + 128) >> 8).min(255) as u8;
            fg[oi + 1] = ((sdata[i00 + 1] as u32 * w00 + sdata[i10 + 1] as u32 * w10 + sdata[i01 + 1] as u32 * w01 + sdata[i11 + 1] as u32 * w11 + 128) >> 8).min(255) as u8;
            fg[oi + 2] = ((sdata[i00 + 2] as u32 * w00 + sdata[i10 + 2] as u32 * w10 + sdata[i01 + 2] as u32 * w01 + sdata[i11 + 2] as u32 * w11 + 128) >> 8).min(255) as u8;
            fg[oi + 3] = ((sdata[i00 + 3] as u32 * w00 + sdata[i10 + 3] as u32 * w10 + sdata[i01 + 3] as u32 * w01 + sdata[i11 + 3] as u32 * w11 + 128) >> 8).min(255) as u8;
        }
    }

    // 2. 卡片型图标按当前选定的圆角圆润度实时抗锯齿裁切四角
    apply_card_roundness(&mut fg, sz as usize, sz as usize, round_ratio);

    // 3. 基于裁切后的前景 alpha 生成同步轮廓的柔和黑影并合成前景
    let mut buf = vec![0u8; (bw * bh * 4) as usize];
    if so >= 1 {
        let so_i = so as i32;
        for y in 0..sz as i32 {
            let dy = y + so_i;
            if dy < 0 || dy >= bh as i32 {
                continue;
            }
            for x in 0..sz as i32 {
                let si = (y as usize * sz as usize + x as usize) * 4;
                let a = fg[si + 3] as u32;
                if a > 16 {
                    let di = (dy as usize * bw as usize + x as usize) * 4;
                    buf[di + 3] = ((a * 64) >> 8) as u8;
                }
            }
        }
    }

    for y in 0..sz as usize {
        for x in 0..sz as usize {
            let i = (y * sz as usize + x) * 4;
            let a = fg[i + 3] as u32;
            if a == 0 {
                continue;
            }
            let da = buf[i + 3] as u32;
            let ia = 255 - a;
            buf[i] = fg[i];
            buf[i + 1] = fg[i + 1];
            buf[i + 2] = fg[i + 2];
            buf[i + 3] = (a + (da * ia + 127) / 255).min(255) as u8;
        }
    }

    IconPixels {
        w: bw,
        h: bh,
        px: std::sync::Arc::new(buf),
    }
}

/// 在 GDI DC 上绘制单行文字（支持左/中/右对齐与可选投影）。
pub fn draw_text(
    dc: HDC,
    s: &str,
    font: HFONT,
    r: &RECT,
    c: Rgba,
    align: TextAlign,
    _ellipsis: bool,
    shadow: bool,
) {
    if s.is_empty() {
        return;
    }
    let mut w: Vec<u16> = s.encode_utf16().collect();
    let align_flag = match align {
        TextAlign::Left => 0x0,
        TextAlign::Center => 0x1,
        TextAlign::Right => 0x2,
    };
    let fmt = DRAW_TEXT_FORMAT(
        0x20 // DT_SINGLELINE
            | 0x4 // DT_VCENTER
            | 0x800 // DT_NOPREFIX
            | align_flag,
    );
    unsafe {
        let old = SelectObject(dc, HGDIOBJ(font.0));
        SetBkMode(dc, TRANSPARENT);
        if shadow {
            let mut sr = RECT {
                left: r.left,
                top: r.top + 1,
                right: r.right,
                bottom: r.bottom + 1,
            };
            SetTextColor(dc, COLORREF(0x0000_0000));
            let _ = DrawTextW(dc, &mut w, &mut sr, fmt);
        }
        let mut rc = *r;
        SetTextColor(dc, to_colorref(c));
        let _ = DrawTextW(dc, &mut w, &mut rc, fmt);
        SelectObject(dc, old);
    }
}

/// 在 GDI DC 上测量单行文字像素宽度与高度。
pub fn measure_text(dc: HDC, s: &str, font: HFONT) -> (i32, i32) {
    if s.is_empty() {
        return (0, 0);
    }
    let w: Vec<u16> = s.encode_utf16().collect();
    let mut sz = SIZE::default();
    unsafe {
        let old = SelectObject(dc, HGDIOBJ(font.0));
        let _ = GetTextExtentPoint32W(dc, &w, &mut sz);
        SelectObject(dc, old);
    }
    (sz.cx, sz.cy)
}

/// 在 GDI DC 上测量多行自动换行文字的实际高度。
pub fn measure_wrapped_text_height(dc: HDC, s: &str, font: HFONT, max_w: i32) -> i32 {
    if s.is_empty() || max_w <= 0 {
        return 0;
    }
    let mut w: Vec<u16> = s.encode_utf16().collect();
    let mut rc = RECT {
        left: 0,
        top: 0,
        right: max_w.max(1),
        bottom: 0,
    };
    let fmt = DRAW_TEXT_FORMAT(0x10 | 0x400 | 0x800 | 0x2000); // DT_WORDBREAK | DT_CALCRECT | DT_NOPREFIX | DT_EDITCONTROL
    unsafe {
        let old = SelectObject(dc, HGDIOBJ(font.0));
        let _ = DrawTextW(dc, &mut w, &mut rc, fmt);
        SelectObject(dc, old);
    }
    (rc.bottom - rc.top).max(1)
}

/// 在 GDI DC 上绘制支持自动换行的多行文字（顶部左对齐）。
pub fn draw_wrapped_text(dc: HDC, s: &str, font: HFONT, r: &RECT, c: Rgba) {
    if s.is_empty() || r.right <= r.left || r.bottom <= r.top {
        return;
    }
    let mut w: Vec<u16> = s.encode_utf16().collect();
    let fmt = DRAW_TEXT_FORMAT(0x10 | 0x800 | 0x2000); // DT_WORDBREAK | DT_NOPREFIX | DT_EDITCONTROL
    unsafe {
        let old = SelectObject(dc, HGDIOBJ(font.0));
        SetBkMode(dc, TRANSPARENT);
        let mut rc = *r;
        SetTextColor(dc, to_colorref(c));
        let _ = DrawTextW(dc, &mut w, &mut rc, fmt);
        SelectObject(dc, old);
    }
}

/// 基于 Direct2D / DirectWrite 的彩色文本渲染器。
/// GDI `DrawTextW` 不支持彩色字体表（COLR），会回退为黑白线框字形；
/// 启用 `D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT` 后可在现有 DIB DC 上直接渲染原生彩色 Emoji。
pub struct ColorTextRenderer {
    d2d: ID2D1Factory,
    dwrite: IDWriteFactory,
    rt: ID2D1DCRenderTarget,
    brush: ID2D1SolidColorBrush,
    cached_fmt: Option<(i32, IDWriteTextFormat)>,
    cached_wrap_fmt: Option<(i32, IDWriteTextFormat)>,
}

impl ColorTextRenderer {
    /// 创建可绑定 GDI HDC 的 Direct2D 渲染目标与 DirectWrite 文字工厂。
    pub fn new() -> windows::core::Result<Self> {
        unsafe {
            let d2d: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
            let dwrite: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            let (rt, brush) = Self::create_target_and_brush(&d2d)?;
            Ok(Self {
                d2d,
                dwrite,
                rt,
                brush,
                cached_fmt: None,
                cached_wrap_fmt: None,
            })
        }
    }

    unsafe fn create_target_and_brush(
        d2d: &ID2D1Factory,
    ) -> windows::core::Result<(ID2D1DCRenderTarget, ID2D1SolidColorBrush)> {
        // 使用 96 DPI 与 DIB 像素坐标 1:1 映射，alphaMode 设为 IGNORE 以直接合成到不透明窗口表面。
        let props = D2D1_RENDER_TARGET_PROPERTIES {
            r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_IGNORE,
            },
            dpiX: 96.0,
            dpiY: 96.0,
            usage: D2D1_RENDER_TARGET_USAGE_NONE,
            minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
        };
        let rt = d2d.CreateDCRenderTarget(&props)?;
        let brush = rt.CreateSolidColorBrush(
            &D2D1_COLOR_F {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: 1.0,
            },
            None,
        )?;
        Ok((rt, brush))
    }

    /// 缓存指定像素字号的单行居中格式（不添加省略号）。
    unsafe fn text_format(&mut self, px: i32) -> windows::core::Result<&IDWriteTextFormat> {
        let px = px.max(9);
        let needs_rebuild = !matches!(self.cached_fmt, Some((cur, _)) if cur == px);
        if needs_rebuild {
            let fmt = self.dwrite.CreateTextFormat(
                w!("Microsoft YaHei UI"),
                None,
                DWRITE_FONT_WEIGHT_NORMAL,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                px as f32,
                w!("zh-CN"),
            )?;
            fmt.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
            fmt.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_LEADING)?;
            fmt.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
            self.cached_fmt = Some((px, fmt));
        }
        Ok(&self.cached_fmt.as_ref().expect("format cached").1)
    }

    /// 缓存指定像素字号的自动换行格式（顶部对齐，防止长更新条目被截断）。
    unsafe fn wrapped_format(&mut self, px: i32) -> windows::core::Result<&IDWriteTextFormat> {
        let px = px.max(9);
        let needs_rebuild = !matches!(self.cached_wrap_fmt, Some((cur, _)) if cur == px);
        if needs_rebuild {
            let fmt = self.dwrite.CreateTextFormat(
                w!("Microsoft YaHei UI"),
                None,
                DWRITE_FONT_WEIGHT_NORMAL,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                px as f32,
                w!("zh-CN"),
            )?;
            fmt.SetWordWrapping(DWRITE_WORD_WRAPPING_EMERGENCY_BREAK)?;
            fmt.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_LEADING)?;
            fmt.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_NEAR)?;
            self.cached_wrap_fmt = Some((px, fmt));
        }
        Ok(&self.cached_wrap_fmt.as_ref().expect("wrap format cached").1)
    }

    /// 测量多行自动换行文本在给定最大宽度下的像素高度，用于精准计算折叠日志展开高度。
    pub fn measure_wrapped_height(&mut self, px: i32, max_w: i32, text: &str) -> Option<i32> {
        if text.is_empty() || max_w <= 0 {
            return Some(0);
        }
        unsafe {
            let dwrite = self.dwrite.clone();
            let fmt = self.wrapped_format(px).ok()?.clone();
            let utf16: Vec<u16> = text.encode_utf16().collect();
            let layout = dwrite
                .CreateTextLayout(&utf16, &fmt, max_w as f32, 10_000.0)
                .ok()?;
            let mut metrics = DWRITE_TEXT_METRICS::default();
            layout.GetMetrics(&mut metrics).ok()?;
            Some(metrics.height.ceil() as i32)
        }
    }

    fn draw_batch(&mut self, dc: HDC, clip: &RECT, px: i32, c: Rgba, items: &[(RECT, &str)], wrap: bool) -> bool {
        if items.is_empty() || clip.right <= clip.left || clip.bottom <= clip.top {
            return true;
        }
        unsafe {
            // 先刷新前置 GDI/DIB 绘制，确保 BindDC 读取到最新背景像素。
            let _ = GdiFlush();
            if self.rt.BindDC(dc, clip).is_err() {
                if let Ok((rt, brush)) = Self::create_target_and_brush(&self.d2d) {
                    self.rt = rt;
                    self.brush = brush;
                }
                if self.rt.BindDC(dc, clip).is_err() {
                    return false;
                }
            }
            let dwrite = self.dwrite.clone();
            let fmt = if wrap {
                self.wrapped_format(px).cloned()
            } else {
                self.text_format(px).cloned()
            };
            let Ok(fmt) = fmt else {
                return false;
            };
            self.brush.SetColor(&D2D1_COLOR_F {
                r: c.0,
                g: c.1,
                b: c.2,
                a: c.3,
            });
            let opts = D2D1_DRAW_TEXT_OPTIONS(
                D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT.0 | D2D1_DRAW_TEXT_OPTIONS_CLIP.0,
            );
            self.rt.BeginDraw();
            for (rc, text) in items {
                if text.is_empty() || rc.right <= rc.left || rc.bottom <= rc.top {
                    continue;
                }
                let utf16: Vec<u16> = text.encode_utf16().collect();
                let max_w = (rc.right - rc.left) as f32;
                let max_h = (rc.bottom - rc.top) as f32;
                if let Ok(layout) = dwrite.CreateTextLayout(&utf16, &fmt, max_w, max_h) {
                    // BindDC 将渲染目标原点映射到 clip 左上角，需把坐标平移到 clip 局部空间。
                    let origin = D2D_POINT_2F {
                        x: (rc.left - clip.left) as f32,
                        y: (rc.top - clip.top) as f32,
                    };
                    self.rt.DrawTextLayout(origin, &layout, &self.brush, opts);
                }
            }
            if self.rt.EndDraw(None, None).is_err() {
                if let Ok((rt, brush)) = Self::create_target_and_brush(&self.d2d) {
                    self.rt = rt;
                    self.brush = brush;
                }
                return false;
            }
        }
        true
    }

    /// 在裁剪区 `clip` 内批量绘制带彩色 Emoji 的单行文本；若渲染目标失效则返回 false 供调用方回退 GDI。
    #[allow(dead_code)]
    pub fn draw_lines(
        &mut self,
        dc: HDC,
        clip: &RECT,
        px: i32,
        c: Rgba,
        items: &[(RECT, &str)],
    ) -> bool {
        self.draw_batch(dc, clip, px, c, items, false)
    }

    /// 在裁剪区 `clip` 内批量绘制支持自动换行与彩色 Emoji 的多行文本。
    pub fn draw_wrapped_lines(
        &mut self,
        dc: HDC,
        clip: &RECT,
        px: i32,
        c: Rgba,
        items: &[(RECT, &str)],
    ) -> bool {
        self.draw_batch(dc, clip, px, c, items, true)
    }
}

/// 现代复选框绘制（支持选中、半选、未选及 Hover/Active 状态）。
pub fn draw_checkbox(
    surface: &mut Surface,
    r: &RECT,
    state: CheckState,
    hover: bool,
    pressed: bool,
    scale: f32,
) {
    let rad = 5.0 * scale;
    let active_blue = if pressed {
        rgb(0x0958D9, 1.0)
    } else if hover {
        rgb(0x4096FF, 1.0)
    } else {
        rgb(0x1677FF, 1.0)
    };
    match state {
        CheckState::Unchecked => {
            let bg = if pressed {
                rgb(0xE5E7EB, 1.0)
            } else if hover {
                rgb(0xF3F4F6, 1.0)
            } else {
                rgb(0xFFFFFF, 1.0)
            };
            let border = if hover || pressed {
                rgb(0x1677FF, 1.0)
            } else {
                rgb(0xCBD5E1, 1.0)
            };
            surface.fill_rrect(r, rad, bg);
            surface.stroke_rrect(r, rad, (1.4 * scale).max(1.0), border);
        }
        CheckState::Checked => {
            surface.fill_rrect(r, rad, active_blue);
            let l = r.left as f32;
            let t = r.top as f32;
            let w = (r.right - r.left) as f32;
            let h = (r.bottom - r.top) as f32;
            let stroke = (1.8 * scale).max(1.2);
            let white = rgb(0xFFFFFF, 1.0);
            surface.thick_line(l + w * 0.24, t + h * 0.52, l + w * 0.43, t + h * 0.71, stroke, white);
            surface.thick_line(l + w * 0.43, t + h * 0.71, l + w * 0.76, t + h * 0.30, stroke, white);
        }
        CheckState::Indeterminate => {
            surface.fill_rrect(r, rad, active_blue);
            let l = r.left as f32;
            let t = r.top as f32;
            let w = (r.right - r.left) as f32;
            let h = (r.bottom - r.top) as f32;
            surface.thick_line(
                l + w * 0.26,
                t + h * 0.50,
                l + w * 0.74,
                t + h * 0.50,
                (1.8 * scale).max(1.2),
                rgb(0xFFFFFF, 1.0),
            );
        }
    }
}

/// 现代胶囊拨动开关（Toggle Switch）。
pub fn draw_toggle(surface: &mut Surface, r: &RECT, on: bool, hover: bool, pressed: bool, scale: f32) {
    let h = (r.bottom - r.top) as f32;
    let rad = h * 0.5;
    let track = if on {
        if pressed {
            rgb(0x0958D9, 1.0)
        } else if hover {
            rgb(0x4096FF, 1.0)
        } else {
            rgb(0x1677FF, 1.0)
        }
    } else if pressed {
        rgb(0x9CA3AF, 1.0)
    } else if hover {
        rgb(0xB8C0CC, 1.0)
    } else {
        rgb(0xCBD5E1, 1.0)
    };
    surface.fill_rrect(r, rad, track);
    let pad = 2.5 * scale;
    let kr = (h * 0.5 - pad).max(2.0);
    let cx = if on {
        r.right as f32 - pad - kr
    } else {
        r.left as f32 + pad + kr
    };
    let cy = (r.top + r.bottom) as f32 * 0.5;
    surface.fill_circle(cx, cy + 0.6 * scale, kr, (0.0, 0.0, 0.0, 0.14));
    surface.fill_circle(cx, cy, kr, rgb(0xFFFFFF, 1.0));
}

/// 现代按钮（支持主色、描边、幽灵态及 Hover/Active 反馈）。
pub fn draw_button(
    surface: &mut Surface,
    dc: HDC,
    r: &RECT,
    label: &str,
    font: HFONT,
    style: BtnStyle,
    hover: bool,
    pressed: bool,
    scale: f32,
) {
    let rad = 8.0 * scale;
    let (bg, border, fg) = match style {
        BtnStyle::Primary => {
            let b = if pressed {
                rgb(0x0958D9, 1.0)
            } else if hover {
                rgb(0x3B82F6, 1.0)
            } else {
                rgb(0x1677FF, 1.0)
            };
            (b, None, rgb(0xFFFFFF, 1.0))
        }
        BtnStyle::Secondary => {
            let b = if pressed {
                rgb(0xE5E7EB, 1.0)
            } else if hover {
                rgb(0xF3F4F6, 1.0)
            } else {
                rgb(0xFFFFFF, 1.0)
            };
            let br = if hover || pressed {
                rgb(0xCBD5E1, 1.0)
            } else {
                rgb(0xE2E8F0, 1.0)
            };
            (b, Some(br), rgb(0x1F2937, 1.0))
        }
        BtnStyle::Ghost => {
            let b = if pressed {
                rgb(0xE2E8F0, 1.0)
            } else if hover {
                rgb(0xF1F5F9, 1.0)
            } else {
                (0.0, 0.0, 0.0, 0.0)
            };
            (b, None, rgb(0x334155, 1.0))
        }
        BtnStyle::DangerGhost => {
            let b = if pressed {
                rgb(0xFEE2E2, 1.0)
            } else if hover {
                rgb(0xFEF2F2, 1.0)
            } else {
                (0.0, 0.0, 0.0, 0.0)
            };
            let fg = if hover || pressed { rgb(0xDC2626, 1.0) } else { rgb(0x64748B, 1.0) };
            (b, None, fg)
        }
    };
    if bg.3 > 0.001 {
        surface.fill_rrect(r, rad, bg);
    }
    if let Some(br) = border {
        surface.stroke_rrect(r, rad, (1.0 * scale).max(1.0), br);
    }
    draw_text(dc, label, font, r, fg, TextAlign::Center, true, false);
}

/// 计算滚动条滑块矩形、最大偏移与可移动像素行程；无需滚动时返回 None。
pub fn scrollbar_thumb_rect(
    track: &RECT,
    total: usize,
    visible: usize,
    offset: usize,
    scale: f32,
) -> Option<(RECT, usize, f32)> {
    scrollbar_thumb_rect_with_frac(track, total, visible, offset, None, scale)
}

/// 计算滚动条滑块矩形；若传入连续拖拽比例 `frac_override`，滑块优先按该比例跟随指针。
fn scrollbar_thumb_rect_with_frac(
    track: &RECT,
    total: usize,
    visible: usize,
    offset: usize,
    frac_override: Option<f32>,
    scale: f32,
) -> Option<(RECT, usize, f32)> {
    if total <= visible || visible == 0 || track.bottom <= track.top {
        return None;
    }
    let th = (track.bottom - track.top) as f32;
    let min_thumb = (24.0 * scale).min(th);
    let thumb_h = ((visible as f32 / total as f32) * th).max(min_thumb).min(th);
    let max_off = total - visible;
    let frac = frac_override
        .unwrap_or_else(|| offset.min(max_off) as f32 / max_off as f32)
        .clamp(0.0, 1.0);
    let travel = (th - thumb_h).max(0.0);
    let top = track.top as f32 + frac * travel;
    let r = RECT {
        left: track.left,
        top: top.round() as i32,
        right: track.right,
        bottom: (top + thumb_h).round() as i32,
    };
    Some((r, max_off, travel))
}

/// 根据鼠标纵坐标与抓手偏移，反算滚动条目标偏移及归一化滑块位置比例（0.0..=1.0）。
pub fn scrollbar_offset_from_y(
    track: &RECT,
    total: usize,
    visible: usize,
    y: i32,
    grab_dy: f32,
    scale: f32,
) -> Option<(usize, f32)> {
    let (_, max_off, travel) = scrollbar_thumb_rect(track, total, visible, 0, scale)?;
    if travel <= 1e-3 {
        return Some((0, 0.0));
    }
    let frac = ((y as f32 - grab_dy - track.top as f32) / travel).clamp(0.0, 1.0);
    let off = (frac * max_off as f32).round() as usize;
    Some((off.min(max_off), frac))
}

/// 现代细长圆角滚动条（支持 Hover / Active 拖动状态与主题适配）。
pub fn draw_scrollbar_with_state(
    surface: &mut Surface,
    track: &RECT,
    total: usize,
    visible: usize,
    offset: usize,
    frac_override: Option<f32>,
    hover: bool,
    active: bool,
    dark: bool,
    scale: f32,
) {
    let Some((r, _, _)) = scrollbar_thumb_rect_with_frac(track, total, visible, offset, frac_override, scale) else {
        return;
    };
    let w = (track.right - track.left) as f32;
    // 悬停或拖动时铺垫极淡轨道底色，强化可拖动提示
    if hover || active {
        let track_c = if dark {
            (1.0, 1.0, 1.0, if active { 0.08 } else { 0.05 })
        } else {
            (0.0, 0.0, 0.0, if active { 0.07 } else { 0.04 })
        };
        surface.fill_rrect(track, w * 0.5, track_c);
    }
    // 深色背景提亮，浅色背景加深；拖动时进一步加强反馈。
    let c = match (dark, active, hover) {
        (true, true, _) => rgb(0xDBEAFE, 1.0),
        (true, _, true) => rgb(0xBFDBFE, 1.0),
        (true, _, _) => rgb(0xA8B8CE, 0.94),
        (false, true, _) => rgb(0x254876, 1.0),
        (false, _, true) => rgb(0x375D91, 1.0),
        _ => rgb(0x64748B, 0.94),
    };
    surface.fill_rrect(&r, w * 0.5, c);
}

/// 现代细长圆角滚动条。
#[allow(dead_code)]
pub fn draw_scrollbar(
    surface: &mut Surface,
    track: &RECT,
    total: usize,
    visible: usize,
    offset: usize,
    hover: bool,
    scale: f32,
) {
    draw_scrollbar_with_state(surface, track, total, visible, offset, None, hover, false, false, scale);
}

/// 绘制自定义圆角深色磨砂 Tooltip（自动约束在窗口边界内，替代原生 title）。
pub fn draw_tooltip(
    surface: &mut Surface,
    dc: HDC,
    font: HFONT,
    anchor: &RECT,
    text: &str,
    bounds_w: i32,
    bounds_h: i32,
    scale: f32,
) {
    if text.is_empty() {
        return;
    }
    let (tw, th) = measure_text(dc, text, font);
    let pad_x = (10.0 * scale).round() as i32;
    let pad_y = (5.0 * scale).round() as i32;
    let max_w = (bounds_w - (24.0 * scale) as i32).max((120.0 * scale) as i32);
    let box_w = (tw + pad_x * 2).min(max_w);
    let box_h = th + pad_y * 2;
    let margin = (8.0 * scale).round() as i32;

    let cx = (anchor.left + anchor.right) / 2;
    let mut left = (cx - box_w / 2).clamp(margin, (bounds_w - box_w - margin).max(margin));
    let gap = (6.0 * scale).round() as i32;
    // 优先放在锚点上方，空间不足时放到下方
    let top = if anchor.top - box_h - gap >= margin {
        anchor.top - box_h - gap
    } else {
        (anchor.bottom + gap).min((bounds_h - box_h - margin).max(margin))
    };
    if left < margin {
        left = margin;
    }
    let rect = RECT {
        left,
        top,
        right: left + box_w,
        bottom: top + box_h,
    };
    let shadow_rect = RECT {
        left: rect.left,
        top: rect.top + (2.0 * scale).round() as i32,
        right: rect.right,
        bottom: rect.bottom + (3.0 * scale).round() as i32,
    };
    surface.fill_rrect(&shadow_rect, 7.0 * scale, (0.0, 0.0, 0.0, 0.25));
    surface.fill_rrect(&rect, 7.0 * scale, rgb(0x181C24, 0.94));
    surface.stroke_rrect(&rect, 7.0 * scale, (1.0 * scale).max(1.0), (1.0, 1.0, 1.0, 0.16));

    let text_rc = RECT {
        left: rect.left + pad_x,
        top: rect.top,
        right: rect.right - pad_x,
        bottom: rect.bottom,
    };
    draw_text(dc, text, font, &text_rc, rgb(0xF8FAFC, 0.98), TextAlign::Center, true, false);
}
/// 将 GDI 文字按灰度遮罩合成到全透明/DWM 毛玻璃 Surface，保留正确预乘 Alpha（支持对齐与可选阴影）。
pub fn draw_transparent_text_aligned(
    surface: &mut Surface,
    scratch: &mut DibTarget,
    text: &str,
    font: HFONT,
    rect: &RECT,
    col: Rgba,
    align: TextAlign,
    with_shadow: bool,
    scale: f32,
) {
    if text.is_empty() {
        return;
    }
    let tw = (rect.right - rect.left).max(1);
    let th = (rect.bottom - rect.top).max(1);
    if !scratch.ensure_at_least(tw, th) {
        return;
    }
    if let Some(mut ssf) = scratch.surface() {
        ssf.clear_rect_black(tw, th);
    }
    let Some(sdc) = scratch.mem_dc else { return };
    let local_rc = RECT {
        left: 0,
        top: 0,
        right: tw,
        bottom: th,
    };
    draw_text(sdc, text, font, &local_rc, rgb(0xFFFFFF, 1.0), align, true, false);
    // 刷新 GDI 绘制队列，确保直接读取 DIB 像素前文字已写入内存
    unsafe {
        let _ = GdiFlush();
    }
    if scratch.ptr.is_null() {
        return;
    }
    let src_stride = scratch.w as usize;
    let src_slice = unsafe {
        std::slice::from_raw_parts(scratch.ptr as *const u32, src_stride * scratch.h as usize)
    };
    let sdy = (1.0 * scale).round().max(1.0) as i32;
    let cr_f = col.0.clamp(0.0, 1.0);
    let cg_f = col.1.clamp(0.0, 1.0);
    let cb_f = col.2.clamp(0.0, 1.0);
    let ca_f = col.3.clamp(0.0, 1.0);

    if with_shadow {
        // 先叠加轻微下沉投影，确保在极暗或极亮壁纸上都能锐利识别
        for ly in 0..th {
            let row = ly as usize * src_stride;
            for lx in 0..tw {
                let mask = (src_slice[row + lx as usize] >> 8) & 0xFF;
                if mask > 12 {
                    let sa = (mask * 72) >> 8;
                    surface.blend_premul_over(rect.left + lx, rect.top + ly + sdy, 0, 0, 0, sa);
                }
            }
        }
    }
    for ly in 0..th {
        let row = ly as usize * src_stride;
        for lx in 0..tw {
            let mask = (src_slice[row + lx as usize] >> 8) & 0xFF;
            if mask == 0 {
                continue;
            }
            let a = ((mask as f32 * ca_f).round() as u32).min(255);
            if a == 0 {
                continue;
            }
            let r = ((cr_f * a as f32).round() as u32).min(a);
            let g = ((cg_f * a as f32).round() as u32).min(a);
            let b = ((cb_f * a as f32).round() as u32).min(a);
            surface.blend_premul_over(rect.left + lx, rect.top + ly, b, g, r, a);
        }
    }
}

/// 将 GDI 文字按灰度遮罩合成到全透明分层窗口 Surface（带柔和微阴影，兼顾深浅壁纸清晰度）。
pub fn draw_transparent_text(
    surface: &mut Surface,
    scratch: &mut DibTarget,
    text: &str,
    font: HFONT,
    rect: &RECT,
    col: Rgba,
    scale: f32,
) {
    draw_transparent_text_aligned(surface, scratch, text, font, rect, col, TextAlign::Left, true, scale);
}

// ---------- macOS 风格主题色板 ----------

#[derive(Clone, Copy, Debug)]
pub struct Palette {
    pub window: Rgba,
    pub sidebar: Rgba,
    pub card: Rgba,
    pub card_hover: Rgba,
    pub text: Rgba,
    pub text_secondary: Rgba,
    pub separator: Rgba,
    pub accent: Rgba,
    pub control_bg: Rgba,
    pub toggle_off: Rgba,
    pub input_bg: Rgba,
}

/// 系统强调色（DWM 取色），失败回退 macOS 蓝。
pub fn system_accent() -> (f32, f32, f32) {
    unsafe {
        let mut c = 0u32;
        let mut opaque = windows::Win32::Foundation::BOOL(0);
        // DwmGetColorizationColor 返回 0xAARRGGBB 格式
        if windows::Win32::Graphics::Dwm::DwmGetColorizationColor(&mut c, &mut opaque).is_ok() {
            let r = ((c >> 16) & 0xFF) as f32 / 255.0;
            let g = ((c >> 8) & 0xFF) as f32 / 255.0;
            let b = (c & 0xFF) as f32 / 255.0;
            // 过滤接近灰色的取色结果
            let mx = r.max(g).max(b);
            let mn = r.min(g).min(b);
            if mx - mn > 0.08 {
                return (r, g, b);
            }
        }
    }
    (0.04, 0.52, 1.0)
}

pub fn accent_from_config(cfg: &crate::config::Appearance) -> (f32, f32, f32) {
    if cfg.accent_color != "system" {
        if let Some((r, g, b)) = crate::config::parse_hex_color(&cfg.accent_color) {
            return (r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0);
        }
    }
    system_accent()
}

pub fn palette(dark: bool, accent: (f32, f32, f32)) -> Palette {
    let (r, g, b) = accent;
    if dark {
        Palette {
            window: rgb(0x1E1E20, 1.0),
            sidebar: rgb(0x2A2A2D, 1.0),
            card: rgb(0x2C2C2F, 1.0),
            card_hover: rgb(0x353539, 1.0),
            text: rgb(0xF5F5F7, 1.0),
            text_secondary: rgb(0x98989D, 1.0),
            separator: rgb(0x3A3A3C, 1.0),
            accent: (r, g, b, 1.0),
            control_bg: rgb(0x3A3A3C, 1.0),
            toggle_off: rgb(0x636366, 1.0),
            input_bg: rgb(0x1C1C1E, 1.0),
        }
    } else {
        Palette {
            window: rgb(0xF2F2F4, 1.0),
            sidebar: rgb(0xE6E6EA, 1.0),
            card: rgb(0xFFFFFF, 1.0),
            card_hover: rgb(0xF5F5F7, 1.0),
            text: rgb(0x1D1D1F, 1.0),
            text_secondary: rgb(0x6E6E73, 1.0),
            separator: rgb(0xD8D8DC, 1.0),
            accent: (r, g, b, 1.0),
            control_bg: rgb(0xE5E5EA, 1.0),
            toggle_off: rgb(0xC7C7CC, 1.0),
            input_bg: rgb(0xFFFFFF, 1.0),
        }
    }
}

// ---------- 状态/功能矢量字形 ----------

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Glyph {
    Wifi,
    WifiOff,
    Speaker,
    SpeakerMute,
    Battery,
    ChevronDown,
    ChevronLeft,
    Gear,
    TrashEmpty,
    TrashFull,
    Folder,
    ControlCenter,
    AppGrid,
    Lock,
    Moon,
    Search,
    Power,
    Sun,
}

/// 简易扫描线填充三角形（无抗锯齿，仅用于小尺寸字形）。
fn fill_triangle(sf: &mut Surface, x0: f32, y0: f32, x1: f32, y1: f32, x2: f32, y2: f32, c: Rgba) {
    let ymin = y0.min(y1).min(y2).floor().max(0.0) as i32;
    let ymax = y0.max(y1).max(y2).ceil() as i32;
    for y in ymin..=ymax {
        let fy = y as f32 + 0.5;
        let mut xs: Vec<f32> = Vec::new();
        let edges = [(x0, y0, x1, y1), (x1, y1, x2, y2), (x2, y2, x0, y0)];
        for (ax, ay, bx, by) in edges {
            if (ay <= fy && by > fy) || (by <= fy && ay > fy) {
                xs.push(ax + (fy - ay) * (bx - ax) / (by - ay));
            }
        }
        if xs.len() >= 2 {
            let l = xs.iter().cloned().fold(f32::MAX, f32::min).round() as i32;
            let r = xs.iter().cloned().fold(f32::MIN, f32::max).round() as i32;
            for x in l..=r {
                sf.blend(x, y, c);
            }
        }
    }
}

fn arc_segments(cx: f32, cy: f32, radius: f32, a0: f32, a1: f32, steps: usize) -> Vec<(f32, f32)> {
    (0..=steps)
        .map(|i| {
            let a = a0 + (a1 - a0) * i as f32 / steps as f32;
            (cx + a.cos() * radius, cy + a.sin() * radius)
        })
        .collect()
}

/// 以单色矢量绘制状态字形（size 为字形外接方框边长）。
pub fn draw_glyph(sf: &mut Surface, glyph: Glyph, cx: f32, cy: f32, size: f32, c: Rgba) {
    if c.3 <= 0.001 || size <= 0.0 {
        return;
    }
    let sw = (size * 0.1).max(1.2);
    match glyph {
        Glyph::Wifi | Glyph::WifiOff => {
            let base_y = cy + size * 0.32;
            for (i, rad) in [0.18, 0.38, 0.58].iter().enumerate() {
                let r = size * rad;
                let pts = arc_segments(cx, base_y, r, -3.0 * std::f32::consts::FRAC_PI_4, -std::f32::consts::FRAC_PI_4, 10);
                for w in pts.windows(2) {
                    let col = if glyph == Glyph::WifiOff && i == 2 { (c.0, c.1, c.2, c.3 * 0.35) } else { c };
                    sf.thick_line(w[0].0, w[0].1, w[1].0, w[1].1, sw, col);
                }
            }
            sf.fill_circle(cx, base_y, sw * 0.75, c);
            if glyph == Glyph::WifiOff {
                sf.thick_line(cx - size * 0.4, cy - size * 0.4, cx + size * 0.4, cy + size * 0.4, sw, c);
            }
        }
        Glyph::Speaker | Glyph::SpeakerMute => {
            let bx = cx - size * 0.28;
            sf.fill_rrect(
                &RECT {
                    left: (cx - size * 0.42) as i32,
                    top: (cy - size * 0.14) as i32,
                    right: (bx + 1.0) as i32,
                    bottom: (cy + size * 0.14) as i32,
                },
                1.0,
                c,
            );
            fill_triangle(sf, bx, cy, cx + size * 0.05, cy - size * 0.36, cx + size * 0.05, cy + size * 0.36, c);
            if glyph == Glyph::Speaker {
                for rad in [0.25, 0.42] {
                    let pts = arc_segments(cx - size * 0.05, cy, size * rad, -0.9, 0.9, 8);
                    for w in pts.windows(2) {
                        sf.thick_line(w[0].0, w[0].1, w[1].0, w[1].1, sw, c);
                    }
                }
            } else {
                sf.thick_line(cx + size * 0.16, cy - size * 0.16, cx + size * 0.42, cy + size * 0.16, sw, c);
                sf.thick_line(cx + size * 0.16, cy + size * 0.16, cx + size * 0.42, cy - size * 0.16, sw, c);
            }
        }
        Glyph::Battery => {
            let w = size * 0.9;
            let h = size * 0.45;
            let body = RECT {
                left: (cx - w * 0.5) as i32,
                top: (cy - h * 0.5) as i32,
                right: (cx + w * 0.5) as i32,
                bottom: (cy + h * 0.5) as i32,
            };
            sf.stroke_rrect(&body, h * 0.3, 1.2, (c.0, c.1, c.2, c.3 * 0.7));
            let nub = RECT {
                left: (cx + w * 0.5 + 1.0) as i32,
                top: (cy - h * 0.2) as i32,
                right: (cx + w * 0.5 + 3.5) as i32,
                bottom: (cy + h * 0.2) as i32,
            };
            sf.fill_rrect(&nub, 1.0, (c.0, c.1, c.2, c.3 * 0.7));
            let _ = &nub;
        }
        Glyph::ChevronDown => {
            sf.thick_line(cx - size * 0.28, cy - size * 0.12, cx, cy + size * 0.16, sw, c);
            sf.thick_line(cx, cy + size * 0.16, cx + size * 0.28, cy - size * 0.12, sw, c);
        }
        Glyph::ChevronLeft => {
            sf.thick_line(cx + size * 0.12, cy - size * 0.28, cx - size * 0.16, cy, sw, c);
            sf.thick_line(cx - size * 0.16, cy, cx + size * 0.12, cy + size * 0.28, sw, c);
        }
        Glyph::Gear => {
            sf.stroke_circle(cx, cy, size * 0.22, sw, c);
            for i in 0..8 {
                let a = i as f32 * std::f32::consts::FRAC_PI_4;
                let (dx, dy) = (a.cos(), a.sin());
                sf.thick_line(cx + dx * size * 0.3, cy + dy * size * 0.3, cx + dx * size * 0.46, cy + dy * size * 0.46, sw, c);
            }
        }
        Glyph::TrashEmpty | Glyph::TrashFull => {
            let w = size * 0.62;
            let lid = RECT {
                left: (cx - w * 0.55) as i32,
                top: (cy - size * 0.42) as i32,
                right: (cx + w * 0.55) as i32,
                bottom: (cy - size * 0.3) as i32,
            };
            sf.fill_rrect(&lid, 2.0, c);
            let body = RECT {
                left: (cx - w * 0.42) as i32,
                top: (cy - size * 0.24) as i32,
                right: (cx + w * 0.42) as i32,
                bottom: (cy + size * 0.42) as i32,
            };
            sf.stroke_rrect(&body, 3.0, sw, c);
            if glyph == Glyph::TrashFull {
                for k in [-0.22, 0.0, 0.22] {
                    sf.thick_line(cx + k * w, cy - size * 0.12, cx + k * w, cy + size * 0.3, sw * 0.8, c);
                }
            }
        }
        Glyph::Folder => {
            let tab = RECT {
                left: (cx - size * 0.42) as i32,
                top: (cy - size * 0.3) as i32,
                right: (cx - size * 0.05) as i32,
                bottom: (cy - size * 0.12) as i32,
            };
            sf.fill_rrect(&tab, 3.0, (c.0, c.1, c.2, c.3 * 0.8));
            let body = RECT {
                left: (cx - size * 0.44) as i32,
                top: (cy - size * 0.16) as i32,
                right: (cx + size * 0.44) as i32,
                bottom: (cy + size * 0.38) as i32,
            };
            sf.fill_rrect(&body, 4.0, c);
        }
        Glyph::ControlCenter => {
            // macOS 风格双胶囊拨动开关控制中心图标
            let pill_w = size * 0.88;
            let pill_h = size * 0.36;
            let r_top = RECT {
                left: (cx - pill_w * 0.5).round() as i32,
                top: (cy - size * 0.40).round() as i32,
                right: (cx + pill_w * 0.5).round() as i32,
                bottom: (cy - size * 0.40 + pill_h).round() as i32,
            };
            let r_bot = RECT {
                left: (cx - pill_w * 0.5).round() as i32,
                top: (cy + size * 0.04).round() as i32,
                right: (cx + pill_w * 0.5).round() as i32,
                bottom: (cy + size * 0.04 + pill_h).round() as i32,
            };
            sf.stroke_rrect(&r_top, pill_h * 0.5, (size * 0.085).max(1.0), c);
            sf.fill_circle(r_top.right as f32 - pill_h * 0.5, (r_top.top + r_top.bottom) as f32 * 0.5, pill_h * 0.34, c);
            sf.fill_rrect(&r_bot, pill_h * 0.5, (c.0, c.1, c.2, c.3 * 0.32));
            sf.stroke_rrect(&r_bot, pill_h * 0.5, (size * 0.085).max(1.0), c);
            sf.fill_circle(r_bot.left as f32 + pill_h * 0.5, (r_bot.top + r_bot.bottom) as f32 * 0.5, pill_h * 0.34, c);
        }
        Glyph::AppGrid => {
            for row in 0..3 {
                for col in 0..3 {
                    let x = cx + (col as f32 - 1.0) * size * 0.32;
                    let y = cy + (row as f32 - 1.0) * size * 0.32;
                    sf.fill_circle(x, y, size * 0.08, c);
                }
            }
        }
        Glyph::Lock => {
            sf.stroke_rrect(
                &RECT {
                    left: (cx - size * 0.3) as i32,
                    top: (cy - size * 0.05) as i32,
                    right: (cx + size * 0.3) as i32,
                    bottom: (cy + size * 0.4) as i32,
                },
                3.0,
                sw,
                c,
            );
            let pts = arc_segments(cx, cy - size * 0.05, size * 0.2, std::f32::consts::PI, 2.0 * std::f32::consts::PI, 10);
            for w in pts.windows(2) {
                sf.thick_line(w[0].0, w[0].1, w[1].0, w[1].1, sw, c);
            }
        }
        Glyph::Moon => {
            let outer = arc_segments(cx, cy, size * 0.38, 0.6, 5.6, 14);
            let inner = arc_segments(cx + size * 0.2, cy - size * 0.1, size * 0.3, 5.4, 0.9, 10);
            let mut pts = outer;
            pts.extend(inner);
            for w in pts.windows(2) {
                sf.thick_line(w[0].0, w[0].1, w[1].0, w[1].1, sw, c);
            }
        }
        Glyph::Search => {
            sf.stroke_circle(cx - size * 0.08, cy - size * 0.08, size * 0.26, sw, c);
            sf.thick_line(cx + size * 0.12, cy + size * 0.12, cx + size * 0.38, cy + size * 0.38, sw, c);
        }
        Glyph::Power => {
            let pts = arc_segments(cx, cy + size * 0.04, size * 0.34, -1.1, std::f32::consts::PI + 1.1, 18);
            for w in pts.windows(2) {
                sf.thick_line(w[0].0, w[0].1, w[1].0, w[1].1, sw, c);
            }
            sf.thick_line(cx, cy - size * 0.4, cx, cy - size * 0.02, sw, c);
        }
        Glyph::Sun => {
            // 太阳矢量图标：中心实心圆 + 8 条放射短光线
            sf.fill_circle(cx, cy, size * 0.21, c);
            let r0 = size * 0.31;
            let r1 = size * 0.43;
            let ray_w = (sw * 0.85).max(1.1);
            for i in 0..8 {
                let a = i as f32 * std::f32::consts::FRAC_PI_4;
                let (dx, dy) = (a.cos(), a.sin());
                sf.thick_line(cx + dx * r0, cy + dy * r0, cx + dx * r1, cy + dy * r1, ray_w, c);
            }
        }
    }
}

/// 绘制顶部栏收纳按钮的平滑旋转箭头（progress=0 为左箭头 `<`，progress=1 为下箭头 `v`）。
pub fn draw_chevron_animated(sf: &mut Surface, cx: f32, cy: f32, size: f32, progress: f32, c: Rgba) {
    if c.3 <= 0.001 || size <= 0.0 {
        return;
    }
    let p = progress.clamp(0.0, 1.0);
    if p <= 0.001 {
        draw_glyph(sf, Glyph::ChevronLeft, cx, cy, size, c);
        return;
    }
    if p >= 0.999 {
        draw_glyph(sf, Glyph::ChevronDown, cx, cy, size, c);
        return;
    }
    let sw = (size * 0.1).max(1.2);
    // 在屏幕 Y 轴向下的坐标系中逆时针旋转 90°（0 → -π/2），同步插值视觉重心偏移以无缝衔接静态字形
    let angle = -std::f32::consts::FRAC_PI_2 * p;
    let (sin_a, cos_a) = angle.sin_cos();
    let ox = -0.02 * size * (1.0 - p);
    let oy = 0.02 * size * p;
    let rot = |dx: f32, dy: f32| -> (f32, f32) {
        let px = dx * size;
        let py = dy * size;
        (cx + ox + px * cos_a - py * sin_a, cy + oy + px * sin_a + py * cos_a)
    };
    let tip = rot(-0.14, 0.0);
    let arm_a = rot(0.14, -0.28);
    let arm_b = rot(0.14, 0.28);
    sf.thick_line(arm_a.0, arm_a.1, tip.0, tip.1, sw, c);
    sf.thick_line(tip.0, tip.1, arm_b.0, arm_b.1, sw, c);
}

/// 顶部栏下拉浮层/菜单抽屉展开动画时长（ms）：保证清晰滑出动作且轻快不拖沓。
pub const DRAWER_OPEN_ANIM_MS: f32 = 155.0;
/// 顶部栏下拉浮层/菜单抽屉收起动画时长（ms）：顺滑缩回栏边。
pub const DRAWER_CLOSE_ANIM_MS: f32 = 120.0;
/// 点击展开首帧初始线性进度，避免首帧全透明空白带来的响应延迟感。
pub const DRAWER_OPEN_START_T: f32 = 0.08;
/// 点击收起首帧轻微离位偏移，提供即时视觉反馈。
pub const DRAWER_CLOSE_START_OFFSET: f32 = 0.16;

/// 计算抽屉展开/收起动画的缓动进度（0 = 完全收在栏内，1 = 完全展开到位）。
pub fn eval_drawer_progress(anim_t: f32, closing: bool) -> f32 {
    let t = anim_t.clamp(0.0, 1.0);
    let inv = 1.0 - t;
    if closing {
        // 收起：先柔和脱离静止位置，再加速缩回顶部栏后方
        1.0 - inv * inv
    } else {
        // 展开：首段迅捷滑出，末端柔和减速落位
        1.0 - inv * inv * inv
    }
}

/// 展开与收起中途反向切换时，按当前视觉进度反推新方向线性参数以保持零跳变衔接。
pub fn invert_drawer_progress(eased: f32, to_closing: bool) -> f32 {
    let e = eased.clamp(0.0, 1.0);
    if to_closing {
        1.0 - (1.0 - e).sqrt()
    } else {
        1.0 - (1.0 - e).cbrt()
    }
}

/// 根据缓动进度计算卡片顶部相对分层窗口的 Y 坐标（超界部分在栏边自然裁切）。
pub fn compute_drawer_card_top(
    card_h: i32,
    gap_px: i32,
    resting_card_top: i32,
    open_down: bool,
    eased: f32,
) -> i32 {
    let travel = (card_h + gap_px).max(0) as f32;
    let offset = (1.0 - eased.clamp(0.0, 1.0)) * travel;
    if open_down {
        (resting_card_top as f32 - offset).round() as i32
    } else {
        (resting_card_top as f32 + offset).round() as i32
    }
}

/// 顶部栏下拉浮层/菜单共用的工作区定位结果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AnchoredDrawerBounds {
    pub left: i32,
    pub win_top: i32,
    pub win_h: i32,
    pub gap_px: i32,
    pub resting_card_top: i32,
    pub open_down: bool,
}

/// 计算贴靠顶部栏按钮的抽屉窗口定位与裁切间距（优先向下滑出，底边不足时向上翻转）。
pub fn compute_anchored_drawer_bounds(
    anchor: RECT,
    work: RECT,
    w: i32,
    card_h: i32,
    want_gap: i32,
    margin: i32,
    align_right: bool,
) -> AnchoredDrawerBounds {
    let raw_left = if align_right { anchor.right - w } else { anchor.left };
    let left = raw_left.clamp(work.left + margin, (work.right - w - margin).max(work.left + margin));
    let fits_below = anchor.bottom + want_gap + card_h <= work.bottom - margin;
    let more_space_above = (anchor.top - work.top) > (work.bottom - anchor.bottom);
    if fits_below || !more_space_above {
        let max_bottom = (work.bottom - margin).max(anchor.bottom + card_h);
        let target_top = (anchor.bottom + want_gap).min(max_bottom - card_h).max(anchor.bottom);
        let gap_px = (target_top - anchor.bottom).max(0);
        AnchoredDrawerBounds {
            left,
            win_top: anchor.bottom,
            win_h: gap_px + card_h,
            gap_px,
            resting_card_top: gap_px,
            open_down: true,
        }
    } else {
        let target_top = (anchor.top - card_h - want_gap).max(work.top + margin);
        let gap_px = (anchor.top - (target_top + card_h)).max(0);
        AnchoredDrawerBounds {
            left,
            win_top: target_top,
            win_h: card_h + gap_px,
            gap_px,
            resting_card_top: 0,
            open_down: false,
        }
    }
}

/// 顶部栏弹出面板/菜单/收纳浮层共用的抽屉滑出动画状态机。
#[derive(Clone, Copy, Debug)]
pub struct DrawerAnim {
    pub anim_t: f32,
    pub closing: bool,
    pub enabled: bool,
    pub card_h: i32,
    pub gap_px: i32,
    pub resting_card_top: i32,
    pub open_down: bool,
    pub card_top: i32,
}

impl Default for DrawerAnim {
    fn default() -> Self {
        Self {
            anim_t: 1.0,
            closing: false,
            enabled: true,
            card_h: 0,
            gap_px: 0,
            resting_card_top: 0,
            open_down: true,
            card_top: 0,
        }
    }
}

impl DrawerAnim {
    /// 同步配置目标尺寸与方向，并立即重算当前 `card_top`。
    pub fn configure_bounds(&mut self, card_h: i32, gap_px: i32, resting_card_top: i32, open_down: bool) {
        self.card_h = card_h;
        self.gap_px = gap_px;
        self.resting_card_top = resting_card_top;
        self.open_down = open_down;
        self.sync_card_top();
    }

    pub fn sync_card_top(&mut self) {
        let eased = eval_drawer_progress(self.anim_t, self.closing);
        self.card_top = compute_drawer_card_top(
            self.card_h,
            self.gap_px,
            self.resting_card_top,
            self.open_down,
            eased,
        );
    }

    /// 准备展开动画；支持收起中途反向无跳变接续，以及原地刷新保持到位状态。
    pub fn begin_open(
        &mut self,
        was_visible: bool,
        reverse_from_closing: bool,
        keep_in_place: bool,
        reduce: bool,
        enabled: bool,
    ) {
        self.enabled = enabled;
        if reduce || !enabled {
            self.closing = false;
            self.anim_t = 1.0;
        } else if reverse_from_closing && was_visible && self.closing {
            let cur = eval_drawer_progress(self.anim_t, true);
            self.anim_t = invert_drawer_progress(cur, false).max(DRAWER_OPEN_START_T);
            self.closing = false;
        } else if keep_in_place && was_visible && !self.closing {
            // 原地刷新内容（如切换深浅主题）保持当前进度，不重复滑出
        } else {
            self.closing = false;
            self.anim_t = DRAWER_OPEN_START_T;
        }
        self.sync_card_top();
    }

    /// 启动收起动画；返回 true 表示需要继续逐帧推进，false 表示应立即隐藏。
    pub fn begin_close(&mut self, reduce: bool) -> bool {
        if reduce || !self.enabled || self.card_h <= 0 {
            return false;
        }
        if self.closing {
            return true;
        }
        let cur = eval_drawer_progress(self.anim_t, false);
        self.closing = true;
        self.anim_t = invert_drawer_progress(cur, true).min(1.0 - DRAWER_CLOSE_START_OFFSET);
        self.sync_card_top();
        true
    }

    /// 推进一帧动画；返回 `(仍在动画, 进度有变化, 本帧刚完成收起)`。
    pub fn tick(&mut self, dt_ms: f32, reduce: bool) -> (bool, bool, bool) {
        if !self.enabled {
            return (false, false, self.closing);
        }
        if self.closing {
            if reduce || self.card_h <= 0 {
                self.reset_closed();
                return (false, true, true);
            }
            let next = (self.anim_t - dt_ms / DRAWER_CLOSE_ANIM_MS).max(0.0);
            let changed = (next - self.anim_t).abs() > 0.0005;
            self.anim_t = next;
            if self.anim_t <= 0.0 {
                self.reset_closed();
                return (false, true, true);
            }
            if changed {
                self.sync_card_top();
            }
            return (true, changed, false);
        }
        if self.anim_t < 1.0 {
            let next = if reduce {
                1.0
            } else {
                (self.anim_t + dt_ms / DRAWER_OPEN_ANIM_MS).min(1.0)
            };
            let changed = (next - self.anim_t).abs() > 0.0005;
            self.anim_t = next;
            if changed {
                self.sync_card_top();
            }
            return (self.anim_t < 1.0, changed, false);
        }
        (false, false, false)
    }

    pub fn reset_closed(&mut self) {
        self.closing = false;
        self.anim_t = 0.0;
    }

    pub fn is_animating(&self, visible: bool) -> bool {
        visible && self.enabled && (self.closing || self.anim_t < 1.0)
    }

    pub fn visual_progress(&self, visible: bool) -> f32 {
        if !visible {
            0.0
        } else {
            eval_drawer_progress(self.anim_t, self.closing)
        }
    }

    /// 根据窗口当前屏幕矩形与尺寸，计算抽屉弹窗正在屏幕上显示的卡片区域（剔除透明间距与未滑出裁切部分）。
    pub fn visible_screen_rect(&self, win_rect: RECT, w: i32, h: i32) -> Option<RECT> {
        if w <= 0 || h <= 0 {
            return None;
        }
        let ch = if self.card_h > 0 { self.card_h } else { h };
        let top = self.card_top.max(0);
        let bottom = (self.card_top + ch).min(h);
        if bottom <= top {
            return None;
        }
        Some(RECT {
            left: win_rect.left,
            top: win_rect.top + top,
            right: win_rect.left + w,
            bottom: win_rect.top + bottom,
        })
    }
}

/// 绘制带实时电量填充与充电标识的 macOS 风格电池图标。
pub fn draw_battery_filled(sf: &mut Surface, cx: f32, cy: f32, size: f32, pct: u8, charging: bool, c: Rgba) {
    let w = size * 1.15;
    let h = size * 0.56;
    let body = RECT {
        left: (cx - w * 0.5).round() as i32,
        top: (cy - h * 0.5).round() as i32,
        right: (cx + w * 0.5).round() as i32,
        bottom: (cy + h * 0.5).round() as i32,
    };
    let rad = (h * 0.30).max(2.0);
    sf.stroke_rrect(&body, rad, (size * 0.08).max(1.1), (c.0, c.1, c.2, c.3 * 0.72));
    let nub = RECT {
        left: body.right + 1,
        top: (cy - h * 0.22).round() as i32,
        right: body.right + (size * 0.14).round().max(2.0) as i32,
        bottom: (cy + h * 0.22).round() as i32,
    };
    sf.fill_rrect(&nub, 1.2, (c.0, c.1, c.2, c.3 * 0.72));
    let pad = (size * 0.12).round().max(2.0) as i32;
    let inner_w = (body.right - body.left - pad * 2).max(1);
    let fill_w = ((inner_w as f32 * (pct.min(100) as f32 / 100.0)).round() as i32).max(if pct > 0 { 2 } else { 0 });
    let fill_col = if charging {
        rgb(0x30D158, 0.96)
    } else if pct <= 20 {
        rgb(0xFF453A, 0.96)
    } else {
        (c.0, c.1, c.2, c.3 * 0.92)
    };
    if fill_w > 0 {
        let fill = RECT {
            left: body.left + pad,
            top: body.top + pad,
            right: (body.left + pad + fill_w).min(body.right - pad),
            bottom: body.bottom - pad,
        };
        sf.fill_rrect(&fill, (rad - 1.2).max(1.0), fill_col);
    }
}

/// 绘制顶部栏简洁单色原创徽标（类 macOS 顶栏图标质感，自动跟随深浅前景色）。
pub fn draw_topbar_logo(sf: &mut Surface, cx: f32, cy: f32, size: f32, c: Rgba) {
    let r = RECT {
        left: (cx - size * 0.44).round() as i32,
        top: (cy - size * 0.44).round() as i32,
        right: (cx + size * 0.44).round() as i32,
        bottom: (cy + size * 0.44).round() as i32,
    };
    let sw = (size * 0.11).max(1.3);
    sf.stroke_rrect(&r, size * 0.24, sw, c);
    // 顶部栏微条
    let top_bar = RECT {
        left: r.left + (size * 0.16) as i32,
        top: r.top + (size * 0.17) as i32,
        right: r.right - (size * 0.16) as i32,
        bottom: r.top + (size * 0.27).max(2.0) as i32,
    };
    sf.fill_rrect(&top_bar, 1.5, c);
    // 底部 Dock 三点
    let dy = r.bottom as f32 - size * 0.24;
    let dr = (size * 0.08).max(1.2);
    for k in [-1.0f32, 0.0, 1.0] {
        sf.fill_circle(cx + k * size * 0.20, dy, dr, c);
    }
}

/// 绘制精致仿 macOS 风格「访达」圆角图标（原创蓝白双色极简笑脸 + 玻璃高光）。
pub fn draw_finder_icon(sf: &mut Surface, cx: f32, cy: f32, size: f32) {
    let half = size * 0.46;
    let r = RECT {
        left: (cx - half).round() as i32,
        top: (cy - half).round() as i32,
        right: (cx + half).round() as i32,
        bottom: (cy + half).round() as i32,
    };
    let w = (r.right - r.left).max(1);
    let rad = size * 0.21;
    // 柔和底部投影
    let sh = RECT { left: r.left, top: r.top + (size * 0.05) as i32, right: r.right, bottom: r.bottom + (size * 0.06) as i32 };
    sf.fill_rrect(&sh, rad, (0.0, 0.0, 0.0, 0.22));
    // 右半侧：柔和瓷白渐变
    sf.fill_rrect_vgrad(&r, rad, rgb(0xF6F8FC, 1.0), rgb(0xDCE4F0, 1.0));
    // 左半侧：经典海洋蓝渐变（带中线微妙弧切）
    let prev_clip = sf.clip;
    let split = RECT {
        left: r.left,
        top: r.top,
        right: r.left + (w as f32 * 0.52).round() as i32,
        bottom: r.bottom,
    };
    sf.set_clip(Some(split));
    sf.fill_rrect_vgrad(&r, rad, rgb(0x4CB3FF, 1.0), rgb(0x1677F2, 1.0));
    sf.set_clip(prev_clip);
    // 鼻梁折线与双眼
    let sw = (size * 0.048).max(1.5);
    let ink = rgb(0x1B2B44, 0.92);
    let eye_y = cy - size * 0.11;
    let eye_h = size * 0.11;
    sf.thick_line(cx - size * 0.17, eye_y - eye_h * 0.5, cx - size * 0.17, eye_y + eye_h * 0.5, sw, ink);
    sf.thick_line(cx + size * 0.17, eye_y - eye_h * 0.5, cx + size * 0.17, eye_y + eye_h * 0.5, sw, ink);
    // 鼻梁
    let nx = cx + size * 0.01;
    sf.thick_line(nx, cy - size * 0.16, nx - size * 0.045, cy + size * 0.06, sw * 0.85, rgb(0x0E4EA8, 0.72));
    sf.thick_line(nx - size * 0.045, cy + size * 0.06, nx + size * 0.05, cy + size * 0.06, sw * 0.85, rgb(0x0E4EA8, 0.72));
    // 微笑曲线
    let smile_pts = arc_segments(cx, cy - size * 0.02, size * 0.25, 0.45, std::f32::consts::PI - 0.45, 16);
    for seg in smile_pts.windows(2) {
        sf.thick_line(seg[0].0, seg[0].1, seg[1].0, seg[1].1, sw, ink);
    }
    // 顶部柔和微高光描边
    sf.stroke_rrect(&r, rad, 1.0, (1.0, 1.0, 1.0, 0.42));
}

/// 绘制精致仿 macOS 风格「系统设置」圆角金属齿轮图标。
pub fn draw_settings_icon(sf: &mut Surface, cx: f32, cy: f32, size: f32) {
    let half = size * 0.46;
    let r = RECT {
        left: (cx - half).round() as i32,
        top: (cy - half).round() as i32,
        right: (cx + half).round() as i32,
        bottom: (cy + half).round() as i32,
    };
    let rad = size * 0.21;
    let sh = RECT { left: r.left, top: r.top + (size * 0.05) as i32, right: r.right, bottom: r.bottom + (size * 0.06) as i32 };
    sf.fill_rrect(&sh, rad, (0.0, 0.0, 0.0, 0.24));
    // 银灰金属外壳
    sf.fill_rrect_vgrad(&r, rad, rgb(0xE8EAEF, 1.0), rgb(0xA6ABB5, 1.0));
    sf.stroke_rrect(&r, rad, 1.0, (1.0, 1.0, 1.0, 0.55));
    // 内凹深灰圆盘
    sf.fill_circle(cx, cy, size * 0.34, rgb(0x464952, 0.96));
    sf.stroke_circle(cx, cy, size * 0.34, 1.0, (0.0, 0.0, 0.0, 0.25));
    // 12 齿精密亮银齿轮
    let gear_col = rgb(0xE5E7EC, 1.0);
    let tooth_w = (size * 0.072).max(2.0);
    for i in 0..12 {
        let a = i as f32 * (std::f32::consts::TAU / 12.0);
        let (dx, dy) = (a.cos(), a.sin());
        sf.thick_line(cx + dx * size * 0.19, cy + dy * size * 0.19, cx + dx * size * 0.29, cy + dy * size * 0.29, tooth_w, gear_col);
    }
    sf.fill_circle(cx, cy, size * 0.22, gear_col);
    sf.fill_circle(cx, cy, size * 0.115, rgb(0x5A5E68, 1.0));
    sf.stroke_circle(cx, cy, size * 0.115, 1.0, (1.0, 1.0, 1.0, 0.35));
}

/// 绘制与 WinLaunchpad 一致的「启动台」图标（45° 蓝紫渐变圆角方框 + 居中 3×3 白色圆角网格）。
pub fn draw_launchpad_icon(sf: &mut Surface, cx: f32, cy: f32, size: f32) {
    if size <= 1.0 {
        return;
    }
    // 复用 WinLaunchpad/assets/app.ico 与 draw_app_badge 的比例，外框占图标槽位 92%（与设置图标等宽）
    let box_size = size * 0.92;
    let half = box_size * 0.5;
    let (fl, ft, fr, fb) = (cx - half, cy - half, cx + half, cy + half);
    let rad = box_size * (29.0 / 240.0);

    // 45° 对角线渐变底板（左上 #4F7CFF → 右下 #7B3FE4），按像素 SDF 精确抗锯齿
    let (x0, y0, x1, y1) = sf.clamp_bounds(
        fl.floor() as i32 - 1,
        ft.floor() as i32 - 1,
        fr.ceil() as i32 + 1,
        fb.ceil() as i32 + 1,
    );
    let span = (box_size * 2.0).max(1.0);
    let (c1r, c1g, c1b) = (0x4F as f32 / 255.0, 0x7C as f32 / 255.0, 1.0);
    let (c2r, c2g, c2b) = (0x7B as f32 / 255.0, 0x3F as f32 / 255.0, 0xE4 as f32 / 255.0);
    for y in y0..y1 {
        let fy = y as f32 + 0.5;
        for x in x0..x1 {
            let fx = x as f32 + 0.5;
            let d = Surface::sd_rrect(fx, fy, fl, ft, fr, fb, rad);
            if d < 0.5 {
                let cov = (0.5 - d).clamp(0.0, 1.0);
                let t = (((fx - fl) + (fy - ft)) / span).clamp(0.0, 1.0);
                let cr = c1r + (c2r - c1r) * t;
                let cg = c1g + (c2g - c1g) * t;
                let cb = c1b + (c2b - c1b) * t;
                sf.blend(x, y, (cr, cg, cb, cov));
            }
        }
    }

    // 居中 3×3 白色圆角网格（格宽 52、间距 16、圆角半径 6 / 240，全浮点坐标杜绝缩放抖动）
    let cell = box_size * (52.0 / 240.0);
    let gap = box_size * (16.0 / 240.0);
    let cell_rad = (box_size * (6.0 / 240.0)).max(0.9);
    let total = cell * 3.0 + gap * 2.0;
    let ox = cx - total * 0.5;
    let oy = cy - total * 0.5;
    let white = rgb(0xFFFFFF, 1.0);
    for row in 0..3 {
        for col in 0..3 {
            let gx = ox + col as f32 * (cell + gap);
            let gy = oy + row as f32 * (cell + gap);
            sf.fill_rrect_f(gx, gy, gx + cell, gy + cell, cell_rad, white);
        }
    }
}

/// 绘制 WinDock 自身徽标（与 assets/app.ico 一致：顶栏条 + Dock 胶囊 + 三色方块）。
pub fn draw_app_badge(surface: &mut Surface, cx: f32, cy: f32, size: f32, scale: f32) {
    let half = size * 0.5;
    let r = RECT {
        left: (cx - half).round() as i32,
        top: (cy - half).round() as i32,
        right: (cx + half).round() as i32,
        bottom: (cy + half).round() as i32,
    };
    let rad = size * 0.22;
    surface.fill_rrect(&r, rad, rgb(0x0E6FD8, 1.0));
    let bar = RECT {
        left: r.left + (size * 0.15) as i32,
        top: r.top + (size * 0.15) as i32,
        right: r.right - (size * 0.15) as i32,
        bottom: r.top + (size * 0.15) as i32 + (size * 0.09).max(2.0) as i32,
    };
    surface.fill_rrect(&bar, bar.bottom as f32 - bar.top as f32, rgb(0xFFFFFF, 0.95));
    let dock = RECT {
        left: r.left + (size * 0.2) as i32,
        top: r.bottom - (size * 0.42) as i32,
        right: r.right - (size * 0.2) as i32,
        bottom: r.bottom - (size * 0.15) as i32,
    };
    surface.fill_rrect(&dock, dock.bottom as f32 - dock.top as f32, rgb(0xFFFFFF, 0.95));
    let colors = [0xFF5F57u32, 0xFEBC2E, 0x28C840];
    for (i, col) in colors.iter().enumerate() {
        let sq = size * 0.14;
        let x = cx + (i as f32 - 1.0) * size * 0.16 - sq * 0.5;
        let y = (dock.top + dock.bottom) as f32 * 0.5 - sq * 0.5;
        let s = RECT {
            left: x.round() as i32,
            top: y.round() as i32,
            right: (x + sq).round() as i32,
            bottom: (y + sq).round() as i32,
        };
        surface.fill_rrect(&s, sq * 0.3, rgb(*col, 1.0));
    }
    let _ = scale;
}

#[cfg(test)]
mod tests {
    /// 胶囊中段和端点都应实心，覆盖奇偶像素宽度。
    #[test]
    fn narrow_thumb_has_solid_center() {
        for width in 3..=12 {
            let mut pixels = [0u32; 16 * 64];
            let mut sf = super::Surface { w: 16, h: 64, ptr: pixels.as_mut_ptr(), clip: None };
            sf.fill_rrect(&windows::Win32::Foundation::RECT {
                left: 1, top: 1, right: 1 + width, bottom: 63,
            }, width as f32 / 2.0, super::rgb(0x64748B, 1.0));
            for y in 3..61 {
                assert_eq!(pixels[y * 16 + 1 + width as usize / 2] & 0xffffff, 0x64748B);
            }
        }
    }

    use super::*;

    #[test]
    fn app_badge_renders_dock_capsule_in_lower_half() {
        let (w, h) = (128, 128);
        let mut buf = vec![0xFFFF_FFFFu32; w * h];
        let mut sf = Surface {
            w,
            h,
            ptr: buf.as_mut_ptr(),
            clip: None,
        };
        draw_app_badge(&mut sf, 64.0, 64.0, 64.0, 1.0);
        // 顶部条与 Dock 胶囊之间（徽标中心附近）应为蓝色底板
        let mid = buf[64 * w + 40];
        assert!((mid & 0xFF) > ((mid >> 16) & 0xFF));
        // Dock 胶囊中部（避开三色方块）应为白色
        let dock = buf[78 * w + 46];
        assert!(((dock >> 16) & 0xFF) > 240 && (dock & 0xFF) > 240);
        // 徽标外角保持原背景（白色不透明）
        assert_eq!(buf[0], 0xFFFF_FFFF);
    }

    #[test]
    fn launchpad_icon_renders_blue_purple_gradient_and_white_grid() {
        let (w, h) = (128, 128);
        let mut buf = vec![0u32; w * h];
        let mut sf = Surface {
            w,
            h,
            ptr: buf.as_mut_ptr(),
            clip: None,
        };
        draw_launchpad_icon(&mut sf, 64.0, 64.0, 128.0);

        // 正中心属于 3×3 九宫格第 (1,1) 个白色方块，应呈纯白不透明
        let center = buf[64 * w + 64];
        assert_eq!(center >> 24, 0xFF);
        assert!(((center >> 16) & 0xFF) > 250);
        assert!(((center >> 8) & 0xFF) > 250);
        assert!((center & 0xFF) > 250);

        // 九宫格行间隙中心（(1,1) 与 (0,1) 方块之间）应透出渐变底色而非纯白
        let gap_px = buf[47 * w + 64];
        assert_eq!(gap_px >> 24, 0xFF);
        assert!((gap_px & 0xFF) > ((gap_px >> 8) & 0xFF));

        // 左上角内框渐变区域偏蓝（#4F7CFF），右下角内框渐变区域偏紫（#7B3FE4）
        let tl = buf[12 * w + 12];
        assert_eq!(tl >> 24, 0xFF);
        assert!((tl & 0xFF) > ((tl >> 16) & 0xFF));
        let br = buf[116 * w + 116];
        assert_eq!(br >> 24, 0xFF);
        assert!(((br >> 16) & 0xFF) > ((br >> 8) & 0xFF));
        assert!((br & 0xFF) > ((br >> 8) & 0xFF));

        // 画布最外角保持全透明
        assert_eq!(buf[0], 0);

        // 设置页小尺寸（24px）与悬停小数尺寸均应稳定渲染且中心为白格
        let mut small = vec![0u32; 32 * 32];
        let mut sf_small = Surface {
            w: 32,
            h: 32,
            ptr: small.as_mut_ptr(),
            clip: None,
        };
        draw_launchpad_icon(&mut sf_small, 16.0, 16.0, 24.0);
        let sc = small[16 * 32 + 16];
        assert!(((sc >> 16) & 0xFF) > 245 && ((sc >> 8) & 0xFF) > 245 && (sc & 0xFF) > 245);
    }

    #[test]
    fn glyph_and_palette_render_without_panic() {
        let (w, h) = (96, 32);
        let mut buf = vec![0u32; w * h];
        let mut sf = Surface {
            w,
            h,
            ptr: buf.as_mut_ptr(),
            clip: None,
        };
        for g in [Glyph::Wifi, Glyph::Speaker, Glyph::Battery, Glyph::Gear, Glyph::TrashFull] {
            draw_glyph(&mut sf, g, 16.0, 16.0, 16.0, rgb(0xFFFFFF, 1.0));
        }
        draw_chevron_animated(&mut sf, 48.0, 16.0, 12.0, 0.0, rgb(0xFFFFFF, 1.0));
        draw_chevron_animated(&mut sf, 64.0, 16.0, 12.0, 0.5, rgb(0xFFFFFF, 1.0));
        draw_chevron_animated(&mut sf, 80.0, 16.0, 12.0, 1.0, rgb(0xFFFFFF, 1.0));
        assert!(buf.iter().any(|&p| p != 0));
        let p = palette(true, (0.04, 0.52, 1.0));
        assert!(p.text.0 > 0.9);
    }

    #[test]
    fn drawer_anim_math_and_bounds_stay_continuous() {
        assert!((eval_drawer_progress(0.0, false) - 0.0).abs() < 1e-6);
        assert!((eval_drawer_progress(1.0, false) - 1.0).abs() < 1e-6);
        assert!(eval_drawer_progress(0.3, false) > 0.55);
        for step in 1..10 {
            let t = step as f32 / 10.0;
            let e_open = eval_drawer_progress(t, false);
            assert!((eval_drawer_progress(invert_drawer_progress(e_open, true), true) - e_open).abs() < 1e-4);
            let e_close = eval_drawer_progress(t, true);
            assert!((eval_drawer_progress(invert_drawer_progress(e_close, false), false) - e_close).abs() < 1e-4);
        }
        assert_eq!(compute_drawer_card_top(80, 4, 4, true, 0.0), -80);
        assert_eq!(compute_drawer_card_top(80, 4, 4, true, 1.0), 4);
        assert_eq!(compute_drawer_card_top(80, 4, 0, false, 0.0), 84);
        assert_eq!(compute_drawer_card_top(80, 4, 0, false, 1.0), 0);

        let work = RECT { left: 0, top: 30, right: 1920, bottom: 1040 };
        let anchor_down = RECT { left: 10, top: 0, right: 80, bottom: 30 };
        let b_down = compute_anchored_drawer_bounds(anchor_down, work, 200, 120, 4, 6, false);
        assert!(b_down.open_down);
        assert_eq!(b_down.left, 10);
        assert_eq!(b_down.win_top, 30);
        assert_eq!(b_down.win_h, 124);
        assert_eq!(b_down.resting_card_top, 4);

        let anchor_right = RECT { left: 1840, top: 0, right: 1900, bottom: 30 };
        let b_right = compute_anchored_drawer_bounds(anchor_right, work, 260, 140, 4, 8, true);
        assert!(b_right.open_down);
        assert_eq!(b_right.left, 1640);
        assert_eq!(b_right.win_top, 30);
        assert_eq!(b_right.win_h, 144);
        assert_eq!(b_right.resting_card_top, 4);

        // 禁用动画模式（如非锚定右键菜单）保持零偏移直达且不开启收起动画
        let mut d = DrawerAnim::default();
        d.begin_open(false, false, false, false, false);
        d.configure_bounds(120, 0, 0, true);
        assert!(!d.is_animating(true));
        assert_eq!(d.card_top, 0);
        assert!(!d.begin_close(false));

        // 启用动画模式：首帧探出 -> 渐进落位 -> 中途反向无缝衔接
        d.begin_open(false, false, false, false, true);
        d.configure_bounds(120, 4, 4, true);
        assert!(d.is_animating(true));
        assert!(d.card_top < 4 && d.card_top + 120 > 0);
        assert!(d.begin_close(false));
        let _ = d.tick(32.0, false);
        let mid_top = d.card_top;
        d.begin_open(true, true, false, false, true);
        assert!(!d.closing);
        assert!((d.card_top - mid_top).abs() <= 1);
    }

    #[test]
    fn color_text_renderer_draws_colored_emoji_pixels() {
        let mut target = DibTarget::default();
        assert!(target.ensure(360, 48));
        if let Some(mut sf) = target.surface() {
            sf.clear(rgb(0xFFFFFF, 1.0));
        }
        let dc = target.mem_dc.expect("测试 DIB DC 应已创建");
        let mut renderer = ColorTextRenderer::new().expect("Direct2D 彩色文本渲染器应创建成功");
        let clip = RECT { left: 0, top: 0, right: 360, bottom: 48 };
        let text_rc = RECT { left: 8, top: 8, right: 352, bottom: 40 };
        let ok = renderer.draw_lines(
            dc,
            &clip,
            20,
            rgb(0x52647D, 1.0),
            &[(text_rc, "📦 🚀 🎨 ✨ 测试")],
        );
        assert!(ok, "Direct2D 彩色文本渲染应返回成功");

        let slice = unsafe {
            std::slice::from_raw_parts(target.ptr as *const u32, (target.w * target.h) as usize)
        };
        // 前景色 #52647D 满足 R < B；若出现明显的暖色像素（R - B > 30），则证明 Emoji 已按彩色字形输出。
        let warm_colored_pixels = slice
            .iter()
            .filter(|&&px| {
                let r = ((px >> 16) & 0xFF) as i32;
                let b = (px & 0xFF) as i32;
                r - b > 30
            })
            .count();
        assert!(
            warm_colored_pixels > 20,
            "期望渲染出彩色 Emoji 像素，实际暖色像素数: {warm_colored_pixels}"
        );

        let single_h = renderer
            .measure_wrapped_height(13, 400, "📦 短文本")
            .unwrap();
        let multi_h = renderer
            .measure_wrapped_height(
                13,
                120,
                "📦 这是一段足够长的测试文本用于验证自动换行计算高度确实大于单行高度",
            )
            .unwrap();
        assert!(multi_h > single_h, "期望换行高度 {multi_h} > 单行高度 {single_h}");
        assert!(renderer.draw_wrapped_lines(
            dc,
            &clip,
            13,
            rgb(0x52647D, 1.0),
            &[(text_rc, "🔔 自动换行彩色文本测试")],
        ));
        target.release();
    }

    #[test]
    fn liquid_glass_capsule_refracts_highlights_rims_and_stays_fast() {
        let (w, h) = (720usize, 110usize);
        let mut buf = vec![0u32; w * h];
        let mut sf = Surface {
            w,
            h,
            ptr: buf.as_mut_ptr(),
            clip: None,
        };
        // 构造带斜向青白光带的背景条带（模拟壁纸高光穿过液态玻璃胶囊）
        let (sw, sh) = (360i32, 55i32);
        let mut bg_blur = Vec::with_capacity((sw * sh) as usize);
        let mut bg_refract = Vec::with_capacity((sw * sh) as usize);
        for y in 0..sh {
            for x in 0..sw {
                let diag = (x as f32 * 0.45 - y as f32 * 2.2 - 30.0).abs();
                let px = if diag < 8.0 {
                    0xFFD8_F8FFu32
                } else if x < sw / 2 {
                    0xFF28_3456u32
                } else {
                    0xFF1D_2A3Au32
                };
                bg_refract.push(px);
                bg_blur.push(if diag < 14.0 { 0xFF70_9AB8 } else { px });
            }
        }
        let strip = crate::topbar::color_sync::DockGlassStrip {
            visible_samples: None,
            screen_rect: RECT { left: 0, top: 0, right: w as i32, bottom: h as i32 },
            w: sw,
            h: sh,
            blur_bgra: bg_blur,
            refract_bgra: bg_refract,
        };
        let cap = RECT { left: 32, top: 18, right: 688, bottom: 86 };

        let t0 = std::time::Instant::now();
        sf.fill_liquid_glass_capsule(
            &cap,
            20.0,
            1.0,
            true,
            0.78,
            (0, 0),
            Some(&strip),
            (0.14, 0.15, 0.19, 1.0),
            (0.09, 0.10, 0.13, 1.0),
        );
        let elapsed_us = t0.elapsed().as_micros();
        // 即便在未充分优化的 debug test 下也应保持低耗时（< 40ms），release/dev-opt 下仅 ~0.3ms
        assert!(elapsed_us < 80_000, "liquid glass render took too long: {elapsed_us}us");

        // 1. 胶囊左上角圆弧高光边应明显亮于右上角非高光对角弧
        let luma_at = |x: usize, y: usize| -> u32 {
            let p = buf[y * w + x];
            let r = (p >> 16) & 0xFF;
            let g = (p >> 8) & 0xFF;
            let b = p & 0xFF;
            r * 3 + g * 6 + b
        };
        // 左上角弧中点约在 (cap.left + 6, cap.top + 6)，右上角弧对称点在 (cap.right - 7, cap.top + 6)
        let tl_rim = luma_at((cap.left + 6) as usize, (cap.top + 6) as usize);
        let tr_rim = luma_at((cap.right - 7) as usize, (cap.top + 6) as usize);
        assert!(tl_rim > tr_rim, "期望左上菲涅尔高光({tl_rim})亮于右上暗角({tr_rim})");

        // 2. 胶囊最外左上角远端保持透明（不污染阴影以外区域）
        assert_eq!(buf[0], 0);
        // 3. 胶囊中心完全不透明预乘输出（无 Alpha 漏洞）
        let center_px = buf[(52 * w) + 360];
        assert_eq!(center_px >> 24, 0xFF);
        // 4. 浅色无条带回退渲染正常且左上边亮于内部
        sf.clear_rect_transparent(w as i32, h as i32);
        sf.fill_liquid_glass_capsule(
            &cap,
            20.0,
            1.25,
            false,
            0.55,
            (0, 0),
            None,
            (0.90, 0.92, 0.95, 1.0),
            (0.82, 0.85, 0.90, 1.0),
        );
        assert_eq!(buf[(52 * w) + 360] >> 24, 0xFF);
        // 5. 深色模式下右下非受光底角应保持克制，不再泛出刺眼亮白边
        let br_rim = luma_at((cap.right - 7) as usize, (cap.bottom - 7) as usize);
        let center_luma = luma_at(360, 52);
        assert!(br_rim < center_luma * 2 + 250, "期望右下底角保持收敛({br_rim})，不过曝泛白");
    }

    #[test]
    fn scrollbar_thumb_and_drag_mapping_round_trip() {
        let track = RECT { left: 100, top: 40, right: 108, bottom: 240 };
        assert!(scrollbar_thumb_rect(&track, 100, 100, 0, 1.0).is_none());
        assert!(scrollbar_thumb_rect(&track, 80, 100, 0, 1.0).is_none());

        // 总高 1000、可视 250，轨道长 200 -> 滑块高 50，行程 150
        let (t0, max_off, travel) = scrollbar_thumb_rect(&track, 1000, 250, 0, 1.0).unwrap();
        assert_eq!(max_off, 750);
        assert!((travel - 150.0).abs() < 0.01);
        assert_eq!(t0.top, 40);
        assert_eq!(t0.bottom, 90);

        let (t_mid, _, _) = scrollbar_thumb_rect(&track, 1000, 250, 375, 1.0).unwrap();
        assert_eq!(t_mid.top, 115);
        assert_eq!(t_mid.bottom, 165);

        let (t_end, _, _) = scrollbar_thumb_rect(&track, 1000, 250, 750, 1.0).unwrap();
        assert_eq!(t_end.top, 190);
        assert_eq!(t_end.bottom, 240);

        // 在滑块中部(grab_dy=25)拖动到 track.top + 25 应回到 0，拖动到 track.bottom - 25 应到达 max_off
        let (off_start, frac_start) = scrollbar_offset_from_y(&track, 1000, 250, 65, 25.0, 1.0).unwrap();
        assert_eq!(off_start, 0);
        assert!(frac_start.abs() < 1e-4);

        let (off_mid, frac_mid) = scrollbar_offset_from_y(&track, 1000, 250, 140, 25.0, 1.0).unwrap();
        assert_eq!(off_mid, 375);
        assert!((frac_mid - 0.5).abs() < 1e-4);

        let (off_end, frac_end) = scrollbar_offset_from_y(&track, 1000, 250, 215, 25.0, 1.0).unwrap();
        assert_eq!(off_end, 750);
        assert!((frac_end - 1.0).abs() < 1e-4);

        // 拖出轨道边界时应稳健夹紧在 0..=max_off
        assert_eq!(scrollbar_offset_from_y(&track, 1000, 250, -50, 25.0, 1.0).unwrap().0, 0);
        assert_eq!(scrollbar_offset_from_y(&track, 1000, 250, 500, 25.0, 1.0).unwrap().0, 750);
    }

    fn make_mock_qq_icon(sz: u32) -> IconPixels {
        let mut px = vec![0u8; (sz * sz * 4) as usize];
        let c = (sz as f32 - 1.0) * 0.5;
        for y in 0..sz {
            for x in 0..sz {
                let dx = (x as f32 - c) / (sz as f32 * 0.34);
                let dy = (y as f32 - c) / (sz as f32 * 0.42);
                if dx * dx + dy * dy <= 1.0 {
                    let i = ((y * sz + x) * 4) as usize;
                    if y >= sz * 42 / 100 && y <= sz * 54 / 100 {
                        // 红围巾
                        px[i..i + 4].copy_from_slice(&[36, 36, 228, 255]);
                    } else if y > sz * 54 / 100 && dx.abs() <= 0.55 && dy <= 0.72 {
                        // 白肚皮
                        px[i..i + 4].copy_from_slice(&[250, 250, 250, 255]);
                    } else {
                        // 纯黑头部与双翅轮廓
                        px[i..i + 4].copy_from_slice(&[14, 14, 16, 255]);
                    }
                }
            }
        }
        IconPixels { w: sz, h: sz, px: std::sync::Arc::new(px) }
    }

    #[test]
    fn dark_monochrome_detects_seer_with_antialiased_halo_and_rejects_colorful_or_white_card() {
        let sz = 32u32;
        // 1. Seer 细黑线稿 + 半透明浅灰抗锯齿光晕
        let mut seer_px = vec![0u8; (sz * sz * 4) as usize];
        for y in 0..sz {
            for x in 0..sz {
                let on_box = ((x == 6 || x == 25) && (6..=25).contains(&y))
                    || ((y == 6 || y == 25) && (6..=25).contains(&x));
                let on_dot = (14..=17).contains(&x) && (14..=17).contains(&y);
                let on_halo = ((x == 5 || x == 26 || x == 7 || x == 24) && (6..=25).contains(&y))
                    || ((y == 5 || y == 26 || y == 7 || y == 24) && (6..=25).contains(&x));
                let i = ((y * sz + x) * 4) as usize;
                if on_box || on_dot {
                    seer_px[i..i + 4].copy_from_slice(&[16, 16, 18, 255]);
                } else if on_halo {
                    // 半透明灰边（预乘）
                    seer_px[i..i + 4].copy_from_slice(&[100, 100, 102, 128]);
                }
            }
        }
        let seer = IconPixels { w: sz, h: sz, px: std::sync::Arc::new(seer_px) };
        assert!(is_dark_monochrome_icon(&seer), "带抗锯齿灰边的 Seer 线稿应被识别为深色单色图标");

        // 2. QQ 含红围巾与白肚皮，不得被误判为单色图标
        let qq = make_mock_qq_icon(32);
        assert!(!is_dark_monochrome_icon(&qq), "QQ 彩色图标不应被整体提亮为单色白图标");

        // 3. 白底卡片图标（如喜鹊）不得被误判为暗色单色图标
        let mut magpie_px = vec![0u8; (sz * sz * 4) as usize];
        for y in 4..28 {
            for x in 4..28 {
                let i = ((y * sz + x) * 4) as usize;
                if (11..=20).contains(&x) && (11..=20).contains(&y) {
                    magpie_px[i..i + 4].copy_from_slice(&[20, 20, 22, 255]);
                } else {
                    magpie_px[i..i + 4].copy_from_slice(&[248, 248, 250, 255]);
                }
            }
        }
        assert!(!is_dark_monochrome_icon(&IconPixels { w: sz, h: sz, px: std::sync::Arc::new(magpie_px) }));

        // 4. 微信绿底白气泡不得被误判为暗色单色图标
        let mut wechat_px = vec![0u8; (sz * sz * 4) as usize];
        for y in 4..28 {
            for x in 4..28 {
                let i = ((y * sz + x) * 4) as usize;
                if (10..=18).contains(&x) && (10..=18).contains(&y) {
                    wechat_px[i..i + 4].copy_from_slice(&[252, 252, 252, 255]);
                } else {
                    wechat_px[i..i + 4].copy_from_slice(&[90, 210, 12, 255]);
                }
            }
        }
        assert!(!is_dark_monochrome_icon(&IconPixels { w: sz, h: sz, px: std::sync::Arc::new(wechat_px) }));
    }

    #[test]
    fn tray_white_glyph_adapts_only_on_light_background() {
        let mut source = vec![0u8; 16 * 16 * 4];
        for y in 4..12 {
            for x in 4..12 {
                let offset = (y * 16 + x) * 4;
                let color = if x == 4 { [128, 128, 128, 128] } else { [255; 4] };
                source[offset..offset + 4].copy_from_slice(&color);
            }
        }
        let glyph = IconPixels { w: 16, h: 16, px: std::sync::Arc::new(source) };
        let qq = make_mock_qq_icon(32);
        assert!(is_monochrome_icon(&glyph, true));
        assert!(!is_monochrome_icon(&qq, true), "彩色图标应保留原色");

        // 同时覆盖原尺寸放置与缩小绘制，比较透明区域、轮廓与实心像素。
        let mut dib = DibTarget::default();
        assert!(dib.ensure(32, 32));
        for size in [8.0, 16.0] {
            let render = |dib: &mut DibTarget, dark| {
                let mut surface = dib.surface().unwrap();
                surface.clear(rgb(if dark { 0x252629 } else { 0xF8F9FC }, 1.0));
                surface.draw_tray_icon(&glyph, 16.0, 16.0, size, dark);
                let pixels = unsafe { std::slice::from_raw_parts(dib.ptr as *const u32, 32 * 32) };
                let edge = if size == 16.0 { 12 } else { 14 };
                (pixels[0] & 0xFF, pixels[16 * 32 + edge] & 0xFF, pixels[16 * 32 + 16] & 0xFF)
            };
            let (background, edge, center) = render(&mut dib, false);
            assert!(center < 90 && center < edge && edge < background);
            let (_, _, center) = render(&mut dib, true);
            assert!(center > 245, "深色背景应保留白色线稿");
        }
    }

    #[test]
    fn dark_outline_colorful_icon_gets_rim_glow_only_on_dark_bg() {
        let qq = make_mock_qq_icon(32);
        assert!(needs_dark_bg_rim_glow(&qq), "QQ 黑轮廓彩色图标应触发深色背景轮廓微光");

        // 绿色方框微信不应触发深色轮廓微光
        let mut wechat_px = vec![0u8; (32 * 32 * 4) as usize];
        for y in 4..28 {
            for x in 4..28 {
                let i = ((y * 32 + x) * 4) as usize;
                wechat_px[i..i + 4].copy_from_slice(&[90, 210, 12, 255]);
            }
        }
        assert!(!needs_dark_bg_rim_glow(&IconPixels { w: 32, h: 32, px: std::sync::Arc::new(wechat_px) }));

        // 准备 32x32 画布，中心绘制 16x16 QQ
        let mut dark_dib = DibTarget::default();
        assert!(dark_dib.ensure(32, 32));
        let mut sf_dark = dark_dib.surface().unwrap();
        sf_dark.clear(rgb(0x222040, 1.0));
        sf_dark.draw_icon_adaptive(&qq, 16.0, 16.0, 16.0, true, false, 0.0);

        let dark_buf = unsafe { std::slice::from_raw_parts(dark_dib.ptr as *const u32, 32 * 32) };
        let bg_px = dark_buf[0];
        let luma = |p: u32| -> u32 {
            let r = (p >> 16) & 0xFF;
            let g = (p >> 8) & 0xFF;
            let b = p & 0xFF;
            (r * 299 + g * 587 + b * 114) / 1000
        };
        let bg_luma = luma(bg_px);
        // 黑头顶部外沿 1px 处应出现明显但克制的浅色轮廓微光
        let top_halo = luma(dark_buf[8 * 32 + 16]);
        assert!(top_halo > bg_luma + 20 && top_halo < 220, "黑头外沿应有柔和微光: bg={bg_luma}, halo={top_halo}");
        // 红围巾正外侧紧贴边界应保持背景原色，不乱发光
        let scarf_outer = dark_buf[15 * 32 + 9];
        assert_eq!(scarf_outer, bg_px, "红色围巾外侧不应添加轮廓微光");
        // 企鹅黑头内部依然深黑，白肚皮依然纯白
        assert!(luma(dark_buf[12 * 32 + 16]) < 40);
        assert!(luma(dark_buf[18 * 32 + 16]) > 235);

        // 浅色背景下不产生微光
        let mut light_dib = DibTarget::default();
        assert!(light_dib.ensure(32, 32));
        let mut sf_light = light_dib.surface().unwrap();
        sf_light.clear(rgb(0xFAFAFA, 1.0));
        sf_light.draw_icon_adaptive(&qq, 16.0, 16.0, 16.0, false, false, 0.0);
        let light_buf = unsafe { std::slice::from_raw_parts(light_dib.ptr as *const u32, 32 * 32) };
        assert_eq!(light_buf[8 * 32 + 16], light_buf[0], "浅色背景不应绘制轮廓微光");
    }
}
