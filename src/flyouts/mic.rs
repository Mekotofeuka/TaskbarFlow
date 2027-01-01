use crate::flyout_canvas::{FlyoutRenderer, FontKind, RgbaF, TextAlign, ThemePalette};
use crate::flyouts::volume::{device_friendly_name, draw_slider, snap_volume_and_mute};
use windows::Win32::Media::Audio::Endpoints::{IAudioEndpointVolume, IAudioMeterInformation};
use windows::Win32::Media::Audio::{
    DEVICE_STATE_ACTIVE, IMMDeviceEnumerator, MMDeviceEnumerator, eCapture, eCommunications,
    eConsole,
};
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN,
};
use windows::core::GUID;

// Event-context GUID so Windows/callbacks distinguish our microphone writes from external changes.
const MIC_EVENT_CTX: GUID = GUID::from_u128(0x6c2e_8f41_9a73_4b0d_a5e1_3d9c_71b2_e804);

pub const MIC_STRIP_H: f32 = 54.0;
pub const HOTKEY_MIC_MUTE_ID: i32 = 0x5446_0001; // 'TF' + 1

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedHotkey {
    pub modifiers: u32,
    pub vk: u32,
    pub canonical: String,
}

impl ParsedHotkey {
    pub fn win32_modifiers(&self) -> HOT_KEY_MODIFIERS {
        HOT_KEY_MODIFIERS(self.modifiers | MOD_NOREPEAT.0)
    }
}

/// Parses a user hotkey string like `"Ctrl+Alt+M"`, `"Ctrl+Shift+F9"`, or `"F8"`.
/// Empty string returns `None` (disabled). Requires at least one modifier for letter/digit keys
/// so typing never accidentally triggers a global hotkey; F1..F24 / Pause / ScrollLock may be bare.
pub fn parse_hotkey(raw: &str) -> Option<ParsedHotkey> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    let mut mods: u32 = 0;
    let mut key_token: Option<&str> = None;

    for part in trimmed.split('+') {
        let p = part.trim();
        if p.is_empty() {
            return None;
        }
        match p.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => mods |= MOD_CONTROL.0,
            "alt" => mods |= MOD_ALT.0,
            "shift" => mods |= MOD_SHIFT.0,
            "win" | "super" | "meta" => mods |= MOD_WIN.0,
            _ => {
                if key_token.is_some() {
                    return None;
                }
                key_token = Some(p);
            }
        }
    }

    let key = key_token?;
    let (vk, key_label, bare_allowed) = parse_virtual_key(key)?;
    if mods == 0 && !bare_allowed {
        return None;
    }

    let mut parts: Vec<&str> = Vec::with_capacity(5);
    if (mods & MOD_CONTROL.0) != 0 {
        parts.push("Ctrl");
    }
    if (mods & MOD_ALT.0) != 0 {
        parts.push("Alt");
    }
    if (mods & MOD_SHIFT.0) != 0 {
        parts.push("Shift");
    }
    if (mods & MOD_WIN.0) != 0 {
        parts.push("Win");
    }
    parts.push(&key_label);

    Some(ParsedHotkey {
        modifiers: mods,
        vk,
        canonical: parts.join("+"),
    })
}

pub fn normalize_hotkey_or_empty(raw: &str) -> Result<String, String> {
    let t = raw.trim();
    if t.is_empty() {
        return Ok(String::new());
    }
    parse_hotkey(t)
        .map(|p| p.canonical)
        .ok_or_else(|| {
            "expected empty or hotkey like Ctrl+Alt+M, Ctrl+Shift+M, F9, Pause".to_string()
        })
}

