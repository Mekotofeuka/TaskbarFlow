use crate::config::Config;
use crate::flyout_canvas::{FlyoutRenderer, FontKind, TextAlign};
use crate::win32_api;
use std::collections::HashMap;
use std::ffi::c_void;
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, WPARAM};
use windows::Win32::System::Diagnostics::Debug::ReadProcessMemory;
use windows::Win32::System::Memory::{
    MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAllocEx, VirtualFreeEx,
};
use windows::Win32::System::ProcessStatus::GetModuleFileNameExW;
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_VM_OPERATION, PROCESS_VM_READ,
};
use windows::Win32::UI::Controls::{TB_BUTTONCOUNT, TB_GETBUTTON, TB_GETBUTTONTEXTW};
use windows::Win32::UI::Shell::NIN_SELECT;
use windows::Win32::UI::WindowsAndMessaging::{
    ASFW_ANY, AllowSetForegroundWindow, CopyIcon, DestroyIcon, FindWindowW, GCLP_HICON,
    GCLP_HICONSM, GetClassLongPtrW, GetWindowThreadProcessId, HICON, PostMessageW,
    SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_CONTEXTMENU, WM_GETICON, WM_LBUTTONDBLCLK,
    WM_LBUTTONDOWN, WM_LBUTTONUP, WM_RBUTTONDOWN, WM_RBUTTONUP,
};
use windows::core::PCWSTR;

const COLS: i32 = 4;
const TILE_SIZE: i32 = 42;
const TILE_GAP: i32 = 8;
const PAD: i32 = 14;
const FOOTER_H: i32 = 24;

#[derive(Debug)]
pub struct OverflowIcon {
    pub owner_hwnd: HWND,
    pub uid: u32,
    pub callback_msg: u32,
    pub version: u32,
    pub tooltip: String,
    pub exe_path: String,
    /// Raw handle reported by explorer's TRAYDATA (used only for change detection, never drawn directly).
    raw_hicon: u64,
    /// Process-owned copy via `CopyIcon` so dynamic apps (Proxifier, Telegram) recycling their HICON
    /// never corrupt or swap icons across processes.
    pub hicon: HICON,
}

impl Drop for OverflowIcon {
    fn drop(&mut self) {
        if !self.hicon.is_invalid() {
            // SAFETY: `self.hicon` is uniquely owned by this struct (created via `CopyIcon`).
            unsafe {
                let _ = DestroyIcon(self.hicon);
            }
            self.hicon = HICON::default();
        }
    }
}

pub struct TrayOverflowState {
    pub icons: Vec<OverflowIcon>,
    pub hover_idx: Option<usize>,
}

impl TrayOverflowState {
    pub fn refresh_new() -> Self {
        Self {
            icons: read_overflow_icons(None),
            hover_idx: None,
        }
    }

    /// Re-reads the live hidden tray toolbar and updates icons in place.
    /// Removes exited apps immediately (e.g. after right-click -> Close) and refreshes changed icons
    /// without flickering to stale/recycled foreign HICONs. Returns `true` if anything changed.
    pub fn refresh_live(&mut self) -> bool {
        let old_sig: Vec<(isize, u32, u64, String)> = self
            .icons
            .iter()
            .map(|ic| (ic.owner_hwnd.0 as isize, ic.uid, ic.raw_hicon, ic.tooltip.clone()))
            .collect();

        // Preserve existing owned HICON copies indexed by `(owner_hwnd, uid)` so unchanged or
        // mid-NIM_MODIFY icons never flicker to a wrong or fallback `.exe` icon.
        let mut prev_map: HashMap<(isize, u32), (u64, HICON)> =
            HashMap::with_capacity(self.icons.len());
        for ic in &mut self.icons {
            let owned = std::mem::take(&mut ic.hicon);
            prev_map.insert((ic.owner_hwnd.0 as isize, ic.uid), (ic.raw_hicon, owned));
        }

        let fresh = read_overflow_icons(Some(&mut prev_map));
        // Destroy any leftover owned HICONs belonging to icons that exited.
        for (_, (_, h)) in prev_map {
            if !h.is_invalid() {
                unsafe {
                    let _ = DestroyIcon(h);
                }
            }
        }

        let new_sig: Vec<(isize, u32, u64, String)> = fresh
            .iter()
            .map(|ic| (ic.owner_hwnd.0 as isize, ic.uid, ic.raw_hicon, ic.tooltip.clone()))
            .collect();
        let changed = old_sig != new_sig;
        self.icons = fresh;
        if let Some(hi) = self.hover_idx
            && hi >= self.icons.len()
        {
            self.hover_idx = None;
        }
        changed
    }

