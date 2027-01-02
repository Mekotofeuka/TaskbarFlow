use crate::easings;
use crate::win32_api;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::Graphics::Gdi::{HMONITOR, MONITOR_DEFAULTTONEAREST, MonitorFromWindow};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VK_LBUTTON, VK_LWIN, VK_RBUTTON, VK_RWIN,
};
use windows::Win32::UI::Shell::{ABM_GETSTATE, ABS_AUTOHIDE, APPBARDATA, SHAppBarMessage};
use windows::Win32::UI::WindowsAndMessaging::{
    EVENT_OBJECT_DESTROY, EVENT_OBJECT_HIDE, EVENT_OBJECT_LOCATIONCHANGE, GWL_EXSTYLE,
    GWL_STYLE, GW_HWNDNEXT, GetCursorPos, GetForegroundWindow, GetParent, GetPropW,
    GetShellWindow, GetTopWindow, GetWindow, GetWindowLongPtrW, GetWindowPlacement,
    GetWindowRect, HWND_TOPMOST, IsIconic, IsWindowVisible, IsZoomed, SPIF_SENDCHANGE,
    SPI_SETWORKAREA, SW_HIDE, SW_SHOWMAXIMIZED, SW_SHOWNA, SWP_ASYNCWINDOWPOS,
    SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOSENDCHANGING, SWP_NOSIZE, SWP_NOZORDER,
    SWP_SHOWWINDOW, SetWindowPos, ShowWindowAsync, SystemParametersInfoW,
    WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WINDOWPLACEMENT, WS_CAPTION,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT, WS_THICKFRAME,
};
use windows::core::{BOOL, s, w};

const EDGE_REVEAL_DELAY_MS: u64 = 100;
const PEEK_LEAVE_DELAY_MS: u64 = 220;
const WIN_KEY_HOLD_MS: u64 = 450;
const HIDE_ANIM_MS: u32 = 190;
const SHOW_ANIM_MS: u32 = 170;
const EDGE_TRIGGER_PX: i32 = 3;
const INTERNAL_WORK_AREA_IGNORE_MS: u64 = 450;
// Explorer resets monitor rcWork when processing SW_HIDE on Shell_TrayWnd;
// wait briefly after ShowWindowAsync(SW_HIDE) before expanding rcWork once.
const HIDE_SETTLE_BEFORE_WORK_AREA_MS: u64 = 40;

static LAST_INTERNAL_WORK_AREA_MS: AtomicU64 = AtomicU64::new(0);
static START_MONO: OnceLock<Instant> = OnceLock::new();
static ENGINE_WAKE_FLAG: AtomicBool = AtomicBool::new(false);
static ACTIVE_RESTORE_REGISTRY: OnceLock<Mutex<Vec<RestoreRecord>>> = OnceLock::new();

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SmartAutohideMode {
    Off,
    Smart,
    Maximized,
}

