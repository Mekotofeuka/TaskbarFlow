use crate::config::{Config, TaskbarStyleMode, UiTheme};
use crate::flyout_canvas::{FlyoutRenderer, FontKind, RgbaF, TextAlign, ThemePalette};
use crate::liquid_glass::{self, FlyoutBackdropCache};
use crate::win32_api;
use serde::Serialize;
use std::collections::{HashMap, VecDeque};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{
    CloseHandle, FILETIME, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromRect,
};
use windows::Win32::NetworkManagement::IpHelper::{
    FreeMibTable, GetIfTable2, IF_TYPE_SOFTWARE_LOOPBACK, IF_TYPE_TUNNEL, MIB_IF_TABLE2,
};
use windows::Win32::NetworkManagement::Ndis::IF_OPER_STATUS;
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows::Win32::System::Registry::{
    HKEY_LOCAL_MACHINE, KEY_READ, RRF_RT_REG_SZ, RegCloseKey, RegGetValueW, RegOpenKeyExW,
};
use windows::Win32::System::SystemInformation::{
    GetSystemInfo, GlobalMemoryStatusEx, MEMORYSTATUSEX, SYSTEM_INFO,
};
use windows::Win32::System::Threading::{
    GetProcessTimes, GetSystemTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::Input::KeyboardAndMouse::{TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    CS_DBLCLKS, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetCursorPos,
    GetMessageW, GetWindowLongPtrW, KillTimer, MSG, PostMessageW, PostQuitMessage, RegisterClassW,
    SW_HIDE, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOZORDER, SetTimer, SetWindowLongPtrW,
    SetWindowPos, ShowWindow, TranslateMessage, WM_APP, WM_LBUTTONDBLCLK, WM_LBUTTONUP,
    WM_MOUSEMOVE, WM_TIMER, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_POPUP,
};
use windows::core::{PCWSTR, w};

const STRIP_CLASS: PCWSTR = w!("TaskbarFlowMiniMonitorStrip");
const CARD_CLASS: PCWSTR = w!("TaskbarFlowMiniMonitorCard");
const CMD_CLASS: PCWSTR = w!("TaskbarFlowMiniMonitorCmd");

const WM_SYNC_STATE: u32 = WM_APP + 10;
const WM_OPEN_CARD_CMD: u32 = WM_APP + 11;
const WM_CLOSE_CARD_CMD: u32 = WM_APP + 12;
const WM_STRIP_HOVER: u32 = WM_APP + 13;
const WM_STRIP_LEAVE: u32 = WM_APP + 14;
const WM_STRIP_CLICK: u32 = WM_APP + 15;
const WM_STRIP_DBLCLICK: u32 = WM_APP + 16;
const WM_CARD_HOVER: u32 = WM_APP + 17;
const WM_CARD_LEAVE: u32 = WM_APP + 18;
const WM_CARD_CLICK: u32 = WM_APP + 19;

const TIMER_SAMPLE: usize = 1;
const TIMER_HOVER_OPEN: usize = 2;
const TIMER_HOVER_CLOSE: usize = 3;

const SAMPLE_INTERVAL_MS: u32 = 1000;
const HOVER_OPEN_DELAY_MS: u32 = 260;
const HOVER_CLOSE_DELAY_MS: u32 = 340;
const HISTORY_LEN: usize = 60;
const IF_OPER_STATUS_UP: i32 = 1;

const KB_BYTES: u64 = 1024;
const MB_BYTES: u64 = 1024 * 1024;
const HYST_UP_TO_MB: u64 = 1000 * KB_BYTES;
const HYST_DOWN_TO_KB: u64 = 900 * KB_BYTES;
const MAX_SANE_BPS: u64 = 10 * 1024 * 1024 * 1024; // 10 GB/s sanity cap

#[derive(Debug, Clone, PartialEq)]
pub struct MiniMonitorTarget {
    pub tray_id: u64,
    pub is_primary: bool,
    pub dst_rect: RECT,
    pub occluded: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct CliMetricsSnapshot {
    pub down_bps: u64,
    pub up_bps: u64,
    pub adapter_name: String,
    pub cpu_pct: f32,
    pub logical_cores: u32,
    pub cpu_name: String,
    pub ram_pct: u8,
    pub ram_used_gb: f32,
    pub ram_total_gb: f32,
    pub ram_avail_gb: f32,
}

#[derive(Debug, Clone)]
struct TopProcessEntry {
    name: String,
    cpu_pct: f32,
    ram_mb: u64,
}

struct SharedState {
    cfg: Mutex<Config>,
    targets: Mutex<Vec<MiniMonitorTarget>>,
    session_locked: AtomicBool,
    cmd_hwnd: AtomicIsize,
}

static CARD_OPEN: AtomicBool = AtomicBool::new(false);

pub fn is_card_open() -> bool {
    CARD_OPEN.load(Ordering::Acquire)
}

pub struct MiniMonitorHandle {
    shared: Arc<SharedState>,
    last_targets: Vec<MiniMonitorTarget>,
    join: Option<JoinHandle<()>>,
}

impl MiniMonitorHandle {
    pub fn spawn(cfg: Config) -> Self {
        let shared = Arc::new(SharedState {
            cfg: Mutex::new(cfg),
            targets: Mutex::new(Vec::new()),
            session_locked: AtomicBool::new(false),
            cmd_hwnd: AtomicIsize::new(0),
        });
        let worker_shared = Arc::clone(&shared);
        let join = thread::Builder::new()
            .name("tf-mini-monitor".to_string())
            .spawn(move || run_worker(worker_shared))
            .ok();
        Self {
            shared,
            last_targets: Vec::new(),
            join,
        }
    }

    pub fn update_config(&self, cfg: Config) {
        if let Ok(mut guard) = self.shared.cfg.lock() {
            *guard = cfg;
        }
        self.post_cmd(WM_SYNC_STATE, 0, 0);
    }

    pub fn sync_targets(&mut self, targets: Vec<MiniMonitorTarget>) {
        if targets == self.last_targets {
            return;
        }
        self.last_targets = targets.clone();
        if let Ok(mut guard) = self.shared.targets.lock() {
            *guard = targets;
        }
        self.post_cmd(WM_SYNC_STATE, 0, 0);
    }

    pub fn set_session_locked(&self, locked: bool) {
        let prev = self.shared.session_locked.swap(locked, Ordering::Relaxed);
        if prev != locked {
            self.post_cmd(WM_SYNC_STATE, 0, 0);
        }
    }

    pub fn open_card(&self) -> bool {
        self.post_cmd(WM_OPEN_CARD_CMD, 0, 0)
    }

    pub fn close_card(&self) -> bool {
        self.post_cmd(WM_CLOSE_CARD_CMD, 0, 0)
    }

    pub fn shutdown(mut self) {
        self.stop_inner();
    }

    fn post_cmd(&self, msg: u32, wparam: usize, lparam: isize) -> bool {
        let raw = self.shared.cmd_hwnd.load(Ordering::Acquire);
        if raw == 0 {
            return false;
        }
        // SAFETY: `raw` is our dedicated message-only command HWND alive until `WM_QUIT`.
        unsafe { PostMessageW(Some(HWND(raw as *mut c_void)), msg, WPARAM(wparam), LPARAM(lparam)).is_ok() }
    }

    fn stop_inner(&mut self) {
        CARD_OPEN.store(false, Ordering::Release);
        let raw = self.shared.cmd_hwnd.swap(0, Ordering::AcqRel);
        if raw != 0 {
            // SAFETY: Ask worker message loop to exit cleanly and destroy all windows.
            unsafe {
                let _ = PostMessageW(Some(HWND(raw as *mut c_void)), windows::Win32::UI::WindowsAndMessaging::WM_CLOSE, WPARAM(0), LPARAM(0));
            }
        }
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

impl Drop for MiniMonitorHandle {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

/// Fixed pixel width for the taskbar strip (scales cleanly with taskbar height/DPI)
/// so numbers never jitter or shift adjacent taskbar elements.
pub fn compute_strip_width(cfg: &Config, taskbar_height: i32) -> i32 {
    let base = compute_strip_base_width(
        cfg.mini_monitor_show_net,
        cfg.mini_monitor_show_cpu,
        cfg.mini_monitor_show_ram,
    );
    if base <= 0 {
        return 0;
    }
    let scale = (taskbar_height.max(30) as f32 / 40.0).clamp(0.95, 1.85);
    (base as f32 * scale).round() as i32
}

pub fn compute_strip_base_width(show_net: bool, show_cpu: bool, show_ram: bool) -> i32 {
    let net_w = if show_net { 76 } else { 0 };
    let sys_w = match (show_cpu, show_ram) {
        (true, true) => 58,
        (true, false) | (false, true) => 54,
        (false, false) => 0,
    };
    if net_w == 0 && sys_w == 0 {
        return 0;
    }
    let gap = if net_w > 0 && sys_w > 0 { 10 } else { 0 };
    net_w + gap + sys_w + 20
}

/// Hysteresis for KB/s <-> MB/s transition so rates near 1 MB/s never flicker units.
pub fn next_rate_unit_mb(bps: u64, was_mb: bool) -> bool {
    if was_mb {
        bps >= HYST_DOWN_TO_KB
    } else {
        bps >= HYST_UP_TO_MB
    }
}

/// Formats bytes/sec with KB/s as minimum unit (no B/s <-> KB/s flicker at idle).
pub fn format_rate(bps: u64, prefer_mb: bool, ru: bool) -> String {
    let (kb_u, mb_u) = if ru { ("КБ/с", "МБ/с") } else { ("KB/s", "MB/s") };
    if bps < 512 {
        return format!("0 {kb_u}");
    }
    if prefer_mb || bps >= MB_BYTES {
        let mb = bps as f64 / MB_BYTES as f64;
        if mb >= 100.0 {
            format!("{mb:.0} {mb_u}")
        } else {
            format!("{mb:.1} {mb_u}")
        }
    } else {
        let kb = (bps as f64 / KB_BYTES as f64).round() as u64;
        format!("{kb} {kb_u}")
    }
}

/// Formats cumulative session traffic volume.
pub fn format_volume(bytes: u64, ru: bool) -> String {
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const KB: f64 = 1024.0;
    let (kb_u, mb_u, gb_u) = if ru {
        ("КБ", "МБ", "ГБ")
    } else {
        ("KB", "MB", "GB")
    };
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} {gb_u}", b / GB)
    } else if b >= MB {
        format!("{:.1} {mb_u}", b / MB)
    } else {
        format!("{:.0} {kb_u}", b / KB)
    }
}

/// Filters loopback, tunnel, virtual, and VPN (Wintun/WireGuard/TAP/OpenVPN/Hyper-V/WSL)
/// interfaces so VPN traffic is never double-counted alongside the physical NIC.
pub fn is_virtual_or_vpn_adapter(
    if_type: u32,
    connector_present: bool,
    desc: &str,
    alias: &str,
) -> bool {
    if if_type == IF_TYPE_SOFTWARE_LOOPBACK || if_type == IF_TYPE_TUNNEL {
        return true;
    }
    let hay = format!("{} {}", desc.to_ascii_lowercase(), alias.to_ascii_lowercase());
    const EXCLUDE_TOKENS: &[&str] = &[
        "wintun",
        "wireguard",
        "tap-windows",
        "tap-",
        "tun0",
        "sing-box",
        "singbox",
        "clash",
        "mihomo",
        "xray",
        "v2ray",
        "openvpn",
        "zerotier",
        "tailscale",
        "radmin",
        "hamachi",
        "nordlynx",
        "protonvpn",
        "amnezia",
        "nekoray",
        "hiddify",
        "vpn",
        "vethernet",
        "hyper-v",
        "vmware",
        "virtualbox",
        "vboxnet",
        "wsl",
        "npcap",
        "loopback",
        "pseudo",
        "teredo",
        "isatap",
        "6to4",
        "wan miniport",
        "qos packet",
        "wfp ",
        "filter",
        "bluetooth",
        "microsoft wi-fi direct",
        "kernel debug",
    ];
    if EXCLUDE_TOKENS.iter().any(|t| hay.contains(t)) {
        return true;
    }
    !connector_present
}

pub fn probe_once_for_cli() -> CliMetricsSnapshot {
    let mut cpu = CpuSampler::new();
    let mut net = NetSampler::new();
    thread::sleep(Duration::from_millis(250));
    let cpu_pct = cpu.sample();
    let (down_bps, up_bps, adapter_name) = net.sample();
    let (ram_pct, ram_used_gb, ram_total_gb, ram_avail_gb) = sample_ram();
    CliMetricsSnapshot {
        down_bps,
        up_bps,
        adapter_name,
        cpu_pct,
        logical_cores: cpu.logical_cores,
        cpu_name: cpu.cpu_name,
        ram_pct,
        ram_used_gb,
        ram_total_gb,
        ram_avail_gb,
    }
}

// ============================================================================
// Native lightweight system samplers (0 PDH, 0 kernel drivers, 0 leaks)
// ============================================================================

struct CpuSampler {
    prev_idle: u64,
    prev_kernel: u64,
    prev_user: u64,
    logical_cores: u32,
    cpu_name: String,
}

impl CpuSampler {
    fn new() -> Self {
        let mut sys = SYSTEM_INFO::default();
        // SAFETY: Pure Win32 query writing into stack `SYSTEM_INFO`.
        unsafe {
            GetSystemInfo(&mut sys);
        }
        let logical_cores = sys.dwNumberOfProcessors.max(1);
        let cpu_name = read_cpu_brand_name().unwrap_or_else(|| format!("{logical_cores} CPU"));
        let (idle, kernel, user) = read_system_times();
        Self {
            prev_idle: idle,
            prev_kernel: kernel,
            prev_user: user,
            logical_cores,
            cpu_name,
        }
    }

    fn sample(&mut self) -> f32 {
        let (idle, kernel, user) = read_system_times();
        let d_idle = idle.saturating_sub(self.prev_idle);
        let d_kernel = kernel.saturating_sub(self.prev_kernel);
        let d_user = user.saturating_sub(self.prev_user);
        self.prev_idle = idle;
        self.prev_kernel = kernel;
        self.prev_user = user;
        // Win32 `kernel` time already includes `idle` time.
        let total = d_kernel.saturating_add(d_user);
        if total == 0 {
            return 0.0;
        }
        let busy = total.saturating_sub(d_idle);
        ((busy as f64 / total as f64) * 100.0).clamp(0.0, 100.0) as f32
    }
}

fn filetime_to_u64(ft: FILETIME) -> u64 {
    ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64)
}

fn read_system_times() -> (u64, u64, u64) {
    let mut idle = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // SAFETY: Standard Win32 query into stack `FILETIME` structs.
    let ok = unsafe { GetSystemTimes(Some(&mut idle), Some(&mut kernel), Some(&mut user)).is_ok() };
    if ok {
        (filetime_to_u64(idle), filetime_to_u64(kernel), filetime_to_u64(user))
    } else {
        (0, 0, 0)
    }
}

fn read_cpu_brand_name() -> Option<String> {
    // SAFETY: Read-only HKLM registry lookup for CPU brand string.
    unsafe {
        let mut hkey = Default::default();
        if RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            w!("HARDWARE\\DESCRIPTION\\System\\CentralProcessor\\0"),
            Some(0),
            KEY_READ,
            &mut hkey,
        )
        .is_err()
        {
            return None;
        }
        let mut buf = [0u16; 128];
        let mut cb = (buf.len() * 2) as u32;
        let res = RegGetValueW(
            hkey,
            PCWSTR::null(),
            w!("ProcessorNameString"),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr() as *mut c_void),
            Some(&mut cb),
        );
        let _ = RegCloseKey(hkey);
        if res.is_err() || cb < 2 {
            return None;
        }
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        let raw = String::from_utf16_lossy(&buf[..end]);
        let clean = raw
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .replace("(R)", "")
            .replace("(TM)", "")
            .replace("CPU ", "");
        (!clean.is_empty()).then_some(clean)
    }
}

