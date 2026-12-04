//! 托盘采集与右键交互使用的桌面遮罩和原生菜单定位。

use std::cell::RefCell;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::core::w;
use windows::Win32::Foundation::{BOOL, COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Dwm::{DwmFlush, DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows::Win32::Graphics::Gdi::{
    BitBlt, GetDC, GdiFlush, MonitorFromRect, ReleaseDC, CAPTUREBLT, MONITOR_DEFAULTTONEAREST,
    SRCCOPY,
};
use windows::Win32::System::SystemInformation::GetTickCount;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetLastInputInfo, LASTINPUTINFO, VK_LBUTTON, VK_MBUTTON, VK_RBUTTON,
    VK_XBUTTON1, VK_XBUTTON2,
};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::taskbar::{canonical_exe_lower, is_explorer_window, process_image, window_pid};
use crate::ui::DibTarget;
use crate::win32::{class_name, dp, monitor_at_cursor, monitor_info, monitor_of_window, primary_monitor};

/// 托盘遮罩检测到 Z 序高于 Dock / 预览窗时通知主线程立即恢复顶层顺序。
pub(crate) const WM_APP_TRAY_COVER_ZORDER: u32 = WM_APP + 59;

/// 当前存活的托盘遮罩数量（供 Dock 渲染路径零开销判断是否需保底校准 Z 序）。
static ACTIVE_COVERS: AtomicUsize = AtomicUsize::new(0);

/// 当前是否存在活跃的原生任务栏遮罩窗口。
pub(crate) fn cover_active() -> bool {
    ACTIVE_COVERS.load(Ordering::Acquire) > 0
}

fn last_input_tick() -> Option<u32> {
    let mut info = LASTINPUTINFO { cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32, ..Default::default() };
    unsafe { GetLastInputInfo(&mut info).as_bool() }.then_some(info.dwTime)
}

/// 后台借用只在用户暂停输入后开始，键盘、滚轮和触控共用 Windows 的会话输入时间。
pub(crate) fn input_idle_for(milliseconds: u32) -> bool {
    last_input_tick().is_none_or(|tick| unsafe { GetTickCount() }.wrapping_sub(tick) >= milliseconds)
}

/// 后台采样中的输入状态守护：区分屏幕中上部的轻微鼠标手抖与真实操作。
#[derive(Clone, Copy, Debug)]
struct BackgroundInputGuard {
    last_tick: u32,
    origin_cursor: POINT,
    last_cursor: POINT,
    max_drift_px: i32,
    bottom_zone_y: i32,
}

/// 评估后台采样期间新产生的输入事件是否应立即取消采样。
/// 屏幕中上部 ≤ `max_drift_px` 的纯鼠标微抖允许继续，其余键盘/滚轮/点击/大幅移动/底部接近立刻取消。
fn eval_background_input_change(
    guard: &mut BackgroundInputGuard,
    current_tick: u32,
    current_cursor: POINT,
    mouse_button_down: bool,
) -> bool {
    if current_tick == guard.last_tick {
        return false;
    }
    if mouse_button_down || current_cursor == guard.last_cursor || current_cursor.y >= guard.bottom_zone_y {
        return true;
    }
    if (current_cursor.x - guard.origin_cursor.x).abs() > guard.max_drift_px
        || (current_cursor.y - guard.origin_cursor.y).abs() > guard.max_drift_px
    {
        return true;
    }
    guard.last_tick = current_tick;
    guard.last_cursor = current_cursor;
    false
}

fn any_mouse_button_down() -> bool {
    unsafe {
        [VK_LBUTTON, VK_RBUTTON, VK_MBUTTON, VK_XBUTTON1, VK_XBUTTON2]
            .iter()
            .any(|&vk| GetAsyncKeyState(i32::from(vk.0)) < 0)
    }
}

/// 可立即唤醒等待线程的轻量取消信号，确保 Dock 交互或鼠标移入底部时毫秒级中断后台托盘采样。
pub(crate) struct CancelSignal {
    canceled: AtomicBool,
    lock: Mutex<bool>,
    cv: Condvar,
    has_input_guard: bool,
    input_guard: Mutex<Option<BackgroundInputGuard>>,
    foreground: Option<isize>,
}

impl CancelSignal {
    pub fn new() -> Self {
        Self {
            canceled: AtomicBool::new(false),
            lock: Mutex::new(false),
            cv: Condvar::new(),
            has_input_guard: false,
            input_guard: Mutex::new(None),
            foreground: None,
        }
    }

    /// 后台采样过滤轻微鼠标手抖；键盘、滚轮、按键点击、大幅移动及底部接近依然毫秒级取消。
    pub fn for_background_capture() -> Self {
        let mut guard = None;
        if let Some(last_tick) = last_input_tick() {
            let mut cursor = POINT::default();
            if unsafe { GetCursorPos(&mut cursor).is_ok() } {
                let (max_drift_px, bottom_zone_y) = monitor_at_cursor()
                    .or_else(primary_monitor)
                    .map(|m| (dp(24, m.dpi), m.rect.bottom - dp(140, m.dpi)))
                    .unwrap_or((24, i32::MAX));
                guard = Some(BackgroundInputGuard {
                    last_tick,
                    origin_cursor: cursor,
                    last_cursor: cursor,
                    max_drift_px,
                    bottom_zone_y,
                });
            }
        }
        Self {
            has_input_guard: guard.is_some(),
            input_guard: Mutex::new(guard),
            foreground: external_foreground(unsafe { GetForegroundWindow() }),
            ..Self::new()
        }
    }

    /// 主动或首屏补采只监听显式取消、鼠标移入遮罩区与外部切窗，避免正常移动鼠标轻抖即中断首次抓图。
    pub fn for_explicit_capture() -> Self {
        Self {
            foreground: external_foreground(unsafe { GetForegroundWindow() }),
            ..Self::new()
        }
    }

    pub fn cancel(&self) {
        if !self.canceled.swap(true, Ordering::SeqCst) {
            let mut guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
            *guard = true;
            self.cv.notify_all();
        }
    }

    pub fn is_canceled(&self) -> bool {
        if self.canceled.load(Ordering::Acquire) {
            return true;
        }
        if self.has_input_guard {
            if let Some(current_tick) = last_input_tick() {
                let mut guard = self.input_guard.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(state) = guard.as_mut() {
                    if current_tick != state.last_tick {
                        let mut cursor = POINT::default();
                        if unsafe { GetCursorPos(&mut cursor).is_err() }
                            || eval_background_input_change(
                                state,
                                current_tick,
                                cursor,
                                any_mouse_button_down(),
                            )
                        {
                            return true;
                        }
                    }
                }
            }
        }
        self.foreground.is_some_and(|start| {
            // 在采样线程检测切窗，避免等待主线程重新枚举整个桌面。
            let current = unsafe { GetForegroundWindow() };
            current.0 as isize != start && external_foreground(current).is_some()
        })
    }

    /// 挂起至超时或收到取消信号，返回当前是否已被取消。
    pub fn wait_timeout(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if *guard || self.is_canceled() {
                return true;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            let interval = if self.has_input_guard || self.foreground.is_some() {
                remaining.min(Duration::from_millis(12))
            } else {
                remaining
            };
            (guard, _) = self.cv.wait_timeout(guard, interval).unwrap_or_else(|e| e.into_inner());
        }
    }
}

/// Explorer 的原生托盘和 WinDock 自己的浮层不会改变原先截图所属的应用。
fn external_foreground(hwnd: HWND) -> Option<isize> {
    if hwnd.0.is_null() {
        return None;
    }
    let class = class_name(hwnd);
    (!crate::monitor::is_our_window(&class) && !crate::monitor::is_transient_tray_or_popup_class(&class))
        .then_some(hwnd.0 as isize)
}

/// 托盘遮罩需要协同保护的底部浮窗上下文（截屏时排除、显示期间始终置于遮罩上方）。
#[derive(Clone, Default)]
pub(crate) struct CoverContext {
    pub main_hwnd: isize,
    pub keep_above: Vec<isize>,
}

/// 已借用的窗口只由当前交互负责收回。返回值表示撤掉遮罩前是否还需要等原生窗口隐藏。
type CancelCleanup = Box<dyn FnOnce() -> bool + Send>;
/// 取消后延迟撤罩任务：`(收回闭包, 最短守候截止时刻)`。
type CancelTask = (CancelCleanup, Option<Instant>);

// 只在遮罩线程内处理，唤出与 Z 序同步请求不会派发给任何其他窗口。
const WM_WAKE_TRAY: u32 = WM_APP + 1;
const WM_SYNC_ZORDER: u32 = WM_APP + 2;

/// 向目标窗口投递空消息作同步屏障，等待对方线程处理完之前投递的异步显隐请求；窗口无响应时按超时返回绝不死锁。
pub(crate) fn flush_window_queue(hwnd: HWND, timeout_ms: u32) {
    if hwnd.0.is_null() {
        return;
    }
    unsafe {
        if IsWindow(hwnd).as_bool() {
            let _ = SendMessageTimeoutW(
                hwnd,
                WM_NULL,
                WPARAM(0),
                LPARAM(0),
                SMTO_ABORTIFHUNG,
                timeout_ms,
                None,
            );
        }
    }
}

/// 遮罩只复制目标区域的原桌面，Explorer 临时展开期间继续显示这块内容。
/// WinDock 创建遮罩，短暂以原生面板作为所有者，使其保持在面板前方，同时通过截屏排除与 Z 序维护
/// 保证 Dock 与预览窗绝不被遮罩裁切，也不被烘焙为静态残影。
pub(super) struct DesktopCover {
    thread_id: u32,
    thread: Option<JoinHandle<()>>,
    cancel_cleanup: Arc<Mutex<Option<CancelTask>>>,
}

impl DesktopCover {
    fn new(
        owner: HWND,
        bounds: RECT,
        pass_through: bool,
        exclude_from_capture: bool,
        ctx: CoverContext,
        cancel: Option<Arc<CancelSignal>>,
    ) -> Option<Self> {
        let owner = owner.0 as isize;
        let (ready, status) = mpsc::channel();
        let cancel_cleanup: Arc<Mutex<Option<CancelTask>>> = Arc::new(Mutex::new(None));
        let cleanup = cancel_cleanup.clone();
        let thread = thread::Builder::new()
            .name("tray-cover".into())
            .spawn(move || {
                let owner = HWND(owner as *mut _);
                let Some(window) = CoverWindow::new(
                    owner,
                    bounds,
                    pass_through,
                    exclude_from_capture,
                    ctx,
                    cancel.clone(),
                ) else {
                    return;
                };
                unsafe {
                    if ready.send(GetCurrentThreadId()).is_err() {
                        return;
                    }
                    let mut msg = MSG::default();
                    let mut wake = None;
                    let mut wake_timer = 0;
                    let mut wake_stage: u8 = 0;
                    let mut cancel_timer = cancel.as_ref().map_or(0, |_| SetTimer(None, 0, 15, None));
                    let mut wait_owner_hidden = None;
                    let mut settle_deadline: Option<Instant> = None;
                    let mut hidden_confirm_ticks: u8 = 0;
                    while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                        match msg.message {
                            WM_WAKE_TRAY if wake.is_none() => {
                                wake = AttentionWindow::new(bounds);
                                if wake.is_some() {
                                    // 两阶段快速唤醒：90ms 首次尝试触发，260ms 兜底补发，缩短自动隐藏任务栏拉出等待
                                    wake_stage = 1;
                                    wake_timer = SetTimer(None, 0, 90, None);
                                }
                            }
                            WM_SYNC_ZORDER => {
                                window.enforce_zorder();
                            }
                            WM_TIMER if cancel_timer != 0 && msg.wParam.0 == cancel_timer => {
                                if wait_owner_hidden.is_none() {
                                    // 遮罩正常生效期间持续防卫：若 Explorer 把溢出面板提到了遮罩前方，立刻压回并保住 Dock
                                    window.ensure_above_owner();
                                    if cancel.as_ref().is_some_and(|signal| signal.is_canceled()) {
                                        let task = cleanup.lock().unwrap_or_else(|e| e.into_inner()).take();
                                        if let Some((hide, deadline)) = task {
                                            settle_deadline = deadline;
                                            wait_owner_hidden = Some(hide());
                                            hidden_confirm_ticks = 0;
                                        }
                                    }
                                }
                                match wait_owner_hidden {
                                    Some(false) => {
                                        let _ = DwmFlush();
                                        let _ = ShowWindow(window.hwnd, SW_HIDE);
                                        let _ = KillTimer(None, cancel_timer);
                                        cancel_timer = 0;
                                    }
                                    Some(true) => {
                                        window.ensure_above_owner();
                                        if crate::taskbar::is_visible(owner) {
                                            // 滞后的显示请求仍在冒头：继续压住并重复隐藏，确认帧计数归零
                                            crate::taskbar::hide_window(owner);
                                            hidden_confirm_ticks = 0;
                                        } else if settle_deadline.is_some_and(|deadline| Instant::now() < deadline) {
                                            hidden_confirm_ticks = 0;
                                        } else if hidden_confirm_ticks == 0 {
                                            // 先跨进程投递 WM_NULL 冲刷异步显隐队列，避免刚发的 SW_SHOWNOACTIVATE 晚到闪现
                                            flush_window_queue(owner, 80);
                                            if crate::taskbar::is_visible(owner) {
                                                crate::taskbar::hide_window(owner);
                                            } else {
                                                hidden_confirm_ticks = 1;
                                            }
                                        } else if hidden_confirm_ticks == 1 {
                                            hidden_confirm_ticks = 2;
                                        } else {
                                            // 连续两拍不可见且队列已冲刷，等待 DWM 合成提交两帧后再撤下遮罩
                                            let _ = DwmFlush();
                                            let _ = DwmFlush();
                                            let _ = ShowWindow(window.hwnd, SW_HIDE);
                                            let _ = KillTimer(None, cancel_timer);
                                            cancel_timer = 0;
                                        }
                                    }
                                    None => {}
                                }
                            }
                            WM_TIMER if wake_timer != 0 && msg.wParam.0 == wake_timer => {
                                let _ = KillTimer(None, wake_timer);
                                if let Some(wake) = &wake {
                                    wake.flash(FLASHW_TRAY);
                                }
                                if wake_stage == 1 {
                                    wake_stage = 2;
                                    wake_timer = SetTimer(None, 0, 170, None);
                                } else {
                                    wake_timer = 0;
                                }
                            }
                            _ => {
                                DispatchMessageW(&msg);
                            }
                        }
                    }
                    if wake_timer != 0 {
                        let _ = KillTimer(None, wake_timer);
                    }
                    if cancel_timer != 0 {
                        let _ = KillTimer(None, cancel_timer);
                    }
                }
            })
            .ok()?;
        let thread_id = status.recv_timeout(Duration::from_millis(500)).ok()?;
        Some(Self {
            thread_id,
            thread: Some(thread),
            cancel_cleanup,
        })
    }

    /// 原生窗口的显示请求已发出后才启用收回动作，取消时不会留下晚到的显示请求。
    pub fn hide_borrowed_on_cancel(&self, hide: impl FnOnce() -> bool + Send + 'static) {
        self.hide_borrowed_on_cancel_after(Duration::ZERO, hide);
    }

    /// 注册取消收回动作，并要求遮罩至少守候到异步显隐请求收敛之后才撤除。
    pub fn hide_borrowed_on_cancel_after(
        &self,
        min_settle: Duration,
        hide: impl FnOnce() -> bool + Send + 'static,
    ) {
        let deadline = (!min_settle.is_zero()).then(|| Instant::now() + min_settle);
        *self.cancel_cleanup.lock().unwrap_or_else(|e| e.into_inner()) = Some((Box::new(hide), deadline));
    }

    /// 用 WinDock 自己的临时任务栏按钮请求展开，不激活 Explorer 或移动光标。
    pub fn wake_without_focus(&self) -> bool {
        unsafe { PostThreadMessageW(self.thread_id, WM_WAKE_TRAY, WPARAM(0), LPARAM(0)).is_ok() }
    }

    /// 在原生任务栏显隐或状态切换后，主动复核并确保 Dock / 预览窗仍位于遮罩上方。
    pub fn sync_zorder(&self) {
        unsafe {
            let _ = PostThreadMessageW(self.thread_id, WM_SYNC_ZORDER, WPARAM(0), LPARAM(0));
        }
    }
}

