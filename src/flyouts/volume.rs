use crate::config::Config;
use crate::flyout_canvas::{FlyoutRenderer, FontKind, RgbaF, TextAlign, ThemePalette};
use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::{
    AudioSessionStateActive, DEVICE_STATE_ACTIVE, IAudioSessionControl2, IAudioSessionManager2,
    IMMDevice, IMMDeviceEnumerator, ISimpleAudioVolume, MMDeviceEnumerator, eConsole,
    eMultimedia, eRender,
};
use windows::Win32::System::Com::StructuredStorage::PropVariantToStringAlloc;
use windows::Win32::System::Com::{
    CLSCTX_ALL, CoCreateInstance, CoTaskMemFree, STGM_READ,
};
use windows::Win32::System::ProcessStatus::GetModuleBaseNameW;
use windows::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
use windows::core::{GUID, HRESULT, Interface, PCWSTR, PWSTR};

const FLYOUT_W: i32 = 344;

#[derive(Debug, Clone)]
pub struct AudioDevice {
    pub id: String,
    pub name: String,
    pub is_default: bool,
}

#[derive(Debug, Clone)]
pub struct AppSession {
    pub pid: u32,
    pub name: String,
    pub volume: f32,
    pub muted: bool,
}

#[derive(Debug, Clone)]
pub struct VolumeState {
    pub master_vol: f32,
    pub master_muted: bool,
    pub devices: Vec<AudioDevice>,
    pub devices_expanded: bool,
    pub sessions: Vec<AppSession>,
    pub drag_target: Option<DragTarget>,
    pub hover_y: i32,
    pub hover_x: i32,
    pending_chime_at: Option<(Instant, i32)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DragTarget {
    Master,
    Session(usize),
}

impl VolumeState {
    pub fn refresh_new() -> Self {
        let mut st = Self {
            master_vol: 0.5,
            master_muted: false,
            devices: Vec::new(),
            devices_expanded: false,
            sessions: Vec::new(),
            drag_target: None,
            hover_x: -1,
            hover_y: -1,
            pending_chime_at: None,
        };
        st.refresh();
        st
    }

    pub fn refresh(&mut self) {
        let (vol, muted, devices, sessions) = query_audio_state();
        self.master_vol = vol;
        self.master_muted = muted;
        self.devices = devices;
        self.sessions = sessions;
    }

    pub fn desired_size(&self) -> (i32, i32) {
        let mut h = 116; // Header + master slider card
        if self.devices_expanded {
            h += (self.devices.len().min(5) as i32) * 34 + 10;
        }
        if !self.sessions.is_empty() {
            h += 28 + (self.sessions.len().min(4) as i32) * 46;
        }
        h += 44; // Footer button
        (FLYOUT_W, h.clamp(160, 480))
    }