fn sample_ram() -> (u8, f32, f32, f32) {
    let mut ms = MEMORYSTATUSEX {
        dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // SAFETY: Standard Win32 query with initialized `dwLength`.
    let ok = unsafe { GlobalMemoryStatusEx(&mut ms).is_ok() };
    if !ok || ms.ullTotalPhys == 0 {
        return (0, 0.0, 0.0, 0.0);
    }
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let total = ms.ullTotalPhys as f64 / GB;
    let avail = ms.ullAvailPhys as f64 / GB;
    let used = (total - avail).max(0.0);
    (ms.dwMemoryLoad.min(100) as u8, used as f32, total as f32, avail as f32)
}

struct MibTableGuard(*mut MIB_IF_TABLE2);
impl Drop for MibTableGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: Pointer returned by `GetIfTable2`.
            unsafe {
                FreeMibTable(self.0 as *const c_void);
            }
        }
    }
}

struct NicSnapshot {
    luid: u64,
    alias: String,
    in_octets: u64,
    out_octets: u64,
    is_physical: bool,
}

fn query_active_nics() -> Vec<NicSnapshot> {
    let mut ptr: *mut MIB_IF_TABLE2 = std::ptr::null_mut();
    // SAFETY: `GetIfTable2` allocates table freed via `MibTableGuard`.
    let err = unsafe { GetIfTable2(&mut ptr) };
    if err.is_err() || ptr.is_null() {
        return Vec::new();
    }
    let _guard = MibTableGuard(ptr);
    let mut out = Vec::new();
    // SAFETY: `NumEntries` bounds the flexible array `Table` in `MIB_IF_TABLE2`.
    unsafe {
        let count = (*ptr).NumEntries as usize;
        let rows = std::slice::from_raw_parts((*ptr).Table.as_ptr(), count);
        for row in rows {
            if row.OperStatus != IF_OPER_STATUS(IF_OPER_STATUS_UP) {
                continue;
            }
            if row.Type == IF_TYPE_SOFTWARE_LOOPBACK || row.Type == IF_TYPE_TUNNEL {
                continue;
            }
            let desc = wide_z_to_string(&row.Description);
            let alias = wide_z_to_string(&row.Alias);
            // Bit 1 of `InterfaceAndOperStatusFlags._bitfield` is `ConnectorPresent`.
            let connector_present = (row.InterfaceAndOperStatusFlags._bitfield & 0x02) != 0;
            let virtual_or_vpn = is_virtual_or_vpn_adapter(row.Type, connector_present, &desc, &alias);
            if virtual_or_vpn && (desc.to_ascii_lowercase().contains("wintun")
                || desc.to_ascii_lowercase().contains("wireguard")
                || desc.to_ascii_lowercase().contains("tap")
                || desc.to_ascii_lowercase().contains("vpn"))
            {
                continue;
            }
            out.push(NicSnapshot {
                luid: row.InterfaceLuid.Value,
                alias: if !alias.is_empty() { alias } else { desc },
                in_octets: row.InOctets,
                out_octets: row.OutOctets,
                is_physical: !virtual_or_vpn,
            });
        }
    }
    out
}

fn wide_z_to_string(slice: &[u16]) -> String {
    let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
    String::from_utf16_lossy(&slice[..end]).trim().to_string()
}

struct NetSampler {
    prev: HashMap<u64, (u64, u64)>,
    last_time: Instant,
    session_down: u64,
    session_up: u64,
    adapter_name: String,
}

impl NetSampler {
    fn new() -> Self {
        let mut s = Self {
            prev: HashMap::new(),
            last_time: Instant::now(),
            session_down: 0,
            session_up: 0,
            adapter_name: String::new(),
        };
        let _ = s.sample();
        s
    }

    fn reset_baseline(&mut self) {
        self.prev.clear();
        self.last_time = Instant::now();
    }

