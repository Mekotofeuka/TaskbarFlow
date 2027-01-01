//! Native monitor brightness engine (DDC/CI direct, HDR SDR white level, laptop internal LCD,
//! and per-monitor software gamma fallback) plus zero-idle-thread Keep-Awake controller.

use crate::display_mgr;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use windows::Win32::Devices::Display::{
    DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO, DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL,
    DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
    DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_DEVICE_INFO_TYPE,
    DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO, DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EMBEDDED,
    DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INTERNAL, DISPLAYCONFIG_OUTPUT_TECHNOLOGY_LVDS,
    DISPLAYCONFIG_OUTPUT_TECHNOLOGY_UDI_EMBEDDED, DISPLAYCONFIG_PATH_INFO,
    DISPLAYCONFIG_SDR_WHITE_LEVEL, DISPLAYCONFIG_SOURCE_DEVICE_NAME,
    DISPLAYCONFIG_TARGET_DEVICE_NAME, DisplayConfigGetDeviceInfo, DisplayConfigSetDeviceInfo,
    GetDisplayConfigBufferSizes, QDC_ONLY_ACTIVE_PATHS, QueryDisplayConfig,
};
use windows::Win32::Foundation::{
    CloseHandle, GENERIC_READ, GENERIC_WRITE, HANDLE, LPARAM, LUID, RECT, WAIT_OBJECT_0,
};
use windows::Win32::Graphics::Gdi::{
    CreateDCW, DeleteDC, EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFOEXW,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::IO::DeviceIoControl;
use windows::Win32::System::Power::{
    ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, SetThreadExecutionState,
};
use windows::Win32::System::Threading::{CreateEventW, INFINITE, SetEvent, WaitForSingleObject};
use windows::core::{BOOL, PCWSTR};

const DISPLAYCONFIG_DEVICE_INFO_SET_SDR_WHITE_LEVEL: i32 = 12;
const IOCTL_VIDEO_QUERY_DISPLAY_BRIGHTNESS: u32 = 0x0023_0498;
const IOCTL_VIDEO_SET_DISPLAY_BRIGHTNESS: u32 = 0x0023_049C;
const VCP_BRIGHTNESS: u8 = 0x10;
const WORKER_IDLE_TIMEOUT: Duration = Duration::from_secs(8);
/// Minimum interval between consecutive DDC/CI writes to the same monitor (protects MStar/Xiaomi scalers).
const DDC_MIN_WRITE_INTERVAL: Duration = Duration::from_millis(50);
/// Settle delay before read-back check to detect OSD/MPRT-locked brightness.
const DDC_VERIFY_SETTLE: Duration = Duration::from_millis(55);

#[repr(C)]
#[derive(Clone, Copy)]
struct PhysicalMonitor {
    handle: HANDLE,
    description: [u16; 128],
}

#[repr(C)]
struct DisplayConfigSetSdrWhiteLevel {
    header: DISPLAYCONFIG_DEVICE_INFO_HEADER,
    sdr_white_level: u32,
    final_value: u8,
    _pad: [u8; 3],
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct DisplayBrightnessIoctl {
    uc_display_policy: u8,
    uc_ac_brightness: u8,
    uc_dc_brightness: u8,
}

#[link(name = "dxva2")]
unsafe extern "system" {
    fn GetNumberOfPhysicalMonitorsFromHMONITOR(
        hmonitor: HMONITOR,
        pdw_number_of_physical_monitors: *mut u32,
    ) -> i32;
    fn GetPhysicalMonitorsFromHMONITOR(
        hmonitor: HMONITOR,
        dw_physical_monitor_array_size: u32,
        p_physical_monitor_array: *mut PhysicalMonitor,
    ) -> i32;
    fn DestroyPhysicalMonitors(
        dw_physical_monitor_array_size: u32,
        p_physical_monitor_array: *const PhysicalMonitor,
    ) -> i32;
    fn GetMonitorBrightness(
        hmonitor: HANDLE,
        pdw_minimum_brightness: *mut u32,
        pdw_current_brightness: *mut u32,
        pdw_maximum_brightness: *mut u32,
    ) -> i32;
    fn SetMonitorBrightness(hmonitor: HANDLE, dw_new_brightness: u32) -> i32;
    fn GetVCPFeatureAndVCPFeatureReply(
        hmonitor: HANDLE,
        b_vcp_code: u8,
        pvct: *mut u32,
        pdw_current_value: *mut u32,
        pdw_maximum_value: *mut u32,
    ) -> i32;
    fn SetVCPFeature(hmonitor: HANDLE, b_vcp_code: u8, dw_new_value: u32) -> i32;
}

#[link(name = "gdi32")]
unsafe extern "system" {
    fn SetDeviceGammaRamp(hdc: *mut c_void, lp_ramp: *const c_void) -> i32;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BrightnessBackend {
    DdcCi,
    InternalLcd,
    HdrSdr,
    Software,
}

impl BrightnessBackend {
    pub fn badge_label(self, is_ru: bool) -> Option<&'static str> {
        match self {
            Self::DdcCi | Self::InternalLcd => None,
            Self::HdrSdr => Some("HDR"),
            Self::Software => Some(if is_ru { "Программно" } else { "Software" }),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct MonitorBrightnessInfo {
    pub device_name: String,
    pub friendly_name: String,
    pub is_primary: bool,
    pub backend: BrightnessBackend,
    pub brightness: u8,
    pub min_raw: u32,
    pub max_raw: u32,
    pub use_low_level_vcp: bool,
    #[serde(default)]
    pub ddc_locked: bool,
    #[serde(skip)]
    pub adapter_id: LUID,
    #[serde(skip)]
    pub target_id: u32,
    #[serde(skip)]
    pub bounds: RECT,
}

/// Cached last-known monitor snapshots so the Displays flyout opens in <10 ms without blocking
/// on ~60 ms DDC/CI I2C reads, and wheel scrolling has instant baseline values.
fn cached_monitors() -> &'static Mutex<Vec<MonitorBrightnessInfo>> {
    static CACHE: OnceLock<Mutex<Vec<MonitorBrightnessInfo>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(Vec::new()))
}

/// Tracks per-monitor software dimming percentages (40..=100) for fallback displays so Night Light
/// warmth and software dimming compose cleanly without overwriting each other.
fn software_levels() -> &'static Mutex<HashMap<String, u8>> {
    static MAP: OnceLock<Mutex<HashMap<String, u8>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

fn default_display_modes_path() -> PathBuf {
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        PathBuf::from(local)
            .join("TaskbarFlow")
            .join("display_modes.json")
    } else {
        std::env::temp_dir().join("taskbarflow_display_modes.json")
    }
}

fn load_forced_software_file(path: &Path) -> HashSet<String> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Vec<String>>(&raw).ok())
        .map(|v| v.into_iter().filter(|s| !s.trim().is_empty()).collect())
        .unwrap_or_default()
}