    pub fn render(&self, r: &mut FlyoutRenderer, cfg: &Config, w: i32, h: i32) {
        let pal = r.palette(cfg);
        let ru = cfg.ui_lang == "ru";
        let wf = w as f32;

        // Header: active device pill (click to expand output switcher)
        let active_name = self
            .devices
            .iter()
            .find(|d| d.is_default)
            .map(|d| d.name.as_str())
            .unwrap_or(if ru { "Аудиоустройство" } else { "Audio output" });

        let hdr_hover = self.hit_rect(14.0, 12.0, wf - 28.0, 34.0);
        r.fill_rounded_rect(
            14.0,
            12.0,
            wf - 28.0,
            34.0,
            10.0,
            if hdr_hover { pal.card_hover } else { pal.card_bg },
        );
        if hdr_hover {
            r.stroke_rounded_rect(14.0, 12.0, wf - 28.0, 34.0, 10.0, 1.0, pal.border);
        }
        r.draw_text(
            active_name,
            26.0,
            12.0,
            wf - 74.0,
            34.0,
            FontKind::BodyBold,
            TextAlign::Left,
            pal.text,
        );
        let chev = if self.devices_expanded { "▲" } else { "▼" };
        r.draw_text(chev, wf - 44.0, 12.0, 24.0, 34.0, FontKind::Xs, TextAlign::Center, pal.muted);

        let mut y = 56.0f32;

        // Optional output devices dropdown
        if self.devices_expanded {
            for (idx, dev) in self.devices.iter().take(5).enumerate() {
                let ry = y + (idx as f32) * 34.0;
                let hov = self.hit_rect(18.0, ry, wf - 36.0, 30.0);
                let bg = if dev.is_default {
                    pal.accent_soft
                } else if hov {
                    pal.card_hover
                } else {
                    pal.card_bg
                };
                r.fill_rounded_rect(18.0, ry, wf - 36.0, 30.0, 8.0, bg);
                if hov {
                    let brd = RgbaF::new(pal.accent.r, pal.accent.g, pal.accent.b, 0.72);
                    r.stroke_rounded_rect(18.0, ry, wf - 36.0, 30.0, 8.0, 1.15, brd);
                } else if dev.is_default {
                    let brd = RgbaF::new(pal.accent.r, pal.accent.g, pal.accent.b, 0.45);
                    r.stroke_rounded_rect(18.0, ry, wf - 36.0, 30.0, 8.0, 1.0, brd);
                }
                if dev.is_default {
                    r.fill_circle(30.0, ry + 15.0, 3.5, pal.accent);
                } else if hov {
                    r.fill_circle(30.0, ry + 15.0, 2.5, pal.muted);
                }
                r.draw_text(
                    &dev.name,
                    40.0,
                    ry,
                    wf - 66.0,
                    30.0,
                    if dev.is_default || hov { FontKind::BodyBold } else { FontKind::Sm },
                    TextAlign::Left,
                    pal.text,
                );
            }
            y += (self.devices.len().min(5) as f32) * 34.0 + 10.0;
        }

        // Master volume row: mute icon + smooth slider + percentage
        let mute_hov = self.hit_rect(14.0, y + 4.0, 36.0, 36.0);
        r.fill_rounded_rect(
            14.0,
            y + 4.0,
            36.0,
            36.0,
            10.0,
            if self.master_muted {
                pal.accent_soft
            } else if mute_hov {
                pal.card_hover
            } else {
                pal.card_bg
            },
        );
        if mute_hov {
            r.stroke_rounded_rect(
                14.0,
                y + 4.0,
                36.0,
                36.0,
                10.0,
                1.1,
                RgbaF::new(pal.accent.r, pal.accent.g, pal.accent.b, 0.65),
            );
        }
        draw_speaker_glyph(r, 32.0, y + 22.0, self.master_muted, self.master_vol, pal.text, pal.danger);

        let track_x = 60.0;
        let track_w = wf - 118.0;
        let track_y = y + 22.0;
        draw_slider(
            r,
            track_x,
            track_y,
            track_w,
            if self.master_muted { 0.0 } else { self.master_vol },
            pal,
            self.drag_target == Some(DragTarget::Master),
        );

        let pct = format!("{}", (self.master_vol * 100.0).round() as i32);
        r.draw_text(&pct, wf - 54.0, y + 4.0, 40.0, 36.0, FontKind::Num, TextAlign::Right, pal.text);
        y += 52.0;

        // Per-app volume mixer
        if !self.sessions.is_empty() {
            r.draw_line(18.0, y, wf - 18.0, y, 1.0, pal.divider);
            y += 6.0;
            r.draw_text(
                if ru { "Микшер приложений" } else { "App mixer" },
                18.0,
                y,
                wf - 36.0,
                20.0,
                FontKind::Xs,
                TextAlign::Left,
                pal.muted,
            );
            y += 22.0;

            for (i, sess) in self.sessions.iter().take(4).enumerate() {
                let sy = y + (i as f32) * 46.0;
                r.draw_text(&sess.name, 18.0, sy, wf - 74.0, 18.0, FontKind::Sm, TextAlign::Left, pal.text);
                let spct = format!("{}%", (sess.volume * 100.0).round() as i32);
                r.draw_text(&spct, wf - 54.0, sy, 36.0, 18.0, FontKind::Xs, TextAlign::Right, pal.muted);

                let smute_hov = self.hit_rect(16.0, sy + 18.0, 24.0, 24.0);
                if smute_hov || sess.muted {
                    r.fill_rounded_rect(
                        16.0,
                        sy + 18.0,
                        24.0,
                        24.0,
                        6.0,
                        if sess.muted { pal.accent_soft } else { pal.card_hover },
                    );
                    if smute_hov {
                        r.stroke_rounded_rect(
                            16.0,
                            sy + 18.0,
                            24.0,
                            24.0,
                            6.0,
                            1.0,
                            RgbaF::new(pal.accent.r, pal.accent.g, pal.accent.b, 0.65),
                        );
                    }
                }
                draw_speaker_glyph(
                    r,
                    28.0,
                    sy + 30.0,
                    sess.muted,
                    sess.volume,
                    pal.muted,
                    pal.danger,
                );
                draw_slider(
                    r,
                    48.0,
                    sy + 30.0,
                    wf - 68.0,
                    if sess.muted { 0.0 } else { sess.volume },
                    pal,
                    self.drag_target == Some(DragTarget::Session(i)),
                );
            }
        }

        // Footer: optional Volume Mixer button + Windows sound settings
        let fy = (h - 38) as f32;
        r.draw_line(18.0, fy - 4.0, wf - 18.0, fy - 4.0, 1.0, pal.divider);
        if cfg.flyout_mixer {
            let btn_w = (wf - 36.0) * 0.5;
            let mix_x = 14.0;
            let set_x = mix_x + btn_w + 8.0;
            let mix_hov = self.hit_rect(mix_x, fy, btn_w, 28.0);
            if mix_hov {
                r.fill_rounded_rect(mix_x, fy, btn_w, 28.0, 8.0, pal.card_hover);
                r.stroke_rounded_rect(mix_x, fy, btn_w, 28.0, 8.0, 1.0, pal.border);
            }
            r.draw_text(
                if ru { "Микшер громкости" } else { "Volume mixer" },
                mix_x + 8.0,
                fy,
                btn_w - 16.0,
                28.0,
                FontKind::Sm,
                TextAlign::Left,
                if mix_hov { pal.text } else { pal.muted },
            );

            let set_hov = self.hit_rect(set_x, fy, btn_w, 28.0);
            if set_hov {
                r.fill_rounded_rect(set_x, fy, btn_w, 28.0, 8.0, pal.card_hover);
                r.stroke_rounded_rect(set_x, fy, btn_w, 28.0, 8.0, 1.0, pal.border);
            }
            r.draw_text(
                if ru { "Параметры звука" } else { "Sound settings" },
                set_x + 8.0,
                fy,
                btn_w - 16.0,
                28.0,
                FontKind::Sm,
                TextAlign::Right,
                if set_hov { pal.text } else { pal.muted },
            );
        } else {
            let foot_hov = self.hit_rect(14.0, fy, wf - 28.0, 28.0);
            if foot_hov {
                r.fill_rounded_rect(14.0, fy, wf - 28.0, 28.0, 8.0, pal.card_hover);
                r.stroke_rounded_rect(14.0, fy, wf - 28.0, 28.0, 8.0, 1.0, pal.border);
            }
            r.draw_text(
                if ru { "Параметры звука" } else { "Sound settings" },
                22.0,
                fy,
                wf - 44.0,
                28.0,
                FontKind::Sm,
                TextAlign::Left,
                if foot_hov { pal.text } else { pal.muted },
            );
        }
    }

