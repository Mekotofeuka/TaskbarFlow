use crate::config::Config;
use crate::flyout_canvas::{FlyoutRenderer, FontKind, RgbaF, TextAlign};
use crate::flyouts::text_input::{TextInputState, get_clipboard_text, set_clipboard_text};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use windows::Win32::Foundation::SYSTEMTIME;
use windows::Win32::System::SystemInformation::GetLocalTime;

const FLYOUT_W: i32 = 348;
const BASE_H: i32 = 376;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct CalDate {
    pub year: i32,
    pub month: u32,
    pub day: u32,
}

impl CalDate {
    pub fn today() -> Self {
        let st = local_time();
        Self {
            year: i32::from(st.wYear),
            month: u32::from(st.wMonth),
            day: u32::from(st.wDay),
        }
    }

    /// Astronomical Julian Day Number for exact O(1) calendar day arithmetic across centuries/leap years.
    pub fn to_jdn(self) -> i64 {
        let a = i64::from(14 - self.month as i32) / 12;
        let y = i64::from(self.year) + 4800 - a;
        let m = i64::from(self.month as i32) + 12 * a - 3;
        i64::from(self.day) + (153 * m + 2) / 5 + 365 * y + y / 4 - y / 100 + y / 400 - 32045
    }

    pub fn days_between(self, other: Self) -> i64 {
        (other.to_jdn() - self.to_jdn()).abs()
    }

    pub fn weekday_sun0(self) -> u32 {
        weekday_sun0(self.year, self.month, self.day)
    }

