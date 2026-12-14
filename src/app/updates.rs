//! 主窗口统一协调自动检测、更新提示和设置页的一键更新。

use std::collections::HashSet;
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::{Duration, Instant};

use super::App;
use crate::config::Config;
use crate::update::{self, prompt::Prompt, CheckResult, UpdateBundle, WorkerEvent};

// 与 WinLaunchpad 一样，启动后等 10 秒首次检测，常驻运行时每 30 分钟复查。
const STARTUP_DELAY: Duration = Duration::from_secs(10);
const CHECK_INTERVAL: Duration = Duration::from_secs(30 * 60);
// 启动时网络可能尚未就绪，检测或展示失败后短暂等待再试，避免每个定时器周期都重试。
const RETRY_INTERVAL: Duration = Duration::from_secs(5 * 60);

/// 只有自动检查的可用结果会触发提醒。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Activity {
    Idle,
    AutomaticCheck,
    ManualCheck,
    Downloading,
}

pub struct UpdateState {
    pub status: String,
    pub failed: bool,
    /// 下载进度，单位为万分比。
    pub progress: Option<usize>,
    pub bundle: Option<Box<UpdateBundle>>,
    activity: Activity,
    worker: Option<Receiver<WorkerEvent>>,
    next_check: Instant,
    prompted_versions: HashSet<String>,
    prompt: Option<Prompt>,
}

impl UpdateState {
    /// 更新结果和下载进度由主窗口持有，打开或关闭设置页时均可继续更新。
    pub fn new(now: Instant) -> Self {
        Self {
            status: "检测可用的正式版本".into(),
            failed: false,
            progress: None,
            bundle: None,
            activity: Activity::Idle,
            worker: None,
            next_check: now + STARTUP_DELAY,
            prompted_versions: HashSet::new(),
            prompt: None,
        }
    }

    pub fn busy(&self) -> bool {
        matches!(self.activity, Activity::ManualCheck | Activity::Downloading)
    }

    fn auto_check_due(&self, enabled: bool, now: Instant) -> bool {
        enabled && self.activity == Activity::Idle && now >= self.next_check
    }

    /// 手动检测失败也不能把下一次自动检查推迟到四小时后。
    fn schedule_after_check(&mut self, now: Instant, result: &CheckResult) {
        self.next_check = now + match result {
            CheckResult::Failed(_) => RETRY_INTERVAL,
            CheckResult::Latest | CheckResult::Available(_) => CHECK_INTERVAL,
        };
    }

    pub fn close_prompt(&mut self) {
        self.prompt = None;
    }

    /// 开关关闭时撤下提醒，更新弹窗跟随当前设置主题。
    pub fn sync_prompt(&mut self, config: &Config) {
        if !config.general.auto_check_update {
            self.close_prompt();
        } else if let Some(prompt) = &mut self.prompt {
            prompt.sync_theme(&config.appearance);
        }
    }
}

impl App {
    /// 低频定时器接收后台结果并启动到期的检查。模态窗口临时占用消息循环时，结果在通道里等待。
    pub(super) fn poll_updates(&mut self) {
        self.handle_update_prompt();
        let mut progress = None;
        let mut result = None;
        if let Some(worker) = &self.update.worker {
            loop {
                match worker.try_recv() {
                    Ok(WorkerEvent::Progress(value)) => progress = Some(value),
                    Ok(WorkerEvent::Finished(value)) => {
                        result = Some(value);
                        break;
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        result = Some(CheckResult::Failed("更新线程异常退出".into()));
                        break;
                    }
                }
            }
        }
        if let Some(result) = result {
            self.update.worker = None;
            self.on_update_result(result);
        } else if let Some(progress) = progress {
            self.update.progress = Some(progress);
            if let Some(prompt) = &mut self.update.prompt {
                prompt.show_status(format!("正在下载 {}%", progress / 100), true, false);
            }
            self.invalidate_update_settings();
        }
        if !self.exiting
            && self
                .update
                .auto_check_due(self.config.general.auto_check_update, Instant::now())
        {
            self.start_update_check(Activity::AutomaticCheck);
        }
    }

    fn start_update_check(&mut self, activity: Activity) {
        self.update.activity = activity;
        match update::spawn_check() {
            Ok(worker) => self.update.worker = Some(worker),
            Err(err) => {
                self.on_update_result(CheckResult::Failed(format!("启动更新检测线程失败：{err}")))
            }
        }
    }

    /// 响应设置页的检测或一键更新。已有自动检查时复用正在进行的请求。
    pub(super) fn request_update(&mut self) {
        if self.update.busy() {
            return;
        }
        self.update.close_prompt();
        if self.update.bundle.is_some() {
            self.start_available_update();
        } else if self.update.activity == Activity::AutomaticCheck {
            self.update.activity = Activity::ManualCheck;
            self.show_update_status("正在检测新版本", false);
        } else {
            self.show_update_status("正在检测新版本", false);
            self.start_update_check(Activity::ManualCheck);
        }
    }

    /// 设置页与后台更新页共用下载和安装入口，用户确认后让在途的自动检查结果失效。
    fn start_available_update(&mut self) {
        self.update.worker = None;
        self.update.activity = Activity::Idle;
        self.update.next_check = Instant::now() + CHECK_INTERVAL;
        self.install_available_update();
    }