impl Drop for DesktopCover {
    fn drop(&mut self) {
        unsafe {
            if PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0)).is_ok() {
                if let Some(thread) = self.thread.take() {
                    let _ = thread.join();
                }
            }
        }
    }
}

/// 两个屏幕矩形是否存在非空交集。
fn rects_intersect(a: RECT, b: RECT) -> bool {
    a.left < b.right && a.right > b.left && a.top < b.bottom && a.bottom > b.top
}

/// 临时对与目标矩形相交的自有窗口开启 `WDA_EXCLUDEFROMCAPTURE`，
/// 让 `BitBlt` 直接捕获纯净底层画面且物理屏幕零闪烁；离开作用域时自动恢复 `WDA_NONE`。
pub(crate) struct CaptureExclusionGuard {
    excluded: Vec<HWND>,
}

impl CaptureExclusionGuard {
    fn exclude_hwnds_intersecting(hwnds: &[HWND], bounds: RECT) -> Self {
        let mut excluded = Vec::new();
        unsafe {
            for &hwnd in hwnds {
                if hwnd.0.is_null() || !IsWindow(hwnd).as_bool() || !IsWindowVisible(hwnd).as_bool() {
                    continue;
                }
                let mut rc = RECT::default();
                if GetWindowRect(hwnd, &mut rc).is_err() || !rects_intersect(rc, bounds) {
                    continue;
                }
                let mut cur_affinity = 0u32;
                if GetWindowDisplayAffinity(hwnd, &mut cur_affinity).is_ok()
                    && cur_affinity != WDA_NONE.0
                {
                    continue;
                }
                if SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE).is_ok() {
                    excluded.push(hwnd);
                }
            }
            // 等待 DWM 提交一帧合成，确保 BitBlt 读到的桌面表面已剔除被排除窗口。
            if !excluded.is_empty() {
                let _ = DwmFlush();
            }
        }
        Self { excluded }
    }

    fn exclude_intersecting(hwnds: &[isize], bounds: RECT) -> Self {
        let list: Vec<HWND> = hwnds
            .iter()
            .filter(|&&raw| raw != 0)
            .map(|&raw| HWND(raw as *mut _))
            .collect();
        Self::exclude_hwnds_intersecting(&list, bounds)
    }

    /// 枚举当前进程所有与目标区域相交的可见顶层窗口并临时排除出屏幕捕获，用于透穿遮罩采集原生溢出托盘像素。
    pub(crate) fn exclude_own_intersecting(bounds: RECT) -> Self {
        struct Search {
            pid: u32,
            bounds: RECT,
            hwnds: Vec<HWND>,
        }
        unsafe extern "system" fn collect(hwnd: HWND, data: LPARAM) -> BOOL {
            let search = &mut *(data.0 as *mut Search);
            if window_pid(hwnd) == search.pid && IsWindowVisible(hwnd).as_bool() {
                let mut rc = RECT::default();
                if GetWindowRect(hwnd, &mut rc).is_ok() && rects_intersect(rc, search.bounds) {
                    search.hwnds.push(hwnd);
                }
            }
            true.into()
        }
        let mut search = Search {
            pid: std::process::id(),
            bounds,
            hwnds: Vec::new(),
        };
        unsafe {
            let _ = EnumWindows(Some(collect), LPARAM(&mut search as *mut _ as isize));
        }
        Self::exclude_hwnds_intersecting(&search.hwnds, bounds)
    }
}

impl Drop for CaptureExclusionGuard {
    fn drop(&mut self) {
        unsafe {
            for &hwnd in &self.excluded {
                if IsWindow(hwnd).as_bool() {
                    let _ = SetWindowDisplayAffinity(hwnd, WDA_NONE);
                }
            }
        }
    }
}

/// 判断目标窗口上方是否存在外部进程的可见非遮罩窗口遮挡指定屏幕区域（排除 WinDock 自有窗口与目标附属浮层）。
pub(crate) fn is_occluded_by_external_window(target: HWND, rect: RECT) -> bool {
    if target.0.is_null() {
        return true;
    }
    let self_pid = std::process::id();
    unsafe {
        let target_pid = window_pid(target);
        let mut cur = GetWindow(target, GW_HWNDPREV).unwrap_or_default();
        while !cur.0.is_null() {
            if IsWindowVisible(cur).as_bool() && !IsIconic(cur).as_bool() {
                let mut cloaked = 0u32;
                let is_cloaked = DwmGetWindowAttribute(
                    cur,
                    DWMWA_CLOAKED,
                    &mut cloaked as *mut u32 as *mut _,
                    4,
                )
                .is_ok()
                    && cloaked != 0;
                if !is_cloaked {
                    let pid = window_pid(cur);
                    // 跳过 WinDock 自有窗口（捕获前已排除）以及 Explorer 同属浮层子窗
                    let is_own = pid == self_pid;
                    let is_target_owned = pid == target_pid
                        && (GetWindow(cur, GW_OWNER) == Ok(target)
                            || GetAncestor(cur, GA_ROOTOWNER) == target);
                    if !is_own && !is_target_owned {
                        let mut wr = RECT::default();
                        if GetWindowRect(cur, &mut wr).is_ok() && rects_intersect(wr, rect) {
                            return true;
                        }
                    }
                }
            }
            cur = GetWindow(cur, GW_HWNDPREV).unwrap_or_default();
        }
    }
    false
}

/// 在临时排除 WinDock 自有窗口（含托盘遮罩、Dock、浮层等）后截取屏幕指定矩形到 DIB，物理屏幕零闪烁。
pub(crate) fn capture_screen_excluding_own(bounds: RECT) -> Option<DibTarget> {
    let w = bounds.right - bounds.left;
    let h = bounds.bottom - bounds.top;
    let mut image = DibTarget::default();
    if w <= 0 || h <= 0 || i64::from(w) * i64::from(h) > 2_097_152 || !image.ensure(w, h) {
        return None;
    }
    let memory = image.mem_dc?;
    unsafe {
        let copied = {
            let _exclude = CaptureExclusionGuard::exclude_own_intersecting(bounds);
            let screen = GetDC(None);
            if screen.is_invalid() {
                return None;
            }
            let res = BitBlt(
                memory,
                0,
                0,
                w,
                h,
                screen,
                bounds.left,
                bounds.top,
                SRCCOPY | CAPTUREBLT,
            );
            let _ = GdiFlush();
            ReleaseDC(None, screen);
            res
        };
        copied.ok()?;
    }
    Some(image)
}

struct CoverWindowState {
    owner: HWND,
    main_hwnd: isize,
    keep_above: Vec<isize>,
    bounds: RECT,
    cancel: Option<Arc<CancelSignal>>,
}

