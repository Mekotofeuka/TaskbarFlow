use crate::config::{Config, TaskbarStyleMode};
use crate::engine::EngineSender;
use crate::flyouts::FlyoutHandle;
use crate::hook_bridge::{HookBridge, HookDiagnostics};
use crate::liquid_glass::LiquidGlassManager;
use crate::mini_monitor::MiniMonitorHandle;
use crate::smart_autohide::{SmartAutohideController, SmartAutohideMode};
use crate::tray_mirror::TrayMirrorHandle;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModuleStage {
    Available,
    Planned,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModuleStatus {
    pub id: String,
    pub stage: ModuleStage,
    pub enabled: bool,
    pub running: bool,
    pub config_keys: Vec<String>,
    pub description_en: String,
    pub description_ru: String,
}

pub fn needs_styling(cfg: &Config) -> bool {
    !cfg.paused
        && (cfg.taskbar_style != TaskbarStyleMode::Default
            || (cfg.default_style_on_maximized && cfg.maximized_style != TaskbarStyleMode::Default))
}

pub fn needs_liquid_glass(cfg: &Config) -> bool {
    !cfg.paused
        && (cfg.taskbar_style == TaskbarStyleMode::LiquidGlass
            || (cfg.default_style_on_maximized
                && cfg.maximized_style == TaskbarStyleMode::LiquidGlass))
}

pub fn needs_tray_mirror(cfg: &Config) -> bool {
    !cfg.paused && cfg.mirror_tray_to_secondary
}

pub fn needs_flyouts(cfg: &Config) -> bool {
    !cfg.paused
        && (cfg.flyout_volume
            || cfg.flyout_mixer
            || cfg.flyout_displays
            || (cfg.mic_control_enabled && !cfg.mic_hotkey.is_empty())
            || cfg.wheel_volume_mode != "off"
            || cfg.middle_click_mute_volume
            || cfg.flyout_clock
            || cfg.flyout_network
            || cfg.flyout_tray_overflow
            || cfg.flyout_language
            || cfg.flyout_start
            || cfg.flyout_previews)
}

pub fn needs_explorer_hook(cfg: &Config) -> bool {
    !cfg.paused
        && (needs_styling(cfg)
            || cfg.flyout_previews
            || cfg.flyout_tray_overflow
            || needs_minimize_to_tray(cfg))
}

pub fn needs_mini_monitor(cfg: &Config) -> bool {
    !cfg.paused
        && cfg.mini_monitor_mode != "off"
        && (cfg.mini_monitor_show_net || cfg.mini_monitor_show_cpu || cfg.mini_monitor_show_ram)
}

pub fn needs_smart_autohide(cfg: &Config) -> bool {
    !cfg.paused && cfg.smart_autohide_mode != "off"
}

pub fn needs_minimize_to_tray(cfg: &Config) -> bool {
    !cfg.paused && cfg.minimize_to_tray_mode != "off"
}

pub fn needs_window_actions(cfg: &Config) -> bool {
    !cfg.paused && cfg.window_actions_enabled
}

/// Manages live optional subsystems with strict zero-overhead teardown when disabled:
/// a disabled module owns zero background threads, zero OS hooks, and zero overlay windows.
pub struct ModuleRuntime {
    pub glass: LiquidGlassManager,
    pub tray_mirror: Option<TrayMirrorHandle>,
    pub mini_monitor: Option<MiniMonitorHandle>,
    pub smart_autohide: Option<SmartAutohideController>,
    pub flyouts: Option<FlyoutHandle>,
    pub hook: Option<HookBridge>,
}

impl ModuleRuntime {
    pub fn new(initial_cfg: &Config, engine_tx: &EngineSender) -> Self {
        let mut rt = Self {
            glass: LiquidGlassManager::new(),
            tray_mirror: None,
            mini_monitor: None,
            smart_autohide: None,
            flyouts: None,
            hook: None,
        };
        rt.reconcile(initial_cfg, engine_tx);
        rt
    }

    /// Reconciles live subsystems against `cfg` on the fly without restarting the daemon.
    pub fn reconcile(&mut self, cfg: &Config, engine_tx: &EngineSender) {
        if needs_tray_mirror(cfg) {
            if self.tray_mirror.is_none() {
                self.tray_mirror = Some(TrayMirrorHandle::new());
            }
        } else if let Some(mirror) = self.tray_mirror.take() {
            mirror.shutdown();
        }

        if needs_mini_monitor(cfg) {
            if let Some(mon) = &self.mini_monitor {
                mon.update_config(cfg.clone());
            } else {
                self.mini_monitor = Some(MiniMonitorHandle::spawn(cfg.clone()));
            }
        } else if let Some(mon) = self.mini_monitor.take() {
            mon.shutdown();
        }

        if needs_smart_autohide(cfg) {
            let mode = SmartAutohideMode::from_str(&cfg.smart_autohide_mode);
            if let Some(sa) = &mut self.smart_autohide {
                sa.set_mode(mode);
            } else {
                self.smart_autohide = Some(SmartAutohideController::new(mode));
            }
        } else if let Some(mut sa) = self.smart_autohide.take() {
            sa.restore_all();
        }

        if !needs_minimize_to_tray(cfg) {
            let _ = crate::tray_minimize::restore_all();
        }

        if !needs_window_actions(cfg) {
            let _ = crate::window_actions::unpin_all_owned();
        }

        if needs_flyouts(cfg) {
            if let Some(f) = &self.flyouts {
                f.update_config(cfg.clone());
            } else {
                self.flyouts = Some(FlyoutHandle::spawn(cfg.clone(), engine_tx.clone()));
            }
        } else if let Some(f) = self.flyouts.take() {
            f.shutdown();
        }

        if needs_explorer_hook(cfg) {
            if self.hook.is_none() {
                self.hook = Some(HookBridge::new());
            }
        } else if let Some(mut h) = self.hook.take() {
            h.detach_all();
        }

        if !needs_liquid_glass(cfg) {
            self.glass.clear_all();
        }
    }

    pub fn is_hook_loaded(&self) -> bool {
        self.hook.as_ref().is_some_and(HookBridge::is_hook_loaded)
    }

    pub fn hook_diagnostics(&self) -> HookDiagnostics {
        self.hook
            .as_ref()
            .map_or(
                HookDiagnostics {
                    status: "disabled",
                    override_count: 0,
                },
                HookBridge::diagnostics,
            )
    }

    pub fn pulse_hook_heartbeat(&self) {
        if let Some(h) = &self.hook {
            h.pulse_heartbeat();
        }
        crate::tray_minimize::pulse_heartbeat();
        let _ = crate::tray_minimize::prune_stale_windows();
        crate::window_actions::pulse_maintenance();
    }

    pub fn notify_rects_dirty(&self) {
        if let Some(f) = &self.flyouts {
            f.notify_rects_dirty();
        }
    }

    pub fn notify_tray_changed(&self) {
        if let Some(m) = &self.tray_mirror {
            m.notify_tray_changed();
        }
    }

    pub fn set_session_locked(&mut self, locked: bool) {
        if let Some(f) = &self.flyouts {
            f.set_session_locked(locked);
        }
        if let Some(mon) = &self.mini_monitor {
            mon.set_session_locked(locked);
        }
        if let Some(sa) = &mut self.smart_autohide {
            sa.set_session_locked(locked);
        }
        if locked && let Some(m) = &mut self.tray_mirror {
            m.clear_all();
        }
    }

    pub fn open_flyout_by_name(&self, kind: &str) -> bool {
        let key = kind.trim().to_ascii_lowercase();
        if matches!(key.as_str(), "mini_monitor" | "monitor" | "stats") {
            if let Some(f) = &self.flyouts {
                let _ = f.open_by_name("close");
            }
            return self
                .mini_monitor
                .as_ref()
                .is_some_and(MiniMonitorHandle::open_card);
        }
        if key == "close" {
            let mut closed = false;
            if let Some(mon) = &self.mini_monitor {
                closed |= mon.close_card();
            }
            if let Some(f) = &self.flyouts {
                closed |= f.open_by_name("close");
            }
            return closed;
        }
        if let Some(mon) = &self.mini_monitor {
            let _ = mon.close_card();
        }
        self.flyouts
            .as_ref()
            .is_some_and(|f| f.open_by_name(kind))
    }

    pub fn shutdown_all(&mut self) {
        let _ = crate::window_actions::unpin_all_owned();
        let _ = crate::tray_minimize::restore_all();
        if let Some(mut sa) = self.smart_autohide.take() {
            sa.restore_all();
        }
        if let Some(mon) = self.mini_monitor.take() {
            mon.shutdown();
        }
        if let Some(f) = self.flyouts.take() {
            f.shutdown();
        }
        self.glass.clear_all();
        if let Some(m) = self.tray_mirror.take() {
            m.shutdown();
        }
        if let Some(mut h) = self.hook.take() {
            h.detach_all();
        }
    }
}

/// Returns the full catalog of modules with their live enabled/running state for CLI & diagnostics.
pub fn describe_modules(cfg: &Config, daemon_running: bool) -> Vec<ModuleStatus> {
    let active = |enabled: bool| daemon_running && enabled && !cfg.paused;
    let m = |id: &str,
             stage: ModuleStage,
             enabled: bool,
             running: bool,
             keys: &[&str],
             en: &str,
             ru: &str| ModuleStatus {
        id: id.to_string(),
        stage,
        enabled,
        running,
        config_keys: keys.iter().map(|s| (*s).to_string()).collect(),
        description_en: en.to_string(),
        description_ru: ru.to_string(),
    };

    vec![
        m(
            "centering",
            ModuleStage::Available,
            !cfg.dont_center,
            active(!cfg.dont_center),
            &[
                "dont_center",
                "center_primary_only",
                "center_secondary_only",
                "primary_offset",
                "secondary_offset",
                "animation_style",
                "animation_speed_ms",
            ],
            "Taskbar icon centering and smooth animations (native alignment on Win11 XAML)",
            "Центрирование иконок панели задач и плавная анимация (родное выравнивание на Win11)",
        ),
        m(
            "styling",
            ModuleStage::Available,
            cfg.taskbar_style != TaskbarStyleMode::Default,
            daemon_running && needs_styling(cfg),
            &[
                "taskbar_style",
                "style_color",
                "default_style_on_maximized",
                "maximized_style",
                "primary_opacity",
                "secondary_opacity",
            ],
            "Flicker-free taskbar material and transparency styling",
            "Стилизация и прозрачность панели задач без мерцания",
        ),
        m(
            "liquid_glass",
            ModuleStage::Available,
            cfg.taskbar_style == TaskbarStyleMode::LiquidGlass
                || (cfg.default_style_on_maximized
                    && cfg.maximized_style == TaskbarStyleMode::LiquidGlass),
            daemon_running && needs_liquid_glass(cfg),
            &[
                "taskbar_style",
                "glass_refraction",
                "glass_dispersion",
                "glass_blur",
                "glass_specular",
                "glass_fps",
            ],
            "Liquid Glass optical refraction lens behind taskbar pills",
            "Оптическое стекло Liquid Glass под панелью задач",
        ),
        m(
            "tray_mirror",
            ModuleStage::Available,
            cfg.mirror_tray_to_secondary,
            daemon_running && needs_tray_mirror(cfg),
            &["mirror_tray_to_secondary"],
            "Clickable 1:1 system tray mirror on secondary monitors (0 threads when off)",
            "Кликабельное зеркало системного трея на доп. мониторах (0 потоков при выключении)",
        ),
        m(
            "flyout_start",
            ModuleStage::Available,
            cfg.flyout_start,
            active(cfg.flyout_start),
            &["flyout_start", "start_apps_view", "start_apps_sort"],
            "Custom Start menu with background file & app search",
            "Свой «Пуск» с тихим фоновым поиском приложений и файлов",
        ),
        m(
            "flyout_volume",
            ModuleStage::Available,
            cfg.flyout_volume,
            active(cfg.flyout_volume),
            &["flyout_volume"],
            "Custom Liquid Glass volume & audio device flyout",
            "Всплывающее окно громкости и выбора аудиоустройства",
        ),
        m(
            "flyout_clock",
            ModuleStage::Available,
            cfg.flyout_clock,
            active(cfg.flyout_clock),
            &["flyout_clock"],
            "Custom Liquid Glass clock & calendar flyout",
            "Всплывающие часы и календарь",
        ),
        m(
            "flyout_network",
            ModuleStage::Available,
            cfg.flyout_network,
            active(cfg.flyout_network),
            &["flyout_network"],
            "Custom Liquid Glass network & Wi-Fi flyout",
            "Всплывающее окно сети и Wi-Fi",
        ),
        m(
            "flyout_tray_overflow",
            ModuleStage::Available,
            cfg.flyout_tray_overflow,
            active(cfg.flyout_tray_overflow),
            &["flyout_tray_overflow"],
            "Custom hidden tray icons (^) overflow panel",
            "Своя шторка скрытых значков трея (^)",
        ),
        m(
            "flyout_language",
            ModuleStage::Available,
            cfg.flyout_language,
            active(cfg.flyout_language),
            &["flyout_language"],
            "Custom keyboard layout switcher flyout",
            "Всплывающий переключатель раскладки клавиатуры",
        ),
        m(
            "flyout_previews",
            ModuleStage::Available,
            cfg.flyout_previews,
            active(cfg.flyout_previews),
            &["flyout_previews", "flyout_preview_delay_ms"],
            "Custom live window thumbnails on taskbar hover",
            "Живые превью окон при наведении на панель задач",
        ),
        m(
            "night_light",
            ModuleStage::Available,
            cfg.night_light_enabled,
            daemon_running && cfg.night_light_enabled,
            &[
                "night_light_enabled",
                "night_light_warmth",
                "night_light_brightness",
            ],
            "Native gamma-ramp Night Light warmth and brightness",
            "Нативный Ночной свет и яркость через цветовую гамму",
        ),
        m(
            "volume_mixer",
            ModuleStage::Available,
            cfg.flyout_mixer,
            active(cfg.flyout_mixer),
            &["flyout_mixer"],
            "Custom Liquid Glass per-app volume mixer, live meters, output router, and volume lock",
            "Свой микшер громкости с выбором наушников/колонок на программу, живыми уровнями и фиксацией",
        ),
        m(
            "mic_and_battery",
            ModuleStage::Available,
            cfg.mic_control_enabled || cfg.bt_battery_enabled,
            active(cfg.mic_control_enabled || cfg.bt_battery_enabled),
            &[
                "mic_control_enabled",
                "mic_mute_all",
                "mic_hotkey",
                "bt_battery_enabled",
            ],
            "Quick microphone mute/slider/hotkey and Bluetooth & wireless HID battery indicator",
            "Быстрый мьют микрофона с горячей клавишей и заряд Bluetooth-наушников и мыши",
        ),
        m(
            "media_and_sleep",
            ModuleStage::Available,
            cfg.media_controls_enabled || cfg.sleep_timer_enabled,
            active(cfg.media_controls_enabled || cfg.sleep_timer_enabled),
            &[
                "media_controls_enabled",
                "sleep_timer_enabled",
                "sleep_timer_pause_media",
                "sleep_timer_restore_volume",
                "sleep_timer_fade_secs",
            ],
            "Compact media mini-player in Volume flyout and gradual sleep volume fade timer in Mixer",
            "Мини-плеер в окне звука и таймер плавного затухания перед сном в микшере",
        ),
        m(
            "wheel_and_middle_click",
            ModuleStage::Available,
            cfg.wheel_volume_mode != "off"
                || cfg.middle_click_mute_volume
                || cfg.middle_click_close_preview,
            daemon_running
                && !cfg.paused
                && (cfg.wheel_volume_mode != "off"
                    || cfg.middle_click_mute_volume
                    || (cfg.flyout_previews && cfg.middle_click_close_preview)),
            &[
                "wheel_volume_mode",
                "wheel_volume_step",
                "middle_click_mute_volume",
                "middle_click_close_preview",
            ],
            "Mouse wheel volume scroll over volume icon or empty taskbar and intuitive middle-click mute/close",
            "Громкость колёсиком над значком звука или пустой панелью и средний клик (мьют звука / закрытие превью)",
        ),
        m(
            "display_brightness",
            ModuleStage::Available,
            cfg.flyout_displays,
            active(cfg.flyout_displays),
            &[
                "flyout_displays",
                "displays_link_all",
                "displays_wheel_step",
            ],
            "Hardware external monitor brightness (DDC/CI, HDR, laptop LCD, software fallback), Displays flyout, Night Light & Keep Screen On",
            "Аппаратная яркость мониторов, шторка «Экраны» (яркость, Ночной свет, режим экранов и «Не гасить экран»)",
        ),
        m(
            "mini_monitor",
            ModuleStage::Available,
            cfg.mini_monitor_mode != "off"
                && (cfg.mini_monitor_show_net
                    || cfg.mini_monitor_show_cpu
                    || cfg.mini_monitor_show_ram),
            daemon_running && needs_mini_monitor(cfg),
            &[
                "mini_monitor_mode",
                "mini_monitor_show_net",
                "mini_monitor_show_cpu",
                "mini_monitor_show_ram",
            ],
            "Compact taskbar Network/CPU/RAM monitor strip with Liquid Glass detail card (0 threads when off)",
            "Мини-монитор сети, процессора и памяти на панели задач со стеклянной карточкой подробностей (0 потоков при выключении)",
        ),
        m(
            "smart_autohide",
            ModuleStage::Available,
            cfg.smart_autohide_mode != "off",
            daemon_running && needs_smart_autohide(cfg),
            &["smart_autohide_mode"],
            "Per-monitor smart taskbar auto-hide when windows maximize or touch the taskbar (0 hooks/load when off)",
            "Умное автоскрытие панели задач по каждому монитору при разворачивании или касании окон (0 нагрузки при выключении)",
        ),
        m(
            "minimize_to_tray",
            ModuleStage::Available,
            cfg.minimize_to_tray_mode != "off",
            daemon_running && needs_minimize_to_tray(cfg),
            &["minimize_to_tray_mode"],
            "Minimize any window into our ^ tray drawer with 4-tier Explorer + watchdog auto-recovery (0 load when idle/off)",
            "Сворачивание любых окон в нашу шторку трея ^ с 4-уровневым авто-возвратом через Проводник и сторож (0 нагрузки в покое)",
        ),
        m(
            "window_actions",
            ModuleStage::Available,
            cfg.window_actions_enabled,
            daemon_running && needs_window_actions(cfg),
            &["window_actions_enabled"],
            "Always on Top pinning (with zero-idle recovery guard) and DPI-/maximized-aware move to another monitor",
            "Закрепление окон поверх всех (с авто-восстановлением и 0% нагрузки в покое) и перенос на другой монитор",
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_config_requires_zero_optional_subsystems() {
        let cfg = Config {
            taskbar_style: TaskbarStyleMode::Default,
            default_style_on_maximized: false,
            mirror_tray_to_secondary: false,
            flyout_volume: false,
            flyout_mixer: false,
            flyout_displays: false,
            mic_control_enabled: false,
            mic_hotkey: String::new(),
            bt_battery_enabled: false,
            media_controls_enabled: false,
            sleep_timer_enabled: false,
            wheel_volume_mode: "off".to_string(),
            middle_click_mute_volume: false,
            middle_click_close_preview: false,
            flyout_clock: false,
            flyout_network: false,
            flyout_tray_overflow: false,
            flyout_language: false,
            flyout_start: false,
            flyout_previews: false,
            mini_monitor_mode: "off".to_string(),
            smart_autohide_mode: "off".to_string(),
            minimize_to_tray_mode: "off".to_string(),
            window_actions_enabled: false,
            ..Default::default()
        };

        assert!(!needs_styling(&cfg));
        assert!(!needs_liquid_glass(&cfg));
        assert!(!needs_tray_mirror(&cfg));
        assert!(!needs_mini_monitor(&cfg));
        assert!(!needs_smart_autohide(&cfg));
        assert!(!needs_minimize_to_tray(&cfg));
        assert!(!needs_window_actions(&cfg));
        assert!(!needs_flyouts(&cfg));
        assert!(!needs_explorer_hook(&cfg));
    }

    #[test]
    fn paused_config_disables_all_runtime_modules() {
        let cfg = Config {
            taskbar_style: TaskbarStyleMode::LiquidGlass,
            mirror_tray_to_secondary: true,
            mini_monitor_mode: "all".to_string(),
            smart_autohide_mode: "smart".to_string(),
            minimize_to_tray_mode: "hide".to_string(),
            window_actions_enabled: true,
            paused: true,
            ..Default::default()
        };

        assert!(!needs_styling(&cfg));
        assert!(!needs_liquid_glass(&cfg));
        assert!(!needs_tray_mirror(&cfg));
        assert!(!needs_mini_monitor(&cfg));
        assert!(!needs_smart_autohide(&cfg));
        assert!(!needs_minimize_to_tray(&cfg));
        assert!(!needs_window_actions(&cfg));
        assert!(!needs_flyouts(&cfg));
        assert!(!needs_explorer_hook(&cfg));
    }

    #[test]
    fn describe_modules_reports_enabled_and_running_accurately() {
        let cfg = Config {
            mirror_tray_to_secondary: false,
            flyout_start: true,
            ..Default::default()
        };
        let list = describe_modules(&cfg, true);
        let mirror = list.iter().find(|m| m.id == "tray_mirror").unwrap();
        assert!(!mirror.enabled);
        assert!(!mirror.running);

        let start = list.iter().find(|m| m.id == "flyout_start").unwrap();
        assert!(start.enabled);
        assert!(start.running);

        let stopped = describe_modules(&cfg, false);
        assert!(stopped.iter().all(|m| !m.running));
    }
}
