//! 版本化配置模型、校验限域、原子落盘与备份恢复。
//!
//! 所有用户数据保存在 `%LOCALAPPDATA%\WinDock\`，写入统一采用
//! 同目录临时文件 + FlushFileBuffers + ReplaceFileW 原子替换 + `.bak` 可读备份。

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use windows::core::PCWSTR;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Storage::FileSystem::{FlushFileBuffers, MoveFileExW, ReplaceFileW, REPLACE_FILE_FLAGS, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH};

use crate::log;
use crate::win32::{data_dir, wide};

pub const SCHEMA_VERSION: u32 = 1;
/// 默认弹出延迟（ms）：对应设置页「默认」档位。
pub const DEFAULT_SHOW_DELAY_MS: u32 = 80;
/// 默认底部间距（dp）：对应设置页「紧凑」档位。
pub const DEFAULT_BOTTOM_OFFSET_DP: i32 = 6;

fn default_true() -> bool {
    true
}

// ---------- 通用 ----------

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct General {
    pub hide_taskbar_on_start: bool,
    /// 所有屏都由 WinDock 接管时同步设置系统 ABS_AUTOHIDE，释放底部工作区。
    pub taskbar_autohide: bool,
    #[serde(default = "default_true")]
    pub auto_check_update: bool,
    pub toggle_dock_hotkey: String,
    pub toggle_topbar_hotkey: String,
    pub emergency_restore_hotkey: String,
    pub winlaunchpad_path: String,
    pub winlaunchpad_auto_searched: bool,
    pub startup_initialized: bool,
}

impl General {
    pub fn normalized(mut self) -> Self {
        if self.toggle_dock_hotkey.is_empty() {
            self.toggle_dock_hotkey = "Ctrl+Alt+Shift+D".into();
        }
        if self.toggle_topbar_hotkey.is_empty() {
            self.toggle_topbar_hotkey = "Ctrl+Alt+Shift+T".into();
        }
        if self.emergency_restore_hotkey.is_empty() {
            self.emergency_restore_hotkey = "Ctrl+Alt+Shift+F12".into();
        }
        if !crate::hotkey::parse(&self.toggle_dock_hotkey).is_some() {
            self.toggle_dock_hotkey = "Ctrl+Alt+Shift+D".into();
        }
        if !crate::hotkey::parse(&self.toggle_topbar_hotkey).is_some() {
            self.toggle_topbar_hotkey = "Ctrl+Alt+Shift+T".into();
        }
        if !crate::hotkey::parse(&self.emergency_restore_hotkey).is_some() {
            self.emergency_restore_hotkey = "Ctrl+Alt+Shift+F12".into();
        }
        self
    }
}

// ---------- Dock ----------

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct DockCfg {
    pub enabled: bool,
    /// primary | cursor | all
    pub display_mode: String,
    /// smart_maximized | always | auto
    pub hide_mode: String,
    /// 最大化或全屏时禁止本机栏和底边触发窗覆盖的应用，按程序文件名匹配。
    pub remote_apps: Vec<String>,
    /// 旧版配置缺少此标记，首次加载时补齐预设，之后尊重手动取消。
    #[serde(default)]
    pub remote_presets_migrated: bool,
    pub trigger_edge_px: i32,
    pub show_delay_ms: u32,
    pub hide_delay_ms: u32,
    pub bottom_offset_dp: i32,
    pub icon_size_dp: i32,
    pub icon_gap_dp: i32,
    pub magnify_enabled: bool,
    pub magnify_scale: f32,
    /// 波浪影响范围（两侧各影响的图标数）。
    pub magnify_range: f32,
    pub show_running_apps: bool,
    pub show_running_dot: bool,
    pub show_trash: bool,
    pub show_folders: bool,
    #[serde(default = "default_true")]
    pub show_window_preview: bool,
}

impl Default for DockCfg {
    fn default() -> Self {
        Self {
            enabled: true,
            display_mode: "all".into(),
            hide_mode: "smart_maximized".into(),
            remote_apps: crate::remote_apps::default_apps(),
            remote_presets_migrated: true,
            trigger_edge_px: 3,
            show_delay_ms: DEFAULT_SHOW_DELAY_MS,
            hide_delay_ms: 250,
            bottom_offset_dp: DEFAULT_BOTTOM_OFFSET_DP,
            icon_size_dp: 48,
            icon_gap_dp: 8,
            magnify_enabled: true,
            magnify_scale: 1.45,
            magnify_range: 2.5,
            show_running_apps: true,
            show_running_dot: true,
            show_trash: true,
            show_folders: true,
            show_window_preview: true,
        }
    }
}