/// 判断系统 Z 序中 `upper` 是否位于 `lower` 的上方。
fn is_window_above(upper: HWND, lower: HWND) -> bool {
    if upper.0.is_null() || lower.0.is_null() || upper == lower {
        return false;
    }
    unsafe {
        if !IsWindow(upper).as_bool() || !IsWindow(lower).as_bool() {
            return false;
        }
        let mut cur = GetWindow(lower, GW_HWNDPREV).unwrap_or_default();
        while !cur.0.is_null() {
            if cur == upper {
                return true;
            }
            cur = GetWindow(cur, GW_HWNDPREV).unwrap_or_default();
        }
    }
    false
}

/// 收集与遮罩矩形相交且当前可见的 `keep_above` 窗口（不与遮罩重叠的窗口无需改变 Z 序）。
fn visible_intersecting_keep_above(hwnds: &[isize], bounds: RECT) -> Vec<HWND> {
    hwnds
        .iter()
        .filter_map(|&raw| {
            if raw == 0 {
                return None;
            }
            let h = HWND(raw as *mut _);
            unsafe {
                if !IsWindow(h).as_bool() || !IsWindowVisible(h).as_bool() {
                    return None;
                }
                let mut wr = RECT::default();
                (GetWindowRect(h, &mut wr).is_ok() && rects_intersect(wr, bounds)).then_some(h)
            }
        })
        .collect()
}

/// 查找与遮罩相交的可见 `keep_above` 窗口中 Z 序最靠后的句柄，便于把遮罩直接插在其后。
fn lowest_visible_hwnd_intersecting(hwnds: &[isize], bounds: RECT) -> Option<HWND> {
    let mut visible = visible_intersecting_keep_above(hwnds, bounds);
    if visible.is_empty() {
        return None;
    }
    if visible.len() == 1 {
        return Some(visible[0]);
    }
    // 从 Z 序最顶层向下遍历，最后命中的那个即最靠后的可见窗口。
    let mut lowest = visible[0];
    unsafe {
        let mut cur = GetWindow(visible[0], GW_HWNDFIRST).unwrap_or_default();
        while !cur.0.is_null() {
            if let Some(pos) = visible.iter().position(|&h| h == cur) {
                lowest = visible.swap_remove(pos);
                if visible.is_empty() {
                    break;
                }
            }
            cur = GetWindow(cur, GW_HWNDNEXT).unwrap_or_default();
        }
    }
    Some(lowest)
}

/// 检测 `cover` 在系统 Z 序中是否位于任意一个与其相交的可见 `keep_above` 窗口的上方。
fn is_cover_above_any_visible(cover: HWND, keep_above: &[isize]) -> bool {
    if cover.0.is_null() || keep_above.is_empty() {
        return false;
    }
    let mut bounds = RECT::default();
    if unsafe { GetWindowRect(cover, &mut bounds).is_err() } {
        return false;
    }
    let targets = visible_intersecting_keep_above(keep_above, bounds);
    if targets.is_empty() {
        return false;
    }
    // 从 `cover` 往下走（GW_HWNDNEXT），若遇到任何 target 说明 cover 压在了它上面。
    unsafe {
        let mut cur = GetWindow(cover, GW_HWNDNEXT).unwrap_or_default();
        while !cur.0.is_null() {
            if targets.contains(&cur) {
                return true;
            }
            cur = GetWindow(cur, GW_HWNDNEXT).unwrap_or_default();
        }
    }
    false
}

/// 异步将与遮罩相交的可见 Dock / 预览窗提到 `HWND_TOPMOST` 顶端，并通知主线程按精确层级巩固排序。
fn raise_keep_above(cover: HWND, keep_above: &[isize], main_hwnd: isize, bounds: RECT) {
    if !is_cover_above_any_visible(cover, keep_above) {
        return;
    }
    let targets = visible_intersecting_keep_above(keep_above, bounds);
    unsafe {
        for h in targets {
            // 使用 SWP_ASYNCWINDOWPOS 跨线程异步置顶，避免主线程 join 遮罩线程时发生死锁。
            let _ = SetWindowPos(
                h,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
            );
        }
        if main_hwnd != 0 {
            let _ = PostMessageW(
                HWND(main_hwnd as *mut _),
                WM_APP_TRAY_COVER_ZORDER,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }
}

fn ensure_cover_class() -> bool {
    static CLASS: OnceLock<bool> = OnceLock::new();
    *CLASS.get_or_init(|| unsafe {
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(cover_proc),
            hInstance: crate::win32::hinstance(),
            lpszClassName: w!("WinDockTrayCover"),
            ..Default::default()
        };
        RegisterClassExW(&wc) != 0
    })
}

unsafe extern "system" fn cover_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_MOUSEMOVE | WM_NCMOUSEMOVE | WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN => {
            // 非透传（后台刷新）遮罩一旦检测到鼠标移入屏幕底部，立刻中断后台采样并撤掉遮罩，
            // 防止底层隐藏任务栏截获悬停弹出原生预览窗或干扰底部交互。
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const CoverWindowState;
            if !ptr.is_null() {
                if let Some(cancel) = &(*ptr).cancel {
                    cancel.cancel();
                }
            }
            return LRESULT(0);
        }
        WM_WINDOWPOSCHANGED => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const CoverWindowState;
            if !ptr.is_null() && lparam.0 != 0 {
                let wp = &*(lparam.0 as *const WINDOWPOS);
                if (wp.flags.0 & SWP_NOZORDER.0) == 0 {
                    let st = &*ptr;
                    raise_keep_above(hwnd, &st.keep_above, st.main_hwnd, st.bounds);
                }
            }
        }
        _ => {}
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

struct CoverWindow {
    hwnd: HWND,
    state_ptr: *mut CoverWindowState,
}

impl CoverWindow {
    fn new(
        owner: HWND,
        bounds: RECT,
        pass_through: bool,
        exclude_from_capture: bool,
        ctx: CoverContext,
        cancel: Option<Arc<CancelSignal>>,
    ) -> Option<Self> {
        let w = bounds.right - bounds.left;
        let h = bounds.bottom - bounds.top;
        // 单块遮罩最多 8 MiB，防止异常窗口尺寸分配过大的位图。
        let mut image = DibTarget::default();
        if w <= 0 || h <= 0 || i64::from(w) * i64::from(h) > 2_097_152 || !image.ensure(w, h) {
            return None;
        }
        if !ensure_cover_class() {
            return None;
        }
        let memory = image.mem_dc?;
        unsafe {
            // 截屏前临时将相交的 Dock / 预览窗移出捕获画面，杜绝遮罩内烘焙 Dock 静态残影。
            let copied = {
                let _exclude = CaptureExclusionGuard::exclude_intersecting(&ctx.keep_above, bounds);
                let screen = GetDC(None);
                if screen.is_invalid() {
                    return None;
                }
                let res = BitBlt(
                    memory,
                    0,
                    0,
                    w,
                    h,
                    screen,
                    bounds.left,
                    bounds.top,
                    SRCCOPY | CAPTUREBLT,
                );
                ReleaseDC(None, screen);
                res
            };
            copied.ok()?;
        }
        Self::from_memory_dc(owner, bounds, memory, pass_through, exclude_from_capture, ctx, cancel)
    }

    fn from_memory_dc(
        owner: HWND,
        bounds: RECT,
        memory: windows::Win32::Graphics::Gdi::HDC,
        pass_through: bool,
        exclude_from_capture: bool,
        ctx: CoverContext,
        cancel: Option<Arc<CancelSignal>>,
    ) -> Option<Self> {
        let w = bounds.right - bounds.left;
        let h = bounds.bottom - bounds.top;
        if w <= 0 || h <= 0 || !ensure_cover_class() {
            return None;
        }
        unsafe {
            // 后台采样模式去掉 WS_EX_TRANSPARENT，阻断鼠标穿透到隐藏任务栏触发原生预览窗；
            // 仅点击/右键透传模式保留 WS_EX_TRANSPARENT 以便 WindowFromPoint 命中原生按钮。
            let mut ex_style =
                WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE;
            let style = if pass_through {
                ex_style |= WS_EX_TRANSPARENT;
                WS_POPUP | WS_DISABLED
            } else {
                WS_POPUP
            };
            // Owned 窗口随对应的 Explorer 面板调整 Z 序，使其始终挡在原生任务栏前方。
            let hwnd = CreateWindowExW(
                ex_style,
                w!("WinDockTrayCover"),
                w!("WinDock tray cover"),
                style,
                bounds.left,
                bounds.top,
                w,
                h,
                owner,
                None,
                crate::win32::hinstance(),
                None,
            )
            .ok()?;
            let state_ptr = Box::into_raw(Box::new(CoverWindowState {
                owner,
                main_hwnd: ctx.main_hwnd,
                keep_above: ctx.keep_above,
                bounds,
                cancel,
            }));
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize);
            ACTIVE_COVERS.fetch_add(1, Ordering::AcqRel);
            let cover = Self { hwnd, state_ptr };

            let point = POINT {
                x: bounds.left,
                y: bounds.top,
            };
            let size = SIZE { cx: w, cy: h };
            UpdateLayeredWindow(
                cover.hwnd,
                None,
                Some(&point),
                Some(&size),
                memory,
                Some(&POINT::default()),
                COLORREF(0),
                None,
                ULW_OPAQUE,
            )
            .ok()?;
            // 溢出遮罩创建期即永久排除出屏幕捕获，避免采样期间反复切换 DisplayAffinity 引发 DWM 闪帧
            let excluded_before_show = exclude_from_capture
                && SetWindowDisplayAffinity(cover.hwnd, WDA_EXCLUDEFROMCAPTURE).is_ok();
            // 只有明确位于可见 owner 上方的 keep_above 才可直接插在其后；否则先置顶再提 Dock，防止遮罩被压到面板之下
            let owner_visible = crate::taskbar::is_visible(owner);
            let insert_after = lowest_visible_hwnd_intersecting(&(*cover.state_ptr).keep_above, bounds)
                .filter(|&target| !owner_visible || is_window_above(target, owner))
                .unwrap_or(HWND_TOPMOST);
            SetWindowPos(
                cover.hwnd,
                insert_after,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
            )
            .ok()?;
            if exclude_from_capture && !excluded_before_show {
                let _ = SetWindowDisplayAffinity(cover.hwnd, WDA_EXCLUDEFROMCAPTURE);
            }
            cover.enforce_zorder();
            // 遮罩交给 DWM 后才允许 Explorer 显示，避免底部先显示一帧任务栏。
            let _ = DwmFlush();
            Some(cover)
        }
    }

    /// 确认遮罩始终压在可见 `owner` 上方，再通知需要置顶的 Dock / 预览窗浮到遮罩前方。
    fn ensure_above_owner(&self) {
        unsafe {
            if !self.state_ptr.is_null() {
                let st = &*self.state_ptr;
                if crate::taskbar::is_visible(st.owner) && is_window_above(st.owner, self.hwnd) {
                    let _ = SetWindowPos(
                        self.hwnd,
                        HWND_TOPMOST,
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                    );
                    raise_keep_above(self.hwnd, &st.keep_above, st.main_hwnd, st.bounds);
                }
            }
        }
    }

    fn enforce_zorder(&self) {
        unsafe {
            if !self.state_ptr.is_null() {
                let st = &*self.state_ptr;
                if crate::taskbar::is_visible(st.owner) && is_window_above(st.owner, self.hwnd) {
                    let _ = SetWindowPos(
                        self.hwnd,
                        HWND_TOPMOST,
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                    );
                }
                raise_keep_above(self.hwnd, &st.keep_above, st.main_hwnd, st.bounds);
            }
        }
    }
}

