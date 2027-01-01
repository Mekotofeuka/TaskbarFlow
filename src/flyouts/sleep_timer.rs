//! Gradual sleep volume fade timer for the Volume Mixer flyout.
//!
//! Lifecycle contract:
//! - Zero background threads and zero Core Audio calls while inactive (a single relaxed atomic
//!   check on the existing 1 Hz `TIMER_HEARTBEAT`).
//! - Uses a gentle perceptual curve so volume fades smoothly to silence instead of dropping
//!   abruptly at the bottom.
//! - Respects manual user volume adjustments during fade (never fights the user).
//! - At zero, pauses only actively playing media sessions (never starts paused players) and
//!   restores the original volume only when playback was confirmed paused (or nothing was playing).

use crate::config::Config;
use crate::flyout_canvas::{FlyoutRenderer, FontKind, RgbaF, TextAlign, ThemePalette};
use crate::flyouts::media;
use crate::flyouts::volume;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::{IMMDeviceEnumerator, MMDeviceEnumerator, eConsole, eRender};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};

pub const SLEEP_CARD_H: f32 = 56.0;

const PERCEPTUAL_EXPONENT: f32 = 1.65;
const MANUAL_RAISE_THRESHOLD: f32 = 0.035;
const POST_PAUSE_RESTORE_DELAY: Duration = Duration::from_millis(650);

