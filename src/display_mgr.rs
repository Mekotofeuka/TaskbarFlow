use crate::win32_api;
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use windows::Win32::Devices::Display::{
    DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO, DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
    DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME, DISPLAYCONFIG_DEVICE_INFO_HEADER,
    DISPLAYCONFIG_DEVICE_INFO_SET_ADVANCED_COLOR_STATE, DISPLAYCONFIG_DEVICE_INFO_TYPE,
    DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO, DISPLAYCONFIG_MODE_INFO,
    DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EMBEDDED,
    DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EXTERNAL,
    DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DVI, DISPLAYCONFIG_OUTPUT_TECHNOLOGY_HDMI,
    DISPLAYCONFIG_OUTPUT_TECHNOLOGY_HD15, DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INTERNAL,
    DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_SET_ADVANCED_COLOR_STATE,
    DISPLAYCONFIG_SOURCE_DEVICE_NAME, DISPLAYCONFIG_TARGET_DEVICE_NAME,
    DISPLAYCONFIG_TOPOLOGY_CLONE, DISPLAYCONFIG_TOPOLOGY_EXTEND, DISPLAYCONFIG_TOPOLOGY_EXTERNAL,
    DISPLAYCONFIG_TOPOLOGY_ID, DISPLAYCONFIG_TOPOLOGY_INTERNAL, DisplayConfigGetDeviceInfo,
    DisplayConfigSetDeviceInfo, GetDisplayConfigBufferSizes, QDC_ALL_PATHS, QDC_DATABASE_CURRENT,
    QDC_ONLY_ACTIVE_PATHS, QueryDisplayConfig, SDC_APPLY, SDC_TOPOLOGY_CLONE, SDC_TOPOLOGY_EXTEND,
    SDC_TOPOLOGY_EXTERNAL, SDC_TOPOLOGY_INTERNAL, SetDisplayConfig,
};
use windows::Win32::Graphics::Gdi::{
    DISPLAYCONFIG_COLOR_ENCODING_RGB, DISPLAYCONFIG_COLOR_ENCODING_YCBCR420,
    DISPLAYCONFIG_COLOR_ENCODING_YCBCR422, DISPLAYCONFIG_COLOR_ENCODING_YCBCR444,
};
use windows::Win32::Foundation::{HWND, LPARAM, LUID, POINT, RECT};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, IDXGIFactory1,
};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CDS_GLOBAL, CDS_TEST, CDS_TYPE,
    CDS_UPDATEREGISTRY, ChangeDisplaySettingsExW, CreateCompatibleDC, CreateDCW, CreateDIBSection,
    DEVMODEW, DIB_RGB_COLORS, DISP_CHANGE_SUCCESSFUL, DM_DISPLAYFREQUENCY, DM_PELSHEIGHT,
    DM_PELSWIDTH, DeleteDC, DeleteObject, ENUM_CURRENT_SETTINGS, EnumDisplaySettingsExW, GetDC,
    HBITMAP, HGDIOBJ, MONITOR_DEFAULTTONEAREST, MonitorFromPoint, PaintDesktop, ReleaseDC, SRCCOPY,
    SelectObject, SetViewportOrgEx,
};
use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, EnumWindows, FindWindowExW, IsWindowVisible, PW_RENDERFULLCONTENT,
};
use windows::core::{BOOL, PCWSTR};

#[link(name = "gdi32")]
unsafe extern "system" {
    fn SetDeviceGammaRamp(hdc: *mut core::ffi::c_void, lp_ramp: *const core::ffi::c_void) -> i32;
}

const DPI_SCALE_VALUES: &[u32] = &[100, 125, 150, 175, 200, 225, 250, 300, 350, 400, 450, 500];
const DISPLAYCONFIG_DEVICE_INFO_GET_DPI_SCALE: i32 = -3;
const DISPLAYCONFIG_DEVICE_INFO_SET_DPI_SCALE: i32 = -4;
const DM_INTERLACED_FLAG: u32 = 0x0000_0002;

#[repr(C)]
struct DisplayConfigSourceDpiScaleGet {
    header: DISPLAYCONFIG_DEVICE_INFO_HEADER,
    min_scale_rel: i32,
    cur_scale_rel: i32,
    max_scale_rel: i32,
}

#[repr(C)]
struct DisplayConfigSourceDpiScaleSet {
    header: DISPLAYCONFIG_DEVICE_INFO_HEADER,
    scale_rel: i32,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct ResolutionOption {
    pub width: u32,
    pub height: u32,
    pub hz_list: Vec<u32>,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct DisplaySnapshot {
    pub topology: String,
    pub displays: Vec<DisplayDetails>,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct DisplayDetails {
    pub device_name: String,
    pub friendly_name: String,
    pub connector: String,
    pub is_primary: bool,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
    pub available_hz: Vec<u32>,
    pub available_resolutions: Vec<ResolutionOption>,
    pub scale_pct: u32,
    pub available_scales: Vec<u32>,
    pub bits_per_channel: u32,
    pub color_encoding: String,
    pub hdr_supported: bool,
    pub hdr_enabled: bool,
    pub gpu_name: String,
    pub vram_mb: u64,
    pub shared_ram_mb: u64,
    pub pos_x: i32,
    pub pos_y: i32,
}

#[derive(Debug, Clone, Serialize)]
pub struct PendingDisplayPrompt {
    pub kind: String,
    pub summary: String,
    pub prev_summary: String,
    pub timeout_sec: u32,
    pub generation: u64,
}

#[derive(Clone)]
enum PendingChange {
    Mode {
        device_name: String,
        prev_w: u32,
        prev_h: u32,
        prev_hz: u32,
        new_w: u32,
        new_h: u32,
        new_hz: u32,
    },
    Topology {
        prev_topology: String,
    },
}

static PENDING_CHANGE: OnceLock<Mutex<Option<PendingChange>>> = OnceLock::new();
static REVERT_GEN: AtomicU64 = AtomicU64::new(1);

fn pending_slot() -> &'static Mutex<Option<PendingChange>> {
    PENDING_CHANGE.get_or_init(|| Mutex::new(None))
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct PreviewAssets {
    pub tray_data_url: Option<String>,
    pub tray_width: u32,
    pub tray_height: u32,
    pub wallpaper_data_url: Option<String>,
}

#[derive(Clone)]
struct GpuInfo {
    name: String,
    vram_mb: u64,
    shared_mb: u64,
}

fn luid_key(luid: LUID) -> u64 {
    ((luid.HighPart as u32 as u64) << 32) | (luid.LowPart as u64)
}

fn wide_to_string(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end]).trim().to_string()
}

fn query_gpus_by_luid() -> (HashMap<u64, GpuInfo>, Option<GpuInfo>) {
    let mut by_luid = HashMap::new();
    let mut fallback = None;
    // SAFETY: Standard DXGI 1.1 adapter enumeration.
    let Ok(factory) = (unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }) else {
        return (by_luid, fallback);
    };
    let mut idx = 0u32;
    while let Ok(adapter) = unsafe { factory.EnumAdapters1(idx) } {
        idx += 1;
        if let Ok(desc) = unsafe { adapter.GetDesc1() } {
            let is_sw = (desc.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32)) != 0;
            let info = GpuInfo {
                name: wide_to_string(&desc.Description),
                vram_mb: (desc.DedicatedVideoMemory as u64) / (1024 * 1024),
                shared_mb: (desc.SharedSystemMemory as u64) / (1024 * 1024),
            };
            by_luid.insert(luid_key(desc.AdapterLuid), info.clone());
            if !is_sw && fallback.is_none() {
                fallback = Some(info);
            }
        }
    }
    (by_luid, fallback)
}