    pub fn prewarm_icons(&self, r: &mut FlyoutRenderer) {
        let mut batch: Vec<(String, u32)> = Vec::new();
        for icon in &self.icons {
            if icon.hicon.is_invalid() && !icon.exe_path.is_empty() {
                batch.push((icon.exe_path.clone(), 22));
            }
        }
        if !batch.is_empty() {
            r.prewarm_icons(batch);
        }
    }

    pub fn desired_size(&self) -> (i32, i32) {
        let count = self.icons.len().max(1) as i32;
        let cols = count.clamp(2, COLS);
        let rows = (count + cols - 1) / cols;
        let w = PAD * 2 + cols * TILE_SIZE + (cols - 1).max(0) * TILE_GAP;
        let h = PAD * 2 + rows * TILE_SIZE + (rows - 1).max(0) * TILE_GAP + FOOTER_H;
        (w.max(196), h.clamp(100, 420))
    }

    pub fn render(&self, r: &mut FlyoutRenderer, cfg: &Config, w: i32, h: i32) {
        let pal = r.palette(cfg);
        let ru = cfg.ui_lang == "ru";
        let cols = (self.icons.len().max(1) as i32).clamp(2, COLS);

        if self.icons.is_empty() {
            r.draw_text(
                if ru { "Нет скрытых значков" } else { "No hidden icons" },
                12.0,
                12.0,
                (w - 24) as f32,
                (h - 24) as f32,
                FontKind::Sm,
                TextAlign::Center,
                pal.muted,
            );
            return;
        }

        for (i, icon) in self.icons.iter().enumerate() {
            let col = (i as i32) % cols;
            let row = (i as i32) / cols;
            let tx = (PAD + col * (TILE_SIZE + TILE_GAP)) as f32;
            let ty = (PAD + row * (TILE_SIZE + TILE_GAP)) as f32;
            let hov = self.hover_idx == Some(i);
            let tile_bg = if hov {
                pal.card_hover
            } else if pal.text.r < 0.5 {
                // Subtle cool tint on light glass so white monochrome tray icons (e.g. Telegram) stay crisp.
                crate::flyout_canvas::RgbaF::rgb(18, 28, 46, 0.08)
            } else {
                pal.card_bg
            };
            r.fill_rounded_rect(tx, ty, TILE_SIZE as f32, TILE_SIZE as f32, 12.0, tile_bg);
            r.stroke_rounded_rect(
                tx,
                ty,
                TILE_SIZE as f32,
                TILE_SIZE as f32,
                12.0,
                1.0,
                if hov { pal.accent } else { pal.border },
            );

            // Cap tray icon draw box to 22px centered inside 42x42 tile so 16px and 32px icons stay harmonious.
            let icon_box = 22.0f32;
            let icon_off = (TILE_SIZE as f32 - icon_box) * 0.5;
            let drew = if !icon.hicon.is_invalid() {
                r.draw_hicon(icon.hicon, tx + icon_off, ty + icon_off, icon_box)
            } else {
                false
            };
            if !drew && !icon.exe_path.is_empty() {
                let _ = r.draw_file_icon(&icon.exe_path, tx + icon_off, ty + icon_off, icon_box);
            } else if !drew {
                let initial = icon.tooltip.chars().next().unwrap_or('•').to_string();
                r.draw_text(&initial, tx, ty, TILE_SIZE as f32, TILE_SIZE as f32, FontKind::BodyBold, TextAlign::Center, pal.text);
            }
        }

        // Bottom tooltip caption
        let tip = self
            .hover_idx
            .and_then(|i| self.icons.get(i))
            .map(|ic| ic.tooltip.as_str())
            .filter(|t| !t.is_empty())
            .unwrap_or(if ru { "Скрытые значки" } else { "Hidden icons" });
        r.draw_text(
            tip,
            12.0,
            (h - FOOTER_H - 4) as f32,
            (w - 24) as f32,
            FOOTER_H as f32,
            FontKind::Xs,
            TextAlign::Center,
            pal.muted,
        );
    }

