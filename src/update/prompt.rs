//! 独立的新版提示窗口。窗口消息只操作提示界面，通过主窗口启动更新。

use std::sync::OnceLock;

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_USE_IMMERSIVE_DARK_MODE};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, DeleteObject, EndPaint, GetStockObject, InvalidateRect, PtInRect,
    SetBkColor, SetDCBrushColor, SetTextColor, DC_BRUSH, HFONT, HGDIOBJ, PAINTSTRUCT, SRCCOPY,
};
use windows::Win32::UI::Controls::{SetWindowTheme, WM_MOUSELEAVE};
use windows::Win32::UI::HiDpi::AdjustWindowRectExForDpi;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT, VK_ESCAPE, VK_RETURN,
    VK_SPACE, VK_TAB,
};
use windows::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::*;

use super::{ReleaseNote, UpdateBundle, VERSION};
use crate::config::Appearance;
use crate::ui::{
    accent_from_config, draw_app_badge, draw_button, draw_text, make_font, palette, rgb,
    to_colorref, BtnStyle, DibTarget, Palette, TextAlign,
};
use crate::win32::{dp, get_x_lparam, get_y_lparam, hinstance, monitor_at_cursor, wide};

pub const WM_APP_UPDATE_PROMPT: u32 = WM_APP + 52;
const STYLE: WINDOW_STYLE =
    WINDOW_STYLE(WS_CAPTION.0 | WS_SYSMENU.0 | WS_POPUP.0 | WS_CLIPCHILDREN.0);
// 与 WinLaunchpad 一样置顶，在后台检测结束时就能看到更新页。
const EX_STYLE: WINDOW_EX_STYLE = WINDOW_EX_STYLE(WS_EX_TOOLWINDOW.0 | WS_EX_TOPMOST.0);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Button {
    Later,
    Install,
}

pub struct Prompt {
    hwnd: HWND,
    // 窗口过程借用 View。先销毁窗口并清除指针，再释放视图。
    view: Box<View>,
}

impl Prompt {
    /// 在鼠标所在显示器居中打开独立更新页，包含待安装版本的日志。
    pub fn open(
        owner: HWND,
        appearance: &Appearance,
        bundle: &UpdateBundle,
    ) -> windows::core::Result<Self> {
        let prompt = Self::create(owner, appearance, bundle)?;
        prompt.show(SW_SHOW)?;
        unsafe {
            let _ = SetForegroundWindow(prompt.hwnd);
        }
        Ok(prompt)
    }

    /// 只有窗口实际可见才算提醒成功，避免启动时的隐藏或最小化状态消耗本次提醒。
    fn show(&self, command: SHOW_WINDOW_CMD) -> windows::core::Result<()> {
        unsafe {
            let _ = ShowWindow(self.hwnd, command);
            let visible = || IsWindowVisible(self.hwnd).as_bool() && !IsIconic(self.hwnd).as_bool();
            if !visible() {
                // 恢复时先不抢焦点，正式打开后由调用方统一请求前台。
                let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
                if !visible() {
                    return Err(windows::core::Error::new(E_FAIL, "更新提示窗口未显示"));
                }
            }
        }
        Ok(())
    }

