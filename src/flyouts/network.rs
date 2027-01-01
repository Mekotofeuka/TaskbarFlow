use crate::config::Config;
use crate::flyout_canvas::{FlyoutRenderer, FontKind, RgbaF, TextAlign};
use crate::flyouts::text_input::set_clipboard_text;
use crate::flyouts::volume::open_shell_uri;
use std::collections::{BTreeSet, HashMap};
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{CloseHandle, ERROR_BUFFER_OVERFLOW, ERROR_INSUFFICIENT_BUFFER};
use windows::Win32::NetworkManagement::IpHelper::{
    FreeMibTable, GAA_FLAG_INCLUDE_PREFIX, GetAdaptersAddresses, GetExtendedTcpTable, GetIfTable2,
    IP_ADAPTER_ADDRESSES_LH, MIB_IF_TABLE2, MIB_TCPTABLE_OWNER_PID, TCP_TABLE_OWNER_PID_LISTENER,
};
use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
use windows::Win32::Networking::WinSock::{AF_INET, SOCKADDR_IN};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Registry::{
    HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RRF_RT_REG_SZ, RegGetValueW,
};

const FLYOUT_W: i32 = 384;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetworkAction {
    None,
    Redraw,
    Close,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NetMenuItem {
    OpenSettings,
    OpenNcpa,
    CopyValue,
}

#[derive(Debug, Clone)]
struct NetContextMenu {
    x: f32,
    y: f32,
    settings_uri: Option<&'static str>,
    copy_value: String,
    copy_label_ru: String,
    copy_label_en: String,
    items: Vec<NetMenuItem>,
}

impl NetContextMenu {
    fn for_adapter(x: f32, y: f32, ad: &NetAdapter) -> Self {
        let uri = adapter_settings_uri(ad);
        Self {
            x,
            y,
            settings_uri: Some(uri),
            copy_value: ad.ipv4.clone(),
            copy_label_ru: format!("Скопировать IP ({})", ad.ipv4),
            copy_label_en: format!("Copy IP ({})", ad.ipv4),
            items: vec![NetMenuItem::OpenSettings, NetMenuItem::OpenNcpa, NetMenuItem::CopyValue],
        }
    }

    fn for_proxy(x: f32, y: f32, px: &ProxyTunnel) -> Self {
        Self {
            x,
            y,
            settings_uri: Some("ms-settings:network-proxy"),
            copy_value: px.copy_target.clone(),
            copy_label_ru: "Скопировать адрес прокси".to_string(),
            copy_label_en: "Copy proxy address".to_string(),
            items: vec![NetMenuItem::CopyValue, NetMenuItem::OpenSettings],
        }
    }

    fn rect(&self, wf: f32, hf: f32) -> (f32, f32, f32, f32) {
        let w = 228.0f32;
        let h = 10.0 + (self.items.len() as f32) * 32.0;
        let x = self.x.clamp(8.0, (wf - w - 8.0).max(8.0));
        let y = self.y.clamp(8.0, (hf - h - 8.0).max(8.0));
        (x, y, w, h)
    }
}

#[derive(Debug, Clone)]
pub struct NetAdapter {
    pub name: String,
    pub desc: String,
    pub ipv4: String,
    pub is_wifi: bool,
    pub is_vpn: bool,
    pub link_mbps: u64,
    pub in_octets: u64,
    pub out_octets: u64,
}

#[derive(Debug, Clone)]
pub struct ProxyTunnel {
    pub name: String,
    pub endpoint: String,
    pub copy_target: String,
    pub badge: String,
}

#[derive(Debug, Clone)]
pub struct NetworkState {
    pub adapters: Vec<NetAdapter>,
    pub proxies: Vec<ProxyTunnel>,
    pub rx_bps: f64,
    pub tx_bps: f64,
    last_in: u64,
    last_out: u64,
    last_sample: Instant,
    pub hover_x: i32,
    pub hover_y: i32,
    context_menu: Option<NetContextMenu>,
}

impl NetworkState {
    pub fn refresh_new() -> Self {
        let adapters = query_adapters();
        let proxies = query_active_proxies(&adapters);
        let (tot_in, tot_out) = total_octets(&adapters);
        Self {
            adapters,
            proxies,
            rx_bps: 0.0,
            tx_bps: 0.0,
            last_in: tot_in,
            last_out: tot_out,
            last_sample: Instant::now(),
            hover_x: -1,
            hover_y: -1,
            context_menu: None,
        }
    }

    pub fn tick_refresh(&mut self) {
        let adapters = query_adapters();
        let proxies = query_active_proxies(&adapters);
        let (tot_in, tot_out) = total_octets(&adapters);
        let dt = self.last_sample.elapsed().as_secs_f64().max(0.1);
        self.rx_bps = tot_in.saturating_sub(self.last_in) as f64 / dt;
        self.tx_bps = tot_out.saturating_sub(self.last_out) as f64 / dt;
        self.last_in = tot_in;
        self.last_out = tot_out;
        self.last_sample = Instant::now();
        self.adapters = adapters;
        self.proxies = proxies;
    }

    pub fn desired_size(&self) -> (i32, i32) {
        let rows = self.adapters.len().clamp(1, 3) as i32;
        let proxy_h = if self.proxies.is_empty() {
            0
        } else {
            24 + (self.proxies.len().min(4) as i32) * 56
        };
        (FLYOUT_W, 96 + rows * 82 + proxy_h + 44)
    }

    pub fn render(&self, r: &mut FlyoutRenderer, cfg: &Config, w: i32, h: i32) {
        let pal = r.palette(cfg);
        let ru = cfg.ui_lang == "ru";
        let wf = w as f32;
        let hf = h as f32;
        let no_menu = self.context_menu.is_none();

        // Header
        let connected = !self.adapters.is_empty();
        let dot_col = if connected { pal.success } else { pal.danger };
        r.fill_circle(26.0, 28.0, 5.0, dot_col);
        r.draw_text(
            if ru { "Сеть и Интернет" } else { "Network & Internet" },
            40.0,
            14.0,
            wf - 60.0,
            28.0,
            FontKind::Title,
            TextAlign::Left,
            pal.text,
        );

        // Live throughput strip
        r.fill_rounded_rect(14.0, 48.0, wf - 28.0, 34.0, 10.0, pal.card_bg);
        let rx_str = format!("↓ {}", format_rate(self.rx_bps, ru));
        let tx_str = format!("↑ {}", format_rate(self.tx_bps, ru));
        r.draw_text(&rx_str, 26.0, 48.0, (wf - 52.0) * 0.5, 34.0, FontKind::BodyBold, TextAlign::Left, pal.accent);
        r.draw_text(
            &tx_str,
            26.0 + (wf - 52.0) * 0.5,
            48.0,
            (wf - 52.0) * 0.5,
            34.0,
            FontKind::BodyBold,
            TextAlign::Right,
            pal.text,
        );

        let mut y = 94.0f32;
        if self.adapters.is_empty() {
            r.fill_rounded_rect(14.0, y, wf - 28.0, 74.0, 12.0, pal.card_bg);
            r.draw_text(
                if ru { "Нет активного подключения" } else { "No active connection" },
                24.0,
                y,
                wf - 48.0,
                74.0,
                FontKind::Body,
                TextAlign::Center,
                pal.muted,
            );
            y += 82.0;
        } else {
            for ad in self.adapters.iter().take(3) {
                let hov = no_menu && self.hit(14.0, y, wf - 28.0, 74.0);
                r.fill_rounded_rect(
                    14.0,
                    y,
                    wf - 28.0,
                    74.0,
                    12.0,
                    if hov { pal.card_hover } else { pal.card_bg },
                );
                let brd = if hov {
                    RgbaF::new(pal.accent.r, pal.accent.g, pal.accent.b, 0.72)
                } else {
                    pal.border
                };
                r.stroke_rounded_rect(14.0, y, wf - 28.0, 74.0, 12.0, if hov { 1.2 } else { 1.0 }, brd);
                let kind = if ad.is_wifi {
                    "Wi-Fi"
                } else if ad.is_vpn {
                    "VPN"
                } else {
                    "Ethernet"
                };
                let title = if ad.name.eq_ignore_ascii_case(kind)
                    || (ad.is_vpn && ad.name.to_ascii_lowercase().contains("vpn"))
                {
                    ad.name.clone()
                } else {
                    format!("{} · {}", ad.name, kind)
                };
                r.draw_text(&title, 26.0, y + 6.0, wf - 134.0, 20.0, FontKind::BodyBold, TextAlign::Left, pal.text);
                let status = if ru { "Подключено ›" } else { "Connected ›" };
                r.draw_text(status, wf - 120.0, y + 6.0, 94.0, 20.0, FontKind::Xs, TextAlign::Right, pal.success);

                let spd = if ad.link_mbps >= 1000 {
                    if ru {
                        format!("{} Гбит/с", ad.link_mbps / 1000)
                    } else {
                        format!("{} Gbps", ad.link_mbps / 1000)
                    }
                } else if ad.link_mbps > 0 {
                    if ru {
                        format!("{} Мбит/с", ad.link_mbps)
                    } else {
                        format!("{} Mbps", ad.link_mbps)
                    }
                } else {
                    String::new()
                };
                let ip_line = if spd.is_empty() {
                    ad.ipv4.clone()
                } else {
                    format!("{} · {}", ad.ipv4, spd)
                };
                r.draw_text(&ip_line, 26.0, y + 28.0, wf - 52.0, 18.0, FontKind::Xs, TextAlign::Left, pal.text);
                r.draw_text(&ad.desc, 26.0, y + 48.0, wf - 52.0, 18.0, FontKind::Xs, TextAlign::Left, pal.muted);
                y += 82.0;
            }
        }

        // Active Proxy / VPN tunnels (Happ, xray, sing-box, Clash, Tailscale, TgWsProxy/MTProto, etc.)
        if !self.proxies.is_empty() {
            r.draw_text(
                if ru { "Прокси и VPN" } else { "Proxy & VPN" },
                18.0,
                y,
                wf - 36.0,
                18.0,
                FontKind::Xs,
                TextAlign::Left,
                pal.muted,
            );
            y += 22.0;
            for px in self.proxies.iter().take(4) {
                let hov = no_menu && self.hit(14.0, y, wf - 28.0, 48.0);
                let fill = if hov {
                    RgbaF::new(pal.accent.r, pal.accent.g, pal.accent.b, (pal.accent_soft.a + 0.10).min(0.45))
                } else {
                    pal.accent_soft
                };
                r.fill_rounded_rect(14.0, y, wf - 28.0, 48.0, 12.0, fill);
                r.stroke_rounded_rect(
                    14.0,
                    y,
                    wf - 28.0,
                    48.0,
                    12.0,
                    if hov { 1.2 } else { 1.0 },
                    if hov { pal.accent } else { pal.border },
                );
                r.fill_circle(27.0, y + 16.0, 4.0, pal.accent);
                let badge_w = (px.badge.chars().count() as f32 * 6.8 + 14.0).clamp(54.0, 148.0);
                r.draw_text(&px.name, 38.0, y + 6.0, wf - 58.0 - badge_w, 20.0, FontKind::BodyBold, TextAlign::Left, pal.text);
                r.draw_text(&px.badge, wf - 22.0 - badge_w, y + 6.0, badge_w, 20.0, FontKind::Xs, TextAlign::Right, pal.accent);
                r.draw_text(&px.endpoint, 38.0, y + 26.0, wf - 56.0, 16.0, FontKind::Xs, TextAlign::Left, pal.muted);
                y += 56.0;
            }
        }

        // Footer action buttons
        let fy = (h - 38) as f32;
        r.draw_line(18.0, fy - 4.0, wf - 18.0, fy - 4.0, 1.0, pal.divider);
        let bw = (wf - 36.0) * 0.5;
        let h1 = no_menu && self.hit(14.0, fy, bw, 28.0);
        r.fill_rounded_rect(14.0, fy, bw, 28.0, 8.0, if h1 { pal.card_hover } else { pal.card_bg });
        if h1 {
            r.stroke_rounded_rect(14.0, fy, bw, 28.0, 8.0, 1.0, pal.border);
        }
        r.draw_text(
            if ru { "Параметры сети" } else { "Network settings" },
            14.0,
            fy,
            bw,
            28.0,
            FontKind::Xs,
            TextAlign::Center,
            pal.text,
        );
        let h2 = no_menu && self.hit(22.0 + bw, fy, bw, 28.0);
        r.fill_rounded_rect(22.0 + bw, fy, bw, 28.0, 8.0, if h2 { pal.card_hover } else { pal.card_bg });
        if h2 {
            r.stroke_rounded_rect(22.0 + bw, fy, bw, 28.0, 8.0, 1.0, pal.border);
        }
        r.draw_text(
            if ru { "Адаптеры (ncpa)" } else { "Adapters (ncpa)" },
            22.0 + bw,
            fy,
            bw,
            28.0,
            FontKind::Xs,
            TextAlign::Center,
            pal.text,
        );

        // Context menu overlay
        if let Some(menu) = &self.context_menu {
            let (mx, my, mw, mh) = menu.rect(wf, hf);
            r.fill_rounded_rect(mx, my, mw, mh, 12.0, pal.card_active);
            r.stroke_rounded_rect(mx, my, mw, mh, 12.0, 1.15, pal.border);
            for (idx, &item) in menu.items.iter().enumerate() {
                let iy = my + 5.0 + (idx as f32) * 32.0;
                let hov = self.hit(mx + 6.0, iy, mw - 12.0, 30.0);
                if hov {
                    r.fill_rounded_rect(mx + 6.0, iy, mw - 12.0, 30.0, 8.0, pal.card_hover);
                }
                let lbl: &str = match item {
                    NetMenuItem::OpenSettings => {
                        if ru { "Открыть параметры" } else { "Open settings" }
                    }
                    NetMenuItem::OpenNcpa => {
                        if ru { "Свойства адаптеров (ncpa)" } else { "Adapter properties (ncpa)" }
                    }
                    NetMenuItem::CopyValue => {
                        if ru { &menu.copy_label_ru } else { &menu.copy_label_en }
                    }
                };
                r.draw_text(lbl, mx + 14.0, iy, mw - 28.0, 30.0, FontKind::Sm, TextAlign::Left, pal.text);
            }
        }
    }

    pub fn on_mouse_down(&mut self, x: i32, y: i32, w: i32, h: i32, right: bool) -> NetworkAction {
        let wf = w as f32;
        let hf = h as f32;
        let xf = x as f32;
        let yf = y as f32;

        if let Some(menu) = self.context_menu.clone() {
            let (mx, my, mw, mh) = menu.rect(wf, hf);
            self.context_menu = None;
            if !right && xf >= mx && xf <= mx + mw && yf >= my && yf <= my + mh {
                let idx = ((yf - (my + 5.0)) / 32.0).max(0.0) as usize;
                if let Some(&item) = menu.items.get(idx) {
                    return match item {
                        NetMenuItem::OpenSettings => {
                            if let Some(uri) = menu.settings_uri {
                                open_shell_uri(uri);
                            }
                            NetworkAction::Close
                        }
                        NetMenuItem::OpenNcpa => {
                            let _ = std::process::Command::new("control.exe").arg("ncpa.cpl").spawn();
                            NetworkAction::Close
                        }
                        NetMenuItem::CopyValue => {
                            if !menu.copy_value.is_empty() {
                                set_clipboard_text(&menu.copy_value);
                            }
                            NetworkAction::Redraw
                        }
                    };
                }
            }
            if !right {
                return NetworkAction::Redraw;
            }
        }

        // Adapter cards (left-click opens specific Ethernet/Wi-Fi/VPN settings; right-click opens actions menu)
        let mut cy = 94.0f32;
        if self.adapters.is_empty() {
            cy += 82.0;
        } else {
            for ad in self.adapters.iter().take(3) {
                if xf >= 14.0 && xf <= wf - 14.0 && yf >= cy && yf <= cy + 74.0 {
                    if right {
                        self.context_menu = Some(NetContextMenu::for_adapter(xf, yf, ad));
                        return NetworkAction::Redraw;
                    }
                    open_shell_uri(adapter_settings_uri(ad));
                    return NetworkAction::Close;
                }
                cy += 82.0;
            }
        }

        // Proxy / VPN cards (left-click copies endpoint if available; right-click opens menu)
        if !self.proxies.is_empty() {
            cy += 22.0;
            for px in self.proxies.iter().take(4) {
                if xf >= 14.0 && xf <= wf - 14.0 && yf >= cy && yf <= cy + 48.0 {
                    if right {
                        self.context_menu = Some(NetContextMenu::for_proxy(xf, yf, px));
                        return NetworkAction::Redraw;
                    }
                    if !px.copy_target.is_empty() {
                        set_clipboard_text(&px.copy_target);
                        return NetworkAction::Redraw;
                    }
                    open_shell_uri("ms-settings:network-proxy");
                    return NetworkAction::Close;
                }
                cy += 56.0;
            }
        }

        let fy = (h - 38) as f32;
        if !right && yf >= fy && yf <= fy + 28.0 {
            let bw = (wf - 36.0) * 0.5;
            if xf >= 14.0 && xf <= 14.0 + bw {
                open_shell_uri("ms-settings:network");
                return NetworkAction::Close;
            }
            if xf >= 22.0 + bw && xf <= 22.0 + bw * 2.0 {
                let _ = std::process::Command::new("control.exe").arg("ncpa.cpl").spawn();
                return NetworkAction::Close;
            }
        }
        NetworkAction::None
    }

    pub fn close_context_menu(&mut self) -> bool {
        self.context_menu.take().is_some()
    }

    pub fn on_mouse_move(&mut self, x: i32, y: i32) {
        self.hover_x = x;
        self.hover_y = y;
    }

    fn hit(&self, x: f32, y: f32, w: f32, h: f32) -> bool {
        let hx = self.hover_x as f32;
        let hy = self.hover_y as f32;
        hx >= x && hx <= x + w && hy >= y && hy <= y + h
    }
}

fn adapter_settings_uri(ad: &NetAdapter) -> &'static str {
    if ad.is_wifi {
        "ms-settings:network-wifi"
    } else if ad.is_vpn {
        "ms-settings:network-vpn"
    } else {
        "ms-settings:network-ethernet"
    }
}