    /// 用户确认后开始下载验签，已有验签文件时直接启动安装协调器。
    fn install_available_update(&mut self) {
        let Some(bundle) = self.update.bundle.as_deref() else {
            return;
        };
        if let Some(path) = &bundle.local_path {
            match update::start_installation(path) {
                Ok(()) => self.quit(),
                Err(err) => {
                    crate::log::log(&format!("启动更新失败：{err}"));
                    self.show_install_status("更新启动失败，可稍后重试", false, true);
                }
            }
            return;
        }
        let bundle = bundle.clone();
        self.update.activity = Activity::Downloading;
        self.show_install_status("正在下载并验证签名", true, false);
        match update::spawn_download(bundle) {
            Ok(worker) => self.update.worker = Some(worker),
            Err(err) => {
                self.on_update_result(CheckResult::Failed(format!("启动下载线程失败：{err}")))
            }
        }
    }

    /// 每次仅处理当前弹窗的选择，窗口消息重入被拦截时由定时器补处理。
    pub(super) fn handle_update_prompt(&mut self) {
        let Some(install) = self.update.prompt.as_mut().and_then(Prompt::take_response) else {
            return;
        };
        if !install {
            self.update.close_prompt();
        } else if self.config.general.auto_check_update && !self.update.busy() {
            self.start_available_update();
        }
    }

    fn on_update_result(&mut self, result: CheckResult) {
        let activity = std::mem::replace(&mut self.update.activity, Activity::Idle);
        match activity {
            Activity::AutomaticCheck | Activity::ManualCheck => {
                self.finish_update_check(activity == Activity::AutomaticCheck, result);
            }
            Activity::Downloading => match result {
                CheckResult::Available(bundle) => {
                    self.update.bundle = Some(bundle);
                    self.show_install_status("正在安装更新并重启", true, false);
                    self.install_available_update();
                }
                CheckResult::Failed(err) => {
                    crate::log::log(&format!("下载更新失败：{err}"));
                    self.show_install_status("下载失败，可稍后重试", false, true);
                }
                CheckResult::Latest => {}
            },
            Activity::Idle => {}
        }
    }

    /// 后台检测仅在发现新版本时提醒；关闭开关后忽略仍在途的后台结果。
    fn finish_update_check(&mut self, automatic: bool, result: CheckResult) {
        if automatic && !self.config.general.auto_check_update {
            return;
        }
        self.update.schedule_after_check(Instant::now(), &result);
        match result {
            CheckResult::Available(bundle) => {
                let version = bundle.version.clone();
                if self
                    .update
                    .bundle
                    .as_ref()
                    .is_some_and(|prev| prev.version != version)
                {
                    self.update.close_prompt();
                }
                self.show_update_status(
                    &format!("发现新版本 v{version} · {}", bundle.channel.name()),
                    false,
                );
                if automatic {
                    crate::log::log(&format!("自动检测更新：发现 v{version}"));
                }
                if automatic && !self.update.prompted_versions.contains(&version) {
                    self.update.close_prompt();
                    match Prompt::open(self.hwnd, &self.config.appearance, &bundle) {
                        Ok(prompt) => {
                            self.update.prompt = Some(prompt);
                            self.update.prompted_versions.insert(version);
                        }
                        Err(err) => {
                            // 保留设置页的更新入口，复查版本后再尝试弹窗。
                            self.update.next_check = Instant::now() + RETRY_INTERVAL;
                            crate::log::log(&format!("显示更新提示窗口失败：{err}"));
                        }
                    }
                }
                self.update.bundle = Some(bundle);
            }
            CheckResult::Latest => {
                self.update.bundle = None;
                self.update.close_prompt();
                self.show_update_status("当前已是最新版本", false);
                if automatic {
                    crate::log::log("自动检测更新：当前已是最新版本");
                }
            }
            CheckResult::Failed(err) => {
                crate::log::log(&format!("检查更新失败：{err}"));
                if !automatic {
                    self.show_update_status("检测失败，请检查网络后重试", true);
                }
            }
        }
    }

    /// 更新页和设置页都显示安装状态，下载出错后可从任一入口重试。
    fn show_install_status(&mut self, status: &str, working: bool, failed: bool) {
        self.show_update_status(status, failed);
        if let Some(prompt) = &mut self.update.prompt {
            prompt.show_status(status.into(), working, failed);
        }
    }

    fn show_update_status(&mut self, status: &str, failed: bool) {
        self.update.status = status.into();
        self.update.progress = None;
        self.update.failed = failed;
        self.invalidate_update_settings();
    }

    fn invalidate_update_settings(&self) {
        if let Some(settings) = &self.settings {
            settings.invalidate();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_check_retries_early_and_success_restores_normal_interval() {
        let now = Instant::now();
        let mut state = UpdateState::new(now);
        let retry = now + Duration::from_secs(300);
        state.schedule_after_check(now, &CheckResult::Failed("网络不可用".into()));
        assert!(!state.auto_check_due(true, retry - Duration::from_secs(1)));
        assert!(!state.auto_check_due(false, retry));
        assert!(state.auto_check_due(true, retry));
        state.schedule_after_check(retry, &CheckResult::Latest);
        assert!(!state.auto_check_due(true, retry + RETRY_INTERVAL));
        let regular = retry + Duration::from_secs(30 * 60);
        assert!(!state.auto_check_due(true, regular - Duration::from_secs(1)));
        assert!(state.auto_check_due(true, regular));
    }

    #[test]
    fn automatic_check_waits_for_startup_and_suspends_while_busy_or_disabled() {
        let now = Instant::now();
        let mut state = UpdateState::new(now);
        let first_check = now + STARTUP_DELAY;
        assert!(!state.auto_check_due(true, first_check - Duration::from_secs(1)));
        assert!(!state.auto_check_due(false, first_check));
        assert!(state.auto_check_due(true, first_check));
        for activity in [
            Activity::AutomaticCheck,
            Activity::ManualCheck,
            Activity::Downloading,
        ] {
            state.activity = activity;
            assert!(!state.auto_check_due(true, first_check));
        }
    }
}
