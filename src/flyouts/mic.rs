use crate::flyout_canvas::{FlyoutRenderer, FontKind, RgbaF, TextAlign, ThemePalette};
use crate::flyouts::volume::{device_friendly_name, draw_slider, snap_volume_and_mute};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use windows::Win32::Media::Audio::Endpoints::{IAudioEndpointVolume, IAudioMeterInformation};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, DEVICE_STATE_ACTIVE, IAudioCaptureClient,
    IAudioClient, IAudioRenderClient, IMMDeviceEnumerator, MMDeviceEnumerator, WAVEFORMATEX,
    eCapture, eCommunications, eConsole, eMultimedia, eRender,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize,
};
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

/// Maps a linear Core Audio peak (`0.0..=1.0`) onto a human-readable dBFS bar (`0.0..=1.0`)
/// spanning `-50 dB..0 dB` (matching OBS / Discord voice meters).
/// Normal speech (`-24..-12 dBFS`, linear `0.06..0.25`) reads cleanly at `52%..76%`.
pub fn linear_peak_to_meter(raw: f32) -> f32 {
    // 10^(-50/20) = 0.0031622777
    if !raw.is_finite() || raw <= 0.003_162_3 {
        return 0.0;
    }
    let db = 20.0 * raw.min(1.0).log10();
    ((db + 50.0) / 50.0).clamp(0.0, 1.0)
}

/// Self-monitoring WASAPI loopback: captures the default microphone and plays it back to the
/// default speakers/headphones with low latency (~20-30 ms) while active.
/// Automatically stops and releases all audio resources on `Drop` (e.g. when closing the flyout).
struct MicMonitor {
    stop: Arc<AtomicBool>,
    running: Arc<AtomicBool>,
    peak_bits: Arc<AtomicU32>,
    handle: Option<JoinHandle<()>>,
}

impl MicMonitor {
    fn start() -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let running = Arc::new(AtomicBool::new(true));
        let peak_bits = Arc::new(AtomicU32::new(0));
        let stop_w = Arc::clone(&stop);
        let run_w = Arc::clone(&running);
        let peak_w = Arc::clone(&peak_bits);
        let handle = thread::Builder::new()
            .name("tf-mic-listen".into())
            .spawn(move || {
                run_mic_monitor_loop(&stop_w, &peak_w);
                run_w.store(false, Ordering::Release);
            })
            .ok();
        if handle.is_none() {
            running.store(false, Ordering::Release);
        }
        Self {
            stop,
            running,
            peak_bits,
            handle,
        }
    }

    fn is_running(&self) -> bool {
        self.running.load(Ordering::Acquire) && !self.stop.load(Ordering::Relaxed)
    }

    fn take_peak(&self) -> f32 {
        f32::from_bits(self.peak_bits.swap(0, Ordering::Relaxed))
    }
}

impl Drop for MicMonitor {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.handle.take();
    }
}

struct CoMemGuard(*mut WAVEFORMATEX);
impl Drop for CoMemGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CoTaskMemFree(Some(self.0 as *const std::ffi::c_void)) };
        }
    }
}

#[derive(Clone, Copy)]
enum SampleFmt {
    Float32,
    Int16,
    Other,
}

unsafe fn detect_sample_fmt(fmt_ptr: *const WAVEFORMATEX) -> SampleFmt {
    let fmt = unsafe { std::ptr::read_unaligned(fmt_ptr) };
    let tag = fmt.wFormatTag;
    let bits = fmt.wBitsPerSample;
    if tag == 3 && bits == 32 {
        return SampleFmt::Float32;
    }
    if tag == 1 && bits == 16 {
        return SampleFmt::Int16;
    }
    // WAVE_FORMAT_EXTENSIBLE (0xFFFE): SubFormat GUID starts at byte offset 24;
    // Data1 == 3 is KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, Data1 == 1 is KSDATAFORMAT_SUBTYPE_PCM.
    if tag == 0xFFFE && fmt.cbSize >= 22 {
        let base = fmt_ptr as *const u8;
        let data1 = unsafe { std::ptr::read_unaligned(base.add(24) as *const u32) };
        if data1 == 3 && bits == 32 {
            return SampleFmt::Float32;
        }
        if data1 == 1 && bits == 16 {
            return SampleFmt::Int16;
        }
    }
    SampleFmt::Other
}

