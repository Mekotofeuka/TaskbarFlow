use crate::config::Config;
use crate::flyout_canvas::{FlyoutRenderer, FontKind, RgbaF, TextAlign, ThemePalette};
use crate::flyouts::bt_battery::{self, WirelessDeviceBattery};
use crate::flyouts::media::{self, MEDIA_STRIP_H, MediaStripLayout, MediaWatcher};
use crate::flyouts::mic::{self, MIC_STRIP_H, MicState, MicStripLayout};
use crate::flyouts::sleep_timer;
use crate::flyouts::text_input::{TextInputState, get_clipboard_text, set_clipboard_text};
use std::cell::RefCell;
use std::collections::HashSet;
use std::ffi::c_void;
use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::{HWND, PROPERTYKEY};
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::{
    DEVICE_STATE_ACTIVE, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator, eConsole,
    eMultimedia, eRender,
};
use windows::Win32::System::Com::StructuredStorage::{PROPVARIANT, PropVariantToStringAlloc};
use windows::Win32::System::Com::{
    CLSCTX_ALL, CoCreateInstance, CoTaskMemFree, STGM_READ, STGM_READWRITE,
};
use windows::core::{GUID, HRESULT, Interface, PCWSTR, PWSTR};

const FLYOUT_W: i32 = 344;
pub(crate) const DROPDOWN_ANIM_SECS: f32 = 0.17;
pub(crate) const WHEEL_CHIME_DEBOUNCE_MS: u64 = 520;

const PKEY_DEVICE_DESC: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0xA45C254E_DF1C_4EFD_8020_67D146A850E0),
    pid: 2,
};

const PKEY_DEVICE_CONTAINER_ID: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0x8C7ED206_3F8A_4827_B3AB_AE9E1FAEFC6C),
    pid: 2,
};

#[inline]
pub(crate) fn ease_out_cubic(t: f32) -> f32 {
    let c = t.clamp(0.0, 1.0);
    1.0 - (1.0 - c).powi(3)
}

#[derive(Debug, Clone)]
pub struct AudioDevice {
    pub id: String,
    pub name: String,
    pub desc: String,
    pub is_default: bool,
    pub container_id: Option<String>,
    pub battery_pct: Option<u8>,
}

#[derive(Debug, Clone)]
pub(crate) struct DeviceRenameState {
    pub dev_id: String,
    pub input: TextInputState,
    pub error: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InlineKeyOutcome {
    Ignored,
    Redraw,
    Confirm,
    Cancel,
}

pub(crate) fn handle_inline_text_key(
    input: &mut TextInputState,
    vk: u16,
    ctrl: bool,
    shift: bool,
) -> InlineKeyOutcome {
    match vk {
        0x0D => InlineKeyOutcome::Confirm, // VK_RETURN
        0x1B => InlineKeyOutcome::Cancel,  // VK_ESCAPE
        0x08 => {
            // VK_BACK
            input.backspace(ctrl);
            InlineKeyOutcome::Redraw
        }
        0x2E => {
            // VK_DELETE
            input.delete(ctrl);
            InlineKeyOutcome::Redraw
        }
        0x25 => {
            // VK_LEFT
            input.move_left(shift, ctrl);
            InlineKeyOutcome::Redraw
        }
        0x27 => {
            // VK_RIGHT
            input.move_right(shift, ctrl);
            InlineKeyOutcome::Redraw
        }
        0x24 => {
            // VK_HOME
            input.move_home(shift);
            InlineKeyOutcome::Redraw
        }
        0x23 => {
            // VK_END
            input.move_end(shift);
            InlineKeyOutcome::Redraw
        }
        0x41 if ctrl => {
            // Ctrl+A
            input.select_all();
            InlineKeyOutcome::Redraw
        }
        0x43 if ctrl => {
            // Ctrl+C
            let sel = input.selected_text();
            if !sel.is_empty() {
                set_clipboard_text(sel);
            }
            InlineKeyOutcome::Redraw
        }
        0x58 if ctrl => {
            // Ctrl+X
            let sel = input.selected_text().to_string();
            if !sel.is_empty() {
                set_clipboard_text(&sel);
                input.delete_selection();
            }
            InlineKeyOutcome::Redraw
        }
        0x56 if ctrl => {
            // Ctrl+V
            if let Some(clip) = get_clipboard_text() {
                input.insert_str(&clip);
            }
            InlineKeyOutcome::Redraw
        }
        _ => InlineKeyOutcome::Ignored,
    }
}

pub struct VolumeState {
    pub master_vol: f32,
    pub master_muted: bool,
    pub devices: Vec<AudioDevice>,
    pub devices_expanded: bool,
    devices_anim: f32,
    devices_anim_from: f32,
    devices_anim_start: Option<Instant>,
    renaming: Option<DeviceRenameState>,
    pub mic: MicState,
    pub peripherals: Vec<WirelessDeviceBattery>,
    pub media: Option<MediaWatcher>,
    pub drag_target: Option<DragTarget>,
    pub hover_y: i32,
    pub hover_x: i32,
    pending_chime_at: Option<(Instant, i32)>,
    notify_hwnd: HWND,
    battery_msg: u32,
    last_full_refresh: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DragTarget {
    Master,
    Mic,
}

impl VolumeState {
    pub fn refresh_new(cfg: &Config, notify_hwnd: HWND, media_msg: u32, battery_msg: u32) -> Self {
        let media = if cfg.media_controls_enabled {
            Some(MediaWatcher::start(notify_hwnd, media_msg))
        } else {
            None
        };
        let mut st = Self {
            master_vol: 0.5,
            master_muted: false,
            devices: Vec::new(),
            devices_expanded: false,
            devices_anim: 0.0,
            devices_anim_from: 0.0,
            devices_anim_start: None,
            renaming: None,
            mic: MicState::default(),
            peripherals: Vec::new(),
            media,
            drag_target: None,
            hover_x: -1,
            hover_y: -1,
            pending_chime_at: None,
            notify_hwnd,
            battery_msg,
            last_full_refresh: Instant::now(),
        };
        st.refresh(cfg);
        st
    }