    /// 创建并布局窗口，交给调用方选择何时显示。
    fn create(
        owner: HWND,
        appearance: &Appearance,
        bundle: &UpdateBundle,
    ) -> windows::core::Result<Self> {
        register_class()?;
        let monitor = monitor_at_cursor();
        let dpi = monitor.as_ref().map_or(96, |m| m.dpi);
        let work = monitor.map_or(
            RECT {
                left: 0,
                top: 0,
                right: 1024,
                bottom: 768,
            },
            |m| m.work,
        );
        let notes = format_notes(&bundle.notes);
        let height = if notes.is_empty() { 148 } else { 388 };
        let mut frame = RECT {
            right: dp(500, dpi),
            bottom: dp(height, dpi),
            ..Default::default()
        };
        let dark = appearance.is_dark();
        let mut view = Box::new(View {
            owner,
            title: format!("发现新版本 v{}", bundle.version),
            details: format!("当前版本 v{VERSION} · {}", bundle.channel.name()),
            dark,
            colors: palette(dark, accent_from_config(appearance)),
            dpi,
            fonts: [HFONT::default(); 3],
            target: DibTarget::default(),
            hover: None,
            pressed: None,
            keyboard_focus: None,
            response: None,
            notes: HWND::default(),
            status: None,
        });
        view.set_dpi(dpi);
        unsafe {
            AdjustWindowRectExForDpi(&mut frame, STYLE, false, EX_STYLE, dpi)?;
            let w = (frame.right - frame.left).min(work.right - work.left);
            let h = (frame.bottom - frame.top).min(work.bottom - work.top);
            let hwnd = CreateWindowExW(
                EX_STYLE,
                w!("WinDockUpdatePrompt"),
                w!("WinDock 更新"),
                STYLE,
                work.left + (work.right - work.left - w).max(0) / 2,
                work.top + (work.bottom - work.top - h).max(0) / 2,
                w,
                h,
                None,
                None,
                hinstance(),
                Some((&mut *view as *mut View).cast()),
            )?;
            let mut prompt = Self { hwnd, view };
            if !notes.is_empty() {
                let edit = create_notes(hwnd, &notes)?;
                prompt.view.notes = edit;
                layout_notes(hwnd, edit, dpi, prompt.view.fonts[1]);
            }
            prompt.set_window_theme();
            Ok(prompt)
        }
    }

    pub fn take_response(&mut self) -> Option<bool> {
        self.view
            .response
            .take()
            .map(|button| button == Button::Install)
    }

    /// 下载时禁止重复确认，失败后同一个按钮可直接重试。
    pub fn show_status(&mut self, text: String, working: bool, failed: bool) {
        self.view.status = Some(InstallStatus {
            text,
            working,
            failed,
        });
        invalidate(self.hwnd);
    }

    pub fn sync_theme(&mut self, appearance: &Appearance) {
        let dark = appearance.is_dark();
        let colors = palette(dark, accent_from_config(appearance));
        if dark != self.view.dark || colors.accent != self.view.colors.accent {
            self.view.dark = dark;
            self.view.colors = colors;
            self.set_window_theme();
            invalidate(self.hwnd);
            if !self.view.notes.is_invalid() {
                invalidate(self.view.notes);
            }
        }
    }

    /// 同步窗口标题栏和系统日志滚动条的深浅色。
    fn set_window_theme(&self) {
        let dark = u32::from(self.view.dark);
        let notes = self.view.notes;
        unsafe {
            let _ = DwmSetWindowAttribute(
                self.hwnd,
                DWMWA_USE_IMMERSIVE_DARK_MODE,
                (&dark as *const u32).cast(),
                4,
            );
            if !notes.is_invalid() {
                let theme = if dark != 0 {
                    w!("DarkMode_Explorer")
                } else {
                    w!("Explorer")
                };
                let _ = SetWindowTheme(notes, theme, None);
            }
        }
    }
}

impl Drop for Prompt {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

struct View {
    owner: HWND,
    title: String,
    details: String,
    dark: bool,
    colors: Palette,
    dpi: u32,
    fonts: [HFONT; 3],
    target: DibTarget,
    hover: Option<Button>,
    pressed: Option<Button>,
    keyboard_focus: Option<Button>,
    response: Option<Button>,
    notes: HWND,
    status: Option<InstallStatus>,
}

struct InstallStatus {
    text: String,
    working: bool,
    failed: bool,
}

impl View {
    /// 用逻辑像素重建字体，跨显示器移动时与窗口边框同步缩放。
    fn set_dpi(&mut self, dpi: u32) {
        self.delete_fonts();
        self.dpi = dpi;
        self.fonts = [
            make_font(dp(20, dpi), 650),
            make_font(dp(13, dpi), 400),
            make_font(dp(13, dpi), 600),
        ];
    }

    fn delete_fonts(&self) {
        for font in self.fonts {
            if !font.is_invalid() {
                unsafe {
                    let _ = DeleteObject(HGDIOBJ(font.0));
                }
            }
        }
    }

    /// 命中检测和绘制共用按钮矩形。
    fn buttons(&self, w: i32, h: i32) -> [(Button, RECT); 2] {
        let px = |v| dp(v, self.dpi);
        let right = w - px(20);
        let bottom = h - px(16);
        [
            (
                Button::Later,
                RECT {
                    left: right - px(204),
                    top: bottom - px(34),
                    right: right - px(112),
                    bottom,
                },
            ),
            (
                Button::Install,
                RECT {
                    left: right - px(102),
                    top: bottom - px(34),
                    right,
                    bottom,
                },
            ),
        ]
    }

