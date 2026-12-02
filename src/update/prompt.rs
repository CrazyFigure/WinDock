//! 独立的新版提示窗口。窗口消息只操作提示界面，通过主窗口启动更新。

use std::sync::OnceLock;

use windows::core::w;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_USE_IMMERSIVE_DARK_MODE};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, DeleteObject, EndPaint, InvalidateRect, PtInRect, HFONT, HGDIOBJ,
    PAINTSTRUCT, SRCCOPY,
};
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::HiDpi::AdjustWindowRectExForDpi;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT, VK_ESCAPE, VK_RETURN,
    VK_SPACE, VK_TAB,
};
use windows::Win32::UI::WindowsAndMessaging::*;

use super::{UpdateBundle, VERSION};
use crate::config::Appearance;
use crate::ui::{
    accent_from_config, draw_app_badge, draw_button, draw_text, make_font, palette, BtnStyle,
    DibTarget, Palette, TextAlign,
};
use crate::win32::{dp, get_x_lparam, get_y_lparam, hinstance, monitor_at_cursor};

pub const WM_APP_UPDATE_PROMPT: u32 = WM_APP + 52;
const STYLE: WINDOW_STYLE = WINDOW_STYLE(WS_CAPTION.0 | WS_SYSMENU.0 | WS_POPUP.0);
const EX_STYLE: WINDOW_EX_STYLE = WS_EX_TOOLWINDOW;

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
    /// 在鼠标所在显示器居中显示提示，后台发现更新时保留当前窗口焦点。
    pub fn open(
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
        let mut frame = RECT {
            right: dp(420, dpi),
            bottom: dp(148, dpi),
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
        });
        view.set_dpi(dpi);
        unsafe {
            AdjustWindowRectExForDpi(&mut frame, STYLE, false, EX_STYLE, dpi)?;
            let w = frame.right - frame.left;
            let h = frame.bottom - frame.top;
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
            let prompt = Self { hwnd, view };
            prompt.set_frame_theme();
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            let _ = SetWindowPos(
                hwnd,
                HWND_TOP,
                0,
                0,
                0,
                0,
                SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
            );
            Ok(prompt)
        }
    }

    pub fn take_response(&mut self) -> Option<bool> {
        self.view
            .response
            .take()
            .map(|button| button == Button::Install)
    }

    pub fn sync_theme(&mut self, appearance: &Appearance) {
        let dark = appearance.is_dark();
        let colors = palette(dark, accent_from_config(appearance));
        if dark != self.view.dark || colors.accent != self.view.colors.accent {
            self.view.dark = dark;
            self.view.colors = colors;
            self.set_frame_theme();
            invalidate(self.hwnd);
        }
    }

    fn set_frame_theme(&self) {
        let dark = u32::from(self.view.dark);
        unsafe {
            let _ = DwmSetWindowAttribute(
                self.hwnd,
                DWMWA_USE_IMMERSIVE_DARK_MODE,
                (&dark as *const u32).cast(),
                4,
            );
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
                PtInRect(&rect, point).as_bool().then_some(button)
            })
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
                    for (button, rect) in buttons {
                        let hover = self.hover == Some(button);
                        let pressed = hover && self.pressed == Some(button);
                        if button == Button::Install {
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
                                "稍后",
                                btn,
                                &rect,
                                p.text,
                                TextAlign::Center,
                                true,
                                false,
                            );
                        }
                        if self.keyboard_focus == Some(button) {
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
        self.response.get_or_insert(button);
        unsafe {
            let _ = PostMessageW(self.owner, WM_APP_UPDATE_PROMPT, WPARAM(0), LPARAM(0));
        }
    }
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
    static RESULT: OnceLock<windows::core::Result<()>> = OnceLock::new();
    RESULT
        .get_or_init(|| unsafe {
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
            Ok(())
        })
        .clone()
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
        WM_DPICHANGED => {
            view.set_dpi((wparam.0 & 0xffff) as u32);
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
                Some(Button::Later) => Button::Install,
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
    use crate::update::Channel;
    use windows::Win32::Graphics::Gdi::UpdateWindow;

    #[test]
    fn native_prompt_paints_both_themes_and_reports_button_choices() {
        let mut appearance = Appearance {
            theme: "light".into(),
            ..Appearance::default()
        };
        let bundle = UpdateBundle {
            version: "1.2.3".into(),
            channel: Channel::GitHub,
            notes: Vec::new(),
            local_path: None,
        };
        // 无主窗口时，选择通知进入当前测试线程的消息队列。
        let mut prompt = Prompt::open(HWND::default(), &appearance, &bundle).unwrap();
        let hwnd = prompt.hwnd;
        unsafe {
            assert!(IsWindowVisible(hwnd).as_bool());
            let _ = UpdateWindow(hwnd);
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