    pub fn on_mouse_move(&mut self, lx: i32, ly: i32) -> bool {
        let cols = (self.icons.len().max(1) as i32).clamp(2, COLS);
        let mut found = None;
        for i in 0..self.icons.len() {
            let col = (i as i32) % cols;
            let row = (i as i32) / cols;
            let tx = PAD + col * (TILE_SIZE + TILE_GAP);
            let ty = PAD + row * (TILE_SIZE + TILE_GAP);
            if lx >= tx && lx <= tx + TILE_SIZE && ly >= ty && ly <= ty + TILE_SIZE {
                found = Some(i);
                break;
            }
        }
        let changed = found != self.hover_idx;
        self.hover_idx = found;
        changed
    }

    pub fn on_click(&mut self, lx: i32, ly: i32, screen_x: i32, screen_y: i32, right: bool, dbl: bool) -> bool {
        self.on_mouse_move(lx, ly);
        let Some(i) = self.hover_idx else {
            return false;
        };
        let Some(icon) = self.icons.get(i) else {
            return false;
        };
        dispatch_overflow_icon(icon, screen_x, screen_y, right, dbl);
        true
    }
}

fn dispatch_overflow_icon(icon: &OverflowIcon, sx: i32, sy: i32, right: bool, dbl: bool) {
    if icon.owner_hwnd.is_invalid() || icon.callback_msg == 0 {
        return;
    }
    let packed_pt = (((sy as u16) as u32) << 16) | ((sx as u16) as u32);
    let packed_id = ((icon.uid as u16) as u32) << 16;
    let send = |msg_id: u32| {
        let (wp, lp) = if icon.version >= 4 {
            (
                WPARAM(packed_pt as usize),
                LPARAM((packed_id | (msg_id & 0xFFFF)) as isize),
            )
        } else {
            (WPARAM(icon.uid as usize), LPARAM(msg_id as isize))
        };
        unsafe {
            let _ = PostMessageW(Some(icon.owner_hwnd), icon.callback_msg, wp, lp);
        }
    };
    unsafe {
        let mut pid = 0u32;
        GetWindowThreadProcessId(icon.owner_hwnd, Some(&mut pid));
        if pid != 0 {
            let _ = AllowSetForegroundWindow(pid);
        }
        let _ = AllowSetForegroundWindow(ASFW_ANY);
    }
    if right {
        send(WM_RBUTTONDOWN);
        send(WM_RBUTTONUP);
        // WM_CONTEXTMENU is a v4-only notification that carries screen coordinates in WPARAM;
        // sending it with WPARAM=uid to a v4 app causes popup menus to spawn at (uid, 0).
        if icon.version >= 4 {
            send(WM_CONTEXTMENU);
        }
    } else if dbl {
        send(WM_LBUTTONDBLCLK);
        if icon.version >= 4 {
            send(WM_LBUTTONUP);
            send(NIN_SELECT);
        }
    } else {
        send(WM_LBUTTONDOWN);
        send(WM_LBUTTONUP);
        if icon.version >= 4 {
            send(NIN_SELECT);
        }
    }
}