fn parse_virtual_key(token: &str) -> Option<(u32, String, bool)> {
    let upper = token.trim().to_ascii_uppercase();
    if upper.len() == 1 {
        let b = upper.as_bytes()[0];
        if b.is_ascii_uppercase() || b.is_ascii_digit() {
            return Some((u32::from(b), upper, false));
        }
        return None;
    }
    if let Some(rest) = upper.strip_prefix('F')
        && let Ok(n) = rest.parse::<u32>()
        && (1..=24).contains(&n)
    {
        return Some((0x70 + (n - 1), format!("F{n}"), true));
    }
    if let Some(rest) = upper.strip_prefix("NUM")
        && let Ok(n) = rest.parse::<u32>()
        && n <= 9
    {
        return Some((0x60 + n, format!("Num{n}"), false));
    }
    match upper.as_str() {
        "PAUSE" => Some((0x13, "Pause".to_string(), true)),
        "SCROLL" | "SCROLLLOCK" => Some((0x91, "ScrollLock".to_string(), true)),
        "INSERT" | "INS" => Some((0x2D, "Insert".to_string(), true)),
        "HOME" => Some((0x24, "Home".to_string(), false)),
        "END" => Some((0x23, "End".to_string(), false)),
        "PAGEUP" | "PGUP" => Some((0x21, "PageUp".to_string(), false)),
        "PAGEDOWN" | "PGDN" => Some((0x22, "PageDown".to_string(), false)),
        "SPACE" => Some((0x20, "Space".to_string(), false)),
        "TAB" => Some((0x09, "Tab".to_string(), false)),
        _ => None,
    }
}

#[derive(Debug, Clone)]
pub struct MicToggleResult {
    pub muted: bool,
    pub affected_count: usize,
    pub device_model: String,
}

#[derive(Default)]
pub struct MicState {
    pub available: bool,
    pub name: String,
    pub device_count: usize,
    pub volume: f32,
    pub muted: bool,
    pub peak: f32,
    pub smooth_peak: f32,
    default_endpoint: Option<IAudioEndpointVolume>,
    all_endpoints: Vec<IAudioEndpointVolume>,
    meter: Option<IAudioMeterInformation>,
}

impl MicState {
    pub fn refresh(&mut self) {
        let prev_smooth = self.smooth_peak;
        unsafe {
            let Ok(enm): windows::core::Result<IMMDeviceEnumerator> =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
            else {
                self.clear();
                return;
            };

            let default_dev = enm
                .GetDefaultAudioEndpoint(eCapture, eConsole)
                .or_else(|_| enm.GetDefaultAudioEndpoint(eCapture, eCommunications))
                .ok();

            let mut all_eps = Vec::new();
            if let Ok(col) = enm.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE)
                && let Ok(cnt) = col.GetCount()
            {
                for i in 0..cnt {
                    if let Ok(dev) = col.Item(i)
                        && let Ok(ep) = dev.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None)
                    {
                        all_eps.push(ep);
                    }
                }
            }

            let Some(dev) = default_dev else {
                self.clear();
                return;
            };

            let ep = dev.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None).ok();
            let meter = dev.Activate::<IAudioMeterInformation>(CLSCTX_ALL, None).ok();
            let name = device_friendly_name(&dev).unwrap_or_default();

            if let Some(ref ep_ref) = ep {
                self.available = true;
                self.name = name;
                self.device_count = all_eps.len().max(1);
                self.volume = ep_ref.GetMasterVolumeLevelScalar().unwrap_or(1.0);
                self.muted = ep_ref.GetMute().map(|b| b.as_bool()).unwrap_or(false);
                self.smooth_peak = if self.muted { 0.0 } else { prev_smooth };
                self.default_endpoint = ep;
                self.all_endpoints = all_eps;
                self.meter = meter;
            } else {
                self.clear();
            }
        }
    }

    fn clear(&mut self) {
        self.available = false;
        self.name.clear();
        self.device_count = 0;
        self.volume = 0.0;
        self.muted = false;
        self.peak = 0.0;
        self.smooth_peak = 0.0;
        self.default_endpoint = None;
        self.all_endpoints.clear();
        self.meter = None;
    }

    /// Samples live voice peak (~30 Hz while flyout is open; zero work when closed).
    pub fn tick_meter(&mut self) -> bool {
        if !self.available {
            return false;
        }
        let raw = if self.muted {
            0.0
        } else {
            self.meter
                .as_ref()
                .and_then(|m| unsafe { m.GetPeakValue().ok() })
                .unwrap_or(0.0)
                .clamp(0.0, 1.0)
        };
        let next = if raw > self.smooth_peak {
            self.smooth_peak + (raw - self.smooth_peak) * 0.55
        } else {
            (self.smooth_peak * 0.80).max(raw)
        };
        let next = if next < 0.006 { 0.0 } else { next };
        if (next - self.smooth_peak).abs() > 0.004 || (raw == 0.0 && self.smooth_peak > 0.0) {
            self.peak = raw;
            self.smooth_peak = next;
            true
        } else {
            false
        }
    }

    pub fn toggle_mute(&mut self, mute_all: bool) {
        if !self.available {
            return;
        }
        // Re-read real Core Audio state first so hardware headset mute buttons stay in sync.
        let current_muted = self
            .default_endpoint
            .as_ref()
            .and_then(|ep| unsafe { ep.GetMute().ok().map(|b| b.as_bool()) })
            .unwrap_or(self.muted);
        let next_muted = !current_muted;
        self.muted = next_muted;
        if next_muted {
            self.peak = 0.0;
            self.smooth_peak = 0.0;
        }
        unsafe {
            if mute_all && !self.all_endpoints.is_empty() {
                for ep in &self.all_endpoints {
                    let _ = ep.SetMute(next_muted, &MIC_EVENT_CTX);
                }
            } else if let Some(ref ep) = self.default_endpoint {
                let _ = ep.SetMute(next_muted, &MIC_EVENT_CTX);
            }
        }
    }

    pub fn apply_slider(&mut self, raw: f32, mute_all: bool) {
        if !self.available {
            return;
        }
        let (v, muted) = snap_volume_and_mute(raw);
        let mute_changed = self.muted != muted;
        let vol_changed = (self.volume - v).abs() > 1e-4;
        self.volume = v;
        self.muted = muted;
        if !vol_changed && !mute_changed && !muted {
            return;
        }
        unsafe {
            if let Some(ref ep) = self.default_endpoint {
                let _ = ep.SetMasterVolumeLevelScalar(v, &MIC_EVENT_CTX);
                if muted || mute_changed {
                    let _ = ep.SetMute(muted, &MIC_EVENT_CTX);
                }
            }
            if mute_all && (muted || mute_changed) {
                for ep in &self.all_endpoints {
                    let _ = ep.SetMute(muted, &MIC_EVENT_CTX);
                }
            }
        }
    }
}