fn is_vpn_or_tun_adapter(name: &str, desc: &str) -> bool {
    let hay = format!("{} {}", name.to_ascii_lowercase(), desc.to_ascii_lowercase());
    [
        "vpn", "radmin", "tailscale", "wireguard", "wintun", "tun", "tap-windows", "openvpn",
        "amnezia", "sing-tun", "happ", "clash", "mihomo", "zerotier", "hamachi",
    ]
    .iter()
    .any(|kw| hay.contains(kw))
}

fn total_octets(adapters: &[NetAdapter]) -> (u64, u64) {
    adapters
        .iter()
        .fold((0u64, 0u64), |(i, o), a| (i.saturating_add(a.in_octets), o.saturating_add(a.out_octets)))
}

fn format_rate(bps: f64, ru: bool) -> String {
    if bps >= 1_048_576.0 {
        if ru {
            format!("{:.1} МБ/с", bps / 1_048_576.0)
        } else {
            format!("{:.1} MB/s", bps / 1_048_576.0)
        }
    } else if bps >= 1024.0 {
        if ru {
            format!("{:.0} КБ/с", bps / 1024.0)
        } else {
            format!("{:.0} KB/s", bps / 1024.0)
        }
    } else if ru {
        format!("{:.0} Б/с", bps)
    } else {
        format!("{:.0} B/s", bps)
    }
}