fn save_forced_software_file(path: &Path, set: &HashSet<String>) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut list: Vec<String> = set.iter().cloned().collect();
    list.sort();
    if let Ok(json) = serde_json::to_string_pretty(&list) {
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, &json).is_ok()
            && !crate::win32_api::atomic_replace_file(&tmp, path)
        {
            let _ = std::fs::write(path, &json);
            let _ = std::fs::remove_file(&tmp);
        }
    }
}

fn forced_software_devices() -> &'static Mutex<HashSet<String>> {
    static SET: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    SET.get_or_init(|| Mutex::new(load_forced_software_file(&default_display_modes_path())))
}

pub fn is_forced_software(device_name: &str) -> bool {
    forced_software_devices()
        .lock()
        .map(|g| g.contains(device_name))
        .unwrap_or(false)
}

/// Switches a monitor between safe software dimming (0 DDC/CI writes, safe for MPRT/gaming scalers)
/// and hardware DDC/CI. Returns `true` when the monitor is now in software mode.
pub fn toggle_monitor_software_mode(device_name: &str) -> bool {
    let now_sw = if let Ok(mut g) = forced_software_devices().lock() {
        let inserted = if g.contains(device_name) {
            g.remove(device_name);
            false
        } else {
            g.insert(device_name.to_string());
            true
        };
        save_forced_software_file(&default_display_modes_path(), &g);
        inserted
    } else {
        return false;
    };

    if now_sw {
        if let Ok(mut sw) = software_levels().lock() {
            sw.entry(device_name.to_string()).or_insert(100);
        }
        if let Ok(mut g) = cached_monitors().lock()
            && let Some(m) = g.iter_mut().find(|m| m.device_name == device_name)
        {
            m.backend = BrightnessBackend::Software;
            m.brightness = software_levels()
                .lock()
                .ok()
                .and_then(|s| s.get(device_name).copied())
                .unwrap_or(100);
            m.ddc_locked = false;
        }
    } else {
        if let Ok(mut sw) = software_levels().lock() {
            sw.remove(device_name);
        }
        let _ = apply_software_gamma_for_device(device_name, 100);
        invalidate_cache();
    }
    now_sw
}

fn is_ddc_write_rejected(prev_pct: u8, target_pct: u8, readback_pct: u8) -> bool {
    let requested_delta = target_pct.abs_diff(prev_pct);
    if requested_delta < 5 {
        return false;
    }
    readback_pct.abs_diff(prev_pct) <= 1 && readback_pct.abs_diff(target_pct) >= 4
}

fn current_night_light_params() -> &'static Mutex<(bool, u32)> {
    static NL: OnceLock<Mutex<(bool, u32)>> = OnceLock::new();
    NL.get_or_init(|| Mutex::new((false, 45)))
}

pub fn set_night_light_params(enabled: bool, warmth: u32) {
    if let Ok(mut g) = current_night_light_params().lock() {
        *g = (enabled, warmth.min(100));
    }
}

pub fn cached_monitor_list() -> Vec<MonitorBrightnessInfo> {
    cached_monitors()
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default()
}

pub fn invalidate_cache() {
    if let Ok(mut g) = cached_monitors().lock() {
        g.clear();
    }
}