impl Drop for CoverWindow {
    fn drop(&mut self) {
        unsafe {
            let _ = SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
            let _ = DestroyWindow(self.hwnd);
            if !self.state_ptr.is_null() {
                drop(Box::from_raw(self.state_ptr));
                self.state_ptr = std::ptr::null_mut();
            }
        }
        ACTIVE_COVERS.fetch_sub(1, Ordering::AcqRel);
    }
}

/// 只有任务栏按钮需要接收 FlashWindowEx。临时窗口放在所有屏幕之外，禁用激活。
struct AttentionWindow(HWND);

impl AttentionWindow {
    fn new(bounds: RECT) -> Option<Self> {
        static CLASS: OnceLock<bool> = OnceLock::new();
        let name = w!("WinDockTrayWake");
        let instance = crate::win32::hinstance();
        unsafe {
            if !CLASS.get_or_init(|| {
                RegisterClassW(&WNDCLASSW {
                    lpfnWndProc: Some(attention_proc),
                    hInstance: instance,
                    lpszClassName: name,
                    ..Default::default()
                }) != 0
            }) {
                return None;
            }
            CreateWindowExW(
                WS_EX_APPWINDOW | WS_EX_NOACTIVATE,
                name,
                w!("WinDock"),
                WS_VISIBLE | WS_POPUP,
                bounds.left + (bounds.right - bounds.left) / 2,
                GetSystemMetrics(SM_YVIRTUALSCREEN) + GetSystemMetrics(SM_CYVIRTUALSCREEN) + 1,
                1,
                1,
                None,
                None,
                instance,
                None,
            )
            .ok()
            .map(Self)
        }
    }

    fn flash(&self, action: FLASHWINFO_FLAGS) {
        unsafe {
            let _ = FlashWindowEx(&FLASHWINFO {
                cbSize: std::mem::size_of::<FLASHWINFO>() as u32,
                hwnd: self.0,
                dwFlags: action,
                uCount: 1,
                dwTimeout: 0,
            });
        }
    }
}

unsafe extern "system" fn attention_proc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    DefWindowProcW(hwnd, msg, wp, lp)
}

impl Drop for AttentionWindow {
    fn drop(&mut self) {
        self.flash(FLASHW_STOP);
        unsafe {
            let _ = DestroyWindow(self.0);
        }
    }
}

/// 自动隐藏的任务栏定位可能只剩屏幕边缘的两像素，将完整尺寸投影回所属屏幕内。
pub(super) fn taskbar_cover(
    tray: HWND,
    pass_through: bool,
    ctx: CoverContext,
    cancel: Option<Arc<CancelSignal>>,
) -> Option<DesktopCover> {
    let mut bounds = RECT::default();
    unsafe { GetWindowRect(tray, &mut bounds).ok()? };
    let screen = monitor_of_window(tray)?.rect;
    DesktopCover::new(tray, revealed_bounds(bounds, screen), pass_through, false, ctx, cancel)
}

/// 校验矩形是否已达有效最小尺寸且与所属屏幕存在交集。
fn valid_overflow_rect(rect: RECT, screen: RECT, dpi: u32) -> bool {
    let min_dim = dp(48, dpi);
    rect.right - rect.left >= min_dim
        && rect.bottom - rect.top >= min_dim
        && rects_intersect(rect, screen)
}

/// 计算两个屏幕矩形的最小外接联合矩形。
fn rect_union(a: RECT, b: RECT) -> RECT {
    RECT {
        left: a.left.min(b.left),
        top: a.top.min(b.top),
        right: a.right.max(b.right),
        bottom: a.bottom.max(b.bottom),
    }
}

/// 构造溢出面板处于空壳/离屏状态时，基于任务栏位置推导出的通知区兜底遮罩矩形。
fn fallback_overflow_anchor(tray_rect: RECT, screen: RECT, dpi: u32) -> RECT {
    let width = dp(420, dpi).min((screen.right - screen.left).max(1));
    let height = dp(360, dpi).min((screen.bottom - screen.top).max(1));
    let has_tray = tray_rect.right > tray_rect.left && tray_rect.bottom > tray_rect.top;
    if has_tray {
        let tray_w = tray_rect.right - tray_rect.left;
        let tray_h = tray_rect.bottom - tray_rect.top;
        if tray_w < tray_h {
            // 竖直停靠任务栏：按左右侧贴边并靠向底部通知区
            let left = if tray_rect.left - screen.left <= screen.right - tray_rect.right {
                tray_rect.right.clamp(screen.left, (screen.right - width).max(screen.left))
            } else {
                (tray_rect.left - width).clamp(screen.left, (screen.right - width).max(screen.left))
            };
            let bottom = screen.bottom;
            return RECT {
                left,
                top: (bottom - height).max(screen.top),
                right: left + width,
                bottom,
            };
        }
        // 顶部或底部水平任务栏：靠向右下/右上通知角
        let top_docked = tray_rect.top - screen.top < screen.bottom - tray_rect.bottom;
        let top = if top_docked {
            tray_rect.bottom.clamp(screen.top, (screen.bottom - height).max(screen.top))
        } else {
            (tray_rect.top - height).clamp(screen.top, (screen.bottom - height).max(screen.top))
        };
        return RECT {
            left: (screen.right - width).max(screen.left),
            top,
            right: screen.right,
            bottom: top + height,
        };
    }
    RECT {
        left: (screen.right - width).max(screen.left),
        top: (screen.bottom - height).max(screen.top),
        right: screen.right,
        bottom: screen.bottom,
    }
}

/// 综合原生溢出窗口矩形、上次已知展开矩形和任务栏位置计算完整保护遮罩矩形（纯几何函数）。
/// 若基准区域尚未触及屏幕底边 4dp 触发条，底边自动止步于触发条上方，避免压碰全宽 Trigger 导致遮罩 Z 序让位。
fn compute_overflow_cover_bounds(
    window_rect: RECT,
    cached_rect: Option<RECT>,
    tray_rect: RECT,
    screen: RECT,
    dpi: u32,
) -> RECT {
    let valid_window = valid_overflow_rect(window_rect, screen, dpi)
        .then(|| revealed_bounds(window_rect, screen));
    let valid_cached = cached_rect
        .filter(|&r| valid_overflow_rect(r, screen, dpi))
        .map(|r| revealed_bounds(r, screen));
    let base = match (valid_window, valid_cached) {
        (Some(win), Some(cached)) => rect_union(win, cached),
        (Some(win), None) => win,
        (None, Some(cached)) => cached,
        (None, None) => fallback_overflow_anchor(tray_rect, screen, dpi),
    };
    let trigger_guard = dp(4, dpi);
    let preserve_trigger = base.bottom <= screen.bottom - trigger_guard;
    let margin_x = dp(72, dpi);
    let margin_top = dp(96, dpi);
    let margin_bottom = dp(24, dpi);
    let max_bottom = if preserve_trigger {
        screen.bottom - trigger_guard
    } else {
        screen.bottom
    };
    RECT {
        left: (base.left - margin_x).max(screen.left),
        right: (base.right + margin_x).min(screen.right),
        top: (base.top - margin_top).max(screen.top),
        bottom: (base.bottom + margin_bottom).min(max_bottom).max(base.bottom.min(max_bottom)),
    }
}

/// 校验内层目标矩形在向外扩展 `pad` 后是否完全被遮罩矩形覆盖，防止阴影外扩或网格变大导致泄露。
pub(super) fn rect_covered_by(inner: RECT, cover: RECT, pad: i32) -> bool {
    inner.right > inner.left
        && inner.bottom > inner.top
        && cover.right > cover.left
        && cover.bottom > cover.top
        && inner.left - pad >= cover.left
        && inner.top - pad >= cover.top
        && inner.right + pad <= cover.right
        && inner.bottom + pad <= cover.bottom
}

/// Explorer 展开溢出面板时可能扩大网格尺寸并重新对齐托盘箭头，结合历史展开矩形预留保护边距并避让底边触发条。
pub(super) fn overflow_cover(
    window: HWND,
    tray: HWND,
    cached_rect: Option<RECT>,
    pass_through: bool,
    ctx: CoverContext,
    cancel: Option<Arc<CancelSignal>>,
) -> Option<(DesktopCover, RECT)> {
    let mut window_rect = RECT::default();
    let _ = unsafe { GetWindowRect(window, &mut window_rect) };
    let mut tray_rect = RECT::default();
    let _ = unsafe { GetWindowRect(tray, &mut tray_rect) };
    let monitor = monitor_of_window(tray).or_else(|| monitor_of_window(window))?;
    let screen = monitor.rect;
    let dpi = monitor.dpi;
    let bounds = compute_overflow_cover_bounds(window_rect, cached_rect, tray_rect, screen, dpi);
    let cover = DesktopCover::new(window, bounds, pass_through, true, ctx, cancel)?;
    Some((cover, bounds))
}

fn revealed_bounds(bounds: RECT, screen: RECT) -> RECT {
    let width = (bounds.right - bounds.left).min(screen.right - screen.left);
    let height = (bounds.bottom - bounds.top).min(screen.bottom - screen.top);
    let left = bounds.left.clamp(screen.left, screen.right - width);
    let top = bounds.top.clamp(screen.top, screen.bottom - height);
    RECT {
        left,
        top,
        right: left + width,
        bottom: top + height,
    }
}

/// 从顶部栏图标下方打开原生菜单，空间不足时向上弹，并限制在该屏幕的工作区内。
fn menu_position(anchor: RECT, work: RECT, width: i32, height: i32, gap: i32) -> POINT {
    let left = anchor
        .left
        .clamp(work.left, (work.right - width).max(work.left));
    let bottom = anchor.bottom.saturating_add(gap).max(work.top);
    let max_top = (work.bottom - height).max(work.top);
    let top = if bottom <= max_top {
        bottom
    } else {
        (anchor.top - gap - height).clamp(work.top, max_top)
    };
    POINT { x: left, y: top }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PopupKind {
    NativeMenu,
    ToolkitMenu,
    ToolWindow,
}

/// 过滤阴影辅助窗、壳层窗口及 WinDock 自有窗口，避免将其误判为应用托盘菜单。
fn is_ignored_popup_class(class: &str) -> bool {
    matches!(
        class,
        "SysShadow"
            | "PerryShadowWnd"
            | "tooltips_class32"
            | "Shell_TrayWnd"
            | "Shell_SecondaryTrayWnd"
            | "Progman"
            | "WorkerW"
            | "Shell_IconView"
            | "Windows.UI.Input.InputSite.WindowClass"
            | "Windows.UI.Composition.DesktopWindowContentBridge"
    ) || class.starts_with("WinDock")
        || class.starts_with("NotifyIconOverflowWindow")
        || class.starts_with("TopLevelWindowForOverflowXamlIsland")
        || class.starts_with("Xaml_WindowedPopupClass")
}

/// 判断类名是否属于常见无边框 UI 框架的独立浮窗（如 Qt、Electron/CEF、Flutter、WPF、DuiLib）。
fn is_toolkit_popup_class(class: &str) -> bool {
    (class.starts_with("Qt") && class.contains("QWindow"))
        || class.starts_with("Chrome_WidgetWin_")
        || class.starts_with("FLUTTER_")
        || class.starts_with("HwndWrapper[")
        || class == "DuiMenuWnd"
        || class.contains("MenuWnd")
        || class.contains("PopupMenu")
}

/// 识别标准菜单、Qt 弹出菜单以及无边框自绘菜单窗（包含不带 WS_EX_TOOLWINDOW 或带 DWM 标题位的新框架浮窗）。
fn popup_kind(class: &str, style: WINDOW_STYLE, ex_style: WINDOW_EX_STYLE) -> Option<PopupKind> {
    if is_ignored_popup_class(class) {
        return None;
    }
    if style.contains(WS_CHILD)
        || ex_style.contains(WS_EX_APPWINDOW)
        || ex_style.contains(WS_EX_TRANSPARENT)
    {
        return None;
    }
    if class == "#32768" {
        Some(PopupKind::NativeMenu)
    } else if class.starts_with("Qt") && class.contains("QWindowPopup") {
        Some(PopupKind::ToolkitMenu)
    } else if is_toolkit_popup_class(class)
        && (style.contains(WS_POPUP)
            || ex_style.contains(WS_EX_TOOLWINDOW)
            || ex_style.contains(WS_EX_TOPMOST)
            || ex_style.contains(WS_EX_NOACTIVATE))
    {
        Some(PopupKind::ToolWindow)
    } else if !style.contains(WS_CAPTION)
        && (style.contains(WS_POPUP) || ex_style.contains(WS_EX_TOOLWINDOW))
    {
        Some(PopupKind::ToolWindow)
    } else {
        None
    }
}

fn window_popup_kind(hwnd: HWND) -> Option<PopupKind> {
    unsafe {
        // DWM 隐身/过渡遮蔽的窗口（如 UWP 后台预热窗）不视为当前可见菜单。
        let mut cloaked = 0u32;
        if DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut u32 as *mut _,
            4,
        )
        .is_ok()
            && cloaked != 0
        {
            return None;
        }
        popup_kind(
            &class_name(hwnd),
            WINDOW_STYLE(GetWindowLongPtrW(hwnd, GWL_STYLE) as u32),
            WINDOW_EX_STYLE(GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32),
        )
    }
}