impl DockCfg {
    pub fn normalized(mut self) -> Self {
        if !matches!(self.display_mode.as_str(), "primary" | "cursor" | "all") {
            self.display_mode = "all".into();
        }
        if !self.remote_presets_migrated {
            crate::remote_apps::enable_presets(&mut self.remote_apps);
            self.remote_presets_migrated = true;
        }
        if !matches!(self.hide_mode.as_str(), "smart_maximized" | "always" | "auto") {
            self.hide_mode = "smart_maximized".into();
        }
        self.trigger_edge_px = self.trigger_edge_px.clamp(1, 12);
        self.show_delay_ms = self.show_delay_ms.min(2000);
        self.hide_delay_ms = self.hide_delay_ms.min(2000);
        self.bottom_offset_dp = self.bottom_offset_dp.clamp(0, 40);
        self.icon_size_dp = self.icon_size_dp.clamp(28, 96);
        self.icon_gap_dp = self.icon_gap_dp.clamp(2, 24);
        if !self.magnify_scale.is_finite() {
            self.magnify_scale = 1.45;
        }
        self.magnify_scale = self.magnify_scale.clamp(1.1, 2.5);
        if !self.magnify_range.is_finite() {
            self.magnify_range = 2.5;
        }
        self.magnify_range = self.magnify_range.clamp(1.0, 5.0);
        self
    }
}

// ---------- 顶部栏 ----------

/// 亮度面板记住最后使用的调节方式；切换方式本身不会写入显示器。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrightnessMode {
    Linked,
    #[default]
    #[serde(other)]
    Separate,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct TopbarCfg {
    pub enabled: bool,
    /// primary | all
    pub display_mode: String,
    pub height_dp: i32,
    pub adaptive_maximized_color: bool,
    pub adaptive_color_exclude: Vec<String>,
    pub color_transition_ms: u32,
    pub show_active_app: bool,
    /// 可选 token：M d E HH mm ss 12h
    pub clock_format: String,
    pub status_items: Vec<String>,
    /// 一次性迁移标记：为旧版配置自动补齐顶部栏亮度按钮，后续遵循用户手动开关。
    #[serde(default)]
    pub brightness_status_migrated: bool,
    pub brightness_mode: BrightnessMode,
    pub pinned_tray_keys: Vec<String>,
    pub fullscreen_yield: bool,
    /// 托盘提醒（闪烁）总开关。
    #[serde(default = "default_true")]
    pub tray_attention: bool,
    /// 托盘提醒的闪烁时限（秒），超时后红点常亮。
    #[serde(default = "default_attention_safety_secs")]
    pub tray_attention_safety_secs: u64,
}

fn default_attention_safety_secs() -> u64 {
    90
}

impl Default for TopbarCfg {
    fn default() -> Self {
        Self {
            enabled: true,
            display_mode: "all".into(),
            height_dp: 30,
            adaptive_maximized_color: true,
            adaptive_color_exclude: Vec::new(),
            // 与原「快」档一致，缩短取色融合和去色时的默认过渡时间。
            color_transition_ms: 100,
            show_active_app: true,
            clock_format: "M月d日 E HH:mm".into(),
            status_items: vec!["ime".into(), "network".into(), "volume".into(), "brightness".into(), "battery".into()],
            brightness_status_migrated: false,
            brightness_mode: BrightnessMode::default(),
            pinned_tray_keys: Vec::new(),
            fullscreen_yield: true,
            tray_attention: true,
            tray_attention_safety_secs: default_attention_safety_secs(),
        }
    }
}