/// Immediately toggles microphone mute from a global `WM_HOTKEY` without requiring any open flyout.
pub fn toggle_mic_mute_global(mute_all: bool) -> Option<MicToggleResult> {
    unsafe {
        let enm: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
        let default_dev = enm
            .GetDefaultAudioEndpoint(eCapture, eConsole)
            .or_else(|_| enm.GetDefaultAudioEndpoint(eCapture, eCommunications))
            .ok()?;
        let default_ep = default_dev
            .Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None)
            .ok()?;
        let current = default_ep.GetMute().map(|b| b.as_bool()).unwrap_or(false);
        let next = !current;

        let mut affected = 0usize;
        if mute_all {
            if let Ok(col) = enm.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE)
                && let Ok(cnt) = col.GetCount()
            {
                for i in 0..cnt {
                    if let Ok(dev) = col.Item(i)
                        && let Ok(ep) = dev.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None)
                        && ep.SetMute(next, &MIC_EVENT_CTX).is_ok()
                    {
                        affected += 1;
                    }
                }
            }
            if affected == 0 && default_ep.SetMute(next, &MIC_EVENT_CTX).is_ok() {
                affected = 1;
            }
        } else if default_ep.SetMute(next, &MIC_EVENT_CTX).is_ok() {
            affected = 1;
        }

        let default_model = device_friendly_name(&default_dev)
            .map(|n| extract_mic_model(&n))
            .unwrap_or_default();

        if affected > 0 {
            Some(MicToggleResult {
                muted: next,
                affected_count: affected,
                device_model: default_model,
            })
        } else {
            None
        }
    }
}

/// Draws a classic human-recognizable microphone silhouette (capsule + U-cradle + stand),
/// with an unmistakable diagonal red slash when muted.
pub fn draw_mic_glyph(
    r: &FlyoutRenderer,
    cx: f32,
    cy: f32,
    muted: bool,
    color: RgbaF,
    danger: RgbaF,
) {
    let c = if muted { danger } else { color };
    // Capsule head
    r.fill_rounded_rect(cx - 2.6, cy - 7.5, 5.2, 8.8, 2.6, c);
    // U-shaped cradle around lower capsule
    r.draw_line(cx - 5.2, cy - 1.5, cx - 5.2, cy + 1.2, 1.4, c);
    r.draw_line(cx - 5.2, cy + 1.2, cx - 3.3, cy + 3.4, 1.4, c);
    r.draw_line(cx - 3.3, cy + 3.4, cx + 3.3, cy + 3.4, 1.4, c);
    r.draw_line(cx + 3.3, cy + 3.4, cx + 5.2, cy + 1.2, 1.4, c);
    r.draw_line(cx + 5.2, cy + 1.2, cx + 5.2, cy - 1.5, 1.4, c);
    // Stem + base stand
    r.draw_line(cx, cy + 3.4, cx, cy + 6.8, 1.45, c);
    r.draw_line(cx - 3.6, cy + 6.8, cx + 3.6, cy + 6.8, 1.45, c);

    if muted {
        r.draw_line(cx - 7.2, cy - 6.8, cx + 7.2, cy + 6.8, 1.9, danger);
    }
}

