//! 提醒状态机：纯逻辑，不依赖 Win32，可独立单元测试。
//!
//! 图标更新和 Shell Hook 触发提醒。闪烁结束后保留常亮红点，直到收到清除信号。
//! 正在闪烁的图标共享相位，不影响其他图标的常亮红点。

use std::collections::HashMap;
use std::time::{Duration, Instant};

/// 整组共享的半周期：常态与提醒态各占一半。
pub const PHASE_MS: u32 = 500;
/// 图标更新静默后转为常亮。系统闪烁通知可能只有一次，使用单独的闪烁时限。
pub const IDLE_STOP: Duration = Duration::from_millis(2000);
/// 默认闪烁时限，只控制动画，不代表用户已读。
pub const SAFETY_TIMEOUT: Duration = Duration::from_secs(90);
/// 突发抑制窗口：窗口内多个互不相关的图标同时起闪视为任务栏整体重绘。
pub const BURST_WINDOW: Duration = Duration::from_millis(400);
/// 突发抑制阈值：窗口内不同图标数超过该值（默认 3 个及以上）才检查是否跨进程。
pub const BURST_LIMIT: usize = 2;
/// 起闪前需要的连续确认轮次。
///
/// 单帧像素偏差可能只是抓图噪声、遮挡或一次过渡帧，直接起闪会在没有真实提醒时闪红点。
pub const ALERT_CONFIRM_ROUNDS: u32 = 2;

/// 单个键的连续确认计数：达到阈值才允许进入提醒态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AlertConfirm {
    /// 连续判定为提醒态的次数。
    pub streak: u32,
    /// 达到该次数才允许起闪。
    pub required: u32,
}

impl AlertConfirm {
    pub fn new(required: u32) -> Self {
        Self { streak: 0, required: required.max(1) }
    }

    /// 记录一次"判定为提醒态"，返回本次是否允许进入提醒态。
    pub fn note_alert(&mut self) -> bool {
        self.streak = self.streak.saturating_add(1);
        self.streak >= self.required
    }

    /// 观察到常态或用户已读时立即清零。
    pub fn reset(&mut self) {
        self.streak = 0;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttentionReason {
    /// 托盘图标被应用反复更新（Shell_NotifyIcon NIM_MODIFY）。
    IconUpdate,
    /// 系统外壳报告该应用的窗口正在闪烁（HSHELL_FLASH）。
    ShellHook,
}

/// 渲染所需的提醒视觉状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AttentionVisual {
    /// 当前相位是否处于提醒态。
    pub showing_alert: bool,
}

/// 一次判定的结果，供调用方决定是否重绘与记录日志。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// 首次起闪或常亮后再次起闪，调用方需要启动定时器。
    Raised,
    /// 正在闪烁，本次事件仅延长动画。
    Refreshed,
    /// 处于全局抑制期，事件被丢弃。
    Suppressed,
    /// 判定为任务栏整体重绘导致的群发，整批丢弃。
    Burst,
}

struct Entry {
    reason: AttentionReason,
    owner_pid: Option<u32>,
    /// 有截止时间时参与同步闪烁，None 表示保留常亮红点。
    flash_until: Option<Instant>,
}

#[derive(Default)]
pub struct AttentionState {
    entries: HashMap<String, Entry>,
    /// 起闪前的连续确认计数（按 key）。
    confirms: HashMap<String, AlertConfirm>,
    /// 最近起闪记录，用于突发抑制。
    recent_raises: Vec<(Instant, String, Option<u32>)>,
    epoch: Option<Instant>,
    showing_alert: bool,
    suppress_until: Option<Instant>,
    safety_timeout: Duration,
}

impl AttentionState {
    /// 使用配置中的闪烁时限。
    pub fn set_safety_timeout(&mut self, timeout: Duration) {
        self.safety_timeout = if timeout.is_zero() { SAFETY_TIMEOUT } else { timeout };
    }

    fn safety_timeout(&self) -> Duration {
        if self.safety_timeout.is_zero() { SAFETY_TIMEOUT } else { self.safety_timeout }
    }
}

impl AttentionState {
    pub fn is_active(&self, key: &str) -> bool {
        self.entries.contains_key(key)
    }

    pub fn has_active(&self) -> bool {
        !self.entries.is_empty()
    }

    pub fn is_suppressed(&self, now: Instant) -> bool {
        self.suppress_until.is_some_and(|until| now < until)
    }

    /// 进入全局抑制期：主题切换、Explorer 重建等整体性变化期间丢弃所有触发。
    pub fn suppress_for(&mut self, duration: Duration, now: Instant) {
        let until = now + duration;
        if self.suppress_until.is_none_or(|current| until > current) {
            self.suppress_until = Some(until);
        }
    }

