use crate::flyout_canvas::{FlyoutRenderer, FontKind, RgbaF, TextAlign, ThemePalette};
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    DIGCF_ALLCLASSES, DIGCF_DEVICEINTERFACE, DIGCF_PRESENT, SP_DEVICE_INTERFACE_DATA,
    SP_DEVICE_INTERFACE_DETAIL_DATA_W, SP_DEVINFO_DATA, SetupDiDestroyDeviceInfoList,
    SetupDiEnumDeviceInfo, SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW,
    SetupDiGetDeviceInterfaceDetailW, SetupDiGetDevicePropertyW,
};
use windows::Win32::Devices::Properties::{
    DEVPROP_TYPE_BOOLEAN, DEVPROP_TYPE_BYTE, DEVPROP_TYPE_GUID, DEVPROP_TYPE_STRING,
    DEVPROP_TYPE_UINT32, DEVPROPTYPE,
};
use windows::Win32::Foundation::{
    CloseHandle, DEVPROPKEY, GENERIC_READ, HANDLE, HWND, INVALID_HANDLE_VALUE, LPARAM, WPARAM,
};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::IO::DeviceIoControl;
use windows::Win32::System::Power::{
    BATTERY_INFORMATION, BATTERY_QUERY_INFORMATION, BATTERY_STATUS, BATTERY_WAIT_STATUS,
    BatteryDeviceName, BatteryInformation, IOCTL_BATTERY_QUERY_INFORMATION,
    IOCTL_BATTERY_QUERY_STATUS, IOCTL_BATTERY_QUERY_TAG,
};
use windows::core::{GUID, PCWSTR};

const CACHE_TTL: Duration = Duration::from_secs(20);
const DN_STARTED: u32 = 0x0000_0008;

// Standard Windows Bluetooth & PnP DEVPROPKEYs (verified against iKineticate/BlueGauge).
const DEVPKEY_BLUETOOTH_BATTERY: DEVPROPKEY = DEVPROPKEY {
    fmtid: GUID::from_u128(0x104EA319_6EE2_4701_BD47_8DDBF425BBE5),
    pid: 2,
};
const DEVPKEY_DEVICE_CONTAINER_ID: DEVPROPKEY = DEVPROPKEY {
    fmtid: GUID::from_u128(0x8C7ED206_3F8A_4827_B3AB_AE9E1FAEFC6C),
    pid: 2,
};
const DEVPKEY_DEVICE_FRIENDLY_NAME: DEVPROPKEY = DEVPROPKEY {
    fmtid: GUID::from_u128(0xA45C254E_DF1C_4EFD_8020_67D146A850E0),
    pid: 14,
};
const DEVPKEY_NAME: DEVPROPKEY = DEVPROPKEY {
    fmtid: GUID::from_u128(0xB725F130_47EF_101A_A5F1_02608C9EEBAC),
    pid: 10,
};
const DEVPKEY_DEVICE_DEVNODE_STATUS: DEVPROPKEY = DEVPROPKEY {
    fmtid: GUID::from_u128(0x4340A6C5_93FA_4706_972C_7B648008A5A7),
    pid: 2,
};
const DEVPKEY_AEP_IS_CONNECTED: DEVPROPKEY = DEVPROPKEY {
    fmtid: GUID::from_u128(0x83DA6326_97A6_4088_9453_A1923F573B29),
    pid: 15,
};
const DEVPKEY_DEVICE_IS_PRESENT: DEVPROPKEY = DEVPROPKEY {
    fmtid: GUID::from_u128(0x540B947E_8B40_45BC_A8A2_6A0B894CBDA2),
    pid: 5,
};

