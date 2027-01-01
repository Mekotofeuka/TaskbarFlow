use crate::config::Config;
use crate::flyout_canvas::{FlyoutRenderer, FontKind, RgbaF, TextAlign, ThemePalette};
use crate::flyouts::bt_battery::{self, WirelessDeviceBattery};
use crate::flyouts::mic::{self, MIC_STRIP_H, MicState, MicStripLayout};
use crate::flyouts::text_input::TextInputState;
use crate::flyouts::volume::{
    AudioDevice, DROPDOWN_ANIM_SECS, DeviceRenameState, InlineKeyOutcome, WHEEL_CHIME_DEBOUNCE_MS,
    device_container_id, device_desc_name, device_friendly_name, device_id, draw_check_glyph,
    draw_cross_glyph, draw_pencil_glyph, draw_slider, draw_speaker_glyph, ease_out_cubic,
    fallback_device_desc, handle_inline_text_key, open_shell_uri, play_volume_feedback,
    rename_audio_device_in_windows, set_default_audio_device, snap_volume_and_mute,
};
use crate::os_compat;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{CloseHandle, S_OK};
use windows::Win32::Media::Audio::Endpoints::{IAudioEndpointVolume, IAudioMeterInformation};
use windows::Win32::Media::Audio::{
    AudioSessionStateActive, AudioSessionStateExpired, DEVICE_STATE_ACTIVE, IAudioSessionControl2,
    IAudioSessionManager2, IMMDevice, IMMDeviceEnumerator, ISimpleAudioVolume, MMDeviceEnumerator,
    eConsole, eMultimedia, eRender,
};
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance, CoTaskMemFree};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_FORMAT, PROCESS_QUERY_LIMITED_INFORMATION,
    QueryFullProcessImageNameW,
};
use windows::core::{GUID, HRESULT, Interface, PWSTR};

const MIXER_W: i32 = 412;
const MIXER_MIN_H: i32 = 248;
const MIXER_MAX_H: i32 = 600;
const HEADER_H: f32 = 48.0;
const MASTER_BASE_H: f32 = 86.0;
const FOOTER_H: f32 = 42.0;
const APP_CARD_H: f32 = 76.0;
const APP_CARD_GAP: f32 = 8.0;
const DROPDOWN_ROW_H: f32 = 28.0;
const DROPDOWN_PAD: f32 = 6.0;

// Dedicated event-context GUID so Windows/callbacks distinguish our mixer writes.
const MIXER_EVENT_CTX: GUID = GUID::from_u128(0x9c2e_4f11_8b7a_41d6_a503_1f9d_82c4_b7e1);

// Verified from File-New-Project/EarTrumpet (IAudioPolicyConfigFactoryVariantForDownlevel / 21H2).
const IID_AUDIO_POLICY_DOWNLEVEL: GUID = GUID::from_u128(0x2a59_116d_6c4f_45e0_a74f_707e_3fef_9258);
const IID_AUDIO_POLICY_21H2: GUID = GUID::from_u128(0xab3d_4648_e242_459f_b02f_541c_7030_6324);

const SWD_PREFIX: &str = r"\\?\SWD#MMDEVAPI#";
const DEVINTERFACE_AUDIO_RENDER_SUFFIX: &str = "#{e6327cad-dcec-4949-ae8a-991e976a79d2}";
const LOCK_TOLERANCE: f32 = 0.015;
const LOCK_ENFORCE_INTERVAL_MS: u64 = 3_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MixerAction {
    None,
    Redraw,
    FocusRedraw,
    ResizeRedraw,
    OpenVolume,
    Close,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MixerDragTarget {
    Master,
    Mic,
    App(usize),
    Scrollbar { grab_offset: i32 },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct VolumeLockEntry {
    volume: f32,
    muted: bool,
}

struct LockStore {
    entries: HashMap<String, VolumeLockEntry>,
    loaded: bool,
}

static LOCK_STORE: OnceLock<Mutex<LockStore>> = OnceLock::new();
static HAS_LOCKS: AtomicBool = AtomicBool::new(false);
static LAST_LOCK_ENFORCE_MS: AtomicU64 = AtomicU64::new(0);

fn lock_file_path() -> PathBuf {
    Config::config_path().with_file_name("mixer_locks.json")
}

fn lock_store() -> &'static Mutex<LockStore> {
    LOCK_STORE.get_or_init(|| {
        Mutex::new(LockStore {
            entries: HashMap::new(),
            loaded: false,
        })
    })
}

fn ensure_locks_loaded(store: &mut LockStore) {
    if store.loaded {
        return;
    }
    store.loaded = true;
    let path = lock_file_path();
    if let Ok(raw) = fs::read_to_string(&path)
        && let Ok(map) = serde_json::from_str::<HashMap<String, VolumeLockEntry>>(&raw)
    {
        store.entries = map;
        HAS_LOCKS.store(!store.entries.is_empty(), Ordering::Release);
    }
}

fn save_locks_map(entries: &HashMap<String, VolumeLockEntry>) {
    let path = lock_file_path();
    if entries.is_empty() {
        let _ = fs::remove_file(&path);
        return;
    }
    if let Ok(json) = serde_json::to_string_pretty(entries) {
        let tmp = path.with_file_name(format!("mixer_locks.{}.tmp", std::process::id()));
        if fs::write(&tmp, json.as_bytes()).is_ok()
            && !crate::win32_api::atomic_replace_file(&tmp, &path)
        {
            let _ = fs::remove_file(&tmp);
        }
    }
}

fn set_lock(key: &str, volume: f32, muted: bool) {
    if let Ok(mut g) = lock_store().lock() {
        ensure_locks_loaded(&mut g);
        g.entries.insert(
            key.to_string(),
            VolumeLockEntry {
                volume: volume.clamp(0.0, 1.0),
                muted,
            },
        );
        HAS_LOCKS.store(true, Ordering::Release);
        save_locks_map(&g.entries);
    }
}

fn remove_lock(key: &str) {
    if let Ok(mut g) = lock_store().lock() {
        ensure_locks_loaded(&mut g);
        if g.entries.remove(key).is_some() {
            HAS_LOCKS.store(!g.entries.is_empty(), Ordering::Release);
            save_locks_map(&g.entries);
        }
    }
}

fn clear_all_locks() {
    if let Ok(mut g) = lock_store().lock() {
        g.loaded = true;
        g.entries.clear();
        HAS_LOCKS.store(false, Ordering::Release);
        save_locks_map(&g.entries);
    }
}

fn snapshot_locks() -> HashMap<String, VolumeLockEntry> {
    let Ok(mut g) = lock_store().lock() else {
        return HashMap::new();
    };
    ensure_locks_loaded(&mut g);
    g.entries.clone()
}

/// Initializes lock presence flag once when flyouts start (zero background overhead if file absent).
pub fn preload_lock_state() {
    if lock_file_path().exists() {
        let _ = snapshot_locks();
    }
}

/// Fast-path check called on the existing 1-second UI heartbeat: costs 1 atomic load when no apps are locked.
pub fn enforce_locked_volumes_if_any(now_ms: u64) {
    if !HAS_LOCKS.load(Ordering::Acquire) {
        return;
    }
    let last = LAST_LOCK_ENFORCE_MS.load(Ordering::Relaxed);
    if now_ms.saturating_sub(last) < LOCK_ENFORCE_INTERVAL_MS {
        return;
    }
    LAST_LOCK_ENFORCE_MS.store(now_ms, Ordering::Relaxed);
    let locks = snapshot_locks();
    if locks.is_empty() {
        return;
    }
    enforce_locks_now(&locks);
}

fn should_reapply_lock(cur_vol: f32, cur_muted: bool, locked: &VolumeLockEntry) -> bool {
    cur_muted != locked.muted || (cur_vol - locked.volume).abs() > LOCK_TOLERANCE
}

fn enforce_locks_now(locks: &HashMap<String, VolumeLockEntry>) {
    // SAFETY: Standard Core Audio COM enumeration on the flyout STA thread.
    unsafe {
        let Ok(enm) =
            CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
        else {
            return;
        };
        let Ok(col) = enm.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) else {
            return;
        };
        let Ok(dev_cnt) = col.GetCount() else {
            return;
        };
        for d in 0..dev_cnt {
            let Ok(dev) = col.Item(d) else { continue };
            let Ok(mgr) = dev.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else {
                continue;
            };
            let Ok(ses_enm) = mgr.GetSessionEnumerator() else {
                continue;
            };
            let Ok(cnt) = ses_enm.GetCount() else {
                continue;
            };
            for i in 0..cnt {
                let Ok(ctrl) = ses_enm.GetSession(i) else {
                    continue;
                };
                if ctrl.GetState().ok() == Some(AudioSessionStateExpired) {
                    continue;
                }
                let Ok(c2) = ctrl.cast::<IAudioSessionControl2>() else {
                    continue;
                };
                let is_sys = c2.IsSystemSoundsSession() == S_OK;
                let key = if is_sys {
                    "system_sounds".to_string()
                } else {
                    let Ok(pid) = c2.GetProcessId() else {
                        continue;
                    };
                    if pid == 0 {
                        continue;
                    }
                    let Some(path) = query_process_image_path(pid) else {
                        continue;
                    };
                    if is_excluded_audio_process(&path) {
                        continue;
                    }
                    app_group_key_from_path(&path)
                };
                let Some(lock) = locks.get(&key) else {
                    continue;
                };
                if let Ok(vol_if) = ctrl.cast::<ISimpleAudioVolume>() {
                    let cur_v = vol_if.GetMasterVolume().unwrap_or(lock.volume);
                    let cur_m = vol_if.GetMute().map(|b| b.as_bool()).unwrap_or(lock.muted);
                    if should_reapply_lock(cur_v, cur_m, lock) {
                        let _ = vol_if.SetMasterVolume(lock.volume, &MIXER_EVENT_CTX);
                        let _ = vol_if.SetMute(lock.muted, &MIXER_EVENT_CTX);
                    }
                }
            }
        }
    }
}

// ============================================================================
// Windows.Media.Internal.AudioPolicyConfig (WinRT COM vtable, Win10 + Win11)
// ============================================================================

type WindowsCreateStringFn =
    unsafe extern "system" fn(*const u16, u32, *mut *mut c_void) -> HRESULT;
type WindowsDeleteStringFn = unsafe extern "system" fn(*mut c_void) -> HRESULT;
type WindowsGetStringRawBufferFn = unsafe extern "system" fn(*mut c_void, *mut u32) -> *const u16;
type RoGetActivationFactoryFn =
    unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT;

struct CombaseApi {
    create_string: WindowsCreateStringFn,
    delete_string: WindowsDeleteStringFn,
    get_raw_buffer: WindowsGetStringRawBufferFn,
    get_activation_factory: RoGetActivationFactoryFn,
}

static COMBASE_API: OnceLock<Option<CombaseApi>> = OnceLock::new();

fn combase_api() -> Option<&'static CombaseApi> {
    COMBASE_API
        .get_or_init(|| unsafe {
            let hmod = GetModuleHandleW(windows::core::w!("combase.dll"))
                .or_else(|_| LoadLibraryW(windows::core::w!("combase.dll")))
                .ok()?;
            let create = GetProcAddress(hmod, windows::core::s!("WindowsCreateString"))?;
            let delete = GetProcAddress(hmod, windows::core::s!("WindowsDeleteString"))?;
            let raw_buf = GetProcAddress(hmod, windows::core::s!("WindowsGetStringRawBuffer"))?;
            let ro_fac = GetProcAddress(hmod, windows::core::s!("RoGetActivationFactory"))?;
            type RawProc = unsafe extern "system" fn() -> isize;
            Some(CombaseApi {
                create_string: std::mem::transmute::<RawProc, WindowsCreateStringFn>(create),
                delete_string: std::mem::transmute::<RawProc, WindowsDeleteStringFn>(delete),
                get_raw_buffer: std::mem::transmute::<RawProc, WindowsGetStringRawBufferFn>(raw_buf),
                get_activation_factory: std::mem::transmute::<RawProc, RoGetActivationFactoryFn>(ro_fac),
            })
        })
        .as_ref()
}

