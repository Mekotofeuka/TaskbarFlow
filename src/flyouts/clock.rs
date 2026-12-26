use crate::config::Config;
use crate::flyout_canvas::{FlyoutRenderer, FontKind, TextAlign};
use windows::Win32::Foundation::SYSTEMTIME;
use windows::Win32::System::SystemInformation::GetLocalTime;

const FLYOUT_W: i32 = 332;
const FLYOUT_H: i32 = 372;

#[derive(Debug, Clone)]
pub struct ClockState {
    pub view_year: i32,
    pub view_month: u32, // 1..=12
    pub hover_x: i32,
    pub hover_y: i32,
}

impl ClockState {
    pub fn new() -> Self {
        let st = local_time();
        Self {
            view_year: i32::from(st.wYear),
            view_month: u32::from(st.wMonth),
            hover_x: -1,
            hover_y: -1,
        }
    }

    pub fn desired_size(&self) -> (i32, i32) {
        (FLYOUT_W, FLYOUT_H)
    }

    pub fn render(&self, r: &mut FlyoutRenderer, cfg: &Config, w: i32, h: i32) {
        let pal = r.palette(cfg);
        let ru = cfg.ui_lang == "ru";
        let wf = w as f32;
        let st = local_time();

        // Big live clock with seconds
        let time_str = format!("{:02}:{:02}:{:02}", st.wHour, st.wMinute, st.wSecond);
        r.draw_text(&time_str, 20.0, 14.0, wf - 40.0, 44.0, FontKind::Clock, TextAlign::Left, pal.text);

        let date_str = format_full_date(
            i32::from(st.wYear),
            u32::from(st.wMonth),
            u32::from(st.wDay),
            u32::from(st.wDayOfWeek),
            ru,
        );
        r.draw_text(&date_str, 20.0, 58.0, wf - 40.0, 22.0, FontKind::Sm, TextAlign::Left, pal.muted);

        r.draw_line(18.0, 88.0, wf - 18.0, 88.0, 1.0, pal.divider);

        // Month navigation row
        let month_title = format!("{} {}", month_name(self.view_month, ru), self.view_year);
        r.draw_text(&month_title, 20.0, 98.0, wf - 120.0, 28.0, FontKind::BodyBold, TextAlign::Left, pal.text);

        let is_current_month =
            self.view_year == i32::from(st.wYear) && self.view_month == u32::from(st.wMonth);
        if !is_current_month {
            let today_hov = self.hit(wf - 152.0, 98.0, 62.0, 28.0);
            r.fill_rounded_rect(
                wf - 152.0,
                98.0,
                62.0,
                28.0,
                8.0,
                if today_hov { pal.card_hover } else { pal.card_bg },
            );
            r.draw_text(
                if ru { "Сегодня" } else { "Today" },
                wf - 152.0,
                98.0,
                62.0,
                28.0,
                FontKind::Xs,
                TextAlign::Center,
                pal.accent,
            );
        }

        let prev_hov = self.hit(wf - 82.0, 98.0, 30.0, 28.0);
        r.fill_rounded_rect(
            wf - 82.0,
            98.0,
            30.0,
            28.0,
            8.0,
            if prev_hov { pal.card_hover } else { pal.card_bg },
        );
        r.draw_text("▲", wf - 82.0, 98.0, 30.0, 28.0, FontKind::Xs, TextAlign::Center, pal.text);

        let next_hov = self.hit(wf - 48.0, 98.0, 30.0, 28.0);
        r.fill_rounded_rect(
            wf - 48.0,
            98.0,
            30.0,
            28.0,
            8.0,
            if next_hov { pal.card_hover } else { pal.card_bg },
        );
        r.draw_text("▼", wf - 48.0, 98.0, 30.0, 28.0, FontKind::Xs, TextAlign::Center, pal.text);

        // Weekday headers (Monday-first for RU, Sunday-first for EN)
        let days_hdr: [&str; 7] = if ru {
            ["Пн", "Вт", "Ср", "Чт", "Пт", "Сб", "Вс"]
        } else {
            ["Su", "Mo", "Tu", "We", "Th", "Fr", "Sa"]
        };
        let grid_x = 18.0;
        let cell_w = (wf - 36.0) / 7.0;
        let cell_h = 32.0;
        for (i, label) in days_hdr.iter().enumerate() {
            r.draw_text(
                label,
                grid_x + (i as f32) * cell_w,
                134.0,
                cell_w,
                22.0,
                FontKind::Xs,
                TextAlign::Center,
                pal.muted,
            );
        }

        // Calendar 6x7 day cells
        let cells = build_calendar_cells(self.view_year, self.view_month, ru);
        let today = (i32::from(st.wYear), u32::from(st.wMonth), u32::from(st.wDay));
        let grid_y = 158.0;

        for (idx, cell) in cells.iter().enumerate() {
            let col = (idx % 7) as f32;
            let row = (idx / 7) as f32;
            let cx = grid_x + col * cell_w;
            let cy = grid_y + row * cell_h;
            let is_today = (cell.year, cell.month, cell.day) == today;
            let hov = self.hit(cx + 2.0, cy + 2.0, cell_w - 4.0, cell_h - 4.0);

            if is_today {
                r.fill_rounded_rect(cx + 3.0, cy + 2.0, cell_w - 6.0, cell_h - 4.0, 9.0, pal.accent);
            } else if hov {
                r.fill_rounded_rect(cx + 3.0, cy + 2.0, cell_w - 6.0, cell_h - 4.0, 9.0, pal.card_hover);
            }
            let txt_col = if is_today {
                crate::flyout_canvas::RgbaF::rgb(255, 255, 255, 1.0)
            } else if cell.in_month {
                pal.text
            } else {
                crate::flyout_canvas::RgbaF::new(pal.muted.r, pal.muted.g, pal.muted.b, 0.42)
            };
            let d_str = format!("{}", cell.day);
            r.draw_text(
                &d_str,
                cx,
                cy,
                cell_w,
                cell_h,
                if is_today { FontKind::BodyBold } else { FontKind::Sm },
                TextAlign::Center,
                txt_col,
            );
        }

        // Footer quick link to Windows date/time settings
        let fy = (h - 32) as f32;
        let _ = fy;
    }