/// Fast non-blocking metadata-only enumeration (no DDC/CI I2C wait) for immediate UI skeleton.
pub fn enumerate_monitors_fast() -> Vec<MonitorBrightnessInfo> {
    let cached = cached_monitor_list();
    let mut cached_by_dev: HashMap<String, MonitorBrightnessInfo> = cached
        .into_iter()
        .map(|m| (m.device_name.clone(), m))
        .collect();

    let mut out = Vec::new();
    let ccd = query_ccd_meta();
    for (dev, is_primary, bounds, _hmon) in enum_hmonitors() {
        if let Some(prev) = cached_by_dev.remove(&dev) {
            out.push(prev);
            continue;
        }
        let meta = ccd.get(&dev);
        let friendly = meta
            .map(|m| m.friendly_name.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| dev.trim_start_matches(r"\\.\").to_string());
        let forced_sw = is_forced_software(&dev);
        let backend = if meta.is_some_and(|m| m.is_internal) {
            BrightnessBackend::InternalLcd
        } else if meta.is_some_and(|m| m.hdr_enabled) {
            BrightnessBackend::HdrSdr
        } else if forced_sw {
            BrightnessBackend::Software
        } else {
            BrightnessBackend::DdcCi
        };
        let initial_pct = if backend == BrightnessBackend::Software {
            software_levels()
                .lock()
                .ok()
                .and_then(|s| s.get(&dev).copied())
                .unwrap_or(100)
        } else {
            75
        };
        out.push(MonitorBrightnessInfo {
            device_name: dev,
            friendly_name: friendly,
            is_primary,
            backend,
            brightness: initial_pct,
            min_raw: 0,
            max_raw: 100,
            use_low_level_vcp: false,
            ddc_locked: false,
            adapter_id: meta.map(|m| m.adapter_id).unwrap_or_default(),
            target_id: meta.map(|m| m.target_id).unwrap_or(0),
            bounds,
        });
    }
    out.sort_by(|a, b| b.is_primary.cmp(&a.is_primary).then_with(|| a.bounds.left.cmp(&b.bounds.left)));
    out
}

/// Full synchronous probe of all active monitors (run on a background thread, ~60 ms per DDC display).
/// Probing skips DDC/CI Capabilities strings completely (fixes hangs/errors like Monitorian #824 and
/// Twinkle Tray #1365) and directly queries brightness.
pub fn probe_all_monitors() -> Vec<MonitorBrightnessInfo> {
    let ccd = query_ccd_meta();
    let sw_map = software_levels()
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();

    let mut out = Vec::new();
    for (dev, is_primary, bounds, hmon) in enum_hmonitors() {
        let meta = ccd.get(&dev);
        let friendly = meta
            .map(|m| m.friendly_name.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| dev.trim_start_matches(r"\\.\").to_string());
        let adapter_id = meta.map(|m| m.adapter_id).unwrap_or_default();
        let target_id = meta.map(|m| m.target_id).unwrap_or(0);

        // 1. Internal laptop panel via \\.\LCD IOCTL
        if meta.is_some_and(|m| m.is_internal)
            && let Some(pct) = read_internal_lcd_brightness()
        {
            out.push(MonitorBrightnessInfo {
                device_name: dev,
                friendly_name: friendly,
                is_primary,
                backend: BrightnessBackend::InternalLcd,
                brightness: pct,
                min_raw: 0,
                max_raw: 100,
                use_low_level_vcp: false,
                ddc_locked: false,
                adapter_id,
                target_id,
                bounds,
            });
            continue;
        }

        // 2. Active HDR display via Windows SDR White Level (same as Monitorian HdrMonitorItem)
        if meta.is_some_and(|m| m.hdr_enabled)
            && let Some(pct) = read_hdr_sdr_brightness(adapter_id, target_id)
        {
            out.push(MonitorBrightnessInfo {
                device_name: dev,
                friendly_name: friendly,
                is_primary,
                backend: BrightnessBackend::HdrSdr,
                brightness: pct,
                min_raw: 0,
                max_raw: 100,
                use_low_level_vcp: false,
                ddc_locked: false,
                adapter_id,
                target_id,
                bounds,
            });
            continue;
        }

        // 3. External monitor via direct DDC/CI (skipped entirely if user enabled safe software mode)
        if !is_forced_software(&dev)
            && let Some((pct, min_raw, max_raw, low_level)) = probe_ddc_brightness(hmon)
        {
            out.push(MonitorBrightnessInfo {
                device_name: dev,
                friendly_name: friendly,
                is_primary,
                backend: BrightnessBackend::DdcCi,
                brightness: pct,
                min_raw,
                max_raw,
                use_low_level_vcp: low_level,
                ddc_locked: false,
                adapter_id,
                target_id,
                bounds,
            });
            continue;
        }

        // 4. Universal software dimming fallback via per-monitor gamma ramp
        let pct = sw_map.get(&dev).copied().unwrap_or(100);
        out.push(MonitorBrightnessInfo {
            device_name: dev,
            friendly_name: friendly,
            is_primary,
            backend: BrightnessBackend::Software,
            brightness: pct,
            min_raw: 0,
            max_raw: 100,
            use_low_level_vcp: false,
            ddc_locked: false,
            adapter_id,
            target_id,
            bounds,
        });
    }

    out.sort_by(|a, b| b.is_primary.cmp(&a.is_primary).then_with(|| a.bounds.left.cmp(&b.bounds.left)));
    if let Ok(mut g) = cached_monitors().lock() {
        *g = out.clone();
    }
    out
}

/// Applies brightness synchronously to one monitor (prefer `enqueue_brightness_set` from UI thread).
pub fn apply_monitor_brightness_sync(info: &MonitorBrightnessInfo, target_pct: u8) -> bool {
    let pct = target_pct.min(100);
    let ok = match info.backend {
        BrightnessBackend::InternalLcd => write_internal_lcd_brightness(pct),
        BrightnessBackend::HdrSdr => write_hdr_sdr_brightness(info.adapter_id, info.target_id, pct),
        BrightnessBackend::DdcCi => write_ddc_brightness_by_device(&info.device_name, pct, info),
        BrightnessBackend::Software => {
            if let Ok(mut g) = software_levels().lock() {
                g.insert(info.device_name.clone(), pct);
            }
            apply_software_gamma_for_device(&info.device_name, pct)
        }
    };
    if ok && let Ok(mut g) = cached_monitors().lock()
        && let Some(m) = g.iter_mut().find(|m| m.device_name == info.device_name)
    {
        m.brightness = pct;
    }
    ok
}

/// Re-applies Night Light color temperature across all monitors while preserving any software-dimmed
/// monitor's individual brightness level.
pub fn apply_night_light_preserving_software(enabled: bool, warmth: u32, global_brightness: u32) -> Result<(), String> {
    set_night_light_params(enabled, warmth);
    let sw_map = software_levels()
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();
    if sw_map.is_empty() {
        return display_mgr::apply_night_light(enabled, warmth, global_brightness);
    }
    let monitors = enum_hmonitors();
    let mut applied = 0usize;
    for (dev, _, _, _) in &monitors {
        let sw_pct = sw_map.get(dev).copied().unwrap_or(100);
        if apply_software_gamma_for_device(dev, sw_pct) {
            applied += 1;
        }
    }
    if applied > 0 || monitors.is_empty() {
        Ok(())
    } else {
        Err("gamma ramp rejected by display driver".into())
    }
}

/// Computes linked brightness targets preserving relative offsets between monitors (Monitorian #427).
pub fn compute_linked_targets(
    monitors: &[MonitorBrightnessInfo],
    changed_idx: usize,
    new_pct: u8,
) -> Vec<(usize, u8)> {
    let clamped = new_pct.min(100);
    let Some(anchor) = monitors.get(changed_idx) else {
        return Vec::new();
    };
    let delta = i32::from(clamped) - i32::from(anchor.brightness);
    monitors
        .iter()
        .enumerate()
        .map(|(i, m)| {
            if i == changed_idx {
                (i, clamped)
            } else {
                let next = (i32::from(m.brightness) + delta).clamp(0, 100) as u8;
                (i, next)
            }
        })
        .collect()
}

/// Computes stepped brightness after wheel ticks (uses 1% precision at/below 10% for dark rooms).
pub fn compute_wheel_brightness(current_pct: u8, ticks: i32, step: u8) -> u8 {
    let mut pct = current_pct.min(100);
    let step = step.clamp(1, 25);
    if ticks == 0 {
        return pct;
    }
    let up = ticks > 0;
    for _ in 0..ticks.unsigned_abs().min(40) {
        if up {
            let s = if pct < 10 { 1 } else { step };
            pct = pct.saturating_add(s).min(100);
        } else {
            let s = if pct <= 10 { 1 } else { step };
            if pct > 10 && pct.saturating_sub(s) < 10 {
                pct = 10;
            } else {
                pct = pct.saturating_sub(s);
            }
        }
    }
    pct
}

/// Coalescing on-demand background writer: spawns a single worker thread only when brightness is
/// actually changed, collapses rapid slider drags to the latest target per monitor, and exits
/// cleanly after `WORKER_IDLE_TIMEOUT` so idle thread count is strictly 0.
struct WriterState {
    pending: HashMap<String, (MonitorBrightnessInfo, u8, u8)>,
    running: bool,
    shutdown: bool,
}

fn writer_slot() -> &'static (Mutex<WriterState>, Condvar) {
    static SLOT: OnceLock<(Mutex<WriterState>, Condvar)> = OnceLock::new();
    SLOT.get_or_init(|| {
        (
            Mutex::new(WriterState {
                pending: HashMap::new(),
                running: false,
                shutdown: false,
            }),
            Condvar::new(),
        )
    })
}

pub fn enqueue_brightness_set(info: MonitorBrightnessInfo, target_pct: u8) {
    let pct = target_pct.min(100);
    let mut prev_pct = info.brightness;
    if let Ok(mut g) = cached_monitors().lock()
        && let Some(m) = g.iter_mut().find(|m| m.device_name == info.device_name)
    {
        prev_pct = m.brightness;
        m.brightness = pct;
    }

    let (lock, cv) = writer_slot();
    let mut should_spawn = false;
    if let Ok(mut st) = lock.lock() {
        st.shutdown = false;
        let baseline = st
            .pending
            .get(&info.device_name)
            .map(|(_, p, _)| *p)
            .unwrap_or(prev_pct);
        st.pending
            .insert(info.device_name.clone(), (info, baseline, pct));
        if !st.running {
            st.running = true;
            should_spawn = true;
        }
        cv.notify_one();
    }
    if should_spawn {
        let spawned = std::thread::Builder::new()
            .name("tf-ddc-writer".to_string())
            .spawn(run_ddc_writer_loop);
        if spawned.is_err()
            && let Ok(mut st) = lock.lock()
        {
            st.running = false;
        }
    }
}

pub fn shutdown_writer() {
    let (lock, cv) = writer_slot();
    if let Ok(mut st) = lock.lock() {
        st.shutdown = true;
        st.pending.clear();
        cv.notify_all();
    }
}

fn run_ddc_writer_loop() {
    let (lock, cv) = writer_slot();
    let mut last_ddc_write: HashMap<String, Instant> = HashMap::new();
    loop {
        let batch: Vec<(MonitorBrightnessInfo, u8, u8)> = {
            let Ok(mut st) = lock.lock() else { return };
            if st.pending.is_empty() && !st.shutdown {
                let (guard, timeout) = match cv.wait_timeout(st, WORKER_IDLE_TIMEOUT) {
                    Ok(v) => v,
                    Err(e) => e.into_inner(),
                };
                st = guard;
                if st.shutdown || (st.pending.is_empty() && timeout.timed_out()) {
                    st.running = false;
                    return;
                }
            }
            if st.shutdown {
                st.running = false;
                return;
            }
            st.pending.drain().map(|(_, v)| v).collect()
        };

        for (info, prev_pct, pct) in batch {
            if info.backend == BrightnessBackend::DdcCi {
                if let Some(prev_at) = last_ddc_write.get(&info.device_name) {
                    let wait = DDC_MIN_WRITE_INTERVAL.saturating_sub(prev_at.elapsed());
                    if !wait.is_zero() {
                        std::thread::sleep(wait);
                    }
                }
                let ok = apply_monitor_brightness_sync(&info, pct);
                last_ddc_write.insert(info.device_name.clone(), Instant::now());

                // Read-back check after final settled write: detects OSD/MPRT-locked brightness
                // without spamming I2C during active slider drags.
                let still_queued = lock
                    .lock()
                    .map(|st| st.pending.contains_key(&info.device_name))
                    .unwrap_or(false);
                if ok && !still_queued && pct.abs_diff(prev_pct) >= 5 {
                    std::thread::sleep(DDC_VERIFY_SETTLE);
                    if let Some(readback) = read_ddc_brightness_by_device(&info.device_name) {
                        let rejected = is_ddc_write_rejected(prev_pct, pct, readback);
                        if let Ok(mut g) = cached_monitors().lock()
                            && let Some(m) = g.iter_mut().find(|m| m.device_name == info.device_name)
                        {
                            m.ddc_locked = rejected;
                            if rejected {
                                m.brightness = readback;
                            }
                        }
                    }
                }
            } else {
                let _ = apply_monitor_brightness_sync(&info, pct);
            }
        }
    }
}

/// Applies wheel brightness ticks to all known monitors (or probes once in background if cache is empty).
/// Returns `(average_pct, monitor_count)` for immediate OSD display.
pub fn apply_wheel_brightness_ticks(ticks: i32, step: u8) -> Option<(u8, usize)> {
    if ticks == 0 {
        return None;
    }
    let mut monitors = cached_monitor_list();
    if monitors.is_empty() {
        monitors = probe_all_monitors();
    }
    if monitors.is_empty() {
        return None;
    }
    let mut sum = 0u32;
    for m in &mut monitors {
        let next = compute_wheel_brightness(m.brightness, ticks, step);
        m.brightness = next;
        sum += u32::from(next);
        enqueue_brightness_set(m.clone(), next);
    }
    let avg = (sum / monitors.len() as u32).min(100) as u8;
    Some((avg, monitors.len()))
}

// ---------------------------------------------------------------------------
// Low-level Windows display / DDC/CI / HDR / LCD / gamma helpers
// ---------------------------------------------------------------------------

struct CcdMeta {
    friendly_name: String,
    is_internal: bool,
    hdr_enabled: bool,
    adapter_id: LUID,
    target_id: u32,
}

fn wide_to_string(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end]).trim().to_string()
}

fn query_ccd_meta() -> HashMap<String, CcdMeta> {
    let mut map = HashMap::new();
    let mut path_count = 0u32;
    let mut mode_count = 0u32;
    // SAFETY: Standard CCD path enumeration for friendly names, connector type, and HDR state.
    unsafe {
        if GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count).0
            != 0
            || path_count == 0
        {
            return map;
        }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
        if QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut path_count,
            paths.as_mut_ptr(),
            &mut mode_count,
            modes.as_mut_ptr(),
            None,
        )
        .0 != 0
        {
            return map;
        }
        for p in &paths[..path_count as usize] {
            let mut src = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                    size: std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                    adapterId: p.sourceInfo.adapterId,
                    id: p.sourceInfo.id,
                },
                ..Default::default()
            };
            if DisplayConfigGetDeviceInfo(&mut src.header) != 0 {
                continue;
            }
            let dev_name = wide_to_string(&src.viewGdiDeviceName);
            if dev_name.is_empty() {
                continue;
            }

            let mut tgt = DISPLAYCONFIG_TARGET_DEVICE_NAME {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
                    size: std::mem::size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32,
                    adapterId: p.targetInfo.adapterId,
                    id: p.targetInfo.id,
                },
                ..Default::default()
            };
            let friendly = if DisplayConfigGetDeviceInfo(&mut tgt.header) == 0 {
                wide_to_string(&tgt.monitorFriendlyDeviceName)
            } else {
                String::new()
            };

            let tech = p.targetInfo.outputTechnology;
            let is_internal = tech == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INTERNAL
                || tech == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_LVDS
                || tech == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EMBEDDED
                || tech == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_UDI_EMBEDDED;

            let mut adv = DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO,
                    size: std::mem::size_of::<DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO>() as u32,
                    adapterId: p.targetInfo.adapterId,
                    id: p.targetInfo.id,
                },
                ..Default::default()
            };
            let hdr_enabled = DisplayConfigGetDeviceInfo(&mut adv.header) == 0
                && (adv.Anonymous.value & 0x2) != 0;

            map.insert(
                dev_name,
                CcdMeta {
                    friendly_name: friendly,
                    is_internal,
                    hdr_enabled,
                    adapter_id: p.targetInfo.adapterId,
                    target_id: p.targetInfo.id,
                },
            );
        }
    }
    map
}

