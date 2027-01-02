use crate::config::{Config, UiTheme};
use crate::display_mgr;
use crate::easings::ALL_EASINGS;
use crate::ipc_tray::{self, IpcRequest};
use crate::win32_api;
use serde::Deserialize;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;
use tao::dpi::LogicalSize;
use tao::event::{Event, StartCause, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tao::platform::windows::WindowExtWindows;
use tao::window::WindowBuilder;
use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HWND};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowW, SW_RESTORE, SetForegroundWindow, ShowWindow,
};
use windows::core::PCWSTR;
use wry::{WebContext, WebViewBuilder};

const UI_HTML: &str = include_str!("../ui/index.html");
const UI_MUTEX_NAME: PCWSTR = windows::core::w!("Local\\TaskbarFlow_UI_SingleInstance");

#[derive(Debug)]
enum UiUserEvent {
    Ipc(String),
    PollTelemetry,
    RevealFallback,
    DisplaysLoaded(String),
    PreviewAssetsLoaded(String),
    PendingDisplayRevert(String),
    ActionResult { ok: bool, message: String },
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum UiMessage {
    Ready,
    Shown,
    DragWindow,
    MinimizeWindow,
    ToggleMaximize,
    CloseWindow,
    ApplyConfig { config: Box<Config> },
    TogglePause,
    RestartEngine,
    OpenAppFolder,
    StopDaemon,
    StopLegacyTaskbarX,
    SetAutostart { enabled: bool, delay_sec: u32 },
    ResetDefaults,
    SetTheme { theme: UiTheme },
    SetLang { lang: String },
    RefreshDisplays,
    SetDisplayTopology { mode: String },
    SetDisplayMode {
        device_name: String,
        friendly_name: String,
        width: u32,
        height: u32,
        hz: u32,
    },
    ConfirmDisplayChange,
    RevertDisplayChange,
    SetDisplayScale { device_name: String, scale_pct: u32 },
    SetDisplayHdr { device_name: String, enabled: bool },
    ApplyNightLight { enabled: bool, warmth: u32, brightness: u32 },
    RefreshPreviewAssets,
    OpenFlyout { kind: String },
}

struct UiMutexGuard(HANDLE);

impl Drop for UiMutexGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: Matches CreateMutexW below.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

fn try_acquire_ui_instance() -> Option<UiMutexGuard> {
    // SAFETY: Named local mutex guarantees double-clicking tray never spawns duplicate UI windows.
    unsafe {
        let handle = CreateMutexW(None, false, UI_MUTEX_NAME).ok()?;
        if GetLastError() == ERROR_ALREADY_EXISTS {
            let _ = CloseHandle(handle);
            return None;
        }
        Some(UiMutexGuard(handle))
    }
}

fn webview_data_dir() -> PathBuf {
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        let dir = PathBuf::from(local).join("TaskbarFlow").join("WebView2");
        let _ = std::fs::create_dir_all(&dir);
        return dir;
    }
    std::env::temp_dir().join("TaskbarFlow_WebView2")
}