    pub fn sync_media(&mut self) -> bool {
        self.media.as_mut().is_some_and(MediaWatcher::sync)
    }

    pub fn sync_battery(&mut self, cfg: &Config) -> bool {
        if !cfg.bt_battery_enabled {
            let had = !self.peripherals.is_empty();
            self.peripherals.clear();
            return had;
        }
        let snap = bt_battery::query_cached_nonblocking(self.notify_hwnd, self.battery_msg);
        let mut changed = false;
        let mut audio_cids = HashSet::new();
        let mut audio_names = Vec::with_capacity(self.devices.len());
        for dev in &mut self.devices {
            let pct = snap.lookup_audio_device(dev.container_id.as_deref(), &dev.name);
            if dev.battery_pct != pct {
                dev.battery_pct = pct;
                changed = true;
            }
            if let Some(ref cid) = dev.container_id {
                audio_cids.insert(cid.clone());
            }
            audio_names.push(dev.name.to_ascii_lowercase());
        }
        let next_periph = snap.non_audio_peripherals(&audio_cids, &audio_names);
        if self.peripherals != next_periph {
            self.peripherals = next_periph;
            changed = true;
        }
        changed
    }

    /// Lightweight 1s live tick: polls active volume/mic without re-enumerating all PnP/audio devices.
    pub fn refresh_live_tick(&mut self, cfg: &Config) -> bool {
        if self.last_full_refresh.elapsed() >= Duration::from_secs(4) {
            self.refresh(cfg);
            return true;
        }
        let mut changed = false;
        if let Some((vol, muted)) = read_master_volume_and_mute()
            && ((vol - self.master_vol).abs() > 0.002 || muted != self.master_muted)
        {
            self.master_vol = vol;
            self.master_muted = muted;
            changed = true;
        }
        if cfg.mic_control_enabled {
            let prev_v = self.mic.volume;
            let prev_m = self.mic.muted;
            if self.mic.poll_levels() {
                if (self.mic.volume - prev_v).abs() > 0.002 || self.mic.muted != prev_m {
                    changed = true;
                }
            } else {
                self.mic.refresh();
                changed = true;
            }
        }
        if cfg.media_controls_enabled && self.sync_media() {
            changed = true;
        }
        changed
    }

    pub fn refresh(&mut self, cfg: &Config) {
        self.last_full_refresh = Instant::now();
        let (vol, muted, mut devices) = query_audio_state();
        if cfg.bt_battery_enabled {
            let snap = bt_battery::query_cached_nonblocking(self.notify_hwnd, self.battery_msg);
            let mut audio_cids = HashSet::new();
            let mut audio_names = Vec::with_capacity(devices.len());
            for dev in &mut devices {
                dev.battery_pct = snap.lookup_audio_device(dev.container_id.as_deref(), &dev.name);
                if let Some(ref cid) = dev.container_id {
                    audio_cids.insert(cid.clone());
                }
                audio_names.push(dev.name.to_ascii_lowercase());
            }
            self.peripherals = snap.non_audio_peripherals(&audio_cids, &audio_names);
        } else {
            self.peripherals.clear();
        }
        if cfg.mic_control_enabled {
            self.mic.refresh();
        } else {
            self.mic = MicState::default();
        }
        if !cfg.media_controls_enabled {
            self.media = None;
        } else if let Some(ref mut m) = self.media {
            m.sync();
        }
        self.master_vol = vol;
        self.master_muted = muted;
        self.devices = devices;
    }

    pub fn is_editing(&self) -> bool {
        self.renaming.is_some()
    }

    pub fn wants_caret_timer(&self) -> bool {
        self.renaming.is_some()
    }

    pub fn is_animating(&self) -> bool {
        self.devices_anim_start.is_some()
    }

    fn set_devices_expanded(&mut self, expanded: bool) {
        if self.devices_expanded == expanded {
            return;
        }
        self.devices_expanded = expanded;
        if !expanded {
            self.renaming = None;
        }
        self.devices_anim_from = self.devices_anim;
        self.devices_anim_start = Some(Instant::now());
    }