fn connector_label(tech: i32) -> &'static str {
    if tech == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_HDMI.0 {
        "HDMI"
    } else if tech == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EXTERNAL.0 {
        "DisplayPort"
    } else if tech == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EMBEDDED.0 {
        "eDP"
    } else if tech == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DVI.0 {
        "DVI"
    } else if tech == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_HD15.0 {
        "VGA"
    } else if tech == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INTERNAL.0 {
        "Internal"
    } else {
        "Display"
    }
}

fn color_encoding_label(enc: i32) -> &'static str {
    if enc == DISPLAYCONFIG_COLOR_ENCODING_RGB.0 {
        "RGB"
    } else if enc == DISPLAYCONFIG_COLOR_ENCODING_YCBCR444.0 {
        "YCbCr 4:4:4"
    } else if enc == DISPLAYCONFIG_COLOR_ENCODING_YCBCR422.0 {
        "YCbCr 4:2:2"
    } else if enc == DISPLAYCONFIG_COLOR_ENCODING_YCBCR420.0 {
        "YCbCr 4:2:0"
    } else {
        "RGB"
    }
}

fn query_dpi_scales(adapter_id: LUID, source_id: u32) -> Option<(u32, Vec<u32>)> {
    let mut req = DisplayConfigSourceDpiScaleGet {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_TYPE(DISPLAYCONFIG_DEVICE_INFO_GET_DPI_SCALE),
            size: std::mem::size_of::<DisplayConfigSourceDpiScaleGet>() as u32,
            adapterId: adapter_id,
            id: source_id,
        },
        min_scale_rel: 0,
        cur_scale_rel: 0,
        max_scale_rel: 0,
    };
    // SAFETY: Standard Windows CCD DPI scale query header.
    if unsafe { DisplayConfigGetDeviceInfo(&mut req.header) } != 0 {
        return None;
    }
    let rec_idx = (-req.min_scale_rel).max(0) as usize;
    let cur_idx = (rec_idx as i32 + req.cur_scale_rel)
        .clamp(0, (DPI_SCALE_VALUES.len() - 1) as i32) as usize;
    let max_idx = (rec_idx as i32 + req.max_scale_rel)
        .clamp(0, (DPI_SCALE_VALUES.len() - 1) as i32) as usize;
    let scales = DPI_SCALE_VALUES[..=max_idx].to_vec();
    Some((DPI_SCALE_VALUES[cur_idx], scales))
}

fn detect_current_topology(displays: &[DisplayDetails]) -> String {
    let mut path_count = 0u32;
    let mut mode_count = 0u32;
    // SAFETY: Query current Windows display database topology id.
    if unsafe { GetDisplayConfigBufferSizes(QDC_DATABASE_CURRENT, &mut path_count, &mut mode_count) }.is_ok()
        && path_count > 0
    {
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
        let mut topo = DISPLAYCONFIG_TOPOLOGY_ID::default();
        if unsafe {
            QueryDisplayConfig(
                QDC_DATABASE_CURRENT,
                &mut path_count,
                paths.as_mut_ptr(),
                &mut mode_count,
                modes.as_mut_ptr(),
                Some(&mut topo),
            )
        }
        .is_ok()
        {
            if topo == DISPLAYCONFIG_TOPOLOGY_EXTEND {
                return "extend".to_string();
            }
            if topo == DISPLAYCONFIG_TOPOLOGY_CLONE {
                return "clone".to_string();
            }
            if topo == DISPLAYCONFIG_TOPOLOGY_INTERNAL {
                return "internal".to_string();
            }
            if topo == DISPLAYCONFIG_TOPOLOGY_EXTERNAL {
                return "external".to_string();
            }
        }
    }
    if displays.len() >= 2 {
        let same_origin = displays
            .iter()
            .all(|d| d.pos_x == displays[0].pos_x && d.pos_y == displays[0].pos_y);
        if same_origin {
            "clone".to_string()
        } else {
            "extend".to_string()
        }
    } else {
        "internal".to_string()
    }
}

