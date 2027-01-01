use crate::win32_api;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE, REG_DWORD, REG_VALUE_TYPE, RegCloseKey,
    RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    HWND_BROADCAST, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_SETTINGCHANGE,
};
use windows::core::PCWSTR;

const PROFILE_SCHEMA_VERSION: u32 = 1;
pub const WIN11_MIN_BUILD: u32 = 22_000;

/// 0 = unknown, 1 = classic Win10 taskbar, 2 = Win11 XAML taskbar.
static CACHED_XAML_STATE: AtomicU8 = AtomicU8::new(0);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OsProfile {
    pub schema_version: u32,
    pub major: u32,
    pub minor: u32,
    pub build: u32,
    pub is_windows_11: bool,
    pub is_win11_xaml_taskbar: bool,
    pub os_label: String,
}

impl OsProfile {
    pub fn profile_path(config_path: &Path) -> PathBuf {
        config_path.with_file_name("os_profile.json")
    }

    /// Loads cached OS profile from disk (zero OS queries on normal starts), or detects once and caches it.
    pub fn load_or_detect(config_path: &Path, force_recheck: bool) -> Self {
        let path = Self::profile_path(config_path);
        if !force_recheck && let Some(cached) = Self::load_cached(&path) {
            record_xaml_state(cached.is_win11_xaml_taskbar);
            return cached;
        }
        let detected = Self::detect_live();
        record_xaml_state(detected.is_win11_xaml_taskbar);
        let _ = detected.save(&path);
        detected
    }

    fn load_cached(path: &Path) -> Option<Self> {
        let raw = fs::read_to_string(path).ok()?;
        let parsed: Self = serde_json::from_str(&raw).ok()?;
        if parsed.schema_version != PROFILE_SCHEMA_VERSION || parsed.build == 0 {
            return None;
        }
        Some(parsed)
    }

    pub fn detect_live() -> Self {
        let (major, minor, build) = detect_windows_version();
        let is_windows_11 = is_win11_build(major, build);
        let is_win11_xaml_taskbar = if is_windows_11 {
            win32_api::is_win11_xaml_taskbar()
        } else {
            false
        };
        let os_label = format_os_label(major, build, is_windows_11, is_win11_xaml_taskbar);
        Self {
            schema_version: PROFILE_SCHEMA_VERSION,
            major,
            minor,
            build,
            is_windows_11,
            is_win11_xaml_taskbar,
            os_label,
        }
    }

    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(self)?;
        let tmp = path.with_file_name(format!("os_profile.{}.tmp", std::process::id()));
        fs::write(&tmp, json.as_bytes())?;
        if !win32_api::atomic_replace_file(&tmp, path) {
            let _ = fs::remove_file(&tmp);
            anyhow::bail!("failed to atomically replace {}", path.display());
        }
        Ok(())
    }
}

pub fn is_win11_xaml_cached() -> bool {
    CACHED_XAML_STATE.load(Ordering::Acquire) == 2
}

fn record_xaml_state(is_xaml: bool) {
    CACHED_XAML_STATE.store(if is_xaml { 2 } else { 1 }, Ordering::Release);
}

pub fn is_win11_build(major: u32, build: u32) -> bool {
    major > 10 || (major == 10 && build >= WIN11_MIN_BUILD)
}

pub fn format_os_label(major: u32, build: u32, is_win11: bool, is_xaml: bool) -> String {
    if is_win11 {
        if is_xaml {
            format!("Windows 11 (build {build}, XAML taskbar)")
        } else {
            format!("Windows 11 (build {build}, classic taskbar)")
        }
    } else if major == 10 {
        format!("Windows 10 (build {build})")
    } else {
        format!("Windows {major} (build {build})")
    }
}

#[repr(C)]
struct RtlOsVersionInfoW {
    dw_os_version_info_size: u32,
    dw_major_version: u32,
    dw_minor_version: u32,
    dw_build_number: u32,
    dw_platform_id: u32,
    sz_csd_version: [u16; 128],
}

type RtlGetVersionFn = unsafe extern "system" fn(*mut RtlOsVersionInfoW) -> i32;

/// Queries the true OS build via `ntdll!RtlGetVersion` (unaffected by version-lie shims).
pub fn detect_windows_version() -> (u32, u32, u32) {
    // SAFETY: `ntdll.dll` is always mapped in every Win32 process; `RtlGetVersion` fills a sized POD struct.
    unsafe {
        let Ok(ntdll) = GetModuleHandleW(windows::core::w!("ntdll.dll")) else {
            return (10, 0, 19045);
        };
        let Some(proc_addr) = GetProcAddress(ntdll, windows::core::s!("RtlGetVersion")) else {
            return (10, 0, 19045);
        };
        let rtl_get_version: RtlGetVersionFn = std::mem::transmute(proc_addr);
        let mut info = RtlOsVersionInfoW {
            dw_os_version_info_size: std::mem::size_of::<RtlOsVersionInfoW>() as u32,
            dw_major_version: 0,
            dw_minor_version: 0,
            dw_build_number: 0,
            dw_platform_id: 0,
            sz_csd_version: [0; 128],
        };
        if rtl_get_version(&mut info) == 0 && info.dw_build_number > 0 {
            (
                info.dw_major_version,
                info.dw_minor_version,
                info.dw_build_number,
            )
        } else {
            (10, 0, 19045)
        }
    }
}

