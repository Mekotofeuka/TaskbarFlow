use crate::config::Config;
use crate::flyout_canvas::{FlyoutRenderer, FontKind, RgbaF, TextAlign};
use crate::flyouts::volume::open_shell_uri;
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::Globalization::{
    GetLocaleInfoW, LOCALE_SISO639LANGNAME, LOCALE_SLOCALIZEDCOUNTRYNAME,
    LOCALE_SLOCALIZEDLANGUAGENAME,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    ActivateKeyboardLayout, GetKeyboardLayout, GetKeyboardLayoutList, HKL, KLF_SETFORPROCESS,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, ASFW_ANY, GetForegroundWindow, GetWindowThreadProcessId,
    PostMessageW, SetForegroundWindow, WM_INPUTLANGCHANGEREQUEST,
};

const FLYOUT_W: i32 = 304;
const ROW_H: i32 = 52;

#[derive(Debug, Clone)]
pub struct LanguageItem {
    pub hkl: HKL,
    pub code: String,
    pub name: String,
    pub subtitle: String,
    pub active: bool,
}

#[derive(Debug, Clone)]
pub struct LanguageState {
    pub items: Vec<LanguageItem>,
    pub target_hwnd: HWND,
    pub selected: usize,
    pub hover_x: i32,
    pub hover_y: i32,
}

impl LanguageState {
    pub fn refresh_new(target_hwnd: HWND, ru: bool) -> Self {
        let items = query_keyboard_layouts(target_hwnd, ru);
        let selected = items.iter().position(|it| it.active).unwrap_or(0);
        Self {
            items,
            target_hwnd,
            selected,
            hover_x: -1,
            hover_y: -1,
        }
    }

    pub fn desired_size(&self) -> (i32, i32) {
        let rows = self.items.len().clamp(1, 8) as i32;
        (FLYOUT_W, 52 + rows * ROW_H + 46)
    }

    pub fn render(&self, r: &mut FlyoutRenderer, cfg: &Config, w: i32, h: i32) {
        let pal = r.palette(cfg);
        let ru = cfg.ui_lang == "ru";
        let wf = w as f32;

        // Header
        r.draw_text(
            if ru { "Язык ввода" } else { "Input language" },
            18.0,
            12.0,
            wf - 108.0,
            28.0,
            FontKind::Title,
            TextAlign::Left,
            pal.text,
        );
        r.fill_rounded_rect(wf - 90.0, 15.0, 74.0, 22.0, 7.0, pal.card_bg);
        r.draw_text(
            if ru { "Win+Проб." } else { "Win+Space" },
            wf - 90.0,
            15.0,
            74.0,
            22.0,
            FontKind::Xs,
            TextAlign::Center,
            pal.muted,
        );

        let mut y = 48.0f32;
        for (idx, item) in self.items.iter().take(8).enumerate() {
            let hov = self.hit(14.0, y, wf - 28.0, (ROW_H - 6) as f32);
            let bg = if item.active {
                pal.accent_soft
            } else if hov || idx == self.selected {
                pal.card_hover
            } else {
                pal.card_bg
            };
            r.fill_rounded_rect(14.0, y, wf - 28.0, (ROW_H - 6) as f32, 12.0, bg);
            if item.active {
                r.stroke_rounded_rect(14.0, y, wf - 28.0, (ROW_H - 6) as f32, 12.0, 1.1, pal.accent);
            } else if hov {
                r.stroke_rounded_rect(14.0, y, wf - 28.0, (ROW_H - 6) as f32, 12.0, 1.0, pal.border);
            }

            // Short code badge pill (РУС / ENG)
            let badge_bg = if item.active { pal.accent } else { pal.card_active };
            let badge_fg = if item.active {
                RgbaF::rgb(255, 255, 255, 1.0)
            } else {
                pal.text
            };
            r.fill_rounded_rect(22.0, y + 8.0, 44.0, 30.0, 8.0, badge_bg);
            r.draw_text(&item.code, 22.0, y + 8.0, 44.0, 30.0, FontKind::BodyBold, TextAlign::Center, badge_fg);

            r.draw_text(
                &item.name,
                76.0,
                y + 6.0,
                wf - 122.0,
                20.0,
                FontKind::BodyBold,
                TextAlign::Left,
                pal.text,
            );
            r.draw_text(
                &item.subtitle,
                76.0,
                y + 25.0,
                wf - 122.0,
                16.0,
                FontKind::Xs,
                TextAlign::Left,
                pal.muted,
            );

            if item.active {
                r.fill_circle(wf - 30.0, y + 23.0, 4.5, pal.accent);
            }
            y += ROW_H as f32;
        }

        // Footer button
        let fy = (h - 38) as f32;
        r.draw_line(18.0, fy - 4.0, wf - 18.0, fy - 4.0, 1.0, pal.divider);
        let fh = self.hit(14.0, fy, wf - 28.0, 28.0);
        r.fill_rounded_rect(14.0, fy, wf - 28.0, 28.0, 8.0, if fh { pal.card_hover } else { pal.card_bg });
        r.draw_text(
            if ru { "Параметры языка и клавиатуры" } else { "Language & keyboard settings" },
            14.0,
            fy,
            wf - 28.0,
            28.0,
            FontKind::Xs,
            TextAlign::Center,
            pal.text,
        );
    }

    pub fn on_mouse_move(&mut self, x: i32, y: i32) {
        self.hover_x = x;
        self.hover_y = y;
    }