pub fn query_displays() -> DisplaySnapshot {
    let (gpus, fallback_gpu) = query_gpus_by_luid();
    let mut path_count = 0u32;
    let mut mode_count = 0u32;
    // SAFETY: Queries buffer sizes for active display paths.
    if unsafe { GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count) }.is_err()
        || path_count == 0
    {
        return DisplaySnapshot {
            topology: "internal".to_string(),
            displays: Vec::new(),
        };
    }

    let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
    let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
    // SAFETY: Buffer lengths match path_count and mode_count.
    if unsafe {
        QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut path_count,
            paths.as_mut_ptr(),
            &mut mode_count,
            modes.as_mut_ptr(),
            None,
        )
    }
    .is_err()
    {
        return DisplaySnapshot {
            topology: "internal".to_string(),
            displays: Vec::new(),
        };
    }
    paths.truncate(path_count as usize);

    let mut out = Vec::new();
    for path in &paths {
        let mut src_name = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                size: std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                adapterId: path.sourceInfo.adapterId,
                id: path.sourceInfo.id,
            },
            ..Default::default()
        };
        // SAFETY: Valid sized header for source device name.
        if unsafe { DisplayConfigGetDeviceInfo(&mut src_name.header) } != 0 {
            continue;
        }
        let dev_name = wide_to_string(&src_name.viewGdiDeviceName);
        if dev_name.is_empty() {
            continue;
        }

        let mut tgt_name = DISPLAYCONFIG_TARGET_DEVICE_NAME {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
                size: std::mem::size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32,
                adapterId: path.targetInfo.adapterId,
                id: path.targetInfo.id,
            },
            ..Default::default()
        };
        // SAFETY: Valid sized header for target friendly name.
        let friendly = if unsafe { DisplayConfigGetDeviceInfo(&mut tgt_name.header) } == 0 {
            let s = wide_to_string(&tgt_name.monitorFriendlyDeviceName);
            if s.is_empty() { dev_name.clone() } else { s }
        } else {
            dev_name.clone()
        };
        let connector = connector_label(path.targetInfo.outputTechnology.0).to_string();

        let mut color_info = DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO,
                size: std::mem::size_of::<DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO>() as u32,
                adapterId: path.targetInfo.adapterId,
                id: path.targetInfo.id,
            },
            ..Default::default()
        };
        let (mut bpc, mut hdr_sup, mut hdr_on, mut color_enc) =
            (8u32, false, false, "RGB".to_string());
        // SAFETY: Valid sized header for advanced color info.
        if unsafe { DisplayConfigGetDeviceInfo(&mut color_info.header) } == 0 {
            if color_info.bitsPerColorChannel > 0 {
                bpc = color_info.bitsPerColorChannel;
            }
            color_enc = color_encoding_label(color_info.colorEncoding.0).to_string();
            let bits = unsafe { color_info.Anonymous.value };
            hdr_sup = (bits & 0x1) != 0;
            hdr_on = (bits & 0x2) != 0;
        }

        let dev_wide: Vec<u16> = dev_name.encode_utf16().chain(std::iter::once(0)).collect();
        let mut dm = DEVMODEW {
            dmSize: std::mem::size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        // SAFETY: Queries current GDI display settings for dev_wide.
        if !unsafe { EnumDisplaySettingsExW(PCWSTR(dev_wide.as_ptr()), ENUM_CURRENT_SETTINGS, &mut dm, Default::default()) }.as_bool() {
            continue;
        }
        let width = dm.dmPelsWidth;
        let height = dm.dmPelsHeight;
        let refresh_hz = dm.dmDisplayFrequency;
        let bpp = dm.dmBitsPerPel;
        let pos = unsafe { dm.Anonymous1.Anonymous2.dmPosition };
        let is_primary = pos.x == 0 && pos.y == 0;

        // Collect all valid non-interlaced 32bpp resolutions and their supported refresh rates.
        let mut res_map: BTreeMap<(u32, u32), Vec<u32>> = BTreeMap::new();
        let mut mode_idx = 0u32;
        loop {
            let mut m = DEVMODEW {
                dmSize: std::mem::size_of::<DEVMODEW>() as u16,
                ..Default::default()
            };
            let ok = unsafe {
                EnumDisplaySettingsExW(
                    PCWSTR(dev_wide.as_ptr()),
                    windows::Win32::Graphics::Gdi::ENUM_DISPLAY_SETTINGS_MODE(mode_idx),
                    &mut m,
                    Default::default(),
                )
            }
            .as_bool();
            if !ok {
                break;
            }
            mode_idx += 1;
            let disp_flags = unsafe { m.Anonymous2.dmDisplayFlags };
            let interlaced = (disp_flags & DM_INTERLACED_FLAG) != 0;
            if !interlaced
                && m.dmBitsPerPel == bpp
                && m.dmPelsWidth >= 800
                && m.dmPelsHeight >= 600
                && m.dmDisplayFrequency >= 24
            {
                res_map
                    .entry((m.dmPelsWidth, m.dmPelsHeight))
                    .or_default()
                    .push(m.dmDisplayFrequency);
            }
        }
        let mut available_resolutions: Vec<ResolutionOption> = res_map
            .into_iter()
            .map(|((w, h), mut hzs)| {
                hzs.sort_unstable();
                hzs.dedup();
                ResolutionOption {
                    width: w,
                    height: h,
                    hz_list: hzs,
                }
            })
            .collect();
        available_resolutions
            .sort_by(|a, b| (b.width * b.height).cmp(&(a.width * a.height)).then(b.width.cmp(&a.width)));

        let available_hz = available_resolutions
            .iter()
            .find(|r| r.width == width && r.height == height)
            .map(|r| r.hz_list.clone())
            .unwrap_or_else(|| vec![refresh_hz]);

        // Monitor DPI / scaling percentage + available native scale steps.
        let (scale_pct, available_scales) =
            if let Some((cur, list)) = query_dpi_scales(path.sourceInfo.adapterId, path.sourceInfo.id) {
                (cur, list)
            } else {
                let center = POINT {
                    x: pos.x + (width as i32) / 2,
                    y: pos.y + (height as i32) / 2,
                };
                let pct = unsafe {
                    let hmon = MonitorFromPoint(center, MONITOR_DEFAULTTONEAREST);
                    let mut dx = 96u32;
                    let mut dy = 96u32;
                    if GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dx, &mut dy).is_ok() && dx > 0 {
                        (dx * 100 + 48) / 96
                    } else {
                        100
                    }
                };
                (pct, vec![100, 125, 150, 175])
            };

        let gpu = gpus
            .get(&luid_key(path.sourceInfo.adapterId))
            .or(fallback_gpu.as_ref());
        let (gpu_name, vram_mb, shared_ram_mb) = match gpu {
            Some(g) => (g.name.clone(), g.vram_mb, g.shared_mb),
            None => (String::new(), 0, 0),
        };

        out.push(DisplayDetails {
            device_name: dev_name,
            friendly_name: friendly,
            connector,
            is_primary,
            width,
            height,
            refresh_hz,
            available_hz,
            available_resolutions,
            scale_pct,
            available_scales,
            bits_per_channel: bpc,
            color_encoding: color_enc,
            hdr_supported: hdr_sup,
            hdr_enabled: hdr_on,
            gpu_name,
            vram_mb,
            shared_ram_mb,
            pos_x: pos.x,
            pos_y: pos.y,
        });
    }

    out.sort_by_key(|d| (!d.is_primary, d.device_name.clone()));
    let topology = detect_current_topology(&out);
    DisplaySnapshot {
        topology,
        displays: out,
    }
}

fn find_active_path(device_name: &str) -> Option<DISPLAYCONFIG_PATH_INFO> {
    let mut path_count = 0u32;
    let mut mode_count = 0u32;
    if unsafe { GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count) }.is_err()
        || path_count == 0
    {
        return None;
    }
    let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
    let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
    if unsafe {
        QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut path_count,
            paths.as_mut_ptr(),
            &mut mode_count,
            modes.as_mut_ptr(),
            None,
        )
    }
    .is_err()
    {
        return None;
    }
    paths.truncate(path_count as usize);
    for p in paths {
        let mut src_name = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                size: std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                adapterId: p.sourceInfo.adapterId,
                id: p.sourceInfo.id,
            },
            ..Default::default()
        };
        if unsafe { DisplayConfigGetDeviceInfo(&mut src_name.header) } == 0
            && wide_to_string(&src_name.viewGdiDeviceName).eq_ignore_ascii_case(device_name)
        {
            return Some(p);
        }
    }
    None
}