    pub fn visual(&self, key: &str) -> Option<AttentionVisual> {
        self.entries.get(key).map(|entry| AttentionVisual {
            showing_alert: entry.flash_until.is_none() || self.showing_alert,
        })
    }

    /// 记录一次"当前像素偏离常态"的观测，返回本次是否允许进入提醒态。
    ///
    /// 只有连续 `ALERT_CONFIRM_ROUNDS` 轮都判定为提醒态才放行，
    /// 单帧偏差（抓图噪声、遮挡、过渡帧）不会起闪。
    pub fn confirm_alert(&mut self, key: &str) -> bool {
        self.confirms
            .entry(key.to_string())
            .or_insert_with(|| AlertConfirm::new(ALERT_CONFIRM_ROUNDS))
            .note_alert()
    }

    /// 观察到常态、用户点击或切入前台时立即清零确认计数。
    pub fn reset_confirm(&mut self, key: &str) {
        if let Some(confirm) = self.confirms.get_mut(key) {
            confirm.reset();
        }
    }

    /// 记录一次图标更新事件进入提醒态。
    ///
    /// 现由基线判定驱动（`app.rs` 的 `settle_icon_states` 直接调 `raise`），
    /// 保留此入口供测试与未来直接起闪的场景使用。
    pub fn note_event(&mut self, key: &str, owner_pid: Option<u32>, now: Instant) -> Outcome {
        self.raise(key, owner_pid, AttentionReason::IconUpdate, now)
    }

    /// 直接进入提醒态（外部事件已明确表示需要注意）。
    pub fn raise(&mut self, key: &str, owner_pid: Option<u32>, reason: AttentionReason, now: Instant) -> Outcome {
        if self.is_suppressed(now) {
            return Outcome::Suppressed;
        }
        let timeout = self.safety_timeout();
        let entry = if let Some(entry) = self.entries.get_mut(key) {
            // 系统通知优先。应用可能根本不更换托盘图标，不能因图标恢复常态而清掉系统提醒。
            if reason == AttentionReason::ShellHook {
                entry.reason = reason;
                entry.owner_pid = owner_pid.or(entry.owner_pid);
            }
            entry
        } else {
            // 突发抑制只针对新红点，不能把已有的常亮提醒当作新条目删除。
            if self.detect_burst(key, owner_pid, now) {
                return Outcome::Burst;
            }
            self.recent_raises.push((now, key.to_string(), owner_pid));
            self.entries.entry(key.to_string()).or_insert(Entry { reason, owner_pid, flash_until: None })
        };
        let duration = match entry.reason {
            AttentionReason::IconUpdate => IDLE_STOP.min(timeout),
            AttentionReason::ShellHook => timeout,
        };
        if entry.flash_until.replace(now + duration).is_some() {
            return Outcome::Refreshed;
        }
        if self.epoch.is_none() {
            self.epoch = Some(now);
            self.showing_alert = true;
        }
        Outcome::Raised
    }

    /// 同一轮抓图内大量图标同时变为提醒态时，判定为任务栏整体重绘并丢弃**本轮新增**的条目。
    ///
    /// 只丢弃本轮新起闪的条目：此前已经稳定存在的提醒必须保留，
    /// 否则一次抓图异常会把用户真正在等的提醒一起删掉。
    fn detect_burst(&mut self, key: &str, owner_pid: Option<u32>, now: Instant) -> bool {
        self.recent_raises
            .retain(|(at, _, _)| now.saturating_duration_since(*at) <= BURST_WINDOW);
        let others: Vec<&(Instant, String, Option<u32>)> =
            self.recent_raises.iter().filter(|(_, other, _)| other != key).collect();
        // 窗口内新增条目数超过阈值才检查，单个或两个图标同时起闪属于正常情况。
        if others.len() + 1 <= BURST_LIMIT {
            return false;
        }
        // 同一进程的多个图标属于正常情况，只有确认属于不同进程时才判定为整体重绘。
        // 归属进程未知的条目不参与跨进程判定，避免把合法提醒整批吞掉。
        let cross_process = others.iter().any(|(_, _, pid)| match (*pid, owner_pid) {
            (Some(other), Some(current)) => other != current,
            _ => false,
        });
        if !cross_process {
            return false;
        }
        // 只移除本轮窗口内新起闪的条目；更早就在闪的条目保持不动。
        let dropped: Vec<String> = self
            .recent_raises
            .iter()
            .filter(|(at, _, _)| now.saturating_duration_since(*at) <= BURST_WINDOW)
            .map(|(_, key, _)| key.clone())
            .collect();
        for key in dropped {
            self.entries.remove(&key);
        }
        self.recent_raises.clear();
        if self.entries.is_empty() {
            self.epoch = None;
            self.showing_alert = false;
        }
        true
    }