    pub fn format_short(self) -> String {
        format!("{:02}.{:02}.{}", self.day, self.month, self.year)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CalendarReminder {
    pub id: u64,
    pub year: i32,
    pub month: u32,
    pub day: u32,
    pub hour: u8,
    pub minute: u8,
    pub text: String,
    #[serde(default)]
    pub fired: bool,
}

impl CalendarReminder {
    pub fn date(&self) -> CalDate {
        CalDate {
            year: self.year,
            month: self.month,
            day: self.day,
        }
    }
}

static REMINDERS_STORE: OnceLock<Mutex<Vec<CalendarReminder>>> = OnceLock::new();
static REMINDERS_IO_LOCK: Mutex<()> = Mutex::new(());

fn reminders_path() -> PathBuf {
    let base = std::env::var("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir());
    base.join("TaskbarFlow").join("reminders.json")
}

fn load_reminders_disk() -> Vec<CalendarReminder> {
    let p = reminders_path();
    let Ok(raw) = std::fs::read_to_string(&p) else {
        return Vec::new();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

fn save_reminders_disk() {
    std::thread::spawn(|| {
        let Ok(_io) = REMINDERS_IO_LOCK.lock() else {
            return;
        };
        let items = get_reminders_snapshot();
        let p = reminders_path();
        if let Some(parent) = p.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(json) = serde_json::to_string_pretty(&items) {
            let tmp = p.with_extension("json.tmp");
            if std::fs::write(&tmp, json).is_ok() {
                let _ = std::fs::rename(&tmp, &p);
            }
        }
    });
}

fn reminders_store() -> &'static Mutex<Vec<CalendarReminder>> {
    REMINDERS_STORE.get_or_init(|| Mutex::new(load_reminders_disk()))
}

fn get_reminders_snapshot() -> Vec<CalendarReminder> {
    reminders_store()
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default()
}

fn add_reminder_to_store(date: CalDate, hour: u8, minute: u8, text: String) {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return;
    }
    let st = local_time();
    let now_id = ((st.wYear as u64) << 40)
        ^ ((st.wMonth as u64) << 36)
        ^ ((st.wDay as u64) << 31)
        ^ ((st.wHour as u64) << 26)
        ^ ((st.wMinute as u64) << 20)
        ^ ((st.wSecond as u64) << 14)
        ^ (st.wMilliseconds as u64);
    let dirty = if let Ok(mut g) = reminders_store().lock() {
        let id = g.iter().map(|r| r.id).max().unwrap_or(0).max(now_id) + 1;
        g.push(CalendarReminder {
            id,
            year: date.year,
            month: date.month,
            day: date.day,
            hour: hour.min(23),
            minute: minute.min(59),
            text: trimmed.to_string(),
            fired: false,
        });
        g.sort_by_key(|r| (r.year, r.month, r.day, r.hour, r.minute, r.id));
        true
    } else {
        false
    };
    if dirty {
        save_reminders_disk();
    }
}

fn remove_reminder_from_store(id: u64) {
    let dirty = if let Ok(mut g) = reminders_store().lock() {
        let before = g.len();
        g.retain(|r| r.id != id);
        g.len() != before
    } else {
        false
    };
    if dirty {
        save_reminders_disk();
    }
}

/// Checks if any unfired reminders are due at the current local date/time (O(N), zero disk I/O unless triggered).
/// Returns `(title, message)` pairs for balloon/toast notifications.
pub fn check_due_reminders(ru: bool) -> Vec<(String, String)> {
    let st = local_time();
    let now_key = (
        i32::from(st.wYear),
        u32::from(st.wMonth),
        u32::from(st.wDay),
        st.wHour as u8,
        st.wMinute as u8,
    );
    let mut fired_msgs = Vec::new();
    let dirty = if let Ok(mut g) = reminders_store().lock() {
        let mut changed = false;
        for r in g.iter_mut() {
            if r.fired {
                continue;
            }
            let r_key = (r.year, r.month, r.day, r.hour, r.minute);
            if r_key <= now_key {
                r.fired = true;
                changed = true;
                let title = if ru {
                    format!("Напоминание · {:02}:{:02}", r.hour, r.minute)
                } else {
                    format!("Reminder · {:02}:{:02}", r.hour, r.minute)
                };
                fired_msgs.push((title, r.text.clone()));
            }
        }
        changed
    } else {
        false
    };
    if dirty {
        save_reminders_disk();
    }
    fired_msgs
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClockAction {
    None,
    Redraw,
    ResizeRedraw,
    FocusResizeRedraw,
    CaptureRedraw,
}

#[derive(Debug, Clone)]
struct ReminderEditor {
    date: CalDate,
    hour: u8,
    minute: u8,
    time_input: TextInputState,
    editing_time: bool,
    input: TextInputState,
    past_time_error: bool,
}

impl ReminderEditor {
    fn sync_time_input(&mut self) {
        self.time_input = TextInputState::new();
        self.time_input.insert_str(&format!("{:02}:{:02}", self.hour, self.minute));
    }

    fn apply_time_input(&mut self) {
        if let Some((h, m)) = parse_time_str(&self.time_input.text) {
            self.hour = h;
            self.minute = m;
        }
        self.sync_time_input();
    }
}

#[derive(Debug, Clone)]
pub struct ClockState {
    pub view_year: i32,
    pub view_month: u32, // 1..=12
    pub hover_x: i32,
    pub hover_y: i32,
    pub month_picker: bool,
    year_input_active: bool,
    year_input: TextInputState,
    pub range_start: Option<CalDate>,
    pub range_end: Option<CalDate>,
    dragging_range: bool,
    editor: Option<ReminderEditor>,
    reminders: Vec<CalendarReminder>,
    copied_flash_until: Option<std::time::Instant>,
}

impl ClockState {
    pub fn new() -> Self {
        let st = local_time();
        Self {
            view_year: i32::from(st.wYear),
            view_month: u32::from(st.wMonth),
            hover_x: -1,
            hover_y: -1,
            month_picker: false,
            year_input_active: false,
            year_input: TextInputState::new(),
            range_start: None,
            range_end: None,
            dragging_range: false,
            editor: None,
            reminders: get_reminders_snapshot(),
            copied_flash_until: None,
        }
    }

    pub fn is_editing_reminder(&self) -> bool {
        self.editor.is_some() || self.year_input_active
    }

    fn begin_year_input(&mut self) {
        self.year_input = TextInputState::new();
        self.year_input.insert_str(&self.view_year.to_string());
        self.year_input.select_all();
        self.year_input_active = true;
    }

    fn commit_year_input(&mut self) {
        if self.year_input_active {
            if let Ok(y) = self.year_input.text.trim().parse::<i32>() {
                self.view_year = y.clamp(1970, 2199);
            }
            self.year_input_active = false;
        }
    }

    pub fn close_overlays(&mut self) -> bool {
        if self.editor.take().is_some() {
            return true;
        }
        if self.year_input_active {
            self.year_input_active = false;
            return true;
        }
        if self.month_picker {
            self.month_picker = false;
            return true;
        }
        if self.range_start.is_some() || self.range_end.is_some() {
            self.range_start = None;
            self.range_end = None;
            return true;
        }
        false
    }

    fn ordered_range(&self) -> Option<(CalDate, CalDate)> {
        let a = self.range_start?;
        let b = self.range_end?;
        if a <= b { Some((a, b)) } else { Some((b, a)) }
    }

    fn reminders_for_date(&self, d: CalDate) -> Vec<&CalendarReminder> {
        self.reminders.iter().filter(|r| r.date() == d).collect()
    }

    pub fn desired_size(&self) -> (i32, i32) {
        let mut h = BASE_H;
        if self.editor.is_some() {
            h += 108;
        } else if self.ordered_range().is_some() {
            h += 68;
        } else if let Some(d) = self.range_start {
            let rem_cnt = self.reminders_for_date(d).len().min(3) as i32;
            h += 44 + rem_cnt * 28;
        } else {
            // Show subtle hint + upcoming reminder count
            let upcoming = self.reminders.iter().filter(|r| !r.fired).count();
            if upcoming > 0 {
                h += 34;
            }
        }
        (FLYOUT_W, h.clamp(BASE_H, 540))
    }

    pub fn render(&self, r: &mut FlyoutRenderer, cfg: &Config, w: i32, h: i32) {
        let pal = r.palette(cfg);
        let ru = cfg.ui_lang == "ru";
        let wf = w as f32;
        let st = local_time();
        let today = CalDate {
            year: i32::from(st.wYear),
            month: u32::from(st.wMonth),
            day: u32::from(st.wDay),
        };

        // Big live clock with seconds
        let time_str = format!("{:02}:{:02}:{:02}", st.wHour, st.wMinute, st.wSecond);
        r.draw_text(&time_str, 20.0, 12.0, wf - 40.0, 44.0, FontKind::Clock, TextAlign::Left, pal.text);

        let wk = iso_week_number(today);
        let date_str = format!(
            "{} · {}",
            format_full_date(today.year, today.month, today.day, u32::from(st.wDayOfWeek), ru),
            if ru { format!("нед. {wk}") } else { format!("W{wk}") }
        );
        r.draw_text(&date_str, 20.0, 56.0, wf - 40.0, 22.0, FontKind::Sm, TextAlign::Left, pal.muted);

        r.draw_line(18.0, 86.0, wf - 18.0, 86.0, 1.0, pal.divider);

        // Month/Year navigation row (clickable title toggles month picker; in month picker, year is editable!)
        if self.month_picker {
            let yx = 16.0;
            let yy = 94.0;
            let yw = 88.0;
            let yr_hov = self.hit(yx, yy, yw, 28.0);
            r.fill_rounded_rect(
                yx,
                yy,
                yw,
                28.0,
                8.0,
                if self.year_input_active {
                    pal.card_active
                } else if yr_hov {
                    pal.card_hover
                } else {
                    pal.card_bg
                },
            );
            if self.year_input_active {
                r.stroke_rounded_rect(yx, yy, yw, 28.0, 8.0, 1.2, pal.accent);
                r.push_clip(yx + 4.0, yy + 2.0, yw - 8.0, 24.0);
                if let Some((s, e)) = self.year_input.selection_range() {
                    let x1 = r.measure_text_x(&self.year_input.text, s, FontKind::BodyBold);
                    let x2 = r.measure_text_x(&self.year_input.text, e, FontKind::BodyBold);
                    r.fill_rounded_rect(
                        yx + 10.0 + x1,
                        yy + 5.0,
                        (x2 - x1).max(2.0),
                        18.0,
                        3.0,
                        pal.accent_soft,
                    );
                }
                r.draw_text(
                    &self.year_input.text,
                    yx + 10.0,
                    yy,
                    yw - 16.0,
                    28.0,
                    FontKind::BodyBold,
                    TextAlign::Left,
                    pal.text,
                );
                if self.year_input.is_caret_visible() {
                    let cx = yx
                        + 10.0
                        + r.measure_text_x(&self.year_input.text, self.year_input.caret, FontKind::BodyBold)
                            .min(yw - 18.0);
                    r.draw_line(cx, yy + 6.0, cx, yy + 22.0, 1.5, pal.accent);
                }
                r.pop_clip();
            } else {
                if yr_hov {
                    r.stroke_rounded_rect(yx, yy, yw, 28.0, 8.0, 1.0, pal.border);
                }
                let yr_lbl = format!("{} ✎", self.view_year);
                r.draw_text(&yr_lbl, yx, yy, yw, 28.0, FontKind::BodyBold, TextAlign::Center, pal.text);
            }

            let close_x = 108.0;
            let close_hov = self.hit(close_x, yy, 32.0, 28.0);
            r.fill_rounded_rect(
                close_x,
                yy,
                32.0,
                28.0,
                8.0,
                if close_hov { pal.card_hover } else { pal.card_bg },
            );
            r.draw_text("▴", close_x, yy, 32.0, 28.0, FontKind::BodyBold, TextAlign::Center, pal.muted);
        } else {
            let hdr_title = format!("{} {} ▾", month_name(self.view_month, ru), self.view_year);
            let hdr_hov = self.hit(16.0, 94.0, wf - 178.0, 28.0);
            if hdr_hov {
                r.fill_rounded_rect(16.0, 94.0, wf - 178.0, 28.0, 8.0, pal.card_hover);
            }
            r.draw_text(&hdr_title, 22.0, 94.0, wf - 186.0, 28.0, FontKind::BodyBold, TextAlign::Left, pal.text);
        }

        let is_current_month = self.view_year == today.year && self.view_month == today.month && !self.month_picker;
        if !is_current_month {
            let today_hov = self.hit(wf - 154.0, 94.0, 64.0, 28.0);
            r.fill_rounded_rect(
                wf - 154.0,
                94.0,
                64.0,
                28.0,
                8.0,
                if today_hov { pal.card_hover } else { pal.card_bg },
            );
            r.draw_text(
                if ru { "Сегодня" } else { "Today" },
                wf - 154.0,
                94.0,
                64.0,
                28.0,
                FontKind::Xs,
                TextAlign::Center,
                pal.accent,
            );
        }

        let prev_hov = self.hit(wf - 84.0, 94.0, 30.0, 28.0);
        r.fill_rounded_rect(
            wf - 84.0,
            94.0,
            30.0,
            28.0,
            8.0,
            if prev_hov { pal.card_hover } else { pal.card_bg },
        );
        r.draw_text(
            if self.month_picker { "◀" } else { "▲" },
            wf - 84.0,
            94.0,
            30.0,
            28.0,
            FontKind::Xs,
            TextAlign::Center,
            pal.text,
        );

        let next_hov = self.hit(wf - 48.0, 94.0, 30.0, 28.0);
        r.fill_rounded_rect(
            wf - 48.0,
            94.0,
            30.0,
            28.0,
            8.0,
            if next_hov { pal.card_hover } else { pal.card_bg },
        );
        r.draw_text(
            if self.month_picker { "▶" } else { "▼" },
            wf - 48.0,
            94.0,
            30.0,
            28.0,
            FontKind::Xs,
            TextAlign::Center,
            pal.text,
        );

        if self.month_picker {
            // 3x4 quick month grid
            let gx = 18.0;
            let gy = 136.0;
            let cw = (wf - 36.0 - 16.0) / 3.0;
            let ch = 48.0;
            for m in 1..=12u32 {
                let col = ((m - 1) % 3) as f32;
                let row = ((m - 1) / 3) as f32;
                let x = gx + col * (cw + 8.0);
                let y = gy + row * (ch + 8.0);
                let is_cur = self.view_year == today.year && m == today.month;
                let is_sel = m == self.view_month;
                let hov = self.hit(x, y, cw, ch);
                let fill = if is_cur {
                    pal.accent
                } else if is_sel {
                    pal.accent_soft
                } else if hov {
                    pal.card_hover
                } else {
                    pal.card_bg
                };
                r.fill_rounded_rect(x, y, cw, ch, 10.0, fill);
                if hov || is_sel {
                    r.stroke_rounded_rect(x, y, cw, ch, 10.0, 1.0, pal.accent);
                }
                let tc = if is_cur {
                    RgbaF::rgb(255, 255, 255, 1.0)
                } else {
                    pal.text
                };
                r.draw_text(month_short(m, ru), x, y, cw, ch, FontKind::BodyBold, TextAlign::Center, tc);
            }
        } else {
            // Weekday headers (Monday-first for RU, Sunday-first for EN)
            let days_hdr: [&str; 7] = if ru {
                ["Пн", "Вт", "Ср", "Чт", "Пт", "Сб", "Вс"]
            } else {
                ["Su", "Mo", "Tu", "We", "Th", "Fr", "Sa"]
            };
            let grid_x = 18.0;
            let cell_w = (wf - 36.0) / 7.0;
            let cell_h = 33.0;
            for (i, label) in days_hdr.iter().enumerate() {
                let is_wknd = if ru { i >= 5 } else { i == 0 || i == 6 };
                r.draw_text(
                    label,
                    grid_x + (i as f32) * cell_w,
                    130.0,
                    cell_w,
                    22.0,
                    FontKind::Xs,
                    TextAlign::Center,
                    if is_wknd { pal.accent } else { pal.muted },
                );
            }

            let cells = build_calendar_cells(self.view_year, self.view_month, ru);
            let grid_y = 154.0;
            let range = self.ordered_range();

            for (idx, cell) in cells.iter().enumerate() {
                let col = (idx % 7) as f32;
                let row = (idx / 7) as f32;
                let cx = grid_x + col * cell_w;
                let cy = grid_y + row * cell_h;
                let cd = CalDate {
                    year: cell.year,
                    month: cell.month,
                    day: cell.day,
                };
                let is_today = cd == today;
                let is_single_sel = range.is_none() && self.range_start == Some(cd);
                let is_range_cap = range.is_some_and(|(a, b)| cd == a || cd == b);
                let is_in_range = range.is_some_and(|(a, b)| cd > a && cd < b);
                let has_rem = self.reminders.iter().any(|rem| rem.date() == cd && !rem.fired);
                let hov = self.hit(cx + 2.0, cy + 2.0, cell_w - 4.0, cell_h - 4.0);

                if is_in_range {
                    r.fill_rounded_rect(cx + 1.0, cy + 3.0, cell_w - 2.0, cell_h - 6.0, 6.0, pal.accent_soft);
                }
                if is_today {
                    r.fill_rounded_rect(cx + 3.0, cy + 2.0, cell_w - 6.0, cell_h - 4.0, 9.0, pal.accent);
                } else if is_range_cap || is_single_sel {
                    r.fill_rounded_rect(cx + 3.0, cy + 2.0, cell_w - 6.0, cell_h - 4.0, 9.0, pal.accent_soft);
                    r.stroke_rounded_rect(cx + 3.0, cy + 2.0, cell_w - 6.0, cell_h - 4.0, 9.0, 1.4, pal.accent);
                } else if hov {
                    r.fill_rounded_rect(cx + 3.0, cy + 2.0, cell_w - 6.0, cell_h - 4.0, 9.0, pal.card_hover);
                    r.stroke_rounded_rect(cx + 3.0, cy + 2.0, cell_w - 6.0, cell_h - 4.0, 9.0, 1.0, pal.border);
                }

                let txt_col = if is_today {
                    RgbaF::rgb(255, 255, 255, 1.0)
                } else if cell.in_month {
                    pal.text
                } else {
                    RgbaF::new(pal.muted.r, pal.muted.g, pal.muted.b, 0.44)
                };
                let d_str = format!("{}", cell.day);
                r.draw_text(
                    &d_str,
                    cx,
                    cy - if has_rem { 2.0 } else { 0.0 },
                    cell_w,
                    cell_h,
                    if is_today || is_range_cap || is_single_sel {
                        FontKind::BodyBold
                    } else {
                        FontKind::Sm
                    },
                    TextAlign::Center,
                    txt_col,
                );
                if has_rem {
                    let dot_col = if is_today {
                        RgbaF::rgb(255, 255, 255, 0.95)
                    } else {
                        pal.accent
                    };
                    r.fill_circle(cx + cell_w * 0.5, cy + cell_h - 5.5, 2.2, dot_col);
                }
            }
        }

        // Bottom interactive panel: Reminder Editor / Range Calculator / Selected Date & Reminders / Upcoming summary
        let panel_y = 358.0f32;
        if let Some(ed) = &self.editor {
            r.draw_line(18.0, panel_y, wf - 18.0, panel_y, 1.0, pal.divider);
            let (title, title_col) = if ed.past_time_error {
                (
                    if ru {
                        "Время уже прошло!".to_string()
                    } else {
                        "Time has already passed!".to_string()
                    },
                    pal.danger,
                )
            } else if ru {
                (format!("Напоминание · {}", ed.date.format_short()), pal.accent)
            } else {
                (format!("Reminder · {}", ed.date.format_short()), pal.accent)
            };
            r.draw_text(&title, 18.0, panel_y + 6.0, wf - 150.0, 22.0, FontKind::Xs, TextAlign::Left, title_col);

            // Time selector [- HH:MM +]
            let tx = wf - 134.0;
            let ty = panel_y + 5.0;
            let minus_hov = self.hit(tx, ty, 24.0, 24.0);
            r.fill_rounded_rect(tx, ty, 24.0, 24.0, 6.0, if minus_hov { pal.card_hover } else { pal.card_bg });
            r.draw_text("−", tx, ty, 24.0, 24.0, FontKind::Sm, TextAlign::Center, pal.text);

            let time_x = tx + 28.0;
            let time_w = 60.0;
            let time_hov = self.hit(time_x, ty, time_w, 24.0);
            r.fill_rounded_rect(
                time_x,
                ty,
                time_w,
                24.0,
                6.0,
                if ed.editing_time {
                    pal.card_active
                } else if time_hov {
                    pal.card_hover
                } else {
                    pal.card_bg
                },
            );
            if ed.editing_time {
                r.stroke_rounded_rect(
                    time_x,
                    ty,
                    time_w,
                    24.0,
                    6.0,
                    1.15,
                    if ed.past_time_error { pal.danger } else { pal.accent },
                );
                r.push_clip(time_x + 4.0, ty + 2.0, time_w - 8.0, 20.0);
                if let Some((s, e)) = ed.time_input.selection_range() {
                    let x1 = r.measure_text_x(&ed.time_input.text, s, FontKind::BodyBold);
                    let x2 = r.measure_text_x(&ed.time_input.text, e, FontKind::BodyBold);
                    r.fill_rounded_rect(
                        time_x + 8.0 + x1,
                        ty + 4.0,
                        (x2 - x1).max(2.0),
                        16.0,
                        3.0,
                        pal.accent_soft,
                    );
                }
                r.draw_text(
                    &ed.time_input.text,
                    time_x + 8.0,
                    ty,
                    time_w - 14.0,
                    24.0,
                    FontKind::BodyBold,
                    TextAlign::Left,
                    pal.text,
                );
                if ed.time_input.is_caret_visible() {
                    let cx = time_x
                        + 8.0
                        + r.measure_text_x(&ed.time_input.text, ed.time_input.caret, FontKind::BodyBold)
                            .min(time_w - 16.0);
                    r.draw_line(cx, ty + 5.0, cx, ty + 19.0, 1.4, pal.accent);
                }
                r.pop_clip();
            } else {
                if ed.past_time_error {
                    r.stroke_rounded_rect(time_x, ty, time_w, 24.0, 6.0, 1.15, pal.danger);
                }
                let time_lbl = format!("{:02}:{:02}", ed.hour, ed.minute);
                r.draw_text(&time_lbl, time_x, ty, time_w, 24.0, FontKind::BodyBold, TextAlign::Center, pal.text);
            }

            let plus_hov = self.hit(tx + 92.0, ty, 24.0, 24.0);
            r.fill_rounded_rect(tx + 92.0, ty, 24.0, 24.0, 6.0, if plus_hov { pal.card_hover } else { pal.card_bg });
            r.draw_text("+", tx + 92.0, ty, 24.0, 24.0, FontKind::Sm, TextAlign::Center, pal.text);

            // Note text input
            let iy = panel_y + 34.0;
            r.fill_rounded_rect(18.0, iy, wf - 36.0, 32.0, 8.0, pal.card_active);
            r.stroke_rounded_rect(
                18.0,
                iy,
                wf - 36.0,
                32.0,
                8.0,
                if !ed.editing_time { 1.15 } else { 0.8 },
                if !ed.editing_time { pal.accent } else { pal.border },
            );
            if ed.input.text.is_empty() {
                r.draw_text(
                    if ru { "Текст напоминания... (Enter — сохранить)" } else { "Reminder text... (Enter to save)" },
                    26.0,
                    iy,
                    wf - 52.0,
                    32.0,
                    FontKind::Xs,
                    TextAlign::Left,
                    pal.muted,
                );
            } else {
                r.push_clip(22.0, iy + 2.0, wf - 44.0, 28.0);
                if !ed.editing_time
                    && let Some((s, e)) = ed.input.selection_range()
                {
                    let x1 = r.measure_text_x(&ed.input.text, s, FontKind::Sm);
                    let x2 = r.measure_text_x(&ed.input.text, e, FontKind::Sm);
                    r.fill_rounded_rect(26.0 + x1, iy + 6.0, (x2 - x1).max(2.0), 20.0, 3.0, pal.accent_soft);
                }
                r.draw_text(&ed.input.text, 26.0, iy, wf - 52.0, 32.0, FontKind::Sm, TextAlign::Left, pal.text);
                r.pop_clip();
            }
            if !ed.editing_time && ed.input.is_caret_visible() {
                let cx = 26.0 + r.measure_text_x(&ed.input.text, ed.input.caret, FontKind::Sm).min(wf - 60.0);
                r.draw_line(cx, iy + 7.0, cx, iy + 25.0, 1.5, pal.accent);
            }

            // Save & Cancel buttons
            let by = panel_y + 72.0;
            let save_hov = self.hit(18.0, by, (wf - 44.0) * 0.55, 28.0);
            r.fill_rounded_rect(
                18.0,
                by,
                (wf - 44.0) * 0.55,
                28.0,
                8.0,
                if save_hov { pal.accent } else { pal.accent_soft },
            );
            r.draw_text(
                if ru { "Сохранить" } else { "Save" },
                18.0,
                by,
                (wf - 44.0) * 0.55,
                28.0,
                FontKind::Xs,
                TextAlign::Center,
                if save_hov { RgbaF::rgb(255, 255, 255, 1.0) } else { pal.text },
            );
            let cx_btn = 18.0 + (wf - 44.0) * 0.55 + 8.0;
            let cw_btn = (wf - 44.0) * 0.45;
            let can_hov = self.hit(cx_btn, by, cw_btn, 28.0);
            r.fill_rounded_rect(cx_btn, by, cw_btn, 28.0, 8.0, if can_hov { pal.card_hover } else { pal.card_bg });
            r.draw_text(
                if ru { "Отмена" } else { "Cancel" },
                cx_btn,
                by,
                cw_btn,
                28.0,
                FontKind::Xs,
                TextAlign::Center,
                pal.muted,
            );
        } else if let Some((a, b)) = self.ordered_range() {
            r.draw_line(18.0, panel_y, wf - 18.0, panel_y, 1.0, pal.divider);
            let days = a.days_between(b);
            let workdays = count_workdays(a, b);
            let summary1 = format_range_line1(a, b, days, workdays, ru);
            let summary2 = format_range_line2(days, ru);

            r.fill_rounded_rect(14.0, panel_y + 8.0, wf - 28.0, 54.0, 10.0, pal.accent_soft);
            r.stroke_rounded_rect(14.0, panel_y + 8.0, wf - 28.0, 54.0, 10.0, 1.0, pal.border);
            r.draw_text(&summary1, 24.0, panel_y + 12.0, wf - 118.0, 20.0, FontKind::BodyBold, TextAlign::Left, pal.text);
            r.draw_text(&summary2, 24.0, panel_y + 34.0, wf - 118.0, 18.0, FontKind::Xs, TextAlign::Left, pal.muted);

            // Copy & Clear buttons
            let cp_x = wf - 88.0;
            let cp_y = panel_y + 21.0;
            let cp_hov = self.hit(cp_x, cp_y, 44.0, 26.0);
            let copied = self.copied_flash_until.is_some_and(|t| t > std::time::Instant::now());
            r.fill_rounded_rect(cp_x, cp_y, 44.0, 26.0, 7.0, if cp_hov { pal.card_hover } else { pal.card_bg });
            r.draw_text(
                if copied { "✓" } else if ru { "Коп." } else { "Copy" },
                cp_x,
                cp_y,
                44.0,
                26.0,
                FontKind::Xs,
                TextAlign::Center,
                if copied { pal.success } else { pal.text },
            );
            let clr_x = wf - 40.0;
            let clr_hov = self.hit(clr_x, cp_y, 24.0, 26.0);
            r.fill_rounded_rect(clr_x, cp_y, 24.0, 26.0, 7.0, if clr_hov { pal.card_hover } else { pal.card_bg });
            r.draw_text("×", clr_x, cp_y, 24.0, 26.0, FontKind::BodyBold, TextAlign::Center, pal.muted);
        } else if let Some(d) = self.range_start {
            r.draw_line(18.0, panel_y, wf - 18.0, panel_y, 1.0, pal.divider);
            let delta = d.to_jdn() - today.to_jdn();
            let rel_lbl = format_relative_day(d, delta, ru);
            r.draw_text(&rel_lbl, 18.0, panel_y + 8.0, wf - 134.0, 24.0, FontKind::Xs, TextAlign::Left, pal.text);

            // "+ Напоминание" button (disabled/hidden for past dates)
            let bx = wf - 116.0;
            let by = panel_y + 7.0;
            if !is_date_in_past(d, today) {
                let b_hov = self.hit(bx, by, 100.0, 26.0);
                r.fill_rounded_rect(bx, by, 100.0, 26.0, 7.0, if b_hov { pal.accent } else { pal.accent_soft });
                r.draw_text(
                    if ru { "+ Напомнить" } else { "+ Remind" },
                    bx,
                    by,
                    100.0,
                    26.0,
                    FontKind::Xs,
                    TextAlign::Center,
                    if b_hov { RgbaF::rgb(255, 255, 255, 1.0) } else { pal.text },
                );
            } else {
                r.draw_text(
                    if ru { "Прошедшая дата" } else { "Past date" },
                    bx - 6.0,
                    by,
                    106.0,
                    26.0,
                    FontKind::Xs,
                    TextAlign::Right,
                    pal.muted,
                );
            }

            let rems = self.reminders_for_date(d);
            for (i, rem) in rems.iter().take(3).enumerate() {
                let ry = panel_y + 38.0 + (i as f32) * 28.0;
                r.fill_rounded_rect(18.0, ry, wf - 36.0, 24.0, 7.0, pal.card_bg);
                let line = format!("{:02}:{:02}  {}", rem.hour, rem.minute, rem.text);
                r.draw_text(&line, 26.0, ry, wf - 76.0, 24.0, FontKind::Xs, TextAlign::Left, pal.text);
                let dx = wf - 42.0;
                let d_hov = self.hit(dx, ry, 22.0, 24.0);
                if d_hov {
                    r.fill_rounded_rect(dx, ry, 22.0, 24.0, 5.0, pal.danger);
                }
                r.draw_text(
                    "×",
                    dx,
                    ry,
                    22.0,
                    24.0,
                    FontKind::Sm,
                    TextAlign::Center,
                    if d_hov { RgbaF::rgb(255, 255, 255, 1.0) } else { pal.muted },
                );
            }
        } else {
            let upcoming = self.reminders.iter().filter(|rem| !rem.fired).count();
            if upcoming > 0 {
                r.draw_line(18.0, panel_y, wf - 18.0, panel_y, 1.0, pal.divider);
                let next_rem = self.reminders.iter().find(|rem| !rem.fired);
                let txt = if let Some(nr) = next_rem {
                    if ru {
                        format!("Ближайшее: {} {:02}:{:02} — {}", nr.date().format_short(), nr.hour, nr.minute, nr.text)
                    } else {
                        format!("Next: {} {:02}:{:02} — {}", nr.date().format_short(), nr.hour, nr.minute, nr.text)
                    }
                } else {
                    String::new()
                };
                r.draw_text(&txt, 18.0, panel_y + 6.0, wf - 36.0, 24.0, FontKind::Xs, TextAlign::Left, pal.muted);
            }
        }
        let _ = h;
    }

    fn hit_calendar_cell(&self, x: f32, y: f32, wf: f32, ru: bool) -> Option<CalDate> {
        let grid_x = 18.0;
        let cell_w = (wf - 36.0) / 7.0;
        let grid_y = 154.0;
        let cell_h = 33.0;
        if x < grid_x || x >= grid_x + cell_w * 7.0 || y < grid_y || y >= grid_y + cell_h * 6.0 {
            return None;
        }
        let col = ((x - grid_x) / cell_w) as usize;
        let row = ((y - grid_y) / cell_h) as usize;
        let idx = row * 7 + col;
        let cells = build_calendar_cells(self.view_year, self.view_month, ru);
        cells.get(idx).map(|c| CalDate {
            year: c.year,
            month: c.month,
            day: c.day,
        })
    }

    pub fn wants_caret_timer(&self) -> bool {
        self.editor.is_some() || self.year_input_active
    }

    pub fn is_over_text_input_at(&self, x: i32, y: i32, w: i32) -> bool {
        let wf = w as f32;
        let xf = x as f32;
        let yf = y as f32;
        if self.month_picker && self.year_input_active && (94.0..=122.0).contains(&yf) && (16.0..=104.0).contains(&xf) {
            return true;
        }
        if self.editor.is_none() {
            return false;
        }
        let panel_y = 358.0f32;
        let tx = wf - 134.0;
        let over_time = xf >= tx + 28.0 && xf <= tx + 88.0 && yf >= panel_y + 5.0 && yf <= panel_y + 29.0;
        let over_note = xf >= 18.0 && xf <= wf - 18.0 && yf >= panel_y + 34.0 && yf <= panel_y + 66.0;
        over_time || over_note
    }

    #[allow(clippy::too_many_arguments)]
    pub fn on_mouse_down(&mut self, x: i32, y: i32, w: i32, right: bool, dbl: bool, shift: bool, ru: bool) -> ClockAction {
        let wf = w as f32;
        let xf = x as f32;
        let yf = y as f32;

        // Navigation row
        if !right && (94.0..=122.0).contains(&yf) {
            if self.month_picker {
                if (16.0..=104.0).contains(&xf) {
                    if !self.year_input_active {
                        self.begin_year_input();
                    } else if dbl {
                        self.year_input.select_all();
                    }
                    return ClockAction::FocusResizeRedraw;
                }
                if (108.0..=140.0).contains(&xf) {
                    self.commit_year_input();
                    self.month_picker = false;
                    return ClockAction::Redraw;
                }
            } else if xf >= 16.0 && xf <= wf - 162.0 {
                self.month_picker = true;
                self.year_input_active = false;
                return ClockAction::Redraw;
            }
            if xf >= wf - 84.0 && xf <= wf - 54.0 {
                self.commit_year_input();
                if self.month_picker {
                    self.view_year = (self.view_year - 1).clamp(1970, 2199);
                } else {
                    self.shift_month(-1);
                }
                return ClockAction::Redraw;
            }
            if xf >= wf - 48.0 && xf <= wf - 18.0 {
                self.commit_year_input();
                if self.month_picker {
                    self.view_year = (self.view_year + 1).clamp(1970, 2199);
                } else {
                    self.shift_month(1);
                }
                return ClockAction::Redraw;
            }
            if xf >= wf - 154.0 && xf <= wf - 90.0 {
                let today = CalDate::today();
                self.view_year = today.year;
                self.view_month = today.month;
                self.year_input_active = false;
                self.month_picker = false;
                return ClockAction::Redraw;
            }
        }

        // Month picker grid clicks
        if self.month_picker && !right {
            self.commit_year_input();
            let gx = 18.0;
            let gy = 136.0;
            let cw = (wf - 36.0 - 16.0) / 3.0;
            let ch = 48.0;
            for m in 1..=12u32 {
                let col = ((m - 1) % 3) as f32;
                let row = ((m - 1) / 3) as f32;
                let cx = gx + col * (cw + 8.0);
                let cy = gy + row * (ch + 8.0);
                if xf >= cx && xf <= cx + cw && yf >= cy && yf <= cy + ch {
                    self.view_month = m;
                    self.month_picker = false;
                    return ClockAction::Redraw;
                }
            }
            return ClockAction::Redraw;
        }

        // Calendar grid clicks:
        // - Left click: select single date (or extend range only when Shift is held or dragging across days)
        // - Right click or double-click: open reminder editor for that date (non-past dates only)
        if let Some(clicked_date) = self.hit_calendar_cell(xf, yf, wf, ru) {
            if right || dbl {
                if self.open_editor_for(clicked_date) {
                    return ClockAction::FocusResizeRedraw;
                }
                self.editor = None;
                self.range_start = Some(clicked_date);
                self.range_end = None;
                return ClockAction::ResizeRedraw;
            }
            self.editor = None;
            if shift
                && let Some(start) = self.range_start
                && start != clicked_date
            {
                self.range_end = Some(clicked_date);
                return ClockAction::ResizeRedraw;
            }
            self.range_start = Some(clicked_date);
            self.range_end = None;
            self.dragging_range = true;
            return ClockAction::CaptureRedraw;
        }

        // Bottom panel clicks
        let panel_y = 358.0f32;
        if let Some(ed) = &mut self.editor {
            let tx = wf - 134.0;
            let ty = panel_y + 5.0;
            let step_min = if shift { 15 } else { 1 };
            if !right && yf >= ty && yf <= ty + 24.0 {
                if xf >= tx && xf <= tx + 24.0 {
                    if ed.editing_time {
                        ed.apply_time_input();
                    }
                    step_time(&mut ed.hour, &mut ed.minute, -step_min);
                    ed.past_time_error = false;
                    ed.sync_time_input();
                    return ClockAction::Redraw;
                }
                if xf >= tx + 28.0 && xf <= tx + 88.0 {
                    if !ed.editing_time {
                        ed.sync_time_input();
                        ed.time_input.select_all();
                        ed.editing_time = true;
                    } else if dbl {
                        ed.time_input.select_all();
                    }
                    ed.past_time_error = false;
                    return ClockAction::FocusResizeRedraw;
                }
                if xf >= tx + 92.0 && xf <= tx + 116.0 {
                    if ed.editing_time {
                        ed.apply_time_input();
                    }
                    step_time(&mut ed.hour, &mut ed.minute, step_min);
                    ed.past_time_error = false;
                    ed.sync_time_input();
                    return ClockAction::Redraw;
                }
            }
            let iy = panel_y + 34.0;
            if !right && xf >= 18.0 && xf <= wf - 18.0 && yf >= iy && yf <= iy + 32.0 {
                if ed.editing_time {
                    ed.apply_time_input();
                    ed.editing_time = false;
                }
                if dbl {
                    ed.input.select_all();
                }
                return ClockAction::FocusResizeRedraw;
            }
            let by = panel_y + 72.0;
            if !right && yf >= by && yf <= by + 28.0 {
                let save_w = (wf - 44.0) * 0.55;
                if xf >= 18.0 && xf <= 18.0 + save_w {
                    if self.commit_editor() {
                        return ClockAction::ResizeRedraw;
                    }
                    return ClockAction::Redraw;
                }
                if xf >= 26.0 + save_w && xf <= wf - 18.0 {
                    self.editor = None;
                    return ClockAction::ResizeRedraw;
                }
            }
            return ClockAction::None;
        }

        if let Some((a, b)) = self.ordered_range() {
            let cp_x = wf - 88.0;
            let cp_y = panel_y + 21.0;
            if !right && yf >= cp_y && yf <= cp_y + 26.0 {
                if xf >= cp_x && xf <= cp_x + 44.0 {
                    let days = a.days_between(b);
                    let work = count_workdays(a, b);
                    let txt = format!(
                        "{} – {}: {} ({})",
                        a.format_short(),
                        b.format_short(),
                        format_range_line1(a, b, days, work, ru),
                        format_range_line2(days, ru),
                    );
                    set_clipboard_text(&txt);
                    self.copied_flash_until = Some(std::time::Instant::now() + std::time::Duration::from_secs(2));
                    return ClockAction::Redraw;
                }
                let clr_x = wf - 40.0;
                if xf >= clr_x && xf <= clr_x + 24.0 {
                    self.range_start = None;
                    self.range_end = None;
                    return ClockAction::ResizeRedraw;
                }
            }
        } else if let Some(d) = self.range_start {
            let bx = wf - 116.0;
            let by = panel_y + 7.0;
            if !right && xf >= bx && xf <= bx + 100.0 && yf >= by && yf <= by + 26.0 {
                if self.open_editor_for(d) {
                    return ClockAction::FocusResizeRedraw;
                }
                return ClockAction::Redraw;
            }
            let rems: Vec<u64> = self.reminders_for_date(d).iter().take(3).map(|r| r.id).collect();
            for (i, id) in rems.into_iter().enumerate() {
                let ry = panel_y + 38.0 + (i as f32) * 28.0;
                let dx = wf - 42.0;
                if !right && xf >= dx && xf <= dx + 22.0 && yf >= ry && yf <= ry + 24.0 {
                    remove_reminder_from_store(id);
                    self.reminders = get_reminders_snapshot();
                    return ClockAction::ResizeRedraw;
                }
            }
        }
        ClockAction::None
    }

    pub fn on_mouse_up(&mut self) -> ClockAction {
        if self.dragging_range {
            self.dragging_range = false;
            return ClockAction::ResizeRedraw;
        }
        ClockAction::None
    }

    pub fn on_wheel(&mut self, delta: i32) {
        if let Some(ed) = &mut self.editor {
            let panel_y = 358.0f32;
            let wf = FLYOUT_W as f32;
            let tx = wf - 134.0;
            let hx = self.hover_x as f32;
            let hy = self.hover_y as f32;
            if hy >= panel_y && hy <= panel_y + 34.0 && hx >= tx - 4.0 && hx <= tx + 120.0 {
                if ed.editing_time {
                    ed.apply_time_input();
                }
                // Scroll on left half of HH:MM adjusts hours ±1; right half adjusts minutes ±1.
                let step = if hx < tx + 58.0 { 60 } else { 1 };
                step_time(&mut ed.hour, &mut ed.minute, if delta > 0 { step } else { -step });
                ed.sync_time_input();
                return;
            }
        }
        if self.month_picker {
            self.commit_year_input();
            self.view_year = (self.view_year + if delta > 0 { -1 } else { 1 }).clamp(1970, 2199);
        } else {
            self.shift_month(if delta > 0 { -1 } else { 1 });
        }
    }

    pub fn on_mouse_move(&mut self, x: i32, y: i32, w: i32, ru: bool) -> bool {
        self.hover_x = x;
        self.hover_y = y;
        if self.dragging_range
            && !self.month_picker
            && let Some(d) = self.hit_calendar_cell(x as f32, y as f32, w as f32, ru)
        {
            if self.range_start != Some(d) {
                self.range_end = Some(d);
            } else {
                self.range_end = None;
            }
        }
        true
    }

    pub fn on_char(&mut self, ch: char) -> bool {
        if ch.is_control() || ch == '\x7f' {
            return false;
        }
        if self.year_input_active {
            if !ch.is_ascii_digit() {
                return false;
            }
            if self.year_input.selection_range().is_none() && self.year_input.char_len() >= 4 {
                return false;
            }
            let mut buf = [0u8; 4];
            let changed = self.year_input.insert_str(ch.encode_utf8(&mut buf));
            if self.year_input.text.len() == 4
                && let Ok(y) = self.year_input.text.parse::<i32>()
                && (1970..=2199).contains(&y)
            {
                self.view_year = y;
            }
            return changed;
        }
        let Some(ed) = &mut self.editor else {
            return false;
        };
        if ed.editing_time {
            if !ch.is_ascii_digit() && !matches!(ch, ':' | '.' | ' ') {
                return false;
            }
            if ed.time_input.selection_range().is_none() && ed.time_input.char_len() >= 5 {
                return false;
            }
            let mut buf = [0u8; 4];
            let changed = ed.time_input.insert_str(ch.encode_utf8(&mut buf));
            if let Some((h, m)) = parse_time_str(&ed.time_input.text) {
                ed.hour = h;
                ed.minute = m;
                ed.past_time_error = false;
            }
            return changed;
        }
        let mut buf = [0u8; 4];
        ed.input.insert_str(ch.encode_utf8(&mut buf))
    }

    pub fn on_key_down(&mut self, vk: u16, ctrl: bool, shift: bool) -> ClockAction {
        const VK_BACK: u16 = 0x08;
        const VK_TAB: u16 = 0x09;
        const VK_RETURN: u16 = 0x0D;
        const VK_END: u16 = 0x23;
        const VK_HOME: u16 = 0x24;
        const VK_LEFT: u16 = 0x25;
        const VK_UP: u16 = 0x26;
        const VK_RIGHT: u16 = 0x27;
        const VK_DOWN: u16 = 0x28;
        const VK_DELETE: u16 = 0x2E;
        const VK_A: u16 = 0x41;
        const VK_C: u16 = 0x43;
        const VK_V: u16 = 0x56;
        const VK_X: u16 = 0x58;

        if self.year_input_active {
            if vk == VK_RETURN {
                self.commit_year_input();
                return ClockAction::Redraw;
            }
            if vk == VK_UP || vk == VK_DOWN {
                if let Ok(y) = self.year_input.text.trim().parse::<i32>() {
                    self.view_year = y.clamp(1970, 2199);
                }
                self.view_year = (self.view_year + if vk == VK_UP { 1 } else { -1 }).clamp(1970, 2199);
                self.year_input = TextInputState::new();
                self.year_input.insert_str(&self.view_year.to_string());
                return ClockAction::Redraw;
            }
            let changed = match vk {
                VK_BACK => self.year_input.backspace(ctrl),
                VK_DELETE => self.year_input.delete(ctrl),
                VK_LEFT => self.year_input.move_left(shift, ctrl),
                VK_RIGHT => self.year_input.move_right(shift, ctrl),
                VK_HOME => self.year_input.move_home(shift),
                VK_END => self.year_input.move_end(shift),
                VK_A if ctrl => self.year_input.select_all(),
                VK_C if ctrl => {
                    let sel = self.year_input.selected_text();
                    if !sel.is_empty() {
                        set_clipboard_text(sel);
                    }
                    false
                }
                VK_X if ctrl => {
                    let sel = self.year_input.selected_text().to_string();
                    if !sel.is_empty() {
                        set_clipboard_text(&sel);
                        self.year_input.delete_selection()
                    } else {
                        false
                    }
                }
                VK_V if ctrl => {
                    if let Some(clip) = get_clipboard_text() {
                        let filtered: String = clip.chars().filter(|c| c.is_ascii_digit()).take(4).collect();
                        if !filtered.is_empty() {
                            self.year_input = TextInputState::new();
                            self.year_input.insert_str(&filtered)
                        } else {
                            false
                        }
                    } else {
                        false
                    }
                }
                _ => false,
            };
            if changed
                && self.year_input.text.len() == 4
                && let Ok(y) = self.year_input.text.parse::<i32>()
                && (1970..=2199).contains(&y)
            {
                self.view_year = y;
            }
            return if changed { ClockAction::Redraw } else { ClockAction::None };
        }

        let Some(ed) = &mut self.editor else {
            return ClockAction::None;
        };
        if vk == VK_TAB {
            if ed.editing_time {
                ed.apply_time_input();
                ed.editing_time = false;
            } else {
                ed.sync_time_input();
                ed.time_input.select_all();
                ed.editing_time = true;
            }
            return ClockAction::Redraw;
        }
        if vk == VK_RETURN {
            if ed.editing_time {
                ed.apply_time_input();
                ed.editing_time = false;
                return ClockAction::Redraw;
            }
            if self.commit_editor() {
                return ClockAction::ResizeRedraw;
            }
            return ClockAction::Redraw;
        }
        if ed.editing_time && (vk == VK_UP || vk == VK_DOWN) {
            ed.apply_time_input();
            let step = if shift { 15 } else { 1 };
            step_time(&mut ed.hour, &mut ed.minute, if vk == VK_UP { step } else { -step });
            ed.past_time_error = false;
            ed.sync_time_input();
            return ClockAction::Redraw;
        }
        let target = if ed.editing_time {
            &mut ed.time_input
        } else {
            &mut ed.input
        };
        let changed = match vk {
            VK_BACK => target.backspace(ctrl),
            VK_DELETE => target.delete(ctrl),
            VK_LEFT => target.move_left(shift, ctrl),
            VK_RIGHT => target.move_right(shift, ctrl),
            VK_HOME => target.move_home(shift),
            VK_END => target.move_end(shift),
            VK_A if ctrl => target.select_all(),
            VK_C if ctrl => {
                let sel = target.selected_text();
                if !sel.is_empty() {
                    set_clipboard_text(sel);
                }
                false
            }
            VK_X if ctrl => {
                let sel = target.selected_text().to_string();
                if !sel.is_empty() {
                    set_clipboard_text(&sel);
                    target.delete_selection()
                } else {
                    false
                }
            }
            VK_V if ctrl => {
                if let Some(clip) = get_clipboard_text() {
                    if ed.editing_time {
                        let filtered: String = clip
                            .chars()
                            .filter(|c| c.is_ascii_digit() || matches!(c, ':' | '.' | ' '))
                            .take(5)
                            .collect();
                        !filtered.is_empty() && target.insert_str(&filtered)
                    } else {
                        target.insert_str(&clip)
                    }
                } else {
                    false
                }
            }
            _ => false,
        };
        if changed && ed.editing_time
            && let Some((h, m)) = parse_time_str(&ed.time_input.text)
        {
            ed.hour = h;
            ed.minute = m;
        }
        if changed { ClockAction::Redraw } else { ClockAction::None }
    }

    fn open_editor_for(&mut self, date: CalDate) -> bool {
        let st = local_time();
        let today = CalDate {
            year: i32::from(st.wYear),
            month: u32::from(st.wMonth),
            day: u32::from(st.wDay),
        };
        if is_date_in_past(date, today) {
            return false;
        }
        let next_min = ((st.wMinute / 15) + 1) * 15;
        let (hour, minute) = if date == today && st.wHour == 23 && next_min >= 60 {
            if st.wMinute >= 59 {
                return false;
            }
            (23u8, 59u8)
        } else if next_min >= 60 {
            (((st.wHour + 1) % 24) as u8, 0u8)
        } else {
            (st.wHour as u8, next_min as u8)
        };
        self.range_start = Some(date);
        self.range_end = None;
        let mut time_input = TextInputState::new();
        time_input.insert_str(&format!("{:02}:{:02}", hour, minute));
        self.editor = Some(ReminderEditor {
            date,
            hour,
            minute,
            time_input,
            editing_time: false,
            input: TextInputState::new(),
            past_time_error: false,
        });
        true
    }

    fn commit_editor(&mut self) -> bool {
        let now = local_time();
        if let Some(ed) = &mut self.editor {
            if ed.editing_time {
                ed.apply_time_input();
            }
            if is_datetime_in_past(ed.date, ed.hour, ed.minute, now) {
                ed.past_time_error = true;
                return false;
            }
        }
        if let Some(ed) = self.editor.take() {
            add_reminder_to_store(ed.date, ed.hour, ed.minute, ed.input.text);
            self.reminders = get_reminders_snapshot();
            return true;
        }
        false
    }

    fn shift_month(&mut self, delta: i32) {
        let total = self.view_year * 12 + (self.view_month as i32 - 1) + delta;
        self.view_year = total.div_euclid(12).clamp(1970, 2199);
        self.view_month = (total.rem_euclid(12) + 1) as u32;
    }

    fn hit(&self, x: f32, y: f32, w: f32, h: f32) -> bool {
        let hx = self.hover_x as f32;
        let hy = self.hover_y as f32;
        hx >= x && hx <= x + w && hy >= y && hy <= y + h
    }
}

fn is_date_in_past(d: CalDate, today: CalDate) -> bool {
    d < today
}

fn is_datetime_in_past(d: CalDate, hour: u8, minute: u8, now: SYSTEMTIME) -> bool {
    let today = CalDate {
        year: i32::from(now.wYear),
        month: u32::from(now.wMonth),
        day: u32::from(now.wDay),
    };
    if d < today {
        return true;
    }
    if d > today {
        return false;
    }
    let target_min = u16::from(hour) * 60 + u16::from(minute);
    let now_min = now.wHour * 60 + now.wMinute;
    target_min <= now_min
}

fn parse_time_str(raw: &str) -> Option<(u8, u8)> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    let (h_str, m_str) = if let Some((a, b)) = s.split_once([':', '.', ' ']) {
        (a.trim(), b.trim())
    } else if s.len() == 4 && s.bytes().all(|b| b.is_ascii_digit()) {
        (&s[..2], &s[2..])
    } else if s.len() == 3 && s.bytes().all(|b| b.is_ascii_digit()) {
        (&s[..1], &s[1..])
    } else {
        return None;
    };
    let h: u8 = h_str.parse().ok()?;
    let m: u8 = m_str.parse().ok()?;
    (h <= 23 && m <= 59).then_some((h, m))
}

fn step_time(hour: &mut u8, minute: &mut u8, delta_min: i32) {
    let total = (i32::from(*hour) * 60 + i32::from(*minute) + delta_min).rem_euclid(24 * 60);
    *hour = (total / 60) as u8;
    *minute = (total % 60) as u8;
}

/// Computes exact calendar difference `(years, months, days)` between ordered dates `a <= b`.
pub fn diff_ymd(a: CalDate, b: CalDate) -> (i32, u32, u32) {
    let (s, e) = if a <= b { (a, b) } else { (b, a) };
    let mut y = e.year - s.year;
    let mut m = e.month as i32 - s.month as i32;
    let mut d = e.day as i32 - s.day as i32;
    if d < 0 {
        m -= 1;
        let (pm_y, pm_m) = if e.month == 1 {
            (e.year - 1, 12)
        } else {
            (e.year, e.month - 1)
        };
        d += days_in_month(pm_y, pm_m) as i32;
    }
    if m < 0 {
        y -= 1;
        m += 12;
    }
    (y.max(0), m.max(0) as u32, d.max(0) as u32)
}

/// Counts weekdays (Mon–Fri) in the half-open interval `(a..=b)` in O(1).
pub fn count_workdays(a: CalDate, b: CalDate) -> i64 {
    let (s, e) = if a <= b { (a, b) } else { (b, a) };
    let total = e.to_jdn() - s.to_jdn();
    if total <= 0 {
        return 0;
    }
    let full_weeks = total / 7;
    let rem = total % 7;
    let mut work = full_weeks * 5;
    let start_dow = s.weekday_sun0();
    for i in 1..=rem {
        let dow = (start_dow + i as u32) % 7;
        if dow != 0 && dow != 6 {
            work += 1;
        }
    }
    work
}

fn format_grouped_i64(n: i64) -> String {
    let s = n.abs().to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().rev().enumerate() {
        if i > 0 && i % 3 == 0 {
            out.push(' ');
        }
        out.push(ch);
    }
    out.chars().rev().collect()
}

fn format_range_line1(a: CalDate, b: CalDate, days: i64, workdays: i64, ru: bool) -> String {
    let (y, m, d) = diff_ymd(a, b);
    let mut ymd = String::new();
    if y > 0 {
        ymd.push_str(&if ru { format!("{y} г. ") } else { format!("{y}y ") });
    }
    if m > 0 {
        ymd.push_str(&if ru { format!("{m} мес. ") } else { format!("{m}m ") });
    }
    if d > 0 || ymd.is_empty() {
        ymd.push_str(&if ru { format!("{d} дн.") } else { format!("{d}d") });
    }
    let ymd = ymd.trim();
    if ru {
        if y > 0 || m > 0 {
            format!("{} дн. ({}) · {} раб.", format_grouped_i64(days), ymd, format_grouped_i64(workdays))
        } else {
            format!("{} дн. · {} раб.", format_grouped_i64(days), format_grouped_i64(workdays))
        }
    } else if y > 0 || m > 0 {
        format!("{} d ({}) · {} work", format_grouped_i64(days), ymd, format_grouped_i64(workdays))
    } else {
        format!("{} days · {} work", format_grouped_i64(days), format_grouped_i64(workdays))
    }
}

fn format_range_line2(days: i64, ru: bool) -> String {
    let hours = days * 24;
    let mins = hours * 60;
    if ru {
        format!("{} ч · {} мин", format_grouped_i64(hours), format_grouped_i64(mins))
    } else {
        format!("{} h · {} min", format_grouped_i64(hours), format_grouped_i64(mins))
    }
}

fn format_relative_day(d: CalDate, delta: i64, ru: bool) -> String {
    if delta == 0 {
        if ru {
            format!("{} · Сегодня", d.format_short())
        } else {
            format!("{} · Today", d.format_short())
        }
    } else if delta > 0 {
        if ru {
            format!("{} · Через {} дн. ({} ч)", d.format_short(), delta, delta * 24)
        } else {
            format!("{} · In {}d ({}h)", d.format_short(), delta, delta * 24)
        }
    } else {
        let abs = -delta;
        if ru {
            format!("{} · {} дн. назад", d.format_short(), abs)
        } else {
            format!("{} · {}d ago", d.format_short(), abs)
        }
    }
}

fn iso_week_number(d: CalDate) -> u32 {
    let dow_mon1 = ((d.weekday_sun0() + 6) % 7) + 1; // 1=Mon..7=Sun
    let thu_jdn = d.to_jdn() + (4 - i64::from(dow_mon1));
    // Approximate Jan 4 of same year (sufficient for ISO week display)
    let jan1 = CalDate { year: d.year, month: 1, day: 1 }.to_jdn();
    let day_of_year = (thu_jdn - jan1).max(0);
    ((day_of_year / 7) + 1).clamp(1, 53) as u32
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CalCell {
    year: i32,
    month: u32,
    day: u32,
    in_month: bool,
}

fn local_time() -> SYSTEMTIME {
    // SAFETY: GetLocalTime writes to a valid stack SYSTEMTIME.
    unsafe { GetLocalTime() }
}

fn is_leap(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

fn days_in_month(year: i32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap(year) {
                29
            } else {
                28
            }
        }
        _ => 30,
    }
}

/// Returns weekday 0 = Sunday .. 6 = Saturday (Sakamoto algorithm).
fn weekday_sun0(year: i32, month: u32, day: u32) -> u32 {
    const T: [i32; 12] = [0, 3, 2, 5, 0, 3, 5, 1, 4, 6, 2, 4];
    let y = if month < 3 { year - 1 } else { year };
    ((y + y / 4 - y / 100 + y / 400 + T[(month - 1) as usize] + day as i32).rem_euclid(7)) as u32
}

fn build_calendar_cells(year: i32, month: u32, monday_first: bool) -> [CalCell; 42] {
    let first_dow = weekday_sun0(year, month, 1);
    let lead = if monday_first {
        (first_dow + 6) % 7
    } else {
        first_dow
    };
    let (prev_y, prev_m) = if month == 1 {
        (year - 1, 12)
    } else {
        (year, month - 1)
    };
    let (next_y, next_m) = if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    };
    let prev_days = days_in_month(prev_y, prev_m);
    let cur_days = days_in_month(year, month);

    let mut out = [CalCell {
        year,
        month,
        day: 1,
        in_month: true,
    }; 42];
    for (i, slot) in out.iter_mut().enumerate() {
        let idx = i as u32;
        if idx < lead {
            *slot = CalCell {
                year: prev_y,
                month: prev_m,
                day: prev_days - (lead - 1 - idx),
                in_month: false,
            };
        } else if idx < lead + cur_days {
            *slot = CalCell {
                year,
                month,
                day: idx - lead + 1,
                in_month: true,
            };
        } else {
            *slot = CalCell {
                year: next_y,
                month: next_m,
                day: idx - lead - cur_days + 1,
                in_month: false,
            };
        }
    }
    out
}

fn month_name(month: u32, ru: bool) -> &'static str {
    const RU: [&str; 12] = [
        "Январь", "Февраль", "Март", "Апрель", "Май", "Июнь", "Июль", "Август", "Сентябрь",
        "Октябрь", "Ноябрь", "Декабрь",
    ];
    const EN: [&str; 12] = [
        "January", "February", "March", "April", "May", "June", "July", "August", "September",
        "October", "November", "December",
    ];
    let idx = month.saturating_sub(1).min(11) as usize;
    if ru { RU[idx] } else { EN[idx] }
}

fn month_short(month: u32, ru: bool) -> &'static str {
    const RU: [&str; 12] = [
        "Янв", "Фев", "Мар", "Апр", "Май", "Июн", "Июл", "Авг", "Сен", "Окт", "Ноя", "Дек",
    ];
    const EN: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let idx = month.saturating_sub(1).min(11) as usize;
    if ru { RU[idx] } else { EN[idx] }
}

