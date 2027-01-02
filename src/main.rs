#![windows_subsystem = "windows"]

mod cli;
mod config;
mod display_mgr;
mod easings;
mod engine;
mod flyout_canvas;
mod flyouts;
mod hook_bridge;
mod ipc_tray;
mod liquid_glass;
mod mini_monitor;
mod modules;
mod os_compat;
mod scheduler;
mod smart_autohide;
mod tray_minimize;
mod tray_mirror;
mod ui;
mod win32_api;
mod window_actions;

use config::Config;
use ipc_tray::IpcRequest;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};

static IS_DAEMON_PROCESS: AtomicBool = AtomicBool::new(false);

fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            let log_dir = PathBuf::from(local).join("TaskbarFlow").join("logs");
            let _ = std::fs::create_dir_all(&log_dir);
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(log_dir.join("panic.log"))
            {
                let _ = writeln!(f, "[pid={}] panic: {info}", std::process::id());
            }
        }
        // Only the daemon process owns hooks/pinned windows/taskbar styling; CLI and UI
        // helpers must never disrupt a running daemon if they panic.
        if IS_DAEMON_PROCESS.load(Ordering::Acquire) {
            flyouts::emergency_unhook_all();
            let _ = window_actions::unpin_all_owned();
            tray_minimize::emergency_restore_all_from_shm();
            win32_api::emergency_restore_taskbars();
        }
    }));
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("--tray-watchdog") {
        let pid = args.get(1).and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
        let ipc_hwnd = args
            .get(2)
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0) as isize;
        tray_minimize::run_watchdog_main(pid, ipc_hwnd);
        return;
    }

    install_panic_hook();

    // SAFETY: Set Per-Monitor V2 DPI awareness and prevent ghosting before any window creation.
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    win32_api::disable_ghosting();

    let config_path = Config::config_path();

    if let Some(exit_code) = cli::try_handle_cli(&args, &config_path) {
        std::process::exit(exit_code);
    }

    if args.iter().any(|a| a == "--stop" || a == "-stop") {
        let _ = ipc_tray::send_ipc(&IpcRequest::StopDaemon);
        return;
    }

    if let Some(idx) = args.iter().position(|a| a == "--open-flyout")
        && let Some(kind) = args.get(idx + 1)
    {
        let _ = ipc_tray::send_ipc(&IpcRequest::OpenFlyout {
            kind: kind.clone(),
        });
        return;
    }

    if args.iter().any(|a| a == "--ui") {
        let _ = ui::run_ui(config_path);
        return;
    }

    let has_legacy_flags = args.iter().any(|a| a.contains('='));
    let daemon_only = args.iter().any(|a| a == "--daemon") || has_legacy_flags;

    let mut cfg = Config::load_or_default(&config_path);
    if has_legacy_flags {
        cfg.apply_cli_args(&args);
        let _ = cfg.save(&config_path);
    } else if !config_path.exists() {
        let _ = cfg.save(&config_path);
    }

    let os_profile = os_compat::OsProfile::load_or_detect(&config_path, false);

    if daemon_only {
        IS_DAEMON_PROCESS.store(true, Ordering::Release);
        let _ = ipc_tray::run_daemon(cfg, config_path, os_profile, false);
    } else if ipc_tray::find_daemon_hwnd().is_some() {
        let _ = ui::run_ui(config_path);
    } else {
        IS_DAEMON_PROCESS.store(true, Ordering::Release);
        let _ = ipc_tray::run_daemon(cfg, config_path, os_profile, true);
    }
}