// Standard Windows Battery device interface GUID (used by HidBatt for wireless HID devices).
const GUID_DEVICE_BATTERY: GUID = GUID::from_u128(0x72631e54_78a4_11d0_bcf7_00aa00b7b32a);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WirelessDeviceBattery {
    pub name: String,
    pub percent: u8,
    pub container_id: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct BatterySnapshot {
    pub by_container: HashMap<String, u8>,
    pub by_name_lower: HashMap<String, u8>,
    pub devices: Vec<WirelessDeviceBattery>,
}

impl BatterySnapshot {
    /// Looks up battery percentage for an audio output endpoint, preferring exact `ContainerId`
    /// match and falling back to Bluetooth device name containment.
    pub fn lookup_audio_device(&self, container_id: Option<&str>, audio_name: &str) -> Option<u8> {
        if let Some(cid) = container_id
            && let Some(&pct) = self.by_container.get(&cid.to_ascii_lowercase())
        {
            return Some(pct);
        }
        let low = audio_name.to_ascii_lowercase();
        let mut best: Option<(usize, u8)> = None;
        for (bt_name, &pct) in &self.by_name_lower {
            if bt_name.chars().count() >= 4 && low.contains(bt_name.as_str()) {
                let len = bt_name.len();
                if best.is_none_or(|(b_len, _)| len > b_len) {
                    best = Some((len, pct));
                }
            }
        }
        best.map(|(_, pct)| pct)
    }

    /// Returns wireless devices (mice, keyboards, controllers, etc.) that are NOT already shown
    /// on any listed audio endpoint.
    pub fn non_audio_peripherals(
        &self,
        audio_containers: &HashSet<String>,
        audio_names_lower: &[String],
    ) -> Vec<WirelessDeviceBattery> {
        let mut out = Vec::new();
        for d in &self.devices {
            if let Some(cid) = &d.container_id
                && audio_containers.contains(cid)
            {
                continue;
            }
            let low = d.name.to_ascii_lowercase();
            if low.chars().count() >= 4
                && audio_names_lower.iter().any(|an| an.contains(&low))
            {
                continue;
            }
            out.push(d.clone());
        }
        out
    }
}

static CACHE: OnceLock<Mutex<Option<(Instant, BatterySnapshot)>>> = OnceLock::new();
static REFRESHING: AtomicBool = AtomicBool::new(false);

/// Non-blocking snapshot for UI open paths: returns cached batteries in <0.01 ms and
/// refreshes stale/empty cache on a one-shot background thread, notifying `notify_hwnd` when ready.
pub fn query_cached_nonblocking(notify_hwnd: HWND, notify_msg: u32) -> BatterySnapshot {
    let cell = CACHE.get_or_init(|| Mutex::new(None));
    let mut cached = BatterySnapshot::default();
    let mut stale = true;
    if let Ok(g) = cell.lock()
        && let Some((at, snap)) = g.as_ref()
    {
        cached = snap.clone();
        stale = at.elapsed() >= CACHE_TTL;
    }
    if stale
        && REFRESHING
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    {
        let hwnd_raw = notify_hwnd.0 as isize;
        let spawned = std::thread::Builder::new()
            .name("tf-bt-batt".into())
            .spawn(move || {
                let fresh = query_fresh_snapshot();
                let changed = if let Ok(mut g) = CACHE
                    .get_or_init(|| Mutex::new(None))
                    .lock()
                {
                    let prev_same = g
                        .as_ref()
                        .is_some_and(|(_, old)| old.devices == fresh.devices);
                    *g = Some((Instant::now(), fresh));
                    !prev_same
                } else {
                    false
                };
                REFRESHING.store(false, Ordering::Release);
                if changed && hwnd_raw != 0 && notify_msg != 0 {
                    unsafe {
                        let _ = PostMessageW(
                            Some(HWND(hwnd_raw as *mut c_void)),
                            notify_msg,
                            WPARAM(0),
                            LPARAM(0),
                        );
                    }
                }
            });
        if spawned.is_err() {
            REFRESHING.store(false, Ordering::Release);
        }
    }
    cached
}

/// Queries Bluetooth Classic/LE PnP batteries and standard Windows `HidBatt` wireless devices.
/// Cached for 20 seconds and called ONLY while Volume/Mixer flyout is open (0 background load).
pub fn query_cached_snapshot(force: bool) -> BatterySnapshot {
    let cell = CACHE.get_or_init(|| Mutex::new(None));
    if !force
        && let Ok(g) = cell.lock()
        && let Some((at, snap)) = g.as_ref()
        && at.elapsed() < CACHE_TTL
    {
        return snap.clone();
    }

    let snap = query_fresh_snapshot();
    if let Ok(mut g) = cell.lock() {
        *g = Some((Instant::now(), snap.clone()));
    }
    snap
}

fn query_fresh_snapshot() -> BatterySnapshot {
    let mut snap = BatterySnapshot::default();
    let mut seen_keys: HashSet<String> = HashSet::new();

    collect_bluetooth_pnp_batteries(&mut snap, &mut seen_keys);
    collect_hid_batteries(&mut snap, &mut seen_keys);
    snap
}

fn push_battery_device(
    snap: &mut BatterySnapshot,
    seen_keys: &mut HashSet<String>,
    raw_name: &str,
    percent: u8,
    container_id: Option<String>,
) {
    if percent > 100 {
        return;
    }
    let name = clean_bt_device_name(raw_name);
    if name.is_empty() {
        return;
    }
    let norm_cid = container_id.map(|c| c.to_ascii_lowercase());
    let dedup_key = norm_cid
        .clone()
        .unwrap_or_else(|| format!("name:{}", name.to_ascii_lowercase()));

    if let Some(cid) = &norm_cid {
        snap.by_container.entry(cid.clone()).or_insert(percent);
    }
    snap.by_name_lower
        .entry(name.to_ascii_lowercase())
        .or_insert(percent);

    if seen_keys.insert(dedup_key) {
        snap.devices.push(WirelessDeviceBattery {
            name,
            percent,
            container_id: norm_cid,
        });
    }
}

fn collect_bluetooth_pnp_batteries(snap: &mut BatterySnapshot, seen_keys: &mut HashSet<String>) {
    // SAFETY: Standard SetupAPI read-only enumeration of present PnP devices.
    unsafe {
        let Ok(dev_info) = SetupDiGetClassDevsW(None, None, None, DIGCF_PRESENT | DIGCF_ALLCLASSES)
        else {
            return;
        };
        if dev_info.is_invalid() {
            return;
        }

        let mut index = 0u32;
        let mut dev_data = SP_DEVINFO_DATA {
            cbSize: std::mem::size_of::<SP_DEVINFO_DATA>() as u32,
            ..Default::default()
        };

        while SetupDiEnumDeviceInfo(dev_info, index, &mut dev_data).is_ok() {
            index += 1;

            let Some(pct) = read_devprop_byte(dev_info, &dev_data, &DEVPKEY_BLUETOOTH_BATTERY)
            else {
                continue;
            };
            if pct > 100 {
                continue;
            }

            // Skip disconnected or stale paired devices.
            if let Some(present) =
                read_devprop_bool(dev_info, &dev_data, &DEVPKEY_DEVICE_IS_PRESENT)
                && !present
            {
                continue;
            }
            if let Some(connected) =
                read_devprop_bool(dev_info, &dev_data, &DEVPKEY_AEP_IS_CONNECTED)
                && !connected
            {
                continue;
            }
            if let Some(status) =
                read_devprop_u32(dev_info, &dev_data, &DEVPKEY_DEVICE_DEVNODE_STATUS)
                && (status & DN_STARTED) == 0
            {
                continue;
            }

            let container_id =
                read_devprop_guid(dev_info, &dev_data, &DEVPKEY_DEVICE_CONTAINER_ID);
            let name = read_devprop_string(dev_info, &dev_data, &DEVPKEY_DEVICE_FRIENDLY_NAME)
                .or_else(|| read_devprop_string(dev_info, &dev_data, &DEVPKEY_NAME))
                .unwrap_or_default();

            push_battery_device(snap, seen_keys, &name, pct, container_id);
        }

        let _ = SetupDiDestroyDeviceInfoList(dev_info);
    }
}

unsafe fn read_devprop_byte(
    dev_info: windows::Win32::Devices::DeviceAndDriverInstallation::HDEVINFO,
    dev_data: &SP_DEVINFO_DATA,
    key: &DEVPROPKEY,
) -> Option<u8> {
    let mut prop_type = DEVPROPTYPE::default();
    let mut buf = [0u8; 4];
    let mut needed = 0u32;
    let ok = unsafe {
        SetupDiGetDevicePropertyW(
            dev_info,
            dev_data,
            key,
            &mut prop_type,
            Some(&mut buf),
            Some(&mut needed),
            0,
        )
        .is_ok()
    };
    if ok && prop_type == DEVPROP_TYPE_BYTE && needed >= 1 {
        Some(buf[0])
    } else {
        None
    }
}

unsafe fn read_devprop_bool(
    dev_info: windows::Win32::Devices::DeviceAndDriverInstallation::HDEVINFO,
    dev_data: &SP_DEVINFO_DATA,
    key: &DEVPROPKEY,
) -> Option<bool> {
    let mut prop_type = DEVPROPTYPE::default();
    let mut buf = [0u8; 4];
    let mut needed = 0u32;
    let ok = unsafe {
        SetupDiGetDevicePropertyW(
            dev_info,
            dev_data,
            key,
            &mut prop_type,
            Some(&mut buf),
            Some(&mut needed),
            0,
        )
        .is_ok()
    };
    if ok && prop_type == DEVPROP_TYPE_BOOLEAN && needed >= 1 {
        Some(buf[0] != 0)
    } else {
        None
    }
}

unsafe fn read_devprop_u32(
    dev_info: windows::Win32::Devices::DeviceAndDriverInstallation::HDEVINFO,
    dev_data: &SP_DEVINFO_DATA,
    key: &DEVPROPKEY,
) -> Option<u32> {
    let mut prop_type = DEVPROPTYPE::default();
    let mut buf = [0u8; 4];
    let mut needed = 0u32;
    let ok = unsafe {
        SetupDiGetDevicePropertyW(
            dev_info,
            dev_data,
            key,
            &mut prop_type,
            Some(&mut buf),
            Some(&mut needed),
            0,
        )
        .is_ok()
    };
    if ok && prop_type == DEVPROP_TYPE_UINT32 && needed >= 4 {
        Some(u32::from_le_bytes(buf))
    } else {
        None
    }
}

unsafe fn read_devprop_guid(
    dev_info: windows::Win32::Devices::DeviceAndDriverInstallation::HDEVINFO,
    dev_data: &SP_DEVINFO_DATA,
    key: &DEVPROPKEY,
) -> Option<String> {
    let mut prop_type = DEVPROPTYPE::default();
    let mut buf = [0u8; 16];
    let mut needed = 0u32;
    let ok = unsafe {
        SetupDiGetDevicePropertyW(
            dev_info,
            dev_data,
            key,
            &mut prop_type,
            Some(&mut buf),
            Some(&mut needed),
            0,
        )
        .is_ok()
    };
    if ok && prop_type == DEVPROP_TYPE_GUID && needed >= 16 {
        let g: GUID = unsafe { std::ptr::read_unaligned(buf.as_ptr() as *const GUID) };
        Some(format_guid_canonical(&g))
    } else {
        None
    }
}

unsafe fn read_devprop_string(
    dev_info: windows::Win32::Devices::DeviceAndDriverInstallation::HDEVINFO,
    dev_data: &SP_DEVINFO_DATA,
    key: &DEVPROPKEY,
) -> Option<String> {
    let mut prop_type = DEVPROPTYPE::default();
    let mut buf = [0u8; 512];
    let mut needed = 0u32;
    let ok = unsafe {
        SetupDiGetDevicePropertyW(
            dev_info,
            dev_data,
            key,
            &mut prop_type,
            Some(&mut buf),
            Some(&mut needed),
            0,
        )
        .is_ok()
    };
    if !ok || prop_type != DEVPROP_TYPE_STRING || needed < 2 {
        return None;
    }
    let byte_len = (needed as usize).min(buf.len());
    let u16_len = byte_len / 2;
    let mut wide = Vec::with_capacity(u16_len);
    for chunk in buf[..u16_len * 2].chunks_exact(2) {
        let ch = u16::from_le_bytes([chunk[0], chunk[1]]);
        if ch == 0 {
            break;
        }
        wide.push(ch);
    }
    if wide.is_empty() {
        None
    } else {
        Some(String::from_utf16_lossy(&wide))
    }
}

fn collect_hid_batteries(snap: &mut BatterySnapshot, seen_keys: &mut HashSet<String>) {
    // SAFETY: Standard Windows HidBatt device interface enumeration + read-only battery IOCTLs.
    unsafe {
        let Ok(dev_info) = SetupDiGetClassDevsW(
            Some(&GUID_DEVICE_BATTERY),
            None,
            None,
            DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
        ) else {
            return;
        };
        if dev_info.is_invalid() {
            return;
        }

        let mut index = 0u32;
        let mut iface_data = SP_DEVICE_INTERFACE_DATA {
            cbSize: std::mem::size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
            ..Default::default()
        };

        while SetupDiEnumDeviceInterfaces(
            dev_info,
            None,
            &GUID_DEVICE_BATTERY,
            index,
            &mut iface_data,
        )
        .is_ok()
        {
            index += 1;

            let mut required_bytes = 0u32;
            let _ = SetupDiGetDeviceInterfaceDetailW(
                dev_info,
                &iface_data,
                None,
                0,
                Some(&mut required_bytes),
                None,
            );
            if required_bytes == 0 || required_bytes > 4096 {
                continue;
            }

            let mut raw = vec![0u8; required_bytes as usize];
            let detail_ptr = raw.as_mut_ptr() as *mut SP_DEVICE_INTERFACE_DETAIL_DATA_W;
            (*detail_ptr).cbSize = std::mem::size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;

            let mut dev_data = SP_DEVINFO_DATA {
                cbSize: std::mem::size_of::<SP_DEVINFO_DATA>() as u32,
                ..Default::default()
            };

            if SetupDiGetDeviceInterfaceDetailW(
                dev_info,
                &iface_data,
                Some(detail_ptr),
                required_bytes,
                None,
                Some(&mut dev_data),
            )
            .is_err()
            {
                continue;
            }

            let path_ptr = std::ptr::addr_of!((*detail_ptr).DevicePath) as *const u16;
            let path = PCWSTR(path_ptr).to_string().unwrap_or_default();
            if !is_wireless_hid_battery_path(&path) {
                continue;
            }

            if let Some((dev_name, pct)) = query_hid_battery_handle(&path) {
                let container_id =
                    read_devprop_guid(dev_info, &dev_data, &DEVPKEY_DEVICE_CONTAINER_ID);
                let fallback_name =
                    read_devprop_string(dev_info, &dev_data, &DEVPKEY_DEVICE_FRIENDLY_NAME)
                        .or_else(|| read_devprop_string(dev_info, &dev_data, &DEVPKEY_NAME));
                let final_name = if !dev_name.trim().is_empty() {
                    dev_name
                } else {
                    fallback_name.unwrap_or_else(|| "Wireless HID".to_string())
                };
                push_battery_device(snap, seen_keys, &final_name, pct, container_id);
            }
        }

        let _ = SetupDiDestroyDeviceInfoList(dev_info);
    }
}

unsafe fn query_hid_battery_handle(path: &str) -> Option<(String, u8)> {
    let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
    let handle: HANDLE = unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            GENERIC_READ.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )
        .ok()?
    };
    if handle.is_invalid() || handle == INVALID_HANDLE_VALUE {
        return None;
    }

    let result = unsafe {
        let mut wait_ms = 0u32;
        let mut tag = 0u32;
        let mut returned = 0u32;
        let ok_tag = DeviceIoControl(
            handle,
            IOCTL_BATTERY_QUERY_TAG,
            Some(&mut wait_ms as *mut u32 as *const c_void),
            std::mem::size_of::<u32>() as u32,
            Some(&mut tag as *mut u32 as *mut c_void),
            std::mem::size_of::<u32>() as u32,
            Some(&mut returned),
            None,
        )
        .is_ok();
        if !ok_tag || tag == 0 {
            None
        } else {
            let mut bqi = BATTERY_QUERY_INFORMATION {
                BatteryTag: tag,
                InformationLevel: BatteryInformation,
                AtRate: 0,
            };
            let mut info = BATTERY_INFORMATION::default();
            let ok_info = DeviceIoControl(
                handle,
                IOCTL_BATTERY_QUERY_INFORMATION,
                Some(&mut bqi as *mut _ as *const c_void),
                std::mem::size_of::<BATTERY_QUERY_INFORMATION>() as u32,
                Some(&mut info as *mut _ as *mut c_void),
                std::mem::size_of::<BATTERY_INFORMATION>() as u32,
                Some(&mut returned),
                None,
            )
            .is_ok();

            let mut bws = BATTERY_WAIT_STATUS {
                BatteryTag: tag,
                ..Default::default()
            };
            let mut status = BATTERY_STATUS::default();
            let ok_status = DeviceIoControl(
                handle,
                IOCTL_BATTERY_QUERY_STATUS,
                Some(&mut bws as *mut _ as *const c_void),
                std::mem::size_of::<BATTERY_WAIT_STATUS>() as u32,
                Some(&mut status as *mut _ as *mut c_void),
                std::mem::size_of::<BATTERY_STATUS>() as u32,
                Some(&mut returned),
                None,
            )
            .is_ok();

            let pct = if ok_info && ok_status {
                compute_battery_percent(status.Capacity, info.FullChargedCapacity)
            } else {
                None
            };

            let mut name_buf = [0u16; 128];
            let mut name_q = BATTERY_QUERY_INFORMATION {
                BatteryTag: tag,
                InformationLevel: BatteryDeviceName,
                AtRate: 0,
            };
            let mut name_bytes = 0u32;
            let name = if DeviceIoControl(
                handle,
                IOCTL_BATTERY_QUERY_INFORMATION,
                Some(&mut name_q as *mut _ as *const c_void),
                std::mem::size_of::<BATTERY_QUERY_INFORMATION>() as u32,
                Some(name_buf.as_mut_ptr() as *mut c_void),
                (name_buf.len() * 2) as u32,
                Some(&mut name_bytes),
                None,
            )
            .is_ok()
                && name_bytes >= 2
            {
                let len = (name_bytes as usize / 2).min(name_buf.len());
                let end = name_buf[..len].iter().position(|&c| c == 0).unwrap_or(len);
                String::from_utf16_lossy(&name_buf[..end])
            } else {
                String::new()
            };

            pct.map(|p| (name, p))
        }
    };

    unsafe {
        let _ = CloseHandle(handle);
    }
    result
}