impl SmartAutohideMode {
    pub fn from_str(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "smart" => Self::Smart,
            "maximized" => Self::Maximized,
            _ => Self::Off,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskbarEdge {
    Bottom,
    Top,
    Left,
    Right,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HidePhase {
    Docked,
    Hidden,
    Peeking,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MonitorOverlap {
    Clear,
    Overlapping,
    Fullscreen,
}

#[derive(Debug, Clone, Copy)]
pub struct TaskbarSyncInput {
    pub tray_id: u64,
    pub tray_hwnd: HWND,
    pub is_primary: bool,
    pub current_tray_rect: RECT,
}

#[derive(Debug, Clone, Copy)]
pub struct MonitorHideFrame {
    /// `0.0` = fully visible at home_rect, `1.0` = completely off-screen.
    pub slide_progress: f64,
    pub animating: bool,
    /// True while taskbar is tucked away or mid-hide so overlays (mirror/mini-monitor) stay out of the way.
    pub suppress_aux_overlays: bool,
    /// True when taskbar is completely hidden off-screen.
    pub fully_hidden: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SmartAutohideMonitorSnapshot {
    pub name: String,
    pub is_primary: bool,
    pub phase: HidePhase,
    pub work_area_expanded: bool,
}

#[derive(Debug, Clone, Copy)]
struct RestoreRecord {
    tray_hwnd: usize,
    monitor_bounds: RECT,
    home_rect: RECT,
    orig_work_area: RECT,
    was_hidden_or_shifted: bool,
    work_area_expanded: bool,
}

#[derive(Debug, Clone)]
struct PerMonitorState {
    tray_hwnd: HWND,
    is_primary: bool,
    monitor_name: String,
    monitor_bounds: RECT,
    edge: TaskbarEdge,
    home_rect: RECT,
    orig_work_area: RECT,
    work_area_expanded: bool,
    phase: HidePhase,
    slide_progress: f64,
    anim_start: Option<Instant>,
    anim_from: f64,
    anim_to: f64,
    anim_duration_ms: u32,
    edge_hover_since: Option<Instant>,
    leave_since: Option<Instant>,
    win_key_hold_until: Option<Instant>,
    applied_hidden_window: bool,
    hidden_at: Option<Instant>,
    last_overlap: MonitorOverlap,
}

impl PerMonitorState {
    fn current_live_rect(&self) -> RECT {
        compute_slide_rect(self.home_rect, self.edge, self.slide_progress)
    }

    fn is_animating(&self) -> bool {
        self.anim_start.is_some()
    }

    fn start_slide(&mut self, target: f64, now: Instant) {
        let target = target.clamp(0.0, 1.0);
        if (self.slide_progress - target).abs() < 0.002 && self.anim_start.is_none() {
            self.slide_progress = target;
            return;
        }
        if self.anim_start.is_some() && (self.anim_to - target).abs() < 0.002 {
            return;
        }
        let dist = (target - self.slide_progress).abs().clamp(0.15, 1.0);
        let base_ms = if target > self.slide_progress {
            HIDE_ANIM_MS
        } else {
            SHOW_ANIM_MS
        };
        self.anim_from = self.slide_progress;
        self.anim_to = target;
        self.anim_start = Some(now);
        self.anim_duration_ms = ((f64::from(base_ms) * dist).round() as u32).max(40);
    }

    fn advance_animation(&mut self, now: Instant) -> bool {
        let Some(started) = self.anim_start else {
            return false;
        };
        let elapsed_ms = now.saturating_duration_since(started).as_secs_f64() * 1000.0;
        let dur_ms = f64::from(self.anim_duration_ms.max(1));
        if elapsed_ms >= dur_ms {
            self.slide_progress = self.anim_to;
            self.anim_start = None;
            return true;
        }
        let t = (elapsed_ms / dur_ms).clamp(0.0, 1.0);
        let ease_name = if self.anim_to < self.anim_from {
            "cubiceaseout"
        } else {
            "cubiceaseinout"
        };
        let eased = easings::eval_named(ease_name, t, &[]).unwrap_or(t);
        self.slide_progress = (self.anim_from + (self.anim_to - self.anim_from) * eased).clamp(0.0, 1.0);
        true
    }
}

/// Autonomous per-monitor smart taskbar auto-hide controller.
/// Instantiated only when `smart_autohide_mode != "off"`; zero hooks, threads, or CPU when disabled.
pub struct SmartAutohideController {
    mode: SmartAutohideMode,
    monitors: HashMap<u64, PerMonitorState>,
    hooks: Vec<HWINEVENTHOOK>,
    last_win_down: bool,
    session_locked: bool,
}

impl SmartAutohideController {
    pub fn new(mode: SmartAutohideMode) -> Self {
        let hooks = install_window_hooks();
        Self {
            mode,
            monitors: HashMap::new(),
            hooks,
            last_win_down: false,
            session_locked: false,
        }
    }

    pub fn set_mode(&mut self, mode: SmartAutohideMode) {
        self.mode = mode;
    }

    pub fn set_session_locked(&mut self, locked: bool) {
        self.session_locked = locked;
    }

    pub fn take_hook_wakeup() -> bool {
        ENGINE_WAKE_FLAG.swap(false, Ordering::AcqRel)
    }

    pub fn any_animating(&self) -> bool {
        !self.session_locked && self.monitors.values().any(PerMonitorState::is_animating)
    }

    /// Returns a short poll interval (50ms) only while at least one monitor is hidden or peeking
    /// (needed for edge hover & Win-key detection); returns `None` when all taskbars are docked (0 idle wakeups).
    pub fn recommended_poll_ms(&self) -> Option<u64> {
        if self.session_locked || self.mode == SmartAutohideMode::Off {
            return None;
        }
        let needs_cursor_watch = self
            .monitors
            .values()
            .any(|m| m.phase != HidePhase::Docked || m.is_animating());
        needs_cursor_watch.then_some(50)
    }

    pub fn monitor_frame(&self, tray_id: u64) -> Option<MonitorHideFrame> {
        let st = self.monitors.get(&tray_id)?;
        Some(MonitorHideFrame {
            slide_progress: st.slide_progress,
            animating: st.is_animating(),
            suppress_aux_overlays: st.phase == HidePhase::Hidden || st.slide_progress > 0.02,
            fully_hidden: st.applied_hidden_window || st.slide_progress >= 0.98,
        })
    }

    pub fn is_hidden_or_sliding(&self, tray_id: u64) -> bool {
        self.monitors
            .get(&tray_id)
            .is_some_and(|m| m.phase == HidePhase::Hidden || m.slide_progress > 0.02 || m.applied_hidden_window)
    }

    /// Evaluates window overlap, edge hover, Win key, and open flyouts per monitor,
    /// then updates target phases, work areas, and slides.
    pub fn evaluate_and_sync(&mut self, inputs: &[TaskbarSyncInput]) {
        if self.session_locked || self.mode == SmartAutohideMode::Off {
            return;
        }
        // Respect user's native Windows auto-hide if they enabled it themselves.
        if is_windows_native_autohide_enabled() {
            if !self.monitors.is_empty() {
                self.restore_all();
            }
            return;
        }

        let now = Instant::now();
        let live_ids: Vec<u64> = inputs.iter().map(|i| i.tray_id).collect();

        // Restore any monitor that vanished (display unplugged / Explorer restarted).
        let stale_ids: Vec<u64> = self
            .monitors
            .keys()
            .copied()
            .filter(|id| !live_ids.contains(id))
            .collect();
        for id in stale_ids {
            if let Some(mut st) = self.monitors.remove(&id) {
                restore_single_monitor(&mut st);
            }
        }

        let cursor = get_cursor_pos();
        let mouse_down = is_mouse_button_down();
        let win_down = is_win_key_down();
        let win_just_pressed = win_down && !self.last_win_down;
        self.last_win_down = win_down;

        let any_tf_flyout =
            crate::flyouts::is_any_flyout_open() || crate::mini_monitor::is_card_open();

        for inp in inputs {
            if !win32_api::is_valid_window(inp.tray_hwnd) {
                continue;
            }
            let Some(mon) = win32_api::monitor_info_for_window(inp.tray_hwnd) else {
                continue;
            };
            let hmon = unsafe { MonitorFromWindow(inp.tray_hwnd, MONITOR_DEFAULTTONEAREST) };

            let any_other_expanded = self
                .monitors
                .iter()
                .any(|(&id, m)| id != inp.tray_id && m.work_area_expanded);

            let st = self.monitors.entry(inp.tray_id).or_insert_with(|| {
                let home = sanitize_home_rect(inp.current_tray_rect, mon.bounds);
                let edge = detect_taskbar_edge(home, mon.bounds);
                let orig_work = compute_docked_work_area(mon.bounds, home, edge);
                PerMonitorState {
                    tray_hwnd: inp.tray_hwnd,
                    is_primary: inp.is_primary,
                    monitor_name: mon.name.clone(),
                    monitor_bounds: mon.bounds,
                    edge,
                    home_rect: home,
                    orig_work_area: orig_work,
                    work_area_expanded: false,
                    phase: HidePhase::Docked,
                    slide_progress: 0.0,
                    anim_start: None,
                    anim_from: 0.0,
                    anim_to: 0.0,
                    anim_duration_ms: HIDE_ANIM_MS,
                    edge_hover_since: None,
                    leave_since: None,
                    win_key_hold_until: None,
                    applied_hidden_window: false,
                    hidden_at: None,
                    last_overlap: MonitorOverlap::Clear,
                }
            });

            st.tray_hwnd = inp.tray_hwnd;
            st.is_primary = inp.is_primary;

            // Update baseline geometry if monitor resolution/DPI or taskbar edge changed while docked.
            if st.monitor_bounds != mon.bounds {
                st.monitor_bounds = mon.bounds;
                st.monitor_name = mon.name.clone();
                if st.phase == HidePhase::Docked && !st.is_animating() && !st.applied_hidden_window {
                    let home = sanitize_home_rect(inp.current_tray_rect, mon.bounds);
                    st.edge = detect_taskbar_edge(home, mon.bounds);
                    st.home_rect = home;
                    st.orig_work_area = compute_docked_work_area(mon.bounds, home, st.edge);
                }
            } else if st.phase == HidePhase::Docked
                && !st.is_animating()
                && !st.applied_hidden_window
                && is_rect_inside_monitor(inp.current_tray_rect, mon.bounds)
            {
                let moved = inp.current_tray_rect != st.home_rect;
                if moved {
                    st.home_rect = inp.current_tray_rect;
                    st.edge = detect_taskbar_edge(st.home_rect, mon.bounds);
                    st.orig_work_area = compute_docked_work_area(mon.bounds, st.home_rect, st.edge);
                }
            }

            let overlap = evaluate_monitor_overlap(
                inp.tray_hwnd,
                hmon,
                st.monitor_bounds,
                st.home_rect,
                self.mode,
            );
            st.last_overlap = overlap;

            let cursor_on_monitor = cursor.is_some_and(|p| point_in_rect(p, st.monitor_bounds));
            let cursor_on_bar = cursor.is_some_and(|p| point_in_rect_padded(p, st.home_rect, 2));
            let cursor_at_edge =
                cursor.is_some_and(|p| point_at_trigger_edge(p, st.monitor_bounds, st.edge));

            if win_just_pressed && (cursor_on_monitor || st.is_primary) {
                st.win_key_hold_until = Some(now + Duration::from_millis(WIN_KEY_HOLD_MS));
            }
            let win_holding = st.win_key_hold_until.is_some_and(|until| now < until);
            if !win_holding {
                st.win_key_hold_until = None;
            }

            let shell_popup_open = has_active_shell_popup_on_monitor(inp.tray_hwnd, hmon, st.monitor_bounds);
            let tf_popup_on_this_monitor = any_tf_flyout && (cursor_on_monitor || st.is_primary);
            let keep_for_popup = shell_popup_open || tf_popup_on_this_monitor || win_holding;

            let next_phase = decide_next_phase(
                st.phase,
                overlap,
                keep_for_popup,
                cursor_on_bar,
                cursor_at_edge,
                mouse_down,
                &mut st.edge_hover_since,
                &mut st.leave_since,
                now,
            );

            if next_phase != st.phase {
                st.phase = next_phase;
            }

            // Expand work area AFTER the taskbar has finished hiding (so Explorer's SW_HIDE handler
            // cannot snap rcWork back to docked height), leaving a 1px edge margin so Windows DWM
            // never misclassifies a maximized window as fullscreen and keeps the peeking taskbar on top.
            let expanded_work = compute_expanded_work_area(st.monitor_bounds, st.edge);
            let want_expanded = matches!(st.phase, HidePhase::Hidden | HidePhase::Peeking)
                && overlap != MonitorOverlap::Fullscreen;
            if want_expanded {
                let hide_settled = is_hide_settled_for_work_area(
                    st.phase,
                    st.applied_hidden_window,
                    st.hidden_at,
                    now,
                );
                if hide_settled && (mon.work != expanded_work || !st.work_area_expanded) {
                    let ok = if mon.work == expanded_work {
                        true
                    } else {
                        apply_monitor_work_area(expanded_work, false)
                    };
                    if ok {
                        resize_maximized_windows_to_work_area(hmon, expanded_work);
                        st.work_area_expanded = true;
                    }
                }
            } else if st.work_area_expanded {
                let notify_shell = !any_other_expanded;
                if apply_monitor_work_area(st.orig_work_area, notify_shell) {
                    resize_maximized_windows_to_work_area(hmon, st.orig_work_area);
                    st.work_area_expanded = false;
                }
            }

            // Start or maintain slide animation target.
            let target_slide = match st.phase {
                HidePhase::Docked | HidePhase::Peeking => 0.0,
                HidePhase::Hidden => 1.0,
            };
            st.start_slide(target_slide, now);

            // Apply immediately if already settled (including correcting Explorer self-reposition).
            if !st.is_animating() {
                apply_monitor_visual_position(st);
            }
        }

        self.sync_restore_registry();
    }

    /// Advances active hide/reveal slide animations one VSync frame.
    /// Returns list of `(tray_id, live_rect, fully_hidden)` updated this frame for Liquid Glass sync.
    pub fn step_animations(&mut self) -> Vec<(u64, RECT, bool)> {
        let now = Instant::now();
        let mut updates = Vec::new();
        for (&tray_id, st) in self.monitors.iter_mut() {
            if st.advance_animation(now) {
                apply_monitor_visual_position(st);
                updates.push((
                    tray_id,
                    st.current_live_rect(),
                    st.applied_hidden_window || st.slide_progress >= 0.98,
                ));
            }
        }
        if !updates.is_empty() {
            self.sync_restore_registry();
        }
        updates
    }

    /// Restores every managed monitor's taskbar and work area to its original docked state.
    pub fn restore_all(&mut self) {
        for st in self.monitors.values_mut() {
            restore_single_monitor(st);
        }
        self.monitors.clear();
        clear_restore_registry();
    }

    fn sync_restore_registry(&self) {
        let reg = ACTIVE_RESTORE_REGISTRY.get_or_init(|| Mutex::new(Vec::new()));
        if let Ok(mut guard) = reg.lock() {
            guard.clear();
            for st in self.monitors.values() {
                if st.work_area_expanded
                    || st.applied_hidden_window
                    || st.slide_progress > 0.001
                {
                    guard.push(RestoreRecord {
                        tray_hwnd: st.tray_hwnd.0 as usize,
                        monitor_bounds: st.monitor_bounds,
                        home_rect: st.home_rect,
                        orig_work_area: st.orig_work_area,
                        was_hidden_or_shifted: st.applied_hidden_window || st.slide_progress > 0.001,
                        work_area_expanded: st.work_area_expanded,
                    });
                }
            }
        }
    }
}

impl Drop for SmartAutohideController {
    fn drop(&mut self) {
        for hook in self.hooks.drain(..) {
            // SAFETY: Unhook WinEvent hook installed on this thread.
            unsafe {
                let _ = UnhookWinEvent(hook);
            }
        }
        self.restore_all();
    }
}

/// Panic-safe & watchdog-safe synchronous restore of all hidden taskbars and expanded work areas.
pub fn emergency_restore_all() {
    let records = {
        let Some(reg) = ACTIVE_RESTORE_REGISTRY.get() else {
            return;
        };
        let Ok(mut guard) = reg.lock() else {
            return;
        };
        std::mem::take(&mut *guard)
    };
    for rec in records {
        let hwnd = HWND(rec.tray_hwnd as *mut c_void);
        if rec.was_hidden_or_shifted && win32_api::is_valid_window(hwnd) {
            set_tray_pos(hwnd, rec.home_rect.left, rec.home_rect.top, true);
            unsafe {
                let _ = ShowWindowAsync(hwnd, SW_SHOWNA);
            }
            win32_api::promote_window_topmost(hwnd);
        }
        if rec.work_area_expanded {
            let _ = apply_monitor_work_area(rec.orig_work_area, true);
        }
    }
}

/// If smart auto-hide has expanded the work area on the monitor containing `(x, y)`,
/// returns the original docked work area so TaskbarFlow flyouts anchor cleanly above the peeking bar.
pub fn docked_work_area_for_point(x: i32, y: i32) -> Option<RECT> {
    let reg = ACTIVE_RESTORE_REGISTRY.get()?;
    let guard = reg.lock().ok()?;
    let pt = POINT { x, y };
    guard
        .iter()
        .find(|r| r.work_area_expanded && point_in_rect(pt, r.monitor_bounds))
        .map(|r| r.orig_work_area)
}

/// Returns true for ~450ms after we ourselves called `SPI_SETWORKAREA`,
/// preventing `daemon_wndproc` from triggering a full taskbar re-enumeration loop.
pub fn is_internal_work_area_change() -> bool {
    let last = LAST_INTERNAL_WORK_AREA_MS.load(Ordering::Acquire);
    if last == 0 {
        return false;
    }
    mono_ms().saturating_sub(last) <= INTERNAL_WORK_AREA_IGNORE_MS
}

/// One-shot diagnostic probe for CLI (`--smart-autohide`).
pub fn probe_once_for_cli(mode_raw: &str) -> Vec<SmartAutohideMonitorSnapshot> {
    let mode = SmartAutohideMode::from_str(mode_raw);
    let mut out = Vec::new();
    for (tray_hwnd, is_primary) in win32_api::enumerate_taskbar_windows() {
        let Some(mon) = win32_api::monitor_info_for_window(tray_hwnd) else {
            continue;
        };
        let Some(tray_rect) = win32_api::get_window_rect(tray_hwnd) else {
            continue;
        };
        let home = sanitize_home_rect(tray_rect, mon.bounds);
        let edge = detect_taskbar_edge(home, mon.bounds);
        let docked_work = compute_docked_work_area(mon.bounds, home, edge);
        let hmon = unsafe { MonitorFromWindow(tray_hwnd, MONITOR_DEFAULTTONEAREST) };
        let overlap = if mode == SmartAutohideMode::Off {
            MonitorOverlap::Clear
        } else {
            evaluate_monitor_overlap(tray_hwnd, hmon, mon.bounds, home, mode)
        };
        let phase = match overlap {
            MonitorOverlap::Clear => HidePhase::Docked,
            MonitorOverlap::Overlapping | MonitorOverlap::Fullscreen => HidePhase::Hidden,
        };
        out.push(SmartAutohideMonitorSnapshot {
            name: mon.name,
            is_primary,
            phase,
            work_area_expanded: mon.work != docked_work,
        });
    }
    out.sort_by_key(|s| (!s.is_primary, s.name.clone()));
    out
}

fn clear_restore_registry() {
    if let Some(reg) = ACTIVE_RESTORE_REGISTRY.get()
        && let Ok(mut guard) = reg.lock()
    {
        guard.clear();
    }
}

fn restore_single_monitor(st: &mut PerMonitorState) {
    st.anim_start = None;
    st.slide_progress = 0.0;
    st.phase = HidePhase::Docked;
    let hmon = if win32_api::is_valid_window(st.tray_hwnd) {
        set_tray_pos(st.tray_hwnd, st.home_rect.left, st.home_rect.top, true);
        unsafe {
            let _ = ShowWindowAsync(st.tray_hwnd, SW_SHOWNA);
        }
        win32_api::promote_window_topmost(st.tray_hwnd);
        Some(unsafe { MonitorFromWindow(st.tray_hwnd, MONITOR_DEFAULTTONEAREST) })
    } else {
        None
    };
    st.applied_hidden_window = false;
    st.hidden_at = None;
    if st.work_area_expanded {
        let _ = apply_monitor_work_area(st.orig_work_area, true);
        if let Some(m) = hmon {
            resize_maximized_windows_to_work_area(m, st.orig_work_area);
        }
        st.work_area_expanded = false;
    }
}

fn apply_monitor_visual_position(st: &mut PerMonitorState) {
    if !win32_api::is_valid_window(st.tray_hwnd) {
        return;
    }
    if st.slide_progress >= 0.995 && st.anim_start.is_none() {
        let hidden_rect = compute_slide_rect(st.home_rect, st.edge, 1.0);
        if !st.applied_hidden_window || win32_api::is_window_visible(st.tray_hwnd) {
            set_tray_pos(st.tray_hwnd, hidden_rect.left, hidden_rect.top, false);
            unsafe {
                let _ = ShowWindowAsync(st.tray_hwnd, SW_HIDE);
            }
            st.applied_hidden_window = true;
            st.hidden_at = Some(Instant::now());
        }
        return;
    }

    let target = st.current_live_rect();
    let need_show = st.applied_hidden_window || !win32_api::is_window_visible(st.tray_hwnd);
    if need_show {
        set_tray_pos(st.tray_hwnd, target.left, target.top, true);
        unsafe {
            let _ = ShowWindowAsync(st.tray_hwnd, SW_SHOWNA);
        }
        win32_api::promote_window_topmost(st.tray_hwnd);
        st.applied_hidden_window = false;
        st.hidden_at = None;
    } else if win32_api::get_window_rect(st.tray_hwnd)
        .is_none_or(|cur| cur.left != target.left || cur.top != target.top)
    {
        set_tray_pos(st.tray_hwnd, target.left, target.top, false);
    }
}

fn set_tray_pos(hwnd: HWND, x: i32, y: i32, show: bool) {
    let mut flags = SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOSENDCHANGING;
    let insert_after = if show {
        flags |= SWP_SHOWWINDOW;
        Some(HWND_TOPMOST)
    } else {
        flags |= SWP_NOZORDER;
        None
    };
    if win32_api::is_hung_window(hwnd) {
        flags |= SWP_ASYNCWINDOWPOS;
    }
    // SAFETY: SWP_NOSENDCHANGING bypasses Explorer CTray's WM_WINDOWPOSCHANGING snap-back.
    unsafe {
        let _ = SetWindowPos(hwnd, insert_after, x, y, 0, 0, flags);
    }
}

fn apply_monitor_work_area(mut rect: RECT, notify_shell: bool) -> bool {
    LAST_INTERNAL_WORK_AREA_MS.store(mono_ms(), Ordering::Release);
    // Expanding with flags=0 prevents Explorer's CTray from receiving WM_SETTINGCHANGE
    // and snapping the monitor work area back to the docked taskbar height;
    // restoring with SPIF_SENDCHANGE lets Windows shrink maximized windows back cleanly.
    let flags = if notify_shell {
        SPIF_SENDCHANGE
    } else {
        windows::Win32::UI::WindowsAndMessaging::SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0)
    };
    // SAFETY: SPI_SETWORKAREA updates only the monitor intersecting `rect`.
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_SETWORKAREA,
            0,
            Some((&mut rect as *mut RECT).cast()),
            flags,
        )
        .is_ok()
    };
    LAST_INTERNAL_WORK_AREA_MS.store(mono_ms(), Ordering::Release);
    ok
}

/// Resizes already-maximized normal windows on `hmon` to fill `target_work` cleanly
/// while preserving each window's invisible DWM frame margins (e.g. 8px on Win10/11).
fn resize_maximized_windows_to_work_area(hmon: HMONITOR, target_work: RECT) {
    unsafe {
        let Ok(mut cur) = GetTopWindow(None) else {
            return;
        };
        let skip_ex = WS_EX_NOACTIVATE.0 | WS_EX_TOOLWINDOW.0 | WS_EX_TRANSPARENT.0;
        for _ in 0..256 {
            if cur.is_invalid() {
                break;
            }
            if IsWindowVisible(cur).as_bool()
                && !IsIconic(cur).as_bool()
                && IsZoomed(cur).as_bool()
                && MonitorFromWindow(cur, MONITOR_DEFAULTTONEAREST) == hmon
                && !win32_api::is_window_cloaked(cur)
            {
                let ex = GetWindowLongPtrW(cur, GWL_EXSTYLE) as u32;
                let cls = win32_api::get_class_name(cur);
                if (ex & skip_ex) == 0 && !is_ignored_window_class(&cls) {
                    let mut raw = RECT::default();
                    if GetWindowRect(cur, &mut raw).is_ok() {
                        let ext = win32_api::get_extended_frame_bounds(cur).unwrap_or(raw);
                        if ext != target_work {
                            let new_rect = compute_maximized_frame_rect(raw, ext, target_work);
                            let _ = SetWindowPos(
                                cur,
                                None,
                                new_rect.left,
                                new_rect.top,
                                (new_rect.right - new_rect.left).max(1),
                                (new_rect.bottom - new_rect.top).max(1),
                                SWP_NOZORDER
                                    | SWP_NOACTIVATE
                                    | SWP_FRAMECHANGED
                                    | SWP_ASYNCWINDOWPOS,
                            );
                        }
                    }
                }
            }
            match GetWindow(cur, GW_HWNDNEXT) {
                Ok(next) if !next.is_invalid() => cur = next,
                _ => break,
            }
        }
    }
}

pub fn is_hide_settled_for_work_area(
    phase: HidePhase,
    applied_hidden_window: bool,
    hidden_at: Option<Instant>,
    now: Instant,
) -> bool {
    if phase == HidePhase::Peeking {
        return true;
    }
    if !applied_hidden_window {
        return false;
    }
    hidden_at.is_none_or(|t| {
        now.saturating_duration_since(t) >= Duration::from_millis(HIDE_SETTLE_BEFORE_WORK_AREA_MS)
    })
}

pub fn compute_maximized_frame_rect(raw: RECT, ext: RECT, target_work: RECT) -> RECT {
    let ml = (ext.left - raw.left).clamp(0, 24);
    let mt = (ext.top - raw.top).clamp(0, 24);
    let mr = (raw.right - ext.right).clamp(0, 24);
    let mb = (raw.bottom - ext.bottom).clamp(0, 24);
    RECT {
        left: target_work.left - ml,
        top: target_work.top - mt,
        right: target_work.right + mr,
        bottom: target_work.bottom + mb,
    }
}

fn is_windows_native_autohide_enabled() -> bool {
    let mut abd = APPBARDATA {
        cbSize: std::mem::size_of::<APPBARDATA>() as u32,
        ..Default::default()
    };
    // SAFETY: Pure read-only AppBar state query.
    let state = unsafe { SHAppBarMessage(ABM_GETSTATE, &mut abd) };
    (state & (ABS_AUTOHIDE as usize)) != 0
}

fn mono_ms() -> u64 {
    let base = START_MONO.get_or_init(Instant::now);
    base.elapsed().as_millis().max(1) as u64
}

fn get_cursor_pos() -> Option<POINT> {
    let mut pt = POINT::default();
    unsafe { GetCursorPos(&mut pt) }.ok().map(|()| pt)
}

fn is_mouse_button_down() -> bool {
    unsafe {
        ((GetAsyncKeyState(VK_LBUTTON.0 as i32) as u16) & 0x8000) != 0
            || ((GetAsyncKeyState(VK_RBUTTON.0 as i32) as u16) & 0x8000) != 0
    }
}

fn is_win_key_down() -> bool {
    unsafe {
        ((GetAsyncKeyState(VK_LWIN.0 as i32) as u16) & 0x8000) != 0
            || ((GetAsyncKeyState(VK_RWIN.0 as i32) as u16) & 0x8000) != 0
    }
}

fn is_window_arranged(hwnd: HWND) -> bool {
    type IsWindowArrangedFn = unsafe extern "system" fn(HWND) -> BOOL;
    static FN: OnceLock<Option<IsWindowArrangedFn>> = OnceLock::new();
    let f = *FN.get_or_init(|| unsafe {
        let user32 = GetModuleHandleW(w!("user32.dll")).ok()?;
        let proc = GetProcAddress(user32, s!("IsWindowArranged"))?;
        Some(std::mem::transmute::<unsafe extern "system" fn() -> isize, IsWindowArrangedFn>(proc))
    });
    f.is_some_and(|func| unsafe { func(hwnd).as_bool() })
}

fn install_window_hooks() -> Vec<HWINEVENTHOOK> {
    let ranges = [
        (EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_LOCATIONCHANGE),
        (EVENT_OBJECT_HIDE, EVENT_OBJECT_HIDE),
        (EVENT_OBJECT_DESTROY, EVENT_OBJECT_DESTROY),
    ];
    let mut out = Vec::with_capacity(ranges.len());
    for (min, max) in ranges {
        // SAFETY: Out-of-context hook dispatches on engine thread's message pump.
        let h = unsafe {
            SetWinEventHook(
                min,
                max,
                None,
                Some(autohide_win_event_proc),
                0,
                0,
                WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
            )
        };
        if !h.is_invalid() {
            out.push(h);
        }
    }
    out
}

unsafe extern "system" fn autohide_win_event_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    id_child: i32,
    _thread: u32,
    _time: u32,
) {
    if id_object != 0 || id_child != 0 || hwnd.is_invalid() {
        return;
    }
    // Filter out child/non-foreground location spam to keep idle CPU ~0%.
    if event == EVENT_OBJECT_LOCATIONCHANGE {
        let fg = unsafe { GetForegroundWindow() };
        if hwnd != fg {
            return;
        }
    } else if unsafe { GetParent(hwnd) }.is_ok_and(|p| !p.is_invalid()) {
        return;
    }
    ENGINE_WAKE_FLAG.store(true, Ordering::Release);
}

fn is_ignored_window_class(cls: &str) -> bool {
    cls.starts_with("TaskbarFlow_")
        || matches!(
            cls,
            "Progman"
                | "WorkerW"
                | "Shell_TrayWnd"
                | "Shell_SecondaryTrayWnd"
                | "Windows.UI.Core.CoreWindow"
                | "TaskListThumbnailWnd"
                | "MultitaskingViewFrame"
                | "XamlExplorerHostIslandWindow"
                | "TopLevelWindowForOverflowXamlIsland"
                | "NotifyIconOverflowWindow"
                | "Shell_InputSwitchTopLevelWindow"
                | "Xaml_WindowedPopupClass"
                | "ControlCenterWindow"
                | "ForegroundStaging"
                | "#32768"
                | "tooltips_class32"
        )
}

fn is_shell_popup_keeping_bar_class(cls: &str) -> bool {
    matches!(
        cls,
        "Windows.UI.Core.CoreWindow"
            | "NotifyIconOverflowWindow"
            | "TopLevelWindowForOverflowXamlIsland"
            | "XamlExplorerHostIslandWindow"
            | "MultitaskingViewFrame"
            | "Shell_InputSwitchTopLevelWindow"
            | "Xaml_WindowedPopupClass"
            | "ControlCenterWindow"
            | "TaskListThumbnailWnd"
            | "#32768"
    )
}

fn has_active_shell_popup_on_monitor(tray_hwnd: HWND, hmon: HMONITOR, mon_bounds: RECT) -> bool {
    let fg = unsafe { GetForegroundWindow() };
    if !fg.is_invalid() {
        if fg == tray_hwnd {
            return true;
        }
        let fg_cls = win32_api::get_class_name(fg);
        if is_shell_popup_keeping_bar_class(&fg_cls)
            && !win32_api::is_window_cloaked(fg)
            && unsafe { MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST) } == hmon
        {
            return true;
        }
        if matches!(fg_cls.as_str(), "Shell_TrayWnd" | "Shell_SecondaryTrayWnd")
            && unsafe { MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST) } == hmon
        {
            return true;
        }
    }

    // Check top Z-order slots for non-activating shell popups (#32768 menus, Win+Tab, overflow).
    unsafe {
        let Ok(mut cur) = GetTopWindow(None) else {
            return false;
        };
        for _ in 0..48 {
            if cur.is_invalid() {
                break;
            }
            if IsWindowVisible(cur).as_bool() && !win32_api::is_window_cloaked(cur) {
                let cls = win32_api::get_class_name(cur);
                if matches!(
                    cls.as_str(),
                    "MultitaskingViewFrame"
                        | "XamlExplorerHostIslandWindow"
                        | "NotifyIconOverflowWindow"
                        | "TopLevelWindowForOverflowXamlIsland"
                        | "#32768"
                ) && let Some(r) = win32_api::get_window_rect(cur)
                    && rects_intersect(r, mon_bounds)
                {
                    return true;
                }
            }
            match GetWindow(cur, GW_HWNDNEXT) {
                Ok(next) if !next.is_invalid() => cur = next,
                _ => break,
            }
        }
    }
    false
}

