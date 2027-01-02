//! Mouse-wheel volume control & middle-click mute with lightweight glass OSD capsule.
//!
//! Zero background threads and zero windows until triggered; hides and frees its render surface
//! automatically after `OSD_HIDE_MS` without stealing foreground focus from games or apps.

use crate::config::{Config, UiTheme};
use crate::flyout_canvas::{FlyoutRenderer, FontKind, RgbaF, TextAlign};
use crate::flyouts::volume;
use crate::win32_api;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, SW_HIDE, SW_SHOWNOACTIVATE, ShowWindow, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

pub const WHEEL_DELTA: i32 = 120;
pub const WHEEL_RESET_TIMEOUT: Duration = Duration::from_millis(1800);
pub const OSD_HIDE_MS: u32 = 1200;

/// Accumulates high-resolution / fractional mouse-wheel deltas (`WHEEL_DELTA = 120` per detent)
/// and clears stale remainders after `WHEEL_RESET_TIMEOUT` or a direction flip.
#[derive(Debug, Default)]
pub struct WheelAccumulator {
    accum: i32,
    last_event: Option<Instant>,
}

impl WheelAccumulator {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, delta: i32) -> i32 {
        self.push_at(delta, Instant::now())
    }

    pub fn push_at(&mut self, delta: i32, now: Instant) -> i32 {
        if delta == 0 {
            return 0;
        }
        if let Some(prev) = self.last_event
            && now.saturating_duration_since(prev) >= WHEEL_RESET_TIMEOUT
        {
            self.accum = 0;
        }
        if self.accum != 0 && self.accum.signum() != delta.signum() {
            self.accum = 0;
        }
        self.accum = self.accum.saturating_add(delta);
        self.last_event = Some(now);
        let ticks = self.accum / WHEEL_DELTA;
        self.accum %= WHEEL_DELTA;
        ticks
    }

    pub fn reset(&mut self) {
        self.accum = 0;
        self.last_event = None;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VolumeOsdState {
    pub pct: u8,
    pub muted: bool,
}

/// Computes the next `(percent, muted)` state for `ticks` wheel detents.
/// Uses fine `1%` precision at/below `10%` (stopping cleanly at `10%` when descending into the quiet
/// zone) and `step` (`1..=10%`) above `10%`. Scrolling up from mute always unmutes immediately.
pub fn compute_next_volume(current_pct: u8, muted: bool, ticks: i32, step: u8) -> (u8, bool) {
    let mut pct = current_pct.min(100);
    if ticks == 0 {
        return (pct, muted || pct == 0);
    }
    let s = step.clamp(1, 10);
    let count = ticks.unsigned_abs().min(50);

    if ticks > 0 {
        for _ in 0..count {
            let inc = if pct < 10 { 1 } else { s };
            pct = pct.saturating_add(inc).min(100);
        }
        (pct, pct == 0)
    } else {
        for _ in 0..count {
            let dec = if pct <= 10 { 1 } else { s };
            let next = pct.saturating_sub(dec);
            pct = if pct > 10 && next < 10 { 10 } else { next };
        }
        (pct, pct == 0 || muted)
    }
}

/// Applies wheel detents directly to the default Core Audio endpoint with no system chime.
pub fn apply_wheel_ticks(ticks: i32, step: u8) -> Option<VolumeOsdState> {
    if ticks == 0 {
        return None;
    }
    let (vol, muted) = volume::read_master_volume_and_mute()?;
    let cur_pct = (vol.clamp(0.0, 1.0) * 100.0).round() as u8;
    let (new_pct, new_muted) = compute_next_volume(cur_pct, muted, ticks, step);
    let (snapped, _) = volume::snap_volume_and_mute(f32::from(new_pct) / 100.0);
    volume::set_master_volume_and_mute(snapped, Some(new_muted));
    Some(VolumeOsdState {
        pct: new_pct,
        muted: new_muted,
    })
}

/// Toggles master mute directly via Core Audio. When unmuting from `0%`, bumps cleanly to `5%`
/// so the user immediately hears sound instead of staying silent at `0%`.
pub fn toggle_master_mute() -> Option<VolumeOsdState> {
    let (vol, muted) = volume::read_master_volume_and_mute()?;
    let cur_pct = (vol.clamp(0.0, 1.0) * 100.0).round() as u8;
    if muted && cur_pct == 0 {
        let new_pct = 5u8;
        volume::set_master_volume_and_mute(0.05, Some(false));
        Some(VolumeOsdState {
            pct: new_pct,
            muted: false,
        })
    } else {
        let new_muted = !muted;
        volume::set_master_mute(new_muted);
        Some(VolumeOsdState {
            pct: cur_pct,
            muted: new_muted,
        })
    }
}

/// Projects primary-tray volume icon rects onto active secondary tray mirror surfaces.
pub fn project_volume_rects_to_mirrors(
    volume_rects: &[RECT],
    mirror_mappings: &[(RECT, RECT)],
) -> Vec<RECT> {
    let mut out = Vec::new();
    for &(src, dst) in mirror_mappings {
        let src_w = (src.right - src.left).max(1);
        let src_h = (src.bottom - src.top).max(1);
        let dst_w = (dst.right - dst.left).max(1);
        let dst_h = (dst.bottom - dst.top).max(1);
        let off_x = (dst_w - src_w).max(0);
        let off_y = (dst_h - src_h).max(0) / 2;
        let dx = dst.left + off_x - src.left;
        let dy = dst.top + off_y - src.top;
        for &v in volume_rects {
            let left = (v.left + dx).max(dst.left);
            let top = (v.top + dy).max(dst.top);
            let right = (v.right + dx).min(dst.right);
            let bottom = (v.bottom + dy).min(dst.bottom);
            if right > left && bottom > top {
                out.push(RECT {
                    left,
                    top,
                    right,
                    bottom,
                });
            }
        }
    }
    out
}

/// Computes guaranteed-empty strips of each taskbar by subtracting all occupied controls
/// (Start, Search, Task View, app buttons, system tray, secondary clock, and tray mirrors).
pub fn compute_empty_taskbar_rects(taskbar_rects: &[RECT], blocked_rects: &[RECT]) -> Vec<RECT> {
    const PAD: i32 = 2;
    const MIN_STRIP: i32 = 12;
    let mut out = Vec::new();

    for &bar in taskbar_rects {
        let bw = bar.right - bar.left;
        let bh = bar.bottom - bar.top;
        if bw <= 0 || bh <= 0 {
            continue;
        }
        let horizontal = bw >= bh;
        let mut intervals: Vec<(i32, i32)> = Vec::new();

        for &b in blocked_rects {
            if b.right <= bar.left || b.left >= bar.right || b.bottom <= bar.top || b.top >= bar.bottom
            {
                continue;
            }
            if horizontal {
                let s = (b.left - PAD).max(bar.left);
                let e = (b.right + PAD).min(bar.right);
                if e > s {
                    intervals.push((s, e));
                }
            } else {
                let s = (b.top - PAD).max(bar.top);
                let e = (b.bottom + PAD).min(bar.bottom);
                if e > s {
                    intervals.push((s, e));
                }
            }
        }

        intervals.sort_unstable_by_key(|&(s, _)| s);
        let mut merged: Vec<(i32, i32)> = Vec::with_capacity(intervals.len());
        for (s, e) in intervals {
            if let Some(last) = merged.last_mut()
                && s <= last.1
            {
                last.1 = last.1.max(e);
            } else {
                merged.push((s, e));
            }
        }

        let (mut cur, limit) = if horizontal {
            (bar.left, bar.right)
        } else {
            (bar.top, bar.bottom)
        };

        for (s, e) in merged {
            if s - cur >= MIN_STRIP {
                out.push(if horizontal {
                    RECT {
                        left: cur,
                        top: bar.top,
                        right: s,
                        bottom: bar.bottom,
                    }
                } else {
                    RECT {
                        left: bar.left,
                        top: cur,
                        right: bar.right,
                        bottom: s,
                    }
                });
            }
            cur = cur.max(e);
        }
        if limit - cur >= MIN_STRIP {
            out.push(if horizontal {
                RECT {
                    left: cur,
                    top: bar.top,
                    right: limit,
                    bottom: bar.bottom,
                }
            } else {
                RECT {
                    left: bar.left,
                    top: cur,
                    right: bar.right,
                    bottom: limit,
                }
            });
        }
    }
    out
}

/// Click-through, focus-free glass volume capsule displayed above the taskbar of the active monitor.
pub struct VolumeOsd {
    hwnd: HWND,
    renderer: Option<FlyoutRenderer>,
    visible: bool,
}

impl VolumeOsd {
    pub fn new() -> Self {
        Self {
            hwnd: HWND::default(),
            renderer: None,
            visible: false,
        }
    }

    pub fn show(&mut self, state: VolumeOsdState, cursor_x: i32, cursor_y: i32, cfg: &Config) {
        if self.hwnd.is_invalid() {
            let hwnd = unsafe {
                let hinst = GetModuleHandleW(None).unwrap_or_default();
                CreateWindowExW(
                    WS_EX_LAYERED
                        | WS_EX_TOPMOST
                        | WS_EX_TOOLWINDOW
                        | WS_EX_NOACTIVATE
                        | WS_EX_TRANSPARENT,
                    windows::core::w!("STATIC"),
                    windows::core::w!(""),
                    WS_POPUP,
                    0,
                    0,
                    1,
                    1,
                    None,
                    None,
                    Some(hinst.into()),
                    None,
                )
                .unwrap_or_default()
            };
            if hwnd.is_invalid() {
                return;
            }
            win32_api::set_excluded_from_peek(hwnd, true);
            self.hwnd = hwnd;
        }

        if self.renderer.is_none() {
            let Ok(r) = FlyoutRenderer::new() else {
                return;
            };
            self.renderer = Some(r);
        }

        let Some(r) = self.renderer.as_mut() else {
            return;
        };

        let w = 232i32;
        let h = 46i32;
        let work = monitor_work_area(cursor_x, cursor_y);
        let x = work.left + (work.right - work.left - w) / 2;
        let y = work.bottom - h - 22;
        let bg_buf = vec![0u8; (w * h * 4) as usize];

        let is_dark = cfg.ui_theme != UiTheme::Light;
        let ru = cfg.ui_lang == "ru";
        r.set_backdrop_luma(if is_dark { 24.0 } else { 220.0 });
        let pal = r.palette(cfg);

        if r.begin_frame(w, h, &bg_buf) {
            let pill_bg = if is_dark {
                RgbaF::new(0.08, 0.10, 0.14, 0.92)
            } else {
                RgbaF::new(0.97, 0.98, 1.0, 0.95)
            };
            let border = if state.muted {
                RgbaF::new(pal.danger.r, pal.danger.g, pal.danger.b, 0.72)
            } else {
                RgbaF::new(pal.accent.r, pal.accent.g, pal.accent.b, 0.62)
            };

            r.fill_rounded_rect(1.0, 1.0, (w - 2) as f32, (h - 2) as f32, 14.0, pill_bg);
            r.stroke_rounded_rect(
                1.0,
                1.0,
                (w - 2) as f32,
                (h - 2) as f32,
                14.0,
                1.3,
                border,
            );

            let vol_f = f32::from(state.pct) / 100.0;
            let cy = (h as f32) * 0.5;
            volume::draw_speaker_glyph(r, 24.0, cy, state.muted, vol_f, pal.text, pal.danger);

            let bar_x = 46.0f32;
            let bar_w = 122.0f32;
            let bar_h = 6.0f32;
            let bar_y = cy - bar_h * 0.5;
            r.fill_rounded_rect(bar_x, bar_y, bar_w, bar_h, 3.0, pal.track_bg);

            let fill_w = (bar_w * vol_f).clamp(0.0, bar_w);
            if fill_w > 1.0 {
                let fill_col = if state.muted {
                    RgbaF::new(pal.muted.r, pal.muted.g, pal.muted.b, 0.55)
                } else {
                    pal.accent
                };
                r.fill_rounded_rect(bar_x, bar_y, fill_w, bar_h, 3.0, fill_col);
            }

            let label = if state.muted {
                if ru {
                    "Выкл".to_string()
                } else {
                    "Muted".to_string()
                }
            } else {
                format!("{}%", state.pct)
            };
            let text_col = if state.muted { pal.danger } else { pal.text };
            r.draw_text(
                &label,
                bar_x + bar_w + 8.0,
                0.0,
                48.0,
                h as f32,
                FontKind::BodyBold,
                TextAlign::Right,
                text_col,
            );

            r.end_and_present(self.hwnd, x, y, 255);
        }

        unsafe {
            let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
        }
        self.visible = true;
    }

    pub fn show_brightness(&mut self, pct: u8, cursor_x: i32, cursor_y: i32, cfg: &Config) {
        if self.hwnd.is_invalid() {
            let hwnd = unsafe {
                let hinst = GetModuleHandleW(None).unwrap_or_default();
                CreateWindowExW(
                    WS_EX_LAYERED
                        | WS_EX_TOPMOST
                        | WS_EX_TOOLWINDOW
                        | WS_EX_NOACTIVATE
                        | WS_EX_TRANSPARENT,
                    windows::core::w!("STATIC"),
                    windows::core::w!(""),
                    WS_POPUP,
                    0,
                    0,
                    1,
                    1,
                    None,
                    None,
                    Some(hinst.into()),
                    None,
                )
                .unwrap_or_default()
            };
            if hwnd.is_invalid() {
                return;
            }
            win32_api::set_excluded_from_peek(hwnd, true);
            self.hwnd = hwnd;
        }

        if self.renderer.is_none() {
            let Ok(r) = FlyoutRenderer::new() else {
                return;
            };
            self.renderer = Some(r);
        }
        let Some(r) = self.renderer.as_mut() else {
            return;
        };

        let w = 232i32;
        let h = 46i32;
        let work = monitor_work_area(cursor_x, cursor_y);
        let x = work.left + (work.right - work.left - w) / 2;
        let y = work.bottom - h - 22;
        let bg_buf = vec![0u8; (w * h * 4) as usize];

        let is_dark = cfg.ui_theme != UiTheme::Light;
        r.set_backdrop_luma(if is_dark { 24.0 } else { 220.0 });
        let pal = r.palette(cfg);
        let sun_col = RgbaF::new(1.0, 0.78, 0.32, 1.0);

        if r.begin_frame(w, h, &bg_buf) {
            let pill_bg = if is_dark {
                RgbaF::new(0.08, 0.10, 0.14, 0.92)
            } else {
                RgbaF::new(0.97, 0.98, 1.0, 0.95)
            };
            r.fill_rounded_rect(1.0, 1.0, (w - 2) as f32, (h - 2) as f32, 14.0, pill_bg);
            r.stroke_rounded_rect(
                1.0,
                1.0,
                (w - 2) as f32,
                (h - 2) as f32,
                14.0,
                1.3,
                RgbaF::new(sun_col.r, sun_col.g, sun_col.b, 0.68),
            );

            let cy = (h as f32) * 0.5;
            crate::flyouts::displays::draw_sun_glyph(r, 24.0, cy, 7.2, sun_col);

            let bar_x = 46.0f32;
            let bar_w = 122.0f32;
            let bar_h = 6.0f32;
            let bar_y = cy - bar_h * 0.5;
            r.fill_rounded_rect(bar_x, bar_y, bar_w, bar_h, 3.0, pal.track_bg);

            let fill_w = (bar_w * (f32::from(pct.min(100)) / 100.0)).clamp(0.0, bar_w);
            if fill_w > 1.0 {
                r.fill_rounded_rect(bar_x, bar_y, fill_w, bar_h, 3.0, sun_col);
            }

            r.draw_text(
                &format!("{}%", pct.min(100)),
                bar_x + bar_w + 8.0,
                0.0,
                48.0,
                h as f32,
                FontKind::BodyBold,
                TextAlign::Right,
                pal.text,
            );

            r.end_and_present(self.hwnd, x, y, 255);
        }

        unsafe {
            let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
        }
        self.visible = true;
    }

    pub fn hide(&mut self) {
        if !self.hwnd.is_invalid() {
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
        }
        if let Some(r) = self.renderer.as_mut() {
            r.release_idle_surface();
        }
        self.visible = false;
    }

    pub fn destroy(&mut self) {
        self.hide();
        self.renderer = None;
        if !self.hwnd.is_invalid() {
            unsafe {
                let _ = DestroyWindow(self.hwnd);
            }
            self.hwnd = HWND::default();
        }
    }
}

fn monitor_work_area(x: i32, y: i32) -> RECT {
    if let Some(docked) = crate::smart_autohide::docked_work_area_for_point(x, y) {
        return docked;
    }
    unsafe {
        let hm = MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(hm, &mut mi).as_bool() {
            return mi.rcWork;
        }
    }
    RECT {
        left: 0,
        top: 0,
        right: 1920,
        bottom: 1040,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accumulator_handles_fractional_deltas_and_direction_flip() {
        let t0 = Instant::now();
        let mut acc = WheelAccumulator::new();
        assert_eq!(acc.push_at(40, t0), 0);
        assert_eq!(acc.push_at(40, t0 + Duration::from_millis(50)), 0);
        assert_eq!(acc.push_at(40, t0 + Duration::from_millis(100)), 1);
        assert_eq!(acc.push_at(60, t0 + Duration::from_millis(150)), 0);
        // Flipping direction clears previous partial remainder so reverse scroll feels instant.
        assert_eq!(acc.push_at(-120, t0 + Duration::from_millis(200)), -1);
    }

    #[test]
    fn accumulator_resets_stale_remainder_after_timeout() {
        let t0 = Instant::now();
        let mut acc = WheelAccumulator::new();
        assert_eq!(acc.push_at(90, t0), 0);
        // After 2 seconds idle, stale 90 must be discarded so 60 does not jump to 150 (1 tick).
        assert_eq!(acc.push_at(60, t0 + Duration::from_secs(2)), 0);
        assert_eq!(acc.push_at(60, t0 + Duration::from_millis(2100)), 1);
    }

    #[test]
    fn compute_next_volume_uses_1pct_precision_at_and_below_10pct() {
        // Ascending through quiet zone: 1% per tick up to 10%, then normal step.
        assert_eq!(compute_next_volume(0, true, 1, 4), (1, false));
        assert_eq!(compute_next_volume(9, false, 1, 4), (10, false));
        assert_eq!(compute_next_volume(10, false, 1, 4), (14, false));
        // Descending from 12% with step 5 lands cleanly on 10% first, then 1% steps.
        assert_eq!(compute_next_volume(12, false, -1, 5), (10, false));
        assert_eq!(compute_next_volume(10, false, -1, 5), (9, false));
        assert_eq!(compute_next_volume(1, false, -1, 5), (0, true));
    }

    #[test]
    fn compute_next_volume_clamps_bounds_and_unmutes_on_scroll_up() {
        assert_eq!(compute_next_volume(98, false, 3, 2), (100, false));
        assert_eq!(compute_next_volume(30, true, 1, 2), (32, false));
        assert_eq!(compute_next_volume(30, true, -1, 2), (28, true));
        assert_eq!(compute_next_volume(0, true, -2, 2), (0, true));
    }

    #[test]
    fn project_volume_rects_to_mirrors_maps_second_monitor() {
        let src_tray = RECT {
            left: 1700,
            top: 1040,
            right: 1920,
            bottom: 1080,
        };
        let dst_mirror = RECT {
            left: -220,
            top: 1040,
            right: 0,
            bottom: 1080,
        };
        let vol = RECT {
            left: 1780,
            top: 1042,
            right: 1804,
            bottom: 1078,
        };
        let projected = project_volume_rects_to_mirrors(&[vol], &[(src_tray, dst_mirror)]);
        assert_eq!(projected.len(), 1);
        assert_eq!(
            projected[0],
            RECT {
                left: -140,
                top: 1042,
                right: -116,
                bottom: 1078
            }
        );
    }

    #[test]
    fn empty_taskbar_rects_excludes_buttons_tray_start_and_mirror() {
        let bar = RECT {
            left: 0,
            top: 1040,
            right: 1920,
            bottom: 1080,
        };
        let blocked = [
            RECT { left: 0, top: 1040, right: 48, bottom: 1080 },      // Start
            RECT { left: 760, top: 1040, right: 1160, bottom: 1080 },  // Centered buttons
            RECT { left: 1680, top: 1040, right: 1920, bottom: 1080 }, // TrayNotifyWnd (incl. Twinkle Tray)
        ];
        let empty = compute_empty_taskbar_rects(&[bar], &blocked);
        assert_eq!(empty.len(), 2);
        assert_eq!(empty[0], RECT { left: 50, top: 1040, right: 758, bottom: 1080 });
        assert_eq!(empty[1], RECT { left: 1162, top: 1040, right: 1678, bottom: 1080 });
    }
}
