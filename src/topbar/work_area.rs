//! 校对未遵守 Windows 工作区的最大化窗口和被顶栏遮挡的远控窗口。

use std::collections::HashMap;
use std::sync::mpsc::{self, Receiver};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::UI::WindowsAndMessaging::{
    GetWindowRect, IsIconic, IsWindowVisible, IsZoomed, SetWindowPos, SWP_NOACTIVATE,
    SWP_NOOWNERZORDER, SWP_NOSENDCHANGING, SWP_NOZORDER,
};

use super::TopBar;
use crate::monitor::{visible_window_rect, ReleasedTop, WinInfo};
use crate::taskbar::window_pid;
use crate::win32::{monitor_of_window, window_responsive, MonitorInfo};

#[derive(Clone, Copy)]
struct MaximizedFrame {
    monitor: MonitorInfo,
    outer: RECT,
    visible: RECT,
}

impl MaximizedFrame {
    /// 只读取真实最大化窗口的可见边界，有形的非客户区和隐形边框分别用于判断和定位。
    fn read(hwnd: HWND) -> Option<Self> {
        Self::read_for(hwnd, None)
    }

    /// 自绘远控窗口可能没有 WS_MAXIMIZE，仅允许校正仍贴合原工作区的同一会话。
    fn read_for(hwnd: HWND, released: Option<ReleasedTop>) -> Option<Self> {
        let mut outer = RECT::default();
        if unsafe {
            (released.is_none() && !IsZoomed(hwnd).as_bool())
                || IsIconic(hwnd).as_bool()
                || !IsWindowVisible(hwnd).as_bool()
                || GetWindowRect(hwnd, &mut outer).is_err()
        } {
            return None;
        }
        let monitor = monitor_of_window(hwnd)?;
        let visible = visible_window_rect(hwnd);
        if released.is_some_and(|old| !old.still_fills(hwnd, monitor, visible)) {
            return None;
        }
        Some(Self { monitor, outer, visible })
    }

    /// 只移动顶部并收放窗口高度。窗口底部、宽度和最大化状态都沿用此刻的值。
    fn moving_to(self, hwnd: HWND, pid: u32, top: i32) -> Option<WindowMove> {
        let target = outer_with_visible_top(self.outer, self.visible.top, top)?;
        Some(WindowMove {
            hwnd: hwnd.0 as isize,
            pid,
            released: None,
            expected: self.outer,
            screen: self.monitor.rect,
            work_top: self.monitor.work.top,
            target,
        })
    }
}

/// 普通远控只平移，不缩放视频。跨屏或已铺满工作区的窗口交给原有的让位逻辑。
fn remote_title_position(mon: MonitorInfo, bar: RECT, visible: RECT, outer: RECT) -> Option<(i32, i32)> {
    if visible.top < mon.rect.top || visible.top < bar.top || visible.top >= bar.bottom
        || visible.bottom <= mon.work.top || bar.bottom > mon.work.top
        || visible.left < bar.left || visible.right > bar.right
        || crate::monitor::fills_work_area(visible, mon)
    {
        return None;
    }
    // 保留 DWM 隐形边框，按可见顶边计算实际位移。
    Some((outer.left, outer.top + (mon.work.top - visible.top)))
}

/// 只校正名单内的前台普通会话。允许自绘无标题窗口，跳过鼠标拖动和辅助浮层。
pub(crate) fn reveal_remote_title(bars: &mut [TopBar], snap: &crate::monitor::MonitorState, apps: &[String]) {
    use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
    let hwnd = HWND(snap.foreground as *mut _);
    let blocked = if apps.is_empty() || bars.is_empty() || hwnd.0.is_null() || snap.fullscreen
        || unsafe { GetForegroundWindow() } != hwnd
    {
        None
    } else {
        align_remote_title(bars, hwnd, &snap.foreground_exe, apps)
    };
    sync_title_yield(bars, blocked);
}