/// Applies a display resolution + refresh rate TEMPORARILY (without registry persistence)
/// and arms an automatic 12-second Rust failsafe revert if not confirmed within 10s in UI.
pub fn begin_display_mode(
    device_name: &str,
    friendly_name: &str,
    req_w: u32,
    req_h: u32,
    req_hz: u32,
) -> Result<PendingDisplayPrompt, String> {
    if !(640..=15360).contains(&req_w) || !(480..=8640).contains(&req_h) || !(24..=600).contains(&req_hz) {
        return Err("invalid display mode parameters".into());
    }
    let dev_wide: Vec<u16> = device_name.encode_utf16().chain(std::iter::once(0)).collect();
    let mut cur = DEVMODEW {
        dmSize: std::mem::size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    // SAFETY: Queries current mode, verifies candidate with CDS_TEST, applies temporarily.
    unsafe {
        if !EnumDisplaySettingsExW(
            PCWSTR(dev_wide.as_ptr()),
            ENUM_CURRENT_SETTINGS,
            &mut cur,
            Default::default(),
        )
        .as_bool()
        {
            return Err("display device not found".into());
        }
        let prev_w = cur.dmPelsWidth;
        let prev_h = cur.dmPelsHeight;
        let prev_hz = cur.dmDisplayFrequency;
        if prev_w == req_w && prev_h == req_h && prev_hz == req_hz {
            return Err("already active".into());
        }

        // Validate against exact supported modes (auto-pick nearest Hz if resolution changed).
        let mut target_hz = req_hz;
        let mut hzs_for_res = Vec::new();
        let mut idx = 0u32;
        loop {
            let mut m = DEVMODEW {
                dmSize: std::mem::size_of::<DEVMODEW>() as u16,
                ..Default::default()
            };
            if !EnumDisplaySettingsExW(
                PCWSTR(dev_wide.as_ptr()),
                windows::Win32::Graphics::Gdi::ENUM_DISPLAY_SETTINGS_MODE(idx),
                &mut m,
                Default::default(),
            )
            .as_bool()
            {
                break;
            }
            idx += 1;
            let disp_flags = m.Anonymous2.dmDisplayFlags;
            if (disp_flags & DM_INTERLACED_FLAG) == 0
                && m.dmBitsPerPel == cur.dmBitsPerPel
                && m.dmPelsWidth == req_w
                && m.dmPelsHeight == req_h
            {
                hzs_for_res.push(m.dmDisplayFrequency);
            }
        }
        if hzs_for_res.is_empty() {
            return Err("unsupported resolution".into());
        }
        if !hzs_for_res.contains(&target_hz) {
            target_hz = *hzs_for_res.iter().max().unwrap_or(&req_hz);
        }

        let mut next = cur;
        next.dmPelsWidth = req_w;
        next.dmPelsHeight = req_h;
        next.dmDisplayFrequency = target_hz;
        next.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT | DM_DISPLAYFREQUENCY;

        let test = ChangeDisplaySettingsExW(PCWSTR(dev_wide.as_ptr()), Some(&next), None, CDS_TEST, None);
        if test != DISP_CHANGE_SUCCESSFUL {
            return Err(format!("mode rejected by driver ({})", test.0));
        }

        // Apply TEMPORARILY (flags = 0, no CDS_UPDATEREGISTRY) until user confirms!
        let apply = ChangeDisplaySettingsExW(
            PCWSTR(dev_wide.as_ptr()),
            Some(&next),
            None,
            CDS_TYPE(0),
            None,
        );
        if apply != DISP_CHANGE_SUCCESSFUL {
            return Err(format!("mode apply failed ({})", apply.0));
        }

        let rev_gen = REVERT_GEN.fetch_add(1, Ordering::AcqRel) + 1;
        if let Ok(mut guard) = pending_slot().lock() {
            *guard = Some(PendingChange::Mode {
                device_name: device_name.to_string(),
                prev_w,
                prev_h,
                prev_hz,
                new_w: req_w,
                new_h: req_h,
                new_hz: target_hz,
            });
        }
        spawn_failsafe_watchdog(rev_gen);

        let label = if friendly_name.is_empty() { device_name } else { friendly_name };
        Ok(PendingDisplayPrompt {
            kind: "mode".to_string(),
            summary: format!("{label}: {req_w}×{req_h} @ {target_hz} Hz"),
            prev_summary: format!("{prev_w}×{prev_h} @ {prev_hz} Hz"),
            timeout_sec: 10,
            generation: rev_gen,
        })
    }
}

/// Switches display topology with automatic 12-second failsafe revert if unconfirmed.
pub fn begin_display_topology(mode: &str) -> Result<PendingDisplayPrompt, String> {
    let snap = query_displays();
    let prev_topology = snap.topology;
    if prev_topology == mode {
        return Err("already active".into());
    }
    apply_topology_raw(mode)?;
    let rev_gen = REVERT_GEN.fetch_add(1, Ordering::AcqRel) + 1;
    if let Ok(mut guard) = pending_slot().lock() {
        *guard = Some(PendingChange::Topology {
            prev_topology: prev_topology.clone(),
        });
    }
    spawn_failsafe_watchdog(rev_gen);
    Ok(PendingDisplayPrompt {
        kind: "topology".to_string(),
        summary: mode.to_string(),
        prev_summary: prev_topology,
        timeout_sec: 10,
        generation: rev_gen,
    })
}

fn apply_topology_raw(mode: &str) -> Result<(), String> {
    let flag = match mode {
        "extend" => SDC_TOPOLOGY_EXTEND,
        "clone" => SDC_TOPOLOGY_CLONE,
        "internal" => SDC_TOPOLOGY_INTERNAL,
        "external" => SDC_TOPOLOGY_EXTERNAL,
        _ => return Err("unknown topology".into()),
    };
    // SAFETY: Standard Windows display topology switch (same API as Win+P).
    let code = unsafe { SetDisplayConfig(None, None, SDC_APPLY | flag) };
    if code == 0 {
        Ok(())
    } else {
        Err(format!("SetDisplayConfig failed ({code})"))
    }
}

/// Immediately switches display topology like Win+P (used by the Displays quick flyout).
pub fn apply_topology_direct(mode: &str) -> Result<(), String> {
    apply_topology_raw(mode)
}

/// Counts physically connected display targets (including monitors temporarily disabled by
/// "1st only" / "2nd only" mode, while returning 1 on single-monitor PCs).
pub fn count_connected_displays() -> usize {
    let mut path_count = 0u32;
    let mut mode_count = 0u32;
    // SAFETY: Standard CCD query for all display paths to count physically available targets.
    unsafe {
        if GetDisplayConfigBufferSizes(QDC_ALL_PATHS, &mut path_count, &mut mode_count).is_err()
            || path_count == 0
        {
            return query_displays().displays.len();
        }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
        if QueryDisplayConfig(
            QDC_ALL_PATHS,
            &mut path_count,
            paths.as_mut_ptr(),
            &mut mode_count,
            modes.as_mut_ptr(),
            None,
        )
        .is_err()
        {
            return query_displays().displays.len();
        }
        let mut unique = std::collections::HashSet::new();
        for p in &paths[..path_count as usize] {
            if p.targetInfo.targetAvailable.as_bool() {
                unique.insert((
                    p.targetInfo.adapterId.LowPart,
                    p.targetInfo.adapterId.HighPart,
                    p.targetInfo.id,
                ));
            }
        }
        unique.len()
    }
}

fn spawn_failsafe_watchdog(expected_gen: u64) {
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(12));
        if REVERT_GEN.load(Ordering::Acquire) == expected_gen {
            let _ = revert_display_change();
        }
    });
}