    fn hit(&self, hwnd: HWND, lparam: LPARAM) -> Option<Button> {
        let client = client_rect(hwnd);
        let point = POINT {
            x: get_x_lparam(lparam.0),
            y: get_y_lparam(lparam.0),
        };
        self.buttons(client.right, client.bottom)
            .into_iter()
            .find_map(|(button, rect)| unsafe {
                (self.button_enabled(button) && PtInRect(&rect, point).as_bool()).then_some(button)
            })
    }

    fn button_enabled(&self, button: Button) -> bool {
        button == Button::Later || !self.status.as_ref().is_some_and(|status| status.working)
    }

    /// 沿用设置页配色、应用图标和主按钮样式。
    fn paint(&mut self, hwnd: HWND) {
        unsafe {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut ps);
            let client = client_rect(hwnd);
            let (w, h) = (client.right, client.bottom);
            let px = |v| dp(v, self.dpi);
            let scale = self.dpi as f32 / 96.0;
            let buttons = self.buttons(w, h);
            if self.target.ensure(w, h) {
                if let (Some(mem), Some(mut sf)) = (self.target.mem_dc, self.target.surface()) {
                    let [title, body, btn] = self.fonts;
                    let p = &self.colors;
                    sf.clear(p.window);
                    draw_app_badge(&mut sf, px(47) as f32, px(47) as f32, 48.0 * scale, scale);
                    let title_rect = RECT {
                        left: px(86),
                        top: px(21),
                        right: w - px(20),
                        bottom: px(49),
                    };
                    let details_rect = RECT {
                        top: px(51),
                        bottom: px(74),
                        ..title_rect
                    };
                    draw_text(
                        mem,
                        &self.title,
                        title,
                        &title_rect,
                        p.text,
                        TextAlign::Left,
                        true,
                        false,
                    );
                    draw_text(
                        mem,
                        &self.details,
                        body,
                        &details_rect,
                        p.text_secondary,
                        TextAlign::Left,
                        true,
                        false,
                    );
                    if !self.notes.is_invalid() {
                        let notes = notes_bounds(client, self.dpi);
                        let card = RECT {
                            left: notes.left - px(10),
                            top: notes.top - px(8),
                            right: notes.right + px(10),
                            bottom: notes.bottom + px(8),
                        };
                        sf.fill_rrect(&card, 8.0 * scale, p.card);
                        let label = RECT {
                            left: px(20),
                            top: px(80),
                            right: card.right,
                            bottom: card.top,
                        };
                        draw_text(
                            mem,
                            "更新日志",
                            btn,
                            &label,
                            p.text,
                            TextAlign::Left,
                            true,
                            false,
                        );
                    }
                    if let Some(status) = &self.status {
                        let rect = RECT {
                            left: px(20),
                            right: buttons[0].1.left - px(8),
                            ..buttons[0].1
                        };
                        let color = if status.failed {
                            rgb(0xDC2626, 1.0)
                        } else {
                            p.text_secondary
                        };
                        draw_text(
                            mem,
                            &status.text,
                            body,
                            &rect,
                            color,
                            TextAlign::Left,
                            true,
                            false,
                        );
                    }
                    for (button, rect) in buttons {
                        let hover = self.hover == Some(button);
                        let pressed = hover && self.pressed == Some(button);
                        if button == Button::Install {
                            if self.button_enabled(button) {
                                draw_button(
                                    &mut sf,
                                    mem,
                                    &rect,
                                    "一键更新",
                                    btn,
                                    BtnStyle::Primary,
                                    hover,
                                    pressed,
                                    scale,
                                );
                            } else {
                                sf.fill_rrect(&rect, 8.0 * scale, p.control_bg);
                                draw_text(
                                    mem,
                                    "处理中",
                                    btn,
                                    &rect,
                                    p.text_secondary,
                                    TextAlign::Center,
                                    true,
                                    false,
                                );
                            }
                        } else {
                            let bg = if pressed {
                                p.separator
                            } else if hover {
                                p.card_hover
                            } else {
                                p.card
                            };
                            sf.fill_rrect(&rect, 8.0 * scale, bg);
                            draw_text(
                                mem,
                                if self.status.is_some() {
                                    "关闭"
                                } else {
                                    "稍后"
                                },
                                btn,
                                &rect,
                                p.text,
                                TextAlign::Center,
                                true,
                                false,
                            );
                        }
                        if self.keyboard_focus == Some(button) && self.button_enabled(button) {
                            let focus = RECT {
                                left: rect.left - px(2),
                                top: rect.top - px(2),
                                right: rect.right + px(2),
                                bottom: rect.bottom + px(2),
                            };
                            sf.stroke_rrect(&focus, 9.0 * scale, scale.max(1.0), p.accent);
                        }
                    }
                    let _ = BitBlt(dc, 0, 0, w, h, mem, 0, 0, SRCCOPY);
                }
            }
            let _ = EndPaint(hwnd, &ps);
        }
    }