static SLEEP_ACTIVE: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Debug, Default, PartialEq)]
pub struct SleepTimerSnapshot {
    pub active: bool,
    pub remaining_secs: u64,
    pub total_secs: u64,
    pub fading: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SleepCardAction {
    StartMinutes(u32),
    ExtendMinutes(u32),
    Cancel,
}

struct ActiveSleep {
    deadline: Instant,
    total_secs: u64,
    fade_secs: u64,
    pause_media: bool,
    restore_volume: bool,
    fading: bool,
    original_vol: Option<f32>,
    original_muted: bool,
    fade_base_vol: f32,
    fade_window_secs: f32,
    last_written_vol: Option<f32>,
}

fn engine_slot() -> &'static Mutex<Option<ActiveSleep>> {
    static SLOT: OnceLock<Mutex<Option<ActiveSleep>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

pub fn is_active() -> bool {
    SLEEP_ACTIVE.load(Ordering::Acquire)
}

pub fn snapshot() -> SleepTimerSnapshot {
    if !is_active() {
        return SleepTimerSnapshot::default();
    }
    let Ok(guard) = engine_slot().lock() else {
        return SleepTimerSnapshot::default();
    };
    let Some(ref st) = *guard else {
        return SleepTimerSnapshot::default();
    };
    let rem = st.deadline.saturating_duration_since(Instant::now()).as_secs();
    SleepTimerSnapshot {
        active: true,
        remaining_secs: rem,
        total_secs: st.total_secs,
        fading: st.fading,
    }
}

pub fn start(minutes: u32, cfg: &Config) {
    let mins = minutes.clamp(1, 240);
    let total_secs = u64::from(mins) * 60;
    let fade_secs = u64::from(cfg.sleep_timer_fade_secs).clamp(15, total_secs);
    let now = Instant::now();
    let (cur_vol, cur_muted) = read_master_volume().unwrap_or((0.5, false));

    let st = ActiveSleep {
        deadline: now + Duration::from_secs(total_secs),
        total_secs,
        fade_secs,
        pause_media: cfg.sleep_timer_pause_media,
        restore_volume: cfg.sleep_timer_restore_volume,
        fading: false,
        original_vol: Some(cur_vol),
        original_muted: cur_muted,
        fade_base_vol: cur_vol,
        fade_window_secs: fade_secs as f32,
        last_written_vol: None,
    };

    if let Ok(mut guard) = engine_slot().lock() {
        *guard = Some(st);
        SLEEP_ACTIVE.store(true, Ordering::Release);
    }
}

pub fn extend(extra_minutes: u32) {
    if !is_active() {
        return;
    }
    let extra = Duration::from_secs(u64::from(extra_minutes.clamp(1, 120)) * 60);
    let mut restore_pair: Option<(f32, bool)> = None;
    if let Ok(mut guard) = engine_slot().lock()
        && let Some(ref mut st) = *guard
    {
        st.deadline += extra;
        st.total_secs = st.total_secs.saturating_add(extra.as_secs());
        let rem = st.deadline.saturating_duration_since(Instant::now()).as_secs();
        if st.fading && rem > st.fade_secs {
            st.fading = false;
            st.last_written_vol = None;
            if let Some(orig) = st.original_vol {
                restore_pair = Some((orig, st.original_muted));
            }
        }
    }
    if let Some((vol, muted)) = restore_pair {
        apply_master_volume_and_mute(vol, muted);
    }
}

pub fn cancel() {
    if !is_active() {
        return;
    }
    let mut restore_pair: Option<(f32, bool)> = None;
    if let Ok(mut guard) = engine_slot().lock() {
        if let Some(st) = guard.take()
            && st.fading
            && let Some(orig) = st.original_vol
        {
            restore_pair = Some((orig, st.original_muted));
        }
        SLEEP_ACTIVE.store(false, Ordering::Release);
    }
    if let Some((vol, muted)) = restore_pair {
        apply_master_volume_and_mute(vol, muted);
    }
}

/// Called once per second on the existing `TIMER_HEARTBEAT`.
/// Does zero work when no sleep timer is running.
/// Returns `true` when state changed or is actively ticking (so open UI can refresh).
pub fn tick_if_active() -> bool {
    if !SLEEP_ACTIVE.load(Ordering::Acquire) {
        return false;
    }

    let now = Instant::now();
    let mut set_vol: Option<f32> = None;
    let mut finish_job: Option<(bool, bool, Option<f32>, bool)> = None;

    {
        let Ok(mut guard) = engine_slot().lock() else {
            return false;
        };
        let Some(ref mut st) = *guard else {
            SLEEP_ACTIVE.store(false, Ordering::Release);
            return false;
        };

        let rem_dur = st.deadline.saturating_duration_since(now);
        let rem_secs = rem_dur.as_secs_f32();

        if rem_dur.is_zero() {
            let job = (
                st.pause_media,
                st.restore_volume,
                st.original_vol,
                st.original_muted,
            );
            *guard = None;
            SLEEP_ACTIVE.store(false, Ordering::Release);
            finish_job = Some(job);
        } else if rem_secs <= st.fade_secs as f32 {
            let (actual_vol, actual_muted) = read_master_volume().unwrap_or((st.fade_base_vol, false));
            if !st.fading {
                // Capture the up-to-date volume right as the fade window starts.
                st.fading = true;
                st.original_vol = Some(actual_vol);
                st.original_muted = actual_muted;
                st.fade_base_vol = actual_vol;
                st.fade_window_secs = rem_secs.max(1.0);
                st.last_written_vol = Some(actual_vol);
            } else if !actual_muted {
                // Respect manual user volume changes during fade.
                if let Some(last) = st.last_written_vol
                    && actual_vol > last + MANUAL_RAISE_THRESHOLD
                {
                    st.fade_base_vol = actual_vol;
                    st.fade_window_secs = rem_secs.max(1.0);
                }
                let next = compute_fade_step(
                    st.fade_base_vol,
                    st.fade_window_secs,
                    rem_secs,
                    actual_vol,
                );
                if (actual_vol - next).abs() >= 0.004 || next <= 0.005 {
                    st.last_written_vol = Some(next);
                    set_vol = Some(next);
                }
            }
        }
    }

    if let Some(v) = set_vol {
        let (snapped, muted) = volume::snap_volume_and_mute(v);
        apply_master_volume_and_mute(snapped, muted);
    }

    if let Some((pause_media, restore_volume, orig_vol, orig_muted)) = finish_job {
        // Bring output cleanly to silence first.
        apply_master_volume_and_mute(0.0, true);
        if pause_media {
            let _ = thread::Builder::new().name("tf-sleep-end".into()).spawn(move || {
                let outcome = media::pause_all_playing_sessions();
                let safe_to_restore =
                    outcome.playing_found == 0 || outcome.paused_ok >= outcome.playing_found;
                if restore_volume && safe_to_restore {
                    thread::sleep(POST_PAUSE_RESTORE_DELAY);
                    if let Some(vol) = orig_vol {
                        restore_master_volume_bg(vol, orig_muted);
                    }
                }
            });
        }
    }

    true
}

/// Computes the next perceptual fade volume in `0.0..=1.0`, never raising above `actual_vol`.
pub fn compute_fade_step(
    base_vol: f32,
    window_secs: f32,
    remaining_secs: f32,
    actual_vol: f32,
) -> f32 {
    let base = base_vol.clamp(0.0, 1.0);
    let win = window_secs.max(1.0);
    let frac_left = (remaining_secs / win).clamp(0.0, 1.0);
    let target = (base * frac_left.powf(PERCEPTUAL_EXPONENT)).clamp(0.0, 1.0);
    target.min(actual_vol.clamp(0.0, 1.0))
}

pub fn format_countdown(secs: u64) -> String {
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

fn read_master_volume() -> Option<(f32, bool)> {
    unsafe {
        let enm: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
        let dev = enm.GetDefaultAudioEndpoint(eRender, eConsole).ok()?;
        let ep: IAudioEndpointVolume = dev.Activate(CLSCTX_ALL, None).ok()?;
        let vol = ep.GetMasterVolumeLevelScalar().ok()?;
        let muted = ep.GetMute().map(|b| b.as_bool()).unwrap_or(false);
        Some((vol.clamp(0.0, 1.0), muted))
    }
}

fn apply_master_volume_and_mute(vol: f32, muted: bool) {
    volume::set_master_volume_and_mute(vol, Some(muted));
}

fn restore_master_volume_bg(vol: f32, muted: bool) {
    let init_ok = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() };
    unsafe {
        if let Ok(enm) = CoCreateInstance::<_, IMMDeviceEnumerator>(
            &MMDeviceEnumerator,
            None,
            CLSCTX_ALL,
        ) && let Ok(dev) = enm.GetDefaultAudioEndpoint(eRender, eConsole)
            && let Ok(ep) = dev.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None)
        {
            let _ = ep.SetMasterVolumeLevelScalar(vol.clamp(0.0, 1.0), std::ptr::null());
            let _ = ep.SetMute(muted, std::ptr::null());
        }
    }
    if init_ok {
        unsafe { CoUninitialize() };
    }
}