unsafe fn measure_buffer_peak(data: *const u8, byte_len: usize, sfmt: SampleFmt) -> f32 {
    if data.is_null() || byte_len == 0 {
        return 0.0;
    }
    match sfmt {
        SampleFmt::Float32 => {
            let mut max_v = 0.0f32;
            let count = byte_len / 4;
            for i in 0..count {
                let v = unsafe { std::ptr::read_unaligned((data as *const f32).add(i)) }.abs();
                if v.is_finite() && v > max_v {
                    max_v = v;
                }
            }
            max_v.clamp(0.0, 1.0)
        }
        SampleFmt::Int16 => {
            let mut max_v = 0.0f32;
            let count = byte_len / 2;
            for i in 0..count {
                let s = unsafe { std::ptr::read_unaligned((data as *const i16).add(i)) };
                let v = (f32::from(s) / 32768.0).abs();
                if v > max_v {
                    max_v = v;
                }
            }
            max_v.clamp(0.0, 1.0)
        }
        SampleFmt::Other => 0.0,
    }
}

fn run_mic_monitor_loop(stop: &AtomicBool, peak_bits: &AtomicU32) {
    struct MtaGuard(bool);
    impl Drop for MtaGuard {
        fn drop(&mut self) {
            if self.0 {
                unsafe { CoUninitialize() };
            }
        }
    }
    let init_ok = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() };
    let _mta = MtaGuard(init_ok);

    unsafe {
        let Ok(enm): windows::core::Result<IMMDeviceEnumerator> =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
        else {
            return;
        };
        let Ok(cap_dev) = enm
            .GetDefaultAudioEndpoint(eCapture, eConsole)
            .or_else(|_| enm.GetDefaultAudioEndpoint(eCapture, eCommunications))
        else {
            return;
        };
        let Ok(ren_dev) = enm
            .GetDefaultAudioEndpoint(eRender, eConsole)
            .or_else(|_| enm.GetDefaultAudioEndpoint(eRender, eMultimedia))
        else {
            return;
        };
        let Ok(cap_client) = cap_dev.Activate::<IAudioClient>(CLSCTX_ALL, None) else {
            return;
        };
        let Ok(ren_client) = ren_dev.Activate::<IAudioClient>(CLSCTX_ALL, None) else {
            return;
        };
        let Ok(fmt_ptr) = cap_client.GetMixFormat() else {
            return;
        };
        let _fmt_guard = CoMemGuard(fmt_ptr);
        let fmt = std::ptr::read_unaligned(fmt_ptr);
        let block_align = usize::from(fmt.nBlockAlign.max(1));
        let sfmt = detect_sample_fmt(fmt_ptr);

        // 30 ms capture buffer, 50 ms auto-converted render buffer (handles mono->stereo and sample-rate match natively).
        if cap_client
            .Initialize(AUDCLNT_SHAREMODE_SHARED, 0, 300_000, 0, fmt_ptr, None)
            .is_err()
        {
            return;
        }
        let ren_flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        if ren_client
            .Initialize(AUDCLNT_SHAREMODE_SHARED, ren_flags, 500_000, 0, fmt_ptr, None)
            .is_err()
        {
            return;
        }

        let Ok(cap_svc) = cap_client.GetService::<IAudioCaptureClient>() else {
            return;
        };
        let Ok(ren_svc) = ren_client.GetService::<IAudioRenderClient>() else {
            return;
        };
        let Ok(ren_buf_frames) = ren_client.GetBufferSize() else {
            return;
        };
        if cap_client.Start().is_err() || ren_client.Start().is_err() {
            let _ = cap_client.Stop();
            let _ = ren_client.Stop();
            return;
        }

        let silent_flag = AUDCLNT_BUFFERFLAGS_SILENT.0 as u32;
        while !stop.load(Ordering::Relaxed) {
            loop {
                let pkt = match cap_svc.GetNextPacketSize() {
                    Ok(n) if n > 0 => n,
                    _ => break,
                };
                let mut data_ptr: *mut u8 = std::ptr::null_mut();
                let mut frames: u32 = 0;
                let mut flags: u32 = 0;
                if cap_svc
                    .GetBuffer(&mut data_ptr, &mut frames, &mut flags, None, None)
                    .is_err()
                {
                    break;
                }
                if frames > 0 {
                    let is_silent = (flags & silent_flag) != 0 || data_ptr.is_null();
                    let byte_len = (frames as usize).saturating_mul(block_align);
                    if !is_silent {
                        let p = measure_buffer_peak(data_ptr, byte_len, sfmt);
                        let prev = f32::from_bits(peak_bits.load(Ordering::Relaxed));
                        if p > prev {
                            peak_bits.store(p.to_bits(), Ordering::Relaxed);
                        }
                    }
                    // Anti-drift cap: drop excess packets if render queue exceeds half buffer (~25 ms).
                    if let Ok(padding) = ren_client.GetCurrentPadding()
                        && padding <= ren_buf_frames / 2
                    {
                        let avail = ren_buf_frames.saturating_sub(padding);
                        let write_frames = frames.min(avail);
                        if write_frames > 0
                            && let Ok(dst) = ren_svc.GetBuffer(write_frames)
                        {
                            let copy_bytes = (write_frames as usize).saturating_mul(block_align);
                            if is_silent {
                                std::ptr::write_bytes(dst, 0, copy_bytes);
                            } else {
                                std::ptr::copy_nonoverlapping(data_ptr, dst, copy_bytes);
                            }
                            let _ = ren_svc.ReleaseBuffer(write_frames, 0);
                        }
                    }
                }
                let _ = cap_svc.ReleaseBuffer(frames.max(pkt.min(frames)));
            }
            thread::sleep(Duration::from_millis(8));
        }

        let _ = cap_client.Stop();
        let _ = ren_client.Stop();
    }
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
    meter_zone: u8,
    meter_color: Option<RgbaF>,
    default_endpoint: Option<IAudioEndpointVolume>,
    all_endpoints: Vec<IAudioEndpointVolume>,
    meter: Option<IAudioMeterInformation>,
    monitor: Option<MicMonitor>,
}