    pub fn on_mouse_down(&mut self, x: i32, y: i32, w: i32) -> bool {
        let wf = w as f32;
        let xf = x as f32;
        let yf = y as f32;
        if yf >= 98.0 && yf <= 126.0 {
            if xf >= wf - 82.0 && xf <= wf - 52.0 {
                self.shift_month(-1);
                return true;
            }
            if xf >= wf - 48.0 && xf <= wf - 18.0 {
                self.shift_month(1);
                return true;
            }
            if xf >= wf - 152.0 && xf <= wf - 90.0 {
                let st = local_time();
                self.view_year = i32::from(st.wYear);
                self.view_month = u32::from(st.wMonth);
                return true;
            }
        }
        false
    }

    pub fn on_wheel(&mut self, delta: i32) {
        self.shift_month(if delta > 0 { -1 } else { 1 });
    }

    pub fn on_mouse_move(&mut self, x: i32, y: i32) {
        self.hover_x = x;
        self.hover_y = y;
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
        // 2026-12-26 is Saturday (6).
        assert_eq!(weekday_sun0(2026, 12, 26), 6);
        assert_eq!(days_in_month(2026, 12), 31);
        assert_eq!(days_in_month(2024, 2), 29);
        assert_eq!(days_in_month(2026, 2), 28);
        let cells = build_calendar_cells(2026, 12, true);
        // Dec 1, 2026 is Tuesday -> Monday-first puts Nov 30 at index 0, Dec 1 at index 1.
        assert_eq!((cells[0].month, cells[0].day, cells[0].in_month), (11, 30, false));
        assert_eq!((cells[1].month, cells[1].day, cells[1].in_month), (12, 1, true));
    }
}