/// Filters `GUID_DEVICE_BATTERY` interface paths to wireless HID peripherals only,
/// excluding laptop ACPI batteries and UPS units.
pub fn is_wireless_hid_battery_path(path: &str) -> bool {
    let low = path.to_ascii_lowercase();
    low.contains("hid#") && !low.contains("acpi#") && !low.contains("pnp0c0a") && !low.contains("ups")
}

pub fn compute_battery_percent(capacity: u32, full_charged: u32) -> Option<u8> {
    if capacity == u32::MAX || full_charged == 0 || full_charged == u32::MAX {
        return None;
    }
    let pct = ((u64::from(capacity) * 100 + u64::from(full_charged) / 2) / u64::from(full_charged))
        .min(100) as u8;
    Some(pct)
}

pub fn format_guid_canonical(g: &GUID) -> String {
    format!(
        "{{{:08x}-{:04x}-{:04x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}}}",
        g.data1,
        g.data2,
        g.data3,
        g.data4[0],
        g.data4[1],
        g.data4[2],
        g.data4[3],
        g.data4[4],
        g.data4[5],
        g.data4[6],
        g.data4[7],
    )
}

pub fn clean_bt_device_name(raw: &str) -> String {
    let mut s = raw.trim().to_string();
    for suffix in [
        " Hands-Free AG Audio",
        " Hands-Free Audio",
        " Hands-Free",
        " Avrcp Transport",
        " Stereo",
        " HID-compliant mouse",
        " HID-compliant keyboard",
    ] {
        if let Some(stripped) = s.strip_suffix(suffix) {
            s = stripped.trim().to_string();
        }
    }
    s
}