    fn sample(&mut self) -> (u64, u64, String) {
        let now = Instant::now();
        let elapsed = now.duration_since(self.last_time).as_secs_f64();
        self.last_time = now;

        let all = query_active_nics();
        let has_phys = all.iter().any(|n| n.is_physical);
        let selected: Vec<&NicSnapshot> = all
            .iter()
            .filter(|n| if has_phys { n.is_physical } else { true })
            .collect();

        let valid_window = (0.05..=5.0).contains(&elapsed);
        let mut delta_down = 0u64;
        let mut delta_up = 0u64;
        let mut best_name = String::new();
        let mut best_score = 0u64;
        let mut next_prev = HashMap::with_capacity(selected.len());

        for nic in &selected {
            next_prev.insert(nic.luid, (nic.in_octets, nic.out_octets));
            let total_cum = nic.in_octets.saturating_add(nic.out_octets);
            if valid_window
                && let Some(&(p_in, p_out)) = self.prev.get(&nic.luid)
                && nic.in_octets >= p_in
                && nic.out_octets >= p_out
            {
                let d_in = nic.in_octets - p_in;
                let d_out = nic.out_octets - p_out;
                delta_down = delta_down.saturating_add(d_in);
                delta_up = delta_up.saturating_add(d_out);
                let tick_sum = d_in.saturating_add(d_out);
                let score = tick_sum.saturating_mul(1024).max(total_cum);
                if score >= best_score {
                    best_score = score;
                    best_name.clone_from(&nic.alias);
                }
            } else if total_cum >= best_score {
                best_score = total_cum;
                best_name.clone_from(&nic.alias);
            }
        }
        self.prev = next_prev;

        if !best_name.is_empty() {
            self.adapter_name = best_name;
        }
        if !valid_window {
            return (0, 0, self.adapter_name.clone());
        }
        let down_bps = (delta_down as f64 / elapsed).round() as u64;
        let up_bps = (delta_up as f64 / elapsed).round() as u64;
        if down_bps > MAX_SANE_BPS || up_bps > MAX_SANE_BPS {
            return (0, 0, self.adapter_name.clone());
        }
        self.session_down = self.session_down.saturating_add(delta_down);
        self.session_up = self.session_up.saturating_add(delta_up);
        (down_bps, up_bps, self.adapter_name.clone())
    }
}

/// On-demand process sampler: runs ONLY while the detail card is visible; zero cost when closed.
struct TopProcessesSampler {
    prev_times: HashMap<u32, u64>,
    last_sample: Option<Instant>,
    cached: Vec<TopProcessEntry>,
}

impl TopProcessesSampler {
    fn new() -> Self {
        Self {
            prev_times: HashMap::new(),
            last_sample: None,
            cached: Vec::new(),
        }
    }

    fn clear(&mut self) {
        self.prev_times.clear();
        self.last_sample = None;
        self.cached.clear();
    }

    fn maybe_refresh(&mut self, logical_cores: u32) -> &[TopProcessEntry] {
        let now = Instant::now();
        if let Some(prev) = self.last_sample
            && now.duration_since(prev) < Duration::from_millis(1600)
        {
            return &self.cached;
        }
        let elapsed_100ns = self
            .last_sample
            .map(|p| now.duration_since(p).as_secs_f64() * 10_000_000.0 * logical_cores.max(1) as f64)
            .unwrap_or(0.0);
        self.last_sample = Some(now);

        let mut next_times: HashMap<u32, u64> = HashMap::new();
        let mut grouped: HashMap<String, (f32, u64)> = HashMap::new();

        // SAFETY: Standard Win32 Toolhelp snapshot closed before returning.
        unsafe {
            let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
                return &self.cached;
            };
            if snap.is_invalid() {
                return &self.cached;
            }
            let mut pe = PROCESSENTRY32W {
                dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
                ..Default::default()
            };
            if Process32FirstW(snap, &mut pe).is_ok() {
                loop {
                    let pid = pe.th32ProcessID;
                    if pid > 4
                        && let Ok(hproc) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)
                    {
                        let mut c = FILETIME::default();
                        let mut e = FILETIME::default();
                        let mut k = FILETIME::default();
                        let mut u = FILETIME::default();
                        let mut cpu_pct = 0.0f32;
                        if GetProcessTimes(hproc, &mut c, &mut e, &mut k, &mut u).is_ok() {
                            let cur = filetime_to_u64(k).saturating_add(filetime_to_u64(u));
                            next_times.insert(pid, cur);
                            if elapsed_100ns > 1.0
                                && let Some(&prev_t) = self.prev_times.get(&pid)
                                && cur >= prev_t
                            {
                                cpu_pct = (((cur - prev_t) as f64 / elapsed_100ns) * 100.0)
                                    .clamp(0.0, 100.0) as f32;
                            }
                        }
                        let mut pmc = PROCESS_MEMORY_COUNTERS {
                            cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
                            ..Default::default()
                        };
                        let ram_mb = if K32GetProcessMemoryInfo(hproc, &mut pmc, pmc.cb).as_bool() {
                            (pmc.WorkingSetSize as u64) / (1024 * 1024)
                        } else {
                            0
                        };
                        let _ = CloseHandle(hproc);

                        if ram_mb > 0 || cpu_pct >= 0.5 {
                            let raw_name = wide_z_to_string(&pe.szExeFile);
                            let friendly = clean_process_name(&raw_name);
                            let entry = grouped.entry(friendly).or_insert((0.0, 0));
                            entry.0 = (entry.0 + cpu_pct).min(100.0);
                            entry.1 = entry.1.saturating_add(ram_mb);
                        }
                    }
                    if Process32NextW(snap, &mut pe).is_err() {
                        break;
                    }
                }
            }
            let _ = CloseHandle(snap);
        }

        self.prev_times = next_times;
        let mut list: Vec<TopProcessEntry> = grouped
            .into_iter()
            .map(|(name, (cpu_pct, ram_mb))| TopProcessEntry {
                name,
                cpu_pct,
                ram_mb,
            })
            .collect();
        // Prioritize active CPU consumers, break ties by RAM usage.
        list.sort_by(|a, b| {
            let sa = a.cpu_pct * 25.0 + (a.ram_mb as f32 / 128.0);
            let sb = b.cpu_pct * 25.0 + (b.ram_mb as f32 / 128.0);
            sb.total_cmp(&sa)
        });
        list.truncate(3);
        self.cached = list;
        &self.cached
    }
}

fn clean_process_name(exe: &str) -> String {
    let base = exe
        .strip_suffix(".exe")
        .or_else(|| exe.strip_suffix(".EXE"))
        .unwrap_or(exe);
    let mut chars = base.chars();
    match chars.next() {
        Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
        None => exe.to_string(),
    }
}

// ============================================================================
// Worker state, strip windows & Liquid Glass detail card
// ============================================================================

struct MetricsState {
    cpu: CpuSampler,
    net: NetSampler,
    top_procs: TopProcessesSampler,
    down_bps: u64,
    up_bps: u64,
    down_is_mb: bool,
    up_is_mb: bool,
    adapter_name: String,
    cpu_pct: f32,
    ram_pct: u8,
    ram_used_gb: f32,
    ram_total_gb: f32,
    ram_avail_gb: f32,
    down_hist: VecDeque<u64>,
    up_hist: VecDeque<u64>,
    cpu_hist: VecDeque<f32>,
}

impl MetricsState {
    fn new() -> Self {
        let cpu = CpuSampler::new();
        let net = NetSampler::new();
        let (ram_pct, ram_used_gb, ram_total_gb, ram_avail_gb) = sample_ram();
        let adapter_name = net.adapter_name.clone();
        Self {
            cpu,
            net,
            top_procs: TopProcessesSampler::new(),
            down_bps: 0,
            up_bps: 0,
            down_is_mb: false,
            up_is_mb: false,
            adapter_name,
            cpu_pct: 0.0,
            ram_pct,
            ram_used_gb,
            ram_total_gb,
            ram_avail_gb,
            down_hist: VecDeque::with_capacity(HISTORY_LEN),
            up_hist: VecDeque::with_capacity(HISTORY_LEN),
            cpu_hist: VecDeque::with_capacity(HISTORY_LEN),
        }
    }

    fn tick(&mut self, cfg: &Config, card_open: bool) {
        if cfg.mini_monitor_show_net || card_open {
            let (d, u, name) = self.net.sample();
            self.down_bps = d;
            self.up_bps = u;
            self.down_is_mb = next_rate_unit_mb(d, self.down_is_mb);
            self.up_is_mb = next_rate_unit_mb(u, self.up_is_mb);
            if !name.is_empty() {
                self.adapter_name = name;
            }
            push_capped(&mut self.down_hist, d, HISTORY_LEN);
            push_capped(&mut self.up_hist, u, HISTORY_LEN);
        }
        if cfg.mini_monitor_show_cpu || card_open {
            self.cpu_pct = self.cpu.sample();
            push_capped(&mut self.cpu_hist, self.cpu_pct, HISTORY_LEN);
        }
        if cfg.mini_monitor_show_ram || card_open {
            let (pct, used, total, avail) = sample_ram();
            self.ram_pct = pct;
            self.ram_used_gb = used;
            self.ram_total_gb = total;
            self.ram_avail_gb = avail;
        }
        if card_open {
            let cores = self.cpu.logical_cores;
            self.top_procs.maybe_refresh(cores);
        }
    }
}

fn push_capped<T>(q: &mut VecDeque<T>, val: T, max: usize) {
    if q.len() >= max {
        q.pop_front();
    }
    q.push_back(val);
}

struct StripCtx {
    cmd_hwnd: HWND,
    tray_id: u64,
    tracking_leave: bool,
}

struct StripWindow {
    hwnd: HWND,
    target: MiniMonitorTarget,
    ctx_ptr: *mut StripCtx,
    hovered: bool,
    visible: bool,
    is_light_backdrop: bool,
    last_luma_sample: Instant,
}

impl Drop for StripWindow {
    fn drop(&mut self) {
        // SAFETY: Detach user-data pointer, destroy window, then free boxed `StripCtx`.
        unsafe {
            let _ = SetWindowLongPtrW(self.hwnd, windows::Win32::UI::WindowsAndMessaging::GWLP_USERDATA, 0);
            let _ = DestroyWindow(self.hwnd);
            if !self.ctx_ptr.is_null() {
                drop(Box::from_raw(self.ctx_ptr));
            }
        }
    }
}