/// Permanently commits the pending temporary display mode to the Windows registry.
pub fn confirm_display_change() -> Result<(), String> {
    REVERT_GEN.fetch_add(1, Ordering::AcqRel);
    let pending = pending_slot().lock().ok().and_then(|mut g| g.take());
    if let Some(PendingChange::Mode {
        device_name,
        new_w,
        new_h,
        new_hz,
        ..
    }) = pending
    {
        let dev_wide: Vec<u16> = device_name.encode_utf16().chain(std::iter::once(0)).collect();
        let mut dm = DEVMODEW {
            dmSize: std::mem::size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        // SAFETY: Persists confirmed mode into registry.
        unsafe {
            if EnumDisplaySettingsExW(
                PCWSTR(dev_wide.as_ptr()),
                ENUM_CURRENT_SETTINGS,
                &mut dm,
                Default::default(),
            )
            .as_bool()
            {
                dm.dmPelsWidth = new_w;
                dm.dmPelsHeight = new_h;
                dm.dmDisplayFrequency = new_hz;
                dm.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT | DM_DISPLAYFREQUENCY;
                let res = ChangeDisplaySettingsExW(
                    PCWSTR(dev_wide.as_ptr()),
                    Some(&dm),
                    None,
                    CDS_UPDATEREGISTRY | CDS_GLOBAL,
                    None,
                );
                if res != DISP_CHANGE_SUCCESSFUL {
                    return Err(format!("persist failed ({})", res.0));
                }
            }
        }
    }
    Ok(())
}

/// Immediately restores the previous working display mode or topology.
pub fn revert_display_change() -> Result<bool, String> {
    REVERT_GEN.fetch_add(1, Ordering::AcqRel);
    let pending = pending_slot().lock().ok().and_then(|mut g| g.take());
    let Some(change) = pending else {
        return Ok(false);
    };
    match change {
        PendingChange::Mode {
            device_name,
            prev_w,
            prev_h,
            prev_hz,
            ..
        } => {
            let dev_wide: Vec<u16> = device_name.encode_utf16().chain(std::iter::once(0)).collect();
            let mut dm = DEVMODEW {
                dmSize: std::mem::size_of::<DEVMODEW>() as u16,
                ..Default::default()
            };
            // SAFETY: Restores prior verified resolution and refresh rate.
            unsafe {
                if EnumDisplaySettingsExW(
                    PCWSTR(dev_wide.as_ptr()),
                    ENUM_CURRENT_SETTINGS,
                    &mut dm,
                    Default::default(),
                )
                .as_bool()
                {
                    dm.dmPelsWidth = prev_w;
                    dm.dmPelsHeight = prev_h;
                    dm.dmDisplayFrequency = prev_hz;
                    dm.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT | DM_DISPLAYFREQUENCY;
                    let _ = ChangeDisplaySettingsExW(
                        PCWSTR(dev_wide.as_ptr()),
                        Some(&dm),
                        None,
                        CDS_TYPE(0),
                        None,
                    );
                }
            }
            Ok(true)
        }
        PendingChange::Topology { prev_topology, .. } => {
            apply_topology_raw(&prev_topology)?;
            Ok(true)
        }
    }
}

pub fn revert_pending_if_any() {
    let _ = revert_display_change();
}

/// Natively changes per-monitor Windows DPI scaling without opening Windows Settings.
pub fn set_display_scale(device_name: &str, scale_pct: u32) -> Result<(), String> {
    let Some(target_idx) = DPI_SCALE_VALUES.iter().position(|&v| v == scale_pct) else {
        return Err("unsupported scale percentage".into());
    };
    let path = find_active_path(device_name).ok_or_else(|| "display path not found".to_string())?;
    let mut get_req = DisplayConfigSourceDpiScaleGet {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_TYPE(DISPLAYCONFIG_DEVICE_INFO_GET_DPI_SCALE),
            size: std::mem::size_of::<DisplayConfigSourceDpiScaleGet>() as u32,
            adapterId: path.sourceInfo.adapterId,
            id: path.sourceInfo.id,
        },
        min_scale_rel: 0,
        cur_scale_rel: 0,
        max_scale_rel: 0,
    };
    // SAFETY: Queries valid DPI scale bounds before applying relative scale step.
    if unsafe { DisplayConfigGetDeviceInfo(&mut get_req.header) } != 0 {
        return Err("DPI scale query failed".into());
    }
    let rec_idx = (-get_req.min_scale_rel).max(0) as usize;
    let rel = (target_idx as i32 - rec_idx as i32).clamp(get_req.min_scale_rel, get_req.max_scale_rel);
    let set_req = DisplayConfigSourceDpiScaleSet {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_TYPE(DISPLAYCONFIG_DEVICE_INFO_SET_DPI_SCALE),
            size: std::mem::size_of::<DisplayConfigSourceDpiScaleSet>() as u32,
            adapterId: path.sourceInfo.adapterId,
            id: path.sourceInfo.id,
        },
        scale_rel: rel,
    };
    let code = unsafe { DisplayConfigSetDeviceInfo(&set_req.header) };
    if code == 0 {
        Ok(())
    } else {
        Err(format!("DPI scale set failed ({code})"))
    }
}

/// Natively toggles Windows Advanced Color (HDR) on a supported monitor.
pub fn set_display_hdr(device_name: &str, enable: bool) -> Result<(), String> {
    let path = find_active_path(device_name).ok_or_else(|| "display path not found".to_string())?;
    let req = DISPLAYCONFIG_SET_ADVANCED_COLOR_STATE {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_SET_ADVANCED_COLOR_STATE,
            size: std::mem::size_of::<DISPLAYCONFIG_SET_ADVANCED_COLOR_STATE>() as u32,
            adapterId: path.targetInfo.adapterId,
            id: path.targetInfo.id,
        },
        Anonymous: windows::Win32::Devices::Display::DISPLAYCONFIG_SET_ADVANCED_COLOR_STATE_0 {
            value: if enable { 1 } else { 0 },
        },
    };
    // SAFETY: Official CCD API for toggling HDR state per target monitor.
    let code = unsafe { DisplayConfigSetDeviceInfo(&req.header) };
    if code == 0 {
        Ok(())
    } else {
        Err(format!("HDR toggle failed ({code})"))
    }
}

/// Natively applies smooth color-temperature Night Light and software brightness across displays
/// via Win32 `SetDeviceGammaRamp` (6500K neutral -> 2400K warm, brightness 40..100%).
pub fn apply_night_light(enabled: bool, warmth: u32, brightness: u32) -> Result<(), String> {
    let snap = query_displays();
    let warmth = warmth.min(100);
    let bright = f64::from(brightness.clamp(40, 100)) / 100.0;
    let (mr, mg, mb) = if !enabled {
        (1.0, 1.0, 1.0)
    } else {
        let kelvin = 6500.0 - f64::from(warmth) * 41.0; // 6500K -> 2400K
        let (r, g, b) = kelvin_to_rgb_scale(kelvin);
        (r * bright, g * bright, b * bright)
    };

    let mut ramp = [[0u16; 256]; 3];
    for (ch, mult) in ramp.iter_mut().zip([mr, mg, mb]) {
        for (i, slot) in ch.iter_mut().enumerate() {
            let base = (i as f64 / 255.0) * 65535.0;
            *slot = (base * mult).clamp(0.0, 65535.0).round() as u16;
        }
    }

    let mut applied = 0usize;
    let driver = windows::core::w!("DISPLAY");
    for d in &snap.displays {
        let dev_wide: Vec<u16> = d.device_name.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: Creates display DC for active monitor, sets 256-entry RGB gamma ramp, deletes DC.
        unsafe {
            let dc = CreateDCW(driver, PCWSTR(dev_wide.as_ptr()), PCWSTR::null(), None);
            if !dc.is_invalid() {
                if SetDeviceGammaRamp(dc.0, ramp.as_ptr().cast()) != 0 {
                    applied += 1;
                }
                let _ = DeleteDC(dc);
            }
        }
    }
    if applied > 0 || snap.displays.is_empty() {
        Ok(())
    } else {
        Err("gamma ramp rejected by display driver".into())
    }
}

fn kelvin_to_rgb_scale(kelvin: f64) -> (f64, f64, f64) {
    let temp = (kelvin.clamp(1900.0, 6500.0)) / 100.0;
    let r = 1.0;
    let g = ((99.470_802_586_1 * temp.ln() - 161.119_568_166_1) / 255.0).clamp(0.25, 1.0);
    let b = if temp <= 19.0 {
        0.0
    } else {
        ((138.517_731_223_1 * (temp - 10.0).ln() - 305.044_792_730_7) / 255.0).clamp(0.15, 1.0)
    };
    (r, g, b)
}

/// Captures a one-shot snapshot of the primary system tray and wallpaper strip for Studio preview.
pub fn capture_preview_assets() -> PreviewAssets {
    let (tray_data_url, tray_width, tray_height) = capture_primary_tray();
    let wallpaper_data_url = capture_primary_wallpaper_strip();
    PreviewAssets {
        tray_data_url,
        tray_width,
        tray_height,
        wallpaper_data_url,
    }
}