/// Draws a crisp human-readable battery icon + percentage anchored to `right_x` (right edge),
/// returning the total horizontal width consumed so labels never collide with it.
pub fn draw_battery_badge(
    r: &FlyoutRenderer,
    right_x: f32,
    cy: f32,
    pct: u8,
    pal: ThemePalette,
) -> f32 {
    let fill_color = if pct <= 20 {
        pal.danger
    } else if pct <= 45 {
        RgbaF::rgb(235, 165, 32, 0.96)
    } else {
        pal.success
    };
    let text = format!("{pct}%");
    let text_w = 30.0f32;
    let icon_w = 19.0f32; // 16 body + 2 tip + 1 gap
    let gap = 4.0f32;
    let total_w = icon_w + gap + text_w;
    let start_x = right_x - total_w;

    // Horizontal battery outline + positive terminal nub on the right
    let by = cy - 5.0;
    r.stroke_rounded_rect(start_x, by, 16.0, 10.0, 2.2, 1.2, pal.muted);
    r.fill_rounded_rect(start_x + 16.8, cy - 2.2, 2.2, 4.4, 0.8, pal.muted);

    // Charge level fill bar inside the battery body
    let inner_max = 12.0f32;
    let fill_w = (inner_max * (f32::from(pct.min(100)) / 100.0)).max(if pct > 0 { 1.6 } else { 0.0 });
    if fill_w > 0.0 {
        r.fill_rounded_rect(start_x + 2.0, by + 2.0, fill_w, 6.0, 1.1, fill_color);
    }

    let text_col = if pct <= 20 { pal.danger } else { pal.muted };
    r.draw_text(
        &text,
        start_x + icon_w + gap,
        cy - 9.0,
        text_w,
        18.0,
        FontKind::Xs,
        TextAlign::Right,
        text_col,
    );
    total_w
}

