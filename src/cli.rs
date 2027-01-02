use crate::config::{Config, RgbaColor, TaskbarStyleMode, UiTheme};
use crate::ipc_tray::{self, IpcRequest};
use crate::modules;
use crate::os_compat::OsProfile;
use serde::Serialize;
use serde_json::{Value, json};
use std::io::Write;
use std::path::Path;
use windows::Win32::Storage::FileSystem::{FILE_TYPE_UNKNOWN, GetFileType};
use windows::Win32::System::Console::{
    ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_OUTPUT_HANDLE,
};

const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

fn write_line_safe(w: &mut dyn Write, args: std::fmt::Arguments<'_>) {
    let _ = w.write_fmt(args).and_then(|()| w.write_all(b"\n"));
}

/// Pipe-safe `println!`: ignores closed-pipe errors (Windows 109/232) instead of panicking.
macro_rules! println {
    () => {{
        write_line_safe(&mut std::io::stdout().lock(), format_args!(""));
    }};
    ($($arg:tt)*) => {{
        write_line_safe(&mut std::io::stdout().lock(), format_args!($($arg)*));
    }};
}

/// Pipe-safe `eprintln!`: ignores closed-pipe errors (Windows 109/232) instead of panicking.
macro_rules! eprintln {
    () => {{
        write_line_safe(&mut std::io::stderr().lock(), format_args!(""));
    }};
    ($($arg:tt)*) => {{
        write_line_safe(&mut std::io::stderr().lock(), format_args!($($arg)*));
    }};
}

