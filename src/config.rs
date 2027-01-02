use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

static SAVE_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TaskbarStyleMode {
    Default = 0,
    #[default]
    Transparent = 1,
    Blur = 2,
    Acrylic = 3,
    TransparentGradient = 4,
    Opaque = 5,
    LiquidGlass = 6,
}

impl TaskbarStyleMode {
    pub fn from_legacy_int(v: i32) -> Self {
        match v {
            1 => Self::Transparent,
            2 => Self::Blur,
            3 => Self::Acrylic,
            4 => Self::TransparentGradient,
            5 => Self::Opaque,
            6 => Self::LiquidGlass,
            _ => Self::Default,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum UiTheme {
    #[default]
    Dark,
    Light,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RgbaColor {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl RgbaColor {
    /// ABGR packed format expected by AccentPolicy.GradientColor (alpha 0..255).
    #[inline]
    pub fn to_abgr(self) -> u32 {
        (u32::from(self.a) << 24)
            | (u32::from(self.b) << 16)
            | (u32::from(self.g) << 8)
            | u32::from(self.r)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub paused: bool,
    pub dont_center: bool,
    pub center_primary_only: bool,
    pub center_secondary_only: bool,
    pub center_in_between: bool,
    pub primary_offset: i32,
    pub secondary_offset: i32,
    pub revert_beyond_tray: bool,
    pub fix_toolbars_on_tray_change: bool,

    pub animation_style: String,
    pub animation_speed_ms: u32,
    pub on_battery_animation_style: String,
    pub custom_curve: Vec<[f64; 2]>,
    pub refresh_rate_ms: u32,
    pub on_battery_refresh_ms: u32,

    pub taskbar_style: TaskbarStyleMode,
    pub style_color: RgbaColor,
    pub default_style_on_maximized: bool,
    pub maximized_style: TaskbarStyleMode,
    pub primary_opacity: u8,
    pub secondary_opacity: u8,
    pub taskbar_rounding: i32,
    pub taskbar_segments: bool,
    pub glass_refraction: u8,
    pub glass_dispersion: u8,
    pub glass_blur: u8,
    pub glass_specular: u8,
    pub glass_fps: u32,

    pub hide_primary_start: bool,
    pub hide_secondary_start: bool,
    pub hide_primary_tray: bool,
    pub hide_secondary_tray: bool,
    pub mirror_tray_to_secondary: bool,

    pub pause_on_fullscreen: bool,
    pub skip_resolutions: Vec<i32>,
    pub show_tray_icon: bool,
    pub startup_delay_sec: u32,
    pub ui_theme: UiTheme,
    pub ui_lang: String,
    pub night_light_enabled: bool,
    pub night_light_warmth: u32,
    pub night_light_brightness: u32,

    pub flyout_volume: bool,
    pub flyout_mixer: bool,
    pub flyout_displays: bool,
    pub displays_link_all: bool,
    pub displays_wheel_step: u8,
    pub mic_control_enabled: bool,
    pub mic_mute_all: bool,
    pub mic_hotkey: String,
    pub bt_battery_enabled: bool,
    pub media_controls_enabled: bool,
    pub sleep_timer_enabled: bool,
    pub sleep_timer_pause_media: bool,
    pub sleep_timer_restore_volume: bool,
    pub sleep_timer_fade_secs: u32,
    pub wheel_volume_mode: String,
    pub wheel_volume_step: u8,
    pub middle_click_mute_volume: bool,
    pub middle_click_close_preview: bool,
    pub flyout_clock: bool,
    pub flyout_network: bool,
    pub flyout_tray_overflow: bool,
    pub flyout_language: bool,
    pub flyout_start: bool,
    pub flyout_previews: bool,
    pub flyout_rounding: i32,
    pub flyout_preview_delay_ms: u32,
    pub start_apps_view: String,
    pub start_apps_sort: String,

    pub mini_monitor_mode: String,
    pub mini_monitor_show_net: bool,
    pub mini_monitor_show_cpu: bool,
    pub mini_monitor_show_ram: bool,

    pub smart_autohide_mode: String,
    pub minimize_to_tray_mode: String,
    pub window_actions_enabled: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            paused: false,
            dont_center: false,
            center_primary_only: false,
            center_secondary_only: false,
            center_in_between: false,
            primary_offset: 0,
            secondary_offset: 0,
            revert_beyond_tray: true,
            fix_toolbars_on_tray_change: true,

            animation_style: "cubiceaseinout".to_string(),
            animation_speed_ms: 300,
            on_battery_animation_style: "cubiceaseinout".to_string(),
            custom_curve: vec![[0.25, 0.1], [0.75, 0.9]],
            refresh_rate_ms: 250,
            on_battery_refresh_ms: 400,

            taskbar_style: TaskbarStyleMode::Transparent,
            style_color: RgbaColor::default(),
            default_style_on_maximized: false,
            maximized_style: TaskbarStyleMode::Default,
            primary_opacity: 100,
            secondary_opacity: 100,
            taskbar_rounding: 0,
            taskbar_segments: false,
            glass_refraction: 24,
            glass_dispersion: 6,
            glass_blur: 2,
            glass_specular: 75,
            glass_fps: 0,

            hide_primary_start: false,
            hide_secondary_start: false,
            hide_primary_tray: false,
            hide_secondary_tray: false,
            mirror_tray_to_secondary: false,

            pause_on_fullscreen: false,
            skip_resolutions: Vec::new(),
            show_tray_icon: true,
            startup_delay_sec: 3,
            ui_theme: UiTheme::Dark,
            ui_lang: default_ui_lang(),
            night_light_enabled: false,
            night_light_warmth: 45,
            night_light_brightness: 100,

            flyout_volume: true,
            flyout_mixer: true,
            flyout_displays: true,
            displays_link_all: false,
            displays_wheel_step: 5,
            mic_control_enabled: true,
            mic_mute_all: false,
            mic_hotkey: String::new(),
            bt_battery_enabled: true,
            media_controls_enabled: true,
            sleep_timer_enabled: true,
            sleep_timer_pause_media: true,
            sleep_timer_restore_volume: true,
            sleep_timer_fade_secs: 120,
            wheel_volume_mode: "volume_icon".to_string(),
            wheel_volume_step: 2,
            middle_click_mute_volume: true,
            middle_click_close_preview: true,
            flyout_clock: true,
            flyout_network: true,
            flyout_tray_overflow: true,
            flyout_language: true,
            flyout_start: true,
            flyout_previews: true,
            flyout_rounding: 18,
            flyout_preview_delay_ms: 140,
            start_apps_view: "all".to_string(),
            start_apps_sort: "az".to_string(),

            mini_monitor_mode: "off".to_string(),
            mini_monitor_show_net: true,
            mini_monitor_show_cpu: true,
            mini_monitor_show_ram: true,

            smart_autohide_mode: "off".to_string(),
            minimize_to_tray_mode: "hide".to_string(),
            window_actions_enabled: true,
        }
    }
}

fn default_ui_lang() -> String {
    // SAFETY: GetUserDefaultUILanguage is a pure query returning the Win32 LANGID.
    let lang_id = unsafe { windows::Win32::Globalization::GetUserDefaultUILanguage() };
    if (lang_id & 0x3FF) == 0x19 {
        "ru".to_string()
    } else {
        "en".to_string()
    }
}

impl Config {
    pub fn sanitize(&mut self) {
        self.animation_speed_ms = self.animation_speed_ms.clamp(1, 3000);
        self.refresh_rate_ms = self.refresh_rate_ms.clamp(50, 2000);
        self.on_battery_refresh_ms = self.on_battery_refresh_ms.clamp(50, 4000);
        self.primary_offset = self.primary_offset.clamp(-1500, 1500);
        self.secondary_offset = self.secondary_offset.clamp(-1500, 1500);
        self.primary_opacity = self.primary_opacity.clamp(10, 100);
        self.secondary_opacity = self.secondary_opacity.clamp(10, 100);
        self.taskbar_rounding = self.taskbar_rounding.clamp(0, 48);
        self.glass_refraction = self.glass_refraction.clamp(0, 40);
        self.glass_dispersion = self.glass_dispersion.clamp(0, 15);
        self.glass_blur = self.glass_blur.clamp(0, 12);
        self.glass_specular = self.glass_specular.clamp(0, 100);
        self.glass_fps = match self.glass_fps {
            0 | 1 => self.glass_fps,
            v => v.clamp(5, 360),
        };
        let mut pts: Vec<[f64; 2]> = self
            .custom_curve
            .iter()
            .filter(|p| p[0].is_finite() && p[1].is_finite())
            .map(|p| [p[0].clamp(0.02, 0.98), p[1].clamp(-0.35, 1.35)])
            .collect();
        pts.sort_by(|a, b| a[0].total_cmp(&b[0]));
        let mut deduped: Vec<[f64; 2]> = Vec::with_capacity(pts.len().min(12));
        for p in pts {
            if deduped.len() >= 12 {
                break;
            }
            if deduped.last().is_none_or(|prev| (p[0] - prev[0]) >= 0.02) {
                deduped.push(p);
            }
        }
        self.custom_curve = deduped;
        self.startup_delay_sec = self.startup_delay_sec.clamp(0, 60);
        self.night_light_warmth = self.night_light_warmth.clamp(0, 100);
        self.night_light_brightness = self.night_light_brightness.clamp(40, 100);
        self.flyout_rounding = self.flyout_rounding.clamp(0, 32);
        self.flyout_preview_delay_ms = self.flyout_preview_delay_ms.clamp(0, 1000);
        self.wheel_volume_step = self.wheel_volume_step.clamp(1, 10);
        self.displays_wheel_step = self.displays_wheel_step.clamp(1, 25);
        if !matches!(
            self.wheel_volume_mode.as_str(),
            "volume_icon" | "taskbar_empty" | "off"
        ) {
            self.wheel_volume_mode = "volume_icon".to_string();
        }
        self.mic_hotkey = crate::flyouts::mic::normalize_hotkey_or_empty(&self.mic_hotkey)
            .unwrap_or_default();
        if !matches!(
            self.start_apps_view.as_str(),
            "all" | "frequent" | "recent" | "folders" | "shortcuts" | "system"
        ) {
            self.start_apps_view = "all".to_string();
        }
        if !matches!(self.start_apps_sort.as_str(), "az" | "za" | "freq") {
            self.start_apps_sort = "az".to_string();
        }
        if !matches!(
            self.mini_monitor_mode.as_str(),
            "off" | "primary" | "secondary" | "all"
        ) {
            self.mini_monitor_mode = "off".to_string();
        }
        if !matches!(
            self.smart_autohide_mode.as_str(),
            "off" | "smart" | "maximized"
        ) {
            self.smart_autohide_mode = "off".to_string();
        }
        if !matches!(
            self.minimize_to_tray_mode.as_str(),
            "off" | "hide" | "keep_alt_tab"
        ) {
            self.minimize_to_tray_mode = "hide".to_string();
        }
        if self.mini_monitor_mode != "off"
            && !self.mini_monitor_show_net
            && !self.mini_monitor_show_cpu
            && !self.mini_monitor_show_ram
        {
            self.mini_monitor_show_net = true;
        }
        if self.ui_lang != "ru" && self.ui_lang != "en" {
            self.ui_lang = default_ui_lang();
        }
        self.skip_resolutions.retain(|&w| w > 0);
        self.skip_resolutions.sort_unstable();
        self.skip_resolutions.dedup();
        if self.center_primary_only && self.center_secondary_only {
            self.center_secondary_only = false;
        }
    }

    pub fn config_path() -> PathBuf {
        if let Ok(exe) = std::env::current_exe()
            && let Some(dir) = exe.parent()
        {
            return dir.join("config.toml");
        }
        PathBuf::from("config.toml")
    }

    pub fn load_or_default(path: &Path) -> Self {
        let Ok(raw) = fs::read_to_string(path) else {
            return Self::default();
        };
        match toml::from_str::<Self>(&raw) {
            Ok(mut cfg) => {
                cfg.sanitize();
                cfg
            }
            Err(_) => {
                // Preserve corrupted config instead of silently clobbering user settings.
                let ts = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                let backup = path.with_file_name(format!("config.bad-{ts}.toml"));
                let _ = fs::rename(path, backup);
                Self::default()
            }
        }
    }

    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        let mut copy = self.clone();
        copy.sanitize();
        let data = toml::to_string_pretty(&copy)?;
        let seq = SAVE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let tmp = path.with_file_name(format!("config.toml.{pid}.{seq}.tmp"));

        {
            let mut file = File::create(&tmp)?;
            file.write_all(data.as_bytes())?;
            file.sync_all()?;
        }

        let mut last_err = None;
        for attempt in 0..5 {
            match fs::rename(&tmp, path) {
                Ok(()) => return Ok(()),
                Err(e) => {
                    last_err = Some(e);
                    if attempt < 4 {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                }
            }
        }
        let _ = fs::remove_file(&tmp);
        Err(last_err
            .map(anyhow::Error::from)
            .unwrap_or_else(|| anyhow::anyhow!("failed to replace config file")))
    }

    /// Apply legacy TaskbarX CLI flags on top of loaded config.
    pub fn apply_cli_args(&mut self, args: &[String]) {
        for arg in args {
            let Some((key, val)) = arg.split_once('=') else {
                continue;
            };
            match key {
                "-tbs" => {
                    if let Ok(v) = val.parse::<i32>() {
                        self.taskbar_style = TaskbarStyleMode::from_legacy_int(v);
                    }
                }
                "-color" => {
                    let parts: Vec<u8> = val
                        .split(';')
                        .filter_map(|p| p.parse::<u16>().ok())
                        .map(|n| n.min(255) as u8)
                        .collect();
                    if parts.len() == 4 {
                        // TaskbarX alpha was 0..100 percent; convert cleanly when <= 100.
                        let alpha = if parts[3] <= 100 {
                            ((u16::from(parts[3]) * 255) / 100) as u8
                        } else {
                            parts[3]
                        };
                        self.style_color = RgbaColor {
                            r: parts[0],
                            g: parts[1],
                            b: parts[2],
                            a: alpha,
                        };
                    }
                }
                "-ptbo" => {
                    if let Ok(v) = val.parse() {
                        self.primary_offset = v;
                    }
                }
                "-stbo" => {
                    if let Ok(v) = val.parse() {
                        self.secondary_offset = v;
                    }
                }
                "-cpo" => self.center_primary_only = val == "1",
                "-cso" => self.center_secondary_only = val == "1",
                "-as" => self.animation_style = val.to_ascii_lowercase(),
                "-obas" => self.on_battery_animation_style = val.to_ascii_lowercase(),
                "-asp" => {
                    if let Ok(v) = val.parse() {
                        self.animation_speed_ms = v;
                    }
                }
                "-lr" => {
                    if let Ok(v) = val.parse() {
                        self.refresh_rate_ms = v;
                    }
                }
                "-oblr" => {
                    if let Ok(v) = val.parse() {
                        self.on_battery_refresh_ms = v;
                    }
                }
                "-cib" => self.center_in_between = val == "1",
                "-ftotc" => self.fix_toolbars_on_tray_change = val == "1",
                "-rzbt" => self.revert_beyond_tray = val == "1",
                "-sr" | "-sr2" | "-sr3" => {
                    if let Ok(w) = val.parse::<i32>()
                        && w > 0
                    {
                        self.skip_resolutions.push(w);
                    }
                }
                "-cfsa" => self.pause_on_fullscreen = val == "1",
                "-dct" => self.dont_center = val == "1",
                "-hps" => self.hide_primary_start = val == "1",
                "-hss" => self.hide_secondary_start = val == "1",
                "-hpt" => self.hide_primary_tray = val == "1",
                "-hst" => self.hide_secondary_tray = val == "1",
                "-sti" => self.show_tray_icon = val == "1",
                "-dtbsowm" => self.default_style_on_maximized = val == "1",
                "-tbsom" => {
                    if let Ok(v) = val.parse::<i32>() {
                        self.maximized_style = TaskbarStyleMode::from_legacy_int(v);
                    }
                }
                "-tpop" => {
                    if let Ok(v) = val.parse() {
                        self.primary_opacity = v;
                    }
                }
                "-tsop" => {
                    if let Ok(v) = val.parse() {
                        self.secondary_opacity = v;
                    }
                }
                "-tbr" => {
                    if let Ok(v) = val.parse() {
                        self.taskbar_rounding = v;
                    }
                }
                "-tbsg" => self.taskbar_segments = val == "1",
                _ => {}
            }
        }
        self.sanitize();
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct MonitorTelemetry {
    pub hwnd: u64,
    pub name: String,
    pub is_primary: bool,
    pub orientation: String,
    pub screen_width: i32,
    pub screen_height: i32,
    pub icons_span: i32,
    pub target_pos: i32,
    pub current_pos: i32,
    pub has_maximized: bool,
    pub is_fullscreen: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct EngineTelemetry {
    pub running: bool,
    pub paused: bool,
    pub on_battery: bool,
    pub daemon_pid: u32,
    pub daemon_ram_kb: u64,
    pub autostart_enabled: bool,
    pub autostart_delay_sec: u32,
    pub legacy_taskbarx_running: bool,
    #[serde(default)]
    pub hook_status: String,
    #[serde(default)]
    pub hook_override_count: u64,
    pub monitors: Vec<MonitorTelemetry>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_cli_args_parse_correctly() {
        let mut cfg = Config::default();
        let args: Vec<String> = [
            "-tbs=3",
            "-color=18;24;36;80",
            "-as=BackEaseOut",
            "-asp=450",
            "-ptbo=-20",
            "-stbo=15",
            "-sr=1366",
            "-sr2=0",
            "-tbr=12",
            "-tbsg=1",
            "-cfsa=1",
            "-dtbsowm=1",
        ]
        .into_iter()
        .map(String::from)
        .collect();

        cfg.apply_cli_args(&args);

        assert_eq!(cfg.taskbar_style, TaskbarStyleMode::Acrylic);
        assert_eq!(cfg.style_color, RgbaColor { r: 18, g: 24, b: 36, a: 204 });
        assert_eq!(cfg.animation_style, "backeaseout");
        assert_eq!(cfg.animation_speed_ms, 450);
        assert_eq!(cfg.primary_offset, -20);
        assert_eq!(cfg.secondary_offset, 15);
        assert_eq!(cfg.skip_resolutions, vec![1366]);
        assert_eq!(cfg.taskbar_rounding, 12);
        assert!(cfg.taskbar_segments);
        assert!(cfg.pause_on_fullscreen);
        assert!(cfg.default_style_on_maximized);
    }

    #[test]
    fn sanitize_clamps_bounds() {
        let mut cfg = Config {
            animation_speed_ms: 0,
            primary_opacity: 0,
            taskbar_rounding: 999,
            glass_fps: 999,
            center_primary_only: true,
            center_secondary_only: true,
            ..Config::default()
        };
        cfg.sanitize();
        assert_eq!(cfg.animation_speed_ms, 1);
        assert_eq!(cfg.primary_opacity, 10);
        assert_eq!(cfg.taskbar_rounding, 48);
        assert_eq!(cfg.glass_fps, 360);
        assert!(cfg.center_primary_only);
        assert!(!cfg.center_secondary_only);

        for (raw, expected) in [(0, 0), (1, 1), (3, 5), (75, 75), (144, 144), (240, 240)] {
            cfg.glass_fps = raw;
            cfg.sanitize();
            assert_eq!(cfg.glass_fps, expected);
        }
    }

    #[test]
    fn abgr_packing_matches_win32_accent_policy() {
        let c = RgbaColor { r: 0x11, g: 0x22, b: 0x33, a: 0xAA };
        assert_eq!(c.to_abgr(), 0xAA332211);
    }

    #[test]
    fn corrupted_config_is_backed_up_and_save_is_atomic() {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("tf_cfg_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("config.toml");

        fs::write(&cfg_path, "not valid toml = = = [[[").unwrap();
        let loaded = Config::load_or_default(&cfg_path);
        assert_eq!(loaded.taskbar_style, TaskbarStyleMode::Transparent);
        let has_backup = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().starts_with("config.bad-"));
        assert!(has_backup, "corrupted config should be renamed to config.bad-*");

        let custom = Config {
            primary_offset: 42,
            ..Config::default()
        };
        custom.save(&cfg_path).unwrap();
        let reloaded = Config::load_or_default(&cfg_path);
        assert_eq!(reloaded.primary_offset, 42);

        let _ = fs::remove_dir_all(&dir);
    }
}