struct HStringGuard(*mut c_void);

impl HStringGuard {
    fn new(s: &str) -> Option<Self> {
        let api = combase_api()?;
        let utf16: Vec<u16> = s.encode_utf16().collect();
        let mut hstr: *mut c_void = std::ptr::null_mut();
        let hr = unsafe { (api.create_string)(utf16.as_ptr(), utf16.len() as u32, &mut hstr) };
        if hr.is_ok() {
            Some(Self(hstr))
        } else {
            None
        }
    }

    fn as_raw(&self) -> *mut c_void {
        self.0
    }

    fn to_rust_string(&self) -> String {
        if self.0.is_null() {
            return String::new();
        }
        let Some(api) = combase_api() else {
            return String::new();
        };
        let mut len: u32 = 0;
        let ptr = unsafe { (api.get_raw_buffer)(self.0, &mut len) };
        if ptr.is_null() || len == 0 {
            return String::new();
        }
        let slice = unsafe { std::slice::from_raw_parts(ptr, len as usize) };
        String::from_utf16_lossy(slice)
    }
}

impl Drop for HStringGuard {
    fn drop(&mut self) {
        if !self.0.is_null()
            && let Some(api) = combase_api()
        {
            unsafe {
                let _ = (api.delete_string)(self.0);
            }
        }
    }
}

#[repr(C)]
struct IAudioPolicyConfigFactoryVtbl {
    // IUnknown (0..2)
    query_interface: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    // IInspectable (3..5) + 19 methods before slot 25 (6..24) = 22 pointer slots
    _pad: [*const c_void; 22],
    // Slot 25
    set_persisted_default_audio_endpoint:
        unsafe extern "system" fn(*mut c_void, u32, i32, i32, *mut c_void) -> HRESULT,
    // Slot 26
    get_persisted_default_audio_endpoint:
        unsafe extern "system" fn(*mut c_void, u32, i32, i32, *mut *mut c_void) -> HRESULT,
    // Slot 27
    clear_all_persisted_application_default_endpoints:
        unsafe extern "system" fn(*mut c_void) -> HRESULT,
}

struct AudioPolicyConfig {
    raw: *mut c_void,
}

impl AudioPolicyConfig {
    fn try_open() -> Option<Self> {
        let api = combase_api()?;
        let class_id = HStringGuard::new("Windows.Media.Internal.AudioPolicyConfig")?;
        let iids = if os_compat::is_win11_xaml_cached() {
            [IID_AUDIO_POLICY_21H2, IID_AUDIO_POLICY_DOWNLEVEL]
        } else {
            [IID_AUDIO_POLICY_DOWNLEVEL, IID_AUDIO_POLICY_21H2]
        };
        for iid in iids {
            let mut factory: *mut c_void = std::ptr::null_mut();
            let hr = unsafe { (api.get_activation_factory)(class_id.as_raw(), &iid, &mut factory) };
            if hr.is_ok() && !factory.is_null() {
                return Some(Self { raw: factory });
            }
        }
        None
    }

    fn vtbl(&self) -> &IAudioPolicyConfigFactoryVtbl {
        unsafe { &*(*(self.raw as *const *const IAudioPolicyConfigFactoryVtbl)) }
    }

    fn set_app_endpoint(&self, pids: &[u32], imm_device_id: Option<&str>) -> bool {
        let hstr = imm_device_id.and_then(|id| HStringGuard::new(&format_policy_device_id(id)));
        let raw_hstr = hstr
            .as_ref()
            .map_or(std::ptr::null_mut(), HStringGuard::as_raw);
        let mut any_ok = false;
        let vtbl = self.vtbl();
        for &pid in pids {
            if pid == 0 {
                continue;
            }
            unsafe {
                let h1 = (vtbl.set_persisted_default_audio_endpoint)(
                    self.raw,
                    pid,
                    eRender.0,
                    eMultimedia.0,
                    raw_hstr,
                );
                let h2 = (vtbl.set_persisted_default_audio_endpoint)(
                    self.raw,
                    pid,
                    eRender.0,
                    eConsole.0,
                    raw_hstr,
                );
                if h1.is_ok() || h2.is_ok() {
                    any_ok = true;
                }
            }
        }
        any_ok
    }

    fn get_app_endpoint(&self, pid: u32) -> Option<String> {
        if pid == 0 {
            return None;
        }
        let vtbl = self.vtbl();
        for role in [eMultimedia.0, eConsole.0] {
            let mut raw_hstr: *mut c_void = std::ptr::null_mut();
            let hr = unsafe {
                (vtbl.get_persisted_default_audio_endpoint)(
                    self.raw,
                    pid,
                    eRender.0,
                    role,
                    &mut raw_hstr,
                )
            };
            if hr.is_ok() && !raw_hstr.is_null() {
                let guard = HStringGuard(raw_hstr);
                if let Some(parsed) = parse_policy_device_id(&guard.to_rust_string()) {
                    return Some(parsed);
                }
            }
        }
        None
    }

    fn clear_all(&self) -> bool {
        unsafe { (self.vtbl().clear_all_persisted_application_default_endpoints)(self.raw).is_ok() }
    }
}

impl Drop for AudioPolicyConfig {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe {
                let _ = (self.vtbl().release)(self.raw);
            }
        }
    }
}

pub fn format_policy_device_id(imm_device_id: &str) -> String {
    format!("{SWD_PREFIX}{imm_device_id}{DEVINTERFACE_AUDIO_RENDER_SUFFIX}")
}

pub fn parse_policy_device_id(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    let prefix_lower = SWD_PREFIX.to_ascii_lowercase();
    let after_prefix = if lower.starts_with(&prefix_lower) {
        &trimmed[SWD_PREFIX.len()..]
    } else {
        trimmed
    };
    let clean = match after_prefix.find("#{") {
        Some(idx) => &after_prefix[..idx],
        None => after_prefix,
    };
    let clean = clean.trim();
    if clean.is_empty() {
        None
    } else {
        Some(clean.to_string())
    }
}

// ============================================================================
// Mixer State & Core Audio Multi-Endpoint Enumeration
// ============================================================================

struct MixerApp {
    key: String,
    is_system_sounds: bool,
    display_name: String,
    exe_path: String,
    pids: Vec<u32>,
    volume: f32,
    muted: bool,
    peak: f32,
    smooth_peak: f32,
    is_active: bool,
    locked: bool,
    routed_device_id: Option<String>,
    volumes: Vec<ISimpleAudioVolume>,
    meters: Vec<IAudioMeterInformation>,
}

pub struct MixerState {
    pub master_vol: f32,
    pub master_muted: bool,
    master_peak: f32,
    master_smooth_peak: f32,
    master_endpoint: Option<IAudioEndpointVolume>,
    master_meter: Option<IAudioMeterInformation>,
    pub devices: Vec<AudioDevice>,
    pub master_devices_open: bool,
    master_dev_anim: f32,
    master_dev_anim_from: f32,
    master_dev_anim_start: Option<Instant>,
    renaming: Option<DeviceRenameState>,
    pub mic: MicState,
    pub peripherals: Vec<WirelessDeviceBattery>,
    sleep_enabled: bool,
    sleep_custom_input: Option<TextInputState>,
    sleep_custom_error: bool,
    apps: Vec<MixerApp>,
    expanded_route_key: Option<String>,
    route_anim_key: Option<String>,
    route_anim: f32,
    route_anim_from: f32,
    route_anim_start: Option<Instant>,
    policy_available: bool,
    pub drag_target: Option<MixerDragTarget>,
    pub hover_x: i32,
    pub hover_y: i32,
    scroll_y: f32,
    max_scroll: f32,
    work_max_h: i32,
    pending_chime_at: Option<(Instant, i32)>,
    reset_flash_until: Option<Instant>,
}

impl MixerState {
    pub fn open_fresh(cfg: &Config) -> Self {
        let mut st = Self {
            master_vol: 0.5,
            master_muted: false,
            master_peak: 0.0,
            master_smooth_peak: 0.0,
            master_endpoint: None,
            master_meter: None,
            devices: Vec::new(),
            master_devices_open: false,
            master_dev_anim: 0.0,
            master_dev_anim_from: 0.0,
            master_dev_anim_start: None,
            renaming: None,
            mic: MicState::default(),
            peripherals: Vec::new(),
            sleep_enabled: cfg.sleep_timer_enabled,
            sleep_custom_input: None,
            sleep_custom_error: false,
            apps: Vec::new(),
            expanded_route_key: None,
            route_anim_key: None,
            route_anim: 0.0,
            route_anim_from: 0.0,
            route_anim_start: None,
            policy_available: false,
            drag_target: None,
            hover_x: -1,
            hover_y: -1,
            scroll_y: 0.0,
            max_scroll: 0.0,
            work_max_h: MIXER_MAX_H,
            pending_chime_at: None,
            reset_flash_until: None,
        };
        st.refresh(cfg);
        st
    }

    pub fn prewarm_icons(&self, r: &mut FlyoutRenderer) {
        let items: Vec<(String, u32)> = self
            .apps
            .iter()
            .filter(|a| !a.exe_path.is_empty())
            .map(|a| (a.exe_path.clone(), 24))
            .collect();
        if !items.is_empty() {
            r.prewarm_icons(items);
        }
    }