impl TopbarCfg {
    pub fn normalized(mut self) -> Self {
        if !matches!(self.display_mode.as_str(), "primary" | "all") {
            self.display_mode = "all".into();
        }
        // 排除项没有用户指定的顺序，加载时按中英文混排。
        self.adaptive_color_exclude.sort_by(|a, b| crate::pinyin::cmp_mixed_names(a, b));
        self.height_dp = self.height_dp.clamp(24, 38);
        self.color_transition_ms = self.color_transition_ms.clamp(0, 1000);
        if self.clock_format.is_empty() {
            self.clock_format = "M月d日 E HH:mm".into();
        }
        self.status_items.retain(|s| matches!(s.as_str(), "ime" | "network" | "volume" | "brightness" | "battery"));
        self.tray_attention_safety_secs = self.tray_attention_safety_secs.clamp(10, 600);
        // 旧版配置未包含顶部栏亮度按钮时自动补齐到音量与电量之间
        if !self.brightness_status_migrated {
            self.brightness_status_migrated = true;
            if !self.has_status("brightness") {
                let insert_at = self
                    .status_items
                    .iter()
                    .position(|s| s == "battery")
                    .unwrap_or(self.status_items.len());
                self.status_items.insert(insert_at, "brightness".into());
            }
        }
        self
    }

    pub fn has_status(&self, name: &str) -> bool {
        self.status_items.iter().any(|s| s == name)
    }
}

// ---------- 外观 ----------

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Appearance {
    /// system | light | dark
    pub theme: String,
    /// liquid_glass | classic
    pub dock_material: String,
    pub opacity: f32,
    pub dock_corner_radius_dp: i32,
    /// macos | none
    pub icon_roundness: String,
    /// system | #RRGGBB
    pub accent_color: String,
    pub reduce_motion: bool,
}

impl Default for Appearance {
    fn default() -> Self {
        Self {
            theme: "system".into(),
            // 默认启用光学液态玻璃材质，保留清晰折射与通透高光边
            dock_material: "liquid_glass".into(),
            opacity: 0.78,
            dock_corner_radius_dp: 15,
            icon_roundness: "macos".into(),
            accent_color: "system".into(),
            reduce_motion: false,
        }
    }
}

impl Appearance {
    pub fn normalized(mut self) -> Self {
        if !matches!(self.theme.as_str(), "system" | "light" | "dark") {
            self.theme = "system".into();
        }
        if !matches!(self.dock_material.as_str(), "liquid_glass" | "classic") {
            self.dock_material = "liquid_glass".into();
        }
        if !self.opacity.is_finite() {
            self.opacity = 0.78;
        }
        self.opacity = self.opacity.clamp(0.2, 1.0);
        self.dock_corner_radius_dp = self.dock_corner_radius_dp.clamp(4, 40);
        if !matches!(self.icon_roundness.as_str(), "macos" | "none") {
            self.icon_roundness = "macos".into();
        }
        if self.accent_color != "system" && !parse_hex_color(&self.accent_color).is_some() {
            self.accent_color = "system".into();
        }
        self
    }

    /// 当前是否使用深色界面主题（设置窗口/状态浮层/菜单）。
    pub fn is_dark(&self) -> bool {
        match self.theme.as_str() {
            "light" => false,
            "dark" => true,
            _ => crate::win32::system_uses_dark_theme(),
        }
    }

    /// 桌面常驻元素（顶部栏桌面态与 Dock 胶囊）是否使用深色基调：
    /// 跟随系统模式下自动感应当前壁纸明暗，深色壁纸不再亮出刺眼纯白栏。
    #[allow(dead_code)]
    pub fn desktop_is_dark(&self) -> bool {
        match self.theme.as_str() {
            "light" => false,
            "dark" => true,
            _ => crate::topbar::color_sync::desktop_wallpaper_palette(false).is_dark(),
        }
    }

    /// Dock 默认回退基调（无背后应用窗时）：
    /// 次选严格遵循 Windows 系统主题；仅当系统主题无法读取时才降级采用壁纸明暗。
    pub fn dock_fallback_dark(&self) -> bool {
        Self::resolve_dock_fallback_dark(&self.theme, crate::win32::system_theme_dark(), || {
            crate::topbar::color_sync::desktop_wallpaper_palette(false).is_dark()
        })
    }

    /// Dock 回退明暗纯函数：显式主题优先；"system" 下先采用系统主题，系统主题缺失再降级壁纸。
    fn resolve_dock_fallback_dark(
        theme: &str,
        os_theme_dark: Option<bool>,
        wallpaper_dark: impl FnOnce() -> bool,
    ) -> bool {
        match theme {
            "light" => false,
            "dark" => true,
            _ => os_theme_dark.unwrap_or_else(wallpaper_dark),
        }
    }