struct CardCtx {
    cmd_hwnd: HWND,
    tracking_leave: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CardButton {
    TaskManager,
    ResourceMonitor,
}

struct DetailCard {
    hwnd: HWND,
    ctx_ptr: *mut CardCtx,
    visible: bool,
    sticky: bool,
    hovered: bool,
    hover_btn: Option<CardButton>,
    anchor_tray_id: u64,
    rect: RECT,
    btn_taskmgr: RECT,
    btn_resmon: RECT,
    backdrop_cache: FlyoutBackdropCache,
    backdrop_buf: Vec<u8>,
    last_luma: f32,
}

impl Drop for DetailCard {
    fn drop(&mut self) {
        // SAFETY: Detach user-data pointer, destroy window, then free boxed `CardCtx`.
        unsafe {
            let _ = SetWindowLongPtrW(self.hwnd, windows::Win32::UI::WindowsAndMessaging::GWLP_USERDATA, 0);
            let _ = DestroyWindow(self.hwnd);
            if !self.ctx_ptr.is_null() {
                drop(Box::from_raw(self.ctx_ptr));
            }
        }
    }
}

struct WorkerState {
    shared: Arc<SharedState>,
    cmd_hwnd: HWND,
    cfg: Config,
    metrics: MetricsState,
    renderer: Option<FlyoutRenderer>,
    strips: HashMap<u64, StripWindow>,
    strip_clear_buf: Vec<u8>,
    card: Option<DetailCard>,
    hover_tray_id: Option<u64>,
    sampling_active: bool,
}

fn run_worker(shared: Arc<SharedState>) {
    register_window_classes();
    let Some(cmd_hwnd) = create_cmd_window() else {
        return;
    };

    let initial_cfg = shared
        .cfg
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();

    let state = Box::new(WorkerState {
        shared: Arc::clone(&shared),
        cmd_hwnd,
        cfg: initial_cfg,
        metrics: MetricsState::new(),
        renderer: FlyoutRenderer::new().ok(),
        strips: HashMap::new(),
        strip_clear_buf: Vec::new(),
        card: None,
        hover_tray_id: None,
        sampling_active: false,
    });

    let state_ptr = Box::into_raw(state);
    // SAFETY: Associate `WorkerState` with our command window for the lifetime of the message loop.
    unsafe {
        SetWindowLongPtrW(
            cmd_hwnd,
            windows::Win32::UI::WindowsAndMessaging::GWLP_USERDATA,
            state_ptr as isize,
        );
    }
    shared.cmd_hwnd.store(cmd_hwnd.0 as isize, Ordering::Release);

    // Sync any targets pushed before `cmd_hwnd` became ready.
    // SAFETY: `state_ptr` is owned by this thread until loop exit.
    unsafe {
        (*state_ptr).sync_from_shared();
    }

    let mut msg = MSG::default();
    // SAFETY: Standard Win32 message loop for the dedicated mini-monitor thread.
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        shared.cmd_hwnd.store(0, Ordering::Release);
        let _ = KillTimer(Some(cmd_hwnd), TIMER_SAMPLE);
        let _ = KillTimer(Some(cmd_hwnd), TIMER_HOVER_OPEN);
        let _ = KillTimer(Some(cmd_hwnd), TIMER_HOVER_CLOSE);
        let _ = SetWindowLongPtrW(
            cmd_hwnd,
            windows::Win32::UI::WindowsAndMessaging::GWLP_USERDATA,
            0,
        );
        // Drop strips & card before destroying cmd_hwnd.
        drop(Box::from_raw(state_ptr));
        let _ = DestroyWindow(cmd_hwnd);
    }
}

impl WorkerState {
    fn sync_from_shared(&mut self) {
        if let Ok(g) = self.shared.cfg.lock() {
            self.cfg = g.clone();
        }
        let locked = self.shared.session_locked.load(Ordering::Relaxed);
        let targets = self
            .shared
            .targets
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();

        // Remove strips no longer in targets.
        let keep_ids: Vec<u64> = targets.iter().map(|t| t.tray_id).collect();
        self.strips.retain(|id, _| keep_ids.contains(id));

        let mut any_visible = false;
        for target in targets {
            let hidden = locked || target.occluded;
            if let Some(win) = self.strips.get_mut(&target.tray_id) {
                win.target = target.clone();
                if hidden {
                    if win.visible {
                        // SAFETY: Hide strip cleanly when monitor is fullscreen or locked.
                        unsafe {
                            let _ = ShowWindow(win.hwnd, SW_HIDE);
                        }
                        win.visible = false;
                        win.hovered = false;
                    }
                } else {
                    any_visible = true;
                    win.refresh_backdrop_luma(&self.cfg, false);
                    let w = (target.dst_rect.right - target.dst_rect.left).max(1);
                    let h = (target.dst_rect.bottom - target.dst_rect.top).max(1);
                    // SAFETY: Keep strip positioned on its taskbar without activating.
                    unsafe {
                        let _ = SetWindowPos(
                            win.hwnd,
                            None,
                            target.dst_rect.left,
                            target.dst_rect.top,
                            w,
                            h,
                            SWP_NOZORDER | SWP_NOACTIVATE,
                        );
                        if !win.visible {
                            let _ = ShowWindow(win.hwnd, SW_SHOWNOACTIVATE);
                            win.visible = true;
                        }
                    }
                }
            } else if !hidden
                && let Some(mut win) = create_strip_window(self.cmd_hwnd, target.clone())
            {
                any_visible = true;
                win.refresh_backdrop_luma(&self.cfg, true);
                // SAFETY: Show newly created strip without stealing focus.
                unsafe {
                    let _ = ShowWindow(win.hwnd, SW_SHOWNOACTIVATE);
                }
                win.visible = true;
                self.strips.insert(target.tray_id, win);
            }
        }

        if locked || !any_visible {
            self.hide_card();
        }
        self.set_sampling_active(any_visible && !locked);
        if any_visible {
            self.render_all_strips();
            if self.card.as_ref().is_some_and(|c| c.visible) {
                self.render_card(true);
            }
        }
    }

    fn set_sampling_active(&mut self, active: bool) {
        if self.sampling_active == active {
            return;
        }
        self.sampling_active = active;
        // SAFETY: Start or kill 1-second metrics timer; 0 wakeups when all screens are fullscreen/locked.
        unsafe {
            if active {
                self.metrics.net.reset_baseline();
                let _ = SetTimer(Some(self.cmd_hwnd), TIMER_SAMPLE, SAMPLE_INTERVAL_MS, None);
            } else {
                let _ = KillTimer(Some(self.cmd_hwnd), TIMER_SAMPLE);
                if let Some(r) = &mut self.renderer {
                    r.release_idle_surface();
                }
            }
        }
    }

    fn on_sample_tick(&mut self) {
        if !self.sampling_active {
            return;
        }
        let card_open = self.card.as_ref().is_some_and(|c| c.visible);
        self.metrics.tick(&self.cfg, card_open);
        for strip in self.strips.values_mut() {
            if strip.visible {
                strip.refresh_backdrop_luma(&self.cfg, false);
            }
        }
        self.render_all_strips();
        if card_open {
            self.render_card(false);
        }
    }

    fn on_strip_hover(&mut self, tray_id: u64) {
        self.hover_tray_id = Some(tray_id);
        // SAFETY: Cancel any pending close timer while cursor is on strip.
        unsafe {
            let _ = KillTimer(Some(self.cmd_hwnd), TIMER_HOVER_CLOSE);
        }
        if let Some(strip) = self.strips.get_mut(&tray_id)
            && !strip.hovered
        {
            strip.hovered = true;
            self.render_all_strips();
        }
        let already_open_here = self
            .card
            .as_ref()
            .is_some_and(|c| c.visible && c.anchor_tray_id == tray_id);
        if !already_open_here {
            // SAFETY: Debounced hover-open so accidental mouse pass-through does not flash card.
            unsafe {
                let _ = SetTimer(
                    Some(self.cmd_hwnd),
                    TIMER_HOVER_OPEN,
                    HOVER_OPEN_DELAY_MS,
                    None,
                );
            }
        }
    }

    fn on_strip_leave(&mut self, tray_id: u64) {
        if self.hover_tray_id == Some(tray_id) {
            self.hover_tray_id = None;
        }
        if let Some(strip) = self.strips.get_mut(&tray_id)
            && strip.hovered
        {
            strip.hovered = false;
            self.render_all_strips();
        }
        // SAFETY: Cancel open timer and schedule soft close unless cursor moves onto card.
        unsafe {
            let _ = KillTimer(Some(self.cmd_hwnd), TIMER_HOVER_OPEN);
        }
        if self.card.as_ref().is_some_and(|c| c.visible && !c.sticky) {
            unsafe {
                let _ = SetTimer(
                    Some(self.cmd_hwnd),
                    TIMER_HOVER_CLOSE,
                    HOVER_CLOSE_DELAY_MS,
                    None,
                );
            }
        }
    }

    fn on_strip_click(&mut self, tray_id: u64) {
        // SAFETY: Cancel pending hover timers on deliberate click.
        unsafe {
            let _ = KillTimer(Some(self.cmd_hwnd), TIMER_HOVER_OPEN);
            let _ = KillTimer(Some(self.cmd_hwnd), TIMER_HOVER_CLOSE);
        }
        let same_open = self
            .card
            .as_ref()
            .is_some_and(|c| c.visible && c.anchor_tray_id == tray_id);
        if same_open {
            self.hide_card();
        } else {
            self.show_card_for(tray_id, false);
        }
    }

    fn on_open_card_cmd(&mut self) {
        let tray_id = self
            .strips
            .values()
            .find(|s| s.visible && s.target.is_primary)
            .or_else(|| self.strips.values().find(|s| s.visible))
            .map(|s| s.target.tray_id);
        if let Some(id) = tray_id {
            self.show_card_for(id, true);
        }
    }

    fn on_card_hover(&mut self, x: i32, y: i32) {
        // SAFETY: Keep card open while pointer is inside it.
        unsafe {
            let _ = KillTimer(Some(self.cmd_hwnd), TIMER_HOVER_CLOSE);
        }
        let mut changed = false;
        if let Some(card) = &mut self.card {
            card.hovered = true;
            let new_btn = hit_card_button(card, x, y);
            if new_btn != card.hover_btn {
                card.hover_btn = new_btn;
                changed = true;
            }
        }
        if changed {
            self.render_card(false);
        }
    }

    fn on_card_leave(&mut self) {
        let mut changed = false;
        let mut schedule_close = false;
        if let Some(card) = &mut self.card {
            card.hovered = false;
            if card.hover_btn.take().is_some() {
                changed = true;
            }
            if !card.sticky {
                schedule_close = true;
            }
        }
        if changed {
            self.render_card(false);
        }
        if schedule_close {
            // SAFETY: Soft close delay so pointer can return to strip without flicker.
            unsafe {
                let _ = SetTimer(
                    Some(self.cmd_hwnd),
                    TIMER_HOVER_CLOSE,
                    HOVER_CLOSE_DELAY_MS,
                    None,
                );
            }
        }
    }

