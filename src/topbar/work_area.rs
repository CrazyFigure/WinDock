//! 校对没有响应 Windows 工作区变化的最大化窗口。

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