    /// 立即停止单个图标的提醒（用户点击、图标恢复常态等）。
    pub fn clear(&mut self, key: &str) -> bool {
        let removed = self.entries.remove(key).is_some();
        self.recent_raises.retain(|(_, other, _)| other != key);
        self.reset_confirm(key);
        if self.entries.is_empty() {
            self.epoch = None;
            self.showing_alert = false;
        }
        removed
    }

    /// 停止归属指定进程的全部提醒（用户已切到该应用）。
    /// 只做 `owner_pid` 精确匹配，同名多开实例互不影响。
    pub fn clear_for_pid(&mut self, pid: u32) -> bool {
        let keys: Vec<String> = self
            .entries
            .iter()
            .filter(|(_, entry)| entry.owner_pid == Some(pid))
            .map(|(key, _)| key.clone())
            .collect();
        keys.into_iter().fold(false, |changed, key| self.clear(&key) || changed)
    }

    /// 清空全部提醒（Explorer 重建、退出等）。
    pub fn clear_all(&mut self) -> bool {
        let changed = !self.entries.is_empty() || self.epoch.is_some();
        self.entries.clear();
        self.confirms.clear();
        self.recent_raises.clear();
        self.epoch = None;
        self.showing_alert = false;
        changed
    }

    /// 推进整组相位。到期只结束动画，所有红点常亮后即可停用定时器。
    pub fn advance(&mut self, now: Instant) -> (Option<u32>, bool) {
        let mut flashing = false;
        let mut settled = false;
        for entry in self.entries.values_mut() {
            let Some(until) = entry.flash_until else { continue };
            if now >= until {
                entry.flash_until = None;
                settled = true;
            } else {
                flashing = true;
            }
        }
        self.recent_raises
            .retain(|(at, _, _)| now.saturating_duration_since(*at) <= BURST_WINDOW);
        if !flashing {
            self.epoch = None;
            self.showing_alert = false;
            return (None, settled);
        }
        let elapsed = now.saturating_duration_since(self.epoch.unwrap_or(now)).as_millis();
        let phase = u128::from(PHASE_MS);
        let showing_alert = (elapsed / phase).is_multiple_of(2);
        let changed = settled || showing_alert != self.showing_alert;
        self.showing_alert = showing_alert;
        (Some(PHASE_MS - (elapsed % phase) as u32), changed)
    }