fn enum_hmonitors() -> Vec<(String, bool, RECT, HMONITOR)> {
    unsafe extern "system" fn cb(
        hmon: HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        lparam: LPARAM,
    ) -> BOOL {
        let list = unsafe { &mut *(lparam.0 as *mut Vec<(String, bool, RECT, HMONITOR)>) };
        let mut mi = MONITORINFOEXW::default();
        mi.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        if unsafe { GetMonitorInfoW(hmon, &mut mi.monitorInfo) }.as_bool() {
            let dev = wide_to_string(&mi.szDevice);
            let is_primary = (mi.monitorInfo.dwFlags & 1) != 0;
            list.push((dev, is_primary, mi.monitorInfo.rcMonitor, hmon));
        }
        BOOL(1)
    }
    let mut list = Vec::new();
    // SAFETY: Standard EnumDisplayMonitors collecting active HMONITOR handles and GDI names.
    let _ = unsafe {
        EnumDisplayMonitors(
            None,
            None,
            Some(cb),
            LPARAM(&mut list as *mut Vec<_> as isize),
        )
    };
    list
}

fn raw_to_pct(cur: u32, min: u32, max: u32) -> u8 {
    if max <= min {
        return cur.min(100) as u8;
    }
    let clamped = cur.clamp(min, max);
    (((clamped - min) as f64 / (max - min) as f64) * 100.0)
        .round()
        .clamp(0.0, 100.0) as u8
}