#[derive(Debug, Clone)]
pub struct MicStripLayout {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub mute_x: f32,
    pub mute_y: f32,
    pub mute_size: f32,
    pub slider_x: f32,
    pub slider_y: f32,
    pub slider_w: f32,
}

impl MicStripLayout {
    pub fn compute(x: f32, y: f32, w: f32) -> Self {
        Self {
            x,
            y,
            w,
            mute_x: x + 8.0,
            mute_y: y + 20.0,
            mute_size: 28.0,
            slider_x: x + 44.0,
            slider_y: y + 34.0,
            slider_w: (w - 98.0).max(60.0),
        }
    }
}

/// Renders the shared compact microphone card (used in both Volume and Mixer flyouts).
/// Returns tooltip anchor + text when hovering the mic mute button.
#[allow(clippy::too_many_arguments)]
pub fn render_mic_strip(
    r: &FlyoutRenderer,
    mic: &MicState,
    layout: &MicStripLayout,
    hover_x: i32,
    hover_y: i32,
    dragging: bool,
    mute_all: bool,
    hotkey: &str,
    pal: ThemePalette,
    ru: bool,
) -> Option<(f32, f32, String)> {
    let x = layout.x;
    let y = layout.y;
    let w = layout.w;

    r.fill_rounded_rect(x, y, w, MIC_STRIP_H, 11.0, pal.card_bg);
    r.stroke_rounded_rect(
        x,
        y,
        w,
        MIC_STRIP_H,
        11.0,
        1.0,
        if mic.muted {
            RgbaF::new(pal.danger.r, pal.danger.g, pal.danger.b, 0.45)
        } else {
            pal.border
        },
    );

    // Top micro-label: clear "Микрофон · <Model>" so user always knows which mic is targeted
    let title = format_mic_title(&mic.name, mute_all, mic.device_count, ru);

    let hk_clean = hotkey.trim();
    let right_reserve = if hk_clean.is_empty() { 12.0 } else { 96.0 };
    r.draw_text(
        &title,
        x + 12.0,
        y + 3.0,
        (w - right_reserve - 12.0).max(60.0),
        17.0,
        FontKind::Xs,
        TextAlign::Left,
        if mic.muted { pal.danger } else { pal.muted },
    );

    if !hk_clean.is_empty() {
        r.draw_text(
            hk_clean,
            x + w - 92.0,
            y + 3.0,
            82.0,
            17.0,
            FontKind::Xs,
            TextAlign::Right,
            pal.muted,
        );
    }

    // Mute button
    let hx = hover_x as f32;
    let hy = hover_y as f32;
    let mute_hov = hx >= layout.mute_x
        && hx <= layout.mute_x + layout.mute_size
        && hy >= layout.mute_y
        && hy <= layout.mute_y + layout.mute_size;
    if mic.muted || mute_hov {
        r.fill_rounded_rect(
            layout.mute_x,
            layout.mute_y,
            layout.mute_size,
            layout.mute_size,
            7.0,
            if mic.muted {
                RgbaF::new(pal.danger.r, pal.danger.g, pal.danger.b, 0.20)
            } else {
                pal.card_hover
            },
        );
    }
    draw_mic_glyph(
        r,
        layout.mute_x + layout.mute_size * 0.5,
        layout.mute_y + layout.mute_size * 0.5,
        mic.muted,
        pal.text,
        pal.danger,
    );

    // Live voice peak bar right beneath slider
    let clamped_peak = mic.smooth_peak.clamp(0.0, 1.0);
    r.fill_rounded_rect(
        layout.slider_x,
        layout.slider_y + 7.0,
        layout.slider_w,
        2.0,
        1.0,
        RgbaF::new(pal.track_bg.r, pal.track_bg.g, pal.track_bg.b, pal.track_bg.a * 0.45),
    );
    let peak_fill = (layout.slider_w * clamped_peak).max(0.0);
    if peak_fill > 1.0 && !mic.muted {
        let pcol = if clamped_peak > 0.85 {
            pal.danger
        } else {
            pal.success
        };
        r.fill_rounded_rect(
            layout.slider_x,
            layout.slider_y + 7.0,
            peak_fill,
            2.0,
            1.0,
            pcol,
        );
    }

    draw_slider(
        r,
        layout.slider_x,
        layout.slider_y,
        layout.slider_w,
        if mic.muted { 0.0 } else { mic.volume },
        pal,
        dragging,
    );

    let status_text = if mic.muted {
        if ru {
            "Выкл".to_string()
        } else {
            "Muted".to_string()
        }
    } else {
        format!("{}%", (mic.volume * 100.0).round() as i32)
    };
    r.draw_text(
        &status_text,
        x + w - 48.0,
        y + 21.0,
        38.0,
        26.0,
        FontKind::Xs,
        TextAlign::Right,
        if mic.muted { pal.danger } else { pal.muted },
    );

    if mute_hov {
        let base = if mic.muted {
            if ru {
                "Включить микрофон"
            } else {
                "Unmute microphone"
            }
        } else if ru {
            "Выключить микрофон"
        } else {
            "Mute microphone"
        };
        let model = extract_mic_model(&mic.name);
        let tip = match (model.is_empty(), hk_clean.is_empty()) {
            (false, false) => format!("{base}: {model} ({hk_clean})"),
            (false, true) => format!("{base}: {model}"),
            (true, false) => format!("{base} ({hk_clean})"),
            (true, true) => base.to_string(),
        };
        Some((layout.mute_x, layout.mute_y, tip))
    } else {
        None
    }
}