    pub fn on_mouse_down(&mut self, x: i32, y: i32, w: i32, h: i32, mixer_enabled: bool) -> VolumeAction {
        let wf = w as f32;
        let xf = x as f32;
        let yf = y as f32;

        // Device header toggle
        if (12.0..=46.0).contains(&yf) && xf >= 14.0 && xf <= wf - 14.0 {
            self.devices_expanded = !self.devices_expanded;
            return VolumeAction::ResizeRedraw;
        }

        let mut cy = 56.0f32;
        if self.devices_expanded {
            for (idx, dev) in self.devices.iter().take(5).enumerate() {
                let ry = cy + (idx as f32) * 34.0;
                if yf >= ry && yf <= ry + 30.0 && xf >= 18.0 && xf <= wf - 18.0 {
                    let id = dev.id.clone();
                    let _ = set_default_audio_device(&id);
                    invalidate_audio_cache();
                    self.devices_expanded = false;
                    self.refresh();
                    return VolumeAction::ResizeRedraw;
                }
            }
            cy += (self.devices.len().min(5) as f32) * 34.0 + 10.0;
        }

        // Master mute button
        if yf >= cy + 2.0 && yf <= cy + 42.0 && (14.0..=52.0).contains(&xf) {
            // Keep 0% muted (matches Windows: unmuting at scalar 0.0 would leak min_db audio).
            if !(self.master_muted && (self.master_vol * 100.0).round() == 0.0) {
                self.master_muted = !self.master_muted;
                set_master_mute(self.master_muted);
            }
            return VolumeAction::Redraw;
        }
        // Master slider
        let track_x = 60.0;
        let track_w = wf - 118.0;
        if yf >= cy && yf <= cy + 44.0 && xf >= track_x - 8.0 && xf <= track_x + track_w + 8.0 {
            self.pending_chime_at = None;
            self.apply_master_slider((xf - track_x) / track_w);
            self.drag_target = Some(DragTarget::Master);
            return VolumeAction::Redraw;
        }
        cy += 52.0;

        // App sessions
        if !self.sessions.is_empty() {
            cy += 28.0;
            for i in 0..self.sessions.len().min(4) {
                let sy = cy + (i as f32) * 46.0;
                if yf >= sy + 16.0 && yf <= sy + 44.0 {
                    if (14.0..=42.0).contains(&xf) {
                        if !(self.sessions[i].muted && (self.sessions[i].volume * 100.0).round() == 0.0) {
                            self.sessions[i].muted = !self.sessions[i].muted;
                            let pid = self.sessions[i].pid;
                            let muted = self.sessions[i].muted;
                            set_session_mute(pid, muted);
                        }
                        return VolumeAction::Redraw;
                    }
                    let sx = 48.0;
                    let sw = wf - 68.0;
                    if xf >= sx - 6.0 && xf <= sx + sw + 6.0 {
                        self.apply_session_slider(i, (xf - sx) / sw);
                        self.drag_target = Some(DragTarget::Session(i));
                        return VolumeAction::Redraw;
                    }
                }
            }
        }

        // Footer buttons
        let fy = (h - 38) as f32;
        if yf >= fy && yf <= fy + 30.0 {
            if mixer_enabled {
                let btn_w = (wf - 36.0) * 0.5;
                if xf >= 14.0 && xf <= 14.0 + btn_w {
                    return VolumeAction::OpenMixer;
                }
                if xf >= 22.0 + btn_w && xf <= wf - 14.0 {
                    open_shell_uri("ms-settings:sound");
                    return VolumeAction::Close;
                }
            } else if xf >= 14.0 && xf <= wf - 14.0 {
                open_shell_uri("ms-settings:sound");
                return VolumeAction::Close;
            }
        }
        VolumeAction::None
    }