fn pct_to_raw(pct: u8, min: u32, max: u32) -> u32 {
    if max <= min {
        return u32::from(pct.min(100));
    }
    let span = max - min;
    min + ((f64::from(pct.min(100)) / 100.0) * span as f64).round() as u32
}

fn probe_ddc_brightness(hmon: HMONITOR) -> Option<(u8, u32, u32, bool)> {
    // SAFETY: Acquires physical monitor handles from dxva2, queries brightness directly, destroys handles.
    unsafe {
        let mut count = 0u32;
        if GetNumberOfPhysicalMonitorsFromHMONITOR(hmon, &mut count) == 0 || count == 0 {
            return None;
        }
        let mut arr = vec![
            PhysicalMonitor {
                handle: HANDLE::default(),
                description: [0u16; 128],
            };
            count as usize
        ];
        if GetPhysicalMonitorsFromHMONITOR(hmon, count, arr.as_mut_ptr()) == 0 {
            return None;
        }
        let mut result = None;
        for pm in &arr {
            let (mut mn, mut cur, mut mx) = (0u32, 0u32, 0u32);
            if GetMonitorBrightness(pm.handle, &mut mn, &mut cur, &mut mx) != 0 && mx > mn {
                result = Some((raw_to_pct(cur, mn, mx), mn, mx, false));
                break;
            }
            let (mut vct, mut vcur, mut vmax) = (0u32, 0u32, 0u32);
            if GetVCPFeatureAndVCPFeatureReply(pm.handle, VCP_BRIGHTNESS, &mut vct, &mut vcur, &mut vmax)
                != 0
                && vmax > 0
            {
                result = Some((raw_to_pct(vcur, 0, vmax), 0, vmax, true));
                break;
            }
        }
        let _ = DestroyPhysicalMonitors(count, arr.as_ptr());
        result
    }
}

fn read_ddc_brightness_by_device(device_name: &str) -> Option<u8> {
    let (_, _, _, hmon) = enum_hmonitors()
        .into_iter()
        .find(|(d, _, _, _)| d == device_name)?;
    probe_ddc_brightness(hmon).map(|(pct, _, _, _)| pct)
}

fn write_ddc_brightness_by_device(
    device_name: &str,
    pct: u8,
    info: &MonitorBrightnessInfo,
) -> bool {
    // Safety invariant: ONLY write VCP 0x10 (luminance); never send destructive VCPs (0x04/0x05/0xD6).
    // Fresh handle lookup per write prevents stale-handle failures after sleep/wake (Twinkle Tray #1350).
    let Some((_, _, _, hmon)) = enum_hmonitors()
        .into_iter()
        .find(|(d, _, _, _)| d == device_name)
    else {
        return false;
    };
    let raw = pct_to_raw(pct, info.min_raw, info.max_raw);

    for attempt in 0..2 {
        let ok = unsafe {
            let mut count = 0u32;
            if GetNumberOfPhysicalMonitorsFromHMONITOR(hmon, &mut count) == 0 || count == 0 {
                false
            } else {
                let mut arr = vec![
                    PhysicalMonitor {
                        handle: HANDLE::default(),
                        description: [0u16; 128],
                    };
                    count as usize
                ];
                if GetPhysicalMonitorsFromHMONITOR(hmon, count, arr.as_mut_ptr()) == 0 {
                    false
                } else {
                    let mut wrote = false;
                    for pm in &arr {
                        let res = if info.use_low_level_vcp {
                            let vcp_ok = SetVCPFeature(pm.handle, VCP_BRIGHTNESS, raw) != 0;
                            vcp_ok || SetMonitorBrightness(pm.handle, raw) != 0
                        } else {
                            let hl_ok = SetMonitorBrightness(pm.handle, raw) != 0;
                            hl_ok || SetVCPFeature(pm.handle, VCP_BRIGHTNESS, raw) != 0
                        };
                        if res {
                            wrote = true;
                            break;
                        }
                    }
                    let _ = DestroyPhysicalMonitors(count, arr.as_ptr());
                    wrote
                }
            }
        };
        if ok {
            return true;
        }
        if attempt == 0 {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    false
}

fn read_hdr_sdr_brightness(adapter_id: LUID, target_id: u32) -> Option<u8> {
    // Windows SDR white level range: 1000 (80 nits = 0%) .. 6000 (480 nits = 100%).
    let mut req = DISPLAYCONFIG_SDR_WHITE_LEVEL {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL,
            size: std::mem::size_of::<DISPLAYCONFIG_SDR_WHITE_LEVEL>() as u32,
            adapterId: adapter_id,
            id: target_id,
        },
        SDRWhiteLevel: 0,
    };
    // SAFETY: Standard CCD query for current HDR SDR white level.
    if unsafe { DisplayConfigGetDeviceInfo(&mut req.header) } != 0 {
        return None;
    }
    Some(raw_to_pct(req.SDRWhiteLevel, 1000, 6000))
}

fn write_hdr_sdr_brightness(adapter_id: LUID, target_id: u32, pct: u8) -> bool {
    let level = pct_to_raw(pct, 1000, 6000);
    let req = DisplayConfigSetSdrWhiteLevel {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_TYPE(DISPLAYCONFIG_DEVICE_INFO_SET_SDR_WHITE_LEVEL),
            size: std::mem::size_of::<DisplayConfigSetSdrWhiteLevel>() as u32,
            adapterId: adapter_id,
            id: target_id,
        },
        sdr_white_level: level,
        final_value: 1,
        _pad: [0; 3],
    };
    // SAFETY: Undocumented-but-standard Windows DisplayConfig SDR white level setter (used by Monitorian/Twinkle Tray).
    unsafe { DisplayConfigSetDeviceInfo(&req.header) == 0 }
}

fn open_lcd_device() -> Option<HANDLE> {
    // SAFETY: Opens standard Windows laptop panel brightness device `\\.\LCD`.
    let h = unsafe {
        CreateFileW(
            windows::core::w!(r"\\.\LCD"),
            GENERIC_READ.0 | GENERIC_WRITE.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )
    }
    .ok()?;
    if h.is_invalid() { None } else { Some(h) }
}

