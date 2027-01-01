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
use crate::flyouts::text_input::TextInputState;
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
    OpenCustom,
    FocusCustomInput,
    ConfirmCustom,
    CancelCustom,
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
    start_secs(u64::from(mins) * 60, cfg);
}

pub fn start_secs(total_secs: u64, cfg: &Config) {
    let total_secs = total_secs.clamp(10, 24 * 3600);
    let fade_secs = if total_secs < 60 {
        u64::from(cfg.sleep_timer_fade_secs)
            .min(total_secs / 2)
            .max(5)
    } else {
        u64::from(cfg.sleep_timer_fade_secs).clamp(15, total_secs)
    };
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

/// Parses a human-friendly duration into seconds (`10..=86400`).
/// Accepts plain minutes (`"25"`), units in RU/EN (`"15м"`, `"90с"`, `"1ч 30м"`, `"1.5h"`, `"2m 30s"`),
/// and colon notation (`"1:30"` -> 1h 30m, `"0:01:30"` -> 90s).
pub fn parse_duration_secs(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    // Colon format: H:MM or H:MM:SS
    if trimmed.contains(':') {
        let parts: Vec<&str> = trimmed.split(':').map(str::trim).collect();
        let secs = match parts.as_slice() {
            [h, m] => {
                let hv: u64 = h.parse().ok()?;
                let mv: u64 = m.parse().ok()?;
                if mv >= 60 {
                    return None;
                }
                hv.checked_mul(3600)?.checked_add(mv.checked_mul(60)?)?
            }
            [h, m, s] => {
                let hv: u64 = h.parse().ok()?;
                let mv: u64 = m.parse().ok()?;
                let sv: u64 = s.parse().ok()?;
                if mv >= 60 || sv >= 60 {
                    return None;
                }
                hv.checked_mul(3600)?
                    .checked_add(mv.checked_mul(60)?)?
                    .checked_add(sv)?
            }
            _ => return None,
        };
        return (10..=24 * 3600).contains(&secs).then_some(secs);
    }

    let lower = trimmed.to_lowercase();
    let chars: Vec<char> = lower.chars().collect();
    let mut i = 0usize;
    let mut total_secs = 0.0f64;
    let mut token_count = 0usize;
    let mut last_unit: Option<char> = None;

    while i < chars.len() {
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        if i >= chars.len() {
            break;
        }
        let num_start = i;
        let mut saw_dot = false;
        while i < chars.len() {
            let c = chars[i];
            if c.is_ascii_digit() {
                i += 1;
            } else if (c == '.' || c == ',') && !saw_dot {
                saw_dot = true;
                i += 1;
            } else {
                break;
            }
        }
        if i == num_start {
            return None;
        }
        let num_str: String = chars[num_start..i]
            .iter()
            .map(|&c| if c == ',' { '.' } else { c })
            .collect();
        let val: f64 = num_str.parse().ok()?;
        if !val.is_finite() || val < 0.0 {
            return None;
        }

        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        let unit_start = i;
        while i < chars.len() && chars[i].is_alphabetic() {
            i += 1;
        }
        let unit: String = chars[unit_start..i].iter().collect();
        let (mult, kind) = match unit.as_str() {
            "h" | "hr" | "hrs" | "hour" | "hours" | "ч" | "час" | "часа" | "часов" => {
                (3600.0, 'h')
            }
            "m" | "min" | "mins" | "minute" | "minutes" | "м" | "мин" | "минута" | "минуты"
            | "минут" => (60.0, 'm'),
            "s" | "sec" | "secs" | "second" | "seconds" | "с" | "сек" | "секунда" | "секунды"
            | "секунд" => (1.0, 's'),
            "" => match last_unit {
                Some('h') => (60.0, 'm'),
                Some('m') => (1.0, 's'),
                _ => (60.0, 'm'),
            },
            _ => return None,
        };
        total_secs += val * mult;
        last_unit = Some(kind);
        token_count += 1;
    }

    if token_count == 0 || !total_secs.is_finite() {
        return None;
    }
    let rounded = total_secs.round() as u64;
    (10..=24 * 3600).contains(&rounded).then_some(rounded)
}

/// Builds a plain-language explanation of the Sleep Timer reflecting the user's real settings.
pub fn format_info_tooltip(cfg: &Config, ru: bool) -> String {
    let fade = cfg.sleep_timer_fade_secs.max(15);
    let fade_lbl = if fade < 60 {
        if ru {
            format!("{fade} сек")
        } else {
            format!("{fade} sec")
        }
    } else if fade.is_multiple_of(60) {
        let m = fade / 60;
        if ru {
            format!("{m} мин")
        } else {
            format!("{m} min")
        }
    } else {
        let m = fade / 60;
        let s = fade % 60;
        if ru {
            format!("{m} мин {s} с")
        } else {
            format!("{m}m {s}s")
        }
    };

    if ru {
        let mut out = format!("Плавно убавит звук до 0% за последние {fade_lbl}");
        if cfg.sleep_timer_pause_media {
            out.push_str(", поставит плеер на паузу");
            if cfg.sleep_timer_restore_volume {
                out.push_str(" и вернёт прежнюю громкость");
            }
        }
        out
    } else {
        let mut out = format!("Smoothly fades volume to 0% over the last {fade_lbl}");
        if cfg.sleep_timer_pause_media {
            out.push_str(", pauses active media");
            if cfg.sleep_timer_restore_volume {
                out.push_str(" and restores previous volume");
            }
        }
        out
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
    pub info_rect: (f32, f32, f32, f32),
    pub presets: [(f32, f32, f32, f32, u32); 3],
    pub custom_btn_rect: (f32, f32, f32, f32),
    pub custom_input_rect: (f32, f32, f32, f32),
    pub custom_ok_rect: (f32, f32, f32, f32),
    pub custom_cancel_rect: (f32, f32, f32, f32),
    pub extend_rect: (f32, f32, f32, f32),
    pub cancel_rect: (f32, f32, f32, f32),
}

impl SleepCardLayout {
    pub fn compute(x: f32, y: f32, w: f32) -> Self {
        let pill_w = 35.0;
        let custom_w = 46.0;
        let pill_h = 26.0;
        let gap = 4.0;
        let py = y + (SLEEP_CARD_H - pill_h) * 0.5;
        let right = x + w - 10.0;
        let custom_x = right - custom_w;
        let p60_x = custom_x - gap - pill_w;
        let p30_x = p60_x - gap - pill_w;
        let p15_x = p30_x - gap - pill_w;

        let cancel_w = 62.0;
        let extend_w = 46.0;
        let cancel_x = right - cancel_w;
        let extend_x = cancel_x - 6.0 - extend_w;

        let edit_btn = 24.0;
        let edit_y = y + 24.0;
        let c_cancel_x = right - edit_btn;
        let c_ok_x = c_cancel_x - 4.0 - edit_btn;
        let c_in_x = x + 42.0;
        let c_in_w = (c_ok_x - c_in_x - 6.0).max(80.0);

        Self {
            x,
            y,
            w,
            info_rect: (x + 122.0, y + 10.0, 16.0, 16.0),
            presets: [
                (p15_x, py, pill_w, pill_h, 15),
                (p30_x, py, pill_w, pill_h, 30),
                (p60_x, py, pill_w, pill_h, 60),
            ],
            custom_btn_rect: (custom_x, py, custom_w, pill_h),
            custom_input_rect: (c_in_x, edit_y, c_in_w, edit_btn),
            custom_ok_rect: (c_ok_x, edit_y, edit_btn, edit_btn),
            custom_cancel_rect: (c_cancel_x, edit_y, edit_btn, edit_btn),
            extend_rect: (extend_x, py, extend_w, pill_h),
            cancel_rect: (cancel_x, py, cancel_w, pill_h),
        }
    }

    pub fn hit_test(
        &self,
        xf: f32,
        yf: f32,
        active: bool,
        editing: bool,
    ) -> Option<SleepCardAction> {
        if editing {
            let (ox, oy, ow, oh) = self.custom_ok_rect;
            if xf >= ox && xf <= ox + ow && yf >= oy && yf <= oy + oh {
                return Some(SleepCardAction::ConfirmCustom);
            }
            let (cx, cy, cw, ch) = self.custom_cancel_rect;
            if xf >= cx && xf <= cx + cw && yf >= cy && yf <= cy + ch {
                return Some(SleepCardAction::CancelCustom);
            }
            let (ix, iy, iw, ih) = self.custom_input_rect;
            if xf >= ix && xf <= ix + iw && yf >= iy && yf <= iy + ih {
                return Some(SleepCardAction::FocusCustomInput);
            }
            return None;
        }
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
            let (bx, by, bw, bh) = self.custom_btn_rect;
            if xf >= bx && xf <= bx + bw && yf >= by && yf <= by + bh {
                return Some(SleepCardAction::OpenCustom);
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
    cfg: &Config,
    custom_input: Option<&TextInputState>,
    custom_error: bool,
    pal: ThemePalette,
    ru: bool,
) -> Option<(f32, f32, f32, String)> {
    let pause_media = cfg.sleep_timer_pause_media;
    let editing = custom_input.is_some();
    let border_col = if custom_error {
        RgbaF::new(pal.danger.r, pal.danger.g, pal.danger.b, 0.72)
    } else if snap.active || editing {
        RgbaF::new(pal.accent.r, pal.accent.g, pal.accent.b, 0.55)
    } else {
        pal.border
    };
    r.fill_rounded_rect(layout.x, layout.y, layout.w, SLEEP_CARD_H, 11.0, pal.card_bg);
    r.stroke_rounded_rect(layout.x, layout.y, layout.w, SLEEP_CARD_H, 11.0, 1.0, border_col);

    // Moon icon on the left
    let icon_col = if snap.active || editing {
        pal.accent
    } else {
        pal.muted
    };
    r.fill_crescent_moon(layout.x + 22.0, layout.y + SLEEP_CARD_H * 0.5, 7.5, icon_col);

    let hx = hover_x as f32;
    let hy = hover_y as f32;
    let mut tooltip: Option<(f32, f32, f32, String)> = None;

    if let Some(ti) = custom_input {
        let hint_lbl = if custom_error {
            if ru {
                "Укажите время: 15м, 1ч 30м или 90с"
            } else {
                "Enter time: 15m, 1h 30m, or 90s"
            }
        } else if ru {
            "Своё время · Enter — старт"
        } else {
            "Custom time · Enter to start"
        };
        r.draw_text(
            hint_lbl,
            layout.x + 42.0,
            layout.y + 5.0,
            layout.w - 54.0,
            16.0,
            FontKind::Xs,
            TextAlign::Left,
            if custom_error { pal.danger } else { pal.muted },
        );

        let (ix, iy, iw, ih) = layout.custom_input_rect;
        let is_dark = pal.text.r > 0.5;
        let field_bg = if is_dark {
            RgbaF::new(0.05, 0.07, 0.11, 0.72)
        } else {
            RgbaF::new(1.0, 1.0, 1.0, 0.88)
        };
        r.fill_rounded_rect(ix, iy, iw, ih, 6.0, field_bg);
        r.stroke_rounded_rect(
            ix,
            iy,
            iw,
            ih,
            6.0,
            1.1,
            if custom_error { pal.danger } else { pal.accent },
        );

        let pad_x = 7.0;
        let text_x = ix + pad_x;
        let text_w = (iw - pad_x * 2.0).max(20.0);
        r.push_clip(ix + 2.0, iy, iw - 4.0, ih);
        if ti.text.is_empty() {
            r.draw_text(
                if ru {
                    "15м, 1ч 30м, 90с"
                } else {
                    "15m, 1h 30m, 90s"
                },
                text_x,
                iy,
                text_w,
                ih,
                FontKind::Xs,
                TextAlign::Left,
                RgbaF::new(pal.muted.r, pal.muted.g, pal.muted.b, 0.65),
            );
        } else {
            if let Some((s, e)) = ti.selection_range() {
                let x1 = r.measure_text_x(&ti.text, s, FontKind::Xs);
                let x2 = r.measure_text_x(&ti.text, e, FontKind::Xs);
                r.fill_rounded_rect(
                    text_x + x1,
                    iy + 4.0,
                    (x2 - x1).max(2.0),
                    ih - 8.0,
                    2.0,
                    pal.accent_soft,
                );
            }
            r.draw_text(
                &ti.text,
                text_x,
                iy,
                text_w,
                ih,
                FontKind::Xs,
                TextAlign::Left,
                pal.text,
            );
        }
        if ti.is_caret_visible() {
            let cx = text_x + r.measure_text_x(&ti.text, ti.caret, FontKind::Xs).min(text_w);
            r.draw_line(cx, iy + 5.0, cx, iy + ih - 5.0, 1.3, pal.accent);
        }
        r.pop_clip();

        let (ox, oy, ow, oh) = layout.custom_ok_rect;
        let ok_hov = hx >= ox && hx <= ox + ow && hy >= oy && hy <= oy + oh;
        r.fill_rounded_rect(
            ox,
            oy,
            ow,
            oh,
            6.0,
            if ok_hov {
                RgbaF::new(pal.accent.r, pal.accent.g, pal.accent.b, 0.32)
            } else {
                pal.accent_soft
            },
        );
        volume::draw_check_glyph(r, ox + ow * 0.5, oy + oh * 0.5, pal.accent);

        let (cx, cy, cw, ch) = layout.custom_cancel_rect;
        let c_hov = hx >= cx && hx <= cx + cw && hy >= cy && hy <= cy + ch;
        r.fill_rounded_rect(
            cx,
            cy,
            cw,
            ch,
            6.0,
            if c_hov { pal.card_hover } else { pal.track_bg },
        );
        volume::draw_cross_glyph(
            r,
            cx + cw * 0.5,
            cy + ch * 0.5,
            if c_hov { pal.text } else { pal.muted },
        );
        return None;
    }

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
        if hx >= layout.x + 6.0
            && hx < layout.extend_rect.0 - 4.0
            && hy >= layout.y + 4.0
            && hy <= layout.y + SLEEP_CARD_H - 4.0
        {
            tooltip = Some((
                layout.x + 42.0,
                layout.y + 8.0,
                text_w,
                format_info_tooltip(cfg, ru),
            ));
        }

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
        let title_w = (layout.info_rect.0 - (layout.x + 42.0) - 2.0).max(60.0);
        r.draw_text(
            if ru { "Таймер сна" } else { "Sleep timer" },
            layout.x + 42.0,
            layout.y + 9.0,
            title_w,
            19.0,
            FontKind::Sm,
            TextAlign::Left,
            pal.text,
        );

        let (ix, iy, iw, ih) = layout.info_rect;
        let info_hov = hx >= ix - 3.0
            && hx <= ix + iw + 3.0
            && hy >= iy - 3.0
            && hy <= iy + ih + 3.0;
        let title_hov = hx >= layout.x + 8.0
            && hx < layout.presets[0].0 - 6.0
            && hy >= layout.y + 6.0
            && hy <= layout.y + SLEEP_CARD_H - 6.0;
        volume::draw_info_glyph(
            r,
            ix + iw * 0.5,
            iy + ih * 0.5,
            if info_hov { pal.accent } else { pal.muted },
        );
        if info_hov || title_hov {
            tooltip = Some((ix, iy, iw, format_info_tooltip(cfg, ru)));
        }

        let sub_w = (layout.presets[0].0 - (layout.x + 42.0) - 6.0).max(70.0);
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
            sub_w,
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

        // Custom time button ("Своё" / "Set")
        let (bx, by, bw, bh) = layout.custom_btn_rect;
        let b_hov = hx >= bx && hx <= bx + bw && hy >= by && hy <= by + bh;
        r.fill_rounded_rect(
            bx,
            by,
            bw,
            bh,
            7.0,
            if b_hov {
                RgbaF::new(pal.accent.r, pal.accent.g, pal.accent.b, 0.24)
            } else {
                pal.track_bg
            },
        );
        if b_hov {
            r.stroke_rounded_rect(
                bx,
                by,
                bw,
                bh,
                7.0,
                1.0,
                RgbaF::new(pal.accent.r, pal.accent.g, pal.accent.b, 0.55),
            );
        }
        r.draw_text(
            if ru { "Своё" } else { "Set" },
            bx,
            by,
            bw,
            bh,
            FontKind::Xs,
            TextAlign::Center,
            if b_hov { pal.text } else { pal.muted },
        );
        if b_hov {
            tooltip = Some((
                bx,
                by,
                bw,
                if ru {
                    "Задать своё время (минуты, часы или секунды)"
                } else {
                    "Enter custom duration (minutes, hours, or seconds)"
                }
                .to_string(),
            ));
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
        let lay = SleepCardLayout::compute(14.0, 100.0, 384.0);
        let (p15x, p15y, _, _, _) = lay.presets[0];
        assert_eq!(
            lay.hit_test(p15x + 10.0, p15y + 10.0, false, false),
            Some(SleepCardAction::StartMinutes(15))
        );
        let (bx, by, _, _) = lay.custom_btn_rect;
        assert_eq!(
            lay.hit_test(bx + 10.0, by + 10.0, false, false),
            Some(SleepCardAction::OpenCustom)
        );
        let (ox, oy, _, _) = lay.custom_ok_rect;
        assert_eq!(
            lay.hit_test(ox + 10.0, oy + 10.0, false, true),
            Some(SleepCardAction::ConfirmCustom)
        );
        let (ex, ey, _, _) = lay.extend_rect;
        assert_eq!(
            lay.hit_test(ex + 10.0, ey + 10.0, true, false),
            Some(SleepCardAction::ExtendMinutes(15))
        );
        let (cx, cy, _, _) = lay.cancel_rect;
        assert_eq!(
            lay.hit_test(cx + 10.0, cy + 10.0, true, false),
            Some(SleepCardAction::Cancel)
        );
    }

    #[test]
    fn parse_duration_secs_handles_ru_en_and_colon_formats() {
        assert_eq!(parse_duration_secs("15"), Some(900));
        assert_eq!(parse_duration_secs("15м"), Some(900));
        assert_eq!(parse_duration_secs("15m"), Some(900));
        assert_eq!(parse_duration_secs("90с"), Some(90));
        assert_eq!(parse_duration_secs("45 sec"), Some(45));
        assert_eq!(parse_duration_secs("1ч 30м"), Some(5400));
        assert_eq!(parse_duration_secs("1h 20m 15s"), Some(4815));
        assert_eq!(parse_duration_secs("1.5ч"), Some(5400));
        assert_eq!(parse_duration_secs("1:30"), Some(5400));
        assert_eq!(parse_duration_secs("0:01:30"), Some(90));
        assert_eq!(parse_duration_secs("0"), None);
        assert_eq!(parse_duration_secs("5s"), None);
        assert_eq!(parse_duration_secs("abc"), None);
    }

    #[test]
    fn info_tooltip_reflects_config_options() {
        let mut cfg = Config {
            sleep_timer_fade_secs: 120,
            sleep_timer_pause_media: true,
            sleep_timer_restore_volume: true,
            ..Default::default()
        };
        let ru = format_info_tooltip(&cfg, true);
        assert!(ru.contains("2 мин"));
        assert!(ru.contains("паузу"));
        assert!(ru.contains("вернёт"));

        cfg.sleep_timer_pause_media = false;
        let en = format_info_tooltip(&cfg, false);
        assert!(en.contains("2 min"));
        assert!(!en.contains("pauses"));
    }
}