    fn on_card_click(&mut self, x: i32, y: i32) {
        let btn = self.card.as_ref().and_then(|c| hit_card_button(c, x, y));
        match btn {
            Some(CardButton::TaskManager) => {
                launch_shell_tool(w!("taskmgr.exe"), PCWSTR::null());
                self.hide_card();
            }
            Some(CardButton::ResourceMonitor) => {
                launch_shell_tool(w!("perfmon.exe"), w!("/res"));
                self.hide_card();
            }
            None => {}
        }
    }

    fn on_hover_close_timer(&mut self) {
        // SAFETY: Stop one-shot close timer.
        unsafe {
            let _ = KillTimer(Some(self.cmd_hwnd), TIMER_HOVER_CLOSE);
        }
        let Some(card) = &self.card else {
            return;
        };
        if !card.visible || card.sticky {
            return;
        }
        let mut pt = POINT::default();
        // SAFETY: Verify real cursor position so we never close while hovering strip or card.
        let got_pt = unsafe { GetCursorPos(&mut pt).is_ok() };
        if got_pt {
            if pt_in_rect(pt, card.rect) {
                return;
            }
            if self
                .strips
                .values()
                .any(|s| s.visible && pt_in_rect(pt, s.target.dst_rect))
            {
                return;
            }
        }
        self.hide_card();
    }