fn read_internal_lcd_brightness() -> Option<u8> {
    let h = open_lcd_device()?;
    let mut out = DisplayBrightnessIoctl::default();
    let mut bytes = 0u32;
    let ok = unsafe {
        DeviceIoControl(
            h,
            IOCTL_VIDEO_QUERY_DISPLAY_BRIGHTNESS,
            None,
            0,
            Some((&mut out as *mut DisplayBrightnessIoctl).cast()),
            std::mem::size_of::<DisplayBrightnessIoctl>() as u32,
            Some(&mut bytes),
            None,
        )
        .is_ok()
    };
    unsafe {
        let _ = CloseHandle(h);
    }
    if ok {
        Some(out.uc_ac_brightness.min(100))
    } else {
        None
    }
}

fn write_internal_lcd_brightness(pct: u8) -> bool {
    let Some(h) = open_lcd_device() else {
        return false;
    };
    let val = pct.min(100);
    let mut inp = DisplayBrightnessIoctl {
        uc_display_policy: 3, // DISPLAYPOLICY_BOTH (AC + DC)
        uc_ac_brightness: val,
        uc_dc_brightness: val,
    };
    let mut bytes = 0u32;
    let ok = unsafe {
        DeviceIoControl(
            h,
            IOCTL_VIDEO_SET_DISPLAY_BRIGHTNESS,
            Some((&mut inp as *mut DisplayBrightnessIoctl).cast()),
            std::mem::size_of::<DisplayBrightnessIoctl>() as u32,
            None,
            0,
            Some(&mut bytes),
            None,
        )
        .is_ok()
    };
    unsafe {
        let _ = CloseHandle(h);
    }
    ok
}

fn apply_software_gamma_for_device(device_name: &str, brightness_pct: u8) -> bool {
    let (nl_enabled, nl_warmth) = current_night_light_params()
        .lock()
        .map(|g| *g)
        .unwrap_or((false, 45));
    // Clamp software brightness floor at 30% so screen never turns pitch black and unrecoverable.
    let bright = (f64::from(brightness_pct.min(100)) * 0.70 + 30.0) / 100.0;
    let (r, g, b) = if nl_enabled {
        let kelvin = 6500.0 - f64::from(nl_warmth.min(100)) * 41.0;
        let temp = (kelvin.clamp(1900.0, 6500.0)) / 100.0;
        let rg = ((99.470_802_586_1 * temp.ln() - 161.119_568_166_1) / 255.0).clamp(0.25, 1.0);
        let rb = if temp <= 19.0 {
            0.0
        } else {
            ((138.517_731_223_1 * (temp - 10.0).ln() - 305.044_792_730_7) / 255.0).clamp(0.15, 1.0)
        };
        (bright, rg * bright, rb * bright)
    } else {
        (bright, bright, bright)
    };

    let mut ramp = [[0u16; 256]; 3];
    for (ch, mult) in ramp.iter_mut().zip([r, g, b]) {
        for (i, slot) in ch.iter_mut().enumerate() {
            let base = (i as f64 / 255.0) * 65535.0;
            *slot = (base * mult).clamp(0.0, 65535.0).round() as u16;
        }
    }

    let dev_wide: Vec<u16> = device_name
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: Creates display DC for target device, sets gamma ramp, immediately deletes DC.
    unsafe {
        let dc = CreateDCW(
            windows::core::w!("DISPLAY"),
            PCWSTR(dev_wide.as_ptr()),
            PCWSTR::null(),
            None,
        );
        if dc.is_invalid() {
            return false;
        }
        let ok = SetDeviceGammaRamp(dc.0, ramp.as_ptr().cast()) != 0;
        let _ = DeleteDC(dc);
        ok
    }
}

// ---------------------------------------------------------------------------
// Keep-Awake controller (SetThreadExecutionState on a dedicated kernel-wait thread)
// Strictly 0 threads and 0 wakeups when Off; clears execution state immediately on exit.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeepAwakeMode {
    Off,
    Timed,
    Indefinite,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
struct KeepAwakeDiskState {
    mode: KeepAwakeMode,
    total_secs: u64,
    expires_unix_ms: u64,
}