    /// 当前提醒条目数量（供日志与测试使用）。
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// 条目的提醒原因（供日志使用）。
    pub fn reason(&self, key: &str) -> Option<AttentionReason> {
        self.entries.get(key).map(|entry| entry.reason)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(start: Instant, ms: u64) -> Instant {
        start + Duration::from_millis(ms)
    }

    #[test]
    fn a_single_real_icon_update_raises_attention() {
        let start = Instant::now();
        let mut state = AttentionState::default();
        // 上游已过滤无变化事件，单次真实更新即可起闪。
        assert_eq!(state.note_event("a", Some(1), at(start, 0)), Outcome::Raised);
        assert!(state.is_active("a"));
        assert_eq!(state.note_event("a", Some(1), at(start, 400)), Outcome::Refreshed);
    }

    #[test]
    fn silent_icon_updates_leave_a_steady_badge_until_cleared() {
        let start = Instant::now();
        let mut state = AttentionState::default();
        state.note_event("a", Some(1), at(start, 0));
        assert!(state.is_active("a"));
        let (next, changed) = state.advance(at(start, 0));
        assert!(next.is_some());
        assert!(!changed);
        let (next, changed) = state.advance(at(start, IDLE_STOP.as_millis() as u64 + 1));
        assert_eq!(next, None);
        assert!(changed);
        assert!(state.visual("a").is_some_and(|v| v.showing_alert));
        assert_eq!(state.advance(at(start, 600_500)), (None, false));
        assert!(state.clear("a"));
        assert!(state.visual("a").is_none());
    }

    #[test]
    fn shell_flash_timeout_stops_animation_without_acknowledging_the_message() {
        let start = Instant::now();
        let mut state = AttentionState::default();
        state.raise("a", Some(1), AttentionReason::ShellHook, at(start, 0));
        // 系统可能只发一次通知，即使停在暗相位也要在超时后亮起常驻红点。
        let before_expiry = at(start, SAFETY_TIMEOUT.as_millis() as u64 - 10);
        assert!(state.advance(before_expiry).0.is_some());
        let far = at(start, SAFETY_TIMEOUT.as_millis() as u64 + 10);
        assert_eq!(state.advance(far), (None, true));
        assert_eq!(state.advance(at(start, 600_500)), (None, false));
        assert!(state.visual("a").is_some_and(|v| v.showing_alert));
        assert!(state.clear_for_pid(1));
        assert!(!state.has_active());
    }

    #[test]
    fn configured_safety_timeout_overrides_the_default() {
        let start = Instant::now();
        let mut state = AttentionState::default();
        state.set_safety_timeout(Duration::from_secs(20));
        state.raise("a", Some(1), AttentionReason::ShellHook, at(start, 0));
        assert!(state.advance(at(start, 19_000)).0.is_some());
        assert_eq!(state.advance(at(start, 21_000)), (None, true));
        assert!(state.is_active("a"));
        // 常亮时收到同一应用的新消息，需要让主窗口重新启动闪烁定时器。
        assert_eq!(state.raise("a", Some(1), AttentionReason::ShellHook, at(start, 22_000)), Outcome::Raised);
        assert_eq!(state.advance(at(start, 22_500)), (Some(PHASE_MS), true));
        assert!(state.visual("a").is_some_and(|v| !v.showing_alert));
    }

    #[test]
    fn steady_badges_do_not_blink_with_other_icons_or_lose_shell_notifications() {
        let start = Instant::now();
        let mut state = AttentionState::default();
        state.note_event("a", Some(1), start);
        state.note_event("b", Some(2), start);
        // 图标更新和系统提醒先后到达，后续的图标帧不能让系统提醒降级。
        state.raise("b", Some(2), AttentionReason::ShellHook, at(start, 100));
        state.note_event("b", Some(2), at(start, 200));
        assert_eq!(state.reason("b"), Some(AttentionReason::ShellHook));
        assert_eq!(state.advance(at(start, 2_500)), (Some(PHASE_MS), true));
        assert!(state.visual("a").is_some_and(|v| v.showing_alert));
        assert!(state.visual("b").is_some_and(|v| !v.showing_alert));
        assert!(state.clear_for_pid(2));
        assert_eq!(state.advance(at(start, 3_000)).0, None);
        assert!(state.is_active("a"));
        assert!(state.clear_all());
        assert!(!state.has_active());
    }

    #[test]
    fn clicking_or_foreground_clears_immediately() {
        let start = Instant::now();
        let mut state = AttentionState::default();
        state.raise("a", Some(7), AttentionReason::IconUpdate, at(start, 0));
        state.raise("b", Some(8), AttentionReason::IconUpdate, at(start, 10));
        assert!(state.clear("a"));
        assert!(!state.clear("a"));
        assert!(state.is_active("b"));
        assert!(state.clear_for_pid(8));
        assert!(!state.has_active());
    }

    #[test]
    fn unrelated_icons_raising_together_are_discarded_as_a_burst() {
        let start = Instant::now();
        let mut state = AttentionState::default();
        assert_eq!(state.raise("a", Some(1), AttentionReason::IconUpdate, at(start, 0)), Outcome::Raised);
        assert_eq!(state.raise("b", Some(2), AttentionReason::IconUpdate, at(start, 50)), Outcome::Raised);
        assert_eq!(state.raise("c", Some(3), AttentionReason::IconUpdate, at(start, 100)), Outcome::Burst);
        // 整批丢弃：任务栏整体重绘不应让任何图标进入提醒态。
        assert!(!state.has_active());
    }

    #[test]
    fn a_burst_keeps_entries_that_were_already_stable() {
        let start = Instant::now();
        let mut state = AttentionState::default();
        // 早就在闪的提醒必须保留，不能被后续的抓图异常一起删掉。
        assert_eq!(state.raise("old", Some(9), AttentionReason::IconUpdate, at(start, 0)), Outcome::Raised);
        // 远远超出突发窗口之后再出现一批新条目。
        let later = at(start, BURST_WINDOW.as_millis() as u64 + 5000);
        assert_eq!(state.raise("a", Some(1), AttentionReason::IconUpdate, later), Outcome::Raised);
        assert_eq!(state.raise("b", Some(2), AttentionReason::IconUpdate, at(start, BURST_WINDOW.as_millis() as u64 + 5050)), Outcome::Raised);
        assert_eq!(state.raise("c", Some(3), AttentionReason::IconUpdate, at(start, BURST_WINDOW.as_millis() as u64 + 5100)), Outcome::Burst);
        assert!(state.is_active("old"), "早已稳定存在的提醒不应被突发抑制删除");
    }

    #[test]
    fn several_icons_of_one_process_are_not_treated_as_a_burst() {
        let start = Instant::now();
        let mut state = AttentionState::default();
        assert_eq!(state.raise("a", Some(1), AttentionReason::IconUpdate, at(start, 0)), Outcome::Raised);
        assert_eq!(state.raise("b", Some(1), AttentionReason::IconUpdate, at(start, 50)), Outcome::Raised);
        assert_eq!(state.raise("c", Some(1), AttentionReason::IconUpdate, at(start, 100)), Outcome::Raised);
        assert_eq!(state.len(), 3);
    }

    #[test]
    fn unknown_owner_processes_never_trigger_burst_suppression() {
        let start = Instant::now();
        let mut state = AttentionState::default();
        // 归属进程未知的条目不能被当作"跨进程"，否则合法提醒会被整批吞掉。
        assert_eq!(state.raise("a", None, AttentionReason::IconUpdate, at(start, 0)), Outcome::Raised);
        assert_eq!(state.raise("b", None, AttentionReason::IconUpdate, at(start, 50)), Outcome::Raised);
        assert_eq!(state.raise("c", Some(3), AttentionReason::IconUpdate, at(start, 100)), Outcome::Raised);
        assert_eq!(state.len(), 3);
    }

    #[test]
    fn suppression_drops_every_trigger() {
        let start = Instant::now();
        let mut state = AttentionState::default();
        state.suppress_for(Duration::from_secs(2), at(start, 0));
        assert_eq!(state.raise("a", Some(1), AttentionReason::IconUpdate, at(start, 100)), Outcome::Suppressed);
        assert_eq!(state.note_event("a", Some(1), at(start, 200)), Outcome::Suppressed);
        assert!(!state.has_active());
        assert_eq!(state.raise("a", Some(1), AttentionReason::IconUpdate, at(start, 2500)), Outcome::Raised);
    }

    #[test]
    fn shared_phase_flips_every_half_period() {
        let start = Instant::now();
        let mut state = AttentionState::default();
        state.raise("a", Some(1), AttentionReason::IconUpdate, at(start, 0));
        assert!(state.visual("a").is_some_and(|v| v.showing_alert));
        let (next, changed) = state.advance(at(start, 0));
        assert_eq!(next, Some(PHASE_MS));
        assert!(!changed);
        let (next, changed) = state.advance(at(start, 500));
        assert_eq!(next, Some(PHASE_MS));
        assert!(changed);
        assert!(state.visual("a").is_some_and(|v| !v.showing_alert));
        assert!(state.visual("missing").is_none());
    }

    #[test]
    fn a_single_deviating_frame_never_raises_attention() {
        let mut state = AttentionState::default();
        // 第一轮偏差不放行：单帧可能是抓图噪声或遮挡。
        assert!(!state.confirm_alert("a"));
        assert!(!state.is_active("a"));
    }

    #[test]
    fn consecutive_deviating_rounds_allow_attention() {
        let mut state = AttentionState::default();
        assert!(!state.confirm_alert("a"));
        assert!(state.confirm_alert("a"));
        assert_eq!(state.raise("a", Some(1), AttentionReason::IconUpdate, Instant::now()), Outcome::Raised);
        assert!(state.is_active("a"));
    }

    #[test]
    fn observing_the_normal_icon_resets_the_confirmation() {
        let mut state = AttentionState::default();
        assert!(!state.confirm_alert("a"));
        state.reset_confirm("a");
        // 计数清零后需要重新连续确认，间歇性偏差不会起闪。
        assert!(!state.confirm_alert("a"));
        assert!(!state.is_active("a"));
    }

    #[test]
    fn stopping_attention_also_clears_pending_confirmation() {
        let start = Instant::now();
        let mut state = AttentionState::default();
        assert!(!state.confirm_alert("a"));
        state.raise("a", Some(1), AttentionReason::IconUpdate, at(start, 0));
        assert!(state.clear("a"));
        assert!(!state.confirm_alert("a"), "用户已读后不应残留确认计数");
    }

    #[test]
    fn alert_confirm_counts_streaks_without_overflow() {
        let mut confirm = AlertConfirm::new(2);
        assert!(!confirm.note_alert());
        assert!(confirm.note_alert());
        assert!(confirm.note_alert());
        confirm.reset();
        assert_eq!(confirm.streak, 0);
        // 阈值为 0 时退化为单次即放行。
        assert!(AlertConfirm::new(0).note_alert());
    }
}