    fn show_card_for(&mut self, tray_id: u64, sticky: bool) {
        let Some(strip) = self.strips.get(&tray_id) else {
            return;
        };
        if !strip.visible {
            return;
        }
        let anchor = strip.target.dst_rect;
        let (card_w, card_h) = compute_card_size(&self.cfg);
        let card_rect = position_card_above_anchor(anchor, card_w, card_h);

        // Immediately prime top-process list once card opens.
        let cores = self.metrics.cpu.logical_cores;
        self.metrics.top_procs.maybe_refresh(cores);

        if self.card.is_none() {
            self.card = create_card_window(self.cmd_hwnd);
        }
        let Some(card) = &mut self.card else {
            return;
        };
        card.anchor_tray_id = tray_id;
        card.rect = card_rect;
        card.sticky = sticky;
        card.hover_btn = None;
        card.visible = true;
        CARD_OPEN.store(true, Ordering::Release);

        // SAFETY: Position card above taskbar without stealing focus.
        unsafe {
            let _ = SetWindowPos(
                card.hwnd,
                None,
                card_rect.left,
                card_rect.top,
                card_w,
                card_h,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            let _ = ShowWindow(card.hwnd, SW_SHOWNOACTIVATE);
        }
        self.render_card(true);
    }

    fn hide_card(&mut self) {
        // SAFETY: Stop hover timers when card closes.
        unsafe {
            let _ = KillTimer(Some(self.cmd_hwnd), TIMER_HOVER_OPEN);
            let _ = KillTimer(Some(self.cmd_hwnd), TIMER_HOVER_CLOSE);
        }
        if let Some(card) = &mut self.card
            && card.visible
        {
            card.visible = false;
            CARD_OPEN.store(false, Ordering::Release);
            card.sticky = false;
            card.hovered = false;
            card.hover_btn = None;
            card.backdrop_cache.release_buffers();
            card.backdrop_buf.clear();
            card.backdrop_buf.shrink_to_fit();
            // SAFETY: Hide detail card immediately.
            unsafe {
                let _ = ShowWindow(card.hwnd, SW_HIDE);
            }
        }
        // Release process sampler state while card is closed (0 RAM / 0 CPU idle).
        self.metrics.top_procs.clear();
    }

    fn render_all_strips(&mut self) {
        let Some(renderer) = &mut self.renderer else {
            return;
        };
        let ru = self.cfg.ui_lang == "ru";
        let down_txt = format_rate(self.metrics.down_bps, self.metrics.down_is_mb, ru);
        let up_txt = format_rate(self.metrics.up_bps, self.metrics.up_is_mb, ru);
        let cpu_pct = self.metrics.cpu_pct.round().clamp(0.0, 100.0) as u8;
        let ram_pct = self.metrics.ram_pct;
        let show_net = self.cfg.mini_monitor_show_net;
        let show_cpu = self.cfg.mini_monitor_show_cpu;
        let show_ram = self.cfg.mini_monitor_show_ram;

        for strip in self.strips.values() {
            if !strip.visible {
                continue;
            }
            let r = strip.target.dst_rect;
            let w = (r.right - r.left).max(1);
            let h = (r.bottom - r.top).max(1);
            let len = (w as usize) * (h as usize) * 4;
            if self.strip_clear_buf.len() < len {
                self.strip_clear_buf.resize(len, 0);
            } else {
                self.strip_clear_buf[..len].fill(0);
            }
            if !renderer.begin_frame(w, h, &self.strip_clear_buf[..len]) {
                continue;
            }

            let wf = w as f32;
            let hf = h as f32;
            let light = strip.is_light_backdrop;

            // Subtle hover highlight pill (transparent in rest so taskbar style shows through).
            if strip.hovered {
                let hover_bg = if light {
                    RgbaF::rgb(16, 28, 48, 0.13)
                } else {
                    RgbaF::rgb(255, 255, 255, 0.14)
                };
                let hover_bd = if light {
                    RgbaF::rgb(16, 28, 48, 0.20)
                } else {
                    RgbaF::rgb(255, 255, 255, 0.22)
                };
                renderer.fill_rounded_rect(2.0, 3.0, (wf - 4.0).max(1.0), (hf - 6.0).max(1.0), 8.0, hover_bg);
                renderer.stroke_rounded_rect(2.0, 3.0, (wf - 4.0).max(1.0), (hf - 6.0).max(1.0), 8.0, 1.0, hover_bd);
            } else if self.cfg.taskbar_style == TaskbarStyleMode::LiquidGlass
                && !self.cfg.taskbar_segments
            {
                // Soft whisper divider on continuous glass taskbar so strip reads cleanly.
                let div = if light {
                    RgbaF::rgb(18, 26, 40, 0.16)
                } else {
                    RgbaF::rgb(255, 255, 255, 0.18)
                };
                renderer.draw_line(wf - 1.5, 8.0, wf - 1.5, (hf - 8.0).max(9.0), 1.0, div);
            }

            let ink = if light {
                RgbaF::rgb(14, 18, 28, 0.96)
            } else {
                RgbaF::rgb(246, 249, 255, 0.98)
            };
            let muted = if light {
                RgbaF::rgb(52, 64, 82, 0.85)
            } else {
                RgbaF::rgb(198, 210, 228, 0.84)
            };
            let down_col = if light {
                RgbaF::rgb(18, 108, 218, 0.98)
            } else {
                RgbaF::rgb(104, 184, 255, 0.99)
            };
            let up_col = if light {
                RgbaF::rgb(14, 138, 86, 0.98)
            } else {
                RgbaF::rgb(96, 226, 166, 0.99)
            };
            let warn_col = if light {
                RgbaF::rgb(214, 62, 54, 0.98)
            } else {
                RgbaF::rgb(255, 118, 104, 0.99)
            };

            let pad_x = 10.0f32;
            let top_y = (hf * 0.5 - 15.0).max(2.0);
            let row_h = 15.0f32;
            let bot_y = top_y + row_h;

            let mut cursor_x = pad_x;
            let inner_w = (wf - pad_x * 2.0).max(16.0);
            let has_sys = show_cpu || show_ram;

            if show_net {
                let net_w = if has_sys {
                    (inner_w * 0.53).round()
                } else {
                    inner_w
                };
                renderer.draw_text("↓", cursor_x, top_y, 12.0, row_h, FontKind::Xs, TextAlign::Left, down_col);
                renderer.draw_text(
                    &down_txt,
                    cursor_x + 11.0,
                    top_y,
                    (net_w - 11.0).max(8.0),
                    row_h,
                    FontKind::Xs,
                    TextAlign::Right,
                    ink,
                );
                renderer.draw_text("↑", cursor_x, bot_y, 12.0, row_h, FontKind::Xs, TextAlign::Left, up_col);
                renderer.draw_text(
                    &up_txt,
                    cursor_x + 11.0,
                    bot_y,
                    (net_w - 11.0).max(8.0),
                    row_h,
                    FontKind::Xs,
                    TextAlign::Right,
                    ink,
                );
                cursor_x += net_w;
                if has_sys {
                    let div = if light {
                        RgbaF::rgb(18, 26, 40, 0.16)
                    } else {
                        RgbaF::rgb(255, 255, 255, 0.18)
                    };
                    renderer.draw_line(cursor_x + 5.0, 8.0, cursor_x + 5.0, (hf - 8.0).max(9.0), 1.0, div);
                    cursor_x += 10.0;
                }
            }

            if has_sys {
                let sys_w = (wf - pad_x - cursor_x).max(20.0);
                let cpu_col = if cpu_pct >= 85 { warn_col } else { ink };
                let ram_col = if ram_pct >= 85 { warn_col } else { ink };
                let cpu_val = format!("{cpu_pct}%");
                let ram_val = format!("{ram_pct}%");

                match (show_cpu, show_ram) {
                    (true, true) => {
                        renderer.draw_text("CPU", cursor_x, top_y, 30.0, row_h, FontKind::Xs, TextAlign::Left, muted);
                        renderer.draw_text(&cpu_val, cursor_x + 26.0, top_y, (sys_w - 26.0).max(8.0), row_h, FontKind::Xs, TextAlign::Right, cpu_col);
                        renderer.draw_text("RAM", cursor_x, bot_y, 30.0, row_h, FontKind::Xs, TextAlign::Left, muted);
                        renderer.draw_text(&ram_val, cursor_x + 26.0, bot_y, (sys_w - 26.0).max(8.0), row_h, FontKind::Xs, TextAlign::Right, ram_col);
                    }
                    (true, false) => {
                        let mid_y = (hf - row_h) * 0.5;
                        renderer.draw_text("CPU", cursor_x, mid_y, 30.0, row_h, FontKind::Xs, TextAlign::Left, muted);
                        renderer.draw_text(&cpu_val, cursor_x + 26.0, mid_y, (sys_w - 26.0).max(8.0), row_h, FontKind::Xs, TextAlign::Right, cpu_col);
                    }
                    (false, true) => {
                        let mid_y = (hf - row_h) * 0.5;
                        renderer.draw_text("RAM", cursor_x, mid_y, 30.0, row_h, FontKind::Xs, TextAlign::Left, muted);
                        renderer.draw_text(&ram_val, cursor_x + 26.0, mid_y, (sys_w - 26.0).max(8.0), row_h, FontKind::Xs, TextAlign::Right, ram_col);
                    }
                    (false, false) => {}
                }
            }

            renderer.end_and_present(strip.hwnd, r.left, r.top, 255);
        }
    }

    fn render_card(&mut self, force_backdrop: bool) {
        let Some(renderer) = &mut self.renderer else {
            return;
        };
        let Some(card) = &mut self.card else {
            return;
        };
        if !card.visible {
            return;
        }
        let w = (card.rect.right - card.rect.left).max(1);
        let h = (card.rect.bottom - card.rect.top).max(1);
        let len = (w as usize) * (h as usize) * 4;
        if card.backdrop_buf.len() != len {
            card.backdrop_buf.resize(len, 0);
        }
        let radius = self.cfg.flyout_rounding.clamp(8, 28);
        if let Some(luma) = liquid_glass::render_flyout_backdrop_cached(
            card.rect,
            card.hwnd,
            &self.cfg,
            radius,
            force_backdrop || card.last_luma <= 0.0,
            &mut card.backdrop_cache,
            &mut card.backdrop_buf,
        ) {
            card.last_luma = luma;
        }
        renderer.set_backdrop_luma(card.last_luma);
        if !renderer.begin_frame(w, h, &card.backdrop_buf) {
            return;
        }

        let pal = renderer.palette(&self.cfg);
        let ru = self.cfg.ui_lang == "ru";
        let pad = 14.0f32;
        let inner_w = w as f32 - pad * 2.0;
        let mut y = pad;

        // Header
        let title = if ru { "Системный монитор" } else { "System Monitor" };
        renderer.draw_text(title, pad, y, inner_w * 0.58, 22.0, FontKind::Title, TextAlign::Left, pal.text);
        let adapter_label = if self.metrics.adapter_name.is_empty() {
            if ru { "Сеть не активна" } else { "No active link" }
        } else {
            self.metrics.adapter_name.as_str()
        };
        renderer.draw_text(
            adapter_label,
            pad + inner_w * 0.52,
            y + 3.0,
            inner_w * 0.48,
            18.0,
            FontKind::Xs,
            TextAlign::Right,
            pal.muted,
        );
        y += 28.0;

        // Network card
        let down_col = RgbaF::rgb(92, 176, 255, 0.96);
        let up_col = RgbaF::rgb(78, 218, 152, 0.96);
        let net_h = 84.0f32;
        renderer.fill_rounded_rect(pad, y, inner_w, net_h, 12.0, pal.card_bg);
        renderer.stroke_rounded_rect(pad, y, inner_w, net_h, 12.0, 1.0, pal.border);
        let net_title = if ru { "Сеть" } else { "Network" };
        renderer.draw_text(net_title, pad + 10.0, y + 7.0, 80.0, 16.0, FontKind::BodyBold, TextAlign::Left, pal.text);
        let down_s = format!(
            "↓ {}   ↑ {}",
            format_rate(self.metrics.down_bps, self.metrics.down_is_mb, ru),
            format_rate(self.metrics.up_bps, self.metrics.up_is_mb, ru)
        );
        renderer.draw_text(&down_s, pad + 78.0, y + 7.0, inner_w - 88.0, 16.0, FontKind::Sm, TextAlign::Right, pal.text);

        // 60s dual sparkline
        let gx = pad + 10.0;
        let gy = y + 28.0;
        let gw = inner_w - 20.0;
        let gh = 32.0;
        let max_net = self
            .metrics
            .down_hist
            .iter()
            .chain(self.metrics.up_hist.iter())
            .copied()
            .max()
            .unwrap_or(0)
            .max(64 * KB_BYTES) as f32;
        draw_sparkline_u64(renderer, gx, gy, gw, gh, &self.metrics.down_hist, max_net, down_col, pal.track_bg);
        draw_sparkline_u64(renderer, gx, gy, gw, gh, &self.metrics.up_hist, max_net, up_col, RgbaF::new(0.0, 0.0, 0.0, 0.0));

        let sess_lbl = if ru {
            format!(
                "За сеанс: ↓ {}  ·  ↑ {}",
                format_volume(self.metrics.net.session_down, true),
                format_volume(self.metrics.net.session_up, true)
            )
        } else {
            format!(
                "Session: ↓ {}  ·  ↑ {}",
                format_volume(self.metrics.net.session_down, false),
                format_volume(self.metrics.net.session_up, false)
            )
        };
        renderer.draw_text(&sess_lbl, pad + 10.0, y + 63.0, inner_w - 20.0, 16.0, FontKind::Xs, TextAlign::Left, pal.muted);
        y += net_h + 8.0;

        // CPU + RAM side-by-side compact cards
        let half_w = (inner_w - 8.0) * 0.5;
        let sys_h = 84.0f32;

        // CPU card
        renderer.fill_rounded_rect(pad, y, half_w, sys_h, 12.0, pal.card_bg);
        renderer.stroke_rounded_rect(pad, y, half_w, sys_h, 12.0, 1.0, pal.border);
        let cpu_lbl = if ru { "Процессор" } else { "CPU" };
        let cpu_pct_u = self.metrics.cpu_pct.round().clamp(0.0, 100.0) as u8;
        let cpu_accent = if cpu_pct_u >= 85 { pal.danger } else { pal.accent };
        renderer.draw_text(cpu_lbl, pad + 10.0, y + 7.0, half_w - 56.0, 16.0, FontKind::BodyBold, TextAlign::Left, pal.text);
        renderer.draw_text(&format!("{cpu_pct_u}%"), pad + half_w - 54.0, y + 6.0, 44.0, 18.0, FontKind::BodyBold, TextAlign::Right, cpu_accent);
        draw_sparkline_f32(
            renderer,
            pad + 10.0,
            y + 28.0,
            half_w - 20.0,
            32.0,
            &self.metrics.cpu_hist,
            100.0,
            cpu_accent,
            pal.track_bg,
        );
        let cores_txt = if ru {
            format!("{} потоков", self.metrics.cpu.logical_cores)
        } else {
            format!("{} threads", self.metrics.cpu.logical_cores)
        };
        renderer.draw_text(&cores_txt, pad + 10.0, y + 63.0, half_w - 20.0, 16.0, FontKind::Xs, TextAlign::Left, pal.muted);

        // RAM card
        let rx = pad + half_w + 8.0;
        renderer.fill_rounded_rect(rx, y, half_w, sys_h, 12.0, pal.card_bg);
        renderer.stroke_rounded_rect(rx, y, half_w, sys_h, 12.0, 1.0, pal.border);
        let ram_lbl = if ru { "Память" } else { "Memory" };
        let ram_accent = if self.metrics.ram_pct >= 85 { pal.danger } else { pal.success };
        renderer.draw_text(ram_lbl, rx + 10.0, y + 7.0, half_w - 56.0, 16.0, FontKind::BodyBold, TextAlign::Left, pal.text);
        renderer.draw_text(&format!("{}%", self.metrics.ram_pct), rx + half_w - 54.0, y + 6.0, 44.0, 18.0, FontKind::BodyBold, TextAlign::Right, ram_accent);
        let used_txt = if ru {
            format!("{:.1} / {:.1} ГБ", self.metrics.ram_used_gb, self.metrics.ram_total_gb)
        } else {
            format!("{:.1} / {:.1} GB", self.metrics.ram_used_gb, self.metrics.ram_total_gb)
        };
        renderer.draw_text(&used_txt, rx + 10.0, y + 29.0, half_w - 20.0, 16.0, FontKind::Sm, TextAlign::Left, pal.text);
        let bar_x = rx + 10.0;
        let bar_y = y + 49.0;
        let bar_w = half_w - 20.0;
        renderer.fill_rounded_rect(bar_x, bar_y, bar_w, 7.0, 3.5, pal.track_bg);
        let fill_w = (bar_w * (self.metrics.ram_pct as f32 / 100.0)).clamp(4.0, bar_w);
        renderer.fill_rounded_rect(bar_x, bar_y, fill_w, 7.0, 3.5, ram_accent);
        let avail_txt = if ru {
            format!("Свободно {:.1} ГБ", self.metrics.ram_avail_gb)
        } else {
            format!("Free {:.1} GB", self.metrics.ram_avail_gb)
        };
        renderer.draw_text(&avail_txt, rx + 10.0, y + 63.0, half_w - 20.0, 16.0, FontKind::Xs, TextAlign::Left, pal.muted);
        y += sys_h + 8.0;

        // Top-3 processes block (sampled only while card is open)
        let proc_h = 84.0f32;
        renderer.fill_rounded_rect(pad, y, inner_w, proc_h, 12.0, pal.card_bg);
        renderer.stroke_rounded_rect(pad, y, inner_w, proc_h, 12.0, 1.0, pal.border);
        let proc_title = if ru {
            "Больше всего нагружают"
        } else {
            "Top active apps"
        };
        renderer.draw_text(proc_title, pad + 10.0, y + 7.0, inner_w - 20.0, 16.0, FontKind::BodyBold, TextAlign::Left, pal.text);

        if self.metrics.top_procs.cached.is_empty() {
            let wait_txt = if ru { "Собираем данные…" } else { "Sampling…" };
            renderer.draw_text(wait_txt, pad + 10.0, y + 36.0, inner_w - 20.0, 18.0, FontKind::Sm, TextAlign::Left, pal.muted);
        } else {
            for (idx, p) in self.metrics.top_procs.cached.iter().take(3).enumerate() {
                let ry = y + 27.0 + idx as f32 * 18.0;
                renderer.draw_text(&p.name, pad + 10.0, ry, inner_w - 132.0, 16.0, FontKind::Sm, TextAlign::Left, pal.text);
                let ram_s = if p.ram_mb >= 1024 {
                    if ru {
                        format!("{:.1} ГБ", p.ram_mb as f32 / 1024.0)
                    } else {
                        format!("{:.1} GB", p.ram_mb as f32 / 1024.0)
                    }
                } else if ru {
                    format!("{} МБ", p.ram_mb)
                } else {
                    format!("{} MB", p.ram_mb)
                };
                let stats_s = format!("{:.0}%  ·  {ram_s}", p.cpu_pct);
                renderer.draw_text(&stats_s, pad + inner_w - 120.0, ry, 110.0, 16.0, FontKind::Xs, TextAlign::Right, pal.muted);
            }
        }
        y += proc_h + 10.0;

        // Action buttons: Task Manager & Resource Monitor
        let btn_h = 32.0f32;
        let btn_w = (inner_w - 8.0) * 0.5;
        let b1 = RECT {
            left: pad.round() as i32,
            top: y.round() as i32,
            right: (pad + btn_w).round() as i32,
            bottom: (y + btn_h).round() as i32,
        };
        let b2 = RECT {
            left: (pad + btn_w + 8.0).round() as i32,
            top: y.round() as i32,
            right: (pad + inner_w).round() as i32,
            bottom: (y + btn_h).round() as i32,
        };
        card.btn_taskmgr = b1;
        card.btn_resmon = b2;

        draw_action_button(
            renderer,
            b1,
            if ru { "Диспетчер задач" } else { "Task Manager" },
            card.hover_btn == Some(CardButton::TaskManager),
            &pal,
        );
        draw_action_button(
            renderer,
            b2,
            if ru { "Подробнее" } else { "Details" },
            card.hover_btn == Some(CardButton::ResourceMonitor),
            &pal,
        );

        renderer.end_and_present(card.hwnd, card.rect.left, card.rect.top, 255);
    }
}

impl StripWindow {
    fn refresh_backdrop_luma(&mut self, cfg: &Config, force: bool) {
        if !force && self.last_luma_sample.elapsed() < Duration::from_secs(3) {
            return;
        }
        self.last_luma_sample = Instant::now();
        self.is_light_backdrop = match cfg.taskbar_style {
            TaskbarStyleMode::LiquidGlass
            | TaskbarStyleMode::Transparent
            | TaskbarStyleMode::TransparentGradient => {
                if let Some((r, g, b)) = liquid_glass::sample_screen_avg_color(self.target.dst_rect) {
                    let luma = 0.299 * r as f32 + 0.587 * g as f32 + 0.114 * b as f32;
                    luma > 142.0
                } else {
                    cfg.ui_theme == UiTheme::Light
                }
            }
            TaskbarStyleMode::Default => cfg.ui_theme == UiTheme::Light,
            TaskbarStyleMode::Opaque | TaskbarStyleMode::Blur | TaskbarStyleMode::Acrylic => {
                let c = cfg.style_color;
                if c.a >= 64 {
                    let luma = 0.299 * c.r as f32 + 0.587 * c.g as f32 + 0.114 * c.b as f32;
                    luma > 142.0
                } else {
                    cfg.ui_theme == UiTheme::Light
                }
            }
        };
    }
}

fn draw_action_button(
    r: &FlyoutRenderer,
    rect: RECT,
    label: &str,
    hovered: bool,
    pal: &ThemePalette,
) {
    let x = rect.left as f32;
    let y = rect.top as f32;
    let w = (rect.right - rect.left) as f32;
    let h = (rect.bottom - rect.top) as f32;
    let bg = if hovered { pal.card_hover } else { pal.card_bg };
    let bd = if hovered { pal.accent } else { pal.border };
    r.fill_rounded_rect(x, y, w, h, 9.0, bg);
    r.stroke_rounded_rect(x, y, w, h, 9.0, 1.0, bd);
    r.draw_text(label, x + 6.0, y + 7.0, w - 12.0, h - 14.0, FontKind::Sm, TextAlign::Center, pal.text);
}

#[allow(clippy::too_many_arguments)]
fn draw_sparkline_u64(
    r: &FlyoutRenderer,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    data: &VecDeque<u64>,
    max_v: f32,
    color: RgbaF,
    bg: RgbaF,
) {
    if bg.a > 0.0 {
        r.fill_rounded_rect(x, y, w, h, 6.0, bg);
    }
    if data.len() < 2 || max_v <= 0.0 {
        return;
    }
    let step = w / (HISTORY_LEN.saturating_sub(1).max(1) as f32);
    let offset = HISTORY_LEN.saturating_sub(data.len()) as f32 * step;
    let mut prev: Option<(f32, f32)> = None;
    for (i, &val) in data.iter().enumerate() {
        let px = x + offset + i as f32 * step;
        let norm = (val as f32 / max_v).clamp(0.0, 1.0);
        let py = y + h - 3.0 - norm * (h - 6.0);
        if let Some((lx, ly)) = prev {
            r.draw_line(lx, ly, px, py, 1.6, color);
        }
        prev = Some((px, py));
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_sparkline_f32(
    r: &FlyoutRenderer,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    data: &VecDeque<f32>,
    max_v: f32,
    color: RgbaF,
    bg: RgbaF,
) {
    if bg.a > 0.0 {
        r.fill_rounded_rect(x, y, w, h, 6.0, bg);
    }
    if data.len() < 2 || max_v <= 0.0 {
        return;
    }
    let step = w / (HISTORY_LEN.saturating_sub(1).max(1) as f32);
    let offset = HISTORY_LEN.saturating_sub(data.len()) as f32 * step;
    let mut prev: Option<(f32, f32)> = None;
    for (i, &val) in data.iter().enumerate() {
        let px = x + offset + i as f32 * step;
        let norm = (val / max_v).clamp(0.0, 1.0);
        let py = y + h - 3.0 - norm * (h - 6.0);
        if let Some((lx, ly)) = prev {
            r.draw_line(lx, ly, px, py, 1.6, color);
        }
        prev = Some((px, py));
    }
}

fn compute_card_size(_cfg: &Config) -> (i32, i32) {
    (348, 360)
}

fn position_card_above_anchor(anchor: RECT, card_w: i32, card_h: i32) -> RECT {
    let mut work = RECT {
        left: 0,
        top: 0,
        right: 1920,
        bottom: 1040,
    };
    // SAFETY: Query monitor work area for the strip's monitor so card stays cleanly onscreen.
    unsafe {
        let hmon = MonitorFromRect(&anchor, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(hmon, &mut mi).as_bool() {
            work = mi.rcWork;
        }
    }
    let center_x = (anchor.left + anchor.right) / 2;
    let x = (center_x - card_w / 2).clamp(work.left + 8, (work.right - card_w - 8).max(work.left + 8));
    let above_y = anchor.top - card_h - 10;
    let y = if above_y >= work.top + 8 {
        above_y
    } else {
        (anchor.bottom + 10).min((work.bottom - card_h - 8).max(work.top + 8))
    };
    RECT {
        left: x,
        top: y,
        right: x + card_w,
        bottom: y + card_h,
    }
}

fn hit_card_button(card: &DetailCard, x: i32, y: i32) -> Option<CardButton> {
    let pt = POINT { x, y };
    if pt_in_rect(pt, card.btn_taskmgr) {
        Some(CardButton::TaskManager)
    } else if pt_in_rect(pt, card.btn_resmon) {
        Some(CardButton::ResourceMonitor)
    } else {
        None
    }
}

fn pt_in_rect(pt: POINT, r: RECT) -> bool {
    pt.x >= r.left && pt.x < r.right && pt.y >= r.top && pt.y < r.bottom
}

fn launch_shell_tool(exe: PCWSTR, args: PCWSTR) {
    // SAFETY: Launches built-in Windows Task Manager or Resource Monitor via ShellExecuteW.
    unsafe {
        let _ = ShellExecuteW(
            None,
            w!("open"),
            exe,
            args,
            PCWSTR::null(),
            windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL,
        );
    }
}

// ============================================================================
// Win32 window classes & WndProcs
// ============================================================================

fn register_window_classes() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        // SAFETY: Register three private window classes once per process.
        unsafe {
            let hinst = GetModuleHandleW(None).unwrap_or_default();
            let classes = [
                (CMD_CLASS, Some(cmd_wnd_proc as unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT), 0u32),
                (STRIP_CLASS, Some(strip_wnd_proc as unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT), CS_DBLCLKS.0),
                (CARD_CLASS, Some(card_wnd_proc as unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT), 0u32),
            ];
            for (name, proc_fn, style) in classes {
                let wc = WNDCLASSW {
                    style: windows::Win32::UI::WindowsAndMessaging::WNDCLASS_STYLES(style),
                    lpfnWndProc: proc_fn,
                    hInstance: hinst.into(),
                    lpszClassName: name,
                    ..Default::default()
                };
                let _ = RegisterClassW(&wc);
            }
        }
    });
}

fn create_cmd_window() -> Option<HWND> {
    // SAFETY: Message-only window owned by the mini-monitor worker thread.
    unsafe {
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        CreateWindowExW(
            Default::default(),
            CMD_CLASS,
            PCWSTR::null(),
            WS_POPUP,
            0,
            0,
            0,
            0,
            Some(windows::Win32::UI::WindowsAndMessaging::HWND_MESSAGE),
            None,
            Some(hinst.into()),
            None,
        )
        .ok()
    }
}

fn create_strip_window(cmd_hwnd: HWND, target: MiniMonitorTarget) -> Option<StripWindow> {
    let owner_tray = HWND(target.tray_id as usize as *mut c_void);
    let owner_opt = win32_api::is_valid_window(owner_tray).then_some(owner_tray);
    let w = (target.dst_rect.right - target.dst_rect.left).max(1);
    let h = (target.dst_rect.bottom - target.dst_rect.top).max(1);
    // SAFETY: Layered popup owned by the taskbar HWND WITHOUT `WS_EX_TOPMOST` so Windows
    // keeps it strictly in the taskbar's Z-band (never above fullscreen games/video).
    let hwnd = unsafe {
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            STRIP_CLASS,
            PCWSTR::null(),
            WS_POPUP,
            target.dst_rect.left,
            target.dst_rect.top,
            w,
            h,
            owner_opt,
            None,
            Some(hinst.into()),
            None,
        )
        .ok()?
    };
    let ctx_ptr = Box::into_raw(Box::new(StripCtx {
        cmd_hwnd,
        tray_id: target.tray_id,
        tracking_leave: false,
    }));
    // SAFETY: Attach `StripCtx` pointer freed in `StripWindow::drop`.
    unsafe {
        SetWindowLongPtrW(
            hwnd,
            windows::Win32::UI::WindowsAndMessaging::GWLP_USERDATA,
            ctx_ptr as isize,
        );
    }
    win32_api::set_excluded_from_peek(hwnd, true);
    Some(StripWindow {
        hwnd,
        target,
        ctx_ptr,
        hovered: false,
        visible: false,
        is_light_backdrop: false,
        last_luma_sample: Instant::now() - Duration::from_secs(10),
    })
}

