use crate::config::{Config, EngineTelemetry, MonitorTelemetry, TaskbarStyleMode};
use crate::easings;
use crate::hook_bridge::TaskbarPolicySpec;
use crate::liquid_glass::{GlassPill, GlassUpdate, LiquidGlassManager};
use crate::mini_monitor::MiniMonitorTarget;
use crate::modules::ModuleRuntime;
use crate::os_compat::{self, OsProfile};
use crate::scheduler::AutostartStatus;
use crate::smart_autohide::{SmartAutohideController, TaskbarSyncInput};
use crate::tray_mirror::MirrorTarget;
use crate::win32_api::{self, OwnedRegion};
use std::collections::HashMap;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::UI::Accessibility::IAccessible;

#[derive(Debug)]
#[allow(clippy::large_enum_variant)]
pub enum EngineCommand {
    ApplyConfig(Config),
    TriggerRecalc,
    TrayNotifyChanged,
    InvalidateWallpaper,
    ReenumerateTaskbars,
    RefreshAutostart,
    SetSessionLocked(bool),
    OpenFlyout(String),
    RevertAndPause,
    Shutdown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Orientation {
    Horizontal,
    Vertical,
}

impl Orientation {
    fn as_str(self) -> &'static str {
        match self {
            Self::Horizontal => "H",
            Self::Vertical => "V",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RegionSig {
    use_segments: bool,
    rounding: i32,
    pos: i32,
    start_offset: i32,
    span: i32,
    left: i32,
    top: i32,
    dims: i32,
}

struct TaskbarState {
    tray_hwnd: HWND,
    is_primary: bool,
    tasklist_hwnd: HWND,
    parent_hwnd: HWND,
    accessible: Option<IAccessible>,
    monitor_name: String,
    screen_w: i32,
    screen_h: i32,
    orientation: Orientation,

    current_pos: f64,
    start_pos: f64,
    target_pos: i32,
    current_span: f64,
    start_span: f64,
    target_span: i32,
    anim_start: Option<Instant>,
    anim_duration_ms: u32,
    anim_style: String,
    icons_start_offset: i32,
    icons_span: i32,

    last_tray_rect: RECT,
    last_parent_rect: RECT,
    last_effective_style: TaskbarStyleMode,
    last_target_opacity: u8,
    last_applied_style: Option<(TaskbarStyleMode, crate::config::RgbaColor)>,
    last_style_reassert: Option<Instant>,
    composition_synced: bool,
    last_opacity: Option<u8>,
    last_region_sig: Option<RegionSig>,
    region_initialized: bool,
    last_region_anim_push: Option<Instant>,
    last_glass_anim_push: Option<Instant>,
    last_hide_start: Option<bool>,
    last_hide_tray: Option<bool>,
    has_maximized: bool,
    is_fullscreen: bool,
    fullscreen_covered: bool,
    demoted_for_fullscreen: bool,
}

struct ComGuard;

impl ComGuard {
    fn init_sta() -> Self {
        // SAFETY: Called once at start of dedicated STA engine thread.
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        }
        Self
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        // SAFETY: Balanced with CoInitializeEx on the same thread.
        unsafe {
            CoUninitialize();
        }
    }
}

#[derive(Clone)]
pub struct EngineSender {
    tx: Sender<EngineCommand>,
    wake: Option<Arc<win32_api::WakeEvent>>,
}

impl EngineSender {
    #[allow(clippy::result_large_err)]
    pub fn send(&self, cmd: EngineCommand) -> Result<(), mpsc::SendError<EngineCommand>> {
        let res = self.tx.send(cmd);
        if let Some(w) = &self.wake {
            w.signal();
        }
        res
    }
}

pub struct EngineHandle {
    pub tx: EngineSender,
    pub telemetry: Arc<RwLock<EngineTelemetry>>,
    join: Option<JoinHandle<()>>,
}

impl EngineHandle {
    pub fn spawn(initial_cfg: Config, os_profile: OsProfile) -> Self {
        let (raw_tx, rx) = mpsc::channel();
        let wake = win32_api::WakeEvent::new().map(Arc::new);
        let tx = EngineSender {
            tx: raw_tx,
            wake: wake.clone(),
        };
        let telemetry = Arc::new(RwLock::new(EngineTelemetry {
            running: true,
            paused: initial_cfg.paused,
            daemon_pid: std::process::id(),
            ..Default::default()
        }));
        let telemetry_clone = Arc::clone(&telemetry);

        let tx_engine = tx.clone();
        let join = thread::Builder::new()
            .name("taskbarflow-engine".to_string())
            .spawn(move || run_engine(initial_cfg, os_profile, tx_engine, rx, wake, telemetry_clone))
            .expect("failed to spawn engine thread");

        Self {
            tx,
            telemetry,
            join: Some(join),
        }
    }