/// Renders a compact bottom strip for connected wireless peripherals (mouse/keyboard/etc.)
/// when at least one non-audio wireless battery is present.
pub fn render_peripherals_strip(
    r: &FlyoutRenderer,
    peripherals: &[WirelessDeviceBattery],
    x: f32,
    y: f32,
    w: f32,
    pal: ThemePalette,
) {
    if peripherals.is_empty() {
        return;
    }
    let h = 28.0f32;
    r.fill_rounded_rect(x, y, w, h, 8.0, pal.card_bg);
    r.stroke_rounded_rect(x, y, w, h, 8.0, 1.0, pal.border);

    let first = &peripherals[0];
    let label = if peripherals.len() == 1 {
        first.name.clone()
    } else {
        format!("{} (+{})", first.name, peripherals.len() - 1)
    };
    let badge_w = draw_battery_badge(r, x + w - 10.0, y + h * 0.5, first.percent, pal);
    r.draw_text(
        &label,
        x + 10.0,
        y,
        (w - badge_w - 26.0).max(40.0),
        h,
        FontKind::Xs,
        TextAlign::Left,
        pal.muted,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hid_battery_path_filter_excludes_laptop_acpi_and_ups() {
        assert!(is_wireless_hid_battery_path(
            r"\\?\hid#vid_046d&pid_c539&mi_02#8&1234#{72631e54-78a4-11d0-bcf7-00aa00b7b32a}"
        ));
        assert!(!is_wireless_hid_battery_path(
            r"\\?\acpi#pnp0c0a#1#{72631e54-78a4-11d0-bcf7-00aa00b7b32a}"
        ));
        assert!(!is_wireless_hid_battery_path(
            r"\\?\hid#vid_051d&pid_0002_ups#7&1234"
        ));
    }

    #[test]
    fn battery_percent_handles_bounds_and_unknown_sentinel() {
        assert_eq!(compute_battery_percent(u32::MAX, 100), None);
        assert_eq!(compute_battery_percent(50, 0), None);
        assert_eq!(compute_battery_percent(74, 100), Some(74));
        assert_eq!(compute_battery_percent(120, 100), Some(100));
    }

    #[test]
    fn clean_name_strips_bluetooth_profile_suffixes() {
        assert_eq!(
            clean_bt_device_name("WH-1000XM5 Hands-Free AG Audio"),
            "WH-1000XM5"
        );
        assert_eq!(clean_bt_device_name("AirPods Pro Stereo"), "AirPods Pro");
    }

    #[test]
    fn snapshot_matches_audio_by_container_then_name_and_hides_duplicates_from_peripherals() {
        let mut snap = BatterySnapshot::default();
        let mut seen = HashSet::new();
        push_battery_device(
            &mut snap,
            &mut seen,
            "Sony WH-1000XM5 Hands-Free AG Audio",
            85,
            Some("{AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE}".to_string()),
        );
        push_battery_device(
            &mut snap,
            &mut seen,
            "MX Master 3S",
            62,
            Some("{11111111-2222-3333-4444-555555555555}".to_string()),
        );

        assert_eq!(
            snap.lookup_audio_device(
                Some("{aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee}"),
                "Headphones (Sony WH-1000XM5)"
            ),
            Some(85)
        );
        assert_eq!(
            snap.lookup_audio_device(None, "Headphones (Sony WH-1000XM5 Stereo)"),
            Some(85)
        );
        assert_eq!(snap.lookup_audio_device(None, "Speakers (Realtek)"), None);

        let mut audio_cids = HashSet::new();
        audio_cids.insert("{aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee}".to_string());
        let periphs = snap.non_audio_peripherals(&audio_cids, &[]);
        assert_eq!(periphs.len(), 1);
        assert_eq!(periphs[0].name, "MX Master 3S");
        assert_eq!(periphs[0].percent, 62);
    }
}