    /// Advances smooth dropdown expand/collapse animation. Returns `(changed, finished)`.
    pub fn tick_anim(&mut self) -> (bool, bool) {
        let Some(start) = self.devices_anim_start else {
            return (false, false);
        };
        let target = if self.devices_expanded { 1.0 } else { 0.0 };
        let t = (start.elapsed().as_secs_f32() / DROPDOWN_ANIM_SECS).clamp(0.0, 1.0);
        let ease = ease_out_cubic(t);
        self.devices_anim = self.devices_anim_from + (target - self.devices_anim_from) * ease;
        if t >= 1.0 {
            self.devices_anim = target;
            self.devices_anim_start = None;
            (true, true)
        } else {
            (true, false)
        }
    }

    fn current_dropdown_height(&self) -> f32 {
        if self.devices_anim <= 0.005 || self.devices.is_empty() {
            return 0.0;
        }
        let full = (self.devices.len().min(5) as f32) * 34.0 + 10.0;
        full * self.devices_anim.clamp(0.0, 1.0)
    }

    pub fn cancel_rename(&mut self) -> bool {
        if self.renaming.take().is_some() {
            true
        } else if self.devices_expanded {
            self.set_devices_expanded(false);
            true
        } else {
            false
        }
    }

    pub fn on_key_down(&mut self, vk: u16, ctrl: bool, shift: bool, cfg: &Config) -> VolumeAction {
        let Some(ref mut ren) = self.renaming else {
            return VolumeAction::None;
        };
        match handle_inline_text_key(&mut ren.input, vk, ctrl, shift) {
            InlineKeyOutcome::Ignored => VolumeAction::None,
            InlineKeyOutcome::Redraw => {
                ren.error = false;
                VolumeAction::Redraw
            }
            InlineKeyOutcome::Cancel => {
                self.renaming = None;
                VolumeAction::Redraw
            }
            InlineKeyOutcome::Confirm => self.commit_rename(cfg),
        }
    }

    pub fn on_char(&mut self, ch: char) -> bool {
        let Some(ref mut ren) = self.renaming else {
            return false;
        };
        if ch.is_control() {
            return false;
        }
        let mut buf = [0u8; 4];
        let s = ch.encode_utf8(&mut buf);
        if ren.input.insert_str(s) {
            ren.error = false;
            true
        } else {
            false
        }
    }

    fn commit_rename(&mut self, cfg: &Config) -> VolumeAction {
        let Some(ref mut ren) = self.renaming else {
            return VolumeAction::None;
        };
        let trimmed = ren.input.text.trim().to_string();
        if trimmed.is_empty() {
            ren.error = true;
            return VolumeAction::Redraw;
        }
        let dev_id = ren.dev_id.clone();
        if rename_audio_device_in_windows(&dev_id, &trimmed) {
            self.renaming = None;
            invalidate_audio_cache();
            self.refresh(cfg);
            VolumeAction::Redraw
        } else {
            if let Some(ref mut ren) = self.renaming {
                ren.error = true;
            }
            VolumeAction::Redraw
        }
    }

    pub fn tick_meters(&mut self, cfg: &Config) -> bool {
        if cfg.mic_control_enabled && self.mic.available {
            self.mic.tick_meter()
        } else {
            false
        }
    }

    pub fn desired_size(&self, cfg: &Config) -> (i32, i32) {
        let mut h = 116; // Header + master slider card
        h += self.current_dropdown_height().round() as i32;
        if cfg.mic_control_enabled && self.mic.available {
            h += (MIC_STRIP_H as i32) + 8;
        }
        if cfg.bt_battery_enabled && !self.peripherals.is_empty() {
            h += 36;
        }
        if cfg.media_controls_enabled
            && self.media.as_ref().and_then(MediaWatcher::current).is_some()
        {
            h += (MEDIA_STRIP_H as i32) + 8;
        }
        h += 44; // Footer button
        (FLYOUT_W, h.clamp(160, 580))
    }