/// Renders a high-contrast floating tooltip pill clamped cleanly inside the flyout window.
pub fn draw_tooltip_pill(
    r: &FlyoutRenderer,
    anchor_x: f32,
    anchor_y: f32,
    anchor_w: f32,
    text: &str,
    win_w: f32,
    pal: ThemePalette,
) {
    let text_w = r
        .measure_text_x(text, text.chars().count(), FontKind::Xs)
        .max(80.0);
    let tip_w = (text_w + 18.0).min(win_w - 20.0);
    let tip_h = 24.0;
    let tip_x = (anchor_x + anchor_w * 0.5 - tip_w * 0.5).clamp(10.0, win_w - tip_w - 10.0);
    let tip_y = if anchor_y - tip_h - 6.0 >= 8.0 {
        anchor_y - tip_h - 6.0
    } else {
        anchor_y + 30.0
    };
    let is_dark = pal.text.r > 0.5;
    let tip_bg = if is_dark {
        RgbaF::new(0.09, 0.11, 0.15, 0.96)
    } else {
        RgbaF::new(0.98, 0.99, 1.0, 0.97)
    };
    r.fill_rounded_rect(tip_x, tip_y, tip_w, tip_h, 7.0, tip_bg);
    r.stroke_rounded_rect(tip_x, tip_y, tip_w, tip_h, 7.0, 1.0, pal.border);
    r.draw_text(
        text,
        tip_x + 6.0,
        tip_y,
        tip_w - 12.0,
        tip_h,
        FontKind::Xs,
        TextAlign::Center,
        pal.text,
    );
}

fn strip_windows_device_index(s: &str) -> &str {
    let trimmed = s.trim();
    let digit_len = trimmed.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digit_len > 0 && trimmed.as_bytes().get(digit_len) == Some(&b'-') {
        let rest = trimmed[digit_len + 1..].trim_start();
        if !rest.is_empty() {
            return rest;
        }
    }
    trimmed
}

fn is_generic_mic_prefix(prefix: &str) -> bool {
    let lower = prefix.trim().to_lowercase();
    matches!(
        lower.as_str(),
        "mic"
            | "microphone"
            | "microphone array"
            | "headset microphone"
            | "internal microphone"
            | "digital microphone"
            | "desktop microphone"
            | "микрофон"
            | "микрофонный массив"
            | "микрофон гарнитуры"
            | "встроенный микрофон"
            | "цифровой микрофон"
    )
}