/// Walks top-level Z-order down to the desktop layer (`Progman`/`WorkerW` with `SHELLDLL_DefView`)
/// so `Win+D` (Show Desktop) naturally reveals the taskbar even when windows aren't minimized.
fn evaluate_monitor_overlap(
    tray_hwnd: HWND,
    hmon: HMONITOR,
    mon_bounds: RECT,
    home_rect: RECT,
    mode: SmartAutohideMode,
) -> MonitorOverlap {
    if mode == SmartAutohideMode::Off {
        return MonitorOverlap::Clear;
    }

    let shell_hwnd = unsafe { GetShellWindow() };
    let mut found_overlap = false;

    unsafe {
        let Ok(mut cur) = GetTopWindow(None) else {
            return MonitorOverlap::Clear;
        };
        for _ in 0..256 {
            if cur.is_invalid() {
                break;
            }
            if cur == shell_hwnd {
                break;
            }
            if cur != tray_hwnd && IsWindowVisible(cur).as_bool() && !IsIconic(cur).as_bool() {
                let cls = win32_api::get_class_name(cur);
                // Reaching the active desktop layer (e.g. after Win+D) means all windows below are hidden behind desktop.
                if cls == "Progman"
                    || (cls == "WorkerW"
                        && win32_api::find_child_by_class(cur, "SHELLDLL_DefView").is_some())
                {
                    break;
                }
                if !is_ignored_window_class(&cls)
                    && GetPropW(cur, w!("DesktopWindow")).0.is_null()
                {
                    let ex = GetWindowLongPtrW(cur, GWL_EXSTYLE) as u32;
                    let skip_ex = WS_EX_NOACTIVATE.0 | WS_EX_TOOLWINDOW.0 | WS_EX_TRANSPARENT.0;
                    if (ex & skip_ex) == 0 && !win32_api::is_window_cloaked(cur) {
                        let mut raw_rect = RECT::default();
                        if GetWindowRect(cur, &mut raw_rect).is_ok() {
                            let vis_rect =
                                win32_api::get_extended_frame_bounds(cur).unwrap_or(raw_rect);
                            if rects_intersect(vis_rect, mon_bounds) {
                                let win_mon = MonitorFromWindow(cur, MONITOR_DEFAULTTONEAREST);
                                let style = GetWindowLongPtrW(cur, GWL_STYLE) as u32;
                                let is_max = is_window_maximized(cur);
                                let is_arr = is_window_arranged(cur);
                                let has_chrome = (style & WS_CAPTION.0) == WS_CAPTION.0
                                    || (style & WS_THICKFRAME.0) != 0;
                                let is_fs = rect_covers(vis_rect, mon_bounds)
                                    && (!is_max || !has_chrome);
                                let res = classify_window_overlap(
                                    mode,
                                    win_mon == hmon,
                                    is_max,
                                    is_arr,
                                    is_fs,
                                    vis_rect,
                                    home_rect,
                                    mon_bounds,
                                );
                                match res {
                                    MonitorOverlap::Fullscreen => return MonitorOverlap::Fullscreen,
                                    MonitorOverlap::Overlapping => found_overlap = true,
                                    MonitorOverlap::Clear => {}
                                }
                            }
                        }
                    }
                }
            }
            match GetWindow(cur, GW_HWNDNEXT) {
                Ok(next) if !next.is_invalid() => cur = next,
                _ => break,
            }
        }
    }

    if found_overlap {
        MonitorOverlap::Overlapping
    } else {
        MonitorOverlap::Clear
    }
}