fn format_full_date(year: i32, month: u32, day: u32, dow_sun0: u32, ru: bool) -> String {
    const RU_GEN: [&str; 12] = [
        "января", "февраля", "марта", "апреля", "мая", "июня", "июля", "августа", "сентября",
        "октября", "ноября", "декабря",
    ];
    const RU_DOW: [&str; 7] = [
        "Воскресенье", "Понедельник", "Вторник", "Среда", "Четверг", "Пятница", "Суббота",
    ];
    const EN_DOW: [&str; 7] = [
        "Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday",
    ];
    let mi = month.saturating_sub(1).min(11) as usize;
    let di = (dow_sun0 as usize) % 7;
    if ru {
        format!("{}, {} {} {} г.", RU_DOW[di], day, RU_GEN[mi], year)
    } else {
        format!("{}, {} {}, {}", EN_DOW[di], month_name(month, false), day, year)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn december_2026_matches_real_calendar() {
        assert_eq!(weekday_sun0(2026, 12, 26), 6);
        assert_eq!(days_in_month(2026, 12), 31);
        assert_eq!(days_in_month(2024, 2), 29);
        assert_eq!(days_in_month(2026, 2), 28);
        let cells = build_calendar_cells(2026, 12, true);
        assert_eq!((cells[0].month, cells[0].day, cells[0].in_month), (11, 30, false));
        assert_eq!((cells[1].month, cells[1].day, cells[1].in_month), (12, 1, true));
    }

    #[test]
    fn range_diff_and_workdays_are_exact_across_months() {
        let a = CalDate { year: 2026, month: 12, day: 30 };
        let b = CalDate { year: 2027, month: 2, day: 10 };
        assert_eq!(a.days_between(b), 42);
        assert_eq!(diff_ymd(a, b), (0, 1, 11));
        assert_eq!(count_workdays(a, b), 30);
    }

    #[test]
    fn exact_time_parser_and_single_click_date_selection_work() {
        assert_eq!(parse_time_str("18:41"), Some((18, 41)));
        assert_eq!(parse_time_str("1841"), Some((18, 41)));
        assert_eq!(parse_time_str("9:05"), Some((9, 5)));
        assert_eq!(parse_time_str("24:00"), None);
        assert_eq!(parse_time_str("18:60"), None);

        let mut st = ClockState::new();
        st.view_year = 2026;
        st.view_month = 12;
        // Normal click on 18th then normal click on 19th must NOT create a range
        let cell_w = (FLYOUT_W as f32 - 36.0) / 7.0;
        let click_day = |st: &mut ClockState, col: usize, row: usize, shift: bool| {
            let x = (18.0 + (col as f32 + 0.5) * cell_w) as i32;
            let y = (154.0 + (row as f32 + 0.5) * 33.0) as i32;
            st.on_mouse_down(x, y, FLYOUT_W, false, false, shift, true);
            st.on_mouse_up();
        };
        click_day(&mut st, 4, 2, false); // Dec 18, 2026
        assert_eq!(st.range_start, Some(CalDate { year: 2026, month: 12, day: 18 }));
        assert_eq!(st.range_end, None);
        click_day(&mut st, 5, 2, false); // Dec 19, 2026 (plain click switches single date)
        assert_eq!(st.range_start, Some(CalDate { year: 2026, month: 12, day: 19 }));
        assert_eq!(st.range_end, None);
        click_day(&mut st, 6, 2, true); // Shift+click Dec 20 creates range 19..20
        assert_eq!(st.range_end, Some(CalDate { year: 2026, month: 12, day: 20 }));
    }

    #[test]
    fn past_dates_and_times_cannot_create_reminders_and_year_input_jumps_directly() {
        let now = SYSTEMTIME {
            wYear: 2027,
            wMonth: 1,
            wDay: 15,
            wHour: 14,
            wMinute: 30,
            ..Default::default()
        };
        let yesterday = CalDate { year: 2027, month: 1, day: 14 };
        let today = CalDate { year: 2027, month: 1, day: 15 };
        let tomorrow = CalDate { year: 2027, month: 1, day: 16 };
        assert!(is_date_in_past(yesterday, today));
        assert!(!is_date_in_past(today, today));
        assert!(is_datetime_in_past(yesterday, 23, 59, now));
        assert!(is_datetime_in_past(today, 14, 30, now));
        assert!(is_datetime_in_past(today, 10, 0, now));
        assert!(!is_datetime_in_past(today, 14, 31, now));
        assert!(!is_datetime_in_past(tomorrow, 0, 0, now));

        let mut st = ClockState::new();
        // Past date must reject editor opening
        assert!(!st.open_editor_for(CalDate { year: 2000, month: 1, day: 1 }));
        assert!(st.editor.is_none());

        // Direct year input in month_picker
        st.month_picker = true;
        assert_eq!(
            st.on_mouse_down(50, 108, FLYOUT_W, false, false, false, true),
            ClockAction::FocusResizeRedraw
        );
        assert!(st.year_input_active);
        assert!(st.is_editing_reminder());
        assert!(st.wants_caret_timer());
        for ch in "2035".chars() {
            assert!(st.on_char(ch));
        }
        assert_eq!(st.view_year, 2035);
        assert_eq!(st.on_key_down(0x0D, false, false), ClockAction::Redraw);
        assert!(!st.year_input_active);
        assert_eq!(st.view_year, 2035);
    }
}