/// Attaches to the parent console only when stdout is NOT already redirected to a pipe/file/console.
/// Keeps piped output (`$(...)`, `> out.json`, agent tool capture) 100% intact for windows-subsystem binaries.
pub fn attach_console_if_needed() {
    // SAFETY: Standard Win32 console handle inspection; AttachConsole is safe and idempotent.
    unsafe {
        let already_bound = GetStdHandle(STD_OUTPUT_HANDLE)
            .ok()
            .is_some_and(|h| !h.is_invalid() && GetFileType(h) != FILE_TYPE_UNKNOWN);
        if !already_bound {
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
}

/// Handles headless CLI commands (`--help`, `--version`, `--status`, `--schema`, `--get`, `--set`, `--recheck-os`).
/// Returns `Some(exit_code)` if a CLI command was handled, or `None` to continue normal daemon/UI launch.
pub fn try_handle_cli(args: &[String], config_path: &Path) -> Option<i32> {
    let first = args.first()?.as_str();
    let is_cli = matches!(
        first,
        "--help"
            | "-h"
            | "help"
            | "--version"
            | "-V"
            | "--status"
            | "--schema"
            | "--get"
            | "--set"
            | "--recheck-os"
            | "--displays"
            | "--set-brightness"
            | "--keep-awake"
            | "--mini-monitor"
            | "--smart-autohide"
            | "--hidden-windows"
            | "--minimize-window"
            | "--restore-hidden"
            | "--pinned-windows"
            | "--pin-window"
            | "--unpin-window"
            | "--toggle-pin"
            | "--move-window"
    );
    if !is_cli {
        return None;
    }

    attach_console_if_needed();
    let wants_json = args.iter().any(|a| a == "--json");
    let code = match first {
        "--help" | "-h" | "help" => {
            print_help();
            0
        }
        "--version" | "-V" => {
            let os = OsProfile::load_or_detect(config_path, false);
            if wants_json {
                print_json(&json!({
                    "name": "TaskbarFlow",
                    "version": APP_VERSION,
                    "os": os,
                }));
            } else {
                println!("TaskbarFlow {APP_VERSION} ({})", os.os_label);
            }
            0
        }
        "--recheck-os" => {
            let os = OsProfile::load_or_detect(config_path, true);
            let profile_path = OsProfile::profile_path(config_path);
            if wants_json {
                print_json(&json!({
                    "ok": true,
                    "os": os,
                    "os_profile_path": profile_path.to_string_lossy(),
                }));
            } else {
                println!("OS detected and cached: {}", os.os_label);
                println!("Saved to: {}", profile_path.display());
            }
            0
        }
        "--status" => handle_status(config_path, wants_json),
        "--schema" => handle_schema(wants_json),
        "--get" => handle_get(args, config_path, wants_json),
        "--set" => handle_set(args, config_path, wants_json),
        "--displays" => handle_displays_info(config_path, wants_json),
        "--set-brightness" => handle_set_brightness(args, wants_json),
        "--keep-awake" => handle_keep_awake(args, wants_json),
        "--mini-monitor" => handle_mini_monitor_info(config_path, wants_json),
        "--smart-autohide" => handle_smart_autohide_info(config_path, wants_json),
        "--hidden-windows" => handle_hidden_windows_info(config_path, wants_json),
        "--minimize-window" => handle_minimize_window(args, wants_json),
        "--restore-hidden" => handle_restore_hidden(args, wants_json),
        "--pinned-windows" => handle_pinned_windows_info(config_path, wants_json),
        "--pin-window" => handle_pin_window_cmd(args, PinCliOp::Pin, wants_json),
        "--unpin-window" => handle_pin_window_cmd(args, PinCliOp::Unpin, wants_json),
        "--toggle-pin" => handle_pin_window_cmd(args, PinCliOp::Toggle, wants_json),
        "--move-window" => handle_move_window_cmd(args, wants_json),
        _ => 0,
    };

    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    Some(code)
}

fn print_json<T: Serialize>(val: &T) {
    if let Ok(s) = serde_json::to_string_pretty(val) {
        println!("{s}");
    }
}

fn print_help() {
    println!(
        r#"TaskbarFlow {APP_VERSION} — Native Windows 10/11 taskbar engine (GUI + headless CLI)

USAGE:
  TaskbarFlow.exe                     Start daemon and open Settings Studio UI
  TaskbarFlow.exe --daemon            Start background daemon silently (no UI window)
  TaskbarFlow.exe --ui                Open Settings Studio UI for the running daemon
  TaskbarFlow.exe --stop              Stop daemon and restore native Windows taskbar

HEADLESS / AI AUTOMATION COMMANDS (no mouse or screenshots needed):
  TaskbarFlow.exe --status [--json]          Show OS cache, daemon PID, monitors, active modules
  TaskbarFlow.exe --schema [--json]          List every config key, type, range, default, module
  TaskbarFlow.exe --get [key] [--json]       Read one setting or the entire config.toml
  TaskbarFlow.exe --set k=v [k2=v2] [--json] Validate, save config.toml, and apply live to daemon
  TaskbarFlow.exe --recheck-os [--json]      Re-detect Windows 10/11 version and refresh os_profile.json
  TaskbarFlow.exe --open-flyout <kind>       Open/close flyout (volume|mixer|displays|mini_monitor|clock|network|start|language|tray_overflow|close)
  TaskbarFlow.exe --displays [--json]        List monitors, hardware brightness, Night Light & Keep Screen On
  TaskbarFlow.exe --set-brightness <N|1=N>   Set monitor brightness (0..100 for all, or 1=50 for monitor #1)
  TaskbarFlow.exe --keep-awake <spec>        Keep screen on: off | 30m | 1h | 2h | on (indefinite)
  TaskbarFlow.exe --mini-monitor [--json]    Read live Network/CPU/RAM metrics and mini-monitor settings
  TaskbarFlow.exe --smart-autohide [--json]  Show smart auto-hide mode and per-monitor visibility state
  TaskbarFlow.exe --hidden-windows [--json]  List windows currently minimized into our ^ tray drawer
  TaskbarFlow.exe --minimize-window <hwnd>   Minimize a window handle into our ^ tray drawer via daemon
  TaskbarFlow.exe --restore-hidden [hwnd]    Restore one window or all minimized-to-tray windows
  TaskbarFlow.exe --pinned-windows [--json]  List windows currently pinned Always on Top
  TaskbarFlow.exe --pin-window <hwnd>        Pin a window Always on Top via daemon recovery guard
  TaskbarFlow.exe --unpin-window <hwnd>      Unpin an Always on Top window
  TaskbarFlow.exe --toggle-pin <hwnd>        Toggle Always on Top state for a window
  TaskbarFlow.exe --move-window <hwnd> [N]   Move a window to next monitor or screen #N (DPI & maximized aware)
  TaskbarFlow.exe --version [--json]         Print TaskbarFlow version and cached OS info
  TaskbarFlow.exe --help                     Show this help message

EXAMPLES:
  TaskbarFlow.exe --status --json
  TaskbarFlow.exe --schema --json
  TaskbarFlow.exe --get taskbar_style --json
  TaskbarFlow.exe --set taskbar_style=liquid_glass mirror_tray_to_secondary=true --json
  TaskbarFlow.exe --set flyout_start=false flyout_previews=false --json

LIVE CONFIG WATCH:
  Editing and saving config.toml directly is auto-detected by the running daemon with zero polling overhead."#
    );
}

fn handle_status(config_path: &Path, wants_json: bool) -> i32 {
    let os = OsProfile::load_or_detect(config_path, false);
    let profile_path = OsProfile::profile_path(config_path);
    let cfg = Config::load_or_default(config_path);
    let daemon_running = ipc_tray::find_daemon_hwnd().is_some();

    let telemetry = if daemon_running {
        let _ = ipc_tray::send_ipc(&IpcRequest::FlushTelemetry);
        Some(ipc_tray::read_telemetry_snapshot())
    } else {
        None
    };

    let mods = modules::describe_modules(&cfg, daemon_running);
    let active_modules: Vec<&str> = mods
        .iter()
        .filter(|m| m.running)
        .map(|m| m.id.as_str())
        .collect();

    if wants_json {
        let payload = json!({
            "name": "TaskbarFlow",
            "version": APP_VERSION,
            "daemon_running": daemon_running,
            "daemon_pid": telemetry.as_ref().map(|t| t.daemon_pid),
            "daemon_ram_kb": telemetry.as_ref().map(|t| t.daemon_ram_kb),
            "paused": cfg.paused,
            "hook_status": telemetry.as_ref().map(|t| t.hook_status.as_str()).unwrap_or("stopped"),
            "os": os,
            "config_path": config_path.to_string_lossy(),
            "os_profile_path": profile_path.to_string_lossy(),
            "monitors": telemetry.as_ref().map(|t| &t.monitors).cloned().unwrap_or_default(),
            "active_modules": active_modules,
            "modules": mods,
        });
        print_json(&payload);
    } else {
        println!("TaskbarFlow {APP_VERSION}");
        println!("OS:      {} (cached)", os.os_label);
        if let Some(t) = &telemetry {
            println!(
                "Daemon:  running (PID {}, {:.1} MB RAM, hook: {}, paused: {})",
                t.daemon_pid,
                t.daemon_ram_kb as f64 / 1024.0,
                t.hook_status,
                cfg.paused
            );
            println!("Monitors: {}", t.monitors.len());
            for m in &t.monitors {
                println!(
                    "  - {} [{}] {}x{} ({}, pos={})",
                    m.name,
                    if m.is_primary { "primary" } else { "secondary" },
                    m.screen_width,
                    m.screen_height,
                    m.orientation,
                    m.current_pos
                );
            }
        } else {
            println!("Daemon:  stopped");
        }
        println!("Config:  {}", config_path.display());
        println!(
            "Active modules ({}): {}",
            active_modules.len(),
            if active_modules.is_empty() {
                "none".to_string()
            } else {
                active_modules.join(", ")
            }
        );
    }
    0
}

#[derive(Debug, Clone, Serialize)]
pub struct ConfigFieldSpec {
    pub key: &'static str,
    pub value_type: &'static str,
    pub module: &'static str,
    pub default: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allowed: Option<Vec<&'static str>>,
    pub description_en: &'static str,
    pub description_ru: &'static str,
}

pub fn config_schema() -> Vec<ConfigFieldSpec> {
    let d = Config::default();
    let styles = Some(vec![
        "default",
        "transparent",
        "blur",
        "acrylic",
        "transparent_gradient",
        "opaque",
        "liquid_glass",
    ]);

    vec![
        spec("paused", "bool", "core", json!(d.paused), None, None, None,
            "Pause all styling, centering, and flyout modules",
            "Приостановить все модули и вернуть стандартную панель"),
        spec("dont_center", "bool", "centering", json!(d.dont_center), None, None, None,
            "Keep taskbar icons aligned left (uses native TaskbarAl on Win11 XAML)",
            "Оставить иконки слева (на Win11 переключает системную настройку)"),
        spec("center_primary_only", "bool", "centering", json!(d.center_primary_only), None, None, None,
            "Center icons only on the primary monitor",
            "Центрировать иконки только на основном мониторе"),
        spec("center_secondary_only", "bool", "centering", json!(d.center_secondary_only), None, None, None,
            "Center icons only on secondary monitors",
            "Центрировать иконки только на дополнительных мониторах"),
        spec("center_in_between", "bool", "centering", json!(d.center_in_between), None, None, None,
            "Center icons in remaining free space between Start and tray",
            "Центрировать между Пуском и треем, а не по центру экрана"),
        spec("primary_offset", "i32", "centering", json!(d.primary_offset), Some(-1500), Some(1500), None,
            "Horizontal/vertical pixel offset for primary taskbar",
            "Смещение иконок в пикселях на основном мониторе"),
        spec("secondary_offset", "i32", "centering", json!(d.secondary_offset), Some(-1500), Some(1500), None,
            "Horizontal/vertical pixel offset for secondary taskbars",
            "Смещение иконок в пикселях на доп. мониторах"),
        spec("revert_beyond_tray", "bool", "centering", json!(d.revert_beyond_tray), None, None, None,
            "Revert icons left if they would collide with the system tray",
            "Возвращать иконки влево при нехватке места до трея"),
        spec("fix_toolbars_on_tray_change", "bool", "centering", json!(d.fix_toolbars_on_tray_change), None, None, None,
            "Recalculate layout immediately when tray width changes",
            "Пересчитывать позицию сразу при изменении ширины трея"),
        spec("animation_style", "string", "centering", json!(d.animation_style), None, None, None,
            "Easing preset name (e.g. cubiceaseinout, none, custom)",
            "Стиль плавной анимации (например cubiceaseinout, none, custom)"),
        spec("animation_speed_ms", "u32", "centering", json!(d.animation_speed_ms), Some(1), Some(3000), None,
            "Centering animation duration in milliseconds",
            "Длительность анимации перемещения иконок (мс)"),
        spec("on_battery_animation_style", "string", "centering", json!(d.on_battery_animation_style), None, None, None,
            "Easing preset name while running on battery",
            "Стиль анимации при работе от батареи"),
        spec("custom_curve", "curve", "centering", json!(d.custom_curve), None, None, None,
            "Custom Catmull-Rom control points as JSON [[x,y],...]",
            "Пользовательская кривая анимации в формате JSON [[x,y],...]"),
        spec("refresh_rate_ms", "u32", "core", json!(d.refresh_rate_ms), Some(50), Some(2000), None,
            "Base layout refresh cadence on AC power (ms)",
            "Базовый интервал проверки от сети (мс)"),
        spec("on_battery_refresh_ms", "u32", "core", json!(d.on_battery_refresh_ms), Some(50), Some(4000), None,
            "Base layout refresh cadence on battery (ms)",
            "Базовый интервал проверки от батареи (мс)"),
        spec("taskbar_style", "enum", "styling", json!(d.taskbar_style), None, None, styles.clone(),
            "Main taskbar material style",
            "Основной стиль/материал панели задач"),
        spec("style_color", "rgba", "styling", json!(d.style_color), None, None, None,
            "Tint/solid RGBA color as r,g,b,a or #RRGGBB/#RRGGBBAA",
            "Цвет заливки/тинта (r,g,b,a или #RRGGBB/#RRGGBBAA)"),
        spec("default_style_on_maximized", "bool", "styling", json!(d.default_style_on_maximized), None, None, None,
            "Switch taskbar style when a window is maximized on that monitor",
            "Менять стиль панели при развёрнутом окне на мониторе"),
        spec("maximized_style", "enum", "styling", json!(d.maximized_style), None, None, styles,
            "Taskbar style used while a window is maximized",
            "Стиль панели при развёрнутом окне"),
        spec("primary_opacity", "u8", "styling", json!(d.primary_opacity), Some(10), Some(100), None,
            "Overall primary taskbar opacity (10..100%)",
            "Прозрачность основной панели задач (10..100%)"),
        spec("secondary_opacity", "u8", "styling", json!(d.secondary_opacity), Some(10), Some(100), None,
            "Overall secondary taskbar opacity (10..100%)",
            "Прозрачность доп. панелей задач (10..100%)"),
        spec("taskbar_rounding", "i32", "styling", json!(d.taskbar_rounding), Some(0), Some(48), None,
            "Taskbar corner radius in pixels (Win10 classic taskbar)",
            "Скругление углов панели задач в пикселях"),
        spec("taskbar_segments", "bool", "styling", json!(d.taskbar_segments), None, None, None,
            "Split taskbar into floating Start/Apps/Tray pills",
            "Разделять панель на отдельные плавающие капсулы"),
        spec("glass_refraction", "u8", "liquid_glass", json!(d.glass_refraction), Some(0), Some(40), None,
            "Liquid Glass edge optical refraction strength (0..40)",
            "Сила оптического преломления краёв Liquid Glass (0..40)"),
        spec("glass_dispersion", "u8", "liquid_glass", json!(d.glass_dispersion), Some(0), Some(15), None,
            "Liquid Glass RGB chromatic dispersion (0..15)",
            "Цветовая RGB-дисперсия краёв Liquid Glass (0..15)"),
        spec("glass_blur", "u8", "liquid_glass", json!(d.glass_blur), Some(0), Some(12), None,
            "Liquid Glass core blur radius (0..12)",
            "Степень размытия фона под Liquid Glass (0..12)"),
        spec("glass_specular", "u8", "liquid_glass", json!(d.glass_specular), Some(0), Some(100), None,
            "Liquid Glass specular edge highlight intensity (0..100)",
            "Яркость блика на кромке Liquid Glass (0..100)"),
        spec("glass_fps", "u32", "liquid_glass", json!(d.glass_fps), Some(0), Some(360), None,
            "Liquid Glass backdrop refresh mode: 0=Eco, 1=Static, or 5..360 FPS",
            "Частота обновления стекла: 0=Эко, 1=Статика или 5..360 FPS"),
        spec("hide_primary_start", "bool", "core", json!(d.hide_primary_start), None, None, None,
            "Hide Start button on the primary taskbar",
            "Скрыть кнопку Пуск на основном мониторе"),
        spec("hide_secondary_start", "bool", "core", json!(d.hide_secondary_start), None, None, None,
            "Hide Start button on secondary taskbars",
            "Скрыть кнопку Пуск на доп. мониторах"),
        spec("hide_primary_tray", "bool", "core", json!(d.hide_primary_tray), None, None, None,
            "Hide system tray on the primary taskbar",
            "Скрыть системный трей на основном мониторе"),
        spec("hide_secondary_tray", "bool", "core", json!(d.hide_secondary_tray), None, None, None,
            "Hide clock/tray area on secondary taskbars",
            "Скрыть часы и трей на доп. мониторах"),
        spec("mirror_tray_to_secondary", "bool", "tray_mirror", json!(d.mirror_tray_to_secondary), None, None, None,
            "Mirror clickable primary system tray onto secondary monitors",
            "Включить кликабельное зеркало трея на доп. мониторах"),
        spec("pause_on_fullscreen", "bool", "core", json!(d.pause_on_fullscreen), None, None, None,
            "Pause centering & styling on monitors showing fullscreen apps",
            "Приостанавливать движок на мониторе с полноэкранной программой"),
        spec("skip_resolutions", "u32_list", "centering", json!(d.skip_resolutions), None, None, None,
            "Comma-separated monitor widths (px) excluded from centering",
            "Список ширин экранов через запятую, где центрирование отключено"),
        spec("show_tray_icon", "bool", "core", json!(d.show_tray_icon), None, None, None,
            "Show TaskbarFlow icon in the Windows notification tray",
            "Показывать значок TaskbarFlow в системном трее"),
        spec("startup_delay_sec", "u32", "core", json!(d.startup_delay_sec), Some(0), Some(60), None,
            "Windows logon autostart delay in seconds (0..60)",
            "Задержка автозапуска при входе в Windows в секундах (0..60)"),
        spec("ui_theme", "enum", "core", json!(d.ui_theme), None, None, Some(vec!["dark", "light"]),
            "Studio UI and flyouts color theme",
            "Тема оформления окна настроек и всплывающих окон"),
        spec("ui_lang", "enum", "core", json!(d.ui_lang), None, None, Some(vec!["en", "ru"]),
            "Interface language (en or ru)",
            "Язык интерфейса (en или ru)"),
        spec("night_light_enabled", "bool", "night_light", json!(d.night_light_enabled), None, None, None,
            "Enable native gamma-ramp Night Light",
            "Включить встроенный Ночной свет"),
        spec("night_light_warmth", "u32", "night_light", json!(d.night_light_warmth), Some(0), Some(100), None,
            "Night Light warmth level (0..100)",
            "Тёплый оттенок Ночного света (0..100)"),
        spec("night_light_brightness", "u32", "night_light", json!(d.night_light_brightness), Some(40), Some(100), None,
            "Night Light software brightness (40..100%)",
            "Яркость Ночного света (40..100%)"),
        spec("flyout_volume", "bool", "flyout_volume", json!(d.flyout_volume), None, None, None,
            "Enable custom Liquid Glass Volume flyout",
            "Включить своё окно громкости"),
        spec("flyout_mixer", "bool", "volume_mixer", json!(d.flyout_mixer), None, None, None,
            "Enable custom Liquid Glass per-app Volume Mixer with output device routing",
            "Включить свой микшер громкости с выбором устройства вывода на программу"),
        spec("flyout_displays", "bool", "display_brightness", json!(d.flyout_displays), None, None, None,
            "Enable Displays & hardware brightness tray icon, flyout, Night Light & Keep Screen On",
            "Включить иконку и шторку «Экраны» (яркость мониторов, Ночной свет и «Не гасить экран»)"),
        spec("displays_link_all", "bool", "display_brightness", json!(d.displays_link_all), None, None, None,
            "Link all monitors brightness sliders together while preserving relative offsets",
            "Связать яркость всех мониторов вместе с сохранением разницы между ними"),
        spec("displays_wheel_step", "u8", "display_brightness", json!(d.displays_wheel_step), Some(1), Some(25), None,
            "Brightness step per mouse wheel notch over the Displays icon (1..25)",
            "Шаг яркости за щелчок колёсика над иконкой «Экраны» (1..25)"),
        spec("mini_monitor_mode", "enum", "mini_monitor", json!(d.mini_monitor_mode), None, None,
            Some(vec!["off", "primary", "secondary", "all"]),
            "Where to show the taskbar Network/CPU/RAM mini-monitor (off by default = 0 threads)",
            "На каких мониторах показывать мини-монитор сети/CPU/RAM (выкл по умолчанию = 0 потоков)"),
        spec("mini_monitor_show_net", "bool", "mini_monitor", json!(d.mini_monitor_show_net), None, None, None,
            "Show live download/upload network speed in mini-monitor (VPN/virtual adapters filtered)",
            "Показывать скорость сети (скачивание/отдача) в мини-мониторе без удвоения через VPN"),
        spec("mini_monitor_show_cpu", "bool", "mini_monitor", json!(d.mini_monitor_show_cpu), None, None, None,
            "Show CPU utilization percentage in mini-monitor",
            "Показывать загрузку процессора (CPU) в мини-мониторе"),
        spec("mini_monitor_show_ram", "bool", "mini_monitor", json!(d.mini_monitor_show_ram), None, None, None,
            "Show RAM utilization percentage in mini-monitor",
            "Показывать загрузку оперативной памяти (RAM) в мини-мониторе"),
        spec("smart_autohide_mode", "enum", "smart_autohide", json!(d.smart_autohide_mode), None, None,
            Some(vec!["off", "smart", "maximized"]),
            "Per-monitor smart taskbar auto-hide mode: off (0 load), smart (maximized/snapped/touching windows), or maximized (maximized/snapped only)",
            "Умное автоскрытие панели по каждому монитору: off (0 нагрузки), smart (развёрнутые и касающиеся окна), maximized (только развёрнутые и прилипшие)"),
        spec("minimize_to_tray_mode", "enum", "minimize_to_tray", json!(d.minimize_to_tray_mode), None, None,
            Some(vec!["off", "hide", "keep_alt_tab"]),
            "Minimize any window to ^ tray drawer: hide (full hide + 4-tier auto-recovery), keep_alt_tab (unlosable: stays in Alt+Tab), or off",
            "Сворачивание окон в шторку ^: hide (полное скрытие + 4-уровневый авто-возврат), keep_alt_tab (остаётся в Alt+Tab), или off"),
        spec("window_actions_enabled", "bool", "window_actions", json!(d.window_actions_enabled), None, None, None,
            "Enable Always on Top pinning (with zero-idle recovery guard) and Move to another monitor in menus & previews",
            "Включить закрепление окон поверх всех (с авто-восстановлением) и перенос на другой монитор в меню и превью"),
        spec("mic_control_enabled", "bool", "mic_and_battery", json!(d.mic_control_enabled), None, None, None,
            "Show microphone mute, slider, and live voice meter in Volume & Mixer flyouts",
            "Показывать кнопку мьюта, ползунок и уровень микрофона в окне звука и микшере"),
        spec("mic_mute_all", "bool", "mic_and_battery", json!(d.mic_mute_all), None, None, None,
            "Mute all active microphones together instead of only the default microphone",
            "Выключать сразу все активные микрофоны вместо только основного"),
        spec("mic_hotkey", "string", "mic_and_battery", json!(d.mic_hotkey), None, None, None,
            "Optional global hotkey to mute/unmute microphone (e.g. Ctrl+Alt+M, F9; empty = off)",
            "Глобальная горячая клавиша выключения микрофона (например Ctrl+Alt+M, F9; пусто = выкл)"),
        spec("bt_battery_enabled", "bool", "mic_and_battery", json!(d.bt_battery_enabled), None, None, None,
            "Show Bluetooth headphones/mouse and Windows HID battery levels in Volume & Mixer",
            "Показывать заряд Bluetooth-наушников, мыши и стандартных беспроводных устройств"),
        spec("media_controls_enabled", "bool", "media_and_sleep", json!(d.media_controls_enabled), None, None, None,
            "Show compact Now Playing mini-player strip in Volume flyout (0 load when closed)",
            "Показывать компактный мини-плеер текущего трека/видео в окне звука (0 нагрузки при закрытом окне)"),
        spec("sleep_timer_enabled", "bool", "media_and_sleep", json!(d.sleep_timer_enabled), None, None, None,
            "Show Sleep Timer card (15/30/60 min gradual fade out) in Volume Mixer",
            "Показывать таймер сна (15/30/60 мин с плавным затуханием звука) в микшере"),
        spec("sleep_timer_pause_media", "bool", "media_and_sleep", json!(d.sleep_timer_pause_media), None, None, None,
            "Pause actively playing media sessions when Sleep Timer finishes",
            "Ставить играющие плееры на паузу по окончании таймера сна"),
        spec("sleep_timer_restore_volume", "bool", "media_and_sleep", json!(d.sleep_timer_restore_volume), None, None, None,
            "Restore original system volume after Sleep Timer pauses media or is canceled",
            "Возвращать исходную громкость после паузы плеера или отмены таймера сна"),
        spec("sleep_timer_fade_secs", "u32", "media_and_sleep", json!(d.sleep_timer_fade_secs), Some(15), Some(600), None,
            "Duration of gradual volume fade-out at the end of Sleep Timer in seconds (15..600)",
            "Длительность плавного затухания громкости перед концом таймера сна в секундах (15..600)"),
        spec("wheel_volume_mode", "enum", "wheel_and_middle_click", json!(d.wheel_volume_mode), None, None,
            Some(vec!["volume_icon", "taskbar_empty", "off"]),
            "Mouse wheel volume control area: volume_icon (default), taskbar_empty (volume icon + empty taskbar), or off",
            "Где работает колёсико громкости: volume_icon (значок звука), taskbar_empty (значок и пустая панель) или off (выкл)"),
        spec("wheel_volume_step", "u8", "wheel_and_middle_click", json!(d.wheel_volume_step), Some(1), Some(10), None,
            "Volume step per mouse wheel notch above 10% (1..10; automatically 1% at or below 10%)",
            "Шаг громкости за щелчок колёсика выше 10% (1..10; до 10% автоматически шаг 1%)"),
        spec("middle_click_mute_volume", "bool", "wheel_and_middle_click", json!(d.middle_click_mute_volume), None, None, None,
            "Middle-click on the taskbar volume icon to mute/unmute system sound",
            "Средний клик по значку звука на панели задач для быстрого выключения/включения звука"),
        spec("middle_click_close_preview", "bool", "wheel_and_middle_click", json!(d.middle_click_close_preview), None, None, None,
            "Middle-click on a window preview card to close that window",
            "Средний клик по карточке превью окна для закрытия этого окна"),
        spec("flyout_clock", "bool", "flyout_clock", json!(d.flyout_clock), None, None, None,
            "Enable custom Liquid Glass Clock & Calendar flyout",
            "Включить свои часы и календарь"),
        spec("flyout_network", "bool", "flyout_network", json!(d.flyout_network), None, None, None,
            "Enable custom Liquid Glass Network flyout",
            "Включить своё окно сети"),
        spec("flyout_tray_overflow", "bool", "flyout_tray_overflow", json!(d.flyout_tray_overflow), None, None, None,
            "Enable custom hidden tray icons (^) flyout",
            "Включить свою шторку скрытых значков (^)"),
        spec("flyout_language", "bool", "flyout_language", json!(d.flyout_language), None, None, None,
            "Enable custom keyboard layout switcher flyout",
            "Включить свой переключатель раскладки"),
        spec("flyout_start", "bool", "flyout_start", json!(d.flyout_start), None, None, None,
            "Enable custom Start menu and background file/app search",
            "Включить свой «Пуск» и фоновый поиск"),
        spec("flyout_previews", "bool", "flyout_previews", json!(d.flyout_previews), None, None, None,
            "Enable custom live window hover previews",
            "Включить свои живые превью окон при наведении"),
        spec("flyout_rounding", "i32", "core", json!(d.flyout_rounding), Some(0), Some(32), None,
            "Corner radius for custom flyouts in pixels (0..32)",
            "Скругление углов всплывающих окон в пикселях (0..32)"),
        spec("flyout_preview_delay_ms", "u32", "flyout_previews", json!(d.flyout_preview_delay_ms), Some(0), Some(1000), None,
            "Hover delay before showing window previews (0..1000 ms)",
            "Задержка перед показом превью окон (0..1000 мс)"),
        spec("start_apps_view", "enum", "flyout_start", json!(d.start_apps_view), None, None,
            Some(vec!["all", "frequent", "recent", "folders", "shortcuts", "system"]),
            "Default app list category inside custom Start menu",
            "Вкладка списка приложений по умолчанию в «Пуске»"),
        spec("start_apps_sort", "enum", "flyout_start", json!(d.start_apps_sort), None, None,
            Some(vec!["az", "za", "freq"]),
            "Default app sort order inside custom Start menu",
            "Сортировка приложений в «Пуске»"),
    ]
}

#[allow(clippy::too_many_arguments)]
fn spec(
    key: &'static str,
    value_type: &'static str,
    module: &'static str,
    default: Value,
    min: Option<i64>,
    max: Option<i64>,
    allowed: Option<Vec<&'static str>>,
    description_en: &'static str,
    description_ru: &'static str,
) -> ConfigFieldSpec {
    ConfigFieldSpec {
        key,
        value_type,
        module,
        default,
        min,
        max,
        allowed,
        description_en,
        description_ru,
    }
}

fn handle_schema(wants_json: bool) -> i32 {
    let fields = config_schema();
    if wants_json {
        let payload = json!({
            "schema_version": 1,
            "app_version": APP_VERSION,
            "commands": [
                "--status [--json]",
                "--schema [--json]",
                "--get [key] [--json]",
                "--set <key>=<value> [...] [--json]",
                "--recheck-os [--json]",
                "--open-flyout <volume|mixer|displays|clock|network|start|language|tray_overflow|close>",
                "--displays [--json]",
                "--set-brightness <0..100|1=N>",
                "--keep-awake <off|30m|1h|2h|on>",
                "--daemon",
                "--ui",
                "--stop",
                "--version [--json]",
                "--help"
            ],
            "fields": fields,
            "modules": modules::describe_modules(&Config::default(), false),
        });
        print_json(&payload);
    } else {
        println!("TaskbarFlow {APP_VERSION} config schema ({} settings):", fields.len());
        for f in &fields {
            let constraint = if let Some(allowed) = &f.allowed {
                format!(" [{}]", allowed.join("|"))
            } else if let (Some(lo), Some(hi)) = (f.min, f.max) {
                format!(" [{lo}..{hi}]")
            } else {
                String::new()
            };
            println!(
                "  {:<30} {:<8}{} — {}",
                f.key, f.value_type, constraint, f.description_en
            );
        }
    }
    0
}

fn handle_get(args: &[String], config_path: &Path, wants_json: bool) -> i32 {
    let cfg = Config::load_or_default(config_path);
    let Ok(val) = serde_json::to_value(&cfg) else {
        return 1;
    };
    let Some(map) = val.as_object() else {
        return 1;
    };

    let key = args
        .iter()
        .skip(1)
        .find(|a| !a.starts_with('-'))
        .map(String::as_str);

    if let Some(k) = key {
        if let Some(v) = map.get(k) {
            if wants_json {
                print_json(&json!({ "ok": true, "key": k, "value": v }));
            } else {
                println!("{} = {}", k, format_plain_value(v));
            }
            0
        } else {
            let hint = suggest_key(k);
            if wants_json {
                print_json(&json!({
                    "ok": false,
                    "error": format!("unknown config key '{k}'"),
                    "suggestion": hint,
                }));
            } else if let Some(s) = hint {
                eprintln!("Error: unknown config key '{k}'. Did you mean '{s}'?");
            } else {
                eprintln!("Error: unknown config key '{k}'. Run --schema to list all keys.");
            }
            2
        }
    } else if wants_json {
        print_json(&val);
        0
    } else {
        for (k, v) in map {
            println!("{k} = {}", format_plain_value(v));
        }
        0
    }
}

fn handle_set(args: &[String], config_path: &Path, wants_json: bool) -> i32 {
    let pairs: Vec<&str> = args
        .iter()
        .skip(1)
        .filter(|a| *a != "--set" && *a != "--json")
        .map(String::as_str)
        .collect();

    if pairs.is_empty() {
        let msg = "missing key=value pairs. Example: TaskbarFlow.exe --set taskbar_style=liquid_glass";
        if wants_json {
            print_json(&json!({ "ok": false, "error": msg }));
        } else {
            eprintln!("Error: {msg}");
        }
        return 2;
    }

    let mut cfg = Config::load_or_default(config_path);
    let mut applied = serde_json::Map::new();

    for pair in pairs {
        let Some((key, raw_val)) = pair.split_once('=') else {
            let msg = format!("expected key=value, got '{pair}'");
            if wants_json {
                print_json(&json!({ "ok": false, "error": msg }));
            } else {
                eprintln!("Error: {msg}");
            }
            return 2;
        };
        let key = key.trim();
        let raw_val = raw_val.trim();
        if let Err(err) = apply_single_setting(&mut cfg, key, raw_val) {
            let is_unknown = config_schema().iter().all(|f| f.key != key);
            let hint = if is_unknown { suggest_key(key) } else { None };
            if wants_json {
                print_json(&json!({
                    "ok": false,
                    "key": key,
                    "error": err,
                    "suggestion": hint,
                }));
            } else {
                eprintln!("Error setting '{key}': {err}");
                if let Some(s) = hint {
                    eprintln!("Hint: did you mean '{s}'?");
                }
            }
            return 2;
        }
        if let Ok(Value::Object(map)) = serde_json::to_value(&cfg)
            && let Some(v) = map.get(key)
        {
            applied.insert(key.to_string(), v.clone());
        }
    }

    cfg.sanitize();
    if let Err(e) = cfg.save(config_path) {
        let msg = format!("failed to save {}: {e}", config_path.display());
        if wants_json {
            print_json(&json!({ "ok": false, "error": msg }));
        } else {
            eprintln!("Error: {msg}");
        }
        return 1;
    }

    let daemon_running = ipc_tray::find_daemon_hwnd().is_some();
    let applied_live = daemon_running && ipc_tray::send_ipc(&IpcRequest::ApplyConfig { config: cfg });

    if wants_json {
        print_json(&json!({
            "ok": true,
            "saved": config_path.to_string_lossy(),
            "applied_live": applied_live,
            "changes": applied,
        }));
    } else {
        println!(
            "Saved {} ({} setting(s), live apply: {})",
            config_path.display(),
            applied.len(),
            if applied_live { "yes" } else { "daemon stopped" }
        );
    }
    0
}

pub fn apply_single_setting(cfg: &mut Config, key: &str, raw: &str) -> Result<(), String> {
    match key {
        "paused" => cfg.paused = parse_bool(raw)?,
        "dont_center" => cfg.dont_center = parse_bool(raw)?,
        "center_primary_only" => cfg.center_primary_only = parse_bool(raw)?,
        "center_secondary_only" => cfg.center_secondary_only = parse_bool(raw)?,
        "center_in_between" => cfg.center_in_between = parse_bool(raw)?,
        "primary_offset" => cfg.primary_offset = parse_i32_range(raw, -1500, 1500)?,
        "secondary_offset" => cfg.secondary_offset = parse_i32_range(raw, -1500, 1500)?,
        "revert_beyond_tray" => cfg.revert_beyond_tray = parse_bool(raw)?,
        "fix_toolbars_on_tray_change" => cfg.fix_toolbars_on_tray_change = parse_bool(raw)?,
        "animation_style" => {
            if raw.is_empty() {
                return Err("must be a non-empty easing name".to_string());
            }
            cfg.animation_style = raw.to_ascii_lowercase();
        }
        "animation_speed_ms" => cfg.animation_speed_ms = parse_u32_range(raw, 1, 3000)?,
        "on_battery_animation_style" => {
            if raw.is_empty() {
                return Err("must be a non-empty easing name".to_string());
            }
            cfg.on_battery_animation_style = raw.to_ascii_lowercase();
        }
        "custom_curve" => {
            let pts: Vec<[f64; 2]> = serde_json::from_str(raw)
                .map_err(|e| format!("invalid JSON curve [[x,y],...]: {e}"))?;
            cfg.custom_curve = pts;
        }
        "refresh_rate_ms" => cfg.refresh_rate_ms = parse_u32_range(raw, 50, 2000)?,
        "on_battery_refresh_ms" => cfg.on_battery_refresh_ms = parse_u32_range(raw, 50, 4000)?,
        "taskbar_style" => cfg.taskbar_style = parse_style(raw)?,
        "style_color" => cfg.style_color = parse_rgba(raw)?,
        "default_style_on_maximized" => cfg.default_style_on_maximized = parse_bool(raw)?,
        "maximized_style" => cfg.maximized_style = parse_style(raw)?,
        "primary_opacity" => cfg.primary_opacity = parse_u8_range(raw, 10, 100)?,
        "secondary_opacity" => cfg.secondary_opacity = parse_u8_range(raw, 10, 100)?,
        "taskbar_rounding" => cfg.taskbar_rounding = parse_i32_range(raw, 0, 48)?,
        "taskbar_segments" => cfg.taskbar_segments = parse_bool(raw)?,
        "glass_refraction" => cfg.glass_refraction = parse_u8_range(raw, 0, 40)?,
        "glass_dispersion" => cfg.glass_dispersion = parse_u8_range(raw, 0, 15)?,
        "glass_blur" => cfg.glass_blur = parse_u8_range(raw, 0, 12)?,
        "glass_specular" => cfg.glass_specular = parse_u8_range(raw, 0, 100)?,
        "glass_fps" => {
            let v: u32 = raw
                .parse()
                .map_err(|_| "expected integer: 0 (Eco), 1 (Static), or 5..360".to_string())?;
            if v != 0 && v != 1 && !(5..=360).contains(&v) {
                return Err("allowed values: 0 (Eco), 1 (Static), or 5..360".to_string());
            }
            cfg.glass_fps = v;
        }
        "hide_primary_start" => cfg.hide_primary_start = parse_bool(raw)?,
        "hide_secondary_start" => cfg.hide_secondary_start = parse_bool(raw)?,
        "hide_primary_tray" => cfg.hide_primary_tray = parse_bool(raw)?,
        "hide_secondary_tray" => cfg.hide_secondary_tray = parse_bool(raw)?,
        "mirror_tray_to_secondary" => cfg.mirror_tray_to_secondary = parse_bool(raw)?,
        "pause_on_fullscreen" => cfg.pause_on_fullscreen = parse_bool(raw)?,
        "skip_resolutions" => {
            if raw.is_empty() || raw == "[]" {
                cfg.skip_resolutions.clear();
            } else {
                let mut list = Vec::new();
                for part in raw.trim_matches(['[', ']']).split(',') {
                    let p = part.trim();
                    if p.is_empty() {
                        continue;
                    }
                    let w: i32 = p
                        .parse()
                        .map_err(|_| format!("invalid monitor width '{p}'"))?;
                    if w <= 0 {
                        return Err(format!("monitor width must be > 0, got {w}"));
                    }
                    list.push(w);
                }
                cfg.skip_resolutions = list;
            }
        }
        "show_tray_icon" => cfg.show_tray_icon = parse_bool(raw)?,
        "startup_delay_sec" => cfg.startup_delay_sec = parse_u32_range(raw, 0, 60)?,
        "ui_theme" => {
            cfg.ui_theme = match raw.to_ascii_lowercase().as_str() {
                "dark" => UiTheme::Dark,
                "light" => UiTheme::Light,
                _ => return Err("allowed values: dark, light".to_string()),
            };
        }
        "ui_lang" => {
            let v = raw.to_ascii_lowercase();
            if v != "en" && v != "ru" {
                return Err("allowed values: en, ru".to_string());
            }
            cfg.ui_lang = v;
        }
        "night_light_enabled" => cfg.night_light_enabled = parse_bool(raw)?,
        "night_light_warmth" => cfg.night_light_warmth = parse_u32_range(raw, 0, 100)?,
        "night_light_brightness" => cfg.night_light_brightness = parse_u32_range(raw, 40, 100)?,
        "flyout_volume" => cfg.flyout_volume = parse_bool(raw)?,
        "flyout_mixer" => cfg.flyout_mixer = parse_bool(raw)?,
        "flyout_displays" => cfg.flyout_displays = parse_bool(raw)?,
        "displays_link_all" => cfg.displays_link_all = parse_bool(raw)?,
        "displays_wheel_step" => cfg.displays_wheel_step = parse_u32_range(raw, 1, 25)? as u8,
        "mic_control_enabled" => cfg.mic_control_enabled = parse_bool(raw)?,
        "mic_mute_all" => cfg.mic_mute_all = parse_bool(raw)?,
        "mic_hotkey" => {
            cfg.mic_hotkey = crate::flyouts::mic::normalize_hotkey_or_empty(raw)?;
        }
        "bt_battery_enabled" => cfg.bt_battery_enabled = parse_bool(raw)?,
        "media_controls_enabled" => cfg.media_controls_enabled = parse_bool(raw)?,
        "sleep_timer_enabled" => cfg.sleep_timer_enabled = parse_bool(raw)?,
        "sleep_timer_pause_media" => cfg.sleep_timer_pause_media = parse_bool(raw)?,
        "sleep_timer_restore_volume" => cfg.sleep_timer_restore_volume = parse_bool(raw)?,
        "sleep_timer_fade_secs" => cfg.sleep_timer_fade_secs = parse_u32_range(raw, 15, 600)?,
        "wheel_volume_mode" => {
            let v = raw.to_ascii_lowercase();
            if !matches!(v.as_str(), "volume_icon" | "taskbar_empty" | "off") {
                return Err("allowed values: volume_icon, taskbar_empty, off".to_string());
            }
            cfg.wheel_volume_mode = v;
        }
        "wheel_volume_step" => cfg.wheel_volume_step = parse_u32_range(raw, 1, 10)? as u8,
        "middle_click_mute_volume" => cfg.middle_click_mute_volume = parse_bool(raw)?,
        "middle_click_close_preview" => cfg.middle_click_close_preview = parse_bool(raw)?,
        "flyout_clock" => cfg.flyout_clock = parse_bool(raw)?,
        "flyout_network" => cfg.flyout_network = parse_bool(raw)?,
        "flyout_tray_overflow" => cfg.flyout_tray_overflow = parse_bool(raw)?,
        "flyout_language" => cfg.flyout_language = parse_bool(raw)?,
        "flyout_start" => cfg.flyout_start = parse_bool(raw)?,
        "flyout_previews" => cfg.flyout_previews = parse_bool(raw)?,
        "flyout_rounding" => cfg.flyout_rounding = parse_i32_range(raw, 0, 32)?,
        "flyout_preview_delay_ms" => cfg.flyout_preview_delay_ms = parse_u32_range(raw, 0, 1000)?,
        "start_apps_view" => {
            let v = raw.to_ascii_lowercase();
            if !matches!(
                v.as_str(),
                "all" | "frequent" | "recent" | "folders" | "shortcuts" | "system"
            ) {
                return Err(
                    "allowed values: all, frequent, recent, folders, shortcuts, system".to_string(),
                );
            }
            cfg.start_apps_view = v;
        }
        "start_apps_sort" => {
            let v = raw.to_ascii_lowercase();
            if !matches!(v.as_str(), "az" | "za" | "freq") {
                return Err("allowed values: az, za, freq".to_string());
            }
            cfg.start_apps_sort = v;
        }
        "mini_monitor_mode" => {
            let v = raw.to_ascii_lowercase();
            if !matches!(v.as_str(), "off" | "primary" | "secondary" | "all") {
                return Err("allowed values: off, primary, secondary, all".to_string());
            }
            cfg.mini_monitor_mode = v;
        }
        "mini_monitor_show_net" => cfg.mini_monitor_show_net = parse_bool(raw)?,
        "mini_monitor_show_cpu" => cfg.mini_monitor_show_cpu = parse_bool(raw)?,
        "mini_monitor_show_ram" => cfg.mini_monitor_show_ram = parse_bool(raw)?,
        "smart_autohide_mode" => {
            let v = raw.to_ascii_lowercase();
            if !matches!(v.as_str(), "off" | "smart" | "maximized") {
                return Err("allowed values: off, smart, maximized".to_string());
            }
            cfg.smart_autohide_mode = v;
        }
        "minimize_to_tray_mode" => {
            let v = raw.to_ascii_lowercase();
            if !matches!(v.as_str(), "off" | "hide" | "keep_alt_tab") {
                return Err("allowed values: off, hide, keep_alt_tab".to_string());
            }
            cfg.minimize_to_tray_mode = v;
        }
        "window_actions_enabled" => cfg.window_actions_enabled = parse_bool(raw)?,
        _ => {
            return Err(format!(
                "unknown setting '{key}'. Run TaskbarFlow.exe --schema --json to list valid keys"
            ));
        }
    }
    Ok(())
}

fn parse_bool(raw: &str) -> Result<bool, String> {
    match raw.to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Ok(true),
        "false" | "0" | "no" | "off" => Ok(false),
        _ => Err("expected boolean (true|false|1|0|on|off)".to_string()),
    }
}

fn parse_i32_range(raw: &str, min: i32, max: i32) -> Result<i32, String> {
    let v: i32 = raw
        .parse()
        .map_err(|_| format!("expected integer in [{min}..{max}]"))?;
    if !(min..=max).contains(&v) {
        return Err(format!("value {v} out of range [{min}..{max}]"));
    }
    Ok(v)
}

fn parse_u32_range(raw: &str, min: u32, max: u32) -> Result<u32, String> {
    let v: u32 = raw
        .parse()
        .map_err(|_| format!("expected integer in [{min}..{max}]"))?;
    if !(min..=max).contains(&v) {
        return Err(format!("value {v} out of range [{min}..{max}]"));
    }
    Ok(v)
}

fn handle_displays_info(config_path: &Path, wants_json: bool) -> i32 {
    let cfg = Config::load_or_default(config_path);
    let monitors = crate::flyouts::brightness::probe_all_monitors();
    let awake = crate::flyouts::brightness::keep_awake_status_from_daemon();
    let snap = crate::display_mgr::query_displays();
    if wants_json {
        print_json(&json!({
            "ok": true,
            "topology": snap.topology,
            "flyout_displays": cfg.flyout_displays,
            "displays_link_all": cfg.displays_link_all,
            "night_light": {
                "enabled": cfg.night_light_enabled,
                "warmth": cfg.night_light_warmth,
            },
            "keep_awake": awake,
            "monitors": monitors,
        }));
    } else {
        println!("Topology: {} | Night Light: {} ({}%)", snap.topology, cfg.night_light_enabled, cfg.night_light_warmth);
        for (i, m) in monitors.iter().enumerate() {
            println!("  [{}] {} ({}) — {}% ({:?})", i + 1, m.friendly_name, m.device_name, m.brightness, m.backend);
        }
    }
    0
}

fn handle_set_brightness(args: &[String], wants_json: bool) -> i32 {
    let Some(spec) = args.iter().skip(1).find(|a| !a.starts_with("--")) else {
        eprintln!("Usage: TaskbarFlow.exe --set-brightness <0..100|1=50|all=60>");
        return 2;
    };
    let monitors = crate::flyouts::brightness::probe_all_monitors();
    if monitors.is_empty() {
        eprintln!("No active monitors found.");
        return 1;
    }
    let (target_idx, pct) = if let Some((lhs, rhs)) = spec.split_once('=') {
        let Ok(v) = rhs.trim().parse::<u8>() else {
            eprintln!("Invalid brightness value (expected 0..100): {spec}");
            return 2;
        };
        if v > 100 {
            eprintln!("Brightness out of range 0..100: {v}");
            return 2;
        }
        let l = lhs.trim().to_ascii_lowercase();
        if l == "all" || l == "*" {
            (None, v)
        } else if let Ok(idx) = l.parse::<usize>()
            && idx >= 1
            && idx <= monitors.len()
        {
            (Some(idx - 1), v)
        } else {
            eprintln!("Invalid monitor index '{lhs}' (1..={})", monitors.len());
            return 2;
        }
    } else if let Ok(v) = spec.trim().parse::<u8>()
        && v <= 100
    {
        (None, v)
    } else {
        eprintln!("Invalid brightness spec (expected 0..100 or 1=50): {spec}");
        return 2;
    };

    let mut updated = Vec::new();
    for (i, m) in monitors.iter().enumerate() {
        if target_idx.is_none() || target_idx == Some(i) {
            let ok = crate::flyouts::brightness::apply_monitor_brightness_sync(m, pct);
            updated.push(json!({
                "index": i + 1,
                "name": m.friendly_name,
                "backend": m.backend,
                "brightness": pct,
                "ok": ok,
            }));
        }
    }
    if wants_json {
        print_json(&json!({ "ok": true, "updated": updated }));
    } else {
        for u in &updated {
            println!("{} -> {}% (ok={})", u["name"], u["brightness"], u["ok"]);
        }
    }
    0
}

fn handle_keep_awake(args: &[String], wants_json: bool) -> i32 {
    let Some(spec) = args.iter().skip(1).find(|a| !a.starts_with("--")) else {
        eprintln!("Usage: TaskbarFlow.exe --keep-awake <off|30m|1h|2h|on>");
        return 2;
    };
    if let Err(err) = crate::flyouts::brightness::parse_keep_awake_spec(spec) {
        eprintln!("Invalid keep-awake spec '{spec}': {err}");
        return 2;
    }
    let delivered = ipc_tray::send_ipc(&IpcRequest::SetKeepAwake {
        spec: spec.to_string(),
    });
    if wants_json {
        print_json(&json!({ "ok": delivered, "spec": spec, "daemon_notified": delivered }));
    } else if delivered {
        println!("Keep screen on updated: {spec}");
    } else {
        eprintln!("TaskbarFlow daemon is not running.");
    }
    if delivered { 0 } else { 1 }
}

fn handle_mini_monitor_info(config_path: &Path, wants_json: bool) -> i32 {
    let cfg = Config::load_or_default(config_path);
    let snap = crate::mini_monitor::probe_once_for_cli();
    if wants_json {
        print_json(&json!({
            "ok": true,
            "mode": cfg.mini_monitor_mode,
            "show_net": cfg.mini_monitor_show_net,
            "show_cpu": cfg.mini_monitor_show_cpu,
            "show_ram": cfg.mini_monitor_show_ram,
            "metrics": snap,
        }));
    } else {
        let ru = cfg.ui_lang == "ru";
        println!(
            "Mini-Monitor: mode={} (net={}, cpu={}, ram={})",
            cfg.mini_monitor_mode,
            cfg.mini_monitor_show_net,
            cfg.mini_monitor_show_cpu,
            cfg.mini_monitor_show_ram
        );
        println!(
            "  Net: down={}  up={}  adapter={}",
            crate::mini_monitor::format_rate(snap.down_bps, false, ru),
            crate::mini_monitor::format_rate(snap.up_bps, false, ru),
            snap.adapter_name
        );
        println!(
            "  CPU: {:.0}% ({} cores, {})",
            snap.cpu_pct, snap.logical_cores, snap.cpu_name
        );
        println!(
            "  RAM: {}% ({:.1} / {:.1} GB used)",
            snap.ram_pct, snap.ram_used_gb, snap.ram_total_gb
        );
    }
    0
}

fn handle_smart_autohide_info(config_path: &Path, wants_json: bool) -> i32 {
    let cfg = Config::load_or_default(config_path);
    let monitors = crate::smart_autohide::probe_once_for_cli(&cfg.smart_autohide_mode);
    if wants_json {
        print_json(&json!({
            "ok": true,
            "mode": cfg.smart_autohide_mode,
            "monitors": monitors,
        }));
    } else {
        println!("Smart Auto-Hide: mode={}", cfg.smart_autohide_mode);
        for m in &monitors {
            println!(
                "  {} ({}): phase={:?}, work_area_expanded={}",
                m.name,
                if m.is_primary { "primary" } else { "secondary" },
                m.phase,
                m.work_area_expanded
            );
        }
    }
    0
}

fn handle_hidden_windows_info(config_path: &Path, wants_json: bool) -> i32 {
    let cfg = Config::load_or_default(config_path);
    let mut windows: Vec<crate::tray_minimize::HiddenWindowInfo> = Vec::new();
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        let path = std::path::PathBuf::from(local)
            .join("TaskbarFlow")
            .join("hidden_windows.json");
        if let Ok(text) = std::fs::read_to_string(path)
            && let Ok(parsed) =
                serde_json::from_str::<Vec<crate::tray_minimize::HiddenWindowInfo>>(&text)
        {
            windows = parsed;
        }
    }
    if wants_json {
        print_json(&json!({
            "ok": true,
            "mode": cfg.minimize_to_tray_mode,
            "count": windows.len(),
            "windows": windows,
        }));
    } else {
        println!(
            "Minimize to Tray: mode={}, hidden={}",
            cfg.minimize_to_tray_mode,
            windows.len()
        );
        for w in &windows {
            println!("  hwnd={} pid={} title={}", w.hwnd, w.owner_pid, w.title);
        }
    }
    0
}

fn parse_hwnd_arg(raw: &str) -> Result<isize, String> {
    let trimmed = raw.trim();
    if let Some(hex) = trimmed.strip_prefix("0x").or_else(|| trimmed.strip_prefix("0X")) {
        isize::from_str_radix(hex, 16).map_err(|_| format!("invalid hex HWND '{raw}'"))
    } else {
        trimmed
            .parse::<isize>()
            .map_err(|_| format!("invalid HWND '{raw}'"))
    }
}

fn handle_minimize_window(args: &[String], wants_json: bool) -> i32 {
    let Some(raw) = args.iter().skip(1).find(|a| !a.starts_with("--")) else {
        eprintln!("Usage: TaskbarFlow.exe --minimize-window <hwnd>");
        return 2;
    };
    let hwnd = match parse_hwnd_arg(raw) {
        Ok(h) if h != 0 => h,
        Ok(_) => {
            eprintln!("HWND must be non-zero");
            return 2;
        }
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let sent = ipc_tray::send_ipc(&ipc_tray::IpcRequest::MinimizeWindow { hwnd });
    if wants_json {
        print_json(&json!({ "ok": sent, "hwnd": hwnd }));
    } else if sent {
        println!("Sent minimize-to-tray request for HWND {hwnd}");
    } else {
        eprintln!("TaskbarFlow daemon is not running");
    }
    if sent { 0 } else { 1 }
}

fn handle_restore_hidden(args: &[String], wants_json: bool) -> i32 {
    let target = args
        .iter()
        .skip(1)
        .find(|a| !a.starts_with("--"))
        .map(String::as_str);
    let hwnd_opt = match target {
        None | Some("all") => None,
        Some(raw) => match parse_hwnd_arg(raw) {
            Ok(h) if h != 0 => Some(h),
            Ok(_) => {
                eprintln!("HWND must be non-zero");
                return 2;
            }
            Err(e) => {
                eprintln!("{e}");
                return 2;
            }
        },
    };
    let sent = ipc_tray::send_ipc(&ipc_tray::IpcRequest::RestoreHidden { hwnd: hwnd_opt });
    if sent {
        if wants_json {
            print_json(&json!({ "ok": true, "via": "daemon", "hwnd": hwnd_opt }));
        } else {
            println!("Restore request sent to TaskbarFlow daemon");
        }
        return 0;
    }
    // Fallback when daemon is not running: rescue orphaned windows directly!
    let restored = match hwnd_opt {
        Some(h) => usize::from(crate::tray_minimize::restore_window(
            windows::Win32::Foundation::HWND(h as *mut std::ffi::c_void),
        )),
        None => crate::tray_minimize::recover_orphaned_windows_on_startup(),
    };
    if wants_json {
        print_json(&json!({ "ok": true, "via": "direct_recovery", "restored": restored }));
    } else {
        println!("Recovered {restored} hidden window(s) directly");
    }
    0
}

#[derive(Clone, Copy)]
enum PinCliOp {
    Pin,
    Unpin,
    Toggle,
}

fn handle_pinned_windows_info(config_path: &Path, wants_json: bool) -> i32 {
    let cfg = Config::load_or_default(config_path);
    let windows = crate::window_actions::list_pinned_windows();
    let monitors = crate::window_actions::list_monitors();
    if wants_json {
        print_json(&json!({
            "ok": true,
            "enabled": cfg.window_actions_enabled,
            "count": windows.len(),
            "windows": windows,
            "monitors": monitors,
        }));
    } else {
        println!(
            "Window Actions: enabled={}, pinned={}, monitors={}",
            cfg.window_actions_enabled,
            windows.len(),
            monitors.len()
        );
        for w in &windows {
            println!(
                "  hwnd={} pid={} topmost={} title={}",
                w.hwnd, w.owner_pid, w.is_topmost_now, w.title
            );
        }
    }
    0
}

fn handle_pin_window_cmd(args: &[String], op: PinCliOp, wants_json: bool) -> i32 {
    let usage = match op {
        PinCliOp::Pin => "Usage: TaskbarFlow.exe --pin-window <hwnd>",
        PinCliOp::Unpin => "Usage: TaskbarFlow.exe --unpin-window <hwnd>",
        PinCliOp::Toggle => "Usage: TaskbarFlow.exe --toggle-pin <hwnd>",
    };
    let Some(raw) = args.iter().skip(1).find(|a| !a.starts_with("--")) else {
        eprintln!("{usage}");
        return 2;
    };
    let hwnd = match parse_hwnd_arg(raw) {
        Ok(h) if h != 0 => h,
        Ok(_) => {
            eprintln!("HWND must be non-zero");
            return 2;
        }
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let req = match op {
        PinCliOp::Pin => ipc_tray::IpcRequest::PinWindow { hwnd },
        PinCliOp::Unpin => ipc_tray::IpcRequest::UnpinWindow { hwnd },
        PinCliOp::Toggle => ipc_tray::IpcRequest::TogglePinWindow { hwnd },
    };
    let sent = ipc_tray::send_ipc(&req);
    if sent {
        // Give async SetWindowPos a brief moment to settle before inspecting live state.
        std::thread::sleep(std::time::Duration::from_millis(40));
        let pinned_now = crate::window_actions::is_window_pinned(hwnd);
        if wants_json {
            print_json(&json!({
                "ok": true,
                "via": "daemon",
                "hwnd": hwnd,
                "pinned": pinned_now,
            }));
        } else {
            println!("HWND {hwnd}: pinned={pinned_now} (via daemon)");
        }
        return 0;
    }
    // Fallback when daemon is stopped: allow direct unpin/pin for scripts.
    let res = match op {
        PinCliOp::Pin => crate::window_actions::pin_window(hwnd),
        PinCliOp::Unpin => crate::window_actions::unpin_window(hwnd),
        PinCliOp::Toggle => crate::window_actions::toggle_pin_window(hwnd),
    };
    if wants_json {
        print_json(&json!({
            "ok": matches!(res.outcome, crate::window_actions::PinOutcome::Pinned | crate::window_actions::PinOutcome::Unpinned),
            "via": "direct",
            "result": res,
        }));
    } else {
        println!("HWND {}: {:?} (direct)", res.hwnd, res.outcome);
    }
    if matches!(
        res.outcome,
        crate::window_actions::PinOutcome::Pinned | crate::window_actions::PinOutcome::Unpinned
    ) {
        0
    } else {
        1
    }
}

fn handle_move_window_cmd(args: &[String], wants_json: bool) -> i32 {
    let pos_args: Vec<&str> = args
        .iter()
        .skip(1)
        .filter(|a| !a.starts_with("--"))
        .map(String::as_str)
        .collect();
    let Some(&raw_hwnd) = pos_args.first() else {
        eprintln!("Usage: TaskbarFlow.exe --move-window <hwnd> [next|<monitor_index>]");
        return 2;
    };
    let hwnd = match parse_hwnd_arg(raw_hwnd) {
        Ok(h) if h != 0 => h,
        Ok(_) => {
            eprintln!("HWND must be non-zero");
            return 2;
        }
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let dest = match pos_args.get(1).copied() {
        None | Some("next") => crate::window_actions::MoveDestination::Next,
        Some(spec) => match spec.parse::<usize>() {
            Ok(idx) if idx >= 1 => crate::window_actions::MoveDestination::MonitorIndex(idx),
            _ => {
                eprintln!("Invalid monitor target '{spec}'. Expected 'next' or 1-based screen index");
                return 2;
            }
        },
    };
    let res = crate::window_actions::move_window_to_monitor(hwnd, dest);
    if wants_json {
        print_json(&res);
    } else if res.ok {
        println!(
            "Moved HWND {} from screen {} to screen {} ({})",
            res.hwnd, res.from_monitor, res.to_monitor, res.to_name
        );
    } else {
        eprintln!("Failed to move HWND {}: {}", res.hwnd, res.reason);
    }
    if res.ok { 0 } else { 1 }
}

fn parse_u8_range(raw: &str, min: u8, max: u8) -> Result<u8, String> {
    let v: u8 = raw
        .parse()
        .map_err(|_| format!("expected integer in [{min}..{max}]"))?;
    if !(min..=max).contains(&v) {
        return Err(format!("value {v} out of range [{min}..{max}]"));
    }
    Ok(v)
}

fn parse_style(raw: &str) -> Result<TaskbarStyleMode, String> {
    match raw.to_ascii_lowercase().as_str() {
        "default" | "0" => Ok(TaskbarStyleMode::Default),
        "transparent" | "1" => Ok(TaskbarStyleMode::Transparent),
        "blur" | "2" => Ok(TaskbarStyleMode::Blur),
        "acrylic" | "3" => Ok(TaskbarStyleMode::Acrylic),
        "transparent_gradient" | "gradient" | "4" => Ok(TaskbarStyleMode::TransparentGradient),
        "opaque" | "solid" | "5" => Ok(TaskbarStyleMode::Opaque),
        "liquid_glass" | "glass" | "6" => Ok(TaskbarStyleMode::LiquidGlass),
        _ => Err(
            "allowed values: default, transparent, blur, acrylic, transparent_gradient, opaque, liquid_glass"
                .to_string(),
        ),
    }
}

fn parse_rgba(raw: &str) -> Result<RgbaColor, String> {
    if let Some(hex) = raw.strip_prefix('#') {
        if hex.len() == 6 || hex.len() == 8 {
            let r = u8::from_str_radix(&hex[0..2], 16).map_err(|_| "invalid hex color")?;
            let g = u8::from_str_radix(&hex[2..4], 16).map_err(|_| "invalid hex color")?;
            let b = u8::from_str_radix(&hex[4..6], 16).map_err(|_| "invalid hex color")?;
            let a = if hex.len() == 8 {
                u8::from_str_radix(&hex[6..8], 16).map_err(|_| "invalid hex color")?
            } else {
                255
            };
            return Ok(RgbaColor { r, g, b, a });
        }
        return Err("expected #RRGGBB or #RRGGBBAA".to_string());
    }
    let parts: Vec<&str> = raw.split([',', ';']).map(str::trim).collect();
    if parts.len() == 4 {
        let r = parts[0].parse::<u8>().map_err(|_| "invalid R byte (0..255)")?;
        let g = parts[1].parse::<u8>().map_err(|_| "invalid G byte (0..255)")?;
        let b = parts[2].parse::<u8>().map_err(|_| "invalid B byte (0..255)")?;
        let a = parts[3].parse::<u8>().map_err(|_| "invalid A byte (0..255)")?;
        return Ok(RgbaColor { r, g, b, a });
    }
    Err("expected r,g,b,a (0..255) or #RRGGBB/#RRGGBBAA".to_string())
}

fn format_plain_value(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn suggest_key(unknown: &str) -> Option<&'static str> {
    let needle = unknown.to_ascii_lowercase();
    let schema = config_schema();
    schema
        .iter()
        .find(|f| f.key.contains(&needle) || needle.contains(f.key))
        .map(|f| f.key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn schema_covers_every_config_field_exactly_once() {
        let cfg_val = serde_json::to_value(Config::default()).expect("serialize default config");
        let cfg_keys: BTreeSet<String> = cfg_val
            .as_object()
            .expect("config object")
            .keys()
            .cloned()
            .collect();

        let schema = config_schema();
        let schema_keys: BTreeSet<String> = schema.iter().map(|s| s.key.to_string()).collect();

        assert_eq!(
            schema.len(),
            schema_keys.len(),
            "duplicate keys found in config_schema()"
        );
        assert_eq!(
            cfg_keys, schema_keys,
            "config_schema() drifted from Config struct fields"
        );
    }

    #[test]
    fn apply_single_setting_validates_types_enums_and_bounds() {
        let mut cfg = Config::default();

        apply_single_setting(&mut cfg, "taskbar_style", "liquid_glass").unwrap();
        assert_eq!(cfg.taskbar_style, TaskbarStyleMode::LiquidGlass);

        apply_single_setting(&mut cfg, "style_color", "#11223380").unwrap();
        assert_eq!(
            cfg.style_color,
            RgbaColor {
                r: 0x11,
                g: 0x22,
                b: 0x33,
                a: 0x80
            }
        );

        apply_single_setting(&mut cfg, "mirror_tray_to_secondary", "on").unwrap();
        assert!(cfg.mirror_tray_to_secondary);

        apply_single_setting(&mut cfg, "mini_monitor_mode", "all").unwrap();
        assert_eq!(cfg.mini_monitor_mode, "all");
        assert!(apply_single_setting(&mut cfg, "mini_monitor_mode", "third").is_err());

        apply_single_setting(&mut cfg, "smart_autohide_mode", "smart").unwrap();
        assert_eq!(cfg.smart_autohide_mode, "smart");
        apply_single_setting(&mut cfg, "smart_autohide_mode", "maximized").unwrap();
        assert_eq!(cfg.smart_autohide_mode, "maximized");
        assert!(apply_single_setting(&mut cfg, "smart_autohide_mode", "always").is_err());

        apply_single_setting(&mut cfg, "minimize_to_tray_mode", "hide").unwrap();
        assert_eq!(cfg.minimize_to_tray_mode, "hide");
        apply_single_setting(&mut cfg, "minimize_to_tray_mode", "keep_alt_tab").unwrap();
        assert_eq!(cfg.minimize_to_tray_mode, "keep_alt_tab");
        apply_single_setting(&mut cfg, "minimize_to_tray_mode", "off").unwrap();
        assert_eq!(cfg.minimize_to_tray_mode, "off");
        assert!(apply_single_setting(&mut cfg, "minimize_to_tray_mode", "magic").is_err());

        apply_single_setting(&mut cfg, "window_actions_enabled", "false").unwrap();
        assert!(!cfg.window_actions_enabled);
        apply_single_setting(&mut cfg, "window_actions_enabled", "true").unwrap();
        assert!(cfg.window_actions_enabled);
        assert!(apply_single_setting(&mut cfg, "window_actions_enabled", "maybe").is_err());

        apply_single_setting(&mut cfg, "skip_resolutions", "1920, 2560").unwrap();
        assert_eq!(cfg.skip_resolutions, vec![1920, 2560]);

        apply_single_setting(&mut cfg, "glass_fps", "0").unwrap();
        assert_eq!(cfg.glass_fps, 0);
        assert!(apply_single_setting(&mut cfg, "glass_fps", "3").is_err());
        assert!(apply_single_setting(&mut cfg, "primary_opacity", "5").is_err());
        assert!(apply_single_setting(&mut cfg, "ui_theme", "rainbow").is_err());
        assert!(apply_single_setting(&mut cfg, "unknown_key", "1").is_err());
    }

    #[test]
    fn write_line_safe_ignores_closed_pipe_errors() {
        struct BrokenPipeWriter;
        impl Write for BrokenPipeWriter {
            fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::from_raw_os_error(109))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Err(std::io::Error::from_raw_os_error(232))
            }
        }

        let mut w = BrokenPipeWriter;
        write_line_safe(&mut w, format_args!("status={}", "ok"));
    }
}