fn popup_windows() -> Vec<HWND> {
    unsafe extern "system" fn collect(hwnd: HWND, data: LPARAM) -> BOOL {
        if IsWindowVisible(hwnd).as_bool() && window_popup_kind(hwnd).is_some() {
            (*(data.0 as *mut Vec<HWND>)).push(hwnd);
        }
        true.into()
    }
    let mut windows = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(collect), LPARAM(&mut windows as *mut _ as isize));
    }
    windows
}

/// 跨不同 DPI 缩放的显示器移动光标时，Windows 首次 `SetCursorPos` 可能按旧缩放落偏，必要时补校一次并返回真实落点。
pub(super) fn move_cursor_verified(target: POINT) -> Option<POINT> {
    unsafe {
        SetCursorPos(target.x, target.y).ok()?;
        let mut actual = POINT::default();
        if GetCursorPos(&mut actual).is_ok()
            && ((actual.x - target.x).abs() > 2 || (actual.y - target.y).abs() > 2)
        {
            let _ = SetCursorPos(target.x, target.y);
            let _ = GetCursorPos(&mut actual);
        }
        Some(actual)
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct CursorMove {
    pub restore_to: POINT,
    pub moved_to: POINT,
}

/// 判断光标在等待菜单期间是否仅发生轻微抖动（未被用户主动大幅移走）。
fn within_cursor_jitter(current: POINT, target: POINT, tolerance: i32) -> bool {
    (current.x - target.x).abs() <= tolerance && (current.y - target.y).abs() <= tolerance
}

/// 若光标仍在临时点击位置附近，将其还原到用户原先在顶部栏点击的位置。
fn restore_cursor_near(original: POINT, moved_to: POINT, tolerance: i32) -> bool {
    let mut current = POINT::default();
    unsafe {
        if GetCursorPos(&mut current).is_ok()
            && current != original
            && within_cursor_jitter(current, moved_to, tolerance)
        {
            return move_cursor_verified(original).is_some();
        }
    }
    false
}

/// 未知进程的托盘项只接受紧邻真实托盘按钮的新菜单。
fn touches_source(rect: RECT, source: POINT, tolerance: i32) -> bool {
    let within_x = (rect.left - tolerance..=rect.right + tolerance).contains(&source.x);
    let within_y = (rect.top - tolerance..=rect.bottom + tolerance).contains(&source.y);
    within_x && within_y
}

/// 判断两个规范化可执行路径是否属于同一应用安装目录树下的主程序与子模块（排除系统或公共程序根目录）。
fn same_app_bundle(a: &str, b: &str) -> bool {
    use std::path::{Component, Path};
    let Some(da) = Path::new(a).parent() else { return false };
    let Some(db) = Path::new(b).parent() else { return false };
    let (shorter, longer) = if da.as_os_str().len() <= db.as_os_str().len() {
        (da, db)
    } else {
        (db, da)
    };
    let normals: Vec<String> = shorter
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().to_lowercase()),
            _ => None,
        })
        .collect();
    if normals.len() < 2 {
        return false;
    }
    if matches!(
        normals.last().map(String::as_str),
        Some("program files" | "program files (x86)" | "programs" | "windows" | "system32" | "syswow64" | "windowsapps")
    ) {
        return false;
    }
    let s_str = shorter.to_string_lossy();
    let l_str = longer.to_string_lossy();
    l_str.len() > s_str.len()
        && l_str.starts_with(s_str.as_ref())
        && matches!(l_str.as_bytes().get(s_str.len()), Some(b'\\') | Some(b'/'))
}

/// 将指定已捕获菜单窗口与顶部栏锚点对齐，返回当前窗口矩形与本次是否实际调整了位置。
fn align_menu_to_anchor(hwnd: HWND, anchor: RECT) -> Option<(RECT, bool)> {
    if hwnd.0.is_null() || unsafe { !IsWindow(hwnd).as_bool() || !IsWindowVisible(hwnd).as_bool() || IsHungAppWindow(hwnd).as_bool() } {
        return None;
    }
    let mut rect = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut rect).is_err() }
        || rect.right <= rect.left
        || rect.bottom <= rect.top
    {
        return None;
    }
    let monitor = unsafe { MonitorFromRect(&anchor, MONITOR_DEFAULTTONEAREST) };
    let monitor = monitor_info(monitor)?;
    let gap = crate::win32::dp(4, monitor.dpi);
    let point = menu_position(
        anchor,
        monitor.work,
        rect.right - rect.left,
        rect.bottom - rect.top,
        gap,
    );
    if rect.left == point.x && rect.top == point.y {
        return Some((rect, false));
    }
    let ok = unsafe {
        SetWindowPos(
            hwnd,
            None,
            point.x,
            point.y,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOSENDCHANGING,
        )
        .is_ok()
    };
    if ok {
        let _ = unsafe { GetWindowRect(hwnd, &mut rect) };
    }
    Some((rect, ok))
}

/// 在异步布局稳定期内持续将自定义菜单约束在顶部栏锚点下方，防止应用首帧重算坐标将其拖回底部。
pub(crate) fn keep_menu_at_anchor(hwnd: HWND, anchor: RECT) {
    let _ = align_menu_to_anchor(hwnd, anchor);
}

/// 顶栏左键结束已追踪的菜单循环，避免下一次激活落到旧菜单。
pub(crate) fn dismiss_tray_menu(hwnd: HWND) {
    if window_popup_kind(hwnd).is_none() || !unsafe { IsWindowVisible(hwnd).as_bool() } {
        return;
    }
    unsafe {
        // 原生菜单由其线程中的菜单宿主接收 WM_CANCELMODE。
        let thread = GetWindowThreadProcessId(hwnd, None);
        let mut info = GUITHREADINFO { cbSize: std::mem::size_of::<GUITHREADINFO>() as u32, ..Default::default() };
        if thread != 0 && GetGUIThreadInfo(thread, &mut info).is_ok() && !info.hwndMenuOwner.0.is_null() {
            let _ = PostMessageW(info.hwndMenuOwner, WM_CANCELMODE, WPARAM(0), LPARAM(0));
        }
        let _ = PostMessageW(hwnd, WM_CANCELMODE, WPARAM(0), LPARAM(0));
        // Qt 等自绘菜单支持 Escape。定向发送，避免把按键交给正在切换的其他应用。
        let esc = WPARAM(windows::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE.0 as usize);
        let _ = PostMessageW(hwnd, WM_KEYDOWN, esc, LPARAM(1));
        let _ = PostMessageW(hwnd, WM_KEYUP, esc, LPARAM(0xc000_0001u32 as isize));
    }
}

pub(super) struct MenuPlacement {
    old_windows: Vec<HWND>,
    owner_pids: HashSet<u32>,
    owner_exes: HashSet<String>,
    anchor: RECT,
    source: POINT,
    live_source: Option<POINT>,
    cursor: Option<POINT>,
    target_elevated: bool,
    placed: bool,
    observed: Option<HWND>,
    observed_kind: Option<PopupKind>,
    placed_at: Option<Instant>,
    last_rect: Option<RECT>,
    last_change_at: Option<Instant>,
}

pub(super) struct OpenedMenu {
    pub dispatched: bool,
    pub window: Option<HWND>,
    pub used_mouse: bool,
}

thread_local! {
    // 进程外 WinEvent 在注册它的托盘工作线程回调，只跟踪当前一次菜单请求。
    static PENDING_MENU: RefCell<Option<MenuPlacement>> = const { RefCell::new(None) };
}

unsafe extern "system" fn on_popup(
    _: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    id_child: i32,
    _: u32,
    _: u32,
) {
    // 忽略窗口内部子控件或文本光标的频繁移动事件，仅关心顶层窗口本身的变化。
    if event == EVENT_OBJECT_LOCATIONCHANGE && (id_object != 0 || id_child != 0) {
        return;
    }
    PENDING_MENU.with(|slot| {
        if let Ok(mut pending) = slot.try_borrow_mut() {
            if let Some(placement) = pending.as_mut() {
                if !placement.placed {
                    placement.try_move(hwnd);
                } else if placement.observed == Some(hwnd)
                    && placement.observed_kind != Some(PopupKind::NativeMenu)
                {
                    placement.enforce_anchor(hwnd);
                }
            }
        }
    });
}

impl MenuPlacement {
    pub fn new(
        anchor: RECT,
        source: POINT,
        cursor: Option<POINT>,
        app_windows: &[isize],
        tray_owners: &[u32],
        owner_exes: &[String],
        target_elevated: bool,
    ) -> Self {
        let owner_pids: HashSet<u32> = tray_owners
            .iter()
            .copied()
            .chain(
                app_windows
                    .iter()
                    .map(|raw| window_pid(HWND(*raw as *mut _))),
            )
            .filter(|pid| *pid != 0)
            .collect();
        let mut exes: HashSet<String> = owner_exes
            .iter()
            .map(|e| canonical_exe_lower(e))
            .filter(|e| !e.is_empty())
            .collect();
        for &pid in &owner_pids {
            let exe = process_image(pid);
            if !exe.is_empty() {
                exes.insert(exe);
            }
        }
        Self {
            old_windows: popup_windows(),
            owner_pids,
            owner_exes: exes,
            anchor,
            source,
            live_source: None,
            cursor,
            target_elevated,
            placed: false,
            observed: None,
            observed_kind: None,
            placed_at: None,
            last_rect: None,
            last_change_at: None,
        }
    }

    /// 鼠标兜底在等待 Explorer 动画稳定后更新真实落点，供自绘菜单位置校验使用。
    pub fn set_live_source(point: POINT) {
        PENDING_MENU.with(|slot| {
            if let Ok(mut pending) = slot.try_borrow_mut() {
                if let Some(placement) = pending.as_mut() {
                    placement.live_source = Some(point);
                }
            }
        });
    }

