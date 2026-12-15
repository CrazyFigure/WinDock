//! 常驻时借用闲置的边缘触发窗登记 AppBar，保持胶囊窗口原有的尺寸和命中范围。
use windows::Win32::Foundation::RECT;
use windows::Win32::UI::Shell::{
    SHAppBarMessage, ABE_BOTTOM, ABM_NEW, ABM_QUERYPOS, ABM_REMOVE, ABM_SETPOS, APPBARDATA,
};

use super::Dock;

impl Dock {
    /// 按静止胶囊顶边划分整屏工作区，排除悬停放大、提示框和显隐动画。
    pub(crate) fn sync_work_area(&mut self, visible: bool, recheck: bool) {
        let mut data = APPBARDATA {
            cbSize: std::mem::size_of::<APPBARDATA>() as u32,
            hWnd: self.hwnd_trigger,
            uCallbackMessage: crate::topbar::WM_APP_APPBAR,
            uEdge: ABE_BOTTOM,
            ..Default::default()
        };
        let screen = self.monitor.rect;
        let top = self.win_rect.top + self.base_capsule_rect().top;
        if !visible
            || self.hide_mode != "always"
            || self.layout.capsule_h <= 0.0
            || top <= screen.top
            || top >= screen.bottom
        {
            if self.reserved_bottom.take().is_some() {
                unsafe {
                    SHAppBarMessage(ABM_REMOVE, &mut data);
                }
            }
            return;
        }
        // 普通状态变更无需重复通知 Explorer，低频校对处理系统任务栏等位置变化。
        if !recheck && self.reserved_bottom.is_some_and(|bounds| bounds.top == top) {
            return;
        }
        if self.reserved_bottom.is_none() && unsafe { SHAppBarMessage(ABM_NEW, &mut data) } == 0 {
            return;
        }
        data.rc = RECT { top, ..screen };
        unsafe {
            SHAppBarMessage(ABM_QUERYPOS, &mut data);
        }
        // 系统任务栏可能已经占去部分高度，只补齐到胶囊顶边。
        data.rc.top = top.min(data.rc.bottom);
        if self.reserved_bottom == Some(data.rc) {
            return;
        }
        if unsafe { SHAppBarMessage(ABM_SETPOS, &mut data) } == 0 {
            unsafe {
                SHAppBarMessage(ABM_REMOVE, &mut data);
            }
            self.reserved_bottom = None;
            return;
        }
        self.reserved_bottom = Some(data.rc);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Appearance, DockCfg};
    use crate::dock::items::{FuncEntry, FuncKind};
    use crate::win32::primary_monitor;

    /// 用透明的普通 Win32 窗口读取系统实际分配的最大化边界，不抢焦点。
    fn maximized_bounds(work: RECT) -> RECT {
        use windows::core::w;
        use windows::Win32::UI::WindowsAndMessaging::*;
        unsafe {
            let hwnd = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_NOACTIVATE,
                w!("Static"),
                w!(""),
                WS_OVERLAPPEDWINDOW,
                work.left + 20,
                work.top + 20,
                640,
                480,
                None,
                None,
                crate::win32::hinstance(),
                None,
            )
            .unwrap();
            SetLayeredWindowAttributes(hwnd, windows::Win32::Foundation::COLORREF(0), 0, LWA_ALPHA)
                .unwrap();
            let _ = ShowWindow(hwnd, SW_SHOWMAXIMIZED);
            let visible = crate::monitor::visible_window_rect(hwnd);
            let _ = DestroyWindow(hwnd);
            visible
        }
    }

    /// 真实 Shell 测试会短暂改变工作区，仅手动串行运行。
    #[test]
    #[ignore = "需要 Explorer 桌面，临时改变工作区"]
    fn native_bottom_appbar_tracks_capsule_and_restores_work_area() {
        let mon = primary_monitor().unwrap();
        let mut cfg = DockCfg {
            hide_mode: "always".into(),
            ..Default::default()
        };
        let appearance = Appearance::default();
        let mut dock = Dock::new(std::ptr::null_mut(), mon, &cfg, &appearance).unwrap();
        dock.entries.right.push(FuncEntry {
            kind: FuncKind::Trash,
            label: "回收站".into(),
            icon_key: String::new(),
        });
        let config = crate::config::Config::default();
        let mut bar =
            crate::topbar::TopBar::new(std::ptr::null_mut(), mon, &config.topbar, &appearance)
                .unwrap();
        bar.sync_yield(&Default::default(), &config);
        let upper = primary_monitor().unwrap().work;
        let mut results = Vec::new();
        for offset in [8, 20, 8] {
            cfg.bottom_offset_dp = offset;
            dock.relayout(&cfg, &appearance);
            dock.sync_work_area(true, false);
            dock.sync_work_area(true, true);
            let top = mon.rect.bottom
                - dock.icon_px()
                - 2 * dock.pad_y_px()
                - crate::win32::dp(offset, mon.dpi);
            results.push((
                primary_monitor().unwrap().work,
                RECT {
                    bottom: top.min(mon.work.bottom),
                    ..upper
                },
            ));
        }
        let maximized = maximized_bounds(upper);
        dock.sync_work_area(false, false);
        let released = primary_monitor().unwrap().work;
        dock.sync_work_area(true, false);
        // 临时唤出自动隐藏和智能避让模式时均不能占位。
        for mode in ["auto", "smart_maximized", "always"] {
            cfg.hide_mode = mode.into();
            dock.relayout(&cfg, &appearance);
            dock.sync_work_area(true, false);
            if mode != "always" {
                results.push((primary_monitor().unwrap().work, upper));
            }
        }
        dock.destroy();
        let after_destroy = primary_monitor().unwrap().work;
        bar.destroy();
        eprintln!("最大化窗口 {maximized:?}，工作区 {results:?}");
        assert_eq!(primary_monitor().unwrap().work, mon.work);
        assert!(upper.top > mon.work.top);
        assert_eq!(released, upper);
        assert_eq!(after_destroy, upper);
        assert_eq!(maximized, results[0].1);
        for (actual, expected) in results {
            assert_eq!(actual, expected);
        }
    }
}