const EXPLORER_ADVANCED_KEY: PCWSTR =
    windows::core::w!("Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\Advanced");
const TASKBAR_AL_VALUE: PCWSTR = windows::core::w!("TaskbarAl");

/// Reads Windows 11 native taskbar alignment (`TaskbarAl`: `true` = centered, `false` = left).
pub fn read_win11_taskbar_alignment() -> Option<bool> {
    // SAFETY: Standard HKCU registry read with bounded 4-byte DWORD buffer.
    unsafe {
        let mut hkey = HKEY::default();
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            EXPLORER_ADVANCED_KEY,
            None,
            KEY_READ,
            &mut hkey,
        )
        .is_err()
        {
            return None;
        }
        let mut val: u32 = 1;
        let mut len: u32 = std::mem::size_of::<u32>() as u32;
        let mut reg_type = REG_VALUE_TYPE(0);
        let res = RegQueryValueExW(
            hkey,
            TASKBAR_AL_VALUE,
            None,
            Some(&mut reg_type),
            Some((&mut val as *mut u32).cast::<u8>()),
            Some(&mut len),
        );
        let _ = RegCloseKey(hkey);
        if res.is_ok() && reg_type == REG_DWORD {
            Some(val != 0)
        } else {
            None
        }
    }
}

/// Applies Windows 11 native taskbar alignment (`TaskbarAl`) only when it actually differs,
/// then broadcasts `WM_SETTINGCHANGE("TraySettings")` so Explorer updates immediately.
pub fn apply_win11_taskbar_alignment(centered: bool) -> bool {
    if read_win11_taskbar_alignment() == Some(centered) {
        return true;
    }
    let desired: u32 = u32::from(centered);
    // SAFETY: Standard HKCU registry write of a single DWORD + bounded broadcast notification.
    unsafe {
        let mut hkey = HKEY::default();
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            EXPLORER_ADVANCED_KEY,
            None,
            KEY_SET_VALUE,
            &mut hkey,
        )
        .is_err()
        {
            return false;
        }
        let bytes = desired.to_le_bytes();
        let ok = RegSetValueExW(hkey, TASKBAR_AL_VALUE, None, REG_DWORD, Some(&bytes)).is_ok();
        let _ = RegCloseKey(hkey);
        if ok {
            let section: Vec<u16> = "TraySettings\0".encode_utf16().collect();
            let mut result = 0usize;
            let _ = SendMessageTimeoutW(
                HWND_BROADCAST,
                WM_SETTINGCHANGE,
                WPARAM(0),
                LPARAM(section.as_ptr() as isize),
                SMTO_ABORTIFHUNG,
                500,
                Some(&mut result),
            );
        }
        ok
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn win11_build_detection_matches_threshold() {
        assert!(!is_win11_build(10, 19045));
        assert!(!is_win11_build(10, 21999));
        assert!(is_win11_build(10, 22000));
        assert!(is_win11_build(10, 26100));
        assert!(is_win11_build(11, 1000));
    }

    #[test]
    fn os_label_distinguishes_win10_win11_xaml_and_classic() {
        assert_eq!(
            format_os_label(10, 19045, false, false),
            "Windows 10 (build 19045)"
        );
        assert_eq!(
            format_os_label(10, 26100, true, true),
            "Windows 11 (build 26100, XAML taskbar)"
        );
        assert_eq!(
            format_os_label(10, 22631, true, false),
            "Windows 11 (build 22631, classic taskbar)"
        );
    }

    #[test]
    fn cached_profile_is_reused_without_reprobing() {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("tf_os_compat_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create test temp dir");
        let cfg_path = dir.join("config.toml");
        let prof_path = OsProfile::profile_path(&cfg_path);

        let fake = OsProfile {
            schema_version: PROFILE_SCHEMA_VERSION,
            major: 10,
            minor: 0,
            build: 26100,
            is_windows_11: true,
            is_win11_xaml_taskbar: true,
            os_label: "Windows 11 (build 26100, XAML taskbar)".to_string(),
        };
        fake.save(&prof_path).expect("save fake profile");

        // Must return cached profile untouched when force_recheck = false.
        let loaded = OsProfile::load_or_detect(&cfg_path, false);
        assert_eq!(loaded, fake);

        // Corrupted cache must fall back to live detection and repair the file.
        fs::write(&prof_path, "{broken json").expect("write corrupt");
        let recovered = OsProfile::load_or_detect(&cfg_path, false);
        assert!(recovered.build >= 10240);
        assert_eq!(recovered.schema_version, PROFILE_SCHEMA_VERSION);

        let _ = fs::remove_dir_all(&dir);
    }
}