fn capture_primary_tray() -> (Option<String>, u32, u32) {
    let Some(tray) = win32_api::find_window_by_class("Shell_TrayWnd") else {
        return (None, 0, 0);
    };
    let Some(notify) = win32_api::find_child_by_class(tray, "TrayNotifyWnd") else {
        return (None, 0, 0);
    };
    let Some(rect) = win32_api::get_window_rect(notify) else {
        return (None, 0, 0);
    };
    let w = (rect.right - rect.left).clamp(0, 640);
    let h = (rect.bottom - rect.top).clamp(0, 96);
    if w < 24 || h < 16 {
        return (None, 0, 0);
    }

    // SAFETY: Allocates one temporary DIB for the tray rectangle, captures via PrintWindow or screen BitBlt.
    unsafe {
        let sdc = GetDC(None);
        if sdc.is_invalid() {
            return (None, 0, 0);
        }
        let mdc = CreateCompatibleDC(Some(sdc));
        let (dib, bits) = create_top_down_dib(mdc, w, h);
        if mdc.is_invalid() || dib.is_invalid() || bits.is_null() {
            if !dib.is_invalid() {
                let _ = DeleteObject(HGDIOBJ(dib.0));
            }
            if !mdc.is_invalid() {
                let _ = DeleteDC(mdc);
            }
            let _ = ReleaseDC(None, sdc);
            return (None, 0, 0);
        }
        let old = SelectObject(mdc, HGDIOBJ(dib.0));

        let mut ok = PrintWindow(notify, mdc, PRINT_WINDOW_FLAGS(PW_RENDERFULLCONTENT)).as_bool();
        let px_len = (w as usize) * (h as usize) * 4;
        let pixels = std::slice::from_raw_parts(bits as *const u8, px_len);
        let has_vis = ok
            && pixels
                .chunks_exact(4)
                .step_by(6)
                .any(|p| p[0] > 10 || p[1] > 10 || p[2] > 10);
        if !has_vis {
            ok = BitBlt(mdc, 0, 0, w, h, Some(sdc), rect.left, rect.top, SRCCOPY).is_ok();
        }

        let result = if ok {
            let rgba = tray_bgra_to_transparent_rgba(pixels, w as usize, h as usize);
            let png = encode_png32(&rgba, w as usize, h as usize);
            (Some(format!("data:image/png;base64,{}", base64_encode(&png))), w as u32, h as u32)
        } else {
            (None, 0, 0)
        };

        let _ = SelectObject(mdc, old);
        let _ = DeleteObject(HGDIOBJ(dib.0));
        let _ = DeleteDC(mdc);
        let _ = ReleaseDC(None, sdc);
        result
    }
}

fn find_live_wallpaper_for_rect(target: RECT) -> Option<(HWND, RECT)> {
    struct State {
        target: RECT,
        found: Option<(HWND, RECT)>,
    }
    unsafe extern "system" fn enum_child(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let st = unsafe { &mut *(lparam.0 as *mut State) };
        if !unsafe { IsWindowVisible(hwnd) }.as_bool() {
            return BOOL(1);
        }
        if let Some(r) = win32_api::get_window_rect(hwnd)
            && r.right > st.target.left
            && r.left < st.target.right
            && r.bottom > st.target.top
            && r.top < st.target.bottom
        {
            st.found = Some((hwnd, r));
            return BOOL(0);
        }
        BOOL(1)
    }
    unsafe extern "system" fn enum_top(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let cls = win32_api::get_class_name(hwnd);
        if cls == "WorkerW" || cls == "Progman" {
            let has_shell = unsafe {
                FindWindowExW(Some(hwnd), None, windows::core::w!("SHELLDLL_DefView"), PCWSTR::null())
            }
            .is_ok_and(|h| !h.is_invalid());
            if !has_shell {
                let _ = unsafe { EnumChildWindows(Some(hwnd), Some(enum_child), lparam) };
                let st = unsafe { &*(lparam.0 as *const State) };
                if st.found.is_some() {
                    return BOOL(0);
                }
            }
        }
        BOOL(1)
    }
    let mut state = State { target, found: None };
    let _ = unsafe { EnumWindows(Some(enum_top), LPARAM(&mut state as *mut State as isize)) };
    state.found
}

fn capture_primary_wallpaper_strip() -> Option<String> {
    let tray = win32_api::find_window_by_class("Shell_TrayWnd")?;
    let mon = win32_api::monitor_info_for_window(tray)?;
    let mon_w = (mon.bounds.right - mon.bounds.left).max(1);
    let mon_h = (mon.bounds.bottom - mon.bounds.top).max(40);
    // Match Studio preview stage aspect (~7.2:1) along the bottom edge so there is zero stretching.
    let strip_h = ((mon_w as f32 / 7.2).round() as i32).clamp(160, 360).min(mon_h);
    let strip_rect = RECT {
        left: mon.bounds.left,
        top: mon.bounds.bottom - strip_h,
        right: mon.bounds.right,
        bottom: mon.bounds.bottom,
    };
    let sw = (strip_rect.right - strip_rect.left).clamp(1, 3840) as usize;
    let sh = (strip_rect.bottom - strip_rect.top).clamp(1, 480) as usize;

    // 1. Live animated wallpaper (Wallpaper Engine / Lively): DWM PW_RENDERFULLCONTENT always
    //    captures from (0,0) ignoring SetViewportOrgEx, so capture full window transiently,
    //    slice ONLY the exact bottom strip, and free the full DIB immediately.
    if let Some((live_hwnd, live_rect)) = find_live_wallpaper_for_rect(strip_rect)
        && !win32_api::is_hung_window(live_hwnd)
        && let Some(strip_bgra) = capture_window_bottom_strip(live_hwnd, live_rect, strip_rect)
    {
        let (dw, dh, small) = downsample_bgra_box(&strip_bgra, sw, sh, 880);
        let bmp = encode_bmp24(&small, dw, dh);
        return Some(format!("data:image/bmp;base64,{}", base64_encode(&bmp)));
    }

    // 2. Fallback to static Windows desktop wallpaper via PaintDesktop (honors SetViewportOrgEx).
    // SAFETY: Transient strip-sized DIB freed before return.
    unsafe {
        let sdc = GetDC(None);
        if sdc.is_invalid() {
            return None;
        }
        let mdc = CreateCompatibleDC(Some(sdc));
        let (dib, bits) = create_top_down_dib(mdc, sw as i32, sh as i32);
        if mdc.is_invalid() || dib.is_invalid() || bits.is_null() {
            if !dib.is_invalid() {
                let _ = DeleteObject(HGDIOBJ(dib.0));
            }
            if !mdc.is_invalid() {
                let _ = DeleteDC(mdc);
            }
            let _ = ReleaseDC(None, sdc);
            return None;
        }
        let old = SelectObject(mdc, HGDIOBJ(dib.0));
        let _ = SetViewportOrgEx(mdc, -strip_rect.left, -strip_rect.top, None);
        let captured = PaintDesktop(mdc).as_bool();
        let _ = SetViewportOrgEx(mdc, 0, 0, None);

        let res = if captured {
            let pixels = std::slice::from_raw_parts(bits as *const u8, sw * sh * 4);
            let (dw, dh, small) = downsample_bgra_box(pixels, sw, sh, 880);
            let bmp = encode_bmp24(&small, dw, dh);
            Some(format!("data:image/bmp;base64,{}", base64_encode(&bmp)))
        } else {
            None
        };

        let _ = SelectObject(mdc, old);
        let _ = DeleteObject(HGDIOBJ(dib.0));
        let _ = DeleteDC(mdc);
        let _ = ReleaseDC(None, sdc);
        res
    }
}