    pub fn on_mouse_move(&mut self, x: i32, y: i32, w: i32) -> bool {
        self.hover_x = x;
        self.hover_y = y;
        let wf = w as f32;
        let xf = x as f32;
        match self.drag_target {
            Some(DragTarget::Master) => {
                let track_x = 60.0;
                let track_w = wf - 118.0;
                self.apply_master_slider((xf - track_x) / track_w);
                true
            }
            Some(DragTarget::Session(i)) if i < self.sessions.len() => {
                let sx = 48.0;
                let sw = wf - 68.0;
                self.apply_session_slider(i, (xf - sx) / sw);
                true
            }
            _ => true,
        }
    }

    pub fn on_mouse_up(&mut self) {
        let was_master = matches!(self.drag_target, Some(DragTarget::Master));
        self.drag_target = None;
        self.pending_chime_at = None;
        if was_master && !self.master_muted {
            play_volume_feedback((self.master_vol * 100.0).round() as i32, true);
        }
    }

    pub fn on_wheel(&mut self, delta: i32) {
        let step = if delta > 0 { 0.02 } else { -0.02 };
        let prev_pct = (self.master_vol * 100.0).round() as i32;
        self.apply_master_slider(self.master_vol + step);
        let new_pct = (self.master_vol * 100.0).round() as i32;
        if self.master_muted || new_pct <= 0 {
            self.pending_chime_at = None;
        } else if new_pct != prev_pct {
            self.pending_chime_at = Some((Instant::now() + Duration::from_millis(240), new_pct));
        }
    }

    /// Plays the debounced wheel feedback chime once scrolling stops, preventing rapid "sawtooth" audio bursts.
    pub fn poll_pending_chime(&mut self) -> bool {
        if let Some((deadline, pct)) = self.pending_chime_at
            && Instant::now() >= deadline
        {
            self.pending_chime_at = None;
            if !self.master_muted && pct > 0 {
                play_volume_feedback(pct, true);
            }
            return true;
        }
        false
    }

    fn apply_master_slider(&mut self, raw: f32) {
        let (v, muted) = snap_volume_and_mute(raw);
        let mute_changed = self.master_muted != muted;
        let vol_changed = (self.master_vol - v).abs() > 1e-4;
        self.master_vol = v;
        self.master_muted = muted;
        if vol_changed || mute_changed || muted {
            set_master_volume_and_mute(v, (muted || mute_changed).then_some(muted));
        }
    }

    fn apply_session_slider(&mut self, idx: usize, raw: f32) {
        let (v, muted) = snap_volume_and_mute(raw);
        let sess = &mut self.sessions[idx];
        let mute_changed = sess.muted != muted;
        let vol_changed = (sess.volume - v).abs() > 1e-4;
        sess.volume = v;
        sess.muted = muted;
        let pid = sess.pid;
        if vol_changed || mute_changed || muted {
            set_session_volume_and_mute(pid, v, (muted || mute_changed).then_some(muted));
        }
    }