/// 切换前台、移出遮挡区或切换显示器时，及时恢复原屏，避免重复显示和隐藏。
fn sync_title_yield(bars: &mut [TopBar], blocked: Option<(usize, isize)>) {
    for (index, bar) in bars.iter_mut().enumerate() {
        let target = blocked.filter(|(i, _)| *i == index).map(|(_, hwnd)| hwnd);
        if bar.title_yield != target {
            bar.title_yield = target;
            bar.apply_wanted();
        }
    }
}

/// 返回无法移动的窗口和所在顶栏，仅在这次遮挡持续期间保留让位状态。
fn align_remote_title(bars: &[TopBar], hwnd: HWND, exe: &str, apps: &[String]) -> Option<(usize, isize)> {
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON};
    use windows::Win32::UI::WindowsAndMessaging::{
        GetWindowLongPtrW, GWL_EXSTYLE, SWP_ASYNCWINDOWPOS, SWP_NOSIZE,
        WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    };

    if unsafe {
        IsZoomed(hwnd).as_bool() || IsIconic(hwnd).as_bool() || !IsWindowVisible(hwnd).as_bool()
            || GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 & (WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW).0 != 0
    } {
        return None;
    }
    let mon = monitor_of_window(hwnd)?;
    let (index, bar) = bars.iter().enumerate().find(|(_, bar)| {
        bar.monitor.hmonitor == mon.hmonitor && bar.appbar && bar.wanted_visible
            && (bar.visible || bar.title_yield.is_some()) && !bar.hidden_by_fullscreen
    })?;
    let mut bounds = RECT::default();
    let mut outer = RECT::default();
    unsafe {
        if GetWindowRect(bar.hwnd, &mut bounds).is_err() || GetWindowRect(hwnd, &mut outer).is_err() {
            return None;
        }
    }
    let (x, y) = remote_title_position(mon, bounds, visible_window_rect(hwnd), outer)?;
    // 仅在确实被遮挡时才对无法读取路径的高权限程序查询进程快照。
    let name = crate::monitor::covering_program(window_pid(hwnd), exe);
    if !apps.iter().any(|app| name.eq_ignore_ascii_case(app)) {
        return None;
    }
    // 权限不同的窗口会持续拒绝移动。仍有遮挡时不反复请求，也不在拖动中抢位置。
    let blocked = Some((index, hwnd.0 as isize));
    if bar.title_yield == Some(hwnd.0 as isize) {
        return blocked;
    }
    if unsafe { GetAsyncKeyState(i32::from(VK_LBUTTON.0)) < 0 } {
        return None;
    }
    // 跨进程异步移动，不改变焦点、层级和窗口大小。被拒绝时只隐藏本屏顶栏。
    let result = unsafe {
        SetWindowPos(hwnd, None, x, y, 0, 0,
            SWP_ASYNCWINDOWPOS | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_NOZORDER)
    };
    if let Err(err) = result {
        crate::log::log(&format!("远控标题栏被遮挡，移动 {name} 失败，临时隐藏本屏顶栏：{err}"));
        return blocked;
    }
    None
}

/// 把工作区的可见顶边换算为包括隐形边框在内的 Win32 窗口坐标。
fn outer_with_visible_top(outer: RECT, visible_top: i32, top: i32) -> Option<RECT> {
    let new_top = outer.top + (top - visible_top);
    (new_top != outer.top && new_top < outer.bottom).then_some(RECT {
        top: new_top,
        ..outer
    })
}

/// 记录排队前的位置，避免窗口被用户移动或还原后仍执行旧请求。
struct WindowMove {
    hwnd: isize,
    pid: u32,
    released: Option<ReleasedTop>,
    expected: RECT,
    screen: RECT,
    work_top: i32,
    target: RECT,
}