#[derive(Debug, Clone, Copy)]
pub struct SleepCardLayout {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub presets: [(f32, f32, f32, f32, u32); 3],
    pub extend_rect: (f32, f32, f32, f32),
    pub cancel_rect: (f32, f32, f32, f32),
}

impl SleepCardLayout {
    pub fn compute(x: f32, y: f32, w: f32) -> Self {
        let pill_w = 42.0;
        let pill_h = 26.0;
        let gap = 6.0;
        let py = y + (SLEEP_CARD_H - pill_h) * 0.5;
        let right = x + w - 10.0;
        let p60_x = right - pill_w;
        let p30_x = p60_x - gap - pill_w;
        let p15_x = p30_x - gap - pill_w;

        let cancel_w = 64.0;
        let extend_w = 48.0;
        let cancel_x = right - cancel_w;
        let extend_x = cancel_x - gap - extend_w;

        Self {
            x,
            y,
            w,
            presets: [
                (p15_x, py, pill_w, pill_h, 15),
                (p30_x, py, pill_w, pill_h, 30),
                (p60_x, py, pill_w, pill_h, 60),
            ],
            extend_rect: (extend_x, py, extend_w, pill_h),
            cancel_rect: (cancel_x, py, cancel_w, pill_h),
        }
    }

    pub fn hit_test(&self, xf: f32, yf: f32, active: bool) -> Option<SleepCardAction> {
        if active {
            let (ex, ey, ew, eh) = self.extend_rect;
            if xf >= ex && xf <= ex + ew && yf >= ey && yf <= ey + eh {
                return Some(SleepCardAction::ExtendMinutes(15));
            }
            let (cx, cy, cw, ch) = self.cancel_rect;
            if xf >= cx && xf <= cx + cw && yf >= cy && yf <= cy + ch {
                return Some(SleepCardAction::Cancel);
            }
        } else {
            for (px, py, pw, ph, mins) in self.presets {
                if xf >= px && xf <= px + pw && yf >= py && yf <= py + ph {
                    return Some(SleepCardAction::StartMinutes(mins));
                }
            }
        }
        None
    }
}