    /// 把选择投递给主窗口，避免在弹窗消息栈内销毁当前视图。
    fn respond(&mut self, button: Button) {
        if !self.button_enabled(button) {
            return;
        }
        self.response.get_or_insert(button);
        unsafe {
            let _ = PostMessageW(self.owner, WM_APP_UPDATE_PROMPT, WPARAM(0), LPARAM(0));
        }
    }
}

/// 将待安装版本的更新说明整理为可换行、滚动和复制的系统文本。
fn format_notes(notes: &[ReleaseNote]) -> String {
    let mut lines = Vec::new();
    for note in notes.iter().filter(|note| !note.sections.is_empty()) {
        if !lines.is_empty() {
            lines.push(String::new());
        }
        let heading = if note.date.is_empty() {
            format!("v{}", note.version)
        } else {
            format!("v{}  ·  {}", note.version, note.date)
        };
        lines.push(heading);
        for section in &note.sections {
            lines.push(section.title.clone());
            lines.extend(section.items.iter().map(|item| format!("• {item}")));
        }
    }
    lines.join("\r\n")
}

/// 日志使用系统只读编辑控件处理换行、滚动和文本选择。
unsafe fn create_notes(hwnd: HWND, notes: &str) -> windows::core::Result<HWND> {
    let text = wide(notes);
    let edit = CreateWindowExW(
        WINDOW_EX_STYLE::default(),
        w!("Edit"),
        PCWSTR(text.as_ptr()),
        WINDOW_STYLE(
            WS_CHILD.0
                | WS_VISIBLE.0
                | WS_VSCROLL.0
                | (ES_MULTILINE | ES_READONLY | ES_AUTOVSCROLL) as u32,
        ),
        0,
        0,
        0,
        0,
        hwnd,
        None,
        hinstance(),
        None,
    )?;
    let _ = SetWindowSubclass(edit, Some(notes_proc), 0, 0);
    Ok(edit)
}

fn notes_bounds(client: RECT, dpi: u32) -> RECT {
    RECT {
        left: dp(30, dpi),
        top: dp(116, dpi),
        right: client.right - dp(30, dpi),
        bottom: client.bottom - dp(66, dpi),
    }
}

/// 跨屏后按新 DPI 重新排布日志并同步字体。
unsafe fn layout_notes(hwnd: HWND, edit: HWND, dpi: u32, font: HFONT) {
    let rect = notes_bounds(client_rect(hwnd), dpi);
    let _ = SendMessageW(edit, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));
    let _ = MoveWindow(
        edit,
        rect.left,
        rect.top,
        (rect.right - rect.left).max(0),
        (rect.bottom - rect.top).max(0),
        true,
    );
}

/// 文本获得焦点后，Esc 仍交给更新页关闭。
unsafe extern "system" fn notes_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _: usize,
    _: usize,
) -> LRESULT {
    if msg == WM_KEYDOWN && wparam.0 == VK_ESCAPE.0 as usize {
        if let Ok(parent) = GetParent(hwnd) {
            let _ = PostMessageW(parent, WM_CLOSE, WPARAM(0), LPARAM(0));
        }
        return LRESULT(0);
    }
    DefSubclassProc(hwnd, msg, wparam, lparam)
}

impl Drop for View {
    fn drop(&mut self) {
        self.delete_fonts();
    }
}