fn capture_window_bottom_strip(hwnd: HWND, win_rect: RECT, strip_rect: RECT) -> Option<Vec<u8>> {
    let ww = win_rect.right - win_rect.left;
    let wh = win_rect.bottom - win_rect.top;
    if ww <= 0 || wh <= 0 {
        return None;
    }
    let ix1 = strip_rect.left.max(win_rect.left);
    let iy1 = strip_rect.top.max(win_rect.top);
    let ix2 = strip_rect.right.min(win_rect.right);
    let iy2 = strip_rect.bottom.min(win_rect.bottom);
    let cw = (ix2 - ix1) as usize;
    let ch = (iy2 - iy1) as usize;
    if cw == 0 || ch == 0 {
        return None;
    }

    let cap_h = (iy2 - win_rect.top).clamp(1, wh);
    // SAFETY: Transient full-window DIB freed immediately after copying the bottom strip.
    unsafe {
        let sdc = GetDC(None);
        if sdc.is_invalid() {
            return None;
        }
        let mdc = CreateCompatibleDC(Some(sdc));
        let _ = ReleaseDC(None, sdc);
        if mdc.is_invalid() {
            return None;
        }
        let (dib, bits) = create_top_down_dib(mdc, ww, cap_h);
        if dib.is_invalid() || bits.is_null() {
            if !dib.is_invalid() {
                let _ = DeleteObject(HGDIOBJ(dib.0));
            }
            let _ = DeleteDC(mdc);
            return None;
        }
        let old = SelectObject(mdc, HGDIOBJ(dib.0));
        let ok = PrintWindow(hwnd, mdc, PRINT_WINDOW_FLAGS(PW_RENDERFULLCONTENT)).as_bool();

        let out = if ok {
            let ww_u = ww as usize;
            let cap_h_u = cap_h as usize;
            let pixels = std::slice::from_raw_parts(bits as *const u8, ww_u * cap_h_u * 4);
            let sx0 = (ix1 - win_rect.left) as usize;
            let sy0 = (iy1 - win_rect.top) as usize;
            let dst_w = (strip_rect.right - strip_rect.left) as usize;
            let dst_h = (strip_rect.bottom - strip_rect.top) as usize;
            let dx0 = (ix1 - strip_rect.left) as usize;
            let dy0 = (iy1 - strip_rect.top) as usize;
            let mut buf = vec![0u8; dst_w * dst_h * 4];
            for row in 0..ch {
                let src_off = ((sy0 + row) * ww_u + sx0) * 4;
                let dst_off = ((dy0 + row) * dst_w + dx0) * 4;
                buf[dst_off..dst_off + cw * 4].copy_from_slice(&pixels[src_off..src_off + cw * 4]);
            }
            Some(buf)
        } else {
            None
        };

        let _ = SelectObject(mdc, old);
        let _ = DeleteObject(HGDIOBJ(dib.0));
        let _ = DeleteDC(mdc);
        out
    }
}