fn is_window_maximized(hwnd: HWND) -> bool {
    if unsafe { IsZoomed(hwnd).as_bool() } {
        return true;
    }
    let mut wp = WINDOWPLACEMENT {
        length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
        ..Default::default()
    };
    unsafe { GetWindowPlacement(hwnd, &mut wp).is_ok() && wp.showCmd == SW_SHOWMAXIMIZED.0 as u32 }
}

// ---------- Pure testable geometry & state-machine helpers ----------

#[allow(clippy::too_many_arguments)]
pub fn classify_window_overlap(
    mode: SmartAutohideMode,
    same_monitor: bool,
    is_maximized: bool,
    is_arranged: bool,
    is_fullscreen: bool,
    win_rect: RECT,
    home_rect: RECT,
    mon_bounds: RECT,
) -> MonitorOverlap {
    if mode == SmartAutohideMode::Off {
        return MonitorOverlap::Clear;
    }
    if is_fullscreen && same_monitor {
        return MonitorOverlap::Fullscreen;
    }
    if is_maximized {
        return if same_monitor {
            MonitorOverlap::Overlapping
        } else {
            MonitorOverlap::Clear
        };
    }
    let clipped = intersect_rect(win_rect, mon_bounds);
    let touches_bar = clipped.is_some_and(|c| rects_intersect(c, home_rect));
    match mode {
        SmartAutohideMode::Off => MonitorOverlap::Clear,
        SmartAutohideMode::Maximized => {
            if same_monitor && is_arranged && touches_bar {
                MonitorOverlap::Overlapping
            } else {
                MonitorOverlap::Clear
            }
        }
        SmartAutohideMode::Smart => {
            if touches_bar {
                MonitorOverlap::Overlapping
            } else {
                MonitorOverlap::Clear
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn decide_next_phase(
    current: HidePhase,
    overlap: MonitorOverlap,
    keep_for_popup: bool,
    cursor_on_bar: bool,
    cursor_at_edge: bool,
    mouse_down: bool,
    edge_hover_since: &mut Option<Instant>,
    leave_since: &mut Option<Instant>,
    now: Instant,
) -> HidePhase {
    if overlap == MonitorOverlap::Clear {
        *edge_hover_since = None;
        *leave_since = None;
        return HidePhase::Docked;
    }

    if overlap == MonitorOverlap::Fullscreen {
        *edge_hover_since = None;
        *leave_since = None;
        return if keep_for_popup {
            HidePhase::Peeking
        } else {
            HidePhase::Hidden
        };
    }

    // overlap == MonitorOverlap::Overlapping
    match current {
        HidePhase::Docked => {
            *edge_hover_since = None;
            *leave_since = None;
            if keep_for_popup || cursor_on_bar {
                HidePhase::Peeking
            } else {
                HidePhase::Hidden
            }
        }
        HidePhase::Hidden => {
            *leave_since = None;
            if keep_for_popup {
                *edge_hover_since = None;
                return HidePhase::Peeking;
            }
            if cursor_at_edge {
                // Dragging a file to the screen edge reveals immediately; casual hover waits 100ms.
                if mouse_down {
                    *edge_hover_since = None;
                    return HidePhase::Peeking;
                }
                let started = *edge_hover_since.get_or_insert(now);
                if now.saturating_duration_since(started)
                    >= Duration::from_millis(EDGE_REVEAL_DELAY_MS)
                {
                    *edge_hover_since = None;
                    return HidePhase::Peeking;
                }
            } else {
                *edge_hover_since = None;
            }
            HidePhase::Hidden
        }
        HidePhase::Peeking => {
            *edge_hover_since = None;
            if keep_for_popup || cursor_on_bar || cursor_at_edge {
                *leave_since = None;
                return HidePhase::Peeking;
            }
            let left_at = *leave_since.get_or_insert(now);
            if now.saturating_duration_since(left_at) >= Duration::from_millis(PEEK_LEAVE_DELAY_MS)
            {
                *leave_since = None;
                HidePhase::Hidden
            } else {
                HidePhase::Peeking
            }
        }
    }
}

pub fn detect_taskbar_edge(home_rect: RECT, mon_bounds: RECT) -> TaskbarEdge {
    let w = (home_rect.right - home_rect.left).max(1);
    let h = (home_rect.bottom - home_rect.top).max(1);
    if h > w {
        let dist_left = (home_rect.left - mon_bounds.left).abs();
        let dist_right = (mon_bounds.right - home_rect.right).abs();
        if dist_left <= dist_right {
            TaskbarEdge::Left
        } else {
            TaskbarEdge::Right
        }
    } else {
        let dist_top = (home_rect.top - mon_bounds.top).abs();
        let dist_bottom = (mon_bounds.bottom - home_rect.bottom).abs();
        if dist_top < dist_bottom {
            TaskbarEdge::Top
        } else {
            TaskbarEdge::Bottom
        }
    }
}

pub fn compute_docked_work_area(mon_bounds: RECT, home_rect: RECT, edge: TaskbarEdge) -> RECT {
    let mut work = mon_bounds;
    let w = (home_rect.right - home_rect.left).max(0);
    let h = (home_rect.bottom - home_rect.top).max(0);
    match edge {
        TaskbarEdge::Bottom => work.bottom = (mon_bounds.bottom - h).max(mon_bounds.top + 100),
        TaskbarEdge::Top => work.top = (mon_bounds.top + h).min(mon_bounds.bottom - 100),
        TaskbarEdge::Left => work.left = (mon_bounds.left + w).min(mon_bounds.right - 100),
        TaskbarEdge::Right => work.right = (mon_bounds.right - w).max(mon_bounds.left + 100),
    }
    work
}

/// Leaves a 1px margin on the taskbar edge so Windows DWM never promotes a normal maximized
/// window into fullscreen Z-band (which would trap `Shell_TrayWnd` underneath when peeking).
pub fn compute_expanded_work_area(mon_bounds: RECT, edge: TaskbarEdge) -> RECT {
    let mut work = mon_bounds;
    match edge {
        TaskbarEdge::Bottom => work.bottom = (mon_bounds.bottom - 1).max(mon_bounds.top + 100),
        TaskbarEdge::Top => work.top = (mon_bounds.top + 1).min(mon_bounds.bottom - 100),
        TaskbarEdge::Left => work.left = (mon_bounds.left + 1).min(mon_bounds.right - 100),
        TaskbarEdge::Right => work.right = (mon_bounds.right - 1).max(mon_bounds.left + 100),
    }
    work
}

pub fn compute_slide_rect(home_rect: RECT, edge: TaskbarEdge, progress: f64) -> RECT {
    let p = progress.clamp(0.0, 1.0);
    let w = (home_rect.right - home_rect.left).max(1);
    let h = (home_rect.bottom - home_rect.top).max(1);
    let (dx, dy) = match edge {
        TaskbarEdge::Bottom => (0, (f64::from(h) * p).round() as i32),
        TaskbarEdge::Top => (0, -(f64::from(h) * p).round() as i32),
        TaskbarEdge::Left => (-(f64::from(w) * p).round() as i32, 0),
        TaskbarEdge::Right => ((f64::from(w) * p).round() as i32, 0),
    };
    RECT {
        left: home_rect.left + dx,
        top: home_rect.top + dy,
        right: home_rect.right + dx,
        bottom: home_rect.bottom + dy,
    }
}

pub fn point_at_trigger_edge(pt: POINT, mon_bounds: RECT, edge: TaskbarEdge) -> bool {
    if !point_in_rect(pt, mon_bounds) {
        return false;
    }
    match edge {
        TaskbarEdge::Bottom => pt.y >= mon_bounds.bottom - EDGE_TRIGGER_PX,
        TaskbarEdge::Top => pt.y < mon_bounds.top + EDGE_TRIGGER_PX,
        TaskbarEdge::Left => pt.x < mon_bounds.left + EDGE_TRIGGER_PX,
        TaskbarEdge::Right => pt.x >= mon_bounds.right - EDGE_TRIGGER_PX,
    }
}

fn sanitize_home_rect(tray_rect: RECT, mon_bounds: RECT) -> RECT {
    if is_rect_inside_monitor(tray_rect, mon_bounds) {
        return tray_rect;
    }
    // Fallback if process started after a hard kill left the taskbar off-screen.
    let h = (tray_rect.bottom - tray_rect.top).clamp(30, 120);
    RECT {
        left: mon_bounds.left,
        top: mon_bounds.bottom - h,
        right: mon_bounds.right,
        bottom: mon_bounds.bottom,
    }
}

fn is_rect_inside_monitor(r: RECT, mon: RECT) -> bool {
    let Some(ix) = intersect_rect(r, mon) else {
        return false;
    };
    let rw = (r.right - r.left).max(1);
    let rh = (r.bottom - r.top).max(1);
    let iw = ix.right - ix.left;
    let ih = ix.bottom - ix.top;
    iw >= rw / 2 && ih >= rh / 2
}

fn rect_covers(outer: RECT, inner: RECT) -> bool {
    outer.left <= inner.left
        && outer.top <= inner.top
        && outer.right >= inner.right
        && outer.bottom >= inner.bottom
}

fn intersect_rect(a: RECT, b: RECT) -> Option<RECT> {
    let left = a.left.max(b.left);
    let top = a.top.max(b.top);
    let right = a.right.min(b.right);
    let bottom = a.bottom.min(b.bottom);
    (right > left && bottom > top).then_some(RECT {
        left,
        top,
        right,
        bottom,
    })
}

fn rects_intersect(a: RECT, b: RECT) -> bool {
    intersect_rect(a, b).is_some()
}

fn point_in_rect(pt: POINT, r: RECT) -> bool {
    pt.x >= r.left && pt.x < r.right && pt.y >= r.top && pt.y < r.bottom
}

fn point_in_rect_padded(pt: POINT, r: RECT, pad: i32) -> bool {
    pt.x >= r.left - pad
        && pt.x < r.right + pad
        && pt.y >= r.top - pad
        && pt.y < r.bottom + pad
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mon1() -> RECT {
        RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        }
    }

    fn bar1() -> RECT {
        RECT {
            left: 0,
            top: 1040,
            right: 1920,
            bottom: 1080,
        }
    }

    #[test]
    fn detects_all_four_edges_and_docked_work_areas() {
        let m = mon1();
        assert_eq!(detect_taskbar_edge(bar1(), m), TaskbarEdge::Bottom);
        assert_eq!(
            compute_docked_work_area(m, bar1(), TaskbarEdge::Bottom),
            RECT {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1040
            }
        );

        let top_bar = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 40,
        };
        assert_eq!(detect_taskbar_edge(top_bar, m), TaskbarEdge::Top);
        assert_eq!(
            compute_docked_work_area(m, top_bar, TaskbarEdge::Top).top,
            40
        );

        let left_bar = RECT {
            left: 0,
            top: 0,
            right: 62,
            bottom: 1080,
        };
        assert_eq!(detect_taskbar_edge(left_bar, m), TaskbarEdge::Left);
        assert_eq!(
            compute_docked_work_area(m, left_bar, TaskbarEdge::Left).left,
            62
        );

        let right_bar = RECT {
            left: 1858,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        assert_eq!(detect_taskbar_edge(right_bar, m), TaskbarEdge::Right);
        assert_eq!(
            compute_docked_work_area(m, right_bar, TaskbarEdge::Right).right,
            1858
        );
    }

    #[test]
    fn slide_rect_moves_cleanly_off_edge() {
        let b = bar1();
        assert_eq!(compute_slide_rect(b, TaskbarEdge::Bottom, 0.0), b);
        assert_eq!(
            compute_slide_rect(b, TaskbarEdge::Bottom, 0.5),
            RECT {
                left: 0,
                top: 1060,
                right: 1920,
                bottom: 1100
            }
        );
        assert_eq!(
            compute_slide_rect(b, TaskbarEdge::Bottom, 1.0),
            RECT {
                left: 0,
                top: 1080,
                right: 1920,
                bottom: 1120
            }
        );
    }

    #[test]
    fn overlap_classifier_respects_mode_and_monitor_isolation() {
        let m = mon1();
        let b = bar1();

        // Small window above the taskbar never hides it.
        let small = RECT {
            left: 100,
            top: 100,
            right: 900,
            bottom: 900,
        };
        assert_eq!(
            classify_window_overlap(SmartAutohideMode::Smart, true, false, false, false, small, b, m),
            MonitorOverlap::Clear
        );

        // Window touching the taskbar hides only in Smart mode (or if arranged in Maximized mode).
        let touching = RECT {
            left: 100,
            top: 200,
            right: 900,
            bottom: 1055,
        };
        assert_eq!(
            classify_window_overlap(SmartAutohideMode::Smart, true, false, false, false, touching, b, m),
            MonitorOverlap::Overlapping
        );
        assert_eq!(
            classify_window_overlap(SmartAutohideMode::Maximized, true, false, false, false, touching, b, m),
            MonitorOverlap::Clear
        );
        // Snapped Win+Left/Right arranged window hides in Maximized mode too.
        assert_eq!(
            classify_window_overlap(SmartAutohideMode::Maximized, true, false, true, false, touching, b, m),
            MonitorOverlap::Overlapping
        );

        // Maximized window on monitor 2 does NOT hide monitor 1's taskbar.
        let mon2_max = RECT {
            left: 1920,
            top: 0,
            right: 3840,
            bottom: 1080,
        };
        assert_eq!(
            classify_window_overlap(SmartAutohideMode::Smart, false, true, false, false, mon2_max, b, m),
            MonitorOverlap::Clear
        );

        // Fullscreen window reports Fullscreen so hover never wakes taskbar over games.
        assert_eq!(
            classify_window_overlap(SmartAutohideMode::Smart, true, false, false, true, m, b, m),
            MonitorOverlap::Fullscreen
        );
    }

    #[test]
    fn phase_machine_debounces_edge_hover_and_leave_and_blocks_fullscreen_hover() {
        let t0 = Instant::now();
        let mut hover_since = None;
        let mut leave_since = None;

        // Overlapping window hides docked taskbar immediately when cursor is away.
        let p = decide_next_phase(
            HidePhase::Docked,
            MonitorOverlap::Overlapping,
            false,
            false,
            false,
            false,
            &mut hover_since,
            &mut leave_since,
            t0,
        );
        assert_eq!(p, HidePhase::Hidden);

        // Casual edge touch for 50ms does NOT trigger peek yet (100ms guard).
        let p = decide_next_phase(
            HidePhase::Hidden,
            MonitorOverlap::Overlapping,
            false,
            false,
            true,
            false,
            &mut hover_since,
            &mut leave_since,
            t0,
        );
        assert_eq!(p, HidePhase::Hidden);
        let p = decide_next_phase(
            HidePhase::Hidden,
            MonitorOverlap::Overlapping,
            false,
            false,
            true,
            false,
            &mut hover_since,
            &mut leave_since,
            t0 + Duration::from_millis(50),
        );
        assert_eq!(p, HidePhase::Hidden);

        // After 105ms at edge -> peeks smoothly.
        let p = decide_next_phase(
            HidePhase::Hidden,
            MonitorOverlap::Overlapping,
            false,
            false,
            true,
            false,
            &mut hover_since,
            &mut leave_since,
            t0 + Duration::from_millis(105),
        );
        assert_eq!(p, HidePhase::Peeking);

        // Dragging a file to the edge (mouse_down) reveals immediately with 0ms delay.
        let mut h2 = None;
        let mut l2 = None;
        assert_eq!(
            decide_next_phase(
                HidePhase::Hidden,
                MonitorOverlap::Overlapping,
                false,
                false,
                true,
                true,
                &mut h2,
                &mut l2,
                t0,
            ),
            HidePhase::Peeking
        );

        // Leaving peeking bar waits 220ms before hiding again.
        let t1 = t0 + Duration::from_millis(200);
        assert_eq!(
            decide_next_phase(
                HidePhase::Peeking,
                MonitorOverlap::Overlapping,
                false,
                false,
                false,
                false,
                &mut hover_since,
                &mut leave_since,
                t1,
            ),
            HidePhase::Peeking
        );
        assert_eq!(
            decide_next_phase(
                HidePhase::Peeking,
                MonitorOverlap::Overlapping,
                false,
                false,
                false,
                false,
                &mut hover_since,
                &mut leave_since,
                t1 + Duration::from_millis(230),
            ),
            HidePhase::Hidden
        );

        // Fullscreen game blocks hover reveal completely.
        assert_eq!(
            decide_next_phase(
                HidePhase::Hidden,
                MonitorOverlap::Fullscreen,
                false,
                false,
                true,
                true,
                &mut hover_since,
                &mut leave_since,
                t1 + Duration::from_millis(500),
            ),
            HidePhase::Hidden
        );
    }

    #[test]
    fn maximized_frame_rect_preserves_dwm_border_margins() {
        let raw = RECT {
            left: 1912,
            top: -8,
            right: 3848,
            bottom: 1048,
        };
        let ext = RECT {
            left: 1920,
            top: 0,
            right: 3840,
            bottom: 1040,
        };
        let full = RECT {
            left: 1920,
            top: 0,
            right: 3840,
            bottom: 1080,
        };
        assert_eq!(
            compute_maximized_frame_rect(raw, ext, full),
            RECT {
                left: 1912,
                top: -8,
                right: 3848,
                bottom: 1088,
            }
        );
    }

    #[test]
    fn expanded_work_area_leaves_1px_edge_margin_for_dwm_zorder() {
        let m = mon1();
        assert_eq!(compute_expanded_work_area(m, TaskbarEdge::Bottom).bottom, 1079);
        assert_eq!(compute_expanded_work_area(m, TaskbarEdge::Top).top, 1);
        assert_eq!(compute_expanded_work_area(m, TaskbarEdge::Left).left, 1);
        assert_eq!(compute_expanded_work_area(m, TaskbarEdge::Right).right, 1919);
    }

    #[test]
    fn work_area_expansion_waits_for_hide_settle() {
        let t0 = Instant::now();
        assert!(!is_hide_settled_for_work_area(HidePhase::Hidden, false, None, t0));
        assert!(!is_hide_settled_for_work_area(
            HidePhase::Hidden,
            true,
            Some(t0),
            t0 + Duration::from_millis(15)
        ));
        assert!(is_hide_settled_for_work_area(
            HidePhase::Hidden,
            true,
            Some(t0),
            t0 + Duration::from_millis(HIDE_SETTLE_BEFORE_WORK_AREA_MS)
        ));
        assert!(is_hide_settled_for_work_area(HidePhase::Peeking, false, None, t0));
    }

    #[test]
    fn edge_trigger_is_per_monitor_and_strictly_at_screen_border() {
        let m1 = mon1();
        let m2 = RECT {
            left: 1920,
            top: 0,
            right: 3840,
            bottom: 1080,
        };
        assert!(point_at_trigger_edge(POINT { x: 500, y: 1079 }, m1, TaskbarEdge::Bottom));
        assert!(!point_at_trigger_edge(POINT { x: 500, y: 1070 }, m1, TaskbarEdge::Bottom));
        // Point at bottom of monitor 2 does NOT trigger monitor 1.
        assert!(!point_at_trigger_edge(POINT { x: 2500, y: 1079 }, m1, TaskbarEdge::Bottom));
        assert!(point_at_trigger_edge(POINT { x: 2500, y: 1079 }, m2, TaskbarEdge::Bottom));
    }
}