    /// 先监听应用菜单的出现及移动事件再发送输入，尽早搬移窗口并在短暂稳定期防止异步框架回弹。
    pub fn open_at(
        self,
        mouse_first: bool,
        uia: impl FnOnce() -> bool,
        mouse: impl FnOnce() -> (bool, Option<CursorMove>),
    ) -> OpenedMenu {
        // 注册了多个进程（如腾讯会议/WPS/Electron）时不能只监听单个 PID，必须放开全局过滤以捕获子进程弹出菜单。
        let pid = if self.owner_pids.len() == 1 && self.owner_exes.len() <= 1 {
            *self.owner_pids.iter().next().unwrap_or(&0)
        } else {
            0
        };
        let target_elevated = self.target_elevated;
        let dpi = unsafe { MonitorFromRect(&self.anchor, MONITOR_DEFAULTTONEAREST) };
        let jitter = monitor_info(dpi).map_or(72, |m| crate::win32::dp(72, m.dpi));
        PENDING_MENU.with(|slot| slot.replace(Some(self)));
        let hooks = unsafe {
            [
                EVENT_SYSTEM_MENUPOPUPSTART,
                EVENT_OBJECT_SHOW,
                EVENT_OBJECT_LOCATIONCHANGE,
            ]
            .map(|event| {
                SetWinEventHook(
                    event,
                    event,
                    None,
                    Some(on_popup),
                    pid,
                    0,
                    WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
                )
            })
        };
        // 先走该图标最近成功的方式。收到真实菜单窗口后立即结束等待。
        let (first, second, cursor_move) = if mouse_first {
            let (sent, cmove) = mouse();
            let observed = sent
                && Self::wait_for_menu(
                    Duration::from_millis(370),
                    cmove,
                    jitter,
                    target_elevated,
                );
            let retried = !observed && uia();
            if retried {
                Self::wait_for_menu(Duration::from_millis(180), None, jitter, target_elevated);
            }
            (sent, retried, cmove)
        } else {
            let sent = uia();
            let observed = sent
                && Self::wait_for_menu(Duration::from_millis(180), None, jitter, target_elevated);
            let (retried, cmove) = if observed {
                (false, None)
            } else {
                mouse()
            };
            if retried {
                Self::wait_for_menu(
                    Duration::from_millis(370),
                    cmove,
                    jitter,
                    target_elevated,
                );
            }
            (sent, retried, cmove)
        };
        if let Some(cmove) = cursor_move {
            restore_cursor_near(cmove.restore_to, cmove.moved_to, jitter);
        }
        for hook in hooks.into_iter().filter(|hook| !hook.is_invalid()) {
            unsafe {
                let _ = UnhookWinEvent(hook);
            }
        }
        let state = PENDING_MENU.with(|slot| slot.replace(None));
        OpenedMenu {
            dispatched: first || second,
            window: state.and_then(|state| state.observed),
            used_mouse: if second { !mouse_first } else { mouse_first },
        }
    }