    fn hit_rect(&self, x: f32, y: f32, w: f32, h: f32) -> bool {
        let hx = self.hover_x as f32;
        let hy = self.hover_y as f32;
        hx >= x && hx <= x + w && hy >= y && hy <= y + h
    }
}

#[cfg(not(test))]
#[link(name = "winmm")]
unsafe extern "system" {
    fn PlaySoundW(psz_sound: *const u16, hmod: isize, fdw_sound: u32) -> i32;
}

/// Plays Windows' native volume feedback chime (`SystemDefault` / `Windows Background.wav`),
/// immediately interrupting any previous chime so rapid slider adjustments respond like SndVolSSO.
pub(crate) fn play_volume_feedback(vol_pct: i32, force: bool) {
    if vol_pct <= 0 {
        return;
    }
    static LAST_PCT: AtomicI32 = AtomicI32::new(-1);
    static LAST_MS: AtomicU64 = AtomicU64::new(0);
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let prev_pct = LAST_PCT.load(Ordering::Relaxed);
    let prev_ms = LAST_MS.load(Ordering::Relaxed);
    if !force && (vol_pct == prev_pct || now_ms.saturating_sub(prev_ms) < 85) {
        return;
    }
    if force && vol_pct == prev_pct && now_ms.saturating_sub(prev_ms) < 120 {
        return;
    }
    LAST_PCT.store(vol_pct, Ordering::Relaxed);
    LAST_MS.store(now_ms, Ordering::Relaxed);
    #[cfg(not(test))]
    {
        const SND_ASYNC: u32 = 0x0001;
        const SND_NODEFAULT: u32 = 0x0002;
        const SND_ALIAS: u32 = 0x0001_0000;
        const ALIAS: &[u16] = &[
            b'S' as u16, b'y' as u16, b's' as u16, b't' as u16, b'e' as u16, b'm' as u16,
            b'D' as u16, b'e' as u16, b'f' as u16, b'a' as u16, b'u' as u16, b'l' as u16,
            b't' as u16, 0,
        ];
        // SAFETY: NUL-terminated UTF-16 system alias with SND_ASYNC | SND_NODEFAULT (no SND_NOSTOP -> restarts immediately).
        unsafe {
            let _ = PlaySoundW(ALIAS.as_ptr(), 0, SND_ALIAS | SND_ASYNC | SND_NODEFAULT);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VolumeAction {
    None,
    Redraw,
    ResizeRedraw,
    OpenMixer,
    Close,
}

pub(crate) fn draw_slider(
    r: &FlyoutRenderer,
    x: f32,
    cy: f32,
    w: f32,
    val: f32,
    pal: ThemePalette,
    dragging: bool,
) {
    let clamped = val.clamp(0.0, 1.0);
    r.fill_rounded_rect(x, cy - 2.5, w, 5.0, 2.5, pal.track_bg);
    let fill_w = (w * clamped).max(0.0);
    if fill_w > 1.0 {
        r.fill_rounded_rect(x, cy - 2.5, fill_w, 5.0, 2.5, pal.accent);
    }
    let kx = x + fill_w;
    let kr = if dragging { 8.5 } else { 7.0 };
    r.fill_circle(kx, cy, kr + 1.5, RgbaF::new(1.0, 1.0, 1.0, 0.94));
    r.fill_circle(kx, cy, kr - 2.0, pal.accent);
}

pub(crate) fn draw_speaker_glyph(
    r: &FlyoutRenderer,
    cx: f32,
    cy: f32,
    muted: bool,
    vol: f32,
    color: RgbaF,
    danger: RgbaF,
) {
    let c = if muted { danger } else { color };
    r.fill_rounded_rect(cx - 7.0, cy - 3.5, 4.5, 7.0, 1.0, c);
    r.draw_line(cx - 3.0, cy - 3.0, cx + 1.5, cy - 6.5, 1.8, c);
    r.draw_line(cx - 3.0, cy + 3.0, cx + 1.5, cy + 6.5, 1.8, c);
    r.draw_line(cx + 1.5, cy - 6.5, cx + 1.5, cy + 6.5, 1.8, c);
    if muted {
        r.draw_line(cx + 4.0, cy - 3.5, cx + 9.0, cy + 3.5, 1.8, danger);
        r.draw_line(cx + 9.0, cy - 3.5, cx + 4.0, cy + 3.5, 1.8, danger);
    } else if vol > 0.05 {
        r.draw_line(cx + 4.5, cy - 3.0, cx + 4.5, cy + 3.0, 1.6, c);
        if vol > 0.5 {
            r.draw_line(cx + 7.5, cy - 5.2, cx + 7.5, cy + 5.2, 1.6, c);
        }
    }
}

pub fn open_shell_uri(uri: &str) {
    crate::flyouts::search_index::launch_shell_target(uri, true);
}

// Dedicated event-context GUID so Windows/our own callbacks distinguish our slider writes from external volume changes.
const VOLUME_EVENT_CTX: GUID = GUID::from_u128(0x7a4f_9b12_3c8e_4d1a_9f20_6b8e_54c1_d309);

struct CachedAudioHandles {
    endpoint: IAudioEndpointVolume,
    sessions: HashMap<u32, Vec<ISimpleAudioVolume>>,
}

thread_local! {
    static AUDIO_CACHE: RefCell<Option<CachedAudioHandles>> = const { RefCell::new(None) };
}

fn invalidate_audio_cache() {
    AUDIO_CACHE.with(|c| {
        *c.borrow_mut() = None;
    });
}

fn query_audio_state() -> (f32, bool, Vec<AudioDevice>, Vec<AppSession>) {
    // SAFETY: Standard Core Audio COM calls on STA thread.
    unsafe {
        let Ok(enm): windows::core::Result<IMMDeviceEnumerator> =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
        else {
            invalidate_audio_cache();
            return (0.5, false, Vec::new(), Vec::new());
        };
        let default_dev = enm
            .GetDefaultAudioEndpoint(eRender, eConsole)
            .or_else(|_| enm.GetDefaultAudioEndpoint(eRender, eMultimedia))
            .ok();
        let default_id = default_dev.as_ref().and_then(|d| device_id(d)).unwrap_or_default();

        let (master_vol, master_muted, sessions) = if let Some(ref dev) = default_dev {
            let ep_opt = dev.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None).ok();
            let (v, m) = ep_opt
                .as_ref()
                .map(|ep| {
                    let v = ep.GetMasterVolumeLevelScalar().unwrap_or(0.5);
                    let m = ep.GetMute().map(|b| b.as_bool()).unwrap_or(false);
                    (v, m)
                })
                .unwrap_or((0.5, false));
            let (sess, sess_map) = enumerate_sessions_with_handles(dev);
            if let Some(ep) = ep_opt {
                AUDIO_CACHE.with(|c| {
                    *c.borrow_mut() = Some(CachedAudioHandles {
                        endpoint: ep,
                        sessions: sess_map,
                    });
                });
            } else {
                invalidate_audio_cache();
            }
            (v, m, sess)
        } else {
            invalidate_audio_cache();
            (0.5, false, Vec::new())
        };

        let mut devices = Vec::new();
        if let Ok(col) = enm.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)
            && let Ok(cnt) = col.GetCount()
        {
            for i in 0..cnt {
                if let Ok(dev) = col.Item(i)
                    && let Some(id) = device_id(&dev)
                {
                    let name = device_friendly_name(&dev).unwrap_or_else(|| id.clone());
                    let is_default = id == default_id;
                    devices.push(AudioDevice {
                        id,
                        name,
                        is_default,
                    });
                }
            }
        }
        (master_vol, master_muted, devices, sessions)
    }
}

pub(crate) unsafe fn device_id(dev: &IMMDevice) -> Option<String> {
    let pw: PWSTR = unsafe { dev.GetId().ok()? };
    let s = unsafe { pw.to_string().ok() };
    unsafe {
        CoTaskMemFree(Some(pw.0 as *const c_void));
    }
    s
}

pub(crate) unsafe fn device_friendly_name(dev: &IMMDevice) -> Option<String> {
    let store = unsafe { dev.OpenPropertyStore(STGM_READ).ok()? };
    let pv = unsafe { store.GetValue(&PKEY_Device_FriendlyName).ok()? };
    let pw = unsafe { PropVariantToStringAlloc(&pv).ok()? };
    let s = unsafe { pw.to_string().ok() };
    unsafe {
        CoTaskMemFree(Some(pw.0 as *const c_void));
    }
    s
}

unsafe fn enumerate_sessions_with_handles(
    dev: &IMMDevice,
) -> (Vec<AppSession>, HashMap<u32, Vec<ISimpleAudioVolume>>) {
    let mut out = Vec::new();
    let mut handles: HashMap<u32, Vec<ISimpleAudioVolume>> = HashMap::new();
    let Ok(mgr) = (unsafe { dev.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) }) else {
        return (out, handles);
    };
    let Ok(enm) = (unsafe { mgr.GetSessionEnumerator() }) else {
        return (out, handles);
    };
    let Ok(cnt) = (unsafe { enm.GetCount() }) else {
        return (out, handles);
    };
    let mut seen_pids = std::collections::HashSet::new();
    for i in 0..cnt {
        let Ok(ctrl) = (unsafe { enm.GetSession(i) }) else {
            continue;
        };
        let Ok(state) = (unsafe { ctrl.GetState() }) else {
            continue;
        };
        if state != AudioSessionStateActive {
            continue;
        }
        let Ok(ctrl2) = ctrl.cast::<IAudioSessionControl2>() else {
            continue;
        };
        if unsafe { ctrl2.IsSystemSoundsSession() } == windows::Win32::Foundation::S_OK {
            continue;
        }
        let Ok(pid) = (unsafe { ctrl2.GetProcessId() }) else {
            continue;
        };
        if pid == 0 {
            continue;
        }
        let Ok(vol_if) = ctrl.cast::<ISimpleAudioVolume>() else {
            continue;
        };
        handles.entry(pid).or_default().push(vol_if.clone());
        if !seen_pids.insert(pid) {
            continue;
        }
        let volume = unsafe { vol_if.GetMasterVolume().unwrap_or(1.0) };
        let muted = unsafe { vol_if.GetMute().map(|b| b.as_bool()).unwrap_or(false) };
        let name = process_friendly_name(pid).unwrap_or_else(|| format!("App #{pid}"));
        out.push(AppSession {
            pid,
            name,
            volume,
            muted,
        });
    }
    (out, handles)
}

fn process_friendly_name(pid: u32) -> Option<String> {
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 260];
        let len = GetModuleBaseNameW(h, None, &mut buf) as usize;
        let _ = windows::Win32::Foundation::CloseHandle(h);
        if len == 0 {
            return None;
        }
        let raw = String::from_utf16_lossy(&buf[..len]);
        let clean = raw
            .strip_suffix(".exe")
            .or_else(|| raw.strip_suffix(".EXE"))
            .unwrap_or(&raw);
        let mut chars = clean.chars();
        let first = chars.next()?.to_uppercase().to_string();
        Some(format!("{first}{}", chars.as_str()))
    }
}