/// Renders the compact Sleep Timer card inside the Volume Mixer.
/// Returns tooltip `(anchor_x, anchor_y, anchor_w, text)` on hover.
#[allow(clippy::too_many_arguments)]
pub fn render_sleep_card(
    r: &FlyoutRenderer,
    snap: &SleepTimerSnapshot,
    layout: &SleepCardLayout,
    hover_x: i32,
    hover_y: i32,
    pause_media: bool,
    pal: ThemePalette,
    ru: bool,
) -> Option<(f32, f32, f32, String)> {
    let border_col = if snap.active {
        RgbaF::new(pal.accent.r, pal.accent.g, pal.accent.b, 0.55)
    } else {
        pal.border
    };
    r.fill_rounded_rect(layout.x, layout.y, layout.w, SLEEP_CARD_H, 11.0, pal.card_bg);
    r.stroke_rounded_rect(layout.x, layout.y, layout.w, SLEEP_CARD_H, 11.0, 1.0, border_col);

    // Moon icon on the left
    let icon_col = if snap.active { pal.accent } else { pal.muted };
    r.fill_crescent_moon(layout.x + 22.0, layout.y + SLEEP_CARD_H * 0.5, 7.5, icon_col);

    let hx = hover_x as f32;
    let hy = hover_y as f32;
    let mut tooltip: Option<(f32, f32, f32, String)> = None;

    if snap.active {
        let time_str = format_countdown(snap.remaining_secs);
        let head = if snap.fading {
            if ru {
                format!("Затухание · {time_str}")
            } else {
                format!("Fading out · {time_str}")
            }
        } else if ru {
            format!("Таймер сна · {time_str}")
        } else {
            format!("Sleep timer · {time_str}")
        };
        let sub = if pause_media {
            if ru {
                "Плавный спад и пауза"
            } else {
                "Gentle fade & pause"
            }
        } else if ru {
            "Плавное снижение до 0%"
        } else {
            "Gentle fade to 0%"
        };

        let text_w = (layout.extend_rect.0 - (layout.x + 42.0) - 6.0).max(80.0);
        r.draw_text(
            &head,
            layout.x + 42.0,
            layout.y + 8.0,
            text_w,
            19.0,
            FontKind::Sm,
            TextAlign::Left,
            if snap.fading { pal.accent } else { pal.text },
        );
        r.draw_text(
            sub,
            layout.x + 42.0,
            layout.y + 27.0,
            text_w,
            16.0,
            FontKind::Xs,
            TextAlign::Left,
            pal.muted,
        );

        // Thin countdown progress bar at bottom edge of card
        let bar_x = layout.x + 12.0;
        let bar_w = layout.w - 24.0;
        let bar_y = layout.y + SLEEP_CARD_H - 5.0;
        r.fill_rounded_rect(bar_x, bar_y, bar_w, 2.0, 1.0, pal.track_bg);
        let frac = if snap.total_secs > 0 {
            (snap.remaining_secs as f32 / snap.total_secs as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };
        if frac > 0.01 {
            r.fill_rounded_rect(bar_x, bar_y, bar_w * frac, 2.0, 1.0, pal.accent);
        }

        // +15m button
        let (ex, ey, ew, eh) = layout.extend_rect;
        let ex_hov = hx >= ex && hx <= ex + ew && hy >= ey && hy <= ey + eh;
        r.fill_rounded_rect(
            ex,
            ey,
            ew,
            eh,
            7.0,
            if ex_hov { pal.card_hover } else { pal.track_bg },
        );
        r.draw_text(
            if ru { "+15м" } else { "+15m" },
            ex,
            ey,
            ew,
            eh,
            FontKind::Xs,
            TextAlign::Center,
            pal.text,
        );
        if ex_hov {
            tooltip = Some((
                ex,
                ey,
                ew,
                if ru {
                    "Добавить 15 минут"
                } else {
                    "Add 15 minutes"
                }
                .to_string(),
            ));
        }

        // Cancel button
        let (cx, cy, cw, ch) = layout.cancel_rect;
        let c_hov = hx >= cx && hx <= cx + cw && hy >= cy && hy <= cy + ch;
        r.fill_rounded_rect(
            cx,
            cy,
            cw,
            ch,
            7.0,
            if c_hov {
                RgbaF::new(pal.danger.r, pal.danger.g, pal.danger.b, 0.25)
            } else {
                RgbaF::new(pal.danger.r, pal.danger.g, pal.danger.b, 0.14)
            },
        );
        r.draw_text(
            if ru { "Отмена" } else { "Cancel" },
            cx,
            cy,
            cw,
            ch,
            FontKind::Xs,
            TextAlign::Center,
            pal.danger,
        );
        if c_hov {
            tooltip = Some((
                cx,
                cy,
                cw,
                if ru {
                    "Отменить таймер и вернуть громкость"
                } else {
                    "Cancel timer and restore volume"
                }
                .to_string(),
            ));
        }
    } else {
        let text_w = (layout.presets[0].0 - (layout.x + 42.0) - 6.0).max(70.0);
        r.draw_text(
            if ru { "Таймер сна" } else { "Sleep timer" },
            layout.x + 42.0,
            layout.y + 9.0,
            text_w,
            19.0,
            FontKind::Sm,
            TextAlign::Left,
            pal.text,
        );
        r.draw_text(
            if pause_media {
                if ru {
                    "Плавный спад + пауза"
                } else {
                    "Smooth fade + pause"
                }
            } else if ru {
                "Плавное затухание"
            } else {
                "Smooth volume fade"
            },
            layout.x + 42.0,
            layout.y + 29.0,
            text_w,
            16.0,
            FontKind::Xs,
            TextAlign::Left,
            pal.muted,
        );

        for (px, py, pw, ph, mins) in layout.presets {
            let hov = hx >= px && hx <= px + pw && hy >= py && hy <= py + ph;
            r.fill_rounded_rect(
                px,
                py,
                pw,
                ph,
                7.0,
                if hov {
                    RgbaF::new(pal.accent.r, pal.accent.g, pal.accent.b, 0.24)
                } else {
                    pal.track_bg
                },
            );
            if hov {
                r.stroke_rounded_rect(
                    px,
                    py,
                    pw,
                    ph,
                    7.0,
                    1.0,
                    RgbaF::new(pal.accent.r, pal.accent.g, pal.accent.b, 0.55),
                );
            }
            let lbl = if ru {
                format!("{mins}м")
            } else {
                format!("{mins}m")
            };
            r.draw_text(
                &lbl,
                px,
                py,
                pw,
                ph,
                FontKind::Xs,
                TextAlign::Center,
                if hov { pal.text } else { pal.muted },
            );
            if hov {
                let tip = if ru {
                    format!("Плавно убавить звук через {mins} мин")
                } else {
                    format!("Fade volume out in {mins} min")
                };
                tooltip = Some((px, py, pw, tip));
            }
        }
    }

    tooltip
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn perceptual_fade_curve_is_monotonic_and_gentle_near_zero() {
        let start = compute_fade_step(0.8, 120.0, 120.0, 0.8);
        let mid = compute_fade_step(0.8, 120.0, 60.0, 0.8);
        let late = compute_fade_step(0.8, 120.0, 15.0, 0.8);
        let end = compute_fade_step(0.8, 120.0, 0.0, 0.8);

        assert!((start - 0.8).abs() < 1e-4);
        // Perceptual curve sits below linear midpoint (0.4) for a gentler tail.
        assert!(mid < 0.35 && mid > 0.20);
        assert!(late < mid && late > 0.01);
        assert_eq!(end, 0.0);
    }

    #[test]
    fn fade_never_raises_volume_above_manual_user_lower() {
        let v = compute_fade_step(0.8, 120.0, 90.0, 0.25);
        assert!((v - 0.25).abs() < 1e-5);
    }

    #[test]
    fn format_countdown_handles_minutes_and_hours() {
        assert_eq!(format_countdown(0), "00:00");
        assert_eq!(format_countdown(65), "01:05");
        assert_eq!(format_countdown(900), "15:00");
        assert_eq!(format_countdown(3661), "1:01:01");
    }

    #[test]
    fn layout_hit_test_matches_idle_and_active_controls() {
        let lay = SleepCardLayout::compute(14.0, 100.0, 352.0);
        let (p15x, p15y, _, _, _) = lay.presets[0];
        assert_eq!(
            lay.hit_test(p15x + 10.0, p15y + 10.0, false),
            Some(SleepCardAction::StartMinutes(15))
        );
        let (ex, ey, _, _) = lay.extend_rect;
        assert_eq!(
            lay.hit_test(ex + 10.0, ey + 10.0, true),
            Some(SleepCardAction::ExtendMinutes(15))
        );
        let (cx, cy, _, _) = lay.cancel_rect;
        assert_eq!(
            lay.hit_test(cx + 10.0, cy + 10.0, true),
            Some(SleepCardAction::Cancel)
        );
    }
}