    pub fn refresh(&mut self, cfg: &Config) {
        let ru = cfg.ui_lang == "ru";
        let prev_peaks: HashMap<String, f32> = self
            .apps
            .iter()
            .map(|a| (a.key.clone(), a.smooth_peak))
            .collect();
        let locks = snapshot_locks();
        let policy = AudioPolicyConfig::try_open();
        self.policy_available = policy.is_some();

        let (master_vol, master_muted, master_ep, master_meter, mut devices, mut apps) =
            query_all_endpoints_audio(ru, policy.as_ref(), &locks);

        if cfg.bt_battery_enabled {
            let snap = bt_battery::query_cached_snapshot(false);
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
        self.sleep_enabled = cfg.sleep_timer_enabled;

        for app in &mut apps {
            if let Some(&prev) = prev_peaks.get(&app.key) {
                app.smooth_peak = prev;
            }
            if let Some(lock) = locks.get(&app.key) {
                app.locked = true;
                if should_reapply_lock(app.volume, app.muted, lock) {
                    apply_group_volume(&app.volumes, lock.volume, Some(lock.muted));
                    app.volume = lock.volume;
                    app.muted = lock.muted;
                }
            }
        }

        self.master_vol = master_vol;
        self.master_muted = master_muted;
        self.master_endpoint = master_ep;
        self.master_meter = master_meter;
        self.devices = devices;
        self.apps = apps;

        if let Some(ref open_key) = self.expanded_route_key
            && !self.apps.iter().any(|a| &a.key == open_key)
        {
            self.expanded_route_key = None;
        }
        self.recompute_scroll_bounds();
    }

    /// Samples live peak meters (~30 Hz while mixer is open; zero work when closed).
    pub fn tick_meters(&mut self) -> bool {
        let mut changed = false;
        let master_raw = if self.master_muted {
            0.0
        } else {
            self.master_meter
                .as_ref()
                .and_then(|m| unsafe { m.GetPeakValue().ok() })
                .unwrap_or(0.0)
                .clamp(0.0, 1.0)
        };
        let next_master = smooth_peak(self.master_smooth_peak, master_raw);
        if (next_master - self.master_smooth_peak).abs() > 0.004
            || (master_raw == 0.0 && self.master_smooth_peak > 0.0)
        {
            self.master_peak = master_raw;
            self.master_smooth_peak = next_master;
            changed = true;
        }

        for app in &mut self.apps {
            let raw = if app.muted || self.master_muted {
                0.0
            } else {
                let mut mx = 0.0f32;
                for m in &app.meters {
                    if let Ok(v) = unsafe { m.GetPeakValue() } {
                        mx = mx.max(v);
                    }
                }
                (mx * app.volume).clamp(0.0, 1.0)
            };
            let next = smooth_peak(app.smooth_peak, raw);
            if (next - app.smooth_peak).abs() > 0.004 || (raw == 0.0 && app.smooth_peak > 0.0) {
                app.peak = raw;
                app.smooth_peak = next;
                changed = true;
            }
        }

        if self.mic.tick_meter() {
            changed = true;
        }

        if let Some(until) = self.reset_flash_until
            && Instant::now() >= until
        {
            self.reset_flash_until = None;
            changed = true;
        }

        changed
    }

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

    pub fn is_dragging(&self) -> bool {
        self.drag_target.is_some()
    }

    pub fn is_editing(&self) -> bool {
        self.renaming.is_some() || self.sleep_custom_input.is_some()
    }

    pub fn wants_caret_timer(&self) -> bool {
        self.is_editing()
    }

    pub fn is_animating(&self) -> bool {
        self.master_dev_anim_start.is_some() || self.route_anim_start.is_some()
    }

    pub fn is_meter_active(&self) -> bool {
        self.master_smooth_peak > 0.008
            || self.mic.is_meter_active()
            || self.apps.iter().any(|a| a.smooth_peak > 0.008)
    }

    pub fn set_work_area_height(&mut self, work_h: i32) {
        let capped = ((work_h * 72) / 100).clamp(320, MIXER_MAX_H);
        if capped != self.work_max_h {
            self.work_max_h = capped;
            self.recompute_scroll_bounds();
        }
    }

    fn set_master_devices_open(&mut self, open: bool) {
        if self.master_devices_open == open {
            return;
        }
        self.master_devices_open = open;
        if !open {
            self.renaming = None;
        }
        self.master_dev_anim_from = self.master_dev_anim;
        self.master_dev_anim_start = Some(Instant::now());
    }

    fn set_expanded_route(&mut self, next_key: Option<String>) {
        if self.expanded_route_key == next_key {
            return;
        }
        if let Some(ref k) = next_key {
            self.route_anim_key = Some(k.clone());
            self.route_anim_from = if self.expanded_route_key.is_some() {
                0.0
            } else {
                self.route_anim
            };
        } else {
            self.route_anim_from = self.route_anim;
        }
        self.expanded_route_key = next_key;
        self.route_anim_start = Some(Instant::now());
    }

    /// Advances smooth dropdown expand/collapse animations. Returns `(changed, finished)`.
    pub fn tick_anim(&mut self) -> (bool, bool) {
        let mut changed = false;
        let mut any_finished = false;
        if let Some(start) = self.master_dev_anim_start {
            let target = if self.master_devices_open { 1.0 } else { 0.0 };
            let t = (start.elapsed().as_secs_f32() / DROPDOWN_ANIM_SECS).clamp(0.0, 1.0);
            self.master_dev_anim =
                self.master_dev_anim_from + (target - self.master_dev_anim_from) * ease_out_cubic(t);
            changed = true;
            if t >= 1.0 {
                self.master_dev_anim = target;
                self.master_dev_anim_start = None;
                any_finished = true;
            }
        }
        if let Some(start) = self.route_anim_start {
            let target = if self.expanded_route_key.is_some() {
                1.0
            } else {
                0.0
            };
            let t = (start.elapsed().as_secs_f32() / DROPDOWN_ANIM_SECS).clamp(0.0, 1.0);
            self.route_anim =
                self.route_anim_from + (target - self.route_anim_from) * ease_out_cubic(t);
            changed = true;
            if t >= 1.0 {
                self.route_anim = target;
                self.route_anim_start = None;
                if self.expanded_route_key.is_none() {
                    self.route_anim_key = None;
                }
                any_finished = true;
            }
        }
        if changed {
            self.recompute_scroll_bounds();
        }
        let still_running = self.is_animating();
        (changed, any_finished && !still_running)
    }

    pub fn close_dropdowns(&mut self) -> bool {
        if self.renaming.take().is_some() {
            return true;
        }
        if self.sleep_custom_input.take().is_some() {
            self.sleep_custom_error = false;
            return true;
        }
        if self.master_devices_open || self.expanded_route_key.is_some() {
            self.set_master_devices_open(false);
            self.set_expanded_route(None);
            self.recompute_scroll_bounds();
            true
        } else {
            false
        }
    }

    pub fn on_key_down(&mut self, vk: u16, ctrl: bool, shift: bool, cfg: &Config) -> MixerAction {
        if let Some(ref mut ren) = self.renaming {
            return match handle_inline_text_key(&mut ren.input, vk, ctrl, shift) {
                InlineKeyOutcome::Ignored => MixerAction::None,
                InlineKeyOutcome::Redraw => {
                    ren.error = false;
                    MixerAction::Redraw
                }
                InlineKeyOutcome::Cancel => {
                    self.renaming = None;
                    MixerAction::Redraw
                }
                InlineKeyOutcome::Confirm => self.commit_rename(cfg),
            };
        }
        if let Some(ref mut ti) = self.sleep_custom_input {
            return match handle_inline_text_key(ti, vk, ctrl, shift) {
                InlineKeyOutcome::Ignored => MixerAction::None,
                InlineKeyOutcome::Redraw => {
                    self.sleep_custom_error = false;
                    MixerAction::Redraw
                }
                InlineKeyOutcome::Cancel => {
                    self.sleep_custom_input = None;
                    self.sleep_custom_error = false;
                    MixerAction::Redraw
                }
                InlineKeyOutcome::Confirm => self.commit_custom_sleep(cfg),
            };
        }
        MixerAction::None
    }

    pub fn on_char(&mut self, ch: char) -> bool {
        if ch.is_control() {
            return false;
        }
        let mut buf = [0u8; 4];
        let s = ch.encode_utf8(&mut buf);
        if let Some(ref mut ren) = self.renaming {
            if ren.input.insert_str(s) {
                ren.error = false;
                return true;
            }
            return false;
        }
        if let Some(ref mut ti) = self.sleep_custom_input {
            if ti.insert_str(s) {
                self.sleep_custom_error = false;
                return true;
            }
            return false;
        }
        false
    }

    fn commit_rename(&mut self, cfg: &Config) -> MixerAction {
        let Some(ref mut ren) = self.renaming else {
            return MixerAction::None;
        };
        let trimmed = ren.input.text.trim().to_string();
        if trimmed.is_empty() {
            ren.error = true;
            return MixerAction::Redraw;
        }
        let dev_id = ren.dev_id.clone();
        if rename_audio_device_in_windows(&dev_id, &trimmed) {
            self.renaming = None;
            self.refresh(cfg);
            MixerAction::Redraw
        } else {
            if let Some(ref mut ren) = self.renaming {
                ren.error = true;
            }
            MixerAction::Redraw
        }
    }

    fn commit_custom_sleep(&mut self, cfg: &Config) -> MixerAction {
        let Some(ref ti) = self.sleep_custom_input else {
            return MixerAction::None;
        };
        if let Some(secs) = crate::flyouts::sleep_timer::parse_duration_secs(&ti.text) {
            crate::flyouts::sleep_timer::start_secs(secs, cfg);
            self.sleep_custom_input = None;
            self.sleep_custom_error = false;
            MixerAction::Redraw
        } else {
            self.sleep_custom_error = true;
            MixerAction::Redraw
        }
    }

    fn current_master_drop_height(&self) -> f32 {
        if self.master_dev_anim <= 0.005 || self.devices.is_empty() {
            return 0.0;
        }
        let full = (self.devices.len().min(6) as f32) * 30.0 + 10.0;
        full * self.master_dev_anim.clamp(0.0, 1.0)
    }

    fn master_section_height(&self) -> f32 {
        MASTER_BASE_H + self.current_master_drop_height()
    }

    fn extra_top_height(&self) -> f32 {
        let mut h = 0.0f32;
        if self.mic.available {
            h += MIC_STRIP_H + 8.0;
        }
        if !self.peripherals.is_empty() {
            h += 34.0;
        }
        if self.sleep_enabled {
            h += crate::flyouts::sleep_timer::SLEEP_CARD_H + 8.0;
        }
        h
    }

    fn route_dropdown_height(&self, app: &MixerApp) -> f32 {
        let matches_key = self.expanded_route_key.as_deref() == Some(app.key.as_str())
            || (self.route_anim > 0.005 && self.route_anim_key.as_deref() == Some(app.key.as_str()));
        if matches_key && self.route_anim > 0.005 {
            let rows = (1 + self.devices.len().min(6)) as f32;
            let full = rows * DROPDOWN_ROW_H + DROPDOWN_PAD * 2.0 + 4.0;
            full * self.route_anim.clamp(0.0, 1.0)
        } else {
            0.0
        }
    }

    fn total_content_height(&self) -> f32 {
        if self.apps.is_empty() {
            return 72.0;
        }
        let mut h = 0.0f32;
        for (i, app) in self.apps.iter().enumerate() {
            h += APP_CARD_H + self.route_dropdown_height(app);
            if i + 1 < self.apps.len() {
                h += APP_CARD_GAP;
            }
        }
        h + 6.0
    }

    pub fn desired_size(&self) -> (i32, i32) {
        let chrome = HEADER_H + self.master_section_height() + self.extra_top_height() + 26.0 + FOOTER_H;
        let ideal = (chrome + self.total_content_height()).ceil() as i32;
        (MIXER_W, ideal.clamp(MIXER_MIN_H, self.work_max_h))
    }

    fn list_viewport(&self, h: i32) -> (f32, f32) {
        let top = HEADER_H + self.master_section_height() + self.extra_top_height() + 22.0;
        let bottom = (h as f32) - FOOTER_H - 4.0;
        (top, (bottom - top).max(40.0))
    }

    fn recompute_scroll_bounds(&mut self) {
        let (_, h) = self.desired_size();
        let (_, vp_h) = self.list_viewport(h);
        self.max_scroll = (self.total_content_height() - vp_h).max(0.0);
        self.scroll_y = self.scroll_y.clamp(0.0, self.max_scroll);
    }

    pub fn render(&self, r: &mut FlyoutRenderer, cfg: &Config, w: i32, h: i32) {
        let pal = r.palette(cfg);
        let ru = cfg.ui_lang == "ru";
        let wf = w as f32;
        let hf = h as f32;

        // Top header: title + Reset All button
        r.draw_text(
            if ru { "Микшер громкости" } else { "Volume Mixer" },
            16.0,
            10.0,
            wf - 148.0,
            28.0,
            FontKind::Title,
            TextAlign::Left,
            pal.text,
        );

        let reset_x = wf - 126.0;
        let reset_y = 11.0;
        let reset_w = 112.0;
        let reset_h = 26.0;
        let reset_hov = self.hit_rect(reset_x, reset_y, reset_w, reset_h);
        let reset_flashing = self
            .reset_flash_until
            .is_some_and(|t| Instant::now() < t);
        r.fill_rounded_rect(
            reset_x,
            reset_y,
            reset_w,
            reset_h,
            8.0,
            if reset_flashing {
                pal.accent_soft
            } else if reset_hov {
                pal.card_hover
            } else {
                pal.card_bg
            },
        );
        if reset_hov || reset_flashing {
            r.stroke_rounded_rect(
                reset_x,
                reset_y,
                reset_w,
                reset_h,
                8.0,
                1.0,
                if reset_flashing { pal.accent } else { pal.border },
            );
        }
        let reset_label = if reset_flashing {
            if ru { "Сброшено ✓" } else { "Reset ✓" }
        } else if ru {
            "Сбросить всё"
        } else {
            "Reset all"
        };
        r.draw_text(
            reset_label,
            reset_x + 4.0,
            reset_y,
            reset_w - 8.0,
            reset_h,
            FontKind::Xs,
            TextAlign::Center,
            if reset_flashing {
                pal.accent
            } else if reset_hov {
                pal.text
            } else {
                pal.muted
            },
        );

        // Master volume card
        let master_y = HEADER_H;
        let master_h = self.master_section_height() - 6.0;
        r.fill_rounded_rect(14.0, master_y, wf - 28.0, master_h, 12.0, pal.card_bg);
        r.stroke_rounded_rect(14.0, master_y, wf - 28.0, master_h, 12.0, 1.0, pal.border);

        // Active default device selector row inside master card
        let active_dev = self.devices.iter().find(|d| d.is_default);
        let dev_name = active_dev
            .map(|d| d.name.as_str())
            .unwrap_or(if ru { "Устройство не найдено" } else { "No output device" });
        let dev_row_hov = self.hit_rect(18.0, master_y + 4.0, wf - 36.0, 28.0);
        if dev_row_hov {
            r.fill_rounded_rect(18.0, master_y + 4.0, wf - 36.0, 28.0, 8.0, pal.card_hover);
        }
        let hdr_bat_w = if cfg.bt_battery_enabled
            && let Some(pct) = active_dev.and_then(|d| d.battery_pct)
        {
            bt_battery::draw_battery_badge(r, wf - 46.0, master_y + 18.0, pct, pal) + 8.0
        } else {
            0.0
        };
        r.draw_text(
            dev_name,
            26.0,
            master_y + 4.0,
            (wf - 74.0 - hdr_bat_w).max(60.0),
            28.0,
            FontKind::Sm,
            TextAlign::Left,
            pal.text,
        );
        r.draw_text(
            if self.master_devices_open { "▴" } else { "▾" },
            wf - 44.0,
            master_y + 4.0,
            22.0,
            28.0,
            FontKind::Sm,
            TextAlign::Center,
            pal.muted,
        );

        let mut cy = master_y + 34.0;
        let mut rename_tip: Option<(f32, f32, f32, String)> = None;
        let master_drop_h = self.current_master_drop_height();
        if master_drop_h > 1.0 {
            r.push_clip(18.0, cy, wf - 36.0, master_drop_h);
            for (idx, dev) in self.devices.iter().take(6).enumerate() {
                let ry = cy + (idx as f32) * 30.0;
                if let Some(ref ren) = self.renaming
                    && ren.dev_id == dev.id
                {
                    let is_dark = pal.text.r > 0.5;
                    let field_bg = if is_dark {
                        RgbaF::new(0.05, 0.07, 0.11, 0.80)
                    } else {
                        RgbaF::new(1.0, 1.0, 1.0, 0.92)
                    };
                    let btn_sz = 20.0;
                    let cancel_x = wf - 24.0 - btn_sz;
                    let ok_x = cancel_x - 4.0 - btn_sz;
                    let in_x = 22.0;
                    let in_w = (ok_x - in_x - 5.0).max(80.0);
                    r.fill_rounded_rect(in_x, ry + 1.0, in_w, 24.0, 6.0, field_bg);
                    r.stroke_rounded_rect(
                        in_x,
                        ry + 1.0,
                        in_w,
                        24.0,
                        6.0,
                        1.1,
                        if ren.error { pal.danger } else { pal.accent },
                    );
                    let tx = in_x + 6.0;
                    let tw = (in_w - 12.0).max(24.0);
                    r.push_clip(in_x + 2.0, ry + 1.0, in_w - 4.0, 24.0);
                    if let Some((s, e)) = ren.input.selection_range() {
                        let x1 = r.measure_text_x(&ren.input.text, s, FontKind::Xs);
                        let x2 = r.measure_text_x(&ren.input.text, e, FontKind::Xs);
                        r.fill_rounded_rect(
                            tx + x1,
                            ry + 4.0,
                            (x2 - x1).max(2.0),
                            18.0,
                            2.0,
                            pal.accent_soft,
                        );
                    }
                    r.draw_text(&ren.input.text, tx, ry + 1.0, tw, 24.0, FontKind::Xs, TextAlign::Left, pal.text);
                    if ren.input.is_caret_visible() {
                        let cx = tx + r.measure_text_x(&ren.input.text, ren.input.caret, FontKind::Xs).min(tw);
                        r.draw_line(cx, ry + 5.0, cx, ry + 21.0, 1.3, pal.accent);
                    }
                    r.pop_clip();

                    let ok_hov = self.hit_rect(ok_x, ry + 3.0, btn_sz, btn_sz);
                    r.fill_rounded_rect(
                        ok_x,
                        ry + 3.0,
                        btn_sz,
                        btn_sz,
                        5.0,
                        if ok_hov {
                            RgbaF::new(pal.accent.r, pal.accent.g, pal.accent.b, 0.30)
                        } else {
                            pal.accent_soft
                        },
                    );
                    draw_check_glyph(r, ok_x + btn_sz * 0.5, ry + 13.0, pal.accent);

                    let c_hov = self.hit_rect(cancel_x, ry + 3.0, btn_sz, btn_sz);
                    r.fill_rounded_rect(
                        cancel_x,
                        ry + 3.0,
                        btn_sz,
                        btn_sz,
                        5.0,
                        if c_hov { pal.card_hover } else { pal.track_bg },
                    );
                    draw_cross_glyph(
                        r,
                        cancel_x + btn_sz * 0.5,
                        ry + 13.0,
                        if c_hov { pal.text } else { pal.muted },
                    );
                    continue;
                }

                let hov = self.hit_rect(22.0, ry, wf - 44.0, 26.0);
                if dev.is_default || hov {
                    r.fill_rounded_rect(
                        22.0,
                        ry,
                        wf - 44.0,
                        26.0,
                        7.0,
                        if dev.is_default {
                            pal.accent_soft
                        } else {
                            pal.card_hover
                        },
                    );
                }
                let dev_bat_w = if cfg.bt_battery_enabled
                    && let Some(pct) = dev.battery_pct
                {
                    bt_battery::draw_battery_badge(r, wf - 28.0, ry + 13.0, pct, pal) + 8.0
                } else {
                    0.0
                };
                let pen_sz = 20.0;
                let pen_x = wf - 26.0 - dev_bat_w - pen_sz;
                let pen_y = ry + 3.0;
                let pen_hov = self.hit_rect(pen_x, pen_y, pen_sz, pen_sz);
                if pen_hov {
                    r.fill_rounded_rect(pen_x, pen_y, pen_sz, pen_sz, 5.0, pal.accent_soft);
                    rename_tip = Some((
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
                    30.0,
                    ry,
                    (pen_x - 34.0).max(50.0),
                    26.0,
                    FontKind::Xs,
                    TextAlign::Left,
                    if dev.is_default { pal.text } else { pal.muted },
                );
            }
            r.pop_clip();
            cy += master_drop_h;
        }

        // Master mute + slider + live meter + percent
        let mute_hov = self.hit_rect(22.0, cy + 4.0, 32.0, 32.0);
        r.fill_rounded_rect(
            22.0,
            cy + 4.0,
            32.0,
            32.0,
            8.0,
            if self.master_muted {
                pal.accent_soft
            } else if mute_hov {
                pal.card_hover
            } else {
                RgbaF::new(0.0, 0.0, 0.0, 0.0)
            },
        );
        draw_speaker_glyph(
            r,
            38.0,
            cy + 20.0,
            self.master_muted,
            self.master_vol,
            pal.text,
            pal.danger,
        );

        let m_track_x = 62.0;
        let m_track_w = wf - 126.0;
        let m_track_y = cy + 20.0;
        draw_peak_bar(
            r,
            m_track_x,
            m_track_y + 7.0,
            m_track_w,
            self.master_smooth_peak,
            pal,
        );
        draw_slider(
            r,
            m_track_x,
            m_track_y,
            m_track_w,
            if self.master_muted { 0.0 } else { self.master_vol },
            pal,
            self.drag_target == Some(MixerDragTarget::Master),
        );
        let mpct = format!("{}%", (self.master_vol * 100.0).round() as i32);
        r.draw_text(
            &mpct,
            wf - 60.0,
            cy + 4.0,
            40.0,
            32.0,
            FontKind::Sm,
            TextAlign::Right,
            pal.text,
        );

        // Optional microphone + wireless peripherals cards below master
        let mut extra_y = HEADER_H + self.master_section_height();
        let mut mic_tip: Option<(f32, f32, String)> = None;
        if cfg.mic_control_enabled && self.mic.available {
            let lay = MicStripLayout::compute(14.0, extra_y, wf - 28.0);
            mic_tip = mic::render_mic_strip(
                r,
                &self.mic,
                &lay,
                self.hover_x,
                self.hover_y,
                self.drag_target == Some(MixerDragTarget::Mic),
                cfg.mic_mute_all,
                &cfg.mic_hotkey,
                pal,
                ru,
            );
            extra_y += MIC_STRIP_H + 8.0;
        }
        if cfg.bt_battery_enabled && !self.peripherals.is_empty() {
            bt_battery::render_peripherals_strip(
                r,
                &self.peripherals,
                14.0,
                extra_y,
                wf - 28.0,
                pal,
            );
            extra_y += 34.0;
        }
        let mut sleep_tip: Option<(f32, f32, f32, String)> = None;
        if cfg.sleep_timer_enabled {
            let snap = crate::flyouts::sleep_timer::snapshot();
            let lay = crate::flyouts::sleep_timer::SleepCardLayout::compute(14.0, extra_y, wf - 28.0);
            sleep_tip = crate::flyouts::sleep_timer::render_sleep_card(
                r,
                &snap,
                &lay,
                self.hover_x,
                self.hover_y,
                cfg,
                self.sleep_custom_input.as_ref(),
                self.sleep_custom_error,
                pal,
                ru,
            );
        }

        // Section label above app list
        let (vp_top, vp_h) = self.list_viewport(h);
        r.draw_text(
            if ru { "Программы" } else { "Applications" },
            18.0,
            vp_top - 20.0,
            wf - 36.0,
            18.0,
            FontKind::Xs,
            TextAlign::Left,
            pal.muted,
        );

        // Scrollable applications area
        let has_scroll = self.max_scroll > 0.5;
        let card_right_pad = if has_scroll { 24.0 } else { 14.0 };
        let card_w = wf - 14.0 - card_right_pad;

        let mut lock_tooltip: Option<(f32, f32, bool)> = None;
        r.push_clip(0.0, vp_top, wf, vp_h);
        if self.apps.is_empty() {
            r.draw_text(
                if ru {
                    "Нет программ со звуком"
                } else {
                    "No active audio apps"
                },
                18.0,
                vp_top + 18.0,
                wf - 36.0,
                28.0,
                FontKind::Sm,
                TextAlign::Center,
                pal.muted,
            );
        } else {
            let mut ay = vp_top - self.scroll_y;
            for (i, app) in self.apps.iter().enumerate() {
                let drop_h = self.route_dropdown_height(app);
                let total_h = APP_CARD_H + drop_h;
                if ay + total_h >= vp_top - 8.0
                    && ay <= vp_top + vp_h + 8.0
                    && let Some(tip) = self.render_app_card(
                        r,
                        i,
                        app,
                        14.0,
                        ay,
                        card_w,
                        total_h,
                        pal,
                        ru,
                        vp_top,
                        vp_top + vp_h,
                    )
                {
                    lock_tooltip = Some(tip);
                }
                ay += total_h + APP_CARD_GAP;
            }
        }
        r.pop_clip();

        if let Some((rx, ry, rw, tip)) = rename_tip {
            mic::draw_tooltip_pill(r, rx, ry, rw, &tip, wf, pal);
        } else if let Some((lx, ly, locked)) = lock_tooltip {
            let tip = if locked {
                if ru {
                    "Громкость зафиксирована"
                } else {
                    "Volume locked"
                }
            } else if ru {
                "Зафиксировать громкость"
            } else {
                "Lock volume"
            };
            mic::draw_tooltip_pill(r, lx, ly, 24.0, tip, wf, pal);
        } else if let Some((mx, my, tip)) = mic_tip {
            mic::draw_tooltip_pill(r, mx, my, 28.0, &tip, wf, pal);
        } else if let Some((sx, sy, sw, tip)) = sleep_tip {
            mic::draw_tooltip_pill(r, sx, sy, sw, &tip, wf, pal);
        }

        // Scrollbar thumb when content overflows
        if has_scroll {
            let track_h = (vp_h - 8.0).max(24.0);
            let total_h = self.total_content_height().max(vp_h);
            let thumb_h = ((vp_h / total_h) * track_h).clamp(24.0, track_h);
            let ratio = (self.scroll_y / self.max_scroll).clamp(0.0, 1.0);
            let thumb_y = vp_top + 4.0 + ratio * (track_h - thumb_h);
            let sb_x = wf - 10.0;
            r.fill_rounded_rect(sb_x, vp_top + 4.0, 4.0, track_h, 2.0, pal.track_bg);
            r.fill_rounded_rect(
                sb_x,
                thumb_y,
                4.0,
                thumb_h,
                2.0,
                if matches!(self.drag_target, Some(MixerDragTarget::Scrollbar { .. })) {
                    pal.accent
                } else {
                    pal.muted
                },
            );
        }

        // Footer: back to quick Volume + Sound Settings
        let fy = hf - FOOTER_H + 6.0;
        r.draw_line(16.0, fy - 5.0, wf - 16.0, fy - 5.0, 1.0, pal.divider);
        let btn_w = (wf - 36.0) * 0.5;
        let left_x = 14.0;
        let right_x = left_x + btn_w + 8.0;

        let back_hov = self.hit_rect(left_x, fy, btn_w, 28.0);
        if back_hov {
            r.fill_rounded_rect(left_x, fy, btn_w, 28.0, 8.0, pal.card_hover);
            r.stroke_rounded_rect(left_x, fy, btn_w, 28.0, 8.0, 1.0, pal.border);
        }
        r.draw_text(
            if ru { "← Громкость" } else { "← Volume" },
            left_x + 8.0,
            fy,
            btn_w - 16.0,
            28.0,
            FontKind::Sm,
            TextAlign::Left,
            if back_hov { pal.text } else { pal.muted },
        );

        let set_hov = self.hit_rect(right_x, fy, btn_w, 28.0);
        if set_hov {
            r.fill_rounded_rect(right_x, fy, btn_w, 28.0, 8.0, pal.card_hover);
            r.stroke_rounded_rect(right_x, fy, btn_w, 28.0, 8.0, 1.0, pal.border);
        }
        r.draw_text(
            if ru {
                "Параметры звука"
            } else {
                "Sound settings"
            },
            right_x + 8.0,
            fy,
            btn_w - 16.0,
            28.0,
            FontKind::Sm,
            TextAlign::Right,
            if set_hov { pal.text } else { pal.muted },
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn render_app_card(
        &self,
        r: &mut FlyoutRenderer,
        idx: usize,
        app: &MixerApp,
        x: f32,
        y: f32,
        w: f32,
        total_h: f32,
        pal: ThemePalette,
        ru: bool,
        vp_top: f32,
        vp_bottom: f32,
    ) -> Option<(f32, f32, bool)> {
        r.fill_rounded_rect(x, y, w, total_h, 11.0, pal.card_bg);
        r.stroke_rounded_rect(x, y, w, total_h, 11.0, 1.0, pal.border);

        // App icon (real executable icon or system sounds glyph)
        let icon_x = x + 10.0;
        let icon_y = y + 9.0;
        let drawn_icon = !app.exe_path.is_empty()
            && r.draw_file_icon(&app.exe_path, icon_x, icon_y, 20.0);
        if !drawn_icon {
            r.fill_rounded_rect(icon_x, icon_y, 20.0, 20.0, 5.0, pal.accent_soft);
            draw_speaker_glyph(
                r,
                icon_x + 10.0,
                icon_y + 10.0,
                false,
                0.7,
                pal.accent,
                pal.danger,
            );
        }

        // Right-side controls on top row: Lock button + Per-app Output Device selector
        let can_route = self.policy_available && !app.is_system_sounds && !self.devices.is_empty();
        let route_w = if can_route { 132.0 } else { 0.0 };
        let lock_w = 24.0;
        let route_x = x + w - route_w - 8.0;
        let lock_x = if can_route {
            route_x - lock_w - 6.0
        } else {
            x + w - lock_w - 8.0
        };

        let name_x = icon_x + 26.0;
        let name_w = (lock_x - name_x - 6.0).max(40.0);
        r.draw_text(
            &app.display_name,
            name_x,
            y + 8.0,
            name_w,
            22.0,
            FontKind::Sm,
            TextAlign::Left,
            pal.text,
        );

        // Volume lock button
        let lock_y = y + 7.0;
        let lock_visible = lock_y + 24.0 > vp_top && lock_y < vp_bottom;
        let lock_hov = lock_visible
            && (self.hover_y as f32) >= vp_top
            && (self.hover_y as f32) <= vp_bottom
            && self.hit_rect(lock_x, lock_y, lock_w, 24.0);
        if app.locked || lock_hov {
            r.fill_rounded_rect(
                lock_x,
                lock_y,
                lock_w,
                24.0,
                6.0,
                if app.locked {
                    pal.accent_soft
                } else {
                    pal.card_hover
                },
            );
            if app.locked {
                r.stroke_rounded_rect(lock_x, lock_y, lock_w, 24.0, 6.0, 1.0, pal.accent);
            }
        }
        let hole_color = if pal.text.r > 0.5 {
            RgbaF::new(0.08, 0.10, 0.14, 0.95)
        } else {
            RgbaF::new(0.98, 0.99, 1.0, 0.98)
        };
        draw_lock_glyph(
            r,
            lock_x + lock_w * 0.5,
            lock_y + 12.0,
            app.locked,
            if app.locked {
                pal.accent
            } else if lock_hov {
                pal.text
            } else {
                pal.muted
            },
            hole_color,
        );
        let lock_tip = lock_hov.then_some((lock_x, lock_y, app.locked));

        // Per-app output device button
        if can_route {
            let route_y = y + 7.0;
            let route_open = self.expanded_route_key.as_deref() == Some(app.key.as_str());
            let route_hov = self.hit_rect(route_x, route_y, route_w, 24.0);
            let custom_routed = app.routed_device_id.is_some();
            r.fill_rounded_rect(
                route_x,
                route_y,
                route_w,
                24.0,
                6.0,
                if route_open || custom_routed {
                    pal.accent_soft
                } else if route_hov {
                    pal.card_hover
                } else {
                    pal.card_bg
                },
            );
            r.stroke_rounded_rect(
                route_x,
                route_y,
                route_w,
                24.0,
                6.0,
                1.0,
                if route_open { pal.accent } else { pal.border },
            );
            let dev_label = app
                .routed_device_id
                .as_deref()
                .and_then(|id| self.devices.iter().find(|d| d.id == id))
                .map(|d| short_device_label(&d.name))
                .unwrap_or_else(|| {
                    if ru {
                        "По умолчанию".to_string()
                    } else {
                        "Default".to_string()
                    }
                });
            r.draw_text(
                &dev_label,
                route_x + 7.0,
                route_y,
                route_w - 22.0,
                24.0,
                FontKind::Xs,
                TextAlign::Left,
                if custom_routed { pal.text } else { pal.muted },
            );
            r.draw_text(
                if route_open { "▴" } else { "▾" },
                route_x + route_w - 16.0,
                route_y,
                14.0,
                24.0,
                FontKind::Xs,
                TextAlign::Center,
                pal.muted,
            );
        }

        // Bottom row: mute button + slider + live peak meter + percent
        let mute_x = x + 8.0;
        let mute_y = y + 38.0;
        let mute_hov = self.hit_rect(mute_x, mute_y, 26.0, 26.0);
        if app.muted || mute_hov {
            r.fill_rounded_rect(
                mute_x,
                mute_y,
                26.0,
                26.0,
                7.0,
                if app.muted {
                    pal.accent_soft
                } else {
                    pal.card_hover
                },
            );
        }
        draw_speaker_glyph(
            r,
            mute_x + 13.0,
            mute_y + 13.0,
            app.muted,
            app.volume,
            pal.muted,
            pal.danger,
        );

        let slider_x = x + 42.0;
        let slider_w = w - 92.0;
        let slider_y = y + 50.0;
        draw_peak_bar(r, slider_x, slider_y + 7.0, slider_w, app.smooth_peak, pal);
        draw_slider(
            r,
            slider_x,
            slider_y,
            slider_w,
            if app.muted { 0.0 } else { app.volume },
            pal,
            self.drag_target == Some(MixerDragTarget::App(idx)),
        );

        let pct = format!("{}%", (app.volume * 100.0).round() as i32);
        r.draw_text(
            &pct,
            x + w - 44.0,
            y + 38.0,
            36.0,
            24.0,
            FontKind::Xs,
            TextAlign::Right,
            pal.muted,
        );

        // Inline device dropdown for this app when expanded (smoothly clipped)
        let route_drop_h = self.route_dropdown_height(app);
        if route_drop_h > 1.0 {
            r.push_clip(x, y + APP_CARD_H, w, route_drop_h);
            let mut dy = y + APP_CARD_H + 2.0;
            r.draw_line(x + 10.0, dy - 2.0, x + w - 10.0, dy - 2.0, 1.0, pal.divider);
            dy += DROPDOWN_PAD - 2.0;

            let is_def = app.routed_device_id.is_none();
            let def_hov = self.hit_rect(x + 8.0, dy, w - 16.0, DROPDOWN_ROW_H - 2.0);
            if is_def || def_hov {
                r.fill_rounded_rect(
                    x + 8.0,
                    dy,
                    w - 16.0,
                    DROPDOWN_ROW_H - 2.0,
                    6.0,
                    if is_def { pal.accent_soft } else { pal.card_hover },
                );
            }
            r.draw_text(
                if ru {
                    "По умолчанию (системное)"
                } else {
                    "Default (system output)"
                },
                x + 16.0,
                dy,
                w - 32.0,
                DROPDOWN_ROW_H - 2.0,
                FontKind::Xs,
                TextAlign::Left,
                if is_def { pal.text } else { pal.muted },
            );
            dy += DROPDOWN_ROW_H;

            for dev in self.devices.iter().take(6) {
                let selected = app.routed_device_id.as_deref() == Some(dev.id.as_str());
                let hov = self.hit_rect(x + 8.0, dy, w - 16.0, DROPDOWN_ROW_H - 2.0);
                if selected || hov {
                    r.fill_rounded_rect(
                        x + 8.0,
                        dy,
                        w - 16.0,
                        DROPDOWN_ROW_H - 2.0,
                        6.0,
                        if selected {
                            pal.accent_soft
                        } else {
                            pal.card_hover
                        },
                    );
                }
                r.draw_text(
                    &dev.name,
                    x + 16.0,
                    dy,
                    w - 32.0,
                    DROPDOWN_ROW_H - 2.0,
                    FontKind::Xs,
                    TextAlign::Left,
                    if selected { pal.text } else { pal.muted },
                );
                dy += DROPDOWN_ROW_H;
            }
            r.pop_clip();
        }
        lock_tip
    }

    pub fn on_mouse_down(&mut self, x: i32, y: i32, w: i32, h: i32, cfg: &Config) -> MixerAction {
        let wf = w as f32;
        let hf = h as f32;
        let xf = x as f32;
        let yf = y as f32;

        // Header "Reset all" button
        if xf >= wf - 126.0 && xf <= wf - 14.0 && (11.0..=37.0).contains(&yf) {
            if let Some(policy) = AudioPolicyConfig::try_open() {
                let _ = policy.clear_all();
            }
            clear_all_locks();
            for app in &mut self.apps {
                app.locked = false;
                app.routed_device_id = None;
            }
            self.expanded_route_key = None;
            self.reset_flash_until = Some(Instant::now() + Duration::from_millis(1400));
            self.refresh(cfg);
            return MixerAction::ResizeRedraw;
        }

        // Master device header toggle (smooth animation)
        let master_y = HEADER_H;
        if xf >= 18.0 && xf <= wf - 18.0 && yf >= master_y + 4.0 && yf <= master_y + 32.0 {
            let next_open = !self.master_devices_open;
            self.set_master_devices_open(next_open);
            self.set_expanded_route(None);
            self.recompute_scroll_bounds();
            return MixerAction::Redraw;
        }

        let mut cy = master_y + 34.0;
        let master_drop_h = self.current_master_drop_height();
        if master_drop_h > 1.0 {
            if self.master_devices_open && yf >= cy && yf <= cy + master_drop_h {
                for (idx, dev) in self.devices.iter().take(6).enumerate() {
                    let ry = cy + (idx as f32) * 30.0;
                    if yf >= ry && yf <= ry + 26.0 && xf >= 22.0 && xf <= wf - 22.0 {
                        if let Some(ref ren) = self.renaming
                            && ren.dev_id == dev.id
                        {
                            let btn_sz = 20.0;
                            let cancel_x = wf - 24.0 - btn_sz;
                            let ok_x = cancel_x - 4.0 - btn_sz;
                            if xf >= ok_x && xf <= ok_x + btn_sz {
                                return self.commit_rename(cfg);
                            }
                            if xf >= cancel_x && xf <= cancel_x + btn_sz {
                                self.renaming = None;
                                return MixerAction::Redraw;
                            }
                            return MixerAction::FocusRedraw;
                        }

                        let dev_bat_w = if cfg.bt_battery_enabled && dev.battery_pct.is_some() {
                            42.0
                        } else {
                            0.0
                        };
                        let pen_sz = 20.0;
                        let pen_x = wf - 26.0 - dev_bat_w - pen_sz;
                        if xf >= pen_x - 2.0 && xf <= pen_x + pen_sz + 2.0 {
                            let mut ti = TextInputState::new();
                            ti.insert_str(&dev.desc);
                            ti.select_all();
                            self.sleep_custom_input = None;
                            self.sleep_custom_error = false;
                            self.renaming = Some(DeviceRenameState {
                                dev_id: dev.id.clone(),
                                input: ti,
                                error: false,
                            });
                            return MixerAction::FocusRedraw;
                        }

                        let id = dev.id.clone();
                        let _ = set_default_audio_device(&id);
                        self.set_master_devices_open(false);
                        self.refresh(cfg);
                        return MixerAction::Redraw;
                    }
                }
            }
            cy += master_drop_h;
        }

        // Master mute button
        if yf >= cy + 2.0 && yf <= cy + 38.0 && (20.0..=56.0).contains(&xf) {
            if !(self.master_muted && (self.master_vol * 100.0).round() == 0.0) {
                self.master_muted = !self.master_muted;
                self.apply_master_mute();
            }
            return MixerAction::Redraw;
        }
        // Master slider
        let m_track_x = 62.0;
        let m_track_w = wf - 126.0;
        if yf >= cy && yf <= cy + 40.0 && xf >= m_track_x - 8.0 && xf <= m_track_x + m_track_w + 8.0
        {
            self.pending_chime_at = None;
            self.apply_master_slider((xf - m_track_x) / m_track_w);
            self.drag_target = Some(MixerDragTarget::Master);
            return MixerAction::Redraw;
        }

        // Microphone strip + Sleep timer card
        let mut extra_y = HEADER_H + self.master_section_height();
        if cfg.mic_control_enabled && self.mic.available {
            let lay = MicStripLayout::compute(14.0, extra_y, wf - 28.0);
            if yf >= lay.mute_y - 2.0
                && yf <= lay.mute_y + lay.mute_size + 2.0
                && xf >= lay.mute_x - 2.0
                && xf <= lay.mute_x + lay.mute_size + 2.0
            {
                self.mic.toggle_mute(cfg.mic_mute_all);
                return MixerAction::Redraw;
            }
            if lay.hit_listen(xf, yf) {
                self.mic.toggle_listen();
                return MixerAction::Redraw;
            }
            if yf >= lay.y + 18.0
                && yf <= lay.y + MIC_STRIP_H
                && xf >= lay.slider_x - 8.0
                && xf <= lay.slider_x + lay.slider_w + 8.0
            {
                self.mic
                    .apply_slider((xf - lay.slider_x) / lay.slider_w, cfg.mic_mute_all);
                self.drag_target = Some(MixerDragTarget::Mic);
                return MixerAction::Redraw;
            }
            extra_y += MIC_STRIP_H + 8.0;
        }
        if cfg.bt_battery_enabled && !self.peripherals.is_empty() {
            extra_y += 34.0;
        }
        if cfg.sleep_timer_enabled {
            let lay = crate::flyouts::sleep_timer::SleepCardLayout::compute(14.0, extra_y, wf - 28.0);
            if let Some(act) = lay.hit_test(
                xf,
                yf,
                crate::flyouts::sleep_timer::is_active(),
                self.sleep_custom_input.is_some(),
            ) {
                match act {
                    crate::flyouts::sleep_timer::SleepCardAction::StartMinutes(m) => {
                        crate::flyouts::sleep_timer::start(m, cfg);
                    }
                    crate::flyouts::sleep_timer::SleepCardAction::OpenCustom => {
                        self.renaming = None;
                        self.sleep_custom_input = Some(TextInputState::new());
                        self.sleep_custom_error = false;
                        return MixerAction::FocusRedraw;
                    }
                    crate::flyouts::sleep_timer::SleepCardAction::FocusCustomInput => {
                        return MixerAction::FocusRedraw;
                    }
                    crate::flyouts::sleep_timer::SleepCardAction::ConfirmCustom => {
                        return self.commit_custom_sleep(cfg);
                    }
                    crate::flyouts::sleep_timer::SleepCardAction::CancelCustom => {
                        self.sleep_custom_input = None;
                        self.sleep_custom_error = false;
                    }
                    crate::flyouts::sleep_timer::SleepCardAction::ExtendMinutes(m) => {
                        crate::flyouts::sleep_timer::extend(m);
                    }
                    crate::flyouts::sleep_timer::SleepCardAction::Cancel => {
                        crate::flyouts::sleep_timer::cancel();
                        self.refresh(cfg);
                    }
                }
                return MixerAction::Redraw;
            }
        }

        // Footer buttons
        let fy = hf - FOOTER_H + 6.0;
        if yf >= fy && yf <= fy + 30.0 {
            let btn_w = (wf - 36.0) * 0.5;
            if xf >= 14.0 && xf <= 14.0 + btn_w {
                return MixerAction::OpenVolume;
            }
            if xf >= 22.0 + btn_w && xf <= wf - 14.0 {
                open_shell_uri("ms-settings:sound");
                return MixerAction::Close;
            }
        }

        // Scrollable app list
        let (vp_top, vp_h) = self.list_viewport(h);
        if yf >= vp_top && yf <= vp_top + vp_h {
            // Scrollbar drag
            if self.max_scroll > 0.5 && xf >= wf - 18.0 {
                let track_h = (vp_h - 8.0).max(24.0);
                let total_h = self.total_content_height().max(vp_h);
                let thumb_h = ((vp_h / total_h) * track_h).clamp(24.0, track_h);
                let ratio = (self.scroll_y / self.max_scroll).clamp(0.0, 1.0);
                let thumb_y = vp_top + 4.0 + ratio * (track_h - thumb_h);
                let grab_offset = if yf >= thumb_y && yf <= thumb_y + thumb_h {
                    (yf - thumb_y).round() as i32
                } else {
                    (thumb_h * 0.5).round() as i32
                };
                self.drag_target = Some(MixerDragTarget::Scrollbar { grab_offset });
                self.apply_scrollbar_drag(y, h, grab_offset);
                return MixerAction::Redraw;
            }

            let card_right_pad = if self.max_scroll > 0.5 { 24.0 } else { 14.0 };
            let card_x = 14.0;
            let card_w = wf - 14.0 - card_right_pad;
            let mut ay = vp_top - self.scroll_y;

            for i in 0..self.apps.len() {
                let drop_h = self.route_dropdown_height(&self.apps[i]);
                let total_h = APP_CARD_H + drop_h;
                if yf >= ay && yf <= ay + total_h && xf >= card_x && xf <= card_x + card_w {
                    return self.handle_app_card_click(i, xf, yf, card_x, ay, card_w, cfg);
                }
                ay += total_h + APP_CARD_GAP;
            }
        }

        MixerAction::None
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_app_card_click(
        &mut self,
        idx: usize,
        xf: f32,
        yf: f32,
        card_x: f32,
        card_y: f32,
        card_w: f32,
        cfg: &Config,
    ) -> MixerAction {
        let can_route =
            self.policy_available && !self.apps[idx].is_system_sounds && !self.devices.is_empty();
        let route_w = if can_route { 132.0 } else { 0.0 };
        let lock_w = 24.0;
        let route_x = card_x + card_w - route_w - 8.0;
        let lock_x = if can_route {
            route_x - lock_w - 6.0
        } else {
            card_x + card_w - lock_w - 8.0
        };

        // Top row: Lock toggle
        if yf >= card_y + 4.0 && yf <= card_y + 34.0 && xf >= lock_x && xf <= lock_x + lock_w {
            let app = &mut self.apps[idx];
            app.locked = !app.locked;
            if app.locked {
                set_lock(&app.key, app.volume, app.muted);
            } else {
                remove_lock(&app.key);
            }
            return MixerAction::Redraw;
        }

        // Top row: Output device dropdown button (smooth animation)
        if can_route
            && yf >= card_y + 4.0
            && yf <= card_y + 34.0
            && xf >= route_x
            && xf <= route_x + route_w
        {
            let key = self.apps[idx].key.clone();
            if self.expanded_route_key.as_deref() == Some(key.as_str()) {
                self.set_expanded_route(None);
            } else {
                self.set_expanded_route(Some(key));
                self.set_master_devices_open(false);
            }
            self.recompute_scroll_bounds();
            return MixerAction::Redraw;
        }

        // Bottom row: App mute button
        let mute_x = card_x + 8.0;
        if yf >= card_y + 34.0 && yf <= card_y + 68.0 && xf >= mute_x && xf <= mute_x + 28.0 {
            let app = &mut self.apps[idx];
            if !(app.muted && (app.volume * 100.0).round() == 0.0) {
                app.muted = !app.muted;
                apply_group_mute(&app.volumes, app.muted);
                if app.locked {
                    set_lock(&app.key, app.volume, app.muted);
                }
            }
            return MixerAction::Redraw;
        }

        // Bottom row: App volume slider
        let slider_x = card_x + 42.0;
        let slider_w = card_w - 92.0;
        if yf >= card_y + 34.0
            && yf <= card_y + 72.0
            && xf >= slider_x - 6.0
            && xf <= slider_x + slider_w + 6.0
        {
            self.apply_app_slider(idx, (xf - slider_x) / slider_w);
            self.drag_target = Some(MixerDragTarget::App(idx));
            return MixerAction::Redraw;
        }

        // Expanded device dropdown rows
        if self.expanded_route_key.as_deref() == Some(self.apps[idx].key.as_str())
            && yf >= card_y + APP_CARD_H
        {
            let dy_start = card_y + APP_CARD_H + DROPDOWN_PAD;
            let row = ((yf - dy_start) / DROPDOWN_ROW_H).floor() as isize;
            if row == 0 {
                let pids = self.apps[idx].pids.clone();
                if let Some(policy) = AudioPolicyConfig::try_open() {
                    let _ = policy.set_app_endpoint(&pids, None);
                }
                self.apps[idx].routed_device_id = None;
                self.expanded_route_key = None;
                self.refresh(cfg);
                return MixerAction::ResizeRedraw;
            } else if row > 0 {
                let dev_idx = (row - 1) as usize;
                if let Some(dev) = self.devices.get(dev_idx) {
                    let dev_id = dev.id.clone();
                    let pids = self.apps[idx].pids.clone();
                    if let Some(policy) = AudioPolicyConfig::try_open() {
                        let _ = policy.set_app_endpoint(&pids, Some(&dev_id));
                    }
                    self.apps[idx].routed_device_id = Some(dev_id);
                    self.expanded_route_key = None;
                    self.refresh(cfg);
                    return MixerAction::ResizeRedraw;
                }
            }
        }

        MixerAction::None
    }

    pub fn on_mouse_move(&mut self, x: i32, y: i32, w: i32, h: i32, cfg: &Config) -> bool {
        self.hover_x = x;
        self.hover_y = y;
        let wf = w as f32;
        let xf = x as f32;
        match self.drag_target {
            Some(MixerDragTarget::Master) => {
                let m_track_x = 62.0;
                let m_track_w = wf - 126.0;
                self.apply_master_slider((xf - m_track_x) / m_track_w);
                true
            }
            Some(MixerDragTarget::Mic) => {
                let lay = MicStripLayout::compute(14.0, 0.0, wf - 28.0);
                self.mic
                    .apply_slider((xf - lay.slider_x) / lay.slider_w, cfg.mic_mute_all);
                true
            }
            Some(MixerDragTarget::App(idx)) if idx < self.apps.len() => {
                let card_right_pad = if self.max_scroll > 0.5 { 24.0 } else { 14.0 };
                let card_w = wf - 14.0 - card_right_pad;
                let slider_x = 14.0 + 42.0;
                let slider_w = card_w - 92.0;
                self.apply_app_slider(idx, (xf - slider_x) / slider_w);
                true
            }
            Some(MixerDragTarget::Scrollbar { grab_offset }) => {
                self.apply_scrollbar_drag(y, h, grab_offset);
                true
            }
            _ => true,
        }
    }

    pub fn on_mouse_up(&mut self) {
        let was_master = matches!(self.drag_target, Some(MixerDragTarget::Master));
        self.drag_target = None;
        self.pending_chime_at = None;
        if was_master && !self.master_muted {
            play_volume_feedback((self.master_vol * 100.0).round() as i32, true);
        }
    }

    pub fn on_wheel(&mut self, delta: i32, ly: i32, h: i32) -> bool {
        let (vp_top, vp_h) = self.list_viewport(h);
        let lyf = ly as f32;
        if lyf >= vp_top && lyf <= vp_top + vp_h && self.max_scroll > 0.5 {
            let step = if delta > 0 { -48.0 } else { 48.0 };
            let next = (self.scroll_y + step).clamp(0.0, self.max_scroll);
            if (next - self.scroll_y).abs() > 0.1 {
                self.scroll_y = next;
                return true;
            }
            return false;
        }
        // Wheel over header / master block adjusts master volume
        if lyf < vp_top {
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
            return true;
        }
        false
    }

    fn apply_scrollbar_drag(&mut self, y: i32, h: i32, grab_offset: i32) {
        if self.max_scroll <= 0.5 {
            return;
        }
        let (vp_top, vp_h) = self.list_viewport(h);
        let track_h = (vp_h - 8.0).max(24.0);
        let total_h = self.total_content_height().max(vp_h);
        let thumb_h = ((vp_h / total_h) * track_h).clamp(24.0, track_h);
        let usable = (track_h - thumb_h).max(1.0);
        let rel = (y as f32 - (vp_top + 4.0) - grab_offset as f32) / usable;
        self.scroll_y = (rel.clamp(0.0, 1.0) * self.max_scroll).clamp(0.0, self.max_scroll);
    }

    fn apply_master_slider(&mut self, raw: f32) {
        let (v, muted) = snap_volume_and_mute(raw);
        let mute_changed = self.master_muted != muted;
        let vol_changed = (self.master_vol - v).abs() > 1e-4;
        self.master_vol = v;
        self.master_muted = muted;
        if (vol_changed || mute_changed || muted)
            && let Some(ref ep) = self.master_endpoint
        {
            unsafe {
                let _ = ep.SetMasterVolumeLevelScalar(v, &MIXER_EVENT_CTX);
                if muted || mute_changed {
                    let _ = ep.SetMute(muted, &MIXER_EVENT_CTX);
                }
            }
        }
    }

    fn apply_master_mute(&self) {
        if let Some(ref ep) = self.master_endpoint {
            unsafe {
                let _ = ep.SetMute(self.master_muted, &MIXER_EVENT_CTX);
            }
        }
    }

    fn apply_app_slider(&mut self, idx: usize, raw: f32) {
        let (v, muted) = snap_volume_and_mute(raw);
        let app = &mut self.apps[idx];
        let mute_changed = app.muted != muted;
        let vol_changed = (app.volume - v).abs() > 1e-4;
        app.volume = v;
        app.muted = muted;
        if vol_changed || mute_changed || muted {
            apply_group_volume(&app.volumes, v, (muted || mute_changed).then_some(muted));
            if app.locked {
                set_lock(&app.key, v, muted);
            }
        }
    }

    fn hit_rect(&self, x: f32, y: f32, w: f32, h: f32) -> bool {
        let hx = self.hover_x as f32;
        let hy = self.hover_y as f32;
        hx >= x && hx <= x + w && hy >= y && hy <= y + h
    }
}

fn smooth_peak(prev: f32, raw: f32) -> f32 {
    if raw >= prev {
        prev + (raw - prev) * 0.46
    } else {
        let decayed = prev * 0.87;
        if decayed < 0.006 { 0.0 } else { decayed }
    }
}

pub(crate) fn app_sort_bucket(is_system_sounds: bool, is_active: bool) -> u8 {
    if is_system_sounds {
        0
    } else if is_active {
        1
    } else {
        2
    }
}

fn apply_group_volume(volumes: &[ISimpleAudioVolume], v: f32, mute: Option<bool>) {
    let clamped = v.clamp(0.0, 1.0);
    for vol in volumes {
        unsafe {
            let _ = vol.SetMasterVolume(clamped, &MIXER_EVENT_CTX);
            if let Some(m) = mute {
                let _ = vol.SetMute(m, &MIXER_EVENT_CTX);
            }
        }
    }
}

fn apply_group_mute(volumes: &[ISimpleAudioVolume], muted: bool) {
    for vol in volumes {
        unsafe {
            let _ = vol.SetMute(muted, &MIXER_EVENT_CTX);
        }
    }
}

#[allow(clippy::type_complexity)]
fn query_all_endpoints_audio(
    ru: bool,
    policy: Option<&AudioPolicyConfig>,
    locks: &HashMap<String, VolumeLockEntry>,
) -> (
    f32,
    bool,
    Option<IAudioEndpointVolume>,
    Option<IAudioMeterInformation>,
    Vec<AudioDevice>,
    Vec<MixerApp>,
) {
    unsafe {
        let Ok(enm) =
            CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
        else {
            return (0.5, false, None, None, Vec::new(), Vec::new());
        };
        let default_dev = enm
            .GetDefaultAudioEndpoint(eRender, eConsole)
            .or_else(|_| enm.GetDefaultAudioEndpoint(eRender, eMultimedia))
            .ok();
        let default_id = default_dev
            .as_ref()
            .and_then(|d| device_id(d))
            .unwrap_or_default();

        let (master_vol, master_muted, master_ep, master_meter) =
            if let Some(ref dev) = default_dev {
                let ep = dev.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None).ok();
                let meter = dev.Activate::<IAudioMeterInformation>(CLSCTX_ALL, None).ok();
                let (v, m) = ep
                    .as_ref()
                    .map(|e| {
                        (
                            e.GetMasterVolumeLevelScalar().unwrap_or(0.5),
                            e.GetMute().map(|b| b.as_bool()).unwrap_or(false),
                        )
                    })
                    .unwrap_or((0.5, false));
                (v, m, ep, meter)
            } else {
                (0.5, false, None, None)
            };

        let mut devices = Vec::new();
        let mut groups: HashMap<String, MixerApp> = HashMap::new();
        let mut group_order: Vec<String> = Vec::new();

        if let Ok(col) = enm.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)
            && let Ok(cnt) = col.GetCount()
        {
            for i in 0..cnt {
                let Ok(dev) = col.Item(i) else { continue };
                let Some(dev_id_str) = device_id(&dev) else {
                    continue;
                };
                let dev_name = device_friendly_name(&dev).unwrap_or_else(|| dev_id_str.clone());
                let dev_desc =
                    device_desc_name(&dev).unwrap_or_else(|| fallback_device_desc(&dev_name));
                let container_id = device_container_id(&dev);
                devices.push(AudioDevice {
                    is_default: dev_id_str == default_id,
                    id: dev_id_str,
                    name: dev_name,
                    desc: dev_desc,
                    container_id,
                    battery_pct: None,
                });
                collect_device_sessions(&dev, ru, policy, locks, &mut groups, &mut group_order);
            }
        }

        let mut apps: Vec<MixerApp> = group_order
            .into_iter()
            .filter_map(|k| groups.remove(&k))
            .collect();

        // System Sounds ALWAYS pinned at index 0, then active apps, then idle apps (alphabetical).
        apps.sort_by(|a, b| {
            app_sort_bucket(a.is_system_sounds, a.is_active)
                .cmp(&app_sort_bucket(b.is_system_sounds, b.is_active))
                .then_with(|| a.display_name.to_lowercase().cmp(&b.display_name.to_lowercase()))
        });

        (
            master_vol,
            master_muted,
            master_ep,
            master_meter,
            devices,
            apps,
        )
    }
}

unsafe fn collect_device_sessions(
    dev: &IMMDevice,
    ru: bool,
    policy: Option<&AudioPolicyConfig>,
    locks: &HashMap<String, VolumeLockEntry>,
    groups: &mut HashMap<String, MixerApp>,
    order: &mut Vec<String>,
) {
    let Ok(mgr) = (unsafe { dev.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) }) else {
        return;
    };
    let Ok(enm) = (unsafe { mgr.GetSessionEnumerator() }) else {
        return;
    };
    let Ok(cnt) = (unsafe { enm.GetCount() }) else {
        return;
    };

    for i in 0..cnt {
        let Ok(ctrl) = (unsafe { enm.GetSession(i) }) else {
            continue;
        };
        let Ok(state) = (unsafe { ctrl.GetState() }) else {
            continue;
        };
        if state == AudioSessionStateExpired {
            continue;
        }
        let is_active = state == AudioSessionStateActive;
        let Ok(c2) = ctrl.cast::<IAudioSessionControl2>() else {
            continue;
        };
        let is_sys = unsafe { c2.IsSystemSoundsSession() } == S_OK;
        let self_pid = std::process::id();
        let pid = if is_sys {
            0
        } else {
            let Ok(p) = (unsafe { c2.GetProcessId() }) else {
                continue;
            };
            if p == 0 || p == self_pid {
                continue;
            }
            p
        };

        let exe_path = if is_sys {
            String::new()
        } else {
            match query_process_image_path(pid) {
                Some(p) => {
                    if is_excluded_audio_process(&p) {
                        continue;
                    }
                    p
                }
                None => {
                    // Drop dead/inaccessible inactive sessions so stale apps do not clutter the mixer.
                    if !is_active {
                        continue;
                    }
                    String::new()
                }
            }
        };

        let Ok(vol_if) = ctrl.cast::<ISimpleAudioVolume>() else {
            continue;
        };
        let meter_if = ctrl.cast::<IAudioMeterInformation>().ok();
        let volume = unsafe { vol_if.GetMasterVolume().unwrap_or(1.0) };
        let muted = unsafe { vol_if.GetMute().map(|b| b.as_bool()).unwrap_or(false) };

        let key = if is_sys {
            "system_sounds".to_string()
        } else if !exe_path.is_empty() {
            app_group_key_from_path(&exe_path)
        } else {
            format!("pid:{pid}")
        };

        if let Some(existing) = groups.get_mut(&key) {
            if pid != 0 && !existing.pids.contains(&pid) {
                existing.pids.push(pid);
                if existing.routed_device_id.is_none()
                    && let Some(pol) = policy
                {
                    existing.routed_device_id = pol.get_app_endpoint(pid);
                }
            }
            existing.is_active |= is_active;
            existing.volumes.push(vol_if);
            if let Some(m) = meter_if {
                existing.meters.push(m);
            }
            continue;
        }

        let display_name = if is_sys {
            if ru {
                "Системные звуки".to_string()
            } else {
                "System Sounds".to_string()
            }
        } else {
            let sess_label = unsafe { session_display_name(&c2) };
            resolve_app_display_name(sess_label.as_deref(), &exe_path, pid)
        };

        let routed_device_id = if is_sys {
            None
        } else {
            policy.and_then(|pol| pol.get_app_endpoint(pid))
        };

        let app = MixerApp {
            locked: locks.contains_key(&key),
            key: key.clone(),
            is_system_sounds: is_sys,
            display_name,
            exe_path,
            pids: if pid != 0 { vec![pid] } else { Vec::new() },
            volume,
            muted,
            peak: 0.0,
            smooth_peak: 0.0,
            is_active,
            routed_device_id,
            volumes: vec![vol_if],
            meters: meter_if.into_iter().collect(),
        };
        order.push(key.clone());
        groups.insert(key, app);
    }
}

unsafe fn session_display_name(c2: &IAudioSessionControl2) -> Option<String> {
    let pw: PWSTR = unsafe { c2.GetDisplayName().ok()? };
    let s = unsafe { pw.to_string().ok() };
    unsafe {
        CoTaskMemFree(Some(pw.0 as *const c_void));
    }
    let s = s?;
    let trimmed = s.trim();
    // Skip Windows indirect resource strings like "@%SystemRoot%\System32\AudioSrv.Dll,-202".
    if trimmed.is_empty() || trimmed.starts_with('@') {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn query_process_image_path(pid: u32) -> Option<String> {
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            h,
            PROCESS_NAME_FORMAT(0),
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(h);
        if !ok || len == 0 {
            return None;
        }
        Some(String::from_utf16_lossy(&buf[..len as usize]))
    }
}

pub fn is_excluded_audio_process(exe_path: &str) -> bool {
    let file = exe_path
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(exe_path)
        .to_ascii_lowercase();
    matches!(file.as_str(), "audiodg.exe" | "idle")
}

pub fn app_group_key_from_path(exe_path: &str) -> String {
    exe_path.trim().to_ascii_lowercase()
}

pub fn resolve_app_display_name(
    session_label: Option<&str>,
    exe_path: &str,
    pid: u32,
) -> String {
    if let Some(lbl) = session_label {
        let t = lbl.trim();
        if !t.is_empty() && !t.starts_with('@') {
            return t.to_string();
        }
    }
    let file = exe_path.rsplit(['\\', '/']).next().unwrap_or("");
    let stem = file
        .strip_suffix(".exe")
        .or_else(|| file.strip_suffix(".EXE"))
        .unwrap_or(file)
        .trim();
    if stem.is_empty() {
        return format!("App #{pid}");
    }
    let mut chars = stem.chars();
    match chars.next() {
        Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
        None => format!("App #{pid}"),
    }
}

fn short_device_label(full: &str) -> String {
    let trimmed = full.trim();
    // Strip trailing "(High Definition Audio Device)" if name already has a short prefix.
    if let Some(idx) = trimmed.find(" (")
        && idx >= 3
    {
        return trimmed[..idx].trim().to_string();
    }
    trimmed.to_string()
}

fn draw_peak_bar(r: &FlyoutRenderer, x: f32, y: f32, w: f32, peak: f32, pal: ThemePalette) {
    let clamped = peak.clamp(0.0, 1.0);
    r.fill_rounded_rect(
        x,
        y,
        w,
        2.0,
        1.0,
        RgbaF::new(pal.track_bg.r, pal.track_bg.g, pal.track_bg.b, pal.track_bg.a * 0.45),
    );
    let fill = (w * clamped).max(0.0);
    if fill > 1.0 {
        // Smooth blend from accent to danger between 0.78..0.94 so bars never snap abruptly.
        let base = RgbaF::new(pal.accent.r, pal.accent.g, pal.accent.b, 0.88);
        let col = if clamped <= 0.78 {
            base
        } else {
            let blend = ((clamped - 0.78) / 0.16).clamp(0.0, 1.0);
            mic::lerp_rgba(base, pal.danger, blend)
        };
        r.fill_rounded_rect(x, y, fill, 2.0, 1.0, col);
    }
}

fn draw_lock_glyph(
    r: &FlyoutRenderer,
    cx: f32,
    cy: f32,
    locked: bool,
    color: RgbaF,
    hole_color: RgbaF,
) {
    let body_y = cy - 0.5;
    if locked {
        // Closed shackle anchored symmetrically on both sides of the lock body.
        r.draw_line(cx - 3.0, body_y, cx - 3.0, cy - 4.4, 1.5, color);
        r.draw_line(cx - 3.0, cy - 4.4, cx - 1.7, cy - 6.0, 1.5, color);
        r.draw_line(cx - 1.7, cy - 6.0, cx + 1.7, cy - 6.0, 1.5, color);
        r.draw_line(cx + 1.7, cy - 6.0, cx + 3.0, cy - 4.4, 1.5, color);
        r.draw_line(cx + 3.0, cy - 4.4, cx + 3.0, body_y, 1.5, color);
        // Solid body with high-contrast keyhole.
        r.fill_rounded_rect(cx - 5.0, body_y, 10.0, 7.5, 2.0, color);
        r.fill_circle(cx, cy + 2.5, 1.25, hole_color);
        r.draw_line(cx, cy + 3.2, cx, cy + 5.1, 1.15, hole_color);
    } else {
        // Clearly open shackle: raised on the left, right arm lifted with an unmistakable air gap.
        r.draw_line(cx - 3.0, body_y, cx - 3.0, cy - 5.8, 1.45, color);
        r.draw_line(cx - 3.0, cy - 5.8, cx - 1.7, cy - 7.3, 1.45, color);
        r.draw_line(cx - 1.7, cy - 7.3, cx + 1.8, cy - 7.3, 1.45, color);
        r.draw_line(cx + 1.8, cy - 7.3, cx + 3.2, cy - 5.8, 1.45, color);
        r.draw_line(cx + 3.2, cy - 5.8, cx + 3.2, cy - 4.3, 1.45, color);
        // Outlined body so unlocked vs locked is readable at a single glance.
        r.stroke_rounded_rect(cx - 5.0, body_y, 10.0, 7.5, 2.0, 1.35, color);
        r.fill_circle(cx, cy + 3.2, 1.15, color);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policy_device_id_roundtrip_matches_windows_swd_format() {
        let imm = "{0.0.0.00000000}.{12345678-1234-1234-1234-123456789abc}";
        let formatted = format_policy_device_id(imm);
        assert_eq!(
            formatted,
            r"\\?\SWD#MMDEVAPI#{0.0.0.00000000}.{12345678-1234-1234-1234-123456789abc}#{e6327cad-dcec-4949-ae8a-991e976a79d2}"
        );
        assert_eq!(parse_policy_device_id(&formatted).as_deref(), Some(imm));
        assert_eq!(parse_policy_device_id(""), None);
        assert_eq!(parse_policy_device_id("   "), None);
    }

    #[test]
    fn excludes_audiodg_system_process() {
        assert!(is_excluded_audio_process(r"C:\Windows\System32\audiodg.exe"));
        assert!(is_excluded_audio_process(r"C:\Windows\System32\AUDIODG.EXE"));
        assert!(!is_excluded_audio_process(r"C:\Program Files\Brave\brave.exe"));
    }

    #[test]
    fn groups_same_exe_case_insensitively_and_resolves_names() {
        assert_eq!(
            app_group_key_from_path(r"C:\Apps\Brave.exe"),
            app_group_key_from_path(r"c:\apps\brave.EXE")
        );
        assert_eq!(
            resolve_app_display_name(Some("@%SystemRoot%\\System32\\AudioSrv.Dll,-202"), r"C:\Apps\discord.exe", 42),
            "Discord"
        );
        assert_eq!(
            resolve_app_display_name(Some("Spotify"), r"C:\Apps\Spotify.exe", 42),
            "Spotify"
        );
    }

    #[test]
    fn volume_lock_threshold_prevents_feedback_loops() {
        let lock = VolumeLockEntry {
            volume: 0.45,
            muted: false,
        };
        assert!(!should_reapply_lock(0.45, false, &lock));
        assert!(!should_reapply_lock(0.458, false, &lock));
        assert!(should_reapply_lock(1.0, false, &lock));
        assert!(should_reapply_lock(0.45, true, &lock));
    }

    #[test]
    fn short_device_label_trims_driver_suffix() {
        assert_eq!(
            short_device_label("Headphones (Realtek High Definition Audio)"),
            "Headphones"
        );
        assert_eq!(short_device_label("Speakers"), "Speakers");
    }

    #[test]
    fn system_sounds_always_pins_to_top_above_active_apps() {
        assert!(app_sort_bucket(true, false) < app_sort_bucket(false, true));
        assert!(app_sort_bucket(true, true) < app_sort_bucket(false, true));
        assert!(app_sort_bucket(false, true) < app_sort_bucket(false, false));
    }

    #[test]
    fn mixer_clamps_height_and_enables_scroll_for_many_apps() {
        let mut st = MixerState {
            master_vol: 0.5,
            master_muted: false,
            master_peak: 0.0,
            master_smooth_peak: 0.0,
            master_endpoint: None,
            master_meter: None,
            devices: Vec::new(),
            master_devices_open: false,
            master_dev_anim: 0.0,
            master_dev_anim_from: 0.0,
            master_dev_anim_start: None,
            renaming: None,
            mic: MicState::default(),
            peripherals: Vec::new(),
            sleep_enabled: true,
            sleep_custom_input: None,
            sleep_custom_error: false,
            apps: (0..12)
                .map(|i| MixerApp {
                    key: format!("app{i}"),
                    is_system_sounds: i == 0,
                    display_name: format!("App {i}"),
                    exe_path: String::new(),
                    pids: vec![i as u32 + 10],
                    volume: 0.8,
                    muted: false,
                    peak: 0.0,
                    smooth_peak: 0.0,
                    is_active: i % 2 == 0,
                    locked: false,
                    routed_device_id: None,
                    volumes: Vec::new(),
                    meters: Vec::new(),
                })
                .collect(),
            expanded_route_key: None,
            route_anim_key: None,
            route_anim: 0.0,
            route_anim_from: 0.0,
            route_anim_start: None,
            policy_available: false,
            drag_target: None,
            hover_x: -1,
            hover_y: -1,
            scroll_y: 0.0,
            max_scroll: 0.0,
            work_max_h: MIXER_MAX_H,
            pending_chime_at: None,
            reset_flash_until: None,
        };
        st.recompute_scroll_bounds();
        let (_, h) = st.desired_size();
        assert!(h <= MIXER_MAX_H);
        assert!(st.max_scroll > 200.0);
    }
}