/// Snaps a raw slider scalar to Windows integer percent (`0..=100`) and derives mute state:
/// `0%` sets scalar `0.0` + `muted = true` (Core Audio `0.0` only attenuates to endpoint `min_db`,
/// not silence), while any `>= 1%` unmutes immediately.
pub(crate) fn snap_volume_and_mute(raw: f32) -> (f32, bool) {
    let pct = (raw.clamp(0.0, 1.0) * 100.0).round() as u8;
    if pct == 0 {
        (0.0, true)
    } else {
        (f32::from(pct) / 100.0, false)
    }
}

fn set_master_volume_and_mute(v: f32, mute: Option<bool>) {
    let clamped = v.clamp(0.0, 1.0);
    let cached_ok = AUDIO_CACHE.with(|c| {
        let borrow = c.borrow();
        let Some(h) = borrow.as_ref() else {
            return false;
        };
        unsafe {
            let mut ok = h.endpoint.SetMasterVolumeLevelScalar(clamped, &VOLUME_EVENT_CTX).is_ok();
            if let Some(m) = mute {
                ok &= h.endpoint.SetMute(m, &VOLUME_EVENT_CTX).is_ok();
            }
            ok
        }
    });
    if cached_ok {
        return;
    }
    invalidate_audio_cache();
    unsafe {
        if let Ok(enm) = CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
            && let Ok(dev) = enm
                .GetDefaultAudioEndpoint(eRender, eConsole)
                .or_else(|_| enm.GetDefaultAudioEndpoint(eRender, eMultimedia))
            && let Ok(ep) = dev.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None)
        {
            let _ = ep.SetMasterVolumeLevelScalar(clamped, &VOLUME_EVENT_CTX);
            if let Some(m) = mute {
                let _ = ep.SetMute(m, &VOLUME_EVENT_CTX);
            }
        }
    }
}