fn query_adapters() -> Vec<NetAdapter> {
    let mut octets_by_idx = std::collections::HashMap::<u32, (u64, u64, u64)>::new();
    // SAFETY: Standard Win32 IpHelper table query, freed with FreeMibTable.
    unsafe {
        let mut table: *mut MIB_IF_TABLE2 = std::ptr::null_mut();
        if GetIfTable2(&mut table).is_ok() && !table.is_null() {
            let cnt = (*table).NumEntries as usize;
            let rows = std::slice::from_raw_parts((*table).Table.as_ptr(), cnt);
            for row in rows {
                if row.OperStatus == IfOperStatusUp {
                    let mbps = row.ReceiveLinkSpeed / 1_000_000;
                    octets_by_idx.insert(row.InterfaceIndex, (row.InOctets, row.OutOctets, mbps));
                }
            }
            FreeMibTable(table as *const _);
        }
    }

    let mut out = Vec::new();
    let mut size = 16384u32;
    let mut buf = vec![0u8; size as usize];
    // SAFETY: GetAdaptersAddresses writes a linked list of IP_ADAPTER_ADDRESSES_LH into `buf`.
    unsafe {
        let mut ret = GetAdaptersAddresses(
            AF_INET.0 as u32,
            GAA_FLAG_INCLUDE_PREFIX,
            None,
            Some(buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH),
            &mut size,
        );
        if ret == ERROR_BUFFER_OVERFLOW.0 {
            buf.resize(size as usize, 0);
            ret = GetAdaptersAddresses(
                AF_INET.0 as u32,
                GAA_FLAG_INCLUDE_PREFIX,
                None,
                Some(buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH),
                &mut size,
            );
        }
        if ret != 0 {
            return out;
        }
        let mut ptr = buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
        while !ptr.is_null() {
            let ad = &*ptr;
            // Skip loopback (24) and non-operational adapters.
            if ad.OperStatus == IfOperStatusUp && ad.IfType != 24 {
                let name = ad.FriendlyName.to_string().unwrap_or_default();
                let desc = ad.Description.to_string().unwrap_or_default();
                let if_idx = ad.Anonymous1.Anonymous.IfIndex;
                let mut ipv4 = String::new();
                let mut ua = ad.FirstUnicastAddress;
                while !ua.is_null() {
                    let sa = (*ua).Address.lpSockaddr;
                    if !sa.is_null() && (*sa).sa_family == AF_INET {
                        let sin = &*(sa as *const SOCKADDR_IN);
                        let b = sin.sin_addr.S_un.S_addr.to_ne_bytes();
                        ipv4 = format!("{}.{}.{}.{}", b[0], b[1], b[2], b[3]);
                        break;
                    }
                    ua = (*ua).Next;
                }
                if !ipv4.is_empty() && !ipv4.starts_with("169.254.") {
                    let (in_o, out_o, mbps) = octets_by_idx.get(&if_idx).copied().unwrap_or((0, 0, 0));
                    let is_vpn = is_vpn_or_tun_adapter(&name, &desc);
                    out.push(NetAdapter {
                        name,
                        desc,
                        ipv4,
                        is_wifi: ad.IfType == 71,
                        is_vpn,
                        link_mbps: mbps,
                        in_octets: in_o,
                        out_octets: out_o,
                    });
                }
            }
            ptr = ad.Next;
        }
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum PortProto {
    Socks5,
    Http,
    Mixed,
    Unknown,
}

impl PortProto {
    fn label(self) -> &'static str {
        match self {
            Self::Socks5 => "SOCKS5",
            Self::Http => "HTTP",
            Self::Mixed => "SOCKS5/HTTP",
            Self::Unknown => "",
        }
    }
}

struct PortProtoCacheState {
    entries: HashMap<(u32, u16), (PortProto, Instant)>,
    in_flight: std::collections::HashSet<(u32, u16)>,
}

static PORT_PROTO_CACHE: OnceLock<Mutex<PortProtoCacheState>> = OnceLock::new();
const UNKNOWN_PROTO_TTL: Duration = Duration::from_secs(20);

fn run_port_probe(port: u16) -> PortProto {
    let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
    let timeout = Duration::from_millis(25);

    let is_socks5 = TcpStream::connect_timeout(&addr, timeout)
        .ok()
        .and_then(|mut s| {
            let _ = s.set_read_timeout(Some(timeout));
            let _ = s.set_write_timeout(Some(timeout));
            s.write_all(&[0x05, 0x01, 0x00]).ok()?;
            let mut resp = [0u8; 2];
            s.read_exact(&mut resp).ok()?;
            Some(resp[0] == 0x05)
        })
        .unwrap_or(false);

    // Use origin-form request so a real HTTP proxy answers locally instead of dialing 127.0.0.1:80.
    let is_http = TcpStream::connect_timeout(&addr, timeout)
        .ok()
        .and_then(|mut s| {
            let _ = s.set_read_timeout(Some(timeout));
            let _ = s.set_write_timeout(Some(timeout));
            s.write_all(b"GET / HTTP/1.0\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
                .ok()?;
            let mut resp = [0u8; 5];
            s.read_exact(&mut resp).ok()?;
            Some(&resp == b"HTTP/")
        })
        .unwrap_or(false);

    match (is_socks5, is_http) {
        (true, true) => PortProto::Mixed,
        (true, false) => PortProto::Socks5,
        (false, true) => PortProto::Http,
        (false, false) => PortProto::Unknown,
    }
}

/// Non-blocking cache lookup for local proxy port type; schedules background probe on miss/TTL expiry
/// so the flyout UI thread never blocks on loopback TCP timeouts.
fn probe_local_port_proto(pid: u32, port: u16) -> PortProto {
    let cache = PORT_PROTO_CACHE.get_or_init(|| {
        Mutex::new(PortProtoCacheState {
            entries: HashMap::new(),
            in_flight: std::collections::HashSet::new(),
        })
    });
    let mut should_spawn = false;
    let mut cached_val = PortProto::Unknown;
    if let Ok(mut g) = cache.lock() {
        if let Some(&(proto, ts)) = g.entries.get(&(pid, port)) {
            cached_val = proto;
            let expired = proto == PortProto::Unknown && ts.elapsed() >= UNKNOWN_PROTO_TTL;
            if !expired {
                return proto;
            }
        }
        if g.in_flight.len() < 16 && g.in_flight.insert((pid, port)) {
            should_spawn = true;
        }
    }
    if should_spawn {
        std::thread::spawn(move || {
            let proto = run_port_probe(port);
            if let Some(c) = PORT_PROTO_CACHE.get()
                && let Ok(mut g) = c.lock()
            {
                if g.entries.len() > 128 {
                    g.entries.clear();
                }
                g.entries.insert((pid, port), (proto, Instant::now()));
                g.in_flight.remove(&(pid, port));
            }
        });
    }
    cached_val
}

fn format_ports_and_badge(
    ports: &BTreeSet<(u32, String, u16)>,
    default_badge: &str,
    extra_tag: Option<&str>,
    has_tun: bool,
) -> (String, String, String) {
    let mut proto_tags: Vec<&'static str> = Vec::new();
    let mut formatted_endpoints: Vec<String> = Vec::new();
    let mut raw_endpoints: Vec<String> = Vec::new();

    for &(pid, ref ip, port) in ports.iter().take(3) {
        let ep = format!("{ip}:{port}");
        let proto = probe_local_port_proto(pid, port);
        let lbl = proto.label();
        if !lbl.is_empty() && !proto_tags.contains(&lbl) {
            proto_tags.push(lbl);
        }
        raw_endpoints.push(ep.clone());
        if !lbl.is_empty() {
            formatted_endpoints.push(format!("{lbl} {ep}"));
        } else {
            formatted_endpoints.push(ep);
        }
    }

    let mut badge_parts: Vec<&str> = Vec::new();
    if let Some(tag) = extra_tag {
        badge_parts.push(tag);
    }
    if has_tun && !badge_parts.contains(&"TUN") {
        badge_parts.push("TUN");
    }
    for t in &proto_tags {
        if !badge_parts.contains(t) {
            badge_parts.push(t);
        }
    }
    let badge = if badge_parts.is_empty() {
        default_badge.to_string()
    } else {
        badge_parts.join(" · ")
    };
    let endpoint = if formatted_endpoints.is_empty() {
        if has_tun {
            "Активный TUN-туннель".to_string()
        } else {
            "Активный туннель".to_string()
        }
    } else {
        formatted_endpoints.join(" · ")
    };
    let copy_target = raw_endpoints.first().cloned().unwrap_or_default();
    (endpoint, copy_target, badge)
}

/// Pure-Win32 (<5 ms cached) detector for running proxy/VPN apps (Happ, xray, sing-box, Clash,
/// Amnezia, Tailscale, TgWsProxy/MTProto, DPI tools, System Proxy) with real SOCKS5/HTTP/MTProto/WireGuard protocol labels.
fn query_active_proxies(adapters: &[NetAdapter]) -> Vec<ProxyTunnel> {
    let mut out = Vec::new();
    let listen_by_pid = query_tcp_listeners_by_pid();

    let mut has_happ = false;
    let mut happ_ports: BTreeSet<(u32, String, u16)> = BTreeSet::new();
    type DetectedProxy = (
        String,
        BTreeSet<(u32, String, u16)>,
        &'static str,
        Option<&'static str>,
    );
    let mut detected: Vec<DetectedProxy> = Vec::new();

    // SAFETY: Standard ToolHelp snapshot over running processes (zero subprocesses, <0.5 ms).
    unsafe {
        if let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) {
            let mut pe = PROCESSENTRY32W {
                dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
                ..Default::default()
            };
            if Process32FirstW(snap, &mut pe).is_ok() {
                loop {
                    let len = pe
                        .szExeFile
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(pe.szExeFile.len());
                    let exe = String::from_utf16_lossy(&pe.szExeFile[..len]).to_ascii_lowercase();
                    let pid = pe.th32ProcessID;
                    let ports = listen_by_pid.get(&pid);

                    if exe == "happ.exe" || exe == "happd.exe" || exe == "xray.exe" {
                        if exe == "happ.exe" || exe == "happd.exe" {
                            has_happ = true;
                        }
                        if let Some(ps) = ports {
                            for (ip, port) in ps {
                                happ_ports.insert((pid, ip.clone(), *port));
                            }
                        } else if exe == "xray.exe" && !has_happ {
                            detected.push(("xray".to_string(), BTreeSet::new(), "VLESS / Proxy", None));
                        }
                    } else if let Some((label, badge, extra_tag)) = match_known_proxy_exe(&exe) {
                        let mut set = BTreeSet::new();
                        if let Some(ps) = ports {
                            for (ip, port) in ps {
                                set.insert((pid, ip.clone(), *port));
                            }
                        }
                        if let Some(existing) = detected.iter_mut().find(|(n, _, _, _)| n == label) {
                            existing.1.extend(set);
                        } else {
                            detected.push((label.to_string(), set, badge, extra_tag));
                        }
                    }

                    if Process32NextW(snap, &mut pe).is_err() {
                        break;
                    }
                }
            }
            let _ = CloseHandle(snap);
        }
    }

    let has_tun_adapter = |kw: &str| -> bool {
        adapters.iter().any(|a| {
            a.name.to_ascii_lowercase().contains(kw) || a.desc.to_ascii_lowercase().contains(kw)
        })
    };

    if has_happ || !happ_ports.is_empty() {
        let name = if has_happ && !happ_ports.is_empty() {
            "Happ · xray".to_string()
        } else if has_happ {
            "Happ".to_string()
        } else {
            "xray".to_string()
        };
        let has_tun = has_tun_adapter("happ") || has_tun_adapter("wintun");
        let (endpoint, copy_target, badge) =
            format_ports_and_badge(&happ_ports, "Proxy", None, has_tun);
        out.push(ProxyTunnel {
            name,
            endpoint,
            copy_target,
            badge,
        });
    }

    for (name, ports, default_badge, extra_tag) in detected {
        let low = name.to_ascii_lowercase();
        let has_tun = has_tun_adapter(&low)
            || (low.contains("tailscale") && has_tun_adapter("tailscale"))
            || (low.contains("sing-box") && has_tun_adapter("sing-tun"));
        let (mut endpoint, copy_target, badge) =
            format_ports_and_badge(&ports, default_badge, extra_tag, has_tun);
        if low.contains("tailscale")
            && ports.is_empty()
            && let Some(ts_ad) = adapters.iter().find(|a| {
                a.name.to_ascii_lowercase().contains("tailscale")
                    || a.desc.to_ascii_lowercase().contains("tailscale")
            })
        {
            endpoint = format!("{} · WireGuard", ts_ad.ipv4);
        }
        out.push(ProxyTunnel {
            name,
            endpoint,
            copy_target,
            badge,
        });
    }

    if let Some(sys_proxy) = query_windows_system_proxy() {
        let badge = if sys_proxy.to_ascii_lowercase().contains("socks") {
            "SOCKS5 · WinINet"
        } else {
            "HTTP · WinINet"
        };
        out.push(ProxyTunnel {
            name: "Системный прокси".to_string(),
            copy_target: sys_proxy.clone(),
            endpoint: sys_proxy,
            badge: badge.to_string(),
        });
    }

    out
}

/// Returns `(display_name, fallback_badge, protocol_prefix_tag)`.
fn match_known_proxy_exe(exe: &str) -> Option<(&'static str, &'static str, Option<&'static str>)> {
    if exe.starts_with("sing-box") {
        Some(("sing-box", "Proxy", None))
    } else if exe.starts_with("v2ray") {
        Some(("v2ray", "Proxy", None))
    } else if exe.starts_with("mihomo") || exe.starts_with("clash") {
        Some(("Clash / Mihomo", "Proxy", None))
    } else if exe.starts_with("nekoray") || exe.starts_with("nekobox") {
        Some(("NekoBox", "Proxy", None))
    } else if exe.starts_with("hiddify") {
        Some(("Hiddify", "Proxy", None))
    } else if exe.starts_with("amnezia") {
        Some(("AmneziaVPN", "AmneziaWG · VPN", Some("AmneziaWG")))
    } else if exe == "proxifier.exe" {
        Some(("Proxifier", "Proxy", None))
    } else if exe.starts_with("tgwsproxy") {
        Some(("TgWsProxy", "MTProto · WS", Some("MTProto")))
    } else if exe.starts_with("mtproto")
        || exe.starts_with("mtproxy")
        || exe == "mtg.exe"
        || exe.starts_with("telemt")
    {
        Some(("MTProto Proxy", "MTProto", Some("MTProto")))
    } else if exe == "wireguard.exe" {
        Some(("WireGuard", "WireGuard · VPN", Some("WireGuard")))
    } else if exe == "openvpn.exe" {
        Some(("OpenVPN", "OpenVPN · VPN", Some("OpenVPN")))
    } else if exe == "tailscaled.exe" {
        Some(("Tailscale", "WireGuard · VPN", Some("WireGuard")))
    } else if exe == "tor.exe" {
        Some(("Tor", "SOCKS5 · Tor", Some("Tor")))
    } else if exe.starts_with("ss-local") || exe.starts_with("sslocal") {
        Some(("Shadowsocks", "SS · SOCKS5", Some("SS")))
    } else if exe.starts_with("hysteria") {
        Some(("Hysteria2", "QUIC · Proxy", Some("Hysteria2")))
    } else if exe.starts_with("ciadpi") || exe.starts_with("byedpi") {
        Some(("ByeDPI", "SOCKS5 · DPI", Some("DPI")))
    } else if exe == "goodbyedpi.exe" || exe == "winws.exe" || exe == "winws2.exe" {
        Some(("Zapret / DPI", "DPI Bypass", Some("DPI")))
    } else {
        None
    }
}

fn query_tcp_listeners_by_pid() -> HashMap<u32, Vec<(String, u16)>> {
    let mut map: HashMap<u32, Vec<(String, u16)>> = HashMap::new();
    let mut size = 0u32;
    unsafe {
        let ret = GetExtendedTcpTable(
            None,
            &mut size,
            false,
            AF_INET.0 as u32,
            TCP_TABLE_OWNER_PID_LISTENER,
            0,
        );
        if ret != ERROR_INSUFFICIENT_BUFFER.0 || size == 0 {
            return map;
        }
        let mut buf = vec![0u8; size as usize];
        if GetExtendedTcpTable(
            Some(buf.as_mut_ptr() as *mut _),
            &mut size,
            false,
            AF_INET.0 as u32,
            TCP_TABLE_OWNER_PID_LISTENER,
            0,
        ) != 0
        {
            return map;
        }
        let table = &*(buf.as_ptr() as *const MIB_TCPTABLE_OWNER_PID);
        let cnt = table.dwNumEntries as usize;
        let rows = std::slice::from_raw_parts(table.table.as_ptr(), cnt);
        for row in rows {
            let port = u16::from_be((row.dwLocalPort & 0xFFFF) as u16);
            if port == 0 {
                continue;
            }
            let ip_bytes = row.dwLocalAddr.to_ne_bytes();
            let ip = format!("{}.{}.{}.{}", ip_bytes[0], ip_bytes[1], ip_bytes[2], ip_bytes[3]);
            map.entry(row.dwOwningPid)
                .or_default()
                .push((ip, port));
        }
    }
    map
}

fn query_windows_system_proxy() -> Option<String> {
    let subkey = windows::core::w!(r"Software\Microsoft\Windows\CurrentVersion\Internet Settings");
    let mut enabled: u32 = 0;
    let mut len = std::mem::size_of::<u32>() as u32;
    unsafe {
        let r = RegGetValueW(
            HKEY_CURRENT_USER,
            subkey,
            windows::core::w!("ProxyEnable"),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut enabled as *mut u32 as *mut _),
            Some(&mut len),
        );
        if r.is_err() || enabled == 0 {
            return None;
        }
        let mut buf = [0u16; 256];
        let mut blen = (buf.len() * 2) as u32;
        let r2 = RegGetValueW(
            HKEY_CURRENT_USER,
            subkey,
            windows::core::w!("ProxyServer"),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr() as *mut _),
            Some(&mut blen),
        );
        if r2.is_err() || blen < 2 {
            return None;
        }
        let chars = (blen as usize / 2).saturating_sub(1);
        let s = String::from_utf16_lossy(&buf[..chars]).trim().to_string();
        if s.is_empty() { None } else { Some(s) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxy_matcher_recognizes_common_proxy_and_vpn_apps() {
        assert_eq!(match_known_proxy_exe("sing-box.exe"), Some(("sing-box", "Proxy", None)));
        assert_eq!(
            match_known_proxy_exe("amneziavpn.exe"),
            Some(("AmneziaVPN", "AmneziaWG · VPN", Some("AmneziaWG")))
        );
        assert_eq!(match_known_proxy_exe("proxifier.exe"), Some(("Proxifier", "Proxy", None)));
        assert_eq!(
            match_known_proxy_exe("tgwsproxy_windows.exe"),
            Some(("TgWsProxy", "MTProto · WS", Some("MTProto")))
        );
        assert_eq!(
            match_known_proxy_exe("tailscaled.exe"),
            Some(("Tailscale", "WireGuard · VPN", Some("WireGuard")))
        );
        assert_eq!(match_known_proxy_exe("notepad.exe"), None);
    }
}
