//! Compact Liquid Glass "Displays" flyout: per-monitor hardware brightness (+ Link All with offset),
//! Night Light toggle & warmth, multi-monitor topology switcher (Win+P), and Keep Screen On presets.

use crate::config::Config;
use crate::display_mgr;
use crate::flyout_canvas::{FlyoutRenderer, FontKind, RgbaF, TextAlign, ThemePalette};
use crate::flyouts::brightness::{
    self, BrightnessBackend, KeepAwakeMode, KeepAwakeStatus, MonitorBrightnessInfo,
};
use crate::flyouts::volume;
use std::f32::consts::TAU;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use windows::Win32::Foundation::HWND;

const FLYOUT_W: i32 = 358;
const PAD_X: f32 = 16.0;
const HEADER_H: f32 = 44.0;
const MONITOR_ROW_H: f32 = 54.0;
const NIGHT_ROW_H: f32 = 44.0;
const NIGHT_WARMTH_H: f32 = 36.0;
const TOPO_SECTION_H: f32 = 62.0;
const AWAKE_SECTION_H: f32 = 68.0;
const DIVIDER_GAP: f32 = 10.0;
const BOTTOM_PAD: f32 = 12.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DragTarget {
    Monitor(usize),
    NightWarmth,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HoverItem {
    LinkAll,
    Refresh,
    ModeToggle(usize),
    NightToggle,
    TopoInfo,
    Topo(usize),
    Awake(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplaysAction {
    None,
    Redraw,
    ResizeAndRedraw,
    PersistPrefs {
        link_all: bool,
        night_enabled: bool,
        night_warmth: u32,
    },
}

const TOPO_MODES: [&str; 4] = ["internal", "extend", "clone", "external"];

pub struct DisplaysState {
    pub monitors: Vec<MonitorBrightnessInfo>,
    pub probing: bool,
    probe_done: Option<Arc<AtomicBool>>,
    pub link_all: bool,
    pub night_enabled: bool,
    pub night_warmth: u32,
    pub topology: String,
    pub total_display_count: usize,
    pub awake: KeepAwakeStatus,
    drag: Option<DragTarget>,
    hover: Option<HoverItem>,
    hover_pt: (f32, f32),
    notify_hwnd: HWND,
    ready_msg: u32,
}

impl DisplaysState {
    pub fn open_fresh(cfg: &Config, notify_hwnd: HWND, ready_msg: u32) -> Self {
        let monitors = brightness::enumerate_monitors_fast();
        let snap = display_mgr::query_displays();
        let total_display_count = display_mgr::count_connected_displays()
            .max(snap.displays.len())
            .max(monitors.len());
        let had_cache = !brightness::cached_monitor_list().is_empty();
        let probe_done = Some(brightness::spawn_probe_async(notify_hwnd, ready_msg));
        brightness::set_night_light_params(cfg.night_light_enabled, cfg.night_light_warmth);

        Self {
            monitors,
            probing: !had_cache,
            probe_done,
            link_all: cfg.displays_link_all,
            night_enabled: cfg.night_light_enabled,
            night_warmth: cfg.night_light_warmth,
            topology: snap.topology,
            total_display_count,
            awake: brightness::keep_awake_status(),
            drag: None,
            hover: None,
            hover_pt: (0.0, 0.0),
            notify_hwnd,
            ready_msg,
        }
    }

    pub fn sync_from_probe(&mut self) -> bool {
        let fresh = brightness::cached_monitor_list();
        if fresh.is_empty() {
            self.probing = false;
            return false;
        }
        let old_len = self.monitors.len();
        self.monitors = fresh;
        self.probing = false;
        self.total_display_count = self.total_display_count.max(self.monitors.len());
        old_len != self.monitors.len()
    }

    pub fn trigger_rescan(&mut self) {
        self.probing = true;
        self.probe_done = Some(brightness::spawn_probe_async(
            self.notify_hwnd,
            self.ready_msg,
        ));
        let snap = display_mgr::query_displays();
        self.topology = snap.topology;
        self.total_display_count = display_mgr::count_connected_displays()
            .max(snap.displays.len())
            .max(self.monitors.len());
    }

    pub fn sync_live_tick(&mut self) -> bool {
        let mut changed = false;
        if let Some(flag) = &self.probe_done
            && flag.load(Ordering::Acquire)
        {
            self.probe_done = None;
            let _ = self.sync_from_probe();
            changed = true;
        }
        if self.drag.is_none() {
            let cached = brightness::cached_monitor_list();
            for m in &mut self.monitors {
                if let Some(c) = cached.iter().find(|c| c.device_name == m.device_name)
                    && (c.ddc_locked != m.ddc_locked
                        || (c.ddc_locked && c.brightness != m.brightness))
                {
                    m.ddc_locked = c.ddc_locked;
                    if c.ddc_locked {
                        m.brightness = c.brightness;
                    }
                    changed = true;
                }
            }
        }
        let cur_awake = brightness::keep_awake_status();
        if cur_awake != self.awake {
            self.awake = cur_awake;
            changed = true;
        }
        changed
    }

    fn show_topology_section(&self) -> bool {
        self.total_display_count >= 2
    }

    fn topo_info_rect(&self, topo_y: f32, is_ru: bool) -> (f32, f32, f32, f32) {
        let label_w = if is_ru { 154.0 } else { 136.0 };
        (PAD_X + label_w, topo_y + 2.0, 18.0, 18.0)
    }

    pub fn desired_size(&self, _cfg: &Config) -> (i32, i32) {
        let mon_rows = self.monitors.len().clamp(1, 5) as f32;
        let mut h = HEADER_H + mon_rows * MONITOR_ROW_H + DIVIDER_GAP + NIGHT_ROW_H;
        if self.night_enabled {
            h += NIGHT_WARMTH_H;
        }
        if self.show_topology_section() {
            h += DIVIDER_GAP + TOPO_SECTION_H;
        }
        h += DIVIDER_GAP + AWAKE_SECTION_H + BOTTOM_PAD;
        (FLYOUT_W, h.ceil() as i32)
    }

    fn layout_offsets(&self) -> (f32, f32, Option<f32>, f32) {
        let mon_rows = self.monitors.len().clamp(1, 5) as f32;
        let mon_y = HEADER_H;
        let night_y = mon_y + mon_rows * MONITOR_ROW_H + DIVIDER_GAP;
        let mut cur_y = night_y + NIGHT_ROW_H + if self.night_enabled { NIGHT_WARMTH_H } else { 0.0 };
        let topo_y = if self.show_topology_section() {
            let y = cur_y + DIVIDER_GAP;
            cur_y = y + TOPO_SECTION_H;
            Some(y)
        } else {
            None
        };
        let awake_y = cur_y + DIVIDER_GAP;
        (mon_y, night_y, topo_y, awake_y)
    }

    fn link_btn_rect(&self, wf: f32) -> (f32, f32, f32, f32) {
        // Placed to the left of Refresh button when >= 2 monitors exist
        (wf - PAD_X - 28.0 - 6.0 - 92.0, 9.0, 92.0, 26.0)
    }

    fn refresh_btn_rect(&self, wf: f32) -> (f32, f32, f32, f32) {
        (wf - PAD_X - 28.0, 9.0, 28.0, 26.0)
    }

    fn night_toggle_rect(&self, wf: f32, night_y: f32) -> (f32, f32, f32, f32) {
        (wf - PAD_X - 42.0, night_y + 10.0, 42.0, 24.0)
    }

    fn monitor_mode_btn_rect(&self, wf: f32, row_y: f32) -> (f32, f32, f32, f32) {
        (wf - PAD_X - 60.0 - 62.0, row_y + 3.0, 58.0, 19.0)
    }

    fn monitor_slider_rect(&self, wf: f32, row_y: f32) -> (f32, f32, f32) {
        let x = PAD_X + 6.0;
        let w = wf - PAD_X * 2.0 - 12.0;
        let cy = row_y + 38.0;
        (x, cy, w)
    }

    fn warmth_slider_rect(&self, wf: f32, night_y: f32) -> (f32, f32, f32) {
        let x = PAD_X + 68.0;
        let w = wf - x - PAD_X - 42.0;
        let cy = night_y + NIGHT_ROW_H + 16.0;
        (x, cy, w)
    }

    fn topo_btn_rects(&self, wf: f32, topo_y: f32) -> [(f32, f32, f32, f32); 4] {
        let gap = 6.0;
        let total_w = wf - PAD_X * 2.0;
        let bw = (total_w - gap * 3.0) / 4.0;
        let y = topo_y + 24.0;
        let h = 30.0;
        [
            (PAD_X, y, bw, h),
            (PAD_X + (bw + gap), y, bw, h),
            (PAD_X + (bw + gap) * 2.0, y, bw, h),
            (PAD_X + (bw + gap) * 3.0, y, bw, h),
        ]
    }

    fn awake_btn_rects(&self, wf: f32, awake_y: f32) -> [(f32, f32, f32, f32); 5] {
        let gap = 6.0;
        let total_w = wf - PAD_X * 2.0;
        let bw = (total_w - gap * 4.0) / 5.0;
        let y = awake_y + 30.0;
        let h = 30.0;
        [
            (PAD_X, y, bw, h),
            (PAD_X + (bw + gap), y, bw, h),
            (PAD_X + (bw + gap) * 2.0, y, bw, h),
            (PAD_X + (bw + gap) * 3.0, y, bw, h),
            (PAD_X + (bw + gap) * 4.0, y, bw, h),
        ]
    }

    pub fn render(&self, r: &mut FlyoutRenderer, cfg: &Config, w: i32, _h: i32) {
        let pal = r.palette(cfg);
        let wf = w as f32;
        let is_ru = cfg.ui_lang == "ru";
        let (mon_y, night_y, topo_y, awake_y) = self.layout_offsets();

        // --- Header ---
        draw_sun_glyph(r, PAD_X + 10.0, 22.0, 7.2, pal.accent);
        r.draw_text(
            if is_ru { "Экраны" } else { "Displays" },
            PAD_X + 26.0,
            9.0,
            130.0,
            26.0,
            FontKind::Title,
            TextAlign::Left,
            pal.text,
        );

        let mut tooltip: Option<(f32, f32, String)> = None;

        // Link All button (visible when >= 2 monitors)
        if self.monitors.len() >= 2 {
            let (lx, ly, lw, lh) = self.link_btn_rect(wf);
            let hovered = self.hover == Some(HoverItem::LinkAll);
            let bg = if self.link_all {
                RgbaF::new(pal.accent.r, pal.accent.g, pal.accent.b, if hovered { 0.30 } else { 0.22 })
            } else if hovered {
                pal.card_hover
            } else {
                pal.card_bg
            };
            r.fill_rounded_rect(lx, ly, lw, lh, 8.0, bg);
            if self.link_all {
                r.stroke_rounded_rect(
                    lx,
                    ly,
                    lw,
                    lh,
                    8.0,
                    1.0,
                    RgbaF::new(pal.accent.r, pal.accent.g, pal.accent.b, 0.7),
                );
            }
            let icon_col = if self.link_all { pal.accent } else { pal.muted };
            draw_chain_glyph(r, lx + 15.0, ly + lh * 0.5, self.link_all, icon_col);
            r.draw_text(
                if is_ru { "Связать" } else { "Link all" },
                lx + 26.0,
                ly + 1.0,
                lw - 30.0,
                lh - 2.0,
                FontKind::Sm,
                TextAlign::Left,
                if self.link_all { pal.text } else { pal.muted },
            );
            if hovered {
                tooltip = Some((
                    lx + lw * 0.5,
                    ly + lh + 6.0,
                    if is_ru {
                        "Двигать все экраны вместе (с сохранением разницы)".to_string()
                    } else {
                        "Adjust all monitors together (preserving offset)".to_string()
                    },
                ));
            }
        }

        // Refresh button
        let (rx, ry, rw, rh) = self.refresh_btn_rect(wf);
        let ref_hov = self.hover == Some(HoverItem::Refresh);
        r.fill_rounded_rect(rx, ry, rw, rh, 8.0, if ref_hov { pal.card_hover } else { pal.card_bg });
        draw_refresh_glyph(r, rx + rw * 0.5, ry + rh * 0.5, if ref_hov { pal.text } else { pal.muted });
        if ref_hov {
            tooltip = Some((
                rx + rw * 0.5,
                ry + rh + 6.0,
                if is_ru {
                    "Обновить список и яркость экранов".to_string()
                } else {
                    "Refresh monitors & brightness".to_string()
                },
            ));
        }

        // --- Section 1: Per-monitor brightness ---
        if self.monitors.is_empty() {
            r.draw_text(
                if is_ru {
                    "Мониторы не обнаружены"
                } else {
                    "No active monitors found"
                },
                PAD_X,
                mon_y + 12.0,
                wf - PAD_X * 2.0,
                26.0,
                FontKind::Body,
                TextAlign::Center,
                pal.muted,
            );
        } else {
            for (idx, m) in self.monitors.iter().take(5).enumerate() {
                let row_y = mon_y + idx as f32 * MONITOR_ROW_H;
                draw_monitor_glyph(r, PAD_X + 9.0, row_y + 13.0, pal.muted);

                let can_toggle = matches!(
                    m.backend,
                    BrightnessBackend::DdcCi | BrightnessBackend::Software
                );
                let badge = if can_toggle {
                    None
                } else {
                    m.backend.badge_label(is_ru)
                };
                let reserve_right = if can_toggle || badge.is_some() {
                    126.0
                } else {
                    60.0
                };
                let name_max_w = wf - PAD_X * 2.0 - 24.0 - reserve_right;
                let label = format_monitor_label(&m.friendly_name, idx, self.monitors.len());
                r.draw_text(
                    &label,
                    PAD_X + 24.0,
                    row_y + 3.0,
                    name_max_w.max(90.0),
                    20.0,
                    FontKind::Body,
                    TextAlign::Left,
                    pal.text,
                );

                if can_toggle {
                    let (bx, by, bw, bh) = self.monitor_mode_btn_rect(wf, row_y);
                    let hov = self.hover == Some(HoverItem::ModeToggle(idx));
                    let is_sw = m.backend == BrightnessBackend::Software;
                    let amber = RgbaF::new(1.0, 0.72, 0.25, 1.0);
                    let (bg, border, txt_col, txt) = if m.ddc_locked {
                        (
                            RgbaF::new(amber.r, amber.g, amber.b, if hov { 0.28 } else { 0.18 }),
                            Some(RgbaF::new(amber.r, amber.g, amber.b, 0.75)),
                            amber,
                            if is_ru { "Заблок." } else { "Locked" },
                        )
                    } else if is_sw {
                        (
                            RgbaF::new(pal.accent.r, pal.accent.g, pal.accent.b, if hov { 0.28 } else { 0.18 }),
                            Some(RgbaF::new(pal.accent.r, pal.accent.g, pal.accent.b, 0.65)),
                            pal.text,
                            if is_ru { "Прогр." } else { "Soft" },
                        )
                    } else {
                        (
                            if hov { pal.card_hover } else { pal.card_bg },
                            None,
                            if hov { pal.text } else { pal.muted },
                            "DDC",
                        )
                    };
                    r.fill_rounded_rect(bx, by, bw, bh, 6.0, bg);
                    if let Some(bc) = border {
                        r.stroke_rounded_rect(bx, by, bw, bh, 6.0, 1.0, bc);
                    }
                    r.draw_text(txt, bx, by, bw, bh, FontKind::Xs, TextAlign::Center, txt_col);
                    if hov {
                        let tip = if m.ddc_locked {
                            if is_ru {
                                "Монитор не принял команду яркости (часто при MPRT). Нажмите для безопасного программного режима"
                            } else {
                                "Monitor rejected brightness (often MPRT). Click for safe software mode"
                            }
                        } else if is_sw {
                            if is_ru {
                                "Безопасная программная яркость (не трогает MPRT и меню монитора). Нажмите, чтобы вернуть DDC"
                            } else {
                                "Safe software dimming (leaves MPRT & OSD untouched). Click to restore DDC"
                            }
                        } else if is_ru {
                            "Аппаратная яркость (DDC/CI). Нажмите для программного режима — безопасно при MPRT"
                        } else {
                            "Hardware brightness (DDC/CI). Click for software mode — safe with MPRT"
                        };
                        tooltip = Some((bx + bw * 0.5, by + bh + 6.0, tip.to_string()));
                    }
                } else if let Some(badge_txt) = badge {
                    let bx = wf - PAD_X - 60.0 - 62.0;
                    r.fill_rounded_rect(bx, row_y + 3.0, 58.0, 19.0, 6.0, pal.card_bg);
                    r.draw_text(
                        badge_txt,
                        bx,
                        row_y + 3.0,
                        58.0,
                        19.0,
                        FontKind::Xs,
                        TextAlign::Center,
                        pal.muted,
                    );
                }

                let pct_txt = if self.probing {
                    "…".to_string()
                } else {
                    format!("{}%", m.brightness)
                };
                r.draw_text(
                    &pct_txt,
                    wf - PAD_X - 58.0,
                    row_y + 2.0,
                    58.0,
                    22.0,
                    FontKind::Num,
                    TextAlign::Right,
                    pal.text,
                );

                let (sx, sy, sw) = self.monitor_slider_rect(wf, row_y);
                volume::draw_slider(
                    r,
                    sx,
                    sy,
                    sw,
                    f32::from(m.brightness) / 100.0,
                    pal,
                    self.drag == Some(DragTarget::Monitor(idx)),
                );
            }
        }

        // --- Divider 1 ---
        draw_divider(r, wf, night_y - DIVIDER_GAP * 0.5, pal);

        // --- Section 2: Night Light ---
        let warm_col = RgbaF::new(1.0, 0.72, 0.30, 1.0);
        r.fill_crescent_moon(
            PAD_X + 10.0,
            night_y + 22.0,
            7.2,
            if self.night_enabled { warm_col } else { pal.muted },
        );
        r.draw_text(
            if is_ru { "Ночной свет" } else { "Night Light" },
            PAD_X + 26.0,
            night_y + 10.0,
            180.0,
            24.0,
            FontKind::Body,
            TextAlign::Left,
            pal.text,
        );

        let toggle_rc = self.night_toggle_rect(wf, night_y);
        draw_toggle_pill(
            r,
            toggle_rc,
            self.night_enabled,
            self.hover == Some(HoverItem::NightToggle),
            warm_col,
            pal,
        );

        if self.night_enabled {
            r.draw_text(
                if is_ru { "Теплота" } else { "Warmth" },
                PAD_X + 2.0,
                night_y + NIGHT_ROW_H + 5.0,
                64.0,
                22.0,
                FontKind::Sm,
                TextAlign::Left,
                pal.muted,
            );
            let (wx, wy, ww) = self.warmth_slider_rect(wf, night_y);
            let mut warm_pal = pal;
            warm_pal.accent = warm_col;
            volume::draw_slider(
                r,
                wx,
                wy,
                ww,
                self.night_warmth as f32 / 100.0,
                warm_pal,
                self.drag == Some(DragTarget::NightWarmth),
            );
            r.draw_text(
                &format!("{}%", self.night_warmth),
                wf - PAD_X - 38.0,
                night_y + NIGHT_ROW_H + 5.0,
                38.0,
                22.0,
                FontKind::Sm,
                TextAlign::Right,
                pal.text,
            );
        }

        // --- Section 3: Multi-monitor mode (strictly shown only when >= 2 connected displays) ---
        if let Some(ty) = topo_y {
            draw_divider(r, wf, ty - DIVIDER_GAP * 0.5, pal);
            r.draw_text(
                if is_ru { "Режим экранов (Win+P)" } else { "Screen mode (Win+P)" },
                PAD_X,
                ty + 2.0,
                152.0,
                18.0,
                FontKind::Sm,
                TextAlign::Left,
                pal.muted,
            );
            let info_rc = self.topo_info_rect(ty, is_ru);
            let info_hov = self.hover == Some(HoverItem::TopoInfo);
            let icx = info_rc.0 + info_rc.2 * 0.5;
            let icy = info_rc.1 + info_rc.3 * 0.5;
            if info_hov {
                r.fill_circle(icx, icy, 8.0, pal.card_hover);
            }
            r.stroke_circle(icx, icy, 6.8, 1.1, if info_hov { pal.text } else { pal.muted });
            r.draw_text(
                "i",
                info_rc.0,
                info_rc.1,
                info_rc.2,
                info_rc.3,
                FontKind::Xs,
                TextAlign::Center,
                if info_hov { pal.text } else { pal.muted },
            );
            if info_hov {
                tooltip = Some((
                    icx,
                    ty - 26.0,
                    if is_ru {
                        "Как работают 2 экрана: один, общий стол или копия".to_string()
                    } else {
                        "How two screens work: single, extended, or mirrored".to_string()
                    },
                ));
            }
            let labels = if is_ru {
                ["Только 1-й", "Расширить", "Дубль", "Только 2-й"]
            } else {
                ["1st only", "Extend", "Duplicate", "2nd only"]
            };
            let hints = if is_ru {
                [
                    "Картинка только на 1-м экране, 2-й выключен",
                    "Общий рабочий стол сразу на два экрана",
                    "Одинаковая картинка на обоих экранах",
                    "Картинка только на 2-м экране, 1-й выключен",
                ]
            } else {
                [
                    "Show desktop on display 1 only (turns 2 off)",
                    "Extend desktop across both monitors",
                    "Mirror the same picture on both screens",
                    "Show desktop on display 2 only (turns 1 off)",
                ]
            };
            let rects = self.topo_btn_rects(wf, ty);
            for (i, &rc) in rects.iter().enumerate() {
                let active = self.topology == TOPO_MODES[i];
                let hovered = self.hover == Some(HoverItem::Topo(i));
                draw_pill_button(r, rc, labels[i], active, hovered, pal.accent, pal);
                if hovered {
                    tooltip = Some((rc.0 + rc.2 * 0.5, rc.1 - 28.0, hints[i].to_string()));
                }
            }
        }

        // --- Section 4: Keep Screen On ---
        draw_divider(r, wf, awake_y - DIVIDER_GAP * 0.5, pal);
        let awake_active = self.awake.mode != KeepAwakeMode::Off;
        draw_awake_glyph(
            r,
            PAD_X + 10.0,
            awake_y + 13.0,
            if awake_active { pal.accent } else { pal.muted },
        );
        r.draw_text(
            if is_ru { "Не гасить экран" } else { "Keep screen on" },
            PAD_X + 26.0,
            awake_y + 3.0,
            175.0,
            20.0,
            FontKind::Body,
            TextAlign::Left,
            pal.text,
        );

        let status_txt = brightness::keep_awake_format_short(self.awake, is_ru);
        let status_w = 72.0;
        let status_x = wf - PAD_X - status_w;
        if awake_active {
            r.fill_rounded_rect(
                status_x,
                awake_y + 3.0,
                status_w,
                20.0,
                7.0,
                RgbaF::new(pal.accent.r, pal.accent.g, pal.accent.b, 0.22),
            );
        }
        r.draw_text(
            &status_txt,
            status_x,
            awake_y + 3.0,
            status_w,
            20.0,
            FontKind::Sm,
            if awake_active { TextAlign::Center } else { TextAlign::Right },
            if awake_active { pal.accent } else { pal.muted },
        );

        let awake_labels = if is_ru {
            ["Выкл", "30м", "1ч", "2ч", "∞"]
        } else {
            ["Off", "30m", "1h", "2h", "∞"]
        };
        let active_awake_idx = self.active_awake_preset_idx();
        let awake_rects = self.awake_btn_rects(wf, awake_y);
        for (i, &rc) in awake_rects.iter().enumerate() {
            let active = active_awake_idx == Some(i);
            let hovered = self.hover == Some(HoverItem::Awake(i));
            draw_pill_button(r, rc, awake_labels[i], active, hovered, pal.accent, pal);
            if hovered && i == 4 {
                tooltip = Some((
                    rc.0 + rc.2 * 0.5,
                    rc.1 - 28.0,
                    if is_ru {
                        "Пока не выключу вручную".to_string()
                    } else {
                        "Until turned off manually".to_string()
                    },
                ));
            }
        }

        // --- Tooltip overlay ---
        if let Some((cx, ty, txt)) = tooltip {
            let tw = ((txt.chars().count() as f32) * 6.4 + 18.0).clamp(96.0, wf - 16.0);
            let tx = (cx - tw * 0.5).clamp(8.0, wf - tw - 8.0);
            let th = 24.0;
            r.fill_rounded_rect(tx, ty, tw, th, 7.0, RgbaF::new(0.08, 0.09, 0.12, 0.94));
            r.stroke_rounded_rect(tx, ty, tw, th, 7.0, 1.0, pal.border);
            r.draw_text(
                &txt,
                tx + 6.0,
                ty + 2.0,
                tw - 12.0,
                th - 4.0,
                FontKind::Xs,
                TextAlign::Center,
                RgbaF::new(0.96, 0.97, 1.0, 1.0),
            );
        }
    }

    fn active_awake_preset_idx(&self) -> Option<usize> {
        match self.awake.mode {
            KeepAwakeMode::Off => Some(0),
            KeepAwakeMode::Indefinite => Some(4),
            KeepAwakeMode::Timed => match self.awake.total_secs {
                1800 => Some(1),
                3600 => Some(2),
                7200 => Some(3),
                _ => None,
            },
        }
    }

    pub fn on_mouse_down(&mut self, x: f32, y: f32, w: i32, _h: i32) -> DisplaysAction {
        let wf = w as f32;
        let (mon_y, night_y, topo_y, awake_y) = self.layout_offsets();

        // Header buttons
        if self.monitors.len() >= 2 && hit(x, y, self.link_btn_rect(wf)) {
            self.link_all = !self.link_all;
            return DisplaysAction::PersistPrefs {
                link_all: self.link_all,
                night_enabled: self.night_enabled,
                night_warmth: self.night_warmth,
            };
        }
        if hit(x, y, self.refresh_btn_rect(wf)) {
            self.trigger_rescan();
            return DisplaysAction::Redraw;
        }

        // Monitor mode toggle & brightness sliders
        for idx in 0..self.monitors.len().min(5) {
            let row_y = mon_y + idx as f32 * MONITOR_ROW_H;
            let can_toggle = matches!(
                self.monitors[idx].backend,
                BrightnessBackend::DdcCi | BrightnessBackend::Software
            );
            if can_toggle && hit(x, y, self.monitor_mode_btn_rect(wf, row_y)) {
                let dev = self.monitors[idx].device_name.clone();
                let now_sw = brightness::toggle_monitor_software_mode(&dev);
                if now_sw {
                    self.monitors[idx].backend = BrightnessBackend::Software;
                    self.monitors[idx].brightness = 100;
                    self.monitors[idx].ddc_locked = false;
                } else {
                    self.trigger_rescan();
                }
                return DisplaysAction::Redraw;
            }
            let (sx, sy, sw) = self.monitor_slider_rect(wf, row_y);
            if x >= sx - 10.0 && x <= sx + sw + 10.0 && (y - sy).abs() <= 16.0 {
                let pct = (((x - sx) / sw.max(1.0)).clamp(0.0, 1.0) * 100.0).round() as u8;
                self.drag = Some(DragTarget::Monitor(idx));
                self.set_monitor_brightness_ui(idx, pct);
                return DisplaysAction::Redraw;
            }
        }

        // Night Light toggle
        if hit(x, y, self.night_toggle_rect(wf, night_y))
            || (x >= PAD_X && x <= wf - PAD_X && y >= night_y + 4.0 && y <= night_y + NIGHT_ROW_H - 4.0)
        {
            self.night_enabled = !self.night_enabled;
            let _ = brightness::apply_night_light_preserving_software(
                self.night_enabled,
                self.night_warmth,
                100,
            );
            return DisplaysAction::ResizeAndRedraw;
        }

        // Night Light warmth slider
        if self.night_enabled {
            let (wx, wy, ww) = self.warmth_slider_rect(wf, night_y);
            if x >= wx - 10.0 && x <= wx + ww + 10.0 && (y - wy).abs() <= 16.0 {
                let warmth = (((x - wx) / ww.max(1.0)).clamp(0.0, 1.0) * 100.0).round() as u32;
                self.drag = Some(DragTarget::NightWarmth);
                self.night_warmth = warmth;
                let _ = brightness::apply_night_light_preserving_software(
                    self.night_enabled,
                    self.night_warmth,
                    100,
                );
                return DisplaysAction::Redraw;
            }
        }

        // Multi-monitor topology buttons
        if let Some(ty) = topo_y {
            for (i, rc) in self.topo_btn_rects(wf, ty).into_iter().enumerate() {
                if hit(x, y, rc) {
                    let mode = TOPO_MODES[i];
                    if self.topology != mode && display_mgr::apply_topology_direct(mode).is_ok() {
                        self.topology = mode.to_string();
                        brightness::invalidate_cache();
                        self.trigger_rescan();
                    }
                    return DisplaysAction::Redraw;
                }
            }
        }

        // Keep Screen On presets
        for (i, rc) in self.awake_btn_rects(wf, awake_y).into_iter().enumerate() {
            if hit(x, y, rc) {
                match i {
                    0 => brightness::stop_keep_awake(),
                    1 => brightness::set_keep_awake(KeepAwakeMode::Timed, Some(30 * 60)),
                    2 => brightness::set_keep_awake(KeepAwakeMode::Timed, Some(60 * 60)),
                    3 => brightness::set_keep_awake(KeepAwakeMode::Timed, Some(120 * 60)),
                    _ => brightness::set_keep_awake(KeepAwakeMode::Indefinite, None),
                }
                self.awake = brightness::keep_awake_status();
                return DisplaysAction::Redraw;
            }
        }

        DisplaysAction::None
    }

    pub fn on_mouse_move(&mut self, x: f32, y: f32, w: i32, _h: i32) -> bool {
        let wf = w as f32;
        self.hover_pt = (x, y);
        let (mon_y, night_y, topo_y, awake_y) = self.layout_offsets();

        if let Some(drag) = self.drag {
            match drag {
                DragTarget::Monitor(idx) => {
                    let row_y = mon_y + idx as f32 * MONITOR_ROW_H;
                    let (sx, _, sw) = self.monitor_slider_rect(wf, row_y);
                    let pct = (((x - sx) / sw.max(1.0)).clamp(0.0, 1.0) * 100.0).round() as u8;
                    return self.set_monitor_brightness_ui(idx, pct);
                }
                DragTarget::NightWarmth => {
                    let (wx, _, ww) = self.warmth_slider_rect(wf, night_y);
                    let warmth = (((x - wx) / ww.max(1.0)).clamp(0.0, 1.0) * 100.0).round() as u32;
                    if warmth != self.night_warmth {
                        self.night_warmth = warmth;
                        let _ = brightness::apply_night_light_preserving_software(
                            self.night_enabled,
                            self.night_warmth,
                            100,
                        );
                        return true;
                    }
                    return false;
                }
            }
        }

        let mut next_hover = None;
        if self.monitors.len() >= 2 && hit(x, y, self.link_btn_rect(wf)) {
            next_hover = Some(HoverItem::LinkAll);
        } else if hit(x, y, self.refresh_btn_rect(wf)) {
            next_hover = Some(HoverItem::Refresh);
        } else if let Some(idx) = (0..self.monitors.len().min(5)).find(|&i| {
            matches!(
                self.monitors[i].backend,
                BrightnessBackend::DdcCi | BrightnessBackend::Software
            ) && hit(x, y, self.monitor_mode_btn_rect(wf, mon_y + i as f32 * MONITOR_ROW_H))
        }) {
            next_hover = Some(HoverItem::ModeToggle(idx));
        } else if hit(x, y, self.night_toggle_rect(wf, night_y)) {
            next_hover = Some(HoverItem::NightToggle);
        } else if let Some(ty) = topo_y
            && (hit(x, y, self.topo_info_rect(ty, true))
                || hit(x, y, self.topo_info_rect(ty, false)))
        {
            next_hover = Some(HoverItem::TopoInfo);
        } else if let Some(ty) = topo_y
            && let Some(i) = self
                .topo_btn_rects(wf, ty)
                .into_iter()
                .position(|rc| hit(x, y, rc))
        {
            next_hover = Some(HoverItem::Topo(i));
        } else if let Some(i) = self
            .awake_btn_rects(wf, awake_y)
            .into_iter()
            .position(|rc| hit(x, y, rc))
        {
            next_hover = Some(HoverItem::Awake(i));
        }

        let changed = next_hover != self.hover;
        self.hover = next_hover;
        changed
    }

    pub fn on_mouse_up(&mut self) -> DisplaysAction {
        let was_warmth = self.drag == Some(DragTarget::NightWarmth);
        self.drag = None;
        if was_warmth {
            DisplaysAction::PersistPrefs {
                link_all: self.link_all,
                night_enabled: self.night_enabled,
                night_warmth: self.night_warmth,
            }
        } else {
            DisplaysAction::Redraw
        }
    }

    pub fn on_wheel(&mut self, x: f32, y: f32, w: i32, delta: i32, step: u8) -> bool {
        let ticks = if delta > 0 { 1 } else if delta < 0 { -1 } else { 0 };
        if ticks == 0 {
            return false;
        }
        let wf = w as f32;
        let (mon_y, night_y, _, _) = self.layout_offsets();

        // Check if wheel is over a specific monitor row
        for idx in 0..self.monitors.len().min(5) {
            let row_y = mon_y + idx as f32 * MONITOR_ROW_H;
            if x >= 0.0 && x <= wf && y >= row_y && y < row_y + MONITOR_ROW_H {
                let cur = self.monitors[idx].brightness;
                let next = brightness::compute_wheel_brightness(cur, ticks, step);
                return self.set_monitor_brightness_ui(idx, next);
            }
        }

        // Check if wheel is over Night Light warmth row
        if self.night_enabled && y >= night_y + NIGHT_ROW_H && y <= night_y + NIGHT_ROW_H + NIGHT_WARMTH_H {
            let next = (self.night_warmth as i32 + ticks * 5).clamp(0, 100) as u32;
            if next != self.night_warmth {
                self.night_warmth = next;
                let _ = brightness::apply_night_light_preserving_software(
                    self.night_enabled,
                    self.night_warmth,
                    100,
                );
                return true;
            }
        }
        false
    }

    fn set_monitor_brightness_ui(&mut self, idx: usize, target_pct: u8) -> bool {
        let Some(cur) = self.monitors.get(idx).map(|m| m.brightness) else {
            return false;
        };
        let pct = target_pct.min(100);
        if pct == cur {
            return false;
        }
        if self.link_all && self.monitors.len() >= 2 {
            let targets = brightness::compute_linked_targets(&self.monitors, idx, pct);
            for (i, val) in targets {
                if let Some(m) = self.monitors.get_mut(i)
                    && m.brightness != val
                {
                    m.brightness = val;
                    brightness::enqueue_brightness_set(m.clone(), val);
                }
            }
        } else if let Some(m) = self.monitors.get_mut(idx) {
            m.brightness = pct;
            brightness::enqueue_brightness_set(m.clone(), pct);
        }
        true
    }
}

fn hit(x: f32, y: f32, rc: (f32, f32, f32, f32)) -> bool {
    x >= rc.0 && x <= rc.0 + rc.2 && y >= rc.1 && y <= rc.1 + rc.3
}

fn draw_divider(r: &FlyoutRenderer, wf: f32, y: f32, pal: ThemePalette) {
    r.draw_line(PAD_X, y, wf - PAD_X, y, 1.0, pal.divider);
}

fn draw_pill_button(
    r: &FlyoutRenderer,
    (x, y, w, h): (f32, f32, f32, f32),
    label: &str,
    active: bool,
    hovered: bool,
    accent: RgbaF,
    pal: ThemePalette,
) {
    let bg = if active {
        RgbaF::new(accent.r, accent.g, accent.b, if hovered { 0.34 } else { 0.24 })
    } else if hovered {
        pal.card_hover
    } else {
        pal.card_bg
    };
    r.fill_rounded_rect(x, y, w, h, 8.0, bg);
    if active {
        r.stroke_rounded_rect(x, y, w, h, 8.0, 1.0, RgbaF::new(accent.r, accent.g, accent.b, 0.72));
    }
    r.draw_text(
        label,
        x + 2.0,
        y + 1.0,
        w - 4.0,
        h - 2.0,
        FontKind::Sm,
        TextAlign::Center,
        if active { pal.text } else { pal.muted },
    );
}

fn draw_toggle_pill(
    r: &FlyoutRenderer,
    (x, y, w, h): (f32, f32, f32, f32),
    on: bool,
    hovered: bool,
    accent: RgbaF,
    pal: ThemePalette,
) {
    let bg = if on {
        RgbaF::new(accent.r, accent.g, accent.b, if hovered { 0.95 } else { 0.82 })
    } else if hovered {
        pal.card_hover
    } else {
        pal.track_bg
    };
    r.fill_rounded_rect(x, y, w, h, h * 0.5, bg);
    if !on {
        r.stroke_rounded_rect(x, y, w, h, h * 0.5, 1.0, pal.border);
    }
    let knob_r = (h - 6.0) * 0.5;
    let kx = if on { x + w - knob_r - 3.5 } else { x + knob_r + 3.5 };
    let ky = y + h * 0.5;
    r.fill_circle(kx, ky, knob_r, RgbaF::new(1.0, 1.0, 1.0, 0.96));
}

pub(crate) fn draw_sun_glyph(r: &FlyoutRenderer, cx: f32, cy: f32, radius: f32, color: RgbaF) {
    let core = radius * 0.46;
    r.stroke_circle(cx, cy, core, 1.4, color);
    let inner = radius * 0.74;
    let outer = radius * 1.05;
    for i in 0..8 {
        let ang = (i as f32 / 8.0) * TAU;
        let (s, c) = ang.sin_cos();
        r.draw_line(
            cx + c * inner,
            cy + s * inner,
            cx + c * outer,
            cy + s * outer,
            1.3,
            color,
        );
    }
}

fn draw_monitor_glyph(r: &FlyoutRenderer, cx: f32, cy: f32, color: RgbaF) {
    r.stroke_rounded_rect(cx - 6.5, cy - 5.0, 13.0, 8.5, 1.6, 1.25, color);
    r.draw_line(cx, cy + 3.5, cx, cy + 6.0, 1.25, color);
    r.draw_line(cx - 3.5, cy + 6.0, cx + 3.5, cy + 6.0, 1.25, color);
}

fn draw_chain_glyph(r: &FlyoutRenderer, cx: f32, cy: f32, linked: bool, color: RgbaF) {
    if linked {
        // Two interlocked links
        r.stroke_rounded_rect(cx - 6.5, cy - 2.6, 7.2, 5.2, 2.4, 1.35, color);
        r.stroke_rounded_rect(cx - 0.7, cy - 2.6, 7.2, 5.2, 2.4, 1.35, color);
    } else {
        // Visibly separated links with a clear gap in the middle
        r.stroke_rounded_rect(cx - 7.5, cy - 2.6, 6.2, 5.2, 2.4, 1.25, color);
        r.stroke_rounded_rect(cx + 1.3, cy - 2.6, 6.2, 5.2, 2.4, 1.25, color);
    }
}

fn draw_refresh_glyph(r: &FlyoutRenderer, cx: f32, cy: f32, color: RgbaF) {
    r.stroke_circle(cx, cy, 4.8, 1.3, color);
    r.fill_triangle(cx + 3.2, cy - 5.0, cx + 6.6, cy - 1.8, cx + 2.2, cy - 1.2, color);
}

fn draw_awake_glyph(r: &FlyoutRenderer, cx: f32, cy: f32, color: RgbaF) {
    // Clean stylized coffee cup / wake glyph
    r.stroke_rounded_rect(cx - 5.2, cy - 2.2, 9.2, 7.5, 2.2, 1.3, color);
    r.stroke_rounded_rect(cx + 3.8, cy - 0.8, 3.2, 4.2, 1.6, 1.2, color);
    r.draw_line(cx - 2.4, cy - 5.4, cx - 2.4, cy - 3.4, 1.2, color);
    r.draw_line(cx + 1.2, cy - 5.4, cx + 1.2, cy - 3.4, 1.2, color);
}

fn format_monitor_label(friendly_name: &str, idx: usize, total: usize) -> String {
    if total > 1 {
        format!("{friendly_name} • {}", idx + 1)
    } else {
        friendly_name.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monitor_labels_number_all_when_multi_and_omit_when_single() {
        assert_eq!(format_monitor_label("Mi Monitor", 0, 1), "Mi Monitor");
        assert_eq!(format_monitor_label("Mi Monitor", 0, 2), "Mi Monitor • 1");
        assert_eq!(format_monitor_label("LG FULL HD", 1, 2), "LG FULL HD • 2");
    }

    #[test]
    fn topology_section_hides_on_single_connected_display() {
        let make = |count: usize, topo: &str| DisplaysState {
            monitors: Vec::new(),
            probing: false,
            probe_done: None,
            link_all: false,
            night_enabled: false,
            night_warmth: 45,
            topology: topo.to_string(),
            total_display_count: count,
            awake: KeepAwakeStatus {
                mode: KeepAwakeMode::Off,
                remaining_secs: 0,
                total_secs: 0,
            },
            drag: None,
            hover: None,
            hover_pt: (0.0, 0.0),
            notify_hwnd: HWND::default(),
            ready_msg: 0,
        };
        assert!(!make(1, "internal").show_topology_section());
        assert!(!make(1, "external").show_topology_section());
        assert!(make(2, "extend").show_topology_section());
        assert!(make(2, "internal").show_topology_section());
    }
}