fn escape_js_json(json: &str) -> String {
    json.replace("</", "<\\/")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

fn theme_bg_rgb(dark: bool) -> (u8, u8, u8) {
    if dark { (9, 11, 16) } else { (244, 246, 250) }
}

pub fn run_ui(config_path: PathBuf) -> anyhow::Result<()> {
    let Some(_ui_guard) = try_acquire_ui_instance() else {
        focus_existing_ui_window();
        return Ok(());
    };

    win32_api::set_app_user_model_id();

    // Spawn daemon asynchronously if not yet running; keep wait tiny (<= 180ms) so UI opens fast.
    if ipc_tray::find_daemon_hwnd().is_none()
        && let Ok(exe) = std::env::current_exe()
    {
        let _ = Command::new(exe).arg("--daemon").spawn();
        for _ in 0..3 {
            std::thread::sleep(Duration::from_millis(60));
            if ipc_tray::find_daemon_hwnd().is_some() {
                break;
            }
        }
    }

    let _ = ipc_tray::send_ipc(&IpcRequest::FlushTelemetry);
    let initial_cfg = Config::load_or_default(&config_path);
    let initial_telem = ipc_tray::read_telemetry_snapshot();
    let is_dark = initial_cfg.ui_theme == UiTheme::Dark;

    // Inline initial state directly into HTML so first paint has full UI with 0 IPC round-trip.
    let bootstrap_json = escape_js_json(
        &serde_json::json!({
            "config": &initial_cfg,
            "telemetry": &initial_telem,
            "easings": ALL_EASINGS,
        })
        .to_string(),
    );
    let initial_html = UI_HTML
        .replacen(
            "data-theme=\"dark\"",
            if is_dark { "data-theme=\"dark\"" } else { "data-theme=\"light\"" },
            1,
        )
        .replacen("/*__TF_BOOTSTRAP__*/null", &bootstrap_json, 1);

    let event_loop = EventLoopBuilder::<UiUserEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();

    // Frameless window with custom titlebar + DWM shadow. Build hidden, cloak via DWMWA_CLOAK,
    // then show while cloaked so WebView2 renders its first GPU frame off-screen (0ms white flash).
    let window = WindowBuilder::new()
        .with_title("TaskbarFlow Studio")
        .with_inner_size(LogicalSize::new(1080.0, 760.0))
        .with_min_inner_size(LogicalSize::new(660.0, 560.0))
        .with_decorations(false)
        .with_resizable(true)
        .with_visible(false)
        .build(&event_loop)?;

    let hwnd = HWND(window.hwnd() as *mut _);
    let (br, bg, bb) = theme_bg_rgb(is_dark);
    win32_api::apply_window_bg_brush(hwnd, br, bg, bb);
    win32_api::set_dark_titlebar(hwnd, is_dark);
    win32_api::apply_window_icon(hwnd);
    win32_api::enable_frameless_shadow(hwnd);
    win32_api::set_window_cloaked(hwnd, true);
    window.set_visible(true);
    win32_api::set_window_cloaked(hwnd, true);

    let ipc_proxy = proxy.clone();
    let mut web_context = WebContext::new(Some(webview_data_dir()));
    let webview = WebViewBuilder::new_with_web_context(&mut web_context)
        .with_background_color((br, bg, bb, 255))
        .with_html(initial_html)
        .with_ipc_handler(move |req| {
            let _ = ipc_proxy.send_event(UiUserEvent::Ipc(req.body().to_string()));
        })
        .build(&window)?;

    // Collect full monitor/GPU details and live tray/wallpaper preview assets off the UI thread.
    let init_bg_proxy = proxy.clone();
    std::thread::spawn(move || {
        let displays = display_mgr::query_displays();
        if let Ok(json) = serde_json::to_string(&displays) {
            let _ = init_bg_proxy.send_event(UiUserEvent::DisplaysLoaded(json));
        }
        let assets = display_mgr::capture_preview_assets();
        if let Ok(json) = serde_json::to_string(&assets) {
            let _ = init_bg_proxy.send_event(UiUserEvent::PreviewAssetsLoaded(json));
        }
    });

    // Safety fallback: uncloak even if WebView2 delays the `shown` IPC signal.
    let reveal_proxy = proxy.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(650));
        let _ = reveal_proxy.send_event(UiUserEvent::RevealFallback);
    });

    // Lightweight background ticker for live monitor & RAM telemetry updates while UI is open.
    let tick_proxy = proxy.clone();
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_millis(900));
        if tick_proxy.send_event(UiUserEvent::PollTelemetry).is_err() {
            break;
        }
    });

    let mut revealed = false;
    let mut exiting = false;

    event_loop.run(move |event, _, control_flow| {
        if exiting || matches!(event, Event::LoopDestroyed) {
            *control_flow = ControlFlow::Exit;
            return;
        }
        *control_flow = ControlFlow::Wait;
        match event {
            Event::NewEvents(StartCause::Init) => {}
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                display_mgr::revert_pending_if_any();
                exiting = true;
                *control_flow = ControlFlow::Exit;
            }
            Event::WindowEvent {
                event: WindowEvent::Resized(_),
                ..
            } => {
                let maximized = window.is_maximized();
                let _ = webview.evaluate_script(&format!(
                    "window.__tfOnWindowState && window.__tfOnWindowState({{\"maximized\":{maximized}}});"
                ));
            }
            Event::UserEvent(UiUserEvent::RevealFallback) => {
                if !revealed {
                    revealed = true;
                    win32_api::set_window_cloaked(hwnd, false);
                    window.set_focus();
                }
            }
            Event::UserEvent(UiUserEvent::DisplaysLoaded(json)) => {
                let safe = escape_js_json(&json);
                let _ = webview.evaluate_script(&format!(
                    "window.__tfOnDisplays && window.__tfOnDisplays({safe});"
                ));
            }
            Event::UserEvent(UiUserEvent::PreviewAssetsLoaded(json)) => {
                let safe = escape_js_json(&json);
                let _ = webview.evaluate_script(&format!(
                    "window.__tfOnPreviewAssets && window.__tfOnPreviewAssets({safe});"
                ));
            }
            Event::UserEvent(UiUserEvent::PendingDisplayRevert(json)) => {
                let safe = escape_js_json(&json);
                let _ = webview.evaluate_script(&format!(
                    "window.__tfOnPendingDisplay && window.__tfOnPendingDisplay({safe});"
                ));
            }
            Event::UserEvent(UiUserEvent::ActionResult { ok, message }) => {
                let payload = escape_js_json(
                    &serde_json::json!({ "ok": ok, "message": message }).to_string(),
                );
                let _ = webview.evaluate_script(&format!(
                    "window.__tfOnActionResult && window.__tfOnActionResult({payload});"
                ));
            }
            Event::UserEvent(UiUserEvent::PollTelemetry) => {
                let telem = ipc_tray::read_telemetry_snapshot();
                if let Ok(json) = serde_json::to_string(&telem) {
                    let safe = escape_js_json(&json);
                    let _ = webview.evaluate_script(&format!(
                        "window.__tfOnTelemetry && window.__tfOnTelemetry({safe});"
                    ));
                }
            }
            Event::UserEvent(UiUserEvent::Ipc(raw)) => {
                let Ok(msg) = serde_json::from_str::<UiMessage>(&raw) else {
                    return;
                };
                match msg {
                    UiMessage::Shown => {
                        if !revealed {
                            revealed = true;
                            win32_api::set_window_cloaked(hwnd, false);
                            window.set_focus();
                        }
                    }
                    UiMessage::DragWindow => {
                        let _ = window.drag_window();
                    }
                    UiMessage::MinimizeWindow => {
                        window.set_minimized(true);
                    }
                    UiMessage::ToggleMaximize => {
                        let next = !window.is_maximized();
                        window.set_maximized(next);
                        let _ = webview.evaluate_script(&format!(
                            "window.__tfOnWindowState && window.__tfOnWindowState({{\"maximized\":{next}}});"
                        ));
                    }
                    UiMessage::CloseWindow => {
                        display_mgr::revert_pending_if_any();
                        exiting = true;
                        *control_flow = ControlFlow::Exit;
                    }
                    UiMessage::Ready => {
                        let _ = ipc_tray::send_ipc(&IpcRequest::FlushTelemetry);
                        let cfg = Config::load_or_default(&config_path);
                        let telem = ipc_tray::read_telemetry_snapshot();
                        let payload = escape_js_json(
                            &serde_json::json!({
                                "config": cfg,
                                "telemetry": telem,
                                "easings": ALL_EASINGS,
                            })
                            .to_string(),
                        );
                        let _ = webview.evaluate_script(&format!(
                            "window.__tfInit && window.__tfInit({payload});"
                        ));
                    }
                    UiMessage::ApplyConfig { mut config } => {
                        config.sanitize();
                        let dark = config.ui_theme == UiTheme::Dark;
                        let (r, g, b) = theme_bg_rgb(dark);
                        win32_api::apply_window_bg_brush(hwnd, r, g, b);
                        win32_api::set_dark_titlebar(hwnd, dark);
                        if !ipc_tray::send_ipc(&IpcRequest::ApplyConfig {
                            config: (*config).clone(),
                        }) {
                            let _ = config.save(&config_path);
                        }
                    }
                    UiMessage::SetTheme { theme } => {
                        let dark = theme == UiTheme::Dark;
                        let (r, g, b) = theme_bg_rgb(dark);
                        win32_api::apply_window_bg_brush(hwnd, r, g, b);
                        win32_api::set_dark_titlebar(hwnd, dark);
                        if !ipc_tray::send_ipc(&IpcRequest::SetTheme { theme }) {
                            let mut cfg = Config::load_or_default(&config_path);
                            cfg.ui_theme = theme;
                            let _ = cfg.save(&config_path);
                        }
                    }
                    UiMessage::SetLang { lang } => {
                        if !ipc_tray::send_ipc(&IpcRequest::SetLang { lang: lang.clone() }) {
                            let mut cfg = Config::load_or_default(&config_path);
                            cfg.ui_lang = lang;
                            let _ = cfg.save(&config_path);
                        }
                    }
                    UiMessage::TogglePause => {
                        let _ = ipc_tray::send_ipc(&IpcRequest::TogglePause);
                    }
                    UiMessage::RestartEngine => {
                        let _ = ipc_tray::send_ipc(&IpcRequest::RestartEngine);
                    }
                    UiMessage::OpenAppFolder => {
                        ipc_tray::open_app_folder();
                    }
                    UiMessage::StopDaemon => {
                        display_mgr::revert_pending_if_any();
                        let _ = ipc_tray::send_ipc(&IpcRequest::StopDaemon);
                        exiting = true;
                        *control_flow = ControlFlow::Exit;
                    }
                    UiMessage::StopLegacyTaskbarX => {
                        let _ = ipc_tray::send_ipc(&IpcRequest::StopLegacyTaskbarX);
                    }
                    UiMessage::SetAutostart { enabled, delay_sec } => {
                        let _ = ipc_tray::send_ipc(&IpcRequest::SetAutostart { enabled, delay_sec });
                    }
                    UiMessage::RefreshDisplays => {
                        let p = proxy.clone();
                        std::thread::spawn(move || {
                            let displays = display_mgr::query_displays();
                            if let Ok(json) = serde_json::to_string(&displays) {
                                let _ = p.send_event(UiUserEvent::DisplaysLoaded(json));
                            }
                        });
                    }
                    UiMessage::SetDisplayTopology { mode } => {
                        let p = proxy.clone();
                        std::thread::spawn(move || {
                            match display_mgr::begin_display_topology(&mode) {
                                Ok(prompt) => {
                                    std::thread::sleep(Duration::from_millis(450));
                                    let displays = display_mgr::query_displays();
                                    if let Ok(json) = serde_json::to_string(&displays) {
                                        let _ = p.send_event(UiUserEvent::DisplaysLoaded(json));
                                    }
                                    let _ = ipc_tray::send_ipc(&IpcRequest::RestartEngine);
                                    if let Ok(json) = serde_json::to_string(&prompt) {
                                        let _ = p.send_event(UiUserEvent::PendingDisplayRevert(json));
                                    }
                                }
                                Err(e) if e == "already active" => {}
                                Err(e) => {
                                    let _ = p.send_event(UiUserEvent::ActionResult { ok: false, message: e });
                                }
                            }
                        });
                    }
                    UiMessage::SetDisplayMode {
                        device_name,
                        friendly_name,
                        width,
                        height,
                        hz,
                    } => {
                        let p = proxy.clone();
                        std::thread::spawn(move || {
                            match display_mgr::begin_display_mode(&device_name, &friendly_name, width, height, hz) {
                                Ok(prompt) => {
                                    std::thread::sleep(Duration::from_millis(250));
                                    let displays = display_mgr::query_displays();
                                    if let Ok(json) = serde_json::to_string(&displays) {
                                        let _ = p.send_event(UiUserEvent::DisplaysLoaded(json));
                                    }
                                    if let Ok(json) = serde_json::to_string(&prompt) {
                                        let _ = p.send_event(UiUserEvent::PendingDisplayRevert(json));
                                    }
                                }
                                Err(e) if e == "already active" => {}
                                Err(e) => {
                                    let _ = p.send_event(UiUserEvent::ActionResult { ok: false, message: e });
                                }
                            }
                        });
                    }
                    UiMessage::ConfirmDisplayChange => {
                        let p = proxy.clone();
                        std::thread::spawn(move || {
                            let (ok, message) = match display_mgr::confirm_display_change() {
                                Ok(()) => (true, "display_confirmed".to_string()),
                                Err(e) => (false, e),
                            };
                            let displays = display_mgr::query_displays();
                            if let Ok(json) = serde_json::to_string(&displays) {
                                let _ = p.send_event(UiUserEvent::DisplaysLoaded(json));
                            }
                            let _ = p.send_event(UiUserEvent::ActionResult { ok, message });
                        });
                    }
                    UiMessage::RevertDisplayChange => {
                        let p = proxy.clone();
                        std::thread::spawn(move || {
                            let reverted = display_mgr::revert_display_change().unwrap_or(false);
                            std::thread::sleep(Duration::from_millis(250));
                            let displays = display_mgr::query_displays();
                            if let Ok(json) = serde_json::to_string(&displays) {
                                let _ = p.send_event(UiUserEvent::DisplaysLoaded(json));
                            }
                            if reverted {
                                let _ = p.send_event(UiUserEvent::ActionResult {
                                    ok: true,
                                    message: "display_reverted".to_string(),
                                });
                            }
                        });
                    }
                    UiMessage::SetDisplayScale { device_name, scale_pct } => {
                        let p = proxy.clone();
                        std::thread::spawn(move || {
                            let res = display_mgr::set_display_scale(&device_name, scale_pct);
                            std::thread::sleep(Duration::from_millis(200));
                            let displays = display_mgr::query_displays();
                            if let Ok(json) = serde_json::to_string(&displays) {
                                let _ = p.send_event(UiUserEvent::DisplaysLoaded(json));
                            }
                            let (ok, message) = match res {
                                Ok(()) => (true, format!("scale:{scale_pct}")),
                                Err(e) => (false, e),
                            };
                            let _ = p.send_event(UiUserEvent::ActionResult { ok, message });
                        });
                    }
                    UiMessage::SetDisplayHdr { device_name, enabled } => {
                        let p = proxy.clone();
                        std::thread::spawn(move || {
                            let res = display_mgr::set_display_hdr(&device_name, enabled);
                            std::thread::sleep(Duration::from_millis(300));
                            let displays = display_mgr::query_displays();
                            if let Ok(json) = serde_json::to_string(&displays) {
                                let _ = p.send_event(UiUserEvent::DisplaysLoaded(json));
                            }
                            let (ok, message) = match res {
                                Ok(()) => (true, format!("hdr:{}", if enabled { "on" } else { "off" })),
                                Err(e) => (false, e),
                            };
                            let _ = p.send_event(UiUserEvent::ActionResult { ok, message });
                        });
                    }
                    UiMessage::ApplyNightLight { enabled, warmth, brightness } => {
                        let p = proxy.clone();
                        std::thread::spawn(move || {
                            if let Err(e) = display_mgr::apply_night_light(enabled, warmth, brightness) {
                                let _ = p.send_event(UiUserEvent::ActionResult { ok: false, message: e });
                            }
                        });
                    }
                    UiMessage::RefreshPreviewAssets => {
                        let p = proxy.clone();
                        std::thread::spawn(move || {
                            let assets = display_mgr::capture_preview_assets();
                            if let Ok(json) = serde_json::to_string(&assets) {
                                let _ = p.send_event(UiUserEvent::PreviewAssetsLoaded(json));
                            }
                        });
                    }
                    UiMessage::OpenFlyout { kind } => {
                        let _ = ipc_tray::send_ipc(&IpcRequest::OpenFlyout { kind });
                    }
                    UiMessage::ResetDefaults => {
                        let mut cfg = Config::default();
                        let old = Config::load_or_default(&config_path);
                        cfg.ui_theme = old.ui_theme;
                        cfg.ui_lang = old.ui_lang;
                        if !ipc_tray::send_ipc(&IpcRequest::ApplyConfig { config: cfg.clone() }) {
                            let _ = cfg.save(&config_path);
                        }
                        if let Ok(json) = serde_json::to_string(&cfg) {
                            let safe = escape_js_json(&json);
                            let _ = webview.evaluate_script(&format!(
                                "window.__tfOnConfigReset && window.__tfOnConfigReset({safe});"
                            ));
                        }
                    }
                }
            }
            _ => {}
        }
    });
}

fn focus_existing_ui_window() -> bool {
    // SAFETY: Looks up existing TaskbarFlow Studio window by title and focuses it.
    unsafe {
        if let Ok(hwnd) = FindWindowW(PCWSTR::null(), windows::core::w!("TaskbarFlow Studio"))
            && !hwnd.is_invalid()
        {
            let _ = ShowWindow(hwnd, SW_RESTORE);
            let _ = SetForegroundWindow(hwnd);
            return true;
        }
    }
    false
}