    fn wait_for_menu(
        timeout: Duration,
        cursor_move: Option<CursorMove>,
        jitter: i32,
        target_elevated: bool,
    ) -> bool {
        let start = Instant::now();
        let deadline = start + timeout;
        // 提权应用的菜单一旦拿到前台就会触发 UIPI 拦截 SetCursorPos，必须抢在提权夺焦前尽快归还光标。
        let cursor_grace = if target_elevated {
            Duration::from_millis(18)
        } else {
            Duration::from_millis(45)
        };
        let mut cursor_restored = false;
        let mut msg = MSG::default();
        loop {
            // 消息检查也会分发排队的进程外 WinEvent。
            unsafe {
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    DispatchMessageW(&msg);
                }
            }
            let (placed, observed, is_native, settle_done) = PENDING_MENU.with(|slot| {
                let mut slot = slot.borrow_mut();
                let Some(placement) = slot.as_mut() else {
                    return (false, false, false, true);
                };
                if !placement.placed {
                    for hwnd in popup_windows() {
                        if placement.try_move(hwnd) {
                            break;
                        }
                    }
                } else if let Some(hwnd) = placement.observed {
                    if placement.observed_kind != Some(PopupKind::NativeMenu) {
                        placement.enforce_anchor(hwnd);
                    }
                }
                let is_native = placement.observed_kind == Some(PopupKind::NativeMenu);
                let settle_done = if !placement.placed || is_native {
                    placement.placed
                } else {
                    let now = Instant::now();
                    let placed_elapsed = placement
                        .placed_at
                        .map_or(Duration::ZERO, |t| now.saturating_duration_since(t));
                    let quiet_elapsed = placement
                        .last_change_at
                        .map_or(Duration::ZERO, |t| now.saturating_duration_since(t));
                    let gone = placement.observed.is_some_and(|h| unsafe {
                        !IsWindow(h).as_bool() || !IsWindowVisible(h).as_bool()
                    });
                    gone || placed_elapsed >= Duration::from_millis(80)
                        || quiet_elapsed >= Duration::from_millis(40)
                };
                (
                    placement.placed,
                    placement.observed.is_some(),
                    is_native,
                    settle_done,
                )
            });
            // 菜单已捕获或宽限期一到即刻归还光标，避免鼠标长期停留在底部或被提权窗 UIPI 锁死。
            if !cursor_restored && (placed || start.elapsed() >= cursor_grace) {
                if let Some(cmove) = cursor_move {
                    restore_cursor_near(cmove.restore_to, cmove.moved_to, jitter);
                }
                cursor_restored = true;
            }
            if placed && (is_native || settle_done) {
                return observed;
            }
            if !placed && Instant::now() >= deadline {
                return observed;
            }
            unsafe { MsgWaitForMultipleObjectsEx(None, 8, QS_ALLINPUT, MWMO_INPUTAVAILABLE) };
        }
    }

    /// 检查新增进程 ID 是否属于已知目标应用（同名可执行文件或同一独立安装目录树内的模块）。
    fn matches_owner_exe(&self, pid: u32, nearby: bool) -> bool {
        if self.owner_exes.is_empty() || pid == 0 {
            return false;
        }
        let exe = process_image(pid);
        if exe.is_empty() {
            return false;
        }
        if self.owner_exes.contains(&exe) {
            return true;
        }
        nearby && self.owner_exes.iter().any(|owner| same_app_bundle(&exe, owner))
    }

    /// 在首次移动后的短稳定期内复核菜单位置与尺寸，若应用异步布局将其移回底部则立刻纠正。
    fn enforce_anchor(&mut self, hwnd: HWND) {
        if let Some((rect, moved)) = align_menu_to_anchor(hwnd, self.anchor) {
            if moved || self.last_rect != Some(rect) {
                self.last_rect = Some(rect);
                self.last_change_at = Some(Instant::now());
            }
        }
    }

    fn try_move(&mut self, hwnd: HWND) -> bool {
        if self.placed
            || self.old_windows.contains(&hwnd)
            || !unsafe { IsWindowVisible(hwnd).as_bool() }
        {
            return false;
        }
        let Some(kind) = window_popup_kind(hwnd) else {
            return false;
        };
        let mut rect = RECT::default();
        if unsafe { GetWindowRect(hwnd, &mut rect).is_err() }
            || rect.right <= rect.left
            || rect.bottom <= rect.top
        {
            return false;
        }
        let monitor = unsafe { MonitorFromRect(&self.anchor, MONITOR_DEFAULTTONEAREST) };
        let Some(monitor) = monitor_info(monitor) else {
            return false;
        };
        let w = rect.right - rect.left;
        let h = rect.bottom - rect.top;
        // 过滤 1x1 占位动画帧或近似全屏的主应用窗口。
        if kind == PopupKind::ToolWindow {
            let work_w = (monitor.work.right - monitor.work.left).max(1);
            let work_h = (monitor.work.bottom - monitor.work.top).max(1);
            if w < 16 || h < 16 || w > work_w * 4 / 5 || h > work_h * 9 / 10 {
                return false;
            }
        }
        let tolerance = crate::win32::dp(96, monitor.dpi);
        let anchor = POINT {
            x: self.anchor.left,
            y: self.anchor.bottom,
        };
        let nearby = self
            .live_source
            .is_some_and(|point| touches_source(rect, point, tolerance))
            || touches_source(rect, self.source, tolerance)
            || touches_source(rect, anchor, tolerance)
            || self
                .cursor
                .is_some_and(|cursor| touches_source(rect, cursor, tolerance));
        let pid = window_pid(hwnd);
        let owned = self.owner_pids.contains(&pid) || self.matches_owner_exe(pid, nearby);
        let unknown_owner = self.owner_pids.is_empty() && self.owner_exes.is_empty();
        let neutral_foreign = unknown_owner
            && pid != 0
            && pid != std::process::id()
            && unsafe {
                let mut is_explorer = false;
                let root = GetAncestor(hwnd, GA_ROOT);
                if !root.0.is_null() {
                    is_explorer = is_explorer_window(root);
                }
                !is_explorer
            };
        // 通用工具窗同时需要进程归属和相关落点，避免误移动同进程的通知；无主记录时才退回到非壳层近邻窗口。
        let matches = match kind {
            PopupKind::NativeMenu => owned || (unknown_owner && nearby),
            PopupKind::ToolkitMenu => owned || (neutral_foreign && nearby),
            PopupKind::ToolWindow => (owned || neutral_foreign) && nearby,
        };
        if !matches || unsafe { IsHungAppWindow(hwnd).as_bool() } {
            return false;
        }
        self.observed = Some(hwnd);
        self.observed_kind = Some(kind);
        if let Some((final_rect, _)) = align_menu_to_anchor(hwnd, self.anchor) {
            self.placed = true;
            let now = Instant::now();
            self.placed_at = Some(now);
            self.last_rect = Some(final_rect);
            self.last_change_at = Some(now);
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anchored_menu_stays_inside_the_clicked_monitor() {
        let work = RECT {
            left: -1920,
            top: 0,
            right: 0,
            bottom: 1080,
        };
        let top_icon = RECT {
            left: -60,
            top: 0,
            right: -32,
            bottom: 32,
        };
        let point = menu_position(top_icon, work, 250, 300, 4);
        assert_eq!((point.x, point.y), (-250, 36));
        let bottom_icon = RECT {
            top: 1030,
            bottom: 1060,
            ..top_icon
        };
        assert_eq!(menu_position(bottom_icon, work, 250, 300, 4).y, 726);
    }

    #[test]
    fn cover_includes_the_fully_revealed_taskbar() {
        let screen = RECT {
            left: 0,
            top: 0,
            right: 3072,
            bottom: 1920,
        };
        let tucked = RECT {
            left: 0,
            top: 1918,
            right: 3072,
            bottom: 2014,
        };
        assert_eq!(revealed_bounds(tucked, screen).top, 1824);
    }

    #[test]
    fn recognizes_toolkit_popup_without_accepting_normal_windows() {
        assert_eq!(
            popup_kind("#32768", WS_POPUP, WS_EX_TOOLWINDOW),
            Some(PopupKind::NativeMenu)
        );
        assert_eq!(
            popup_kind(
                "Qt683QWindowPopupSaveBits",
                WS_VISIBLE,
                WS_EX_TOOLWINDOW | WS_EX_LAYERED
            ),
            Some(PopupKind::ToolkitMenu)
        );
        // 腾讯会议 WMPopupMenu / Qt 无边框窗口 / Flutter / Electron 等常不带 WS_EX_TOOLWINDOW 或带 DWM WS_CAPTION
        assert_eq!(
            popup_kind(
                "Qt662QWindowIcon",
                WS_POPUP | WS_VISIBLE,
                WS_EX_LAYERED | WS_EX_TOPMOST
            ),
            Some(PopupKind::ToolWindow)
        );
        assert_eq!(
            popup_kind(
                "Qt662QWindowIcon",
                WS_POPUP | WS_CAPTION,
                WS_EX_LAYERED | WS_EX_NOACTIVATE
            ),
            Some(PopupKind::ToolWindow)
        );
        assert_eq!(
            popup_kind(
                "Qt662QWindowToolSaveBits",
                WS_POPUP | WS_VISIBLE,
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE
            ),
            Some(PopupKind::ToolWindow)
        );
        assert_eq!(
            popup_kind(
                "Chrome_WidgetWin_1",
                WS_POPUP | WS_CAPTION,
                WS_EX_TOPMOST
            ),
            Some(PopupKind::ToolWindow)
        );
        assert_eq!(
            popup_kind("FLUTTER_HOST_WINDOW", WS_POPUP, WS_EX_LAYERED),
            Some(PopupKind::ToolWindow)
        );
        assert_eq!(
            popup_kind("DuiMenuWnd", WS_POPUP, WINDOW_EX_STYLE(0)),
            Some(PopupKind::ToolWindow)
        );
        assert_eq!(
            popup_kind("CustomPopupClass", WS_POPUP, WS_EX_TOPMOST),
            Some(PopupKind::ToolWindow)
        );
        // 阴影窗、透明穿透窗、子窗、应用主窗及普通带标题栏窗口必须被排除
        assert_eq!(
            popup_kind("PerryShadowWnd", WS_POPUP, WS_EX_TOOLWINDOW | WS_EX_LAYERED),
            None
        );
        assert_eq!(
            popup_kind("SysShadow", WS_POPUP, WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT),
            None
        );
        assert_eq!(
            popup_kind("Qt662QWindowIcon", WS_POPUP, WS_EX_TRANSPARENT | WS_EX_LAYERED),
            None
        );
        assert_eq!(
            popup_kind("Qt662QWindowIcon", WS_CHILD, WS_EX_TOOLWINDOW),
            None
        );
        assert_eq!(
            popup_kind("Application", WS_POPUP | WS_CAPTION, WS_EX_TOOLWINDOW),
            None
        );
        assert_eq!(
            popup_kind("Application", WS_POPUP, WS_EX_TOOLWINDOW | WS_EX_APPWINDOW),
            None
        );
    }

    #[test]
    fn same_app_bundle_matches_nested_helpers_only_under_app_root() {
        assert!(same_app_bundle(
            r"c:\software\wemeet\wemeetapp.exe",
            r"c:\software\wemeet\3.48.0.443\wmexternal.exe"
        ));
        assert!(same_app_bundle(
            r"c:\users\demo\appdata\roaming\baidu\baidunetdisk\baidunetdisk.exe",
            r"c:\users\demo\appdata\roaming\baidu\baidunetdisk\module\browserengine\baidunetdiskunite.exe"
        ));
        assert!(!same_app_bundle(
            r"c:\software\a\a.exe",
            r"c:\software\b\b.exe"
        ));
        assert!(!same_app_bundle(
            r"c:\program files\a\a.exe",
            r"c:\program files\b\b.exe"
        ));
        assert!(!same_app_bundle(
            r"c:\tools\a.exe",
            r"c:\tools\b.exe"
        ));
    }

    #[test]
    fn cursor_jitter_tolerance_allows_small_hand_tremor_and_rejects_intentional_move() {
        let moved = POINT { x: 495, y: 1621 };
        assert!(within_cursor_jitter(moved, moved, 48));
        assert!(within_cursor_jitter(POINT { x: 503, y: 1615 }, moved, 48));
        assert!(!within_cursor_jitter(POINT { x: 600, y: 1621 }, moved, 48));
    }

    #[test]
    fn tool_window_menu_moves_to_topbar_when_overflow_button_shifts_before_click() {
        unsafe {
            let stale_source = POINT { x: 495, y: 1740 };
            let settled_click = POINT { x: 495, y: 1621 };
            let anchor = RECT {
                left: 641,
                top: 13,
                right: 701,
                bottom: 59,
            };
            let menu_w = 268;
            let menu_h = 312;

            // 先创建同进程不相关位置的通知工具窗，再创建点击位置处的自定义托盘菜单。
            let unrelated = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
                w!("Static"),
                w!(""),
                WS_POPUP | WS_VISIBLE,
                2500,
                1600,
                200,
                80,
                None,
                None,
                crate::win32::hinstance(),
                None,
            )
            .unwrap();
            let custom_menu = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
                w!("Static"),
                w!(""),
                WS_POPUP | WS_VISIBLE,
                settled_click.x,
                settled_click.y - menu_h,
                menu_w,
                menu_h,
                None,
                None,
                crate::win32::hinstance(),
                None,
            )
            .unwrap();

            let mut placement = MenuPlacement::new(
                anchor,
                stale_source,
                Some(POINT { x: 670, y: 30 }),
                &[custom_menu.0 as isize],
                &[],
                &[],
                false,
            );
            // 仅将与按钮在动画前创建并存在于 old_windows 之外的窗口纳入测试。
            placement.old_windows.retain(|&h| h != unrelated && h != custom_menu);
            placement.live_source = Some(settled_click);

            assert!(!placement.try_move(unrelated));
            assert!(placement.try_move(custom_menu));

            let mut moved = RECT::default();
            GetWindowRect(custom_menu, &mut moved).unwrap();
            let monitor = monitor_info(MonitorFromRect(&anchor, MONITOR_DEFAULTTONEAREST)).unwrap();
            let expected = menu_position(
                anchor,
                monitor.work,
                menu_w,
                menu_h,
                crate::win32::dp(4, monitor.dpi),
            );
            assert_eq!((moved.left, moved.top), (expected.x, expected.y));

            let _ = DestroyWindow(unrelated);
            let _ = DestroyWindow(custom_menu);
        }
    }

    #[test]
    fn open_at_falls_back_to_mouse_and_captures_shifted_tool_window() {
        unsafe {
            let stale_source = POINT { x: 495, y: 1740 };
            let settled_click = POINT { x: 495, y: 1621 };
            let anchor = RECT {
                left: 641,
                top: 13,
                right: 701,
                bottom: 59,
            };
            let menu_w = 268;
            let menu_h = 312;

            let custom_menu = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
                w!("Static"),
                w!(""),
                WS_POPUP,
                settled_click.x,
                settled_click.y - menu_h,
                menu_w,
                menu_h,
                None,
                None,
                crate::win32::hinstance(),
                None,
            )
            .unwrap();

            let mut placement = MenuPlacement::new(
                anchor,
                stale_source,
                Some(POINT { x: 670, y: 30 }),
                &[custom_menu.0 as isize],
                &[],
                &[],
                false,
            );
            placement.old_windows.retain(|&h| h != custom_menu);

            let opened = placement.open_at(
                false,
                || false,
                || {
                    MenuPlacement::set_live_source(settled_click);
                    let _ = ShowWindow(custom_menu, SW_SHOWNA);
                    (
                        true,
                        Some(CursorMove {
                            restore_to: POINT { x: 670, y: 30 },
                            moved_to: settled_click,
                        }),
                    )
                },
            );

            assert!(opened.dispatched);
            assert!(opened.used_mouse);
            assert_eq!(opened.window, Some(custom_menu));

            let mut moved = RECT::default();
            GetWindowRect(custom_menu, &mut moved).unwrap();
            let monitor = monitor_info(MonitorFromRect(&anchor, MONITOR_DEFAULTTONEAREST)).unwrap();
            let expected = menu_position(
                anchor,
                monitor.work,
                menu_w,
                menu_h,
                crate::win32::dp(4, monitor.dpi),
            );
            assert_eq!((moved.left, moved.top), (expected.x, expected.y));

            let _ = DestroyWindow(custom_menu);
        }
    }

    #[test]
    fn frameless_popup_without_toolwindow_matches_by_exe_and_resists_async_snapback() {
        unsafe {
            let settled_click = POINT { x: 495, y: 1621 };
            let anchor = RECT {
                left: 641,
                top: 13,
                right: 701,
                bottom: 59,
            };
            let menu_w = 240;
            let menu_h = 280;

            // 模拟不带 WS_EX_TOOLWINDOW 的无边框自绘菜单窗，并在显示后再次异步移位
            let custom_menu = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_LAYERED | WS_EX_NOACTIVATE,
                w!("Static"),
                w!(""),
                WS_POPUP,
                0,
                0,
                menu_w,
                menu_h,
                None,
                None,
                crate::win32::hinstance(),
                None,
            )
            .unwrap();

            let exe = crate::win32::exe_path().to_string_lossy().into_owned();
            let mut placement = MenuPlacement::new(
                anchor,
                settled_click,
                Some(POINT { x: 670, y: 30 }),
                &[],
                &[],
                &[exe],
                false,
            );
            placement.old_windows.retain(|&h| h != custom_menu);

            let opened = placement.open_at(
                false,
                || false,
                || {
                    MenuPlacement::set_live_source(settled_click);
                    let _ = ShowWindow(custom_menu, SW_SHOWNA);
                    // 模拟异步框架在显示之后才调用 SetWindowPos 把菜单摆放到点击点附近
                    let _ = SetWindowPos(
                        custom_menu,
                        None,
                        settled_click.x,
                        settled_click.y - menu_h,
                        0,
                        0,
                        SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                    (
                        true,
                        Some(CursorMove {
                            restore_to: POINT { x: 670, y: 30 },
                            moved_to: settled_click,
                        }),
                    )
                },
            );
            assert_eq!(opened.window, Some(custom_menu));

            let monitor = monitor_info(MonitorFromRect(&anchor, MONITOR_DEFAULTTONEAREST)).unwrap();
            let expected = menu_position(
                anchor,
                monitor.work,
                menu_w,
                menu_h,
                crate::win32::dp(4, monitor.dpi),
            );
            let mut moved = RECT::default();
            GetWindowRect(custom_menu, &mut moved).unwrap();
            assert_eq!((moved.left, moved.top), (expected.x, expected.y));

            // 模拟菜单打开后框架再次尝试把它拖回底部，keep_menu_at_anchor 应立刻纠偏回顶部锚点
            let _ = SetWindowPos(
                custom_menu,
                None,
                settled_click.x,
                settled_click.y - menu_h,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
            keep_menu_at_anchor(custom_menu, anchor);
            GetWindowRect(custom_menu, &mut moved).unwrap();
            assert_eq!((moved.left, moved.top), (expected.x, expected.y));

            let _ = DestroyWindow(custom_menu);
        }
    }

    #[test]
    fn capture_exclusion_guard_excludes_intersecting_windows_and_restores_on_drop() {
        unsafe {
            let bounds = RECT {
                left: 100,
                top: 900,
                right: 600,
                bottom: 980,
            };
            let intersecting = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE,
                w!("Static"),
                w!(""),
                WS_POPUP | WS_VISIBLE,
                200,
                880,
                160,
                80,
                None,
                None,
                crate::win32::hinstance(),
                None,
            )
            .unwrap();
            let disjoint = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE,
                w!("Static"),
                w!(""),
                WS_POPUP | WS_VISIBLE,
                200,
                200,
                160,
                80,
                None,
                None,
                crate::win32::hinstance(),
                None,
            )
            .unwrap();

            let mut aff_hit = 0u32;
            let mut aff_miss = 0u32;
            {
                let _guard = CaptureExclusionGuard::exclude_intersecting(
                    &[intersecting.0 as isize, disjoint.0 as isize],
                    bounds,
                );
                GetWindowDisplayAffinity(intersecting, &mut aff_hit).unwrap();
                GetWindowDisplayAffinity(disjoint, &mut aff_miss).unwrap();
                assert_eq!(aff_hit, WDA_EXCLUDEFROMCAPTURE.0);
                assert_eq!(aff_miss, WDA_NONE.0);
            }
            GetWindowDisplayAffinity(intersecting, &mut aff_hit).unwrap();
            assert_eq!(aff_hit, WDA_NONE.0);

            let _ = DestroyWindow(intersecting);
            let _ = DestroyWindow(disjoint);
        }
    }

    #[test]
    fn own_exclusion_and_external_occlusion_checks_work_together() {
        unsafe {
            // 将两个测试窗口放到虚拟屏幕左侧并预留一个窗口宽度，避免桌面上的应用干扰遮挡判断。
            let (width, height) = (200, 120);
            let left = GetSystemMetrics(SM_XVIRTUALSCREEN) - 2 * width;
            let top = GetSystemMetrics(SM_YVIRTUALSCREEN);
            let bounds = RECT {
                left,
                top,
                right: left + width,
                bottom: top + height,
            };
            let target = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                w!("Static"),
                w!(""),
                WS_POPUP | WS_VISIBLE,
                left,
                top,
                width,
                height,
                None,
                None,
                crate::win32::hinstance(),
                None,
            )
            .unwrap();
            let cover = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE,
                w!("Static"),
                w!(""),
                WS_POPUP | WS_VISIBLE,
                left,
                top,
                width,
                height,
                None,
                None,
                crate::win32::hinstance(),
                None,
            )
            .unwrap();
            // 确保遮罩在目标上方，实际覆盖同进程置顶窗口应被跳过的场景。
            SetWindowPos(cover, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE).unwrap();
            assert!(is_cover_above_any_visible(cover, &[target.0 as isize]));

            let mut aff_cover = 0u32;
            {
                let _guard = CaptureExclusionGuard::exclude_own_intersecting(bounds);
                GetWindowDisplayAffinity(cover, &mut aff_cover).unwrap();
                assert_eq!(aff_cover, WDA_EXCLUDEFROMCAPTURE.0);
                // 自身进程创建的遮罩不应被判定为“外部窗口遮挡”
                assert!(!is_occluded_by_external_window(target, bounds));
            }
            GetWindowDisplayAffinity(cover, &mut aff_cover).unwrap();
            assert_eq!(aff_cover, WDA_NONE.0);

            let _ = DestroyWindow(cover);
            let _ = DestroyWindow(target);
        }
    }

    #[test]
    fn cover_window_stays_below_dock_even_when_owner_rises_to_topmost() {
        static COVER_TEST_LOCK: Mutex<()> = Mutex::new(());
        let _lock = COVER_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        unsafe {
            let owner = CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE,
                w!("Static"),
                w!(""),
                WS_POPUP | WS_VISIBLE,
                120,
                900,
                320,
                48,
                None,
                None,
                crate::win32::hinstance(),
                None,
            )
            .unwrap();
            let dock = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE,
                w!("Static"),
                w!(""),
                WS_POPUP | WS_VISIBLE,
                160,
                860,
                240,
                88,
                None,
                None,
                crate::win32::hinstance(),
                None,
            )
            .unwrap();
            let _ = SetWindowPos(dock, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);

            {
                let mut dib = DibTarget::default();
                assert!(dib.ensure(320, 48));
                let cover = CoverWindow::from_memory_dc(
                    owner,
                    RECT {
                        left: 120,
                        top: 900,
                        right: 440,
                        bottom: 948,
                    },
                    dib.mem_dc.unwrap(),
                    false,
                    false,
                    CoverContext {
                        main_hwnd: 0,
                        keep_above: vec![dock.0 as isize],
                    },
                    None,
                )
                .expect("cover window should be created");
                assert!(cover_active());
                assert!(
                    !is_cover_above_any_visible(cover.hwnd, &[dock.0 as isize]),
                    "遮罩首帧不应压在可见 Dock 上方"
                );

                // 模拟 Explorer 将任务栏提到最顶层，带动 owned 遮罩上浮后，应立即自动把 Dock 抬回上方。
                let _ = SetWindowPos(owner, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
                let mut msg = MSG::default();
                for _ in 0..8 {
                    while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                        DispatchMessageW(&msg);
                    }
                    if !is_cover_above_any_visible(cover.hwnd, &[dock.0 as isize]) {
                        break;
                    }
                    thread::sleep(Duration::from_millis(5));
                }
                assert!(
                    !is_cover_above_any_visible(cover.hwnd, &[dock.0 as isize]),
                    "owner 置顶后遮罩不得继续压在 Dock 上方"
                );
            }

            let _ = DestroyWindow(dock);
            let _ = DestroyWindow(owner);
        }
    }

    #[test]
    fn non_passthrough_cover_cancels_signal_on_mouse_move() {
        let cancel = Arc::new(CancelSignal::new());
        let waiter = cancel.clone();
        let started = Instant::now();
        let handle = thread::spawn(move || waiter.wait_timeout(Duration::from_secs(2)));

        unsafe {
            let owner = CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                w!("Static"),
                w!(""),
                WS_POPUP,
                0,
                0,
                40,
                40,
                None,
                None,
                crate::win32::hinstance(),
                None,
            )
            .unwrap();
            let mut dib = DibTarget::default();
            assert!(dib.ensure(40, 40));
            let cover = CoverWindow::from_memory_dc(
                owner,
                RECT {
                    left: 0,
                    top: 0,
                    right: 40,
                    bottom: 40,
                },
                dib.mem_dc.unwrap(),
                false,
                false,
                CoverContext::default(),
                Some(cancel.clone()),
            )
            .expect("cover window should be created");
            // 后台刷新遮罩必须去掉 WS_EX_TRANSPARENT，阻断鼠标穿透到隐藏任务栏。
            let ex = WINDOW_EX_STYLE(GetWindowLongPtrW(cover.hwnd, GWL_EXSTYLE) as u32);
            assert!(!ex.contains(WS_EX_TRANSPARENT));
            let _ = SendMessageW(cover.hwnd, WM_MOUSEMOVE, WPARAM(0), LPARAM(0));
            assert!(cancel.is_canceled());
            drop(cover);
            let _ = DestroyWindow(owner);
        }

        assert!(handle.join().unwrap());
        assert!(started.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn background_input_guard_ignores_small_upper_jitter_and_cancels_on_keys_clicks_or_bottom_zone() {
        let mut guard = BackgroundInputGuard {
            last_tick: 100,
            origin_cursor: POINT { x: 500, y: 400 },
            last_cursor: POINT { x: 500, y: 400 },
            max_drift_px: 24,
            bottom_zone_y: 940,
        };

        // 1. 屏幕中上部 ≤ 24px 轻微鼠标手抖不取消，并更新内部游标/时间戳
        assert!(!eval_background_input_change(&mut guard, 100, POINT { x: 500, y: 400 }, false));
        assert!(!eval_background_input_change(&mut guard, 105, POINT { x: 504, y: 403 }, false));
        assert_eq!(guard.last_tick, 105);
        assert_eq!(guard.last_cursor, POINT { x: 504, y: 403 });

        // 2. 光标坐标不变但输入 tick 变化（键盘/滚轮操作）立即取消
        assert!(eval_background_input_change(&mut guard, 110, POINT { x: 504, y: 403 }, false));

        // 3. 任意鼠标按键按下立即取消
        assert!(eval_background_input_change(&mut guard, 115, POINT { x: 506, y: 405 }, true));

        // 4. 累计偏移超出 24px 立即取消
        assert!(eval_background_input_change(&mut guard, 120, POINT { x: 525, y: 405 }, false));

        // 5. 光标进入底部热区附近立即取消
        assert!(eval_background_input_change(&mut guard, 125, POINT { x: 508, y: 940 }, false));
    }

    #[test]
    fn non_intersecting_dock_does_not_force_overflow_cover_below() {
        unsafe {
            let dock_far = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE,
                w!("Static"),
                w!(""),
                WS_POPUP | WS_VISIBLE,
                100,
                900,
                200,
                60,
                None,
                None,
                crate::win32::hinstance(),
                None,
            )
            .unwrap();
            let dock_near = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE,
                w!("Static"),
                w!(""),
                WS_POPUP | WS_VISIBLE,
                1420,
                840,
                180,
                100,
                None,
                None,
                crate::win32::hinstance(),
                None,
            )
            .unwrap();
            let overflow_bounds = RECT {
                left: 1500,
                top: 820,
                right: 1800,
                bottom: 980,
            };

            // 不与溢出遮罩相交的居中 Dock 不应触发遮罩让位
            assert!(lowest_visible_hwnd_intersecting(&[dock_far.0 as isize], overflow_bounds).is_none());
            // 相交的窗口仍应被识别并保持在遮罩上方
            assert_eq!(
                lowest_visible_hwnd_intersecting(&[dock_far.0 as isize, dock_near.0 as isize], overflow_bounds),
                Some(dock_near)
            );

            let _ = DestroyWindow(dock_far);
            let _ = DestroyWindow(dock_near);
        }
    }

    #[test]
    fn overflow_cover_bounds_handles_empty_union_and_trigger_guard() {
        let screen = RECT { left: 0, top: 0, right: 1920, bottom: 1080 };
        let tray = RECT { left: 0, top: 1032, right: 1920, bottom: 1080 };

        // 1. 正常悬空窗口扩展边距；若底边扩展后会碰到底边 4dp 触发条，则自动止步于触发条上方
        let win = RECT { left: 1640, top: 820, right: 1840, bottom: 1020 };
        let bounds = compute_overflow_cover_bounds(win, None, tray, screen, 96);
        assert!(rect_covered_by(win, bounds, 0));
        assert_eq!(bounds.left, 1640 - 72);
        assert_eq!(bounds.top, 820 - 96);
        assert_eq!(bounds.bottom, 1020 + 24);

        let near_bottom = RECT { left: 1640, top: 820, right: 1840, bottom: 1070 };
        let guarded = compute_overflow_cover_bounds(near_bottom, None, tray, screen, 96);
        assert!(rect_covered_by(near_bottom, guarded, 0));
        assert_eq!(guarded.bottom, 1080 - 4);

        // 2. 空矩形（XAML 隐藏未初始化态）自动使用历史有效矩形兜底
        let empty = RECT::default();
        let cached = RECT { left: 1580, top: 800, right: 1840, bottom: 1016 };
        let from_cached = compute_overflow_cover_bounds(empty, Some(cached), tray, screen, 96);
        assert!(rect_covered_by(cached, from_cached, 0));

        // 3. 历史矩形与当前窗口共存时取外接并集，防止面板扩大或居中对齐导致外泄
        let expanded = RECT { left: 1500, top: 760, right: 1860, bottom: 1016 };
        let unioned = compute_overflow_cover_bounds(win, Some(expanded), tray, screen, 96);
        assert!(rect_covered_by(win, unioned, 0));
        assert!(rect_covered_by(expanded, unioned, 0));

        // 4. 二者皆为空时回退至通知区锚定区域，绝不返回空矩形
        let fallback = compute_overflow_cover_bounds(empty, None, tray, screen, 96);
        assert!(fallback.right > fallback.left && fallback.bottom > fallback.top);
        assert_eq!(fallback.right, 1920);
        assert!(fallback.bottom <= 1080 - 4);
    }
}