fn set_master_mute(muted: bool) {
    let cached_ok = AUDIO_CACHE.with(|c| {
        let borrow = c.borrow();
        let Some(h) = borrow.as_ref() else {
            return false;
        };
        unsafe { h.endpoint.SetMute(muted, &VOLUME_EVENT_CTX).is_ok() }
    });
    if cached_ok {
        return;
    }
    invalidate_audio_cache();
    unsafe {
        if let Ok(enm) = CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
            && let Ok(dev) = enm
                .GetDefaultAudioEndpoint(eRender, eConsole)
                .or_else(|_| enm.GetDefaultAudioEndpoint(eRender, eMultimedia))
            && let Ok(ep) = dev.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None)
        {
            let _ = ep.SetMute(muted, &VOLUME_EVENT_CTX);
        }
    }
}

fn set_session_volume_and_mute(target_pid: u32, v: f32, mute: Option<bool>) {
    let clamped = v.clamp(0.0, 1.0);
    let cached_ok = AUDIO_CACHE.with(|c| {
        let borrow = c.borrow();
        let Some(h) = borrow.as_ref() else {
            return false;
        };
        let Some(list) = h.sessions.get(&target_pid) else {
            return false;
        };
        if list.is_empty() {
            return false;
        }
        let mut ok = true;
        for vol in list {
            unsafe {
                ok &= vol.SetMasterVolume(clamped, &VOLUME_EVENT_CTX).is_ok();
                if let Some(m) = mute {
                    ok &= vol.SetMute(m, &VOLUME_EVENT_CTX).is_ok();
                }
            }
        }
        ok
    });
    if cached_ok {
        return;
    }
    invalidate_audio_cache();
    unsafe {
        let Ok(enm) = CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL) else {
            return;
        };
        let Ok(dev) = enm
            .GetDefaultAudioEndpoint(eRender, eConsole)
            .or_else(|_| enm.GetDefaultAudioEndpoint(eRender, eMultimedia))
        else {
            return;
        };
        let Ok(mgr) = dev.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else {
            return;
        };
        let Ok(ses_enm) = mgr.GetSessionEnumerator() else {
            return;
        };
        let Ok(cnt) = ses_enm.GetCount() else {
            return;
        };
        for i in 0..cnt {
            if let Ok(ctrl) = ses_enm.GetSession(i)
                && let Ok(c2) = ctrl.cast::<IAudioSessionControl2>()
                && c2.GetProcessId().ok() == Some(target_pid)
                && let Ok(vol) = ctrl.cast::<ISimpleAudioVolume>()
            {
                let _ = vol.SetMasterVolume(clamped, &VOLUME_EVENT_CTX);
                if let Some(m) = mute {
                    let _ = vol.SetMute(m, &VOLUME_EVENT_CTX);
                }
            }
        }
    }
}