    /// Dock 胶囊底色（深色基调：曜石深灰；浅色基调：柔和磨砂银灰）。
    pub fn dock_tint(&self) -> (f32, f32, f32, f32) {
        let a = self.opacity;
        if self.dock_fallback_dark() {
            (0.09, 0.10, 0.12, a)
        } else {
            (0.86, 0.88, 0.91, a)
        }
    }

    /// 顶部栏在桌面/非最大化态下的统一纯净底色（100% 均匀无左右色差，跟随系统时柔和贴合壁纸明暗不刺眼）。
    pub fn topbar_base_rgb(&self) -> crate::topbar::color_sync::Rgb {
        match self.theme.as_str() {
            "dark" => {
                let pal = crate::topbar::color_sync::desktop_wallpaper_palette(false);
                if pal.is_dark() {
                    pal.topbar_rgb
                } else {
                    crate::topbar::color_sync::Rgb::new(0x28, 0x2B, 0x34)
                }
            }
            // 显式浅色模式也采用克制的柔和银灰，避免纯白强光刺眼
            "light" => crate::topbar::color_sync::Rgb::new(0xE0, 0xE3, 0xEA),
            _ => crate::topbar::color_sync::desktop_wallpaper_palette(false).topbar_rgb,
        }
    }
}

pub fn parse_hex_color(s: &str) -> Option<(u8, u8, u8)> {
    let s = s.trim().trim_start_matches('#');
    if s.len() != 6 || !s.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let r = u8::from_str_radix(&s[0..2], 16).ok()?;
    let g = u8::from_str_radix(&s[2..4], 16).ok()?;
    let b = u8::from_str_radix(&s[4..6], 16).ok()?;
    Some((r, g, b))
}

// ---------- 主配置 ----------

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub schema_version: u32,
    pub general: General,
    pub dock: DockCfg,
    pub topbar: TopbarCfg,
    pub appearance: Appearance,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            general: General {
                hide_taskbar_on_start: true,
                taskbar_autohide: true,
                auto_check_update: true,
                toggle_dock_hotkey: "Ctrl+Alt+Shift+D".into(),
                toggle_topbar_hotkey: "Ctrl+Alt+Shift+T".into(),
                emergency_restore_hotkey: "Ctrl+Alt+Shift+F12".into(),
                winlaunchpad_path: String::new(),
                winlaunchpad_auto_searched: false,
                startup_initialized: false,
            },
            dock: DockCfg::default(),
            topbar: TopbarCfg::default(),
            appearance: Appearance::default(),
        }
    }
}

impl Config {
    fn normalized(mut self) -> Self {
        self.schema_version = SCHEMA_VERSION;
        self.general = self.general.normalized();
        self.dock = self.dock.normalized();
        self.topbar = self.topbar.normalized();
        self.appearance = self.appearance.normalized();
        self
    }
}