impl WindowMove {
    fn apply(self) -> bool {
        let hwnd = HWND(self.hwnd as *mut _);
        if window_pid(hwnd) != self.pid || !window_responsive(hwnd, 80) {
            return false;
        }
        let Some(frame) = MaximizedFrame::read_for(hwnd, self.released) else {
            return false;
        };
        if frame.outer != self.expected
            || frame.monitor.rect != self.screen
            || frame.monitor.work.top != self.work_top
        {
            return false;
        }
        // 某些窗口会忽略异步设置位置的请求。将同步调用放在工作线程，避免外部窗口卡住 WinDock。
        unsafe {
            SetWindowPos(
                hwnd,
                None,
                self.target.left,
                self.target.top,
                self.target.right - self.target.left,
                self.target.bottom - self.target.top,
                SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_NOZORDER | SWP_NOSENDCHANGING,
            )
            .is_ok()
        }
    }
}

#[derive(Clone, Copy)]
struct AdjustedWindow {
    pid: u32,
    screen: RECT,
    original_top: i32,
    applied_top: i32,
}

struct WindowWorker {
    thread: JoinHandle<()>,
    completed: Receiver<(isize, Option<AdjustedWindow>)>,
}

#[derive(Default)]
pub(crate) struct WorkAreaWindows {
    adjusted: HashMap<isize, AdjustedWindow>,
    worker: Option<WindowWorker>,
}

impl WorkAreaWindows {
    /// 让 Explorer 先完成常规 AppBar 布局，再只处理仍压在顶栏下的最大化窗口。
    pub(crate) fn sync(&mut self, bars: &[TopBar], windows: &[WinInfo]) {
        self.accept_completed();
        if self.worker.is_some() {
            return;
        }
        let mut moves = Vec::new();
        self.adjusted.retain(|&handle, adjustment| {
            let hwnd = HWND(handle as *mut _);
            let Some(frame) = MaximizedFrame::read(hwnd) else {
                return false;
            };
            if window_pid(hwnd) != adjustment.pid
                || frame.monitor.rect != adjustment.screen
                || frame.visible.top != adjustment.applied_top
            {
                return false;
            }
            // 顶部预留缩小时，仅归还 WinDock 曾经缩掉的部分。其他应用栏仍由工作区边界保护。
            let target = adjustment.original_top.max(frame.monitor.work.top);
            if target < adjustment.applied_top {
                if let Some(movement) = frame.moving_to(hwnd, adjustment.pid, target) {
                    let remaining = (target > adjustment.original_top).then_some(AdjustedWindow {
                        applied_top: target,
                        ..*adjustment
                    });
                    moves.push((movement, remaining));
                }
            }
            true
        });

        for window in windows
            .iter()
            .filter(|window| !window.minimized && !bars.is_empty())
        {
            let Some(frame) = MaximizedFrame::read(window.hwnd) else {
                continue;
            };
            let Some(bar) = bars.iter().find(|bar| {
                bar.monitor.hmonitor == frame.monitor.hmonitor
                    && bar.appbar
                    && bar.visible
                    && !bar.hidden_by_fullscreen
            }) else {
                continue;
            };
            let mut bar_bounds = RECT::default();
            if unsafe { GetWindowRect(bar.hwnd, &mut bar_bounds).is_err() }
                || !overlaps_reserved_top(frame, bar_bounds)
            {
                continue;
            }
            let pid = window_pid(window.hwnd);
            let target = frame.monitor.work.top;
            if let Some(movement) = frame.moving_to(window.hwnd, pid, target) {
                let original_top = self
                    .adjusted
                    .get(&movement.hwnd)
                    .map_or(frame.visible.top, |adjustment| adjustment.original_top);
                moves.push((
                    movement,
                    Some(AdjustedWindow {
                        pid,
                        screen: frame.monitor.rect,
                        original_top,
                        applied_top: target,
                    }),
                ));
            }
        }

        // 系统已自动扩展的窗口不会命中旧顶边。仅补齐仍空着的顶栏高度，保留其他 AppBar。
        for old in bars.iter().filter_map(|bar| bar.released_top) {
            if moves.iter().any(|(movement, _)| movement.hwnd == old.hwnd) {
                continue;
            }
            let hwnd = HWND(old.hwnd as *mut _);
            if let Some(frame) = MaximizedFrame::read_for(hwnd, Some(old)) {
                if let Some(mut movement) = frame.moving_to(hwnd, old.pid, frame.monitor.work.top) {
                    movement.released = Some(old);
                    moves.push((movement, None));
                }
            }
        }

        if moves.is_empty() {
            return;
        }
        let (result, completed) = mpsc::channel();
        self.worker = thread::Builder::new()
            .name("topbar-work-area".into())
            .spawn(move || {
                // Win32 位置调用按屏幕物理像素传参，混合缩放时沿用进程的每显示器 DPI 感知。
                for (movement, adjustment) in moves {
                    let handle = movement.hwnd;
                    if movement.apply() {
                        let _ = result.send((handle, adjustment));
                    }
                }
            })
            .ok()
            .map(|thread| WindowWorker { thread, completed });
    }