fn set_session_mute(target_pid: u32, muted: bool) {
    let cached_ok = AUDIO_CACHE.with(|c| {
        let borrow = c.borrow();
        let Some(h) = borrow.as_ref() else {
            return false;
        };
        let Some(list) = h.sessions.get(&target_pid) else {
            return false;
        };
        if list.is_empty() {
            return false;
        }
        let mut ok = true;
        for vol in list {
            unsafe {
                ok &= vol.SetMute(muted, &VOLUME_EVENT_CTX).is_ok();
            }
        }
        ok
    });
    if cached_ok {
        return;
    }
    invalidate_audio_cache();
    unsafe {
        let Ok(enm) = CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL) else {
            return;
        };
        let Ok(dev) = enm
            .GetDefaultAudioEndpoint(eRender, eConsole)
            .or_else(|_| enm.GetDefaultAudioEndpoint(eRender, eMultimedia))
        else {
            return;
        };
        let Ok(mgr) = dev.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else {
            return;
        };
        let Ok(ses_enm) = mgr.GetSessionEnumerator() else {
            return;
        };
        let Ok(cnt) = ses_enm.GetCount() else {
            return;
        };
        for i in 0..cnt {
            if let Ok(ctrl) = ses_enm.GetSession(i)
                && let Ok(c2) = ctrl.cast::<IAudioSessionControl2>()
                && c2.GetProcessId().ok() == Some(target_pid)
                && let Ok(vol) = ctrl.cast::<ISimpleAudioVolume>()
            {
                let _ = vol.SetMute(muted, &VOLUME_EVENT_CTX);
            }
        }
    }
}

// Undocumented-but-standard Windows PolicyConfig COM interface used to switch default audio output.
const CLSID_POLICY_CONFIG: GUID = GUID::from_u128(0x870af99c_171d_4f9e_af0d_e63df40c2bc9);
const IID_IPOLICY_CONFIG: GUID = GUID::from_u128(0xf8679f50_850a_41cf_9c72_430f290290c8);

#[repr(C)]
struct IPolicyConfigVtbl {
    query_interface: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    _pad: [*const c_void; 10], // slots 3..12 before SetDefaultEndpoint (slot 13)
    set_default_endpoint: unsafe extern "system" fn(*mut c_void, PCWSTR, i32) -> HRESULT,
}

struct PolicyConfigGuard(*mut c_void);
impl Drop for PolicyConfigGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let vtbl = &*(*(self.0 as *const *const IPolicyConfigVtbl));
                let _ = (vtbl.release)(self.0);
            }
        }
    }
}

pub(crate) fn set_default_audio_device(dev_id: &str) -> bool {
    let wide: Vec<u16> = dev_id.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: Standard COM activation of PolicyConfigClient + SetDefaultEndpoint for Console/Multimedia roles.
    unsafe {
        let mut raw: *mut c_void = std::ptr::null_mut();
        let hr = windows::Win32::System::Com::CoCreateInstance(
            &CLSID_POLICY_CONFIG,
            None,
            CLSCTX_ALL,
        )
        .map(|u: windows::core::IUnknown| {
            (u.vtable().QueryInterface)(u.as_raw(), &IID_IPOLICY_CONFIG, &mut raw)
        });
        if hr.is_err() || raw.is_null() {
            return false;
        }
        let guard = PolicyConfigGuard(raw);
        let vtbl = &*(*(guard.0 as *const *const IPolicyConfigVtbl));
        let h1 = (vtbl.set_default_endpoint)(guard.0, PCWSTR(wide.as_ptr()), eConsole.0);
        let h2 = (vtbl.set_default_endpoint)(guard.0, PCWSTR(wide.as_ptr()), eMultimedia.0);
        h1.is_ok() || h2.is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volume_zero_snaps_and_mutes_like_windows() {
        assert_eq!(snap_volume_and_mute(-0.5), (0.0, true));
        assert_eq!(snap_volume_and_mute(0.0), (0.0, true));
        // Values that display as "0" must snap to exact 0.0 + muted rather than leaking audio.
        assert_eq!(snap_volume_and_mute(0.004), (0.0, true));
        assert_eq!(snap_volume_and_mute(0.005), (0.01, false));
        assert_eq!(snap_volume_and_mute(0.01), (0.01, false));
        assert_eq!(snap_volume_and_mute(0.426), (0.43, false));
        assert_eq!(snap_volume_and_mute(1.2), (1.0, false));
    }

    #[test]
    fn wheel_debounces_volume_chime_until_idle() {
        let mut st = VolumeState {
            master_vol: 0.40,
            master_muted: false,
            devices: Vec::new(),
            devices_expanded: false,
            sessions: Vec::new(),
            drag_target: None,
            hover_x: -1,
            hover_y: -1,
            pending_chime_at: None,
        };
        st.on_wheel(120);
        assert!(st.pending_chime_at.is_some());
        assert!(!st.poll_pending_chime());
        // Simulate debounce deadline reached
        st.pending_chime_at = Some((Instant::now() - Duration::from_millis(10), 42));
        assert!(st.poll_pending_chime());
        assert!(st.pending_chime_at.is_none());
    }
}