    pub fn shutdown(mut self) {
        let _ = self.tx.send(EngineCommand::Shutdown);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

fn run_engine(
    mut cfg: Config,
    os_profile: OsProfile,
    engine_tx: EngineSender,
    rx: Receiver<EngineCommand>,
    wake: Option<Arc<win32_api::WakeEvent>>,
    telemetry_shared: Arc<RwLock<EngineTelemetry>>,
) {
    let _com = ComGuard::init_sta();
    let mut taskbars: HashMap<u64, TaskbarState> = HashMap::new();
    let mut modules = ModuleRuntime::new(&cfg, &engine_tx);
    let mut cached_autostart = crate::scheduler::query_status();
    let mut cached_legacy_running = win32_api::is_legacy_taskbarx_running();
    let mut last_enum_check: Option<Instant> = None;
    let mut last_full_sync = Instant::now();
    let mut last_telemetry_push: Option<Instant> = None;
    let mut last_style_refresh: Option<Instant> = None;
    let mut last_legacy_check = Instant::now();
    let mut last_heartbeat = Instant::now();
    let mut last_policy_sig: Vec<(u64, TaskbarStyleMode, crate::config::RgbaColor)> = Vec::new();
    let mut last_win11_align: Option<bool> = None;
    let mut session_locked = false;

    win32_api::ensure_normal_process_priority();
    discover_taskbars(&mut taskbars);

    sync_all(
        &mut taskbars,
        &mut modules,
        &mut last_policy_sig,
        &mut last_win11_align,
        &os_profile,
        &cfg,
        true,
    );
    publish_telemetry(
        &taskbars,
        &cfg,
        cached_autostart,
        cached_legacy_running,
        &modules,
        &telemetry_shared,
    );

    loop {
        win32_api::pump_thread_messages();
        let any_smart_anim = !session_locked
            && modules
                .smart_autohide
                .as_ref()
                .is_some_and(SmartAutohideController::any_animating);
        let any_animating = any_smart_anim
            || (!session_locked && taskbars.values().any(|t| t.anim_start.is_some()));
        let on_battery = win32_api::is_on_battery();
        let base_poll_ms = if on_battery {
            cfg.on_battery_refresh_ms
        } else {
            cfg.refresh_rate_ms
        };
        // WinEvent hooks wake the engine immediately on real changes; stretch idle safety poll to >=5000ms.
        let idle_poll_ms = u64::from(base_poll_ms).max(5000);
        let live_poll_ms = modules.glass.next_live_poll_ms(cfg.glass_fps, on_battery);
        let smart_poll_ms = modules
            .smart_autohide
            .as_ref()
            .and_then(SmartAutohideController::recommended_poll_ms);
        let mut poll_ms = if session_locked {
            10_000
        } else if let Some(live_ms) = live_poll_ms {
            idle_poll_ms.min(live_ms)
        } else {
            idle_poll_ms
        };
        if !session_locked && let Some(sp) = smart_poll_ms {
            poll_ms = poll_ms.min(sp);
        }

        // Wait either non-blocking (when vsync-animating) or sleeping cleanly on the channel.
        let mut need_sync = SmartAutohideController::take_hook_wakeup();
        let mut smart_tick_only = false;
        let mut live_glass_only = false;
        let mut force_style = false;
        let mut need_reenum = false;

        if any_animating {
            while let Ok(cmd) = rx.try_recv() {
                match handle_cmd(
                    cmd,
                    &mut cfg,
                    &engine_tx,
                    &mut taskbars,
                    &mut modules,
                    &mut cached_autostart,
                    &mut session_locked,
                    &mut force_style,
                    &mut need_reenum,
                ) {
                    CmdAction::Continue => need_sync = true,
                    CmdAction::Exit => {
                        cleanup_all(&mut taskbars, &mut modules);
                        return;
                    }
                }
            }
        } else {
            let mut got_cmd = false;
            let first = match rx.try_recv() {
                Ok(cmd) => Ok(cmd),
                Err(mpsc::TryRecvError::Disconnected) => Err(RecvTimeoutError::Disconnected),
                Err(mpsc::TryRecvError::Empty) => {
                    if let Some(w) = &wake {
                        w.wait_pumping(Some(poll_ms.min(u64::from(u32::MAX)) as u32));
                        match rx.try_recv() {
                            Ok(cmd) => Ok(cmd),
                            Err(mpsc::TryRecvError::Empty) => Err(RecvTimeoutError::Timeout),
                            Err(mpsc::TryRecvError::Disconnected) => Err(RecvTimeoutError::Disconnected),
                        }
                    } else {
                        rx.recv_timeout(Duration::from_millis(poll_ms))
                    }
                }
            };
            match first {
                Ok(cmd) => {
                    got_cmd = true;
                    match handle_cmd(
                        cmd,
                        &mut cfg,
                        &engine_tx,
                        &mut taskbars,
                        &mut modules,
                        &mut cached_autostart,
                        &mut session_locked,
                        &mut force_style,
                        &mut need_reenum,
                    ) {
                        CmdAction::Continue => need_sync = true,
                        CmdAction::Exit => {
                            cleanup_all(&mut taskbars, &mut modules);
                            return;
                        }
                    }
                    while let Ok(more) = rx.try_recv() {
                        match handle_cmd(
                            more,
                            &mut cfg,
                            &engine_tx,
                            &mut taskbars,
                            &mut modules,
                            &mut cached_autostart,
                            &mut session_locked,
                            &mut force_style,
                            &mut need_reenum,
                        ) {
                            CmdAction::Continue => {}
                            CmdAction::Exit => {
                                cleanup_all(&mut taskbars, &mut modules);
                                return;
                            }
                        }
                    }
                }
                Err(RecvTimeoutError::Timeout) => {
                    if !session_locked {
                        if SmartAutohideController::take_hook_wakeup()
                            || last_full_sync.elapsed() >= Duration::from_millis(idle_poll_ms)
                        {
                            need_sync = true;
                        } else {
                            if smart_poll_ms.is_some() {
                                smart_tick_only = true;
                            }
                            if live_poll_ms.is_some() {
                                live_glass_only = true;
                            }
                        }
                    }
                }
                Err(RecvTimeoutError::Disconnected) => {
                    cleanup_all(&mut taskbars, &mut modules);
                    return;
                }
            }
            let _ = got_cmd;
        }

        if last_heartbeat.elapsed() >= Duration::from_secs(2) {
            modules.pulse_hook_heartbeat();
            last_heartbeat = Instant::now();
        }

        if session_locked {
            continue;
        }

        // Re-discover taskbars if requested, if any handle died, or every 15s as a light guard.
        let any_dead = taskbars
            .values()
            .any(|t| !win32_api::is_valid_window(t.tray_hwnd) || !win32_api::is_valid_window(t.tasklist_hwnd));
        if need_reenum
            || any_dead
            || taskbars.is_empty()
            || last_enum_check.is_none_or(|t| t.elapsed() >= Duration::from_secs(15))
        {
            discover_taskbars(&mut taskbars);
            let live_ids: Vec<u64> = taskbars.keys().copied().collect();
            modules.glass.retain_live(&live_ids);
            if need_reenum {
                modules.glass.invalidate_wallpaper();
            }
            last_enum_check = Some(Instant::now());
            force_style = true;
            need_sync = true;
        }

        // Only refresh styled taskbars (never fight Default when paused/maximized).
        let any_styled = taskbars
            .values()
            .any(|t| t.last_effective_style != TaskbarStyleMode::Default);
        let refresh_interval = if modules.is_hook_loaded() {
            Duration::from_secs(30)
        } else if on_battery {
            Duration::from_secs(2)
        } else {
            Duration::from_secs(1)
        };
        if any_styled && last_style_refresh.is_none_or(|t| t.elapsed() >= refresh_interval) {
            force_style = true;
            last_style_refresh = Some(Instant::now());
        }

        if smart_tick_only
            && !need_sync
            && !force_style
            && sync_smart_autohide_light(&taskbars, &mut modules)
        {
            need_sync = true;
        }

        if need_sync || force_style {
            let prev_pos_sig: Vec<(u64, i32, i32)> = taskbars
                .iter()
                .map(|(&id, t)| (id, t.target_pos, t.target_span))
                .collect();
            sync_all(
                &mut taskbars,
                &mut modules,
                &mut last_policy_sig,
                &mut last_win11_align,
                &os_profile,
                &cfg,
                force_style,
            );
            let pos_changed = prev_pos_sig.len() != taskbars.len()
                || prev_pos_sig.iter().any(|&(id, pos, span)| {
                    taskbars
                        .get(&id)
                        .is_none_or(|t| t.target_pos != pos || t.target_span != span)
                });
            if pos_changed {
                modules.notify_rects_dirty();
            }
            if force_style {
                publish_telemetry(
                    &taskbars,
                    &cfg,
                    cached_autostart,
                    cached_legacy_running,
                    &modules,
                    &telemetry_shared,
                );
                last_telemetry_push = Some(Instant::now());
            }
            last_full_sync = Instant::now();
        } else if live_glass_only {
            refresh_live_glass_only(
                &taskbars,
                &mut modules.glass,
                modules.smart_autohide.as_ref(),
                &cfg,
                on_battery,
            );
        }

        let icons_anim = taskbars.values().any(|t| t.anim_start.is_some());
        let smart_anim = modules
            .smart_autohide
            .as_ref()
            .is_some_and(SmartAutohideController::any_animating);
        if icons_anim || smart_anim {
            if icons_anim {
                step_animations(
                    &mut taskbars,
                    &mut modules.glass,
                    modules.smart_autohide.as_ref(),
                    &cfg,
                    &os_profile,
                    on_battery,
                );
                if !taskbars.values().any(|t| t.anim_start.is_some()) {
                    modules.notify_rects_dirty();
                }
            }
            if smart_anim && let Some(sa) = &mut modules.smart_autohide {
                let updates = sa.step_animations();
                for (tray_id, live_rect, fully_hidden) in updates {
                    if fully_hidden {
                        modules.glass.hide_for(tray_id);
                    } else {
                        modules.glass.set_offset_for(tray_id, live_rect.left, live_rect.top);
                    }
                }
                if !sa.any_animating() {
                    // Slide just finished: run one clean sync so glass/mirror/mini-monitor snap back cleanly.
                    sync_all(
                        &mut taskbars,
                        &mut modules,
                        &mut last_policy_sig,
                        &mut last_win11_align,
                        &os_profile,
                        &cfg,
                        false,
                    );
                    modules.notify_rects_dirty();
                }
            }
            win32_api::dwm_flush();
        } else if last_telemetry_push.is_none_or(|t| t.elapsed() >= Duration::from_millis(750)) {
            let ui_open = win32_api::is_studio_ui_open();
            let legacy_interval = if ui_open {
                Duration::from_secs(8)
            } else {
                Duration::from_secs(60)
            };
            if last_legacy_check.elapsed() >= legacy_interval {
                cached_legacy_running = win32_api::is_legacy_taskbarx_running();
                last_legacy_check = Instant::now();
            }
            let telem_interval = if ui_open {
                Duration::from_millis(750)
            } else {
                Duration::from_secs(5)
            };
            if last_telemetry_push.is_none_or(|t| t.elapsed() >= telem_interval) {
                publish_telemetry(
                    &taskbars,
                    &cfg,
                    cached_autostart,
                    cached_legacy_running,
                    &modules,
                    &telemetry_shared,
                );
                last_telemetry_push = Some(Instant::now());
            }
        }
    }
}

enum CmdAction {
    Continue,
    Exit,
}

#[allow(clippy::too_many_arguments)]
fn handle_cmd(
    cmd: EngineCommand,
    cfg: &mut Config,
    engine_tx: &EngineSender,
    taskbars: &mut HashMap<u64, TaskbarState>,
    modules: &mut ModuleRuntime,
    cached_autostart: &mut AutostartStatus,
    session_locked: &mut bool,
    force_style: &mut bool,
    need_reenum: &mut bool,
) -> CmdAction {
    match cmd {
        EngineCommand::ApplyConfig(mut new_cfg) => {
            new_cfg.sanitize();
            let style_turned_off =
                cfg.taskbar_style != TaskbarStyleMode::Default && new_cfg.taskbar_style == TaskbarStyleMode::Default;
            let glass_turned_off = crate::modules::needs_liquid_glass(cfg)
                && !crate::modules::needs_liquid_glass(&new_cfg);
            let segments_or_round_off = (cfg.taskbar_segments && !new_cfg.taskbar_segments)
                || (cfg.taskbar_rounding > 0 && new_cfg.taskbar_rounding == 0);
            *cfg = new_cfg;
            if style_turned_off {
                if let Some(h) = &mut modules.hook {
                    h.clear_policies();
                }
                for tb in taskbars.values_mut() {
                    win32_api::reset_taskbar_composition(tb.tray_hwnd);
                    tb.last_applied_style = None;
                }
            }
            modules.reconcile(cfg, engine_tx);
            if glass_turned_off {
                win32_api::trim_working_set();
            }
            if segments_or_round_off {
                for tb in taskbars.values_mut() {
                    win32_api::clear_window_region(tb.tray_hwnd);
                    tb.last_region_sig = None;
                }
            }
            *force_style = true;
            CmdAction::Continue
        }
        EngineCommand::TriggerRecalc => {
            if !modules.is_hook_loaded() {
                *force_style = true;
            }
            CmdAction::Continue
        }
        EngineCommand::TrayNotifyChanged => {
            modules.notify_tray_changed();
            modules.notify_rects_dirty();
            // Re-sync toolbar geometry immediately when TrayNotifyWnd resizes if enabled.
            if cfg.fix_toolbars_on_tray_change {
                for tb in taskbars.values_mut() {
                    tb.last_region_sig = None;
                }
            }
            CmdAction::Continue
        }
        EngineCommand::InvalidateWallpaper => {
            modules.glass.invalidate_wallpaper();
            *force_style = true;
            CmdAction::Continue
        }
        EngineCommand::ReenumerateTaskbars => {
            if let Some(sa) = &mut modules.smart_autohide {
                sa.restore_all();
            }
            taskbars.clear();
            modules.glass.invalidate_wallpaper();
            modules.notify_rects_dirty();
            *need_reenum = true;
            *force_style = true;
            CmdAction::Continue
        }
        EngineCommand::RefreshAutostart => {
            *cached_autostart = crate::scheduler::query_status();
            CmdAction::Continue
        }
        EngineCommand::SetSessionLocked(locked) => {
            *session_locked = locked;
            modules.set_session_locked(locked);
            if !locked {
                modules.glass.invalidate_wallpaper();
                for tb in taskbars.values_mut() {
                    tb.composition_synced = false;
                }
                *force_style = true;
            }
            CmdAction::Continue
        }
        EngineCommand::OpenFlyout(kind) => {
            let _ = modules.open_flyout_by_name(&kind);
            CmdAction::Continue
        }
        EngineCommand::RevertAndPause => {
            cfg.paused = true;
            if let Some(h) = &mut modules.hook {
                h.clear_policies();
            }
            modules.reconcile(cfg, engine_tx);
            revert_positions_and_styles(taskbars);
            win32_api::trim_working_set();
            *force_style = true;
            CmdAction::Continue
        }
        EngineCommand::Shutdown => CmdAction::Exit,
    }
}

fn discover_taskbars(taskbars: &mut HashMap<u64, TaskbarState>) {
    let found = win32_api::enumerate_taskbar_windows();
    let mut live_ids = Vec::with_capacity(found.len());

    for (tray_hwnd, is_primary) in found {
        let id = win32_api::hwnd_to_u64(tray_hwnd);
        let Some((tasklist_hwnd, parent_hwnd)) = resolve_tasklist_hwnd(tray_hwnd, is_primary) else {
            continue;
        };
        live_ids.push(id);

        if let Some(existing) = taskbars.get_mut(&id) {
            if existing.tasklist_hwnd != tasklist_hwnd {
                existing.tasklist_hwnd = tasklist_hwnd;
                existing.parent_hwnd = parent_hwnd;
                existing.accessible = win32_api::accessible_from_window(tasklist_hwnd);
            } else if existing.accessible.is_none() {
                existing.accessible = win32_api::accessible_from_window(tasklist_hwnd);
            }
            continue;
        }

        let mon = win32_api::monitor_info_for_window(tray_hwnd);
        let (monitor_name, screen_w, screen_h) = match mon {
            Some(m) => (m.name, m.bounds.right - m.bounds.left, m.bounds.bottom - m.bounds.top),
            None => ("DISPLAY".to_string(), 1920, 1080),
        };
        let cur_pos = current_relative_pos(tasklist_hwnd, parent_hwnd, Orientation::Horizontal);

        taskbars.insert(
            id,
            TaskbarState {
                tray_hwnd,
                is_primary,
                tasklist_hwnd,
                parent_hwnd,
                accessible: win32_api::accessible_from_window(tasklist_hwnd),
                monitor_name,
                screen_w,
                screen_h,
                orientation: Orientation::Horizontal,
                current_pos: f64::from(cur_pos),
                start_pos: f64::from(cur_pos),
                target_pos: cur_pos,
                current_span: 0.0,
                start_span: 0.0,
                target_span: 0,
                anim_start: None,
                anim_duration_ms: 300,
                anim_style: "cubiceaseinout".to_string(),
                icons_start_offset: 0,
                icons_span: 0,
                last_tray_rect: RECT::default(),
                last_parent_rect: RECT::default(),
                last_effective_style: TaskbarStyleMode::Default,
                last_target_opacity: 100,
                last_applied_style: None,
                last_style_reassert: None,
                composition_synced: false,
                last_opacity: None,
                last_region_sig: None,
                region_initialized: false,
                last_region_anim_push: None,
                last_glass_anim_push: None,
                last_hide_start: None,
                last_hide_tray: None,
                has_maximized: false,
                is_fullscreen: false,
                fullscreen_covered: false,
                demoted_for_fullscreen: false,
            },
        );
    }

    taskbars.retain(|id, _| live_ids.contains(id));
}

fn resolve_tasklist_hwnd(tray_hwnd: HWND, is_primary: bool) -> Option<(HWND, HWND)> {
    if is_primary {
        let rebar = win32_api::find_child_by_class(tray_hwnd, "ReBarWindow32")?;
        let task_sw = win32_api::find_child_by_class(rebar, "MSTaskSwWClass")?;
        let tasklist = win32_api::find_child_by_class(task_sw, "MSTaskListWClass")?;
        Some((tasklist, task_sw))
    } else {
        let worker = win32_api::find_child_by_class(tray_hwnd, "WorkerW")?;
        let tasklist = win32_api::find_child_by_class(worker, "MSTaskListWClass")?;
        Some((tasklist, worker))
    }
}

fn current_relative_pos(tasklist: HWND, parent: HWND, orient: Orientation) -> i32 {
    let (Some(tl), Some(pr)) = (win32_api::get_window_rect(tasklist), win32_api::get_window_rect(parent)) else {
        return 0;
    };
    match orient {
        Orientation::Horizontal => tl.left - pr.left,
        Orientation::Vertical => tl.top - pr.top,
    }
}

#[allow(clippy::too_many_arguments)]
fn sync_all(
    taskbars: &mut HashMap<u64, TaskbarState>,
    modules: &mut ModuleRuntime,
    last_policy_sig: &mut Vec<(u64, TaskbarStyleMode, crate::config::RgbaColor)>,
    last_win11_align: &mut Option<bool>,
    os_profile: &OsProfile,
    cfg: &Config,
    force_style: bool,
) {
    // On Windows 11 XAML taskbar, delegate left/center alignment to the native TaskbarAl registry setting
    // instead of shifting legacy Win10 child windows.
    if os_profile.is_win11_xaml_taskbar && !cfg.paused {
        let want_center = !cfg.dont_center;
        if *last_win11_align != Some(want_center)
            && os_compat::apply_win11_taskbar_alignment(want_center)
        {
            *last_win11_align = Some(want_center);
        }
    }

    let max_monitors = if cfg.default_style_on_maximized {
        win32_api::monitors_with_maximized_windows()
    } else {
        Vec::new()
    };
    let fullscreen_monitors = if cfg.pause_on_fullscreen {
        win32_api::monitors_with_fullscreen_windows()
    } else {
        Vec::new()
    };
    let on_battery = win32_api::is_on_battery();
    let primary_notify = primary_tray_notify_info(taskbars);
    let primary_tray_w = primary_notify
        .map(|(_, r)| (r.right - r.left).max(0))
        .unwrap_or(0);
    let mut mirror_targets: Vec<MirrorTarget> = Vec::new();
    let mut mini_targets: Vec<MiniMonitorTarget> = Vec::new();

    if let Some(sa) = &mut modules.smart_autohide {
        let inputs: Vec<TaskbarSyncInput> = taskbars
            .iter()
            .filter_map(|(&tray_id, tb)| {
                if !win32_api::is_valid_window(tb.tray_hwnd) {
                    return None;
                }
                let rect = win32_api::get_window_rect(tb.tray_hwnd).unwrap_or(tb.last_tray_rect);
                Some(TaskbarSyncInput {
                    tray_id,
                    tray_hwnd: tb.tray_hwnd,
                    is_primary: tb.is_primary,
                    current_tray_rect: rect,
                })
            })
            .collect();
        sa.evaluate_and_sync(&inputs);
    }

    // Pre-compute effective styles & publish to Explorer hook ONLY when changed or forced.
    let mut policy_specs = Vec::with_capacity(taskbars.len());
    let mut policy_sig = Vec::with_capacity(taskbars.len());
    let mut tray_hwnds = Vec::with_capacity(taskbars.len());
    for (&tray_id, tb) in taskbars.iter_mut() {
        if !win32_api::is_valid_window(tb.tray_hwnd) || !win32_api::is_valid_window(tb.tasklist_hwnd) {
            continue;
        }
        if (force_style || tb.screen_w <= 0 || tb.screen_h <= 0)
            && let Some(mon) = win32_api::monitor_info_for_window(tb.tray_hwnd)
        {
            tb.monitor_name = mon.name;
            tb.screen_w = mon.bounds.right - mon.bounds.left;
            tb.screen_h = mon.bounds.bottom - mon.bounds.top;
        }
        let prev_has_maximized = tb.has_maximized;
        tb.has_maximized = max_monitors.iter().any(|m| m == &tb.monitor_name);
        if tb.has_maximized != prev_has_maximized {
            tb.composition_synced = false;
            tb.last_applied_style = None;
        }
        tb.is_fullscreen = fullscreen_monitors.iter().any(|m| m == &tb.monitor_name);
        let effective_style = if cfg.paused || tb.is_fullscreen {
            TaskbarStyleMode::Default
        } else if cfg.default_style_on_maximized && tb.has_maximized {
            cfg.maximized_style
        } else {
            cfg.taskbar_style
        };
        tb.last_effective_style = effective_style;
        tray_hwnds.push(tb.tray_hwnd);
        policy_sig.push((tray_id, effective_style, cfg.style_color));
        policy_specs.push(TaskbarPolicySpec {
            hwnd: tb.tray_hwnd,
            mode: effective_style,
            color: cfg.style_color,
        });
    }
    policy_sig.sort_unstable_by_key(|&(id, _, _)| id);
    if let Some(hook) = &mut modules.hook {
        if force_style || *last_policy_sig != policy_sig || !hook.is_hook_loaded() {
            hook.publish_policies(&policy_specs);
            hook.ensure_attached(&tray_hwnds);
            *last_policy_sig = policy_sig;
        }
    } else {
        last_policy_sig.clear();
    }

    for (&tray_id, tb) in taskbars.iter_mut() {
        if !win32_api::is_valid_window(tb.tray_hwnd) || !win32_api::is_valid_window(tb.tasklist_hwnd) {
            continue;
        }

        // Visibility toggles (Start button & Tray / Clock).
        sync_visibility(tb, cfg);

        // Total taskbar opacity (bitwise-safe WS_EX_LAYERED).
        let target_opacity = if tb.is_primary { cfg.primary_opacity } else { cfg.secondary_opacity };
        if tb.last_opacity != Some(target_opacity) {
            win32_api::set_window_opacity(tb.tray_hwnd, target_opacity);
            tb.last_opacity = Some(target_opacity);
        }

        // Composition style (Transparent / Blur / Acrylic / Gradient / Opaque / Default).
        let effective_style = tb.last_effective_style;

        let style_pair = (effective_style, cfg.style_color);
        let periodic_glass_heal = effective_style == TaskbarStyleMode::LiquidGlass
            && !tb.fullscreen_covered
            && tb.last_style_reassert.is_none_or(|t| t.elapsed() >= Duration::from_secs(6));
        if force_style || tb.last_applied_style != Some(style_pair) || periodic_glass_heal {
            if effective_style == TaskbarStyleMode::Default {
                if tb.last_applied_style.is_some_and(|(m, _)| m != TaskbarStyleMode::Default) {
                    win32_api::reset_taskbar_composition(tb.tray_hwnd);
                }
                tb.composition_synced = false;
            } else if effective_style == TaskbarStyleMode::LiquidGlass {
                // Keep Shell_TrayWnd transparent so icons float cleanly over our optical glass lens.
                // Periodic re-assertion heals silent Explorer DWM resets (UAC, display wake, Win+Tab).
                win32_api::apply_accent_style(
                    tb.tray_hwnd,
                    TaskbarStyleMode::Transparent,
                    crate::config::RgbaColor::default(),
                );
                tb.last_style_reassert = Some(Instant::now());
            } else {
                win32_api::apply_accent_style(tb.tray_hwnd, effective_style, cfg.style_color);
                tb.last_style_reassert = Some(Instant::now());
            }
            tb.last_applied_style = Some(style_pair);
        }

        // Measure orientation & icons bounds via MSAA.
        let Some(tray_rect) = win32_api::get_window_rect(tb.tray_hwnd) else { continue };
        let Some(parent_rect) = win32_api::get_window_rect(tb.parent_hwnd) else { continue };
        let tray_w = (tray_rect.right - tray_rect.left).max(1);
        let tray_h = (tray_rect.bottom - tray_rect.top).max(1);
        let new_orientation = if tray_h > tray_w {
            Orientation::Vertical
        } else {
            Orientation::Horizontal
        };
        let orientation_changed = new_orientation != tb.orientation;
        tb.orientation = new_orientation;
        tb.last_tray_rect = tray_rect;
        tb.last_parent_rect = parent_rect;
        tb.last_effective_style = effective_style;
        tb.last_target_opacity = target_opacity;

        if tb.accessible.is_none() {
            tb.accessible = win32_api::accessible_from_window(tb.tasklist_hwnd);
        }
        let bounds = tb
            .accessible
            .as_ref()
            .and_then(|acc| {
                win32_api::measure_tasklist_icons_bounds(acc, tb.orientation == Orientation::Horizontal)
            })
            .unwrap_or(win32_api::IconsBounds {
                start_offset: tb.icons_start_offset,
                span: tb.icons_span,
            });
        tb.icons_start_offset = bounds.start_offset;
        tb.icons_span = bounds.span;

        let should_center = should_center_taskbar(tb, cfg, os_profile);
        let desired_pos = if should_center {
            compute_target_position(
                tb,
                cfg,
                tray_rect,
                parent_rect,
                bounds.start_offset,
                bounds.span,
                primary_tray_w,
            )
        } else {
            0
        };

        // If Explorer snapped the taskbar back to 0 or orientation flipped (dragged between edges), sync cleanly.
        let actual_pos = current_relative_pos(tb.tasklist_hwnd, tb.parent_hwnd, tb.orientation);
        if orientation_changed {
            tb.anim_start = None;
            tb.current_pos = f64::from(desired_pos);
            tb.target_pos = desired_pos;
            tb.current_span = f64::from(bounds.span);
            tb.target_span = bounds.span;
            tb.last_region_sig = None;
            apply_position(tb, desired_pos);
        } else {
            if tb.current_span <= 0.0 && bounds.span > 0 {
                tb.current_span = f64::from(bounds.span);
                tb.target_span = bounds.span;
            }
            if tb.anim_start.is_none() && (actual_pos - tb.current_pos.round() as i32).abs() > 2 {
                tb.current_pos = f64::from(actual_pos);
            }

            let pos_delta = (desired_pos - tb.target_pos).abs();
            let span_delta = (bounds.span - tb.target_span).abs();
            let actual_delta = (desired_pos - actual_pos).abs();
            if pos_delta <= 1 && span_delta <= 1 && tb.anim_start.is_none() && actual_delta > 1 {
                // Explorer reset tasklist position (relayout); snap back immediately without animating from 0.
                tb.current_pos = f64::from(desired_pos);
                apply_position(tb, desired_pos);
            } else if pos_delta > 1 || span_delta > 1 || (tb.anim_start.is_none() && actual_delta > 1) {
                let anim_style = if on_battery {
                    &cfg.on_battery_animation_style
                } else {
                    &cfg.animation_style
                };
                tb.target_pos = desired_pos;
                tb.target_span = bounds.span;
                if easings::eval_named(anim_style, 0.5, &cfg.custom_curve).is_none() || cfg.animation_speed_ms <= 1 {
                    tb.anim_start = None;
                    tb.current_pos = f64::from(desired_pos);
                    tb.current_span = f64::from(bounds.span);
                    apply_position(tb, desired_pos);
                } else {
                    tb.start_pos = tb.current_pos;
                    tb.start_span = tb.current_span;
                    tb.anim_start = Some(Instant::now());
                    tb.anim_duration_ms = cfg.animation_speed_ms;
                    tb.anim_style.clone_from(anim_style);
                }
            }
        }

        let smart_frame = modules
            .smart_autohide
            .as_ref()
            .and_then(|sa| sa.monitor_frame(tray_id));
        let smart_hidden = smart_frame.is_some_and(|f| f.fully_hidden);
        let smart_sliding = smart_frame.is_some_and(|f| f.animating || f.slide_progress > 0.005);
        let smart_suppress_aux = smart_frame.is_some_and(|f| f.suppress_aux_overlays);
        let autohidden = smart_hidden || win32_api::is_taskbar_autohidden(tb.tray_hwnd, tray_rect);
        let fs_state = if autohidden || smart_sliding {
            win32_api::TaskbarFullscreenState::None
        } else {
            win32_api::inspect_taskbar_fullscreen(tb.tray_hwnd)
        };
        match fs_state {
            win32_api::TaskbarFullscreenState::CoveredBehind(_) => {
                tb.fullscreen_covered = true;
            }
            win32_api::TaskbarFullscreenState::CoveredNeedsDemote(fs_hwnd) => {
                win32_api::mark_fullscreen_window(fs_hwnd, true);
                win32_api::demote_window_behind(tb.tray_hwnd, fs_hwnd);
                tb.demoted_for_fullscreen = true;
                tb.fullscreen_covered = true;
            }
            win32_api::TaskbarFullscreenState::None => {
                let exited_fs = tb.fullscreen_covered;
                if tb.demoted_for_fullscreen
                    || tb.fullscreen_covered
                    || (!autohidden && !win32_api::is_window_topmost(tb.tray_hwnd))
                {
                    win32_api::promote_window_topmost(tb.tray_hwnd);
                    tb.demoted_for_fullscreen = false;
                }
                tb.fullscreen_covered = false;
                if exited_fs {
                    tb.composition_synced = false;
                    tb.last_applied_style = None;
                }
            }
        }

        // Render region & Liquid Glass using live animated (current_pos, current_span) so the pill expands smoothly.
        let render_pos = tb.current_pos.round() as i32;
        let render_span = tb.current_span.round() as i32;
        if !autohidden {
            sync_region(
                tb,
                cfg,
                os_profile,
                tray_rect,
                parent_rect,
                render_pos,
                tb.icons_start_offset,
                render_span,
                primary_tray_w,
            );
        }

        // On Windows 10, Explorer's primary Shell_TrayWnd can stay solid black after an external
        // SetWindowCompositionAttribute until Explorer itself rebuilds its DWM backdrop (e.g. when
        // a maximized window restores). Triggering WM_DWMCOMPOSITIONCHANGED once our WCA hook is
        // active and the taskbar is exposed forces CTray to rebuild synchronously with zero flicker.
        if effective_style != TaskbarStyleMode::Default
            && !autohidden
            && !tb.fullscreen_covered
            && !tb.composition_synced
            && modules.hook_diagnostics().status == "active"
        {
            win32_api::notify_composition_changed(tb.tray_hwnd);
            tb.composition_synced = true;
        }

        if effective_style == TaskbarStyleMode::LiquidGlass && !autohidden && !tb.fullscreen_covered {
            if smart_sliding {
                modules
                    .glass
                    .set_offset_for(tray_id, tray_rect.left, tray_rect.top);
            } else {
                let pills = compute_glass_pills(
                    tb,
                    cfg,
                    tray_rect,
                    parent_rect,
                    render_pos,
                    tb.icons_start_offset,
                    render_span,
                    primary_tray_w,
                    true,
                );
                modules.glass.update(GlassUpdate {
                    tray_id,
                    tray_hwnd: tb.tray_hwnd,
                    tray_rect,
                    pills,
                    cfg,
                    opacity: target_opacity,
                    force_redraw: false,
                    animating: tb.anim_start.is_some(),
                    on_battery,
                });
            }
        } else {
            modules.glass.hide_for(tray_id);
        }

        if !tb.is_primary
            && cfg.mirror_tray_to_secondary
            && !cfg.paused
            && !cfg.hide_secondary_tray
            && !tb.is_fullscreen
            && !autohidden
            && !smart_suppress_aux
            && tb.orientation == Orientation::Horizontal
            && let Some((notify_hwnd, src_rect)) = primary_notify
        {
            let tray_w = tray_rect.right - tray_rect.left;
            let src_w = (src_rect.right - src_rect.left).min(tray_w / 2).max(16);
            let dst_rect = RECT {
                left: (tray_rect.right - src_w).max(tray_rect.left),
                top: tray_rect.top,
                right: tray_rect.right,
                bottom: tray_rect.bottom,
            };
            mirror_targets.push(MirrorTarget {
                tray_id,
                dst_rect,
                src_notify_hwnd: win32_api::hwnd_to_u64(notify_hwnd),
                src_rect,
                occluded: tb.fullscreen_covered,
            });
        }

        if modules.mini_monitor.is_some()
            && !cfg.paused
            && tb.orientation == Orientation::Horizontal
            && matches_mini_monitor_mode(&cfg.mini_monitor_mode, tb.is_primary)
            && let Some((dst_rect, fits)) = compute_mini_monitor_rect(
                tb,
                cfg,
                tray_rect,
                parent_rect,
                render_pos,
                tb.icons_start_offset,
                render_span,
                primary_notify,
            )
        {
            mini_targets.push(MiniMonitorTarget {
                tray_id,
                is_primary: tb.is_primary,
                dst_rect,
                occluded: tb.fullscreen_covered
                    || tb.is_fullscreen
                    || autohidden
                    || smart_suppress_aux
                    || !fits,
            });
        }
    }
    if let Some(mirror) = &mut modules.tray_mirror {
        mirror.sync_targets(mirror_targets);
    }
    if let Some(mon) = &mut modules.mini_monitor {
        mon.sync_targets(mini_targets);
    }
}

fn matches_mini_monitor_mode(mode: &str, is_primary: bool) -> bool {
    match mode {
        "all" => true,
        "primary" => is_primary,
        "secondary" => !is_primary,
        _ => false,
    }
}

#[allow(clippy::too_many_arguments)]
fn compute_mini_monitor_rect(
    tb: &TaskbarState,
    cfg: &Config,
    tray_rect: RECT,
    parent_rect: RECT,
    render_pos: i32,
    icons_start_offset: i32,
    render_span: i32,
    primary_notify: Option<(HWND, RECT)>,
) -> Option<(RECT, bool)> {
    let tray_w = tray_rect.right - tray_rect.left;
    let tray_h = tray_rect.bottom - tray_rect.top;
    if tray_w < 120 || tray_h < 20 {
        return None;
    }
    let strip_w = crate::mini_monitor::compute_strip_width(cfg, tray_h);
    if strip_w <= 0 {
        return None;
    }
    let right_anchor = if tb.is_primary {
        if !cfg.hide_primary_tray
            && let Some((_, nr)) = primary_notify
            && nr.left > tray_rect.left
            && nr.left < tray_rect.right
        {
            nr.left
        } else {
            tray_rect.right - 4
        }
    } else if !cfg.hide_secondary_tray
        && cfg.mirror_tray_to_secondary
        && let Some((_, src_rect)) = primary_notify
    {
        let src_w = (src_rect.right - src_rect.left).min(tray_w / 2).max(16);
        (tray_rect.right - src_w).max(tray_rect.left)
    } else if !cfg.hide_secondary_tray
        && let Some(clk) = win32_api::find_child_by_class(tb.tray_hwnd, "ClockButton")
        && let Some(cr) = win32_api::get_window_rect(clk)
        && cr.left > tray_rect.left
        && cr.left < tray_rect.right
    {
        cr.left
    } else {
        tray_rect.right - 4
    };

    let right = (right_anchor - 6).min(tray_rect.right - 4);
    let left = right - strip_w;
    let icons_right = if render_span > 0 {
        parent_rect.left + render_pos + icons_start_offset + render_span
    } else {
        tray_rect.left + 48
    };
    let fits = left >= icons_right + 8 && left >= tray_rect.left + 48;
    Some((
        RECT {
            left,
            top: tray_rect.top,
            right,
            bottom: tray_rect.bottom,
        },
        fits,
    ))
}

fn primary_tray_notify_info(taskbars: &HashMap<u64, TaskbarState>) -> Option<(HWND, RECT)> {
    let primary_hwnd = taskbars
        .values()
        .find(|t| t.is_primary)
        .map(|t| t.tray_hwnd)
        .or_else(|| win32_api::find_window_by_class("Shell_TrayWnd"))?;
    let notify = win32_api::find_child_by_class(primary_hwnd, "TrayNotifyWnd")?;
    let rect = win32_api::get_window_rect(notify)?;
    if rect.right > rect.left + 16 && rect.bottom > rect.top + 12 {
        Some((notify, rect))
    } else {
        None
    }
}

fn should_center_taskbar(tb: &TaskbarState, cfg: &Config, os_profile: &OsProfile) -> bool {
    if os_profile.is_win11_xaml_taskbar || cfg.paused || cfg.dont_center || tb.is_fullscreen {
        return false;
    }
    if cfg.skip_resolutions.contains(&tb.screen_w) {
        return false;
    }
    if cfg.center_primary_only && !tb.is_primary {
        return false;
    }
    if cfg.center_secondary_only && tb.is_primary {
        return false;
    }
    true
}

fn compute_target_position(
    tb: &TaskbarState,
    cfg: &Config,
    tray_rect: RECT,
    parent_rect: RECT,
    icons_start_offset: i32,
    icons_span: i32,
    primary_tray_w: i32,
) -> i32 {
    if icons_span <= 0 {
        return 0;
    }
    let horizontal = tb.orientation == Orientation::Horizontal;
    let tray_span = if horizontal {
        tray_rect.right - tray_rect.left
    } else {
        tray_rect.bottom - tray_rect.top
    };
    let mut parent_span = if horizontal {
        parent_rect.right - parent_rect.left
    } else {
        parent_rect.bottom - parent_rect.top
    };
    let parent_offset = if horizontal {
        parent_rect.left - tray_rect.left
    } else {
        parent_rect.top - tray_rect.top
    };
    let user_offset = if tb.is_primary {
        cfg.primary_offset
    } else {
        cfg.secondary_offset
    };

    let mirror_span = if !tb.is_primary
        && horizontal
        && cfg.mirror_tray_to_secondary
        && !cfg.hide_secondary_tray
        && primary_tray_w > 0
    {
        primary_tray_w.min(tray_span / 2)
    } else {
        0
    };
    if mirror_span > 0 {
        let usable_right = (tray_span - parent_offset - mirror_span).max(0);
        parent_span = parent_span.min(usable_right);
    }

    let usable_in_between = if cfg.center_in_between {
        if tb.is_primary {
            let tray_notify_span = win32_api::find_child_by_class(tb.tray_hwnd, "TrayNotifyWnd")
                .and_then(win32_api::get_window_rect)
                .map(|r| if horizontal { r.right - r.left } else { r.bottom - r.top })
                .unwrap_or(0);
            let news_span = win32_api::find_child_by_class(tb.tray_hwnd, "DynamicContent1")
                .and_then(win32_api::get_window_rect)
                .map(|r| if horizontal { r.right - r.left } else { r.bottom - r.top })
                .unwrap_or(0);
            Some((tray_span - parent_offset - tray_notify_span - news_span).max(0))
        } else if mirror_span > 0 {
            Some((tray_span - parent_offset - mirror_span).max(0))
        } else {
            None
        }
    } else {
        None
    };

    compute_centered_pos_pure(
        tray_span,
        parent_span,
        parent_offset,
        icons_start_offset,
        icons_span,
        user_offset,
        usable_in_between,
        cfg.revert_beyond_tray,
    )
}

#[allow(clippy::too_many_arguments)]
fn compute_centered_pos_pure(
    tray_span: i32,
    parent_span: i32,
    parent_offset: i32,
    icons_start_offset: i32,
    icons_span: i32,
    user_offset: i32,
    usable_in_between: Option<i32>,
    revert_beyond_tray: bool,
) -> i32 {
    if icons_span <= 0 {
        return 0;
    }
    let mut pos = match usable_in_between {
        Some(usable_span) => (usable_span - icons_span) / 2 - icons_start_offset + user_offset,
        None => (tray_span / 2) - (icons_span / 2) - parent_offset - icons_start_offset + user_offset,
    };
    if pos < 0 {
        pos = 0;
    }
    if revert_beyond_tray && (pos + icons_start_offset + icons_span) >= parent_span {
        return 0;
    }
    pos
}

fn sync_visibility(tb: &mut TaskbarState, cfg: &Config) {
    let hide_start = !cfg.paused
        && if tb.is_primary {
            cfg.hide_primary_start
        } else {
            cfg.hide_secondary_start
        };
    let hide_tray = !cfg.paused
        && if tb.is_primary {
            cfg.hide_primary_tray
        } else {
            cfg.hide_secondary_tray || cfg.mirror_tray_to_secondary
        };

    if tb.last_hide_start != Some(hide_start) {
        if let Some(start_hwnd) = win32_api::find_child_by_class(tb.tray_hwnd, "Start") {
            win32_api::set_window_visible(start_hwnd, !hide_start);
        }
        tb.last_hide_start = Some(hide_start);
    }
    let cls = if tb.is_primary { "TrayNotifyWnd" } else { "ClockButton" };
    if tb.last_hide_tray != Some(hide_tray) {
        if let Some(tray_area) = win32_api::find_child_by_class(tb.tray_hwnd, cls) {
            win32_api::set_window_visible(tray_area, !hide_tray);
        }
        tb.last_hide_tray = Some(hide_tray);
    } else if hide_tray && !tb.is_primary
        && let Some(tray_area) = win32_api::find_child_by_class(tb.tray_hwnd, cls)
        && win32_api::is_window_visible(tray_area)
    {
        // Explorer can re-show secondary ClockButton on layout/monitor changes; keep it hidden under our mirror.
        win32_api::set_window_visible(tray_area, false);
    }
}

#[allow(clippy::too_many_arguments)]
fn sync_region(
    tb: &mut TaskbarState,
    cfg: &Config,
    os_profile: &OsProfile,
    tray_rect: RECT,
    parent_rect: RECT,
    pos: i32,
    icons_start_offset: i32,
    icons_span: i32,
    primary_tray_w: i32,
) {
    // In LiquidGlass, Transparent, or Windows 11 XAML taskbar, skipping SetWindowRgn avoids
    // 1-bit jagged corners, preserves XAML islands, and keeps 100% of screen edges clickable.
    let skip_rgn = os_profile.is_win11_xaml_taskbar
        || matches!(
            tb.last_effective_style,
            TaskbarStyleMode::LiquidGlass | TaskbarStyleMode::Transparent
        );
    let use_segments = !cfg.paused && cfg.taskbar_segments;
    let rounding = if cfg.paused { 0 } else { cfg.taskbar_rounding };
    let tray_w = tray_rect.right - tray_rect.left;
    let tray_h = tray_rect.bottom - tray_rect.top;

    if skip_rgn || (!use_segments && rounding == 0) {
        // On startup repair (!region_initialized) or when turning off segments/rounding, clear any stale region.
        if !tb.region_initialized || tb.last_region_sig.is_some() {
            win32_api::clear_window_region(tb.tray_hwnd);
            tb.last_region_sig = None;
            tb.region_initialized = true;
        }
        return;
    }
    tb.region_initialized = true;

    let sig = RegionSig {
        use_segments,
        rounding,
        pos,
        start_offset: icons_start_offset,
        span: icons_span,
        left: tray_rect.left,
        top: tray_rect.top,
        dims: tray_w * 31 + tray_h,
    };
    if tb.last_region_sig == Some(sig) {
        return;
    }

    let mode_changed = tb.last_region_sig.is_none_or(|prev| {
        prev.use_segments != use_segments || prev.rounding != rounding
    });

    let applied = if use_segments {
        let pills = compute_glass_pills(
            tb,
            cfg,
            tray_rect,
            parent_rect,
            pos,
            icons_start_offset,
            icons_span,
            primary_tray_w,
            false,
        );
        apply_pills_region(tb.tray_hwnd, &pills, tray_w, tray_h)
    } else if let Some(mut rgn) = OwnedRegion::round_rect(0, 0, tray_w, tray_h, rounding) {
        // Preserve bottom-left Start corner and bottom-right Show Desktop corner for Fitts's law.
        if rounding > 0 && tray_h > 2 && tray_w > 2 {
            if let Some(bl) = OwnedRegion::rect(0, tray_h - 1, 2, tray_h) {
                rgn.union_with(&bl);
            }
            if let Some(br) = OwnedRegion::rect(tray_w - 2, tray_h - 1, tray_w, tray_h) {
                rgn.union_with(&br);
            }
        }
        rgn.apply_to(tb.tray_hwnd)
    } else {
        false
    };

    if applied {
        tb.last_region_sig = Some(sig);
        if mode_changed && cfg.taskbar_style != TaskbarStyleMode::Default {
            win32_api::notify_composition_changed(tb.tray_hwnd);
        }
    }
}

fn apply_pills_region(tray_hwnd: HWND, pills: &[GlassPill], tray_w: i32, tray_h: i32) -> bool {
    let Some(mut total) = OwnedRegion::rect(0, 0, 0, 0) else {
        return false;
    };
    for p in pills {
        if p.x2 > p.x1
            && p.y2 > p.y1
            && let Some(s) = OwnedRegion::round_rect(p.x1, p.y1, p.x2, p.y2, p.radius)
        {
            total.union_with(&s);
            // Keep Fitts's law screen-corner hit pixels for Start (left edge) & Show Desktop (right edge).
            if p.radius > 0 && p.x1 == 0 && tray_h > 1
                && let Some(bl) = OwnedRegion::rect(0, tray_h - 1, 2, tray_h)
            {
                total.union_with(&bl);
            }
            if p.radius > 0 && p.x2 >= tray_w && tray_h > 1
                && let Some(br) = OwnedRegion::rect((tray_w - 2).max(0), tray_h - 1, tray_w, tray_h)
            {
                total.union_with(&br);
            }
        }
    }
    total.apply_to(tray_hwnd)
}

/// Lightweight 20Hz cursor/edge check used only while at least one monitor is hidden or peeking.
/// Returns `true` when any monitor's visibility phase changed and needs a full overlay sync.
fn sync_smart_autohide_light(
    taskbars: &HashMap<u64, TaskbarState>,
    modules: &mut ModuleRuntime,
) -> bool {
    let Some(sa) = &mut modules.smart_autohide else {
        return false;
    };
    let prev: Vec<(u64, bool, bool)> = taskbars
        .keys()
        .map(|&id| {
            let f = sa.monitor_frame(id);
            (
                id,
                f.is_some_and(|x| x.fully_hidden),
                f.is_some_and(|x| x.suppress_aux_overlays),
            )
        })
        .collect();
    let inputs: Vec<TaskbarSyncInput> = taskbars
        .iter()
        .filter_map(|(&tray_id, tb)| {
            if !win32_api::is_valid_window(tb.tray_hwnd) {
                return None;
            }
            let rect = win32_api::get_window_rect(tb.tray_hwnd).unwrap_or(tb.last_tray_rect);
            Some(TaskbarSyncInput {
                tray_id,
                tray_hwnd: tb.tray_hwnd,
                is_primary: tb.is_primary,
                current_tray_rect: rect,
            })
        })
        .collect();
    sa.evaluate_and_sync(&inputs);
    prev.iter().any(|&(id, was_hidden, was_sup)| {
        let f = sa.monitor_frame(id);
        f.is_some_and(|x| x.fully_hidden) != was_hidden
            || f.is_some_and(|x| x.suppress_aux_overlays) != was_sup
    })
}

/// Fast-path refresh for live wallpaper Liquid Glass backdrops without triggering MSAA enumeration.
fn refresh_live_glass_only(
    taskbars: &HashMap<u64, TaskbarState>,
    glass: &mut LiquidGlassManager,
    smart_autohide: Option<&SmartAutohideController>,
    cfg: &Config,
    on_battery: bool,
) {
    let primary_tray_w = primary_tray_notify_info(taskbars)
        .map(|(_, r)| (r.right - r.left).max(0))
        .unwrap_or(0);
    for (&tray_id, tb) in taskbars {
        if tb.last_effective_style != TaskbarStyleMode::LiquidGlass || tb.fullscreen_covered {
            continue;
        }
        if smart_autohide.is_some_and(|sa| sa.is_hidden_or_sliding(tray_id)) {
            continue;
        }
        if tb.last_tray_rect.right <= tb.last_tray_rect.left
            || tb.last_tray_rect.bottom <= tb.last_tray_rect.top
            || win32_api::is_taskbar_autohidden(tb.tray_hwnd, tb.last_tray_rect)
        {
            continue;
        }
        // If Explorer's RudeApp manager asynchronously stripped WS_EX_TOPMOST while a flyout
        // keeps the monitor non-fullscreen, restore topmost BEFORE LiquidGlass syncs its band.
        if !win32_api::is_window_topmost(tb.tray_hwnd)
            && win32_api::inspect_taskbar_fullscreen(tb.tray_hwnd)
                == win32_api::TaskbarFullscreenState::None
        {
            win32_api::promote_window_topmost(tb.tray_hwnd);
        }
        let render_pos = tb.current_pos.round() as i32;
        let render_span = tb.current_span.round() as i32;
        let pills = compute_glass_pills(
            tb,
            cfg,
            tb.last_tray_rect,
            tb.last_parent_rect,
            render_pos,
            tb.icons_start_offset,
            render_span,
            primary_tray_w,
            true,
        );
        glass.update(GlassUpdate {
            tray_id,
            tray_hwnd: tb.tray_hwnd,
            tray_rect: tb.last_tray_rect,
            pills,
            cfg,
            opacity: tb.last_target_opacity,
            force_redraw: false,
            animating: tb.anim_start.is_some(),
            on_battery,
        });
    }
}

fn step_animations(
    taskbars: &mut HashMap<u64, TaskbarState>,
    glass: &mut LiquidGlassManager,
    smart_autohide: Option<&SmartAutohideController>,
    cfg: &Config,
    os_profile: &OsProfile,
    on_battery: bool,
) {
    let now = Instant::now();
    let primary_tray_w = primary_tray_notify_info(taskbars)
        .map(|(_, r)| (r.right - r.left).max(0))
        .unwrap_or(0);
    for (&tray_id, tb) in taskbars.iter_mut() {
        let Some(started) = tb.anim_start else { continue };
        let elapsed_ms = now.saturating_duration_since(started).as_secs_f64() * 1000.0;
        let duration_ms = f64::from(tb.anim_duration_ms.max(1));

        let still_animating = if elapsed_ms >= duration_ms {
            tb.current_pos = f64::from(tb.target_pos);
            tb.current_span = f64::from(tb.target_span);
            tb.anim_start = None;
            false
        } else {
            let progress = (elapsed_ms / duration_ms).clamp(0.0, 1.0);
            let ease = easings::eval_named(&tb.anim_style, progress, &cfg.custom_curve).unwrap_or(1.0);
            tb.current_pos = tb.start_pos + (f64::from(tb.target_pos) - tb.start_pos) * ease;
            tb.current_span = tb.start_span + (f64::from(tb.target_span) - tb.start_span) * ease;
            true
        };

        let cur_pos = tb.current_pos.round() as i32;
        let cur_span = tb.current_span.round() as i32;
        apply_position(tb, cur_pos);

        if tb.last_tray_rect.right > tb.last_tray_rect.left
            && tb.last_tray_rect.bottom > tb.last_tray_rect.top
            && !smart_autohide.is_some_and(|sa| sa.is_hidden_or_sliding(tray_id))
            && !win32_api::is_taskbar_autohidden(tb.tray_hwnd, tb.last_tray_rect)
        {
            // Throttle cross-process synchronous SetWindowRgn to ~30Hz during 240Hz animations;
            // always apply exact final region when animation completes.
            if !still_animating
                || tb
                    .last_region_anim_push
                    .is_none_or(|t| t.elapsed() >= Duration::from_millis(33))
            {
                sync_region(
                    tb,
                    cfg,
                    os_profile,
                    tb.last_tray_rect,
                    tb.last_parent_rect,
                    cur_pos,
                    tb.icons_start_offset,
                    cur_span,
                    primary_tray_w,
                );
                tb.last_region_anim_push = Some(now);
            }
            // Throttle Liquid Glass CPU pixel shader to ~60Hz during 240Hz icon slides
            // while icons keep sliding at full VSync; always paint exact final frame on completion.
            if tb.last_effective_style == TaskbarStyleMode::LiquidGlass
                && !tb.fullscreen_covered
                && (!still_animating
                    || tb
                        .last_glass_anim_push
                        .is_none_or(|t| t.elapsed() >= Duration::from_millis(16)))
            {
                let pills = compute_glass_pills(
                    tb,
                    cfg,
                    tb.last_tray_rect,
                    tb.last_parent_rect,
                    cur_pos,
                    tb.icons_start_offset,
                    cur_span,
                    primary_tray_w,
                    true,
                );
                glass.update(GlassUpdate {
                    tray_id,
                    tray_hwnd: tb.tray_hwnd,
                    tray_rect: tb.last_tray_rect,
                    pills,
                    cfg,
                    opacity: tb.last_target_opacity,
                    force_redraw: false,
                    animating: still_animating,
                    on_battery,
                });
                tb.last_glass_anim_push = Some(now);
            }
        }
    }
}

fn apply_position(tb: &TaskbarState, pos: i32) {
    match tb.orientation {
        Orientation::Horizontal => win32_api::set_window_pos_xy(tb.tasklist_hwnd, pos, 0),
        Orientation::Vertical => win32_api::set_window_pos_xy(tb.tasklist_hwnd, 0, pos),
    }
}

fn revert_positions_and_styles(taskbars: &mut HashMap<u64, TaskbarState>) {
    for tb in taskbars.values_mut() {
        tb.anim_start = None;
        tb.target_pos = 0;
        tb.current_pos = 0.0;
        if win32_api::is_valid_window(tb.tasklist_hwnd) {
            win32_api::set_window_pos_xy(tb.tasklist_hwnd, 0, 0);
        }
        if win32_api::is_valid_window(tb.tray_hwnd) {
            if tb.demoted_for_fullscreen
                && win32_api::inspect_taskbar_fullscreen(tb.tray_hwnd)
                    == win32_api::TaskbarFullscreenState::None
            {
                win32_api::promote_window_topmost(tb.tray_hwnd);
            }
            tb.demoted_for_fullscreen = false;
            win32_api::clear_window_region(tb.tray_hwnd);
            win32_api::set_window_opacity(tb.tray_hwnd, 100);
            win32_api::reset_taskbar_composition(tb.tray_hwnd);
            if let Some(s) = win32_api::find_child_by_class(tb.tray_hwnd, "Start") {
                win32_api::set_window_visible(s, true);
            }
            let cls = if tb.is_primary { "TrayNotifyWnd" } else { "ClockButton" };
            if let Some(t) = win32_api::find_child_by_class(tb.tray_hwnd, cls) {
                win32_api::set_window_visible(t, true);
            }
        }
        tb.last_applied_style = None;
        tb.composition_synced = false;
        tb.last_opacity = None;
        tb.last_region_sig = None;
        tb.last_hide_start = Some(false);
        tb.last_hide_tray = Some(false);
    }
}

fn compute_icons_pill_pure(
    horizontal: bool,
    tray_size: (i32, i32),
    parent_offset: i32,
    pos: i32,
    icons_start_offset: i32,
    icons_span: i32,
    radius: i32,
) -> Option<GlassPill> {
    let (tray_w, tray_h) = tray_size;
    if icons_span <= 0 {
        return None;
    }
    // Symmetric breathing room around first/last icons + full cross-axis height so
    // Explorer's active-app highlight and bottom bar sit flush inside the capsule.
    let pad = if radius > 0 { (radius / 2).clamp(6, 10) } else { 6 };
    if horizontal {
        let x1 = (parent_offset + pos + icons_start_offset - pad).max(0);
        let x2 = (parent_offset + pos + icons_start_offset + icons_span + pad).min(tray_w);
        (x2 > x1).then_some(GlassPill { x1, y1: 0, x2, y2: tray_h, radius })
    } else {
        let y1 = (parent_offset + pos + icons_start_offset - pad).max(0);
        let y2 = (parent_offset + pos + icons_start_offset + icons_span + pad).min(tray_h);
        (y2 > y1).then_some(GlassPill { x1: 0, y1, x2: tray_w, y2, radius })
    }
}

#[allow(clippy::too_many_arguments)]
fn compute_glass_pills(
    tb: &TaskbarState,
    cfg: &Config,
    tray_rect: RECT,
    parent_rect: RECT,
    pos: i32,
    icons_start_offset: i32,
    icons_span: i32,
    primary_tray_w: i32,
    for_glass: bool,
) -> Vec<GlassPill> {
    let tray_w = tray_rect.right - tray_rect.left;
    let tray_h = tray_rect.bottom - tray_rect.top;
    let radius = cfg.taskbar_rounding.max(if cfg.taskbar_segments { 12 } else { 0 });

    if !cfg.taskbar_segments {
        let inset_y = if for_glass && radius > 0 && tray_h >= 24 { 1 } else { 0 };
        let inset_x = if for_glass && radius > 0 && tray_w >= 24 { 1 } else { 0 };
        return vec![GlassPill {
            x1: inset_x,
            y1: inset_y,
            x2: (tray_w - inset_x).max(1),
            y2: (tray_h - inset_y).max(1),
            radius,
        }];
    }

    let mut pills = Vec::with_capacity(3);
    let horizontal = tb.orientation == Orientation::Horizontal;
    // 1px inset on LiquidGlass segmented capsules ensures smooth 1.5px AA on all 4 corners
    // without touching the outer bitmap border (hit-testing stays full-height on Shell_TrayWnd).
    let inset_y = if for_glass && horizontal && tray_h >= 24 { 1 } else { 0 };
    let inset_x = if for_glass && !horizontal && tray_w >= 24 { 1 } else { 0 };
    let parent_offset = if horizontal {
        parent_rect.left - tray_rect.left
    } else {
        parent_rect.top - tray_rect.top
    };

    if let Some(mut p) = compute_icons_pill_pure(
        horizontal,
        (tray_w, tray_h),
        parent_offset,
        pos,
        icons_start_offset,
        icons_span,
        radius,
    ) {
        p.y1 = (p.y1 + inset_y).min(tray_h - 1);
        p.y2 = (p.y2 - inset_y).max(p.y1 + 1);
        p.x1 = (p.x1 + inset_x).min(tray_w - 1);
        p.x2 = (p.x2 - inset_x).max(p.x1 + 1);
        pills.push(p);
    }

    if tb.last_hide_start != Some(true)
        && let Some(start_hwnd) = win32_api::find_child_by_class(tb.tray_hwnd, "Start")
        && let Some(r) = win32_api::get_window_rect(start_hwnd)
    {
        let edge_x = if for_glass && horizontal { 1 } else { 0 };
        pills.push(GlassPill {
            x1: (r.left - tray_rect.left).max(edge_x),
            y1: (r.top - tray_rect.top).max(inset_y),
            x2: (r.right - tray_rect.left).min(tray_w - edge_x),
            y2: (r.bottom - tray_rect.top).min(tray_h - inset_y),
            radius,
        });
    }

    let show_tray_pill = if tb.is_primary {
        !cfg.hide_primary_tray
    } else {
        !cfg.hide_secondary_tray
    };
    if show_tray_pill {
        let edge_x = if for_glass && horizontal { 1 } else { 0 };
        let tray_left_rel = if !tb.is_primary && cfg.mirror_tray_to_secondary && horizontal && primary_tray_w > 0 {
            let mirror_w = primary_tray_w.min(tray_w / 2);
            let x1 = (tray_w - mirror_w).max(edge_x);
            pills.push(GlassPill {
                x1,
                y1: inset_y,
                x2: (tray_w - edge_x).max(1),
                y2: (tray_h - inset_y).max(1),
                radius,
            });
            Some(x1)
        } else {
            let tray_cls = if tb.is_primary { "TrayNotifyWnd" } else { "ClockButton" };
            if let Some(t_hwnd) = win32_api::find_child_by_class(tb.tray_hwnd, tray_cls)
                && let Some(r) = win32_api::get_window_rect(t_hwnd)
            {
                let x1 = (r.left - tray_rect.left).max(edge_x);
                pills.push(GlassPill {
                    x1,
                    y1: (r.top - tray_rect.top).max(inset_y),
                    x2: (r.right - tray_rect.left).min(tray_w - edge_x),
                    y2: (r.bottom - tray_rect.top).min(tray_h - inset_y),
                    radius,
                });
                Some(x1)
            } else {
                None
            }
        };

        if horizontal
            && crate::modules::needs_mini_monitor(cfg)
            && matches_mini_monitor_mode(&cfg.mini_monitor_mode, tb.is_primary)
        {
            let strip_w = crate::mini_monitor::compute_strip_width(cfg, tray_h);
            let right_rel = tray_left_rel.unwrap_or(tray_w - edge_x) - 6;
            let left_rel = right_rel - strip_w;
            let icons_right_rel = if icons_span > 0 {
                parent_offset + pos + icons_start_offset + icons_span
            } else {
                48
            };
            if strip_w > 0 && left_rel >= icons_right_rel + 8 && left_rel >= 48 {
                pills.push(GlassPill {
                    x1: left_rel.max(edge_x),
                    y1: inset_y,
                    x2: right_rel.min(tray_w - edge_x),
                    y2: (tray_h - inset_y).max(1),
                    radius,
                });
            }
        }
    }
    pills
}

fn cleanup_all(taskbars: &mut HashMap<u64, TaskbarState>, modules: &mut ModuleRuntime) {
    if let Some(h) = &mut modules.hook {
        h.clear_policies();
    }
    revert_positions_and_styles(taskbars);
    modules.shutdown_all();
    taskbars.clear();
}

fn publish_telemetry(
    taskbars: &HashMap<u64, TaskbarState>,
    cfg: &Config,
    autostart: AutostartStatus,
    legacy_taskbarx_running: bool,
    modules: &ModuleRuntime,
    shared: &Arc<RwLock<EngineTelemetry>>,
) {
    let mut monitors: Vec<MonitorTelemetry> = taskbars
        .iter()
        .map(|(&hwnd, tb)| MonitorTelemetry {
            hwnd,
            name: tb.monitor_name.clone(),
            is_primary: tb.is_primary,
            orientation: tb.orientation.as_str().to_string(),
            screen_width: tb.screen_w,
            screen_height: tb.screen_h,
            icons_span: tb.icons_span,
            target_pos: tb.target_pos,
            current_pos: tb.current_pos.round() as i32,
            has_maximized: tb.has_maximized,
            is_fullscreen: tb.is_fullscreen,
        })
        .collect();
    monitors.sort_by_key(|m| (!m.is_primary, m.name.clone()));

    let diag = modules.hook_diagnostics();
    let snap = EngineTelemetry {
        running: true,
        paused: cfg.paused,
        on_battery: win32_api::is_on_battery(),
        daemon_pid: std::process::id(),
        daemon_ram_kb: win32_api::current_process_ram_kb(),
        autostart_enabled: autostart.enabled,
        autostart_delay_sec: autostart.delay_sec,
        legacy_taskbarx_running,
        hook_status: diag.status.to_string(),
        hook_override_count: diag.override_count,
        monitors,
    };

    if let Ok(mut guard) = shared.write() {
        *guard = snap;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn centers_horizontally_and_vertically_with_start_offset() {
        // Horizontal 1920px taskbar, Start=48px, first icon offset=3px, 9 icons=441px
        let pos_h = compute_centered_pos_pure(1920, 1645, 48, 3, 441, 0, None, true);
        let first_x = 48 + pos_h + 3;
        let last_x = first_x + 441;
        assert!(((first_x + last_x) as f64 / 2.0 - 960.0).abs() <= 1.0);

        // Vertical 1080px taskbar, Start=40px, first icon offset=4px, 6 icons=240px
        let pos_v = compute_centered_pos_pure(1080, 900, 40, 4, 240, 0, None, true);
        let first_y = 40 + pos_v + 4;
        let last_y = first_y + 240;
        assert!(((first_y + last_y) as f64 / 2.0 - 540.0).abs() <= 1.0);
    }

    #[test]
    fn icons_pill_is_symmetric_and_full_cross_axis_height() {
        let pos = compute_centered_pos_pure(1920, 1645, 48, 3, 441, 0, None, true);
        let p = compute_icons_pill_pure(true, (1920, 40), 48, pos, 3, 441, 14).unwrap();
        let first_x = 48 + pos + 3;
        let last_x = first_x + 441;
        // Full taskbar height so Explorer active-app box never protrudes top/bottom
        assert_eq!(p.y1, 0);
        assert_eq!(p.y2, 40);
        // Exact pixel symmetry around the actual icon bounds
        assert_eq!(first_x - p.x1, p.x2 - last_x);

        // Vertical taskbar (62x1080)
        let pv_pos = compute_centered_pos_pure(1080, 900, 40, 4, 240, 0, None, true);
        let pv = compute_icons_pill_pure(false, (62, 1080), 40, pv_pos, 4, 240, 14).unwrap();
        let first_y = 40 + pv_pos + 4;
        let last_y = first_y + 240;
        assert_eq!(pv.x1, 0);
        assert_eq!(pv.x2, 62);
        assert_eq!(first_y - pv.y1, pv.y2 - last_y);
    }

    #[test]
    fn pill_expands_symmetrically_when_new_window_opens() {
        let pos1 = compute_centered_pos_pure(1920, 1645, 48, 3, 441, 0, None, true);
        let pos2 = compute_centered_pos_pure(1920, 1645, 48, 3, 490, 0, None, true);
        let p1 = compute_icons_pill_pure(true, (1920, 40), 48, pos1, 3, 441, 14).unwrap();
        let p2 = compute_icons_pill_pure(true, (1920, 40), 48, pos2, 3, 490, 14).unwrap();
        // Pill grows by +49px total while staying centered around x=960
        assert_eq!((p2.x2 - p2.x1) - (p1.x2 - p1.x1), 49);
        assert!((((p2.x1 + p2.x2) - (p1.x1 + p1.x2)) as f64).abs() <= 2.0);
    }
}