#[repr(C)]
#[derive(Default)]
struct TbButton64 {
    i_bitmap: i32,
    id_command: i32,
    fs_state: u8,
    fs_style: u8,
    _pad: [u8; 6],
    dw_data: usize,
    i_string: isize,
}

#[repr(C)]
#[derive(Default)]
struct TrayData64 {
    hwnd: u64,
    uid: u32,
    callback_msg: u32,
    state_flags: u32,
    version: u32,
    hicon: u64,
}

type OwnedIconCache = HashMap<(isize, u32), (u64, HICON)>;

fn read_overflow_icons(
    mut reuse_owned: Option<&mut OwnedIconCache>,
) -> Vec<OverflowIcon> {
    let mut out = Vec::new();
    // SAFETY: Standard cross-process ToolbarWindow32 enumeration matching `tray_mirror.rs`.
    unsafe {
        let Ok(overflow) = FindWindowW(windows::core::w!("NotifyIconOverflowWindow"), PCWSTR::null()) else {
            return out;
        };
        if overflow.is_invalid() {
            return out;
        }
        let Some(tb) = win32_api::find_child_by_class(overflow, "ToolbarWindow32") else {
            return out;
        };
        let mut pid = 0u32;
        GetWindowThreadProcessId(tb, Some(&mut pid));
        if pid == 0 {
            return out;
        }
        let mut count_res = 0usize;
        if SendMessageTimeoutW(
            tb,
            TB_BUTTONCOUNT,
            WPARAM(0),
            LPARAM(0),
            SMTO_ABORTIFHUNG,
            400,
            Some(&mut count_res),
        )
        .0 == 0
            || count_res == 0
        {
            return out;
        }
        let count = count_res.min(48);

        let Ok(proc_h) = OpenProcess(PROCESS_VM_OPERATION | PROCESS_VM_READ, false, pid) else {
            return out;
        };
        let remote = VirtualAllocEx(proc_h, None, 1024, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE);
        if remote.is_null() {
            let _ = CloseHandle(proc_h);
            return out;
        }

        for i in 0..count {
            let mut ok_res = 0usize;
            if SendMessageTimeoutW(
                tb,
                TB_GETBUTTON,
                WPARAM(i),
                LPARAM(remote as isize),
                SMTO_ABORTIFHUNG,
                250,
                Some(&mut ok_res),
            )
            .0 == 0
                || ok_res == 0
            {
                continue;
            }
            let mut btn = TbButton64::default();
            if ReadProcessMemory(
                proc_h,
                remote,
                (&mut btn as *mut TbButton64) as *mut c_void,
                std::mem::size_of::<TbButton64>(),
                None,
            )
            .is_err()
            {
                continue;
            }
            // Skip hidden buttons (TBSTATE_HIDDEN = 0x08).
            if (btn.fs_state & 0x08) != 0 || btn.dw_data == 0 {
                continue;
            }
            let mut td = TrayData64::default();
            if ReadProcessMemory(
                proc_h,
                btn.dw_data as *const c_void,
                (&mut td as *mut TrayData64) as *mut c_void,
                std::mem::size_of::<TrayData64>(),
                None,
            )
            .is_err()
            {
                continue;
            }
            let owner = HWND(td.hwnd as usize as *mut c_void);
            if owner.is_invalid() || !win32_api::is_valid_window(owner) {
                continue;
            }
            let mut tooltip = String::new();
            let mut text_res = 0usize;
            if SendMessageTimeoutW(
                tb,
                TB_GETBUTTONTEXTW,
                WPARAM(btn.id_command as usize),
                LPARAM(remote as isize),
                SMTO_ABORTIFHUNG,
                200,
                Some(&mut text_res),
            )
            .0 != 0
                && text_res > 0
                && text_res < 256
            {
                let mut tbuf = [0u16; 256];
                if ReadProcessMemory(
                    proc_h,
                    remote,
                    tbuf.as_mut_ptr() as *mut c_void,
                    text_res * 2,
                    None,
                )
                .is_ok()
                {
                    tooltip = String::from_utf16_lossy(&tbuf[..text_res])
                        .trim_end_matches('\0')
                        .lines()
                        .next()
                        .unwrap_or("")
                        .trim()
                        .to_string();
                }
            }
            let exe_path = owner_exe_path(owner).unwrap_or_default();
            if tooltip.is_empty() && !exe_path.is_empty() {
                tooltip = std::path::Path::new(&exe_path)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_string();
            }
            let key = (owner.0 as isize, td.uid);
            let hicon = if let Some(prev_entry) = reuse_owned.as_mut().and_then(|m| m.remove(&key)) {
                let (prev_raw, prev_owned) = prev_entry;
                if prev_raw == td.hicon && !prev_owned.is_invalid() {
                    // Same raw HICON: reuse our already-cloned owned copy (zero flicker, zero GDI churn).
                    prev_owned
                } else {
                    // Icon changed (e.g. Proxifier/Telegram NIM_MODIFY): clone the new one; if transient
                    // race fails, keep previous valid owned copy instead of flashing wrong `.exe` icon.
                    let cloned = clone_owner_icon(owner, td.hicon);
                    if !cloned.is_invalid() {
                        if !prev_owned.is_invalid() {
                            let _ = DestroyIcon(prev_owned);
                        }
                        cloned
                    } else {
                        prev_owned
                    }
                }
            } else {
                clone_owner_icon(owner, td.hicon)
            };
            out.push(OverflowIcon {
                owner_hwnd: owner,
                uid: td.uid,
                callback_msg: td.callback_msg,
                version: td.version,
                tooltip,
                exe_path,
                raw_hicon: td.hicon,
                hicon,
            });
        }

        let _ = VirtualFreeEx(proc_h, remote, 0, MEM_RELEASE);
        let _ = CloseHandle(proc_h);
    }
    out
}