const METER_AMBER: RgbaF = RgbaF::new(0.94, 0.66, 0.12, 1.0);

/// Zone transition with hysteresis so voice peaks hovering around a boundary never flicker.
/// Zones: 0 = green (normal), 1 = amber (loud), 2 = red (clipping).
pub fn next_meter_zone(prev: u8, peak: f32) -> u8 {
    match prev {
        2 => {
            if peak < 0.72 {
                0
            } else if peak < 0.86 {
                1
            } else {
                2
            }
        }
        1 => {
            if peak >= 0.94 {
                2
            } else if peak < 0.72 {
                0
            } else {
                1
            }
        }
        _ => {
            if peak >= 0.94 {
                2
            } else if peak >= 0.80 {
                1
            } else {
                0
            }
        }
    }
}

pub fn lerp_rgba(a: RgbaF, b: RgbaF, t: f32) -> RgbaF {
    let f = t.clamp(0.0, 1.0);
    RgbaF::new(
        a.r + (b.r - a.r) * f,
        a.g + (b.g - a.g) * f,
        a.b + (b.b - a.b) * f,
        a.a + (b.a - a.a) * f,
    )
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
                // Keep any active self-monitor thread running seamlessly across periodic refreshes.
                if self.monitor.as_ref().is_some_and(|m| !m.is_running()) {
                    self.monitor = None;
                }
            } else {
                self.clear();
            }
        }
    }

    /// Lightweight live poll of volume & mute on already-open endpoints (no full COM re-enum).
    pub fn poll_levels(&mut self) -> bool {
        let Some(ref ep) = self.default_endpoint else {
            return false;
        };
        unsafe {
            let Ok(vol) = ep.GetMasterVolumeLevelScalar() else {
                return false;
            };
            let Ok(muted) = ep.GetMute().map(|b| b.as_bool()) else {
                return false;
            };
            self.volume = vol;
            self.muted = muted;
            if muted {
                self.smooth_peak = 0.0;
            }
            true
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
        self.meter_zone = 0;
        self.meter_color = None;
        self.default_endpoint = None;
        self.all_endpoints.clear();
        self.meter = None;
        self.monitor = None;
    }

    pub fn is_listening(&self) -> bool {
        self.monitor.as_ref().is_some_and(MicMonitor::is_running)
    }

    pub fn toggle_listen(&mut self) {
        if !self.available {
            self.monitor = None;
            return;
        }
        if self.is_listening() {
            self.monitor = None;
        } else {
            self.monitor = Some(MicMonitor::start());
        }
    }

    pub fn is_meter_active(&self) -> bool {
        self.available && !self.muted && (self.smooth_peak > 0.008 || self.is_listening())
    }

    /// Samples live voice peak (~30-60 Hz while flyout is open; zero work when closed).
    pub fn tick_meter(&mut self) -> bool {
        if !self.available {
            return false;
        }
        if self.monitor.as_ref().is_some_and(|m| !m.is_running()) {
            self.monitor = None;
        }
        let raw = if self.muted {
            0.0
        } else {
            let meter_raw = self
                .meter
                .as_ref()
                .and_then(|m| unsafe { m.GetPeakValue().ok() })
                .unwrap_or(0.0)
                .clamp(0.0, 1.0);
            let mon_raw = self.monitor.as_ref().map_or(0.0, MicMonitor::take_peak);
            meter_raw.max(mon_raw).clamp(0.0, 1.0)
        };
        let level = linear_peak_to_meter(raw);
        let next = if level > self.smooth_peak {
            self.smooth_peak + (level - self.smooth_peak) * 0.48
        } else {
            (self.smooth_peak * 0.87).max(level)
        };
        let next = if next < 0.008 { 0.0 } else { next };

        let next_zone = if self.muted || next <= 0.008 {
            0
        } else {
            next_meter_zone(self.meter_zone, next)
        };
        let zone_changed = next_zone != self.meter_zone;
        self.meter_zone = next_zone;

        // Smooth RGB transition so bar color glides rather than blinking at thresholds.
        let target_col = match next_zone {
            2 => RgbaF::new(0.95, 0.30, 0.34, 1.0),
            1 => METER_AMBER,
            _ => RgbaF::new(0.24, 0.82, 0.48, 1.0),
        };
        let prev_col = self.meter_color.unwrap_or(target_col);
        let blended = lerp_rgba(prev_col, target_col, 0.18);
        let color_moving = (blended.r - prev_col.r).abs() > 0.004
            || (blended.g - prev_col.g).abs() > 0.004
            || (blended.b - prev_col.b).abs() > 0.004;
        self.meter_color = Some(blended);

        if (next - self.smooth_peak).abs() > 0.003
            || (level == 0.0 && self.smooth_peak > 0.0)
            || zone_changed
            || color_moving
        {
            self.peak = level;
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

/// Draws an unmistakable headphones silhouette (headband arc + two earcups) for mic self-monitoring.
pub fn draw_headphones_glyph(r: &FlyoutRenderer, cx: f32, cy: f32, color: RgbaF) {
    let rad = 5.4f32;
    let arc_cy = cy + 0.4;
    let pts: [(f32, f32); 7] = [
        (cx - rad, arc_cy),
        (cx - rad * 0.866, arc_cy - rad * 0.5),
        (cx - rad * 0.5, arc_cy - rad * 0.866),
        (cx, arc_cy - rad),
        (cx + rad * 0.5, arc_cy - rad * 0.866),
        (cx + rad * 0.866, arc_cy - rad * 0.5),
        (cx + rad, arc_cy),
    ];
    for w in pts.windows(2) {
        r.draw_line(w[0].0, w[0].1, w[1].0, w[1].1, 1.45, color);
    }
    // Left and right earcups
    r.fill_rounded_rect(cx - 6.8, cy - 0.3, 2.8, 6.0, 1.4, color);
    r.fill_rounded_rect(cx + 4.0, cy - 0.3, 2.8, 6.0, 1.4, color);
}

#[derive(Debug, Clone)]
pub struct MicStripLayout {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub mute_x: f32,
    pub mute_y: f32,
    pub mute_size: f32,
    pub listen_x: f32,
    pub listen_y: f32,
    pub listen_size: f32,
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
            listen_x: x + 38.0,
            listen_y: y + 21.0,
            listen_size: 26.0,
            slider_x: x + 70.0,
            slider_y: y + 34.0,
            slider_w: (w - 124.0).max(60.0),
        }
    }

    pub fn hit_listen(&self, xf: f32, yf: f32) -> bool {
        xf >= self.listen_x - 2.0
            && xf <= self.listen_x + self.listen_size + 2.0
            && yf >= self.listen_y - 2.0
            && yf <= self.listen_y + self.listen_size + 2.0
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

    // Self-monitoring (listen to mic) button
    let listening = mic.is_listening();
    let listen_hov = hx >= layout.listen_x
        && hx <= layout.listen_x + layout.listen_size
        && hy >= layout.listen_y
        && hy <= layout.listen_y + layout.listen_size;
    if listening || listen_hov {
        r.fill_rounded_rect(
            layout.listen_x,
            layout.listen_y,
            layout.listen_size,
            layout.listen_size,
            7.0,
            if listening {
                RgbaF::new(pal.accent.r, pal.accent.g, pal.accent.b, 0.22)
            } else {
                pal.card_hover
            },
        );
        if listening {
            r.stroke_rounded_rect(
                layout.listen_x,
                layout.listen_y,
                layout.listen_size,
                layout.listen_size,
                7.0,
                1.0,
                RgbaF::new(pal.accent.r, pal.accent.g, pal.accent.b, 0.55),
            );
        }
    }
    draw_headphones_glyph(
        r,
        layout.listen_x + layout.listen_size * 0.5,
        layout.listen_y + layout.listen_size * 0.5,
        if listening {
            pal.accent
        } else if listen_hov {
            pal.text
        } else {
            pal.muted
        },
    );

    // Live voice dBFS level bar right beneath slider (green = normal, amber = loud, red = clipping)
    let clamped_peak = mic.smooth_peak.clamp(0.0, 1.0);
    r.fill_rounded_rect(
        layout.slider_x,
        layout.slider_y + 7.5,
        layout.slider_w,
        3.0,
        1.5,
        RgbaF::new(pal.track_bg.r, pal.track_bg.g, pal.track_bg.b, pal.track_bg.a * 0.50),
    );
    let peak_fill = (layout.slider_w * clamped_peak).max(0.0);
    if peak_fill > 1.5 && !mic.muted {
        let pcol = mic.meter_color.unwrap_or(pal.success);
        r.fill_rounded_rect(
            layout.slider_x,
            layout.slider_y + 7.5,
            peak_fill,
            3.0,
            1.5,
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
    } else if listen_hov {
        let tip = if listening {
            if ru {
                "Остановить прослушивание"
            } else {
                "Stop listening"
            }
        } else if ru {
            "Прослушать себя (проверка громкости)"
        } else {
            "Listen to mic (test volume)"
        };
        Some((layout.listen_x, layout.listen_y, tip.to_string()))
    } else {
        None
    }
}

/// Renders a high-contrast floating tooltip pill clamped cleanly inside the flyout window.
/// Automatically wraps longer explanations onto multiple neat lines.
pub fn draw_tooltip_pill(
    r: &FlyoutRenderer,
    anchor_x: f32,
    anchor_y: f32,
    anchor_w: f32,
    text: &str,
    win_w: f32,
    pal: ThemePalette,
) {
    let max_box_w = (win_w - 20.0).max(120.0);
    let max_inner_w = (max_box_w - 18.0).max(80.0);
    let lines = wrap_tooltip_lines(r, text, max_inner_w);
    let mut widest = 80.0f32;
    for line in &lines {
        widest = widest.max(r.measure_text_x(line, line.chars().count(), FontKind::Xs));
    }
    let tip_w = (widest + 18.0).min(max_box_w);
    let line_h = 15.0f32;
    let tip_h = if lines.len() <= 1 {
        24.0
    } else {
        (lines.len() as f32) * line_h + 10.0
    };
    let tip_x = (anchor_x + anchor_w * 0.5 - tip_w * 0.5).clamp(10.0, win_w - tip_w - 10.0);
    let tip_y = if anchor_y - tip_h - 6.0 >= 8.0 {
        anchor_y - tip_h - 6.0
    } else {
        anchor_y + 28.0
    };
    let is_dark = pal.text.r > 0.5;
    let tip_bg = if is_dark {
        RgbaF::new(0.09, 0.11, 0.15, 0.96)
    } else {
        RgbaF::new(0.98, 0.99, 1.0, 0.97)
    };
    r.fill_rounded_rect(tip_x, tip_y, tip_w, tip_h, 7.0, tip_bg);
    r.stroke_rounded_rect(tip_x, tip_y, tip_w, tip_h, 7.0, 1.0, pal.border);
    if lines.len() <= 1 {
        r.draw_text(
            lines.first().map(String::as_str).unwrap_or(text),
            tip_x + 6.0,
            tip_y,
            tip_w - 12.0,
            tip_h,
            FontKind::Xs,
            TextAlign::Center,
            pal.text,
        );
    } else {
        let mut ly = tip_y + 5.0;
        for line in &lines {
            r.draw_text(
                line,
                tip_x + 9.0,
                ly,
                tip_w - 18.0,
                line_h,
                FontKind::Xs,
                TextAlign::Left,
                pal.text,
            );
            ly += line_h;
        }
    }
}

fn wrap_tooltip_lines(r: &FlyoutRenderer, text: &str, max_w: f32) -> Vec<String> {
    let mut out = Vec::new();
    for raw_line in text.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if r.measure_text_x(trimmed, trimmed.chars().count(), FontKind::Xs) <= max_w {
            out.push(trimmed.to_string());
            continue;
        }
        let mut cur = String::new();
        for word in trimmed.split_whitespace() {
            let candidate = if cur.is_empty() {
                word.to_string()
            } else {
                format!("{cur} {word}")
            };
            if !cur.is_empty()
                && r.measure_text_x(&candidate, candidate.chars().count(), FontKind::Xs) > max_w
            {
                out.push(cur);
                cur = word.to_string();
            } else {
                cur = candidate;
            }
        }
        if !cur.is_empty() {
            out.push(cur);
        }
    }
    if out.is_empty() {
        out.push(text.to_string());
    }
    out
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

    #[test]
    fn linear_peak_to_meter_maps_speech_perceptually() {
        assert_eq!(linear_peak_to_meter(0.0), 0.0);
        assert_eq!(linear_peak_to_meter(0.002), 0.0);
        assert_eq!(linear_peak_to_meter(f32::NAN), 0.0);
        // -24 dBFS (~0.063 linear, quiet speech) should read near half bar (~0.52)
        let quiet = linear_peak_to_meter(0.0631);
        assert!((quiet - 0.52).abs() < 0.02, "quiet={quiet}");
        // -12 dBFS (~0.251 linear, normal speech) should read around 0.76
        let normal = linear_peak_to_meter(0.2512);
        assert!((normal - 0.76).abs() < 0.02, "normal={normal}");
        assert_eq!(linear_peak_to_meter(1.0), 1.0);
        assert_eq!(linear_peak_to_meter(1.5), 1.0);
    }

    #[test]
    fn meter_zone_hysteresis_prevents_boundary_flicker() {
        assert_eq!(next_meter_zone(0, 0.78), 0);
        assert_eq!(next_meter_zone(0, 0.81), 1);
        // Hovering between 0.72 and 0.80 stays in amber instead of bouncing to green.
        assert_eq!(next_meter_zone(1, 0.75), 1);
        assert_eq!(next_meter_zone(1, 0.70), 0);
        // Entering red at >= 0.94 stays red down to 0.86.
        assert_eq!(next_meter_zone(1, 0.95), 2);
        assert_eq!(next_meter_zone(2, 0.88), 2);
        assert_eq!(next_meter_zone(2, 0.84), 1);
        assert_eq!(next_meter_zone(2, 0.65), 0);
    }
}