fn keep_awake_state_path() -> std::path::PathBuf {
    std::env::temp_dir().join("taskbarflow-keep-awake.json")
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn sync_keep_awake_state_file(mode: KeepAwakeMode, total_secs: u64) {
    let path = keep_awake_state_path();
    if mode == KeepAwakeMode::Off {
        let _ = std::fs::remove_file(path);
        return;
    }
    let expires_unix_ms = if mode == KeepAwakeMode::Timed {
        now_unix_ms().saturating_add(total_secs.saturating_mul(1000))
    } else {
        0
    };
    if let Ok(bytes) = serde_json::to_vec(&KeepAwakeDiskState {
        mode,
        total_secs,
        expires_unix_ms,
    }) {
        let _ = std::fs::write(path, bytes);
    }
}

/// Reads live Keep-Awake state from this process or from the running daemon's state file (for CLI).
pub fn keep_awake_status_from_daemon() -> KeepAwakeStatus {
    let local = keep_awake_status();
    if local.mode != KeepAwakeMode::Off {
        return local;
    }
    if crate::ipc_tray::find_daemon_hwnd().is_none() {
        return local;
    }
    let Ok(raw) = std::fs::read(keep_awake_state_path()) else {
        return local;
    };
    let Ok(disk) = serde_json::from_slice::<KeepAwakeDiskState>(&raw) else {
        return local;
    };
    match disk.mode {
        KeepAwakeMode::Off => local,
        KeepAwakeMode::Indefinite => KeepAwakeStatus {
            mode: KeepAwakeMode::Indefinite,
            remaining_secs: 0,
            total_secs: 0,
        },
        KeepAwakeMode::Timed => {
            let now = now_unix_ms();
            if disk.expires_unix_ms > now {
                KeepAwakeStatus {
                    mode: KeepAwakeMode::Timed,
                    remaining_secs: (disk.expires_unix_ms - now).div_ceil(1000),
                    total_secs: disk.total_secs,
                }
            } else {
                local
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct KeepAwakeStatus {
    pub mode: KeepAwakeMode,
    pub remaining_secs: u64,
    pub total_secs: u64,
}

struct KeepAwakeInner {
    mode: KeepAwakeMode,
    expires_at: Option<Instant>,
    total_secs: u64,
    generation: u64,
    stop_event: usize,
    join: Option<std::thread::JoinHandle<()>>,
}

static AWAKE_GEN: AtomicU64 = AtomicU64::new(0);
static AWAKE_ACTIVE: AtomicBool = AtomicBool::new(false);

fn awake_slot() -> &'static Mutex<KeepAwakeInner> {
    static SLOT: OnceLock<Mutex<KeepAwakeInner>> = OnceLock::new();
    SLOT.get_or_init(|| {
        Mutex::new(KeepAwakeInner {
            mode: KeepAwakeMode::Off,
            expires_at: None,
            total_secs: 0,
            generation: 0,
            stop_event: 0,
            join: None,
        })
    })
}

pub fn keep_awake_status() -> KeepAwakeStatus {
    let Ok(st) = awake_slot().lock() else {
        return KeepAwakeStatus {
            mode: KeepAwakeMode::Off,
            remaining_secs: 0,
            total_secs: 0,
        };
    };
    match st.mode {
        KeepAwakeMode::Off => KeepAwakeStatus {
            mode: KeepAwakeMode::Off,
            remaining_secs: 0,
            total_secs: 0,
        },
        KeepAwakeMode::Indefinite => KeepAwakeStatus {
            mode: KeepAwakeMode::Indefinite,
            remaining_secs: 0,
            total_secs: 0,
        },
        KeepAwakeMode::Timed => {
            let rem = st
                .expires_at
                .map(|t| t.saturating_duration_since(Instant::now()).as_secs())
                .unwrap_or(0);
            if rem == 0 {
                KeepAwakeStatus {
                    mode: KeepAwakeMode::Off,
                    remaining_secs: 0,
                    total_secs: 0,
                }
            } else {
                KeepAwakeStatus {
                    mode: KeepAwakeMode::Timed,
                    remaining_secs: rem,
                    total_secs: st.total_secs,
                }
            }
        }
    }
}

pub fn keep_awake_format_short(status: KeepAwakeStatus, is_ru: bool) -> String {
    match status.mode {
        KeepAwakeMode::Off => {
            if is_ru {
                "Выкл".to_string()
            } else {
                "Off".to_string()
            }
        }
        KeepAwakeMode::Indefinite => {
            if is_ru {
                "Вкл (∞)".to_string()
            } else {
                "On (∞)".to_string()
            }
        }
        KeepAwakeMode::Timed => {
            let rem = status.remaining_secs;
            let hrs = rem / 3600;
            let mins = (rem % 3600).div_ceil(60);
            if hrs > 0 {
                if is_ru {
                    format!("{hrs}ч {:02}м", (rem % 3600) / 60)
                } else {
                    format!("{hrs}h {:02}m", (rem % 3600) / 60)
                }
            } else if rem < 60 {
                if is_ru {
                    format!("{rem}с")
                } else {
                    format!("{rem}s")
                }
            } else if is_ru {
                format!("{mins}м")
            } else {
                format!("{mins}m")
            }
        }
    }
}

/// Starts or updates Keep-Awake. `duration_secs = None` means indefinite (`∞`); `Some(0)` disables.
pub fn set_keep_awake(mode: KeepAwakeMode, duration_secs: Option<u64>) {
    stop_keep_awake();
    if mode == KeepAwakeMode::Off || (mode == KeepAwakeMode::Timed && duration_secs.unwrap_or(0) == 0) {
        return;
    }

    let Ok(ev) = (unsafe { CreateEventW(None, true, false, PCWSTR::null()) }) else {
        return;
    };
    let ev_raw = ev.0 as usize;
    let awake_gen = AWAKE_GEN.fetch_add(1, Ordering::AcqRel) + 1;
    let total_secs = duration_secs.unwrap_or(0);
    let expires_at = if mode == KeepAwakeMode::Timed {
        Some(Instant::now() + Duration::from_secs(total_secs))
    } else {
        None
    };

    let join = std::thread::Builder::new()
        .name("tf-keep-awake".to_string())
        .spawn(move || {
            let stop_h = HANDLE(ev_raw as *mut c_void);
            // SAFETY: Keeps display and system awake for the lifetime of this dedicated thread.
            unsafe {
                let _ = SetThreadExecutionState(
                    ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED,
                );
            }
            AWAKE_ACTIVE.store(true, Ordering::Release);

            if let Some(deadline) = expires_at {
                loop {
                    let now = Instant::now();
                    if now >= deadline {
                        break;
                    }
                    let wait_ms = (deadline - now).as_millis().min(u128::from(u32::MAX - 1)) as u32;
                    let res = unsafe { WaitForSingleObject(stop_h, wait_ms) };
                    if res == WAIT_OBJECT_0 {
                        break;
                    }
                }
            } else {
                let _ = unsafe { WaitForSingleObject(stop_h, INFINITE) };
            }

            // SAFETY: Explicitly clears execution state before thread exit.
            unsafe {
                let _ = SetThreadExecutionState(ES_CONTINUOUS);
                let _ = CloseHandle(stop_h);
            }
            if AWAKE_GEN.load(Ordering::Acquire) == awake_gen {
                AWAKE_ACTIVE.store(false, Ordering::Release);
                if let Ok(mut st) = awake_slot().lock()
                    && st.generation == awake_gen
                {
                    st.mode = KeepAwakeMode::Off;
                    st.expires_at = None;
                    st.total_secs = 0;
                    st.stop_event = 0;
                }
                sync_keep_awake_state_file(KeepAwakeMode::Off, 0);
            }
        })
        .ok();

    if let Some(join) = join {
        if let Ok(mut st) = awake_slot().lock() {
            st.mode = mode;
            st.expires_at = expires_at;
            st.total_secs = total_secs;
            st.generation = awake_gen;
            st.stop_event = ev_raw;
            st.join = Some(join);
        }
        sync_keep_awake_state_file(mode, total_secs);
    } else {
        unsafe {
            let _ = CloseHandle(ev);
        }
    }
}

/// Immediately stops the Keep-Awake thread and restores normal Windows display/sleep behavior.
pub fn stop_keep_awake() {
    AWAKE_GEN.fetch_add(1, Ordering::AcqRel);
    AWAKE_ACTIVE.store(false, Ordering::Release);
    let join = if let Ok(mut st) = awake_slot().lock() {
        st.mode = KeepAwakeMode::Off;
        st.expires_at = None;
        st.total_secs = 0;
        let ev_raw = std::mem::take(&mut st.stop_event);
        if ev_raw != 0 {
            unsafe {
                let _ = SetEvent(HANDLE(ev_raw as *mut c_void));
            }
        }
        st.join.take()
    } else {
        None
    };
    if let Some(j) = join {
        let _ = j.join();
    }
    sync_keep_awake_state_file(KeepAwakeMode::Off, 0);
}

/// Shuts down both Keep-Awake and the on-demand DDC writer (called when module disables or daemon exits).
pub fn shutdown_all() {
    stop_keep_awake();
    shutdown_writer();
}

/// Parses CLI/config shorthand for Keep-Awake (`off`, `30m`, `1h`, `2h`, `on`/`indefinite`, or minutes).
pub fn parse_keep_awake_spec(raw: &str) -> Result<(KeepAwakeMode, Option<u64>), String> {
    let s = raw.trim().to_ascii_lowercase();
    match s.as_str() {
        "off" | "0" | "false" | "stop" | "выкл" => Ok((KeepAwakeMode::Off, None)),
        "on" | "indefinite" | "forever" | "inf" | "∞" => Ok((KeepAwakeMode::Indefinite, None)),
        "30m" | "30" => Ok((KeepAwakeMode::Timed, Some(30 * 60))),
        "1h" | "60m" | "60" => Ok((KeepAwakeMode::Timed, Some(60 * 60))),
        "2h" | "120m" | "120" => Ok((KeepAwakeMode::Timed, Some(120 * 60))),
        _ => {
            if let Some(num) = s.strip_suffix('m')
                && let Ok(mins) = num.parse::<u64>()
                && (1..=1440).contains(&mins)
            {
                return Ok((KeepAwakeMode::Timed, Some(mins * 60)));
            }
            if let Some(num) = s.strip_suffix('h')
                && let Ok(hrs) = num.parse::<u64>()
                && (1..=24).contains(&hrs)
            {
                return Ok((KeepAwakeMode::Timed, Some(hrs * 3600)));
            }
            if let Ok(mins) = s.parse::<u64>()
                && (1..=1440).contains(&mins)
            {
                return Ok((KeepAwakeMode::Timed, Some(mins * 60)));
            }
            Err("expected off, 30m, 1h, 2h, on/indefinite, or minutes (1..1440)".to_string())
        }
    }
}

/// Async helper: probes all monitors on a short-lived background thread and notifies `notify_hwnd`.
pub fn spawn_probe_async(notify_hwnd: windows::Win32::Foundation::HWND, ready_msg: u32) -> Arc<AtomicBool> {
    let done = Arc::new(AtomicBool::new(false));
    let done_bg = Arc::clone(&done);
    let hwnd_raw = notify_hwnd.0 as usize;
    let _ = std::thread::Builder::new()
        .name("tf-ddc-probe".to_string())
        .spawn(move || {
            let _ = probe_all_monitors();
            done_bg.store(true, Ordering::Release);
            if hwnd_raw != 0 {
                unsafe {
                    let _ = windows::Win32::UI::WindowsAndMessaging::PostMessageW(
                        Some(windows::Win32::Foundation::HWND(hwnd_raw as *mut c_void)),
                        ready_msg,
                        windows::Win32::Foundation::WPARAM(0),
                        windows::Win32::Foundation::LPARAM(0),
                    );
                }
            }
        });
    done
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_mon(name: &str, pct: u8) -> MonitorBrightnessInfo {
        MonitorBrightnessInfo {
            device_name: name.to_string(),
            friendly_name: name.to_string(),
            is_primary: name == "M1",
            backend: BrightnessBackend::DdcCi,
            brightness: pct,
            min_raw: 0,
            max_raw: 100,
            use_low_level_vcp: false,
            ddc_locked: false,
            adapter_id: LUID::default(),
            target_id: 0,
            bounds: RECT::default(),
        }
    }

    #[test]
    fn linked_targets_preserve_relative_offset() {
        let mons = vec![fake_mon("M1", 50), fake_mon("M2", 80)];
        let res = compute_linked_targets(&mons, 0, 60);
        assert_eq!(res, vec![(0, 60), (1, 90)]);

        let clamped = compute_linked_targets(&mons, 0, 85);
        assert_eq!(clamped, vec![(0, 85), (1, 100)]);

        let down = compute_linked_targets(&mons, 1, 10);
        assert_eq!(down, vec![(0, 0), (1, 10)]);
    }

    #[test]
    fn wheel_brightness_uses_fine_steps_below_ten() {
        assert_eq!(compute_wheel_brightness(50, 1, 5), 55);
        assert_eq!(compute_wheel_brightness(12, -1, 5), 10);
        assert_eq!(compute_wheel_brightness(10, -1, 5), 9);
        assert_eq!(compute_wheel_brightness(9, 1, 5), 10);
        assert_eq!(compute_wheel_brightness(10, 1, 5), 15);
        assert_eq!(compute_wheel_brightness(0, -3, 5), 0);
        assert_eq!(compute_wheel_brightness(100, 3, 5), 100);
    }

    #[test]
    fn raw_pct_roundtrip_handles_non_100_ranges() {
        assert_eq!(raw_to_pct(50, 0, 100), 50);
        assert_eq!(raw_to_pct(128, 0, 255), 50);
        assert_eq!(pct_to_raw(50, 0, 255), 128);
        assert_eq!(raw_to_pct(3500, 1000, 6000), 50);
        assert_eq!(pct_to_raw(50, 1000, 6000), 3500);
    }

    #[test]
    fn keep_awake_spec_parser_handles_presets_and_rejects_invalid() {
        assert_eq!(parse_keep_awake_spec("off").unwrap(), (KeepAwakeMode::Off, None));
        assert_eq!(parse_keep_awake_spec("30m").unwrap(), (KeepAwakeMode::Timed, Some(1800)));
        assert_eq!(parse_keep_awake_spec("1h").unwrap(), (KeepAwakeMode::Timed, Some(3600)));
        assert_eq!(parse_keep_awake_spec("2h").unwrap(), (KeepAwakeMode::Timed, Some(7200)));
        assert_eq!(parse_keep_awake_spec("∞").unwrap(), (KeepAwakeMode::Indefinite, None));
        assert_eq!(parse_keep_awake_spec("45m").unwrap(), (KeepAwakeMode::Timed, Some(2700)));
        assert!(parse_keep_awake_spec("0m").is_err());
        assert!(parse_keep_awake_spec("nonsense").is_err());
    }

    #[test]
    fn keep_awake_starts_and_stops_cleanly() {
        set_keep_awake(KeepAwakeMode::Timed, Some(120));
        std::thread::sleep(Duration::from_millis(25));
        let st = keep_awake_status();
        assert_eq!(st.mode, KeepAwakeMode::Timed);
        assert!(st.remaining_secs > 100);
        assert!(AWAKE_ACTIVE.load(Ordering::Acquire));

        stop_keep_awake();
        let st2 = keep_awake_status();
        assert_eq!(st2.mode, KeepAwakeMode::Off);
        assert!(!AWAKE_ACTIVE.load(Ordering::Acquire));
    }

    #[test]
    fn ddc_write_rejection_detects_mprt_lock() {
        assert!(is_ddc_write_rejected(100, 60, 100));
        assert!(is_ddc_write_rejected(80, 40, 81));
        assert!(!is_ddc_write_rejected(100, 60, 60));
        assert!(!is_ddc_write_rejected(100, 98, 100));
    }

    #[test]
    fn forced_software_modes_roundtrip() {
        let dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf))
            .unwrap_or_else(std::env::temp_dir);
        let path = dir.join(format!("tf_disp_modes_test_{}.json", std::process::id()));
        let mut set = HashSet::new();
        set.insert(r"\\.\DISPLAY1".to_string());
        save_forced_software_file(&path, &set);
        let loaded = load_forced_software_file(&path);
        let _ = std::fs::remove_file(&path);
        assert!(loaded.contains(r"\\.\DISPLAY1"));
        assert_eq!(loaded.len(), 1);
    }
}