fn create_card_window(cmd_hwnd: HWND) -> Option<DetailCard> {
    // SAFETY: Topmost layered detail card with `WS_EX_NOACTIVATE` so hovering never steals focus.
    let hwnd = unsafe {
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE,
            CARD_CLASS,
            PCWSTR::null(),
            WS_POPUP,
            0,
            0,
            1,
            1,
            None,
            None,
            Some(hinst.into()),
            None,
        )
        .ok()?
    };
    let ctx_ptr = Box::into_raw(Box::new(CardCtx {
        cmd_hwnd,
        tracking_leave: false,
    }));
    // SAFETY: Attach `CardCtx` pointer freed in `DetailCard::drop`.
    unsafe {
        SetWindowLongPtrW(
            hwnd,
            windows::Win32::UI::WindowsAndMessaging::GWLP_USERDATA,
            ctx_ptr as isize,
        );
    }
    win32_api::set_excluded_from_peek(hwnd, true);
    Some(DetailCard {
        hwnd,
        ctx_ptr,
        visible: false,
        sticky: false,
        hovered: false,
        hover_btn: None,
        anchor_tray_id: 0,
        rect: RECT::default(),
        btn_taskmgr: RECT::default(),
        btn_resmon: RECT::default(),
        backdrop_cache: FlyoutBackdropCache::default(),
        backdrop_buf: Vec::new(),
        last_luma: 0.0,
    })
}