    pub fn render(&self, r: &mut FlyoutRenderer, cfg: &Config, w: i32, h: i32) {
        let pal = r.palette(cfg);
        let ru = cfg.ui_lang == "ru";
        let wf = w as f32;

        // Header: active device pill (click to expand output switcher)
        let active_dev = self.devices.iter().find(|d| d.is_default);
        let active_name = active_dev
            .map(|d| d.name.as_str())
            .unwrap_or(if ru { "Аудиоустройство" } else { "Audio output" });
        let active_bat = if cfg.bt_battery_enabled {
            active_dev.and_then(|d| d.battery_pct)
        } else {
            None
        };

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
        let bat_reserve = if let Some(pct) = active_bat {
            bt_battery::draw_battery_badge(r, wf - 46.0, 29.0, pct, pal) + 8.0
        } else {
            0.0
        };
        r.draw_text(
            active_name,
            26.0,
            12.0,
            (wf - 74.0 - bat_reserve).max(60.0),
            34.0,
            FontKind::BodyBold,
            TextAlign::Left,
            pal.text,
        );
        let chev = if self.devices_expanded { "▲" } else { "▼" };
        r.draw_text(chev, wf - 44.0, 12.0, 24.0, 34.0, FontKind::Xs, TextAlign::Center, pal.muted);

        let mut y = 56.0f32;
        let mut extra_tip: Option<(f32, f32, f32, String)> = None;

        // Animated output devices dropdown with inline Windows rename
        let drop_h = self.current_dropdown_height();
        if drop_h > 1.0 {
            r.push_clip(14.0, y, wf - 28.0, drop_h);
            for (idx, dev) in self.devices.iter().take(5).enumerate() {
                let ry = y + (idx as f32) * 34.0;
                if let Some(ref ren) = self.renaming
                    && ren.dev_id == dev.id
                {
                    let is_dark = pal.text.r > 0.5;
                    let field_bg = if is_dark {
                        RgbaF::new(0.05, 0.07, 0.11, 0.80)
                    } else {
                        RgbaF::new(1.0, 1.0, 1.0, 0.92)
                    };
                    let btn_sz = 22.0;
                    let cancel_x = wf - 22.0 - btn_sz;
                    let ok_x = cancel_x - 4.0 - btn_sz;
                    let in_x = 18.0;
                    let in_w = (ok_x - in_x - 5.0).max(80.0);
                    r.fill_rounded_rect(in_x, ry + 1.0, in_w, 28.0, 7.0, field_bg);
                    r.stroke_rounded_rect(
                        in_x,
                        ry + 1.0,
                        in_w,
                        28.0,
                        7.0,
                        1.15,
                        if ren.error { pal.danger } else { pal.accent },
                    );
                    let tx = in_x + 7.0;
                    let tw = (in_w - 14.0).max(24.0);
                    r.push_clip(in_x + 2.0, ry + 1.0, in_w - 4.0, 28.0);
                    if let Some((s, e)) = ren.input.selection_range() {
                        let x1 = r.measure_text_x(&ren.input.text, s, FontKind::Sm);
                        let x2 = r.measure_text_x(&ren.input.text, e, FontKind::Sm);
                        r.fill_rounded_rect(
                            tx + x1,
                            ry + 5.0,
                            (x2 - x1).max(2.0),
                            20.0,
                            2.0,
                            pal.accent_soft,
                        );
                    }
                    r.draw_text(&ren.input.text, tx, ry + 1.0, tw, 28.0, FontKind::Sm, TextAlign::Left, pal.text);
                    if ren.input.is_caret_visible() {
                        let cx = tx + r.measure_text_x(&ren.input.text, ren.input.caret, FontKind::Sm).min(tw);
                        r.draw_line(cx, ry + 6.0, cx, ry + 24.0, 1.3, pal.accent);
                    }
                    r.pop_clip();

                    let ok_hov = self.hit_rect(ok_x, ry + 4.0, btn_sz, btn_sz);
                    r.fill_rounded_rect(
                        ok_x,
                        ry + 4.0,
                        btn_sz,
                        btn_sz,
                        6.0,
                        if ok_hov {
                            RgbaF::new(pal.accent.r, pal.accent.g, pal.accent.b, 0.30)
                        } else {
                            pal.accent_soft
                        },
                    );
                    draw_check_glyph(r, ok_x + btn_sz * 0.5, ry + 15.0, pal.accent);

                    let c_hov = self.hit_rect(cancel_x, ry + 4.0, btn_sz, btn_sz);
                    r.fill_rounded_rect(
                        cancel_x,
                        ry + 4.0,
                        btn_sz,
                        btn_sz,
                        6.0,
                        if c_hov { pal.card_hover } else { pal.track_bg },
                    );
                    draw_cross_glyph(
                        r,
                        cancel_x + btn_sz * 0.5,
                        ry + 15.0,
                        if c_hov { pal.text } else { pal.muted },
                    );
                    continue;
                }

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
                let dev_bat_w = if cfg.bt_battery_enabled
                    && let Some(pct) = dev.battery_pct
                {
                    bt_battery::draw_battery_badge(r, wf - 26.0, ry + 15.0, pct, pal) + 8.0
                } else {
                    0.0
                };
                let pen_sz = 22.0;
                let pen_x = wf - 24.0 - dev_bat_w - pen_sz;
                let pen_y = ry + 4.0;
                let pen_hov = self.hit_rect(pen_x, pen_y, pen_sz, pen_sz);
                if pen_hov {
                    r.fill_rounded_rect(pen_x, pen_y, pen_sz, pen_sz, 6.0, pal.accent_soft);
                    extra_tip = Some((
                        pen_x,
                        pen_y,
                        pen_sz,
                        if ru {
                            "Переименовать устройство в Windows"
                        } else {
                            "Rename device in Windows"
                        }
                        .to_string(),
                    ));
                }
                draw_pencil_glyph(
                    r,
                    pen_x + pen_sz * 0.5,
                    pen_y + pen_sz * 0.5,
                    if pen_hov {
                        pal.accent
                    } else if hov {
                        pal.text
                    } else {
                        RgbaF::new(pal.muted.r, pal.muted.g, pal.muted.b, 0.72)
                    },
                );
                r.draw_text(
                    &dev.name,
                    40.0,
                    ry,
                    (pen_x - 44.0).max(50.0),
                    30.0,
                    if dev.is_default || hov { FontKind::BodyBold } else { FontKind::Sm },
                    TextAlign::Left,
                    pal.text,
                );
            }
            r.pop_clip();
            y += drop_h;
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
        y += 50.0;

        let mut mic_tip: Option<(f32, f32, String)> = None;
        if cfg.mic_control_enabled && self.mic.available {
            let lay = MicStripLayout::compute(14.0, y, wf - 28.0);
            mic_tip = mic::render_mic_strip(
                r,
                &self.mic,
                &lay,
                self.hover_x,
                self.hover_y,
                self.drag_target == Some(DragTarget::Mic),
                cfg.mic_mute_all,
                &cfg.mic_hotkey,
                pal,
                ru,
            );
            y += MIC_STRIP_H + 8.0;
        }

        if cfg.bt_battery_enabled && !self.peripherals.is_empty() {
            bt_battery::render_peripherals_strip(r, &self.peripherals, 14.0, y, wf - 28.0, pal);
            y += 36.0;
        }

        let mut media_tip: Option<(f32, f32, f32, String)> = None;
        if cfg.media_controls_enabled
            && let Some(m) = self.media.as_ref().and_then(MediaWatcher::current)
        {
            let lay = MediaStripLayout::compute(14.0, y, wf - 28.0, m.source_count);
            media_tip = media::render_media_strip(
                r,
                m,
                &lay,
                self.hover_x,
                self.hover_y,
                pal,
                ru,
            );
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
            let sleep_snap = sleep_timer::snapshot();
            if sleep_snap.active {
                let countdown = sleep_timer::format_countdown(sleep_snap.remaining_secs);
                r.fill_crescent_moon(mix_x + 15.0, fy + 14.0, 5.8, pal.accent);
                let sleep_lbl = if ru {
                    format!("Сон {countdown}")
                } else {
                    format!("Sleep {countdown}")
                };
                r.draw_text(
                    &sleep_lbl,
                    mix_x + 26.0,
                    fy,
                    btn_w - 32.0,
                    28.0,
                    FontKind::Sm,
                    TextAlign::Left,
                    pal.accent,
                );
                if mix_hov {
                    extra_tip = Some((
                        mix_x,
                        fy,
                        btn_w,
                        if ru {
                            format!("Таймер сна: осталось {countdown} — нажмите, чтобы открыть микшер")
                        } else {
                            format!("Sleep timer: {countdown} left — click to open mixer")
                        },
                    ));
                }
            } else {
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
            }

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

        if let Some((tx, ty, tw, tip)) = extra_tip {
            mic::draw_tooltip_pill(r, tx, ty, tw, &tip, wf, pal);
        } else if let Some((tx, ty, tip)) = mic_tip {
            mic::draw_tooltip_pill(r, tx, ty, 28.0, &tip, wf, pal);
        } else if let Some((tx, ty, tw, tip)) = media_tip {
            mic::draw_tooltip_pill(r, tx, ty, tw, &tip, wf, pal);
        }
    }

    pub fn on_mouse_down(&mut self, x: i32, y: i32, w: i32, h: i32, cfg: &Config) -> VolumeAction {
        let wf = w as f32;
        let xf = x as f32;
        let yf = y as f32;

        // Device header toggle (smooth animation)
        if (12.0..=46.0).contains(&yf) && xf >= 14.0 && xf <= wf - 14.0 {
            self.set_devices_expanded(!self.devices_expanded);
            return VolumeAction::Redraw;
        }

        let mut cy = 56.0f32;
        let drop_h = self.current_dropdown_height();
        if drop_h > 1.0 {
            if self.devices_expanded && yf >= cy && yf <= cy + drop_h {
                for (idx, dev) in self.devices.iter().take(5).enumerate() {
                    let ry = cy + (idx as f32) * 34.0;
                    if yf >= ry && yf <= ry + 30.0 && xf >= 18.0 && xf <= wf - 18.0 {
                        if let Some(ref ren) = self.renaming
                            && ren.dev_id == dev.id
                        {
                            let btn_sz = 22.0;
                            let cancel_x = wf - 22.0 - btn_sz;
                            let ok_x = cancel_x - 4.0 - btn_sz;
                            if xf >= ok_x && xf <= ok_x + btn_sz {
                                return self.commit_rename(cfg);
                            }
                            if xf >= cancel_x && xf <= cancel_x + btn_sz {
                                self.renaming = None;
                                return VolumeAction::Redraw;
                            }
                            return VolumeAction::FocusRedraw;
                        }

                        // Pencil icon triggers inline Windows rename
                        let dev_bat_w = if cfg.bt_battery_enabled && dev.battery_pct.is_some() {
                            42.0
                        } else {
                            0.0
                        };
                        let pen_sz = 22.0;
                        let pen_x = wf - 24.0 - dev_bat_w - pen_sz;
                        if xf >= pen_x - 2.0 && xf <= pen_x + pen_sz + 2.0 {
                            let mut ti = TextInputState::new();
                            ti.insert_str(&dev.desc);
                            ti.select_all();
                            self.renaming = Some(DeviceRenameState {
                                dev_id: dev.id.clone(),
                                input: ti,
                                error: false,
                            });
                            return VolumeAction::FocusRedraw;
                        }

                        let id = dev.id.clone();
                        let _ = set_default_audio_device(&id);
                        invalidate_audio_cache();
                        self.set_devices_expanded(false);
                        self.refresh(cfg);
                        return VolumeAction::Redraw;
                    }
                }
            }
            cy += drop_h;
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
        cy += 50.0;

        // Microphone strip
        if cfg.mic_control_enabled && self.mic.available {
            let lay = MicStripLayout::compute(14.0, cy, wf - 28.0);
            if yf >= lay.mute_y - 2.0
                && yf <= lay.mute_y + lay.mute_size + 2.0
                && xf >= lay.mute_x - 2.0
                && xf <= lay.mute_x + lay.mute_size + 2.0
            {
                self.mic.toggle_mute(cfg.mic_mute_all);
                return VolumeAction::Redraw;
            }
            if lay.hit_listen(xf, yf) {
                self.mic.toggle_listen();
                return VolumeAction::Redraw;
            }
            if yf >= lay.y + 18.0
                && yf <= lay.y + MIC_STRIP_H
                && xf >= lay.slider_x - 8.0
                && xf <= lay.slider_x + lay.slider_w + 8.0
            {
                self.mic
                    .apply_slider((xf - lay.slider_x) / lay.slider_w, cfg.mic_mute_all);
                self.drag_target = Some(DragTarget::Mic);
                return VolumeAction::Redraw;
            }
            cy += MIC_STRIP_H + 8.0;
        }
        if cfg.bt_battery_enabled && !self.peripherals.is_empty() {
            cy += 36.0;
        }

        // Media mini-player strip
        if cfg.media_controls_enabled
            && let Some(ref mut watcher) = self.media
            && let Some(snap) = watcher.current()
        {
            let lay = MediaStripLayout::compute(14.0, cy, wf - 28.0, snap.source_count);
            if let Some(cmd) = lay.hit_test(xf, yf, snap) {
                watcher.send(cmd);
                return VolumeAction::Redraw;
            }
        }

        // Footer buttons
        let fy = (h - 38) as f32;
        if yf >= fy && yf <= fy + 30.0 {
            if cfg.flyout_mixer {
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

    pub fn on_mouse_move(&mut self, x: i32, y: i32, w: i32, cfg: &Config) -> bool {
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
            Some(DragTarget::Mic) => {
                let lay = MicStripLayout::compute(14.0, 0.0, wf - 28.0);
                self.mic
                    .apply_slider((xf - lay.slider_x) / lay.slider_w, cfg.mic_mute_all);
                true
            }
            None => true,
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
            self.pending_chime_at = Some((
                Instant::now() + Duration::from_millis(WHEEL_CHIME_DEBOUNCE_MS),
                new_pct,
            ));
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
    FocusRedraw,
    OpenMixer,
    Close,
}

/// Human-recognizable Edit/Rename pencil icon (hollow 45° barrel, eraser ferrule, tapered nib + write underline).
pub(crate) fn draw_pencil_glyph(r: &FlyoutRenderer, cx: f32, cy: f32, color: RgbaF) {
    // Upper and lower parallel barrel edges (clear hollow interior reads as a real pencil at 12-14px)
    r.draw_line(cx - 3.9, cy + 1.1, cx + 2.3, cy - 5.1, 1.3, color);
    r.draw_line(cx - 1.1, cy + 3.9, cx + 5.1, cy - 2.3, 1.3, color);
    // Eraser cap & ferrule band
    r.draw_line(cx + 2.3, cy - 5.1, cx + 5.1, cy - 2.3, 1.35, color);
    r.draw_line(cx + 0.8, cy - 3.6, cx + 3.6, cy - 0.8, 1.15, color);
    // Tapered sharpened wood cone meeting at nib tip
    let tip_x = cx - 5.4;
    let tip_y = cy + 5.4;
    r.draw_line(cx - 3.9, cy + 1.1, tip_x, tip_y, 1.3, color);
    r.draw_line(cx - 1.1, cy + 3.9, tip_x, tip_y, 1.3, color);
    r.fill_circle(cx - 4.7, cy + 4.7, 0.85, color);
    // Short baseline stroke ("edit / rename" cue)
    r.draw_line(cx - 0.4, cy + 5.5, cx + 5.4, cy + 5.5, 1.25, color);
}

pub(crate) fn draw_check_glyph(r: &FlyoutRenderer, cx: f32, cy: f32, color: RgbaF) {
    r.draw_line(cx - 4.5, cy + 0.3, cx - 1.2, cy + 3.6, 1.7, color);
    r.draw_line(cx - 1.2, cy + 3.6, cx + 4.8, cy - 3.4, 1.7, color);
}

pub(crate) fn draw_cross_glyph(r: &FlyoutRenderer, cx: f32, cy: f32, color: RgbaF) {
    r.draw_line(cx - 3.6, cy - 3.6, cx + 3.6, cy + 3.6, 1.6, color);
    r.draw_line(cx + 3.6, cy - 3.6, cx - 3.6, cy + 3.6, 1.6, color);
}

pub(crate) fn draw_info_glyph(r: &FlyoutRenderer, cx: f32, cy: f32, color: RgbaF) {
    r.stroke_circle(cx, cy, 6.2, 1.15, color);
    r.fill_circle(cx, cy - 2.6, 0.95, color);
    r.draw_line(cx, cy - 0.5, cx, cy + 3.2, 1.35, color);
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
}

thread_local! {
    static AUDIO_CACHE: RefCell<Option<CachedAudioHandles>> = const { RefCell::new(None) };
}

fn invalidate_audio_cache() {
    AUDIO_CACHE.with(|c| {
        if let Ok(mut slot) = c.try_borrow_mut() {
            *slot = None;
        }
    });
}

fn cache_audio_endpoint(ep: IAudioEndpointVolume) {
    AUDIO_CACHE.with(|c| {
        if let Ok(mut slot) = c.try_borrow_mut() {
            *slot = Some(CachedAudioHandles { endpoint: ep });
        }
    });
}

/// Clones the cached COM pointer and releases the `RefCell` borrow BEFORE any STA COM call
/// (COM calls on STA threads can pump re-entrant Win32 messages).
fn cached_audio_endpoint() -> Option<IAudioEndpointVolume> {
    AUDIO_CACHE.with(|c| c.try_borrow().ok()?.as_ref().map(|h| h.endpoint.clone()))
}

fn query_audio_state() -> (f32, bool, Vec<AudioDevice>) {
    // SAFETY: Standard Core Audio COM calls on STA thread.
    unsafe {
        let Ok(enm): windows::core::Result<IMMDeviceEnumerator> =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
        else {
            invalidate_audio_cache();
            return (0.5, false, Vec::new());
        };
        let default_dev = enm
            .GetDefaultAudioEndpoint(eRender, eConsole)
            .or_else(|_| enm.GetDefaultAudioEndpoint(eRender, eMultimedia))
            .ok();
        let default_id = default_dev.as_ref().and_then(|d| device_id(d)).unwrap_or_default();

        let (master_vol, master_muted) = if let Some(ref dev) = default_dev {
            let ep_opt = dev.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None).ok();
            let (v, m) = ep_opt
                .as_ref()
                .map(|ep| {
                    let v = ep.GetMasterVolumeLevelScalar().unwrap_or(0.5);
                    let m = ep.GetMute().map(|b| b.as_bool()).unwrap_or(false);
                    (v, m)
                })
                .unwrap_or((0.5, false));
            if let Some(ep) = ep_opt {
                cache_audio_endpoint(ep);
            } else {
                invalidate_audio_cache();
            }
            (v, m)
        } else {
            invalidate_audio_cache();
            (0.5, false)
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
                    let desc = device_desc_name(&dev).unwrap_or_else(|| fallback_device_desc(&name));
                    let container_id = device_container_id(&dev);
                    let is_default = id == default_id;
                    devices.push(AudioDevice {
                        id,
                        name,
                        desc,
                        is_default,
                        container_id,
                        battery_pct: None,
                    });
                }
            }
        }
        (master_vol, master_muted, devices)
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

pub(crate) unsafe fn device_desc_name(dev: &IMMDevice) -> Option<String> {
    let store = unsafe { dev.OpenPropertyStore(STGM_READ).ok()? };
    let pv = unsafe { store.GetValue(&PKEY_DEVICE_DESC).ok()? };
    let pw = unsafe { PropVariantToStringAlloc(&pv).ok()? };
    let s = unsafe { pw.to_string().ok() };
    unsafe {
        CoTaskMemFree(Some(pw.0 as *const c_void));
    }
    s.map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

pub(crate) fn fallback_device_desc(friendly: &str) -> String {
    let trimmed = friendly.trim();
    if let Some(idx) = trimmed.find(" (")
        && idx >= 2
    {
        return trimmed[..idx].trim().to_string();
    }
    trimmed.to_string()
}

/// Builds a `VT_LPWSTR` `PROPVARIANT` (required by Windows Core Audio `IPropertyStore` for
/// `PKEY_Device_DeviceDesc`; `PROPVARIANT::from(&str)` produces `VT_BSTR` which MMDevice rejects).
fn make_lpwstr_propvariant(text: &str) -> Option<PROPVARIANT> {
    let bstr = PROPVARIANT::from(text);
    let mut dst = PROPVARIANT::default();
    unsafe {
        windows::Win32::System::Com::StructuredStorage::PropVariantChangeType(
            &mut dst,
            &bstr,
            windows::Win32::System::Com::StructuredStorage::PVCHF_DEFAULT,
            windows::Win32::System::Variant::VT_LPWSTR,
        )
        .ok()?;
    }
    Some(dst)
}

/// Renames an audio endpoint directly in Windows via `IMMDevice::OpenPropertyStore(STGM_READWRITE)`
/// and `PKEY_Device_DeviceDesc` (same mechanism as `mmsys.cpl`; no admin rights required).
pub(crate) fn rename_audio_device_in_windows(dev_id: &str, new_name: &str) -> bool {
    let trimmed = new_name.trim();
    if trimmed.is_empty() || dev_id.trim().is_empty() {
        return false;
    }
    let Some(pv) = make_lpwstr_propvariant(trimmed) else {
        return false;
    };
    let wide_id: Vec<u16> = dev_id.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        let Ok(enm) =
            CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
        else {
            return false;
        };
        let Ok(dev) = enm.GetDevice(PCWSTR(wide_id.as_ptr())) else {
            return false;
        };
        let Ok(store) = dev.OpenPropertyStore(STGM_READWRITE) else {
            return false;
        };
        if store.SetValue(&PKEY_DEVICE_DESC, &pv).is_err() {
            return false;
        }
        store.Commit().is_ok()
    }
}

pub(crate) unsafe fn device_container_id(dev: &IMMDevice) -> Option<String> {
    let store = unsafe { dev.OpenPropertyStore(STGM_READ).ok()? };
    let pv = unsafe { store.GetValue(&PKEY_DEVICE_CONTAINER_ID).ok()? };
    let pw = unsafe { PropVariantToStringAlloc(&pv).ok()? };
    let s = unsafe { pw.to_string().ok() };
    unsafe {
        CoTaskMemFree(Some(pw.0 as *const c_void));
    }
    s.map(|v| v.trim().to_ascii_lowercase())
        .filter(|v| !v.is_empty())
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

pub(crate) fn set_master_volume_and_mute(v: f32, mute: Option<bool>) {
    let clamped = v.clamp(0.0, 1.0);
    let cached_ok = cached_audio_endpoint().is_some_and(|ep| unsafe {
        let mut ok = ep.SetMasterVolumeLevelScalar(clamped, &VOLUME_EVENT_CTX).is_ok();
        if let Some(m) = mute {
            ok &= ep.SetMute(m, &VOLUME_EVENT_CTX).is_ok();
        }
        ok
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

pub(crate) fn read_master_volume_and_mute() -> Option<(f32, bool)> {
    let cached = cached_audio_endpoint().and_then(|ep| unsafe {
        let v = ep.GetMasterVolumeLevelScalar().ok()?;
        let m = ep.GetMute().ok()?.as_bool();
        Some((v, m))
    });
    if cached.is_some() {
        return cached;
    }
    invalidate_audio_cache();
    unsafe {
        let enm =
            CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
        let dev = enm
            .GetDefaultAudioEndpoint(eRender, eConsole)
            .or_else(|_| enm.GetDefaultAudioEndpoint(eRender, eMultimedia))
            .ok()?;
        let ep = dev.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None).ok()?;
        let v = ep.GetMasterVolumeLevelScalar().ok()?;
        let m = ep.GetMute().ok()?.as_bool();
        cache_audio_endpoint(ep);
        Some((v, m))
    }
}

pub(crate) fn set_master_mute(muted: bool) {
    let cached_ok = cached_audio_endpoint()
        .is_some_and(|ep| unsafe { ep.SetMute(muted, &VOLUME_EVENT_CTX).is_ok() });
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
    fn rename_propvariant_uses_vt_lpwstr_and_preserves_unicode() {
        let pv = make_lpwstr_propvariant("Динамики").expect("VT_LPWSTR conversion");
        assert_eq!(pv.vt(), windows::Win32::System::Variant::VT_LPWSTR);
        unsafe {
            let pw = PropVariantToStringAlloc(&pv).expect("PropVariantToStringAlloc");
            let s = pw.to_string().expect("utf16");
            CoTaskMemFree(Some(pw.0 as *const c_void));
            assert_eq!(s, "Динамики");
        }
        assert!(!rename_audio_device_in_windows("", "Динамики"));
        assert!(!rename_audio_device_in_windows("{id}", "   "));
    }

    #[test]
    fn wheel_debounces_volume_chime_until_idle() {
        let mut st = VolumeState {
            master_vol: 0.40,
            master_muted: false,
            devices: Vec::new(),
            devices_expanded: false,
            devices_anim: 0.0,
            devices_anim_from: 0.0,
            devices_anim_start: None,
            renaming: None,
            mic: MicState::default(),
            peripherals: Vec::new(),
            media: None,
            drag_target: None,
            hover_x: -1,
            hover_y: -1,
            pending_chime_at: None,
            notify_hwnd: HWND::default(),
            battery_msg: 0,
            last_full_refresh: Instant::now(),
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