    /// 只登记已执行的位置变化。窗口繁忙导致请求失败时，下一轮可以重试。
    fn accept_completed(&mut self) {
        let Some(worker) = &self.worker else { return };
        // 先读线程状态。线程结束时消息已全部入队，正在结束的线程留给下一轮继续收取。
        let finished = worker.thread.is_finished();
        for (handle, adjustment) in worker.completed.try_iter() {
            if let Some(adjustment) = adjustment {
                self.adjusted.insert(handle, adjustment);
            } else {
                self.adjusted.remove(&handle);
            }
        }
        if finished {
            self.worker = None;
        }
    }

    /// 顶栏撤销工作区预留之后归还窗口高度。退出等待有上限，外部窗口失去响应时仍能退出。
    pub(crate) fn restore(&mut self) {
        self.wait_for_worker();
        self.accept_completed();
        self.worker = None;
        self.sync(&[], &[]);
        self.wait_for_worker();
    }

    fn wait_for_worker(&self) {
        let deadline = Instant::now() + Duration::from_millis(500);
        while Instant::now() < deadline
            && self
                .worker
                .as_ref()
                .is_some_and(|worker| !worker.thread.is_finished())
        {
            thread::sleep(Duration::from_millis(15));
        }
    }
}

/// 仅校对屏幕内的最大化窗口，并要求系统已经为实际顶栏留出了工作区。
fn overlaps_reserved_top(frame: MaximizedFrame, bar: RECT) -> bool {
    let screen = frame.monitor.rect;
    let visible = frame.visible;
    let work = frame.monitor.work;
    bar.bottom <= work.top
        && visible.top < bar.bottom
        && visible.bottom > work.top
        && visible.right > bar.left
        && visible.left < bar.right
        && visible.left >= screen.left - 1
        && visible.right <= screen.right + 1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_video_window_reveals_title_without_yielding_or_resizing() {
        let rect = RECT { left: 0, top: 0, right: 3072, bottom: 1920 };
        let work = RECT { top: 60, ..rect };
        let bar = RECT { bottom: 60, ..rect };
        let mon = MonitorInfo { hmonitor: Default::default(), rect, work, primary: true, dpi: 192 };
        // 无界趣连按 2880 × 1800 的视频居中，标题栏完全落在顶栏之下。
        let video = RECT { left: 95, top: 8, right: 2977, bottom: 1851 };
        assert_eq!(remote_title_position(mon, bar, video, video), Some((95, 60)));
        let outer = RECT { left: 87, top: 0, ..video };
        assert_eq!(remote_title_position(mon, bar, video, outer), Some((87, 52)));
        let moved = RECT { top: 60, bottom: 1903, ..video };
        for skip in [moved, rect, work, RECT { left: -100, ..video }] {
            assert_eq!(remote_title_position(mon, bar, skip, skip), None);
        }
    }

    /// 用透明自绘窗验证名单过滤、真实 AppBar 遮挡及重复校正，不激活测试窗口。
    #[test]
    #[ignore = "需要 Explorer 桌面，临时改变工作区"]
    fn remote_title_on_native_appbar() {
        use windows::core::w;
        use windows::Win32::UI::WindowsAndMessaging::*;
        let cfg = crate::config::Config::default();
        let mon = crate::win32::primary_monitor().unwrap();
        let mut bar = TopBar::new(std::ptr::null_mut(), mon, &cfg.topbar, &cfg.appearance).unwrap();
        let snap = crate::monitor::MonitorState::default();
        bar.sync_yield(&snap, &cfg);
        let bars = std::slice::from_ref(&bar);
        let work = crate::win32::monitor_info(mon.hmonitor).unwrap().work;
        unsafe {
            let hwnd = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_APPWINDOW, w!("Static"), w!("Video"), WS_POPUP,
                work.left + 95, mon.rect.top + 8, 640, 480,
                None, None, crate::win32::hinstance(), None,
            ).unwrap();
            SetLayeredWindowAttributes(hwnd, windows::Win32::Foundation::COLORREF(0), 0, LWA_ALPHA).unwrap();
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            let before = visible_window_rect(hwnd);
            align_remote_title(bars, hwnd, "", &cfg.dock.remote_apps);
            let ignored = visible_window_rect(hwnd);
            let apps = [crate::monitor::covering_program(std::process::id(), "")];
            align_remote_title(bars, hwnd, "", &apps);
            align_remote_title(bars, hwnd, "", &apps);
            let after = visible_window_rect(hwnd);
            // 模拟高权限远控拒绝移动，重复校对仍应保留占位，切走后恢复。
            let bars = std::slice::from_mut(&mut bar);
            let denied = Some((0, hwnd.0 as isize));
            sync_title_yield(bars, denied);
            let hidden = !bars[0].visible && bars[0].appbar && bars[0].remote_hwnd.is_none();
            SetWindowPos(hwnd, None, before.left, before.top, 0, 0,
                SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOSIZE).unwrap();
            let retained = align_remote_title(bars, hwnd, "", &apps);
            let reserved = crate::win32::monitor_info(mon.hmonitor).unwrap().work;
            sync_title_yield(bars, None);
            let restored = bars[0].visible && bars[0].appbar;
            let _ = DestroyWindow(hwnd);
            bar.destroy();
            assert!(hidden && restored);
            assert_eq!(retained, denied);
            assert_eq!(reserved, work);
            eprintln!("顶栏下沿 {}，校正前 {:?}，校正后 {:?}", work.top, before, after);
            assert_eq!(before, ignored);
            assert!(before.top < work.top);
            assert_eq!(after, RECT { top: work.top, bottom: work.top + before.bottom - before.top, ..before });
        }
    }

    #[test]
    fn aligns_the_visible_frame_at_the_reserved_top_on_an_offset_monitor() {
        let raw = RECT {
            left: -1610,
            top: 192,
            right: 10,
            bottom: 1110,
        };
        let adjusted = outer_with_visible_top(raw, 200, 238).unwrap();
        assert_eq!(adjusted, RECT { top: 230, ..raw });
        assert_eq!(outer_with_visible_top(adjusted, 238, 200), Some(raw));
        assert_eq!(outer_with_visible_top(adjusted, 238, 238), None);
    }

    #[test]
    fn only_corrects_windows_overlapping_a_reserved_bar_on_their_display() {
        let screen = RECT {
            left: 3072,
            top: 243,
            right: 5632,
            bottom: 1683,
        };
        let work = RECT { top: 281, ..screen };
        let bar = RECT {
            bottom: 281,
            ..screen
        };
        let mut frame = MaximizedFrame {
            monitor: MonitorInfo {
                hmonitor: Default::default(),
                rect: screen,
                work,
                primary: false,
                dpi: 120,
            },
            outer: screen,
            visible: screen,
        };
        assert!(overlaps_reserved_top(frame, bar));
        frame.visible.top = work.top;
        assert!(!overlaps_reserved_top(frame, bar));
        frame.visible = screen;
        frame.monitor.work = screen;
        assert!(!overlaps_reserved_top(frame, bar));
    }
}