// ---------- Dock 固定项 ----------

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DockItem {
    pub id: String,
    /// app | uwp | folder | file | winlaunchpad
    pub kind: String,
    pub target: String,
    #[serde(default)]
    pub args: String,
    #[serde(default)]
    pub aumid: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub custom_icon: String,
    #[serde(default)]
    pub order: u32,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct DockItems {
    #[serde(default)]
    pub items: Vec<DockItem>,
}

impl DockItems {
    pub fn sorted(&self) -> Vec<&DockItem> {
        let mut v: Vec<&DockItem> = self.items.iter().collect();
        v.sort_by_key(|i| i.order);
        v
    }
}

// ---------- 原子写入 ----------

/// 原子写入：临时文件 → FlushFileBuffers → 备份 .bak → ReplaceFileW / MoveFileExW。
pub fn write_atomic(path: &Path, bytes: &[u8], keep_bak: bool) -> bool {
    let tmp = path.with_extension("tmp");
    if let Err(e) = std::fs::write(&tmp, bytes) {
        log::log(&format!("写入失败 {}: {e}", tmp.display()));
        return false;
    }
    // 刷盘
    if let Ok(f) = std::fs::File::open(&tmp) {
        use std::os::windows::io::AsRawHandle;
        unsafe {
            let _ = FlushFileBuffers(HANDLE(f.as_raw_handle()));
        }
    }
    if keep_bak && path.exists() {
        let bak = bak_of(path);
        let _ = std::fs::copy(path, &bak);
    }
    unsafe {
        let wpath = wide(path);
        let wtmp = wide(&tmp);
        if path.exists() {
            let ok = ReplaceFileW(
                PCWSTR(wpath.as_ptr()),
                PCWSTR(wtmp.as_ptr()),
                PCWSTR::null(),
                REPLACE_FILE_FLAGS(0),
                None,
                None,
            )
            .is_ok();
            if ok {
                return true;
            }
        }
        if MoveFileExW(
            PCWSTR(wtmp.as_ptr()),
            PCWSTR(wpath.as_ptr()),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
        .is_ok()
        {
            return true;
        }
    }
    let _ = std::fs::remove_file(&tmp);
    log::log(&format!("替换失败 {}", path.display()));
    false
}

fn bak_of(p: &Path) -> PathBuf {
    let mut name = p.file_name().unwrap().to_os_string();
    name.push(".bak");
    p.with_file_name(name)
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path, what: &str) -> Option<T> {
    let text = std::fs::read_to_string(path).ok()?;
    match serde_json::from_str::<T>(&text) {
        Ok(v) => Some(v),
        Err(e) => {
            log::log(&format!("{what} 解析失败 {}: {e}", path.display()));
            None
        }
    }
}

/// 写入 JSON（原子 + 可选备份）。
pub fn write_json<T: serde::Serialize>(path: &Path, value: &T, keep_bak: bool) -> bool {
    match serde_json::to_string_pretty(value) {
        Ok(t) => write_atomic(path, t.as_bytes(), keep_bak),
        Err(e) => {
            log::log(&format!("序列化失败 {}: {e}", path.display()));
            false
        }
    }
}

// ---------- 存储目录 ----------

pub struct Store {
    pub dir: PathBuf,
}

impl Store {
    pub fn new(dir: PathBuf) -> Self {
        let _ = std::fs::create_dir_all(&dir);
        Self { dir }
    }

    pub fn open() -> Self {
        Self::new(data_dir())
    }

    pub fn config_path(&self) -> PathBuf {
        self.dir.join("config.json")
    }

    pub fn dock_items_path(&self) -> PathBuf {
        self.dir.join("dock_items.json")
    }

    pub fn recovery_path(&self) -> PathBuf {
        self.dir.join("taskbar_recovery.json")
    }

    pub fn tray_promotion_recovery_path(&self) -> PathBuf {
        self.dir.join("tray_promoted_recovery.json")
    }

    pub fn icons_dir(&self) -> PathBuf {
        self.dir.join("icons")
    }

    /// 读取配置；主文件损坏时回退 .bak，再回退默认值，并限域归一化。
    pub fn load_config(&self) -> Config {
        let p = self.config_path();
        read_json::<Config>(&p, "配置")
            .or_else(|| read_json::<Config>(&bak_of(&p), "配置备份"))
            .unwrap_or_default()
            .normalized()
    }

    pub fn save_config(&self, c: &Config) -> bool {
        write_json(&self.config_path(), c, true)
    }

    /// 首屏可直接使用已保存的标签，后台名称索引完成后再执行迁移。
    pub fn read_dock_items(&self) -> DockItems {
        let p = self.dock_items_path();
        read_json::<DockItems>(&p, "Dock 固定项")
            .or_else(|| read_json::<DockItems>(&bak_of(&p), "Dock 固定项备份"))
            .unwrap_or_default()
    }

    pub fn load_dock_items(&self) -> DockItems {
        let mut items = self.read_dock_items();
        self.migrate_dock_labels(&mut items);
        items
    }

    /// 使用完整的应用名称索引修正旧标签，仅在有变更时保存。
    pub fn migrate_dock_labels(&self, items: &mut DockItems) {
        // 迁移旧版本保存的默认名称以及全小写/裸文件名固定项标签，同时保留用户自定义的标签。
        let mut migrated = false;
        for it in &mut items.items {
            if crate::dock::items::migrate_dock_item_label(it) {
                migrated = true;
            }
        }
        if migrated && self.dock_items_path().exists() {
            let _ = self.save_dock_items(items);
        }
    }

    pub fn save_dock_items(&self, items: &DockItems) -> bool {
        write_json(&self.dock_items_path(), items, true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_fill_missing_fields_and_clamp() {
        let c = serde_json::from_str::<Config>(
            r#"{"dock":{"icon_size_dp":500,"display_mode":"weird"},"topbar":{"height_dp":99}}"#,
        )
        .unwrap()
        .normalized();
        assert_eq!(c.dock.icon_size_dp, 96);
        assert_eq!(c.dock.display_mode, "all");
        assert_eq!(c.topbar.display_mode, "all");
        assert_eq!(c.topbar.brightness_mode, BrightnessMode::Separate);
        assert_eq!(c.topbar.height_dp, 38);
        assert_eq!(c.topbar.color_transition_ms, 100);
        assert!(c.general.hide_taskbar_on_start);
        assert!(c.dock.show_window_preview);
        assert!(c.topbar.has_status("brightness"));
        assert!(!c.general.startup_initialized);
        assert_eq!(c.appearance.dock_material, "liquid_glass");
        assert_eq!(c.dock.show_delay_ms, DEFAULT_SHOW_DELAY_MS);
        assert_eq!(c.dock.bottom_offset_dp, DEFAULT_BOTTOM_OFFSET_DP);
        assert_eq!(c.schema_version, SCHEMA_VERSION);

        let invalid_mat = serde_json::from_str::<Config>(
            r#"{"appearance":{"dock_material":"unknown"}}"#,
        )
        .unwrap()
        .normalized();
        assert_eq!(invalid_mat.appearance.dock_material, "liquid_glass");
        let classic = serde_json::from_str::<Config>(
            r#"{"appearance":{"dock_material":"classic"}}"#,
        )
        .unwrap()
        .normalized();
        assert_eq!(classic.appearance.dock_material, "classic");
    }

    #[test]
    fn existing_primary_display_selection_survives_the_new_default() {
        let c = serde_json::from_str::<Config>(
            r#"{"dock":{"display_mode":"primary"},"topbar":{"display_mode":"primary"}}"#,
        ).unwrap().normalized();
        assert_eq!(c.dock.display_mode, "primary");
        assert_eq!(c.topbar.display_mode, "primary");
    }

    #[test]
    fn brightness_mode_survives_saving_and_reopening_the_config() {
        let mut config = Config::default();
        config.topbar.brightness_mode = BrightnessMode::Linked;
        let saved = serde_json::to_vec(&config).unwrap();
        let reopened = serde_json::from_slice::<Config>(&saved).unwrap().normalized();
        assert_eq!(reopened.topbar.brightness_mode, BrightnessMode::Linked);
    }

    #[test]
    fn legacy_config_migrates_brightness_between_volume_and_battery() {
        let old = serde_json::from_str::<Config>(
            r#"{"topbar":{"status_items":["ime","network","volume","battery"]}}"#,
        )
        .unwrap()
        .normalized();
        assert_eq!(
            old.topbar.status_items,
            vec!["ime", "network", "volume", "brightness", "battery"]
        );
        assert!(old.topbar.brightness_status_migrated);

        // 用户主动关闭后不再被强制恢复
        let disabled = serde_json::from_str::<Config>(
            r#"{"topbar":{"status_items":["ime","network","volume","battery"],"brightness_status_migrated":true}}"#,
        )
        .unwrap()
        .normalized();
        assert!(!disabled.topbar.has_status("brightness"));
    }

    #[test]
    fn atomic_write_keeps_backup() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.json");
        assert!(write_atomic(&p, b"{\"a\":1}", true));
        assert!(write_atomic(&p, b"{\"a\":2}", true));
        assert_eq!(std::fs::read(&p).unwrap(), b"{\"a\":2}");
        assert_eq!(std::fs::read(bak_of(&p)).unwrap(), b"{\"a\":1}");
        assert!(!p.with_extension("tmp").exists());
    }

    #[test]
    fn upgrade_enables_all_remote_presets_only_once() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().to_path_buf());
        std::fs::write(store.config_path(), r#"{"dock":{"remote_apps":["ToDesk.EXE","custom.exe"]}}"#).unwrap();
        let mut cfg = store.load_config();
        let apps = &mut cfg.dock.remote_apps;
        let presets = crate::remote_apps::default_apps();
        assert_eq!(apps.len(), presets.len() + 1);
        assert!(apps.iter().any(|n| n == "custom.exe"));
        for exe in presets {
            assert!(apps.iter().any(|n| n.eq_ignore_ascii_case(&exe)), "{exe}");
        }

        // 手动取消后再保存、重启，不能把它重新勾上。
        crate::remote_apps::toggle(apps, "rustdesk.exe");
        assert!(store.save_config(&cfg));
        let loaded = store.load_config();
        assert!(!loaded.dock.remote_apps.iter().any(|n| n == "rustdesk.exe"));
        assert!(loaded.dock.remote_apps.iter().any(|n| n == "uuremote.exe"));
        assert!(loaded.dock.remote_apps.iter().any(|n| n == "sunloginremote.exe"));
    }

    #[test]
    fn load_dock_items_migrates_only_legacy_explorer_labels() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().to_path_buf());
        let items: DockItems = serde_json::from_str(r#"{"items":[
            {"id":"old","kind":"app","target":"C:/Windows/EXPLORER.EXE","label":"应用管理器"},
            {"id":"older","kind":"app","target":"explorer.exe","label":"访达"},
            {"id":"custom","kind":"app","target":"explorer.exe","label":"我的文件"},
            {"id":"other","kind":"app","target":"myexplorer.exe","label":"应用管理器"}
        ]}"#).unwrap();
        assert!(store.save_dock_items(&items));
        let migrated = store.load_dock_items();
        let labels: Vec<_> = migrated.items.iter().map(|item| item.label.as_str()).collect();
        assert_eq!(labels, ["文件管理器", "文件管理器", "我的文件", "应用管理器"]);
        let saved: DockItems = read_json(&store.dock_items_path(), "Dock 固定项").unwrap();
        assert_eq!(saved.items[0].label, "文件管理器");
    }

    #[test]
    fn deferred_dock_labels_preserve_edits_during_startup() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().to_path_buf());
        let items: DockItems = serde_json::from_str(r#"{"items":[
            {"id":"1","kind":"app","target":"explorer.exe","label":"访达"},
            {"id":"2","kind":"app","target":"notepad.exe","label":"notepad"}
        ]}"#).unwrap();
        assert!(store.save_dock_items(&items));
        let mut current = store.read_dock_items();
        assert_eq!(current.items[0].label, "访达");
        // 模拟名称索引完成前用户已经改名并调整排序。
        current.items[1].label = "手记".into();
        current.items.swap(0, 1);
        store.migrate_dock_labels(&mut current);
        let saved = store.read_dock_items();
        assert_eq!(saved.items[0].label, "手记");
        assert_eq!(saved.items[1].label, "文件管理器");
    }

    #[test]
    fn load_dock_items_upgrades_lowercase_and_stem_labels() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().to_path_buf());
        let items: DockItems = serde_json::from_str(r#"{"items":[
            {"id":"1","kind":"app","target":"c:/fake/weixin.exe","label":"weixin"},
            {"id":"2","kind":"app","target":"c:/windows/system32/notepad.exe","label":"notepad"},
            {"id":"3","kind":"app","target":"c:/fake/cc-switch.exe","label":"cc-switch"},
            {"id":"4","kind":"app","target":"c:/fake/custom.exe","label":"我的专属工具"}
        ]}"#).unwrap();
        assert!(store.save_dock_items(&items));
        let migrated = store.load_dock_items();
        let labels: Vec<_> = migrated.items.iter().map(|item| item.label.as_str()).collect();
        assert_eq!(labels, ["微信", "记事本", "Cc-Switch", "我的专属工具"]);
    }

    #[test]
    fn dock_fallback_prefers_os_theme_over_wallpaper() {
        assert!(!Appearance::resolve_dock_fallback_dark("light", Some(true), || true));
        assert!(Appearance::resolve_dock_fallback_dark("dark", Some(false), || false));
        // 跟随系统时，只要读到 Windows 系统浅色主题，即使壁纸是深色也不变黑
        assert!(!Appearance::resolve_dock_fallback_dark("system", Some(false), || true));
        assert!(Appearance::resolve_dock_fallback_dark("system", Some(true), || false));
        // 仅当系统主题不可读时才降级跟随壁纸明暗
        assert!(Appearance::resolve_dock_fallback_dark("system", None, || true));
        assert!(!Appearance::resolve_dock_fallback_dark("system", None, || false));
    }
}