unsafe extern "system" fn cmd_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: `WorkerState` pointer lives on the same thread for the duration of the loop.
    let ptr = unsafe {
        GetWindowLongPtrW(hwnd, windows::Win32::UI::WindowsAndMessaging::GWLP_USERDATA)
            as *mut WorkerState
    };
    if msg == windows::Win32::UI::WindowsAndMessaging::WM_CLOSE {
        unsafe {
            PostQuitMessage(0);
        }
        return LRESULT(0);
    }
    if !ptr.is_null() {
        let state = unsafe { &mut *ptr };
        match msg {
            WM_SYNC_STATE => {
                state.sync_from_shared();
                return LRESULT(0);
            }
            WM_OPEN_CARD_CMD => {
                state.on_open_card_cmd();
                return LRESULT(0);
            }
            WM_CLOSE_CARD_CMD => {
                state.hide_card();
                return LRESULT(0);
            }
            WM_STRIP_HOVER => {
                state.on_strip_hover(wparam.0 as u64);
                return LRESULT(0);
            }
            WM_STRIP_LEAVE => {
                state.on_strip_leave(wparam.0 as u64);
                return LRESULT(0);
            }
            WM_STRIP_CLICK => {
                state.on_strip_click(wparam.0 as u64);
                return LRESULT(0);
            }
            WM_STRIP_DBLCLICK => {
                launch_shell_tool(w!("taskmgr.exe"), PCWSTR::null());
                state.hide_card();
                return LRESULT(0);
            }
            WM_CARD_HOVER => {
                let x = (lparam.0 & 0xFFFF) as i16 as i32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                state.on_card_hover(x, y);
                return LRESULT(0);
            }
            WM_CARD_LEAVE => {
                state.on_card_leave();
                return LRESULT(0);
            }
            WM_CARD_CLICK => {
                let x = (lparam.0 & 0xFFFF) as i16 as i32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                state.on_card_click(x, y);
                return LRESULT(0);
            }
            WM_TIMER => {
                match wparam.0 {
                    TIMER_SAMPLE => state.on_sample_tick(),
                    TIMER_HOVER_OPEN => {
                        unsafe {
                            let _ = KillTimer(Some(hwnd), TIMER_HOVER_OPEN);
                        }
                        if let Some(id) = state.hover_tray_id {
                            state.show_card_for(id, false);
                        }
                    }
                    TIMER_HOVER_CLOSE => state.on_hover_close_timer(),
                    _ => {}
                }
                return LRESULT(0);
            }
            _ => {}
        }
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

unsafe extern "system" fn strip_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = unsafe {
        GetWindowLongPtrW(hwnd, windows::Win32::UI::WindowsAndMessaging::GWLP_USERDATA)
            as *mut StripCtx
    };
    if !ptr.is_null() {
        let ctx = unsafe { &mut *ptr };
        match msg {
            WM_MOUSEMOVE => {
                if !ctx.tracking_leave {
                    let mut tme = TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    unsafe {
                        let _ = TrackMouseEvent(&mut tme);
                    }
                    ctx.tracking_leave = true;
                }
                unsafe {
                    let _ = PostMessageW(
                        Some(ctx.cmd_hwnd),
                        WM_STRIP_HOVER,
                        WPARAM(ctx.tray_id as usize),
                        LPARAM(0),
                    );
                }
                return LRESULT(0);
            }
            WM_MOUSELEAVE => {
                ctx.tracking_leave = false;
                unsafe {
                    let _ = PostMessageW(
                        Some(ctx.cmd_hwnd),
                        WM_STRIP_LEAVE,
                        WPARAM(ctx.tray_id as usize),
                        LPARAM(0),
                    );
                }
                return LRESULT(0);
            }
            WM_LBUTTONUP => {
                unsafe {
                    let _ = PostMessageW(
                        Some(ctx.cmd_hwnd),
                        WM_STRIP_CLICK,
                        WPARAM(ctx.tray_id as usize),
                        LPARAM(0),
                    );
                }
                return LRESULT(0);
            }
            WM_LBUTTONDBLCLK => {
                unsafe {
                    let _ = PostMessageW(
                        Some(ctx.cmd_hwnd),
                        WM_STRIP_DBLCLICK,
                        WPARAM(ctx.tray_id as usize),
                        LPARAM(0),
                    );
                }
                return LRESULT(0);
            }
            _ => {}
        }
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

unsafe extern "system" fn card_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = unsafe {
        GetWindowLongPtrW(hwnd, windows::Win32::UI::WindowsAndMessaging::GWLP_USERDATA)
            as *mut CardCtx
    };
    if !ptr.is_null() {
        let ctx = unsafe { &mut *ptr };
        match msg {
            WM_MOUSEMOVE => {
                if !ctx.tracking_leave {
                    let mut tme = TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    unsafe {
                        let _ = TrackMouseEvent(&mut tme);
                    }
                    ctx.tracking_leave = true;
                }
                unsafe {
                    let _ = PostMessageW(Some(ctx.cmd_hwnd), WM_CARD_HOVER, WPARAM(0), lparam);
                }
                return LRESULT(0);
            }
            WM_MOUSELEAVE => {
                ctx.tracking_leave = false;
                unsafe {
                    let _ = PostMessageW(Some(ctx.cmd_hwnd), WM_CARD_LEAVE, WPARAM(0), LPARAM(0));
                }
                return LRESULT(0);
            }
            WM_LBUTTONUP => {
                unsafe {
                    let _ = PostMessageW(Some(ctx.cmd_hwnd), WM_CARD_CLICK, WPARAM(0), lparam);
                }
                return LRESULT(0);
            }
            _ => {}
        }
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rate_formatting_uses_kb_minimum_and_no_jitter() {
        assert_eq!(format_rate(0, false, true), "0 КБ/с");
        assert_eq!(format_rate(400, false, true), "0 КБ/с");
        assert_eq!(format_rate(400, false, false), "0 KB/s");
        assert_eq!(format_rate(15 * 1024, false, true), "15 КБ/с");
        assert_eq!(format_rate(2 * 1024 * 1024 + 512 * 1024, true, true), "2.5 МБ/с");
        assert_eq!(format_rate(125 * 1024 * 1024, true, false), "125 MB/s");
    }

    #[test]
    fn rate_hysteresis_prevents_unit_flicker_near_one_megabyte() {
        assert!(!next_rate_unit_mb(950 * KB_BYTES, false));
        assert!(next_rate_unit_mb(1000 * KB_BYTES, false));
        assert!(next_rate_unit_mb(950 * KB_BYTES, true));
        assert!(!next_rate_unit_mb(850 * KB_BYTES, true));
    }

    #[test]
    fn vpn_and_virtual_adapters_are_filtered_out() {
        assert!(is_virtual_or_vpn_adapter(6, true, "Wintun Userspace Tunnel", "wg0"));
        assert!(is_virtual_or_vpn_adapter(6, true, "WireGuard Tunnel", "MekoVPN"));
        assert!(is_virtual_or_vpn_adapter(131, true, "Tunnel", "tun"));
        assert!(is_virtual_or_vpn_adapter(24, true, "Software Loopback", "lo"));
        assert!(is_virtual_or_vpn_adapter(6, true, "Hyper-V Virtual Ethernet Adapter", "vEthernet (WSL)"));
        assert!(is_virtual_or_vpn_adapter(6, false, "TAP-Windows Adapter V9", "OpenVPN"));
        assert!(!is_virtual_or_vpn_adapter(6, true, "Realtek PCIe GbE Family Controller", "Ethernet"));
        assert!(!is_virtual_or_vpn_adapter(71, true, "Intel(R) Wi-Fi 6 AX200", "Wi-Fi"));
    }

    #[test]
    fn strip_width_is_fixed_for_enabled_metrics_and_scales_with_height() {
        let mut cfg = Config::default();
        assert_eq!(compute_strip_base_width(true, true, true), 164);
        assert_eq!(compute_strip_base_width(true, false, false), 96);
        assert_eq!(compute_strip_base_width(false, true, true), 78);
        assert_eq!(compute_strip_base_width(false, false, false), 0);

        cfg.mini_monitor_show_net = true;
        cfg.mini_monitor_show_cpu = true;
        cfg.mini_monitor_show_ram = true;
        let w40 = compute_strip_width(&cfg, 40);
        let w48 = compute_strip_width(&cfg, 48);
        assert_eq!(w40, 164);
        assert!(w48 > w40);
    }

    #[test]
    fn process_name_cleanup_strips_exe_and_capitalizes() {
        assert_eq!(clean_process_name("brave.exe"), "Brave");
        assert_eq!(clean_process_name("TaskbarFlow.EXE"), "TaskbarFlow");
    }
}