unsafe fn create_top_down_dib(dc: windows::Win32::Graphics::Gdi::HDC, w: i32, h: i32) -> (HBITMAP, *mut core::ffi::c_void) {
    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits = std::ptr::null_mut();
    let dib = unsafe { CreateDIBSection(Some(dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) }
        .unwrap_or_default();
    (dib, bits)
}

/// Converts a captured `TrayNotifyWnd` BGRA surface into straight RGBA with transparent backdrop,
/// eliminating the black rectangle that `PrintWindow` writes behind translucent tray glyphs.
pub(crate) fn tray_bgra_to_transparent_rgba(bgra: &[u8], w: usize, h: usize) -> Vec<u8> {
    let mut out = vec![0u8; w * h * 4];
    let corners = [
        0usize,
        w.saturating_sub(1),
        h.saturating_sub(1) * w,
        h.saturating_sub(1) * w + w.saturating_sub(1),
    ];
    let corners_alpha_zero = corners
        .iter()
        .all(|&idx| bgra.get(idx * 4 + 3).copied().unwrap_or(0) == 0);
    let any_nonzero_alpha = bgra.chunks_exact(4).any(|p| p[3] > 0);
    let use_native_alpha = corners_alpha_zero && any_nonzero_alpha;

    for (src, dst) in bgra.chunks_exact(4).zip(out.chunks_exact_mut(4)) {
        let (b, g, r, a) = (src[0], src[1], src[2], src[3]);
        if use_native_alpha {
            if a == 0 {
                dst.copy_from_slice(&[0, 0, 0, 0]);
            } else {
                let a16 = u16::from(a);
                dst[0] = ((u16::from(r) * 255) / a16).min(255) as u8;
                dst[1] = ((u16::from(g) * 255) / a16).min(255) as u8;
                dst[2] = ((u16::from(b) * 255) / a16).min(255) as u8;
                dst[3] = a;
            }
        } else {
            let max_c = r.max(g).max(b);
            if max_c <= 6 {
                dst.copy_from_slice(&[0, 0, 0, 0]);
            } else {
                let min_c = r.min(g).min(b);
                let sat = max_c - min_c;
                let alpha = if sat > 18 {
                    (u16::from(max_c) * 2).min(255) as u8
                } else {
                    max_c
                };
                let m16 = u16::from(max_c);
                dst[0] = ((u16::from(r) * 255) / m16).min(255) as u8;
                dst[1] = ((u16::from(g) * 255) / m16).min(255) as u8;
                dst[2] = ((u16::from(b) * 255) / m16).min(255) as u8;
                dst[3] = alpha;
            }
        }
    }
    out
}

/// Converts captured `TrayNotifyWnd` BGRA pixels into premultiplied BGRA for `UpdateLayeredWindow`
/// directly into `out` (reusing allocation). Sets a floor `min_alpha` (e.g. `1`) across the entire
/// rect so Win32 hit-testing catches clicks everywhere on the mirrored tray.
pub(crate) fn tray_bgra_to_premul_overlay_into(
    bgra: &[u8],
    w: usize,
    h: usize,
    min_alpha: u8,
    out: &mut Vec<u8>,
) {
    let len = w * h * 4;
    out.resize(len, 0);
    if bgra.len() < len || w == 0 || h == 0 {
        out.fill(0);
        return;
    }
    let corners = [0usize, w - 1, (h - 1) * w, (h - 1) * w + (w - 1)];
    let corners_alpha_zero = corners
        .iter()
        .all(|&idx| bgra.get(idx * 4 + 3).copied().unwrap_or(0) == 0);
    let any_nonzero_alpha = bgra[..len].chunks_exact(4).any(|p| p[3] > 0);
    let use_native_alpha = corners_alpha_zero && any_nonzero_alpha;

    if use_native_alpha {
        // PrintWindow on TrayNotifyWnd already returns premultiplied BGRA; clamp alpha floor in-place.
        for (src, dst) in bgra[..len].chunks_exact(4).zip(out.chunks_exact_mut(4)) {
            let a = src[3];
            if a == 0 {
                dst[0] = 0;
                dst[1] = 0;
                dst[2] = 0;
                dst[3] = min_alpha;
            } else {
                dst[0] = src[0];
                dst[1] = src[1];
                dst[2] = src[2];
                dst[3] = a.max(min_alpha);
            }
        }
        return;
    }

    for (src, dst) in bgra[..len].chunks_exact(4).zip(out.chunks_exact_mut(4)) {
        let (b, g, r) = (src[0], src[1], src[2]);
        let max_c = r.max(g).max(b);
        if max_c <= 6 {
            dst[0] = 0;
            dst[1] = 0;
            dst[2] = 0;
            dst[3] = min_alpha;
        } else {
            let min_c = r.min(g).min(b);
            let sat = max_c - min_c;
            let alpha = if sat > 18 {
                (u16::from(max_c) * 2).min(255) as u8
            } else {
                max_c
            };
            let m16 = u16::from(max_c);
            let a16 = u16::from(alpha);
            dst[0] = ((u16::from(b) * a16) / m16).min(255) as u8;
            dst[1] = ((u16::from(g) * a16) / m16).min(255) as u8;
            dst[2] = ((u16::from(r) * a16) / m16).min(255) as u8;
            dst[3] = alpha.max(min_alpha);
        }
    }
}

/// Area-average box downsample so wallpaper previews stay crisp without aliasing.
fn downsample_bgra_box(src: &[u8], w: usize, h: usize, max_w: usize) -> (usize, usize, Vec<u8>) {
    if w <= max_w || w == 0 || h == 0 {
        return (w, h, src.to_vec());
    }
    let nw = max_w;
    let nh = ((h * nw) / w).max(1);
    let mut out = vec![0u8; nw * nh * 4];
    for y in 0..nh {
        let sy0 = (y * h) / nh;
        let sy1 = (((y + 1) * h) / nh).max(sy0 + 1).min(h);
        for x in 0..nw {
            let sx0 = (x * w) / nw;
            let sx1 = (((x + 1) * w) / nw).max(sx0 + 1).min(w);
            let mut sb = 0u32;
            let mut sg = 0u32;
            let mut sr = 0u32;
            let mut cnt = 0u32;
            for sy in sy0..sy1 {
                let row_off = sy * w;
                for sx in sx0..sx1 {
                    let i = (row_off + sx) * 4;
                    sb += u32::from(src[i]);
                    sg += u32::from(src[i + 1]);
                    sr += u32::from(src[i + 2]);
                    cnt += 1;
                }
            }
            let di = (y * nw + x) * 4;
            out[di] = (sb / cnt) as u8;
            out[di + 1] = (sg / cnt) as u8;
            out[di + 2] = (sr / cnt) as u8;
            out[di + 3] = 255;
        }
    }
    (nw, nh, out)
}

/// Minimal dependency-free 32-bit RGBA PNG encoder (zlib stored blocks) for small tray captures.
fn encode_png32(rgba: &[u8], w: usize, h: usize) -> Vec<u8> {
    let row_len = w * 4;
    let mut raw = Vec::with_capacity((row_len + 1) * h);
    for y in 0..h {
        raw.push(0); // PNG filter type 0 (None)
        let off = y * row_len;
        raw.extend_from_slice(&rgba[off..off + row_len]);
    }

    // Wrap raw scanlines in valid RFC 1950 zlib stream using uncompressed DEFLATE stored blocks.
    let mut zlib = Vec::with_capacity(raw.len() + (raw.len() / 65535 + 1) * 5 + 6);
    zlib.push(0x78);
    zlib.push(0x01);
    let mut pos = 0;
    while pos < raw.len() {
        let chunk_len = (raw.len() - pos).min(65535);
        let is_final = pos + chunk_len >= raw.len();
        zlib.push(if is_final { 1 } else { 0 });
        let len_u16 = chunk_len as u16;
        zlib.extend_from_slice(&len_u16.to_le_bytes());
        zlib.extend_from_slice(&(!len_u16).to_le_bytes());
        zlib.extend_from_slice(&raw[pos..pos + chunk_len]);
        pos += chunk_len;
    }
    zlib.extend_from_slice(&adler32(&raw).to_be_bytes());

    let mut out = Vec::with_capacity(zlib.len() + 64);
    out.extend_from_slice(&[137, 80, 78, 71, 13, 10, 26, 10]);

    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&(w as u32).to_be_bytes());
    ihdr[4..8].copy_from_slice(&(h as u32).to_be_bytes());
    ihdr[8] = 8; // bit depth
    ihdr[9] = 6; // color type RGBA
    write_png_chunk(&mut out, b"IHDR", &ihdr);
    write_png_chunk(&mut out, b"IDAT", &zlib);
    write_png_chunk(&mut out, b"IEND", &[]);
    out
}

fn write_png_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let mut crc = 0xFFFF_FFFFu32;
    crc = crc32_update(crc, kind);
    crc = crc32_update(crc, data);
    out.extend_from_slice(&(!crc).to_be_bytes());
}

fn crc32_update(mut crc: u32, data: &[u8]) -> u32 {
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = if (crc & 1) != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    crc
}

fn adler32(data: &[u8]) -> u32 {
    let mut s1 = 1u32;
    let mut s2 = 0u32;
    for &b in data {
        s1 = (s1 + u32::from(b)) % 65521;
        s2 = (s2 + s1) % 65521;
    }
    (s2 << 16) | s1
}

fn encode_bmp24(bgra: &[u8], w: usize, h: usize) -> Vec<u8> {
    let row_bytes = w * 3;
    let stride = (row_bytes + 3) & !3;
    let img_size = stride * h;
    let file_size = 54 + img_size;
    let mut out = Vec::with_capacity(file_size);
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&(file_size as u32).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&54u32.to_le_bytes());
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(w as i32).to_le_bytes());
    out.extend_from_slice(&(-(h as i32)).to_le_bytes()); // top-down
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&24u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&(img_size as u32).to_le_bytes());
    out.extend_from_slice(&[0u8; 16]);

    let pad = stride - row_bytes;
    for y in 0..h {
        let row_start = y * w * 4;
        for x in 0..w {
            let i = row_start + x * 4;
            out.push(bgra[i]);
            out.push(bgra[i + 1]);
            out.push(bgra[i + 2]);
        }
        out.resize(out.len() + pad, 0);
    }
    out
}

fn base64_encode(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 { TABLE[((n >> 6) & 63) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { TABLE[(n & 63) as usize] as char } else { '=' });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_bmp24_and_transparent_png32_encode_valid_headers() {
        assert_eq!(base64_encode(b"hello"), "aGVsbG8=");
        let bgra = vec![255, 128, 64, 255, 10, 20, 30, 255];
        let bmp = encode_bmp24(&bgra, 2, 1);
        assert_eq!(&bmp[0..2], b"BM");
        assert_eq!(bmp.len(), 54 + 8); // 2*3=6 padded to 8

        // Black tray backdrop pixel becomes transparent, bright white clock pixel stays opaque white.
        let tray_bgra = vec![0, 0, 0, 255, 220, 220, 220, 255];
        let rgba = tray_bgra_to_transparent_rgba(&tray_bgra, 2, 1);
        assert_eq!(&rgba[0..4], &[0, 0, 0, 0]);
        assert_eq!(&rgba[4..8], &[255, 255, 255, 220]);
        let png = encode_png32(&rgba, 2, 1);
        assert_eq!(&png[0..8], &[137, 80, 78, 71, 13, 10, 26, 10]);
        assert_eq!(&png[12..16], b"IHDR");
    }
}