fn owner_exe_path(hwnd: HWND) -> Option<String> {
    unsafe {
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 {
            return None;
        }
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 320];
        let len = GetModuleFileNameExW(Some(h), None, &mut buf) as usize;
        let _ = CloseHandle(h);
        if len == 0 {
            None
        } else {
            Some(String::from_utf16_lossy(&buf[..len]))
        }
    }
}

/// Clones the icon via `CopyIcon` so this process owns an immutable copy that cannot be
/// destroyed or recycled into another app's icon when the owner updates its tray icon.
fn clone_owner_icon(owner: HWND, raw_hicon: u64) -> HICON {
    let try_copy = |h: HICON| -> HICON {
        if h.is_invalid() {
            return HICON::default();
        }
        // SAFETY: CopyIcon validates the handle and returns a process-owned duplicate or error.
        unsafe { CopyIcon(h).unwrap_or_default() }
    };

    let direct = try_copy(HICON(raw_hicon as usize as *mut c_void));
    if !direct.is_invalid() {
        return direct;
    }
    unsafe {
        let mut res = 0usize;
        if SendMessageTimeoutW(
            owner,
            WM_GETICON,
            WPARAM(1),
            LPARAM(0),
            SMTO_ABORTIFHUNG,
            100,
            Some(&mut res),
        )
        .0 != 0
            && res != 0
        {
            let c = try_copy(HICON(res as *mut c_void));
            if !c.is_invalid() {
                return c;
            }
        }
        let cls_ico = GetClassLongPtrW(owner, GCLP_HICON);
        if cls_ico != 0 {
            let c = try_copy(HICON(cls_ico as *mut c_void));
            if !c.is_invalid() {
                return c;
            }
        }
        let cls_sm = GetClassLongPtrW(owner, GCLP_HICONSM);
        if cls_sm != 0 {
            let c = try_copy(HICON(cls_sm as *mut c_void));
            if !c.is_invalid() {
                return c;
            }
        }
    }
    HICON::default()
}