/// Extracts the recognizable microphone model/hardware name from a Windows Core Audio
/// FriendlyName like `"Microphone (2- FIFINE K669)"` or `"Микрофон (Realtek(R) Audio)"`.
pub fn extract_mic_model(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Some(open_idx) = trimmed.find(" (")
        && trimmed.ends_with(')')
    {
        let prefix = trimmed[..open_idx].trim();
        let inner = strip_windows_device_index(&trimmed[open_idx + 2..trimmed.len() - 1]);
        if is_generic_mic_prefix(prefix) {
            return inner.to_string();
        }
        return trimmed.to_string();
    }
    if is_generic_mic_prefix(trimmed) {
        return String::new();
    }
    strip_windows_device_index(trimmed).to_string()
}

/// Formats the microphone card header so the user always sees both that this is a mic
/// and which specific device is active/muted (e.g. `"Микрофон · FIFINE K669"`).
pub fn format_mic_title(raw_name: &str, mute_all: bool, device_count: usize, ru: bool) -> String {
    let model = extract_mic_model(raw_name);
    if mute_all && device_count > 1 {
        let base = if ru {
            format!("Все микрофоны ({device_count})")
        } else {
            format!("All mics ({device_count})")
        };
        return if model.is_empty() {
            base
        } else {
            format!("{base} · {model}")
        };
    }

    let label = if ru { "Микрофон" } else { "Mic" };
    if model.is_empty() {
        if ru {
            "Микрофон".to_string()
        } else {
            "Microphone".to_string()
        }
    } else {
        format!("{label} · {model}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_hotkey_handles_combos_and_single_function_keys() {
        let p1 = parse_hotkey("ctrl + alt + m").unwrap();
        assert_eq!(p1.vk, b'M' as u32);
        assert_eq!(p1.modifiers, MOD_CONTROL.0 | MOD_ALT.0);
        assert_eq!(p1.canonical, "Ctrl+Alt+M");

        let p2 = parse_hotkey("F9").unwrap();
        assert_eq!(p2.vk, 0x78);
        assert_eq!(p2.modifiers, 0);
        assert_eq!(p2.canonical, "F9");

        let p3 = parse_hotkey("Shift+Pause").unwrap();
        assert_eq!(p3.vk, 0x13);
        assert_eq!(p3.modifiers, MOD_SHIFT.0);
        assert_eq!(p3.canonical, "Shift+Pause");
    }

    #[test]
    fn parse_hotkey_rejects_invalid_and_bare_letters() {
        assert!(parse_hotkey("").is_none());
        assert!(parse_hotkey("M").is_none());
        assert!(parse_hotkey("Ctrl+").is_none());
        assert!(parse_hotkey("Ctrl+Alt").is_none());
        assert!(parse_hotkey("Ctrl+A+B").is_none());
        assert!(parse_hotkey("Ctrl+F25").is_none());
    }

    #[test]
    fn normalize_hotkey_formats_canonically_and_allows_empty() {
        assert_eq!(normalize_hotkey_or_empty("   ").unwrap(), "");
        assert_eq!(
            normalize_hotkey_or_empty("shift+ctrl+m").unwrap(),
            "Ctrl+Shift+M"
        );
        assert!(normalize_hotkey_or_empty("bare_key").is_err());
    }

    #[test]
    fn format_mic_title_preserves_device_model() {
        assert_eq!(
            format_mic_title("Microphone (HyperX QuadCast)", false, 1, true),
            "Микрофон · HyperX QuadCast"
        );
        assert_eq!(
            format_mic_title("Microphone (HyperX QuadCast)", false, 1, false),
            "Mic · HyperX QuadCast"
        );
        assert_eq!(
            format_mic_title("Микрофон (2- Realtek(R) Audio)", false, 1, true),
            "Микрофон · Realtek(R) Audio"
        );
        assert_eq!(
            format_mic_title("Headset Microphone (HyperX Cloud II)", false, 1, true),
            "Микрофон · HyperX Cloud II"
        );
        assert_eq!(
            format_mic_title("Blue Yeti Stereo Microphone", false, 1, true),
            "Микрофон · Blue Yeti Stereo Microphone"
        );
        assert_eq!(
            format_mic_title("CABLE Output (VB-Audio Virtual Cable)", false, 1, true),
            "Микрофон · CABLE Output (VB-Audio Virtual Cable)"
        );
        assert_eq!(format_mic_title("", false, 1, true), "Микрофон");
        assert_eq!(format_mic_title("Microphone", false, 1, false), "Microphone");
        assert_eq!(
            format_mic_title("Microphone (FIFINE K669)", true, 2, true),
            "Все микрофоны (2) · FIFINE K669"
        );
    }
}