fn client_rect(hwnd: HWND) -> RECT {
    let mut rect = RECT::default();
    unsafe {
        let _ = GetClientRect(hwnd, &mut rect);
    }
    rect
}

fn invalidate(hwnd: HWND) {
    unsafe {
        let _ = InvalidateRect(hwnd, None, false);
    }
}

fn register_class() -> windows::core::Result<()> {
    // 仅缓存成功的注册，临时失败后允许下一次自动检查重新注册。
    static REGISTERED: OnceLock<()> = OnceLock::new();
    if REGISTERED.get().is_some() {
        return Ok(());
    }
    unsafe {
        let class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: hinstance(),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            lpszClassName: w!("WinDockUpdatePrompt"),
            ..Default::default()
        };
        if RegisterClassW(&class) == 0 {
            return Err(windows::core::Error::from_win32());
        }
    }
    let _ = REGISTERED.set(());
    Ok(())
}

/// 处理原生边框、按钮、键盘与 DPI 消息，不获取主窗口状态。
unsafe extern "system" fn window_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_NCCREATE {
        let create = &*(lparam.0 as *const CREATESTRUCTW);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
    } else if msg == WM_NCDESTROY {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
    }
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut View;
    let Some(view) = ptr.as_mut() else {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    };
    match msg {
        WM_PAINT => view.paint(hwnd),
        WM_CTLCOLORSTATIC if lparam.0 == view.notes.0 as isize => {
            // 只读编辑控件通过此消息请求主题文字色和背景色。
            let dc = windows::Win32::Graphics::Gdi::HDC(wparam.0 as *mut _);
            let bg = to_colorref(view.colors.card);
            SetTextColor(dc, to_colorref(view.colors.text));
            SetBkColor(dc, bg);
            SetDCBrushColor(dc, bg);
            return LRESULT(GetStockObject(DC_BRUSH).0 as isize);
        }
        WM_DPICHANGED => {
            let dpi = (wparam.0 & 0xffff) as u32;
            view.set_dpi(dpi);
            let notes = view.notes;
            let body = view.fonts[1];
            let r = &*(lparam.0 as *const RECT);
            let _ = SetWindowPos(
                hwnd,
                None,
                r.left,
                r.top,
                r.right - r.left,
                r.bottom - r.top,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            if !notes.is_invalid() {
                layout_notes(hwnd, notes, dpi, body);
            }
            invalidate(hwnd);
        }
        WM_MOUSEMOVE => {
            let mut tracking = TRACKMOUSEEVENT {
                cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: hwnd,
                dwHoverTime: 0,
            };
            let _ = TrackMouseEvent(&mut tracking);
            let hit = view.hit(hwnd, lparam);
            if view.hover != hit {
                view.hover = hit;
                invalidate(hwnd);
            }
        }
        WM_MOUSELEAVE => {
            view.hover = None;
            invalidate(hwnd);
        }
        WM_LBUTTONDOWN => {
            view.pressed = view.hit(hwnd, lparam);
            view.keyboard_focus = None;
            if view.pressed.is_some() {
                let _ = SetCapture(hwnd);
            }
            invalidate(hwnd);
        }
        WM_LBUTTONUP => {
            if let Some(button) = view.pressed.take() {
                if view.hit(hwnd, lparam) == Some(button) {
                    view.respond(button);
                }
                let _ = ReleaseCapture();
                invalidate(hwnd);
            }
        }
        WM_CAPTURECHANGED => {
            view.pressed = None;
            invalidate(hwnd);
        }
        WM_CLOSE => view.respond(Button::Later),
        WM_KEYDOWN if wparam.0 == VK_ESCAPE.0 as usize => view.respond(Button::Later),
        WM_KEYDOWN if wparam.0 == VK_TAB.0 as usize => {
            view.keyboard_focus = Some(match view.keyboard_focus {
                Some(Button::Later) if view.button_enabled(Button::Install) => Button::Install,
                _ => Button::Later,
            });
            invalidate(hwnd);
        }
        WM_KEYDOWN if wparam.0 == VK_RETURN.0 as usize || wparam.0 == VK_SPACE.0 as usize => {
            view.respond(view.keyboard_focus.unwrap_or(Button::Later));
        }
        _ => return DefWindowProcW(hwnd, msg, wparam, lparam),
    }
    LRESULT(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::update::{Channel, ReleaseSection};
    use windows::Win32::Graphics::Gdi::UpdateWindow;

    #[test]
    fn native_update_page_is_topmost_and_supports_notes_and_retry() {
        let mut appearance = Appearance {
            theme: "light".into(),
            ..Appearance::default()
        };
        let bundle = UpdateBundle {
            version: "1.2.3".into(),
            channel: Channel::GitHub,
            notes: vec![ReleaseNote {
                version: "1.2.3".into(),
                date: "2026-12-10".into(),
                sections: vec![ReleaseSection {
                    title: "Dock".into(),
                    items: (1..=30).map(|i| format!("更新内容 {i}")).collect(),
                }],
            }],
            local_path: None,
        };
        // 模拟首次显示被隐藏，验证恢复后窗口仍可用。
        let mut prompt = Prompt::create(HWND::default(), &appearance, &bundle).unwrap();
        let hwnd = prompt.hwnd;
        let notes = prompt.view.notes;
        prompt.show(SW_HIDE).unwrap();
        unsafe {
            assert!(IsWindowVisible(hwnd).as_bool());
            assert_ne!(
                GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST.0,
                0
            );
            assert!(IsWindowVisible(notes).as_bool());
            assert_ne!(GetWindowLongW(notes, GWL_STYLE) & ES_READONLY, 0);
            assert_eq!(
                GetWindowTextLengthW(notes) as usize,
                format_notes(&bundle.notes).encode_utf16().count()
            );
            let mut scroll = SCROLLINFO {
                cbSize: std::mem::size_of::<SCROLLINFO>() as u32,
                fMask: SIF_RANGE | SIF_PAGE,
                ..Default::default()
            };
            GetScrollInfo(notes, SB_VERT, &mut scroll).unwrap();
            assert!(scroll.nMax > scroll.nPage as i32);
            let _ = UpdateWindow(hwnd);
            let _ = UpdateWindow(notes);
        }
        assert!(prompt.view.target.mem_dc.is_some());
        let light = prompt.view.colors.window;
        appearance.theme = "dark".into();
        prompt.sync_theme(&appearance);
        unsafe {
            let _ = UpdateWindow(hwnd);
        }
        assert_ne!(prompt.view.colors.window, light);

        unsafe {
            let _ = SendMessageW(hwnd, WM_CLOSE, WPARAM(0), LPARAM(0));
            let _ = SendMessageW(hwnd, WM_KEYDOWN, WPARAM(VK_TAB.0 as usize), LPARAM(0));
            let _ = SendMessageW(hwnd, WM_KEYDOWN, WPARAM(VK_TAB.0 as usize), LPARAM(0));
            let _ = SendMessageW(hwnd, WM_KEYDOWN, WPARAM(VK_RETURN.0 as usize), LPARAM(0));
        }
        // 先到的关闭选择生效，随后验证键盘确认与选择的单次消费。
        assert_eq!(prompt.take_response(), Some(false));
        unsafe {
            let _ = SendMessageW(hwnd, WM_KEYDOWN, WPARAM(VK_RETURN.0 as usize), LPARAM(0));
        }
        assert_eq!(prompt.take_response(), Some(true));

        // 下载期间拦截确认，失败后仍可用同一个按钮重试。
        prompt.show_status("正在下载 50%".into(), true, false);
        unsafe {
            let _ = SendMessageW(hwnd, WM_KEYDOWN, WPARAM(VK_RETURN.0 as usize), LPARAM(0));
        }
        assert_eq!(prompt.take_response(), None);
        prompt.show_status("下载失败，可稍后重试".into(), false, true);
        unsafe {
            let _ = SendMessageW(hwnd, WM_KEYDOWN, WPARAM(VK_RETURN.0 as usize), LPARAM(0));
        }
        assert_eq!(prompt.take_response(), Some(true));
        assert_eq!(prompt.take_response(), None);
        drop(prompt);
        unsafe {
            assert!(!IsWindow(hwnd).as_bool());
            let mut msg = MSG::default();
            while PeekMessageW(
                &mut msg,
                None,
                WM_APP_UPDATE_PROMPT,
                WM_APP_UPDATE_PROMPT,
                PM_REMOVE,
            )
            .as_bool()
            {}
        }
    }
}