    pub fn move_selection(&mut self, delta: i32) -> bool {
        if self.items.is_empty() {
            return false;
        }
        let n = self.items.len() as i32;
        self.selected = (self.selected as i32 + delta).rem_euclid(n) as usize;
        true
    }

    pub fn activate_selected(&self) -> bool {
        if let Some(item) = self.items.get(self.selected) {
            apply_keyboard_layout(self.target_hwnd, item.hkl);
            return true;
        }
        false
    }

    pub fn on_mouse_down(&mut self, x: i32, y: i32, w: i32, h: i32) -> bool {
        let wf = w as f32;
        let xf = x as f32;
        let yf = y as f32;

        // Footer button
        let fy = (h - 38) as f32;
        if yf >= fy && yf <= fy + 28.0 && xf >= 14.0 && xf <= wf - 14.0 {
            open_shell_uri("ms-settings:regionlanguage");
            return true;
        }

        // Layout rows
        for (idx, item) in self.items.iter().take(8).enumerate() {
            let ry = 48.0 + (idx as f32) * (ROW_H as f32);
            if xf >= 14.0 && xf <= wf - 14.0 && yf >= ry && yf <= ry + (ROW_H - 6) as f32 {
                apply_keyboard_layout(self.target_hwnd, item.hkl);
                return true;
            }
        }
        false
    }

    fn hit(&self, x: f32, y: f32, w: f32, h: f32) -> bool {
        let hx = self.hover_x as f32;
        let hy = self.hover_y as f32;
        hx >= x && hx <= x + w && hy >= y && hy <= y + h
    }
}

fn query_keyboard_layouts(target_hwnd: HWND, ru: bool) -> Vec<LanguageItem> {
    unsafe {
        let count = GetKeyboardLayoutList(None);
        if count <= 0 {
            return Vec::new();
        }
        let mut list = vec![HKL::default(); count as usize];
        let got = GetKeyboardLayoutList(Some(&mut list));
        if got <= 0 {
            return Vec::new();
        }
        list.truncate(got as usize);

        let active_hkl = if !target_hwnd.is_invalid() {
            let tid = GetWindowThreadProcessId(target_hwnd, None);
            if tid != 0 {
                GetKeyboardLayout(tid)
            } else {
                GetKeyboardLayout(0)
            }
        } else {
            GetKeyboardLayout(0)
        };

        let mut items = Vec::with_capacity(list.len());
        for hkl in list {
            let lang_id = (hkl.0 as usize & 0xFFFF) as u32;
            let (code, name, subtitle) = describe_lang_id(lang_id, ru);
            items.push(LanguageItem {
                hkl,
                code,
                name,
                subtitle,
                active: hkl == active_hkl,
            });
        }
        items
    }
}

fn describe_lang_id(lang_id: u32, ru: bool) -> (String, String, String) {
    let primary = lang_id & 0x3FF;
    let loc_lang = locale_str(lang_id, LOCALE_SLOCALIZEDLANGUAGENAME);
    let loc_country = locale_str(lang_id, LOCALE_SLOCALIZEDCOUNTRYNAME);
    let iso = locale_str(lang_id, LOCALE_SISO639LANGNAME).to_uppercase();

    let code = match primary {
        0x19 => if ru { "РУС".to_string() } else { "RUS".to_string() },
        0x09 => "ENG".to_string(),
        0x22 => if ru { "УКР".to_string() } else { "UKR".to_string() },
        0x07 => "DEU".to_string(),
        0x0C => "FRA".to_string(),
        0x11 => "JPN".to_string(),
        0x04 => "ZHO".to_string(),
        _ if !iso.is_empty() => iso.chars().take(3).collect(),
        _ => format!("{:04X}", lang_id),
    };

    let name = if !loc_lang.is_empty() {
        capitalize_first(&loc_lang)
    } else {
        match primary {
            0x19 => if ru { "Русский" } else { "Russian" }.to_string(),
            0x09 => if ru { "Английский" } else { "English" }.to_string(),
            _ => code.clone(),
        }
    };

    let subtitle = if !loc_country.is_empty() {
        loc_country
    } else if primary == 0x09 {
        if ru { "США · QWERTY" } else { "United States · QWERTY" }.to_string()
    } else if primary == 0x19 {
        if ru { "Россия · ЙЦУКЕН" } else { "Russia · Standard" }.to_string()
    } else {
        format!("0x{:04X}", lang_id)
    };

    (code, name, subtitle)
}

fn locale_str(lcid: u32, lctype: u32) -> String {
    let mut buf = [0u16; 128];
    unsafe {
        let len = GetLocaleInfoW(lcid, lctype, Some(&mut buf));
        if len > 1 {
            String::from_utf16_lossy(&buf[..(len as usize - 1)])
        } else {
            String::new()
        }
    }
}

fn capitalize_first(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) => c.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

fn apply_keyboard_layout(target_hwnd: HWND, hkl: HKL) {
    unsafe {
        let dst = if !target_hwnd.is_invalid() {
            target_hwnd
        } else {
            GetForegroundWindow()
        };
        if !dst.is_invalid() {
            let _ = AllowSetForegroundWindow(ASFW_ANY);
            let _ = SetForegroundWindow(dst);
            let _ = PostMessageW(
                Some(dst),
                WM_INPUTLANGCHANGEREQUEST,
                WPARAM(0),
                LPARAM(hkl.0 as isize),
            );
        }
        let _ = ActivateKeyboardLayout(hkl, KLF_SETFORPROCESS);
    }
}
