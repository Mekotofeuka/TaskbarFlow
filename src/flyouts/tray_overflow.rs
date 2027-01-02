use crate::config::Config;
use crate::flyout_canvas::{FlyoutRenderer, FontKind, TextAlign};
use crate::win32_api;
use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicI32, AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HLOCAL, HWND, LPARAM, LocalFree, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAK, DwmSetWindowAttribute};
use windows::Win32::Graphics::Gdi::ClientToScreen;
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows::Win32::System::Com::{
    CLSCTX_LOCAL_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::Win32::System::Diagnostics::Debug::ReadProcessMemory;
use windows::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_ALL_ACCESS, MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, MapViewOfFile,
    PAGE_READWRITE, VirtualAllocEx, VirtualFreeEx,
};
use windows::Win32::System::ProcessStatus::GetModuleFileNameExW;
use windows::Win32::System::SystemInformation::GetTickCount64;
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_VM_OPERATION, PROCESS_VM_READ,
};
use windows::Win32::UI::Controls::{TB_BUTTONCOUNT, TB_GETBUTTON, TB_GETBUTTONTEXTW, TB_GETITEMRECT};
use windows::Win32::UI::Shell::NIN_SELECT;
use windows::Win32::UI::WindowsAndMessaging::{
    ASFW_ANY, AllowSetForegroundWindow, CopyIcon, DestroyIcon, EnumChildWindows, FindWindowW,
    GCLP_HICON, GCLP_HICONSM, GWL_EXSTYLE, GetClassLongPtrW, GetWindowLongPtrW,
    GetWindowThreadProcessId, HICON, PostMessageW, SMTO_ABORTIFHUNG, SendMessageCallbackW,
    SendMessageTimeoutW, SetWindowLongPtrW, WM_CONTEXTMENU, WM_GETICON, WM_LBUTTONDBLCLK,
    WM_LBUTTONDOWN, WM_LBUTTONUP, WM_NULL, WM_RBUTTONDOWN, WM_RBUTTONUP, WS_EX_TRANSPARENT,
};
use windows::core::{BOOL, GUID, HRESULT, Interface, PCWSTR, PWSTR};

const COLS: i32 = 4;
const TILE_SIZE: i32 = 42;
const TILE_GAP: i32 = 8;
const PAD: i32 = 14;
const FOOTER_H: i32 = 24;

#[derive(Debug, Clone)]
pub struct LiveTrayIconInfo {
    pub owner_hwnd: HWND,
    pub uid: u32,
    pub callback_msg: u32,
    pub version: u32,
    pub tooltip: String,
    pub exe_path: String,
    pub rect: RECT,
}

#[derive(Debug, Clone)]
pub enum TrayOverflowAction {
    None,
    Capture,
    Redraw,
    Close,
    Promoted,
    RestoreHiddenWindow(isize),
    RestoreAllHidden,
    HiddenWindowMenu {
        hwnd: isize,
        title: String,
        total_hidden: usize,
        sx: i32,
        sy: i32,
    },
    ContextMenu {
        title: String,
        owner_hwnd: isize,
        uid: u32,
        callback_msg: u32,
        version: u32,
        exe_path: String,
        sx: i32,
        sy: i32,
    },
}

#[derive(Debug)]
pub struct HiddenTrayEntry {
    pub hwnd: isize,
    pub title: String,
    pub exe_path: String,
    pub hicon: HICON,
}

impl Drop for HiddenTrayEntry {
    fn drop(&mut self) {
        if !self.hicon.is_invalid() {
            unsafe {
                let _ = DestroyIcon(self.hicon);
            }
            self.hicon = HICON::default();
        }
    }
}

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
            unsafe {
                let _ = DestroyIcon(self.hicon);
            }
            self.hicon = HICON::default();
        }
    }
}

const HIDDEN_HEADER_H: i32 = 26;
const HIDDEN_SEP_GAP: i32 = 12;

pub struct TrayOverflowState {
    pub icons: Vec<OverflowIcon>,
    pub hidden_windows: Vec<HiddenTrayEntry>,
    pub hover_idx: Option<usize>,
    pub hover_hidden_idx: Option<usize>,
    pub hover_restore_all: bool,
    pub drag_idx: Option<usize>,
    pub drag_start_sx: i32,
    pub drag_start_sy: i32,
    pub drag_active: bool,
}

fn load_hidden_entries(mut prev: Option<&mut HashMap<isize, HICON>>) -> Vec<HiddenTrayEntry> {
    let list = crate::tray_minimize::list_hidden_windows();
    let mut out = Vec::with_capacity(list.len());
    for info in list {
        let hicon = prev
            .as_deref_mut()
            .and_then(|m| m.remove(&info.hwnd))
            .filter(|h| !h.is_invalid())
            .unwrap_or_else(|| {
                crate::tray_minimize::extract_window_icon_copy(
                    HWND(info.hwnd as *mut c_void),
                    &info.exe_path,
                )
            });
        out.push(HiddenTrayEntry {
            hwnd: info.hwnd,
            title: info.title,
            exe_path: info.exe_path,
            hicon,
        });
    }
    out
}

impl TrayOverflowState {
    pub fn refresh_new() -> Self {
        Self {
            icons: read_overflow_icons(None),
            hidden_windows: load_hidden_entries(None),
            hover_idx: None,
            hover_hidden_idx: None,
            hover_restore_all: false,
            drag_idx: None,
            drag_start_sx: 0,
            drag_start_sy: 0,
            drag_active: false,
        }
    }

    pub fn refresh_live(&mut self) -> bool {
        let old_sig: Vec<(isize, u32, u64, String)> = self
            .icons
            .iter()
            .map(|ic| (ic.owner_hwnd.0 as isize, ic.uid, ic.raw_hicon, ic.tooltip.clone()))
            .collect();
        let old_hidden_sig: Vec<(isize, String)> = self
            .hidden_windows
            .iter()
            .map(|h| (h.hwnd, h.title.clone()))
            .collect();

        let mut prev_map: HashMap<(isize, u32), (u64, HICON)> =
            HashMap::with_capacity(self.icons.len());
        for ic in &mut self.icons {
            let owned = std::mem::take(&mut ic.hicon);
            prev_map.insert((ic.owner_hwnd.0 as isize, ic.uid), (ic.raw_hicon, owned));
        }

        let mut prev_hidden_icons: HashMap<isize, HICON> =
            HashMap::with_capacity(self.hidden_windows.len());
        for h in &mut self.hidden_windows {
            let owned = std::mem::take(&mut h.hicon);
            prev_hidden_icons.insert(h.hwnd, owned);
        }

        let fresh = read_overflow_icons(Some(&mut prev_map));
        for (_, (_, h)) in prev_map {
            if !h.is_invalid() {
                unsafe {
                    let _ = DestroyIcon(h);
                }
            }
        }

        let fresh_hidden = load_hidden_entries(Some(&mut prev_hidden_icons));
        for (_, h) in prev_hidden_icons {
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
        let new_hidden_sig: Vec<(isize, String)> = fresh_hidden
            .iter()
            .map(|h| (h.hwnd, h.title.clone()))
            .collect();
        let changed = old_sig != new_sig || old_hidden_sig != new_hidden_sig;
        self.icons = fresh;
        self.hidden_windows = fresh_hidden;
        if let Some(hi) = self.hover_idx
            && hi >= self.icons.len()
        {
            self.hover_idx = None;
        }
        if let Some(hhi) = self.hover_hidden_idx
            && hhi >= self.hidden_windows.len()
        {
            self.hover_hidden_idx = None;
        }
        if self.hidden_windows.is_empty() {
            self.hover_restore_all = false;
        }
        if let Some(di) = self.drag_idx
            && di >= self.icons.len()
        {
            self.drag_idx = None;
            self.drag_active = false;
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
        for hw in &self.hidden_windows {
            if hw.hicon.is_invalid() && !hw.exe_path.is_empty() {
                batch.push((hw.exe_path.clone(), 22));
            }
        }
        if !batch.is_empty() {
            r.prewarm_icons(batch);
        }
    }

    fn layout_metrics(&self) -> (i32, i32, i32, i32) {
        let native_count = self.icons.len() as i32;
        let hidden_count = self.hidden_windows.len() as i32;
        let max_section = native_count.max(hidden_count).max(1);
        let cols = if hidden_count > 0 {
            max_section.clamp(3, COLS)
        } else {
            max_section.clamp(2, COLS)
        };
        let native_rows = if native_count > 0 {
            (native_count + cols - 1) / cols
        } else {
            0
        };
        let hidden_rows = if hidden_count > 0 {
            (hidden_count + cols - 1) / cols
        } else {
            0
        };
        let hidden_header_y = if native_rows > 0 {
            PAD + native_rows * TILE_SIZE + (native_rows - 1).max(0) * TILE_GAP + HIDDEN_SEP_GAP
        } else {
            PAD
        };
        (cols, native_rows, hidden_rows, hidden_header_y)
    }

    fn restore_all_pill_rect(&self, w: i32, header_y: i32) -> (i32, i32, i32, i32) {
        let pill_w = 78;
        let pill_h = 20;
        (w - PAD - pill_w, header_y + 1, pill_w, pill_h)
    }

    pub fn desired_size(&self) -> (i32, i32) {
        let (cols, native_rows, hidden_rows, hidden_header_y) = self.layout_metrics();
        let w = PAD * 2 + cols * TILE_SIZE + (cols - 1).max(0) * TILE_GAP;
        let content_h = if hidden_rows > 0 {
            let tiles_y = hidden_header_y + HIDDEN_HEADER_H;
            tiles_y + hidden_rows * TILE_SIZE + (hidden_rows - 1).max(0) * TILE_GAP + PAD + FOOTER_H
        } else {
            let rows = native_rows.max(1);
            PAD * 2 + rows * TILE_SIZE + (rows - 1).max(0) * TILE_GAP + FOOTER_H
        };
        let min_w = if hidden_rows > 0 { 228 } else { 204 };
        (w.max(min_w), content_h.clamp(100, 520))
    }

    pub fn render(&self, r: &mut FlyoutRenderer, cfg: &Config, w: i32, h: i32) {
        let pal = r.palette(cfg);
        let ru = cfg.ui_lang == "ru";
        let (cols, native_rows, hidden_rows, hidden_header_y) = self.layout_metrics();

        if self.icons.is_empty() && self.hidden_windows.is_empty() {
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
            let dragging = self.drag_active && self.drag_idx == Some(i);
            let tile_bg = if dragging {
                pal.accent_soft
            } else if hov {
                pal.card_hover
            } else if pal.text.r < 0.5 {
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
                if dragging { 1.6 } else { 1.0 },
                if hov || dragging { pal.accent } else { pal.border },
            );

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
                r.draw_text(
                    &initial,
                    tx,
                    ty,
                    TILE_SIZE as f32,
                    TILE_SIZE as f32,
                    FontKind::BodyBold,
                    TextAlign::Center,
                    pal.text,
                );
            }
        }

        if hidden_rows > 0 {
            if native_rows > 0 {
                let sep_y = (hidden_header_y - HIDDEN_SEP_GAP / 2) as f32;
                r.draw_line(
                    PAD as f32,
                    sep_y,
                    (w - PAD) as f32,
                    sep_y,
                    1.0,
                    pal.border,
                );
            }
            let (px, py, pw, ph) = self.restore_all_pill_rect(w, hidden_header_y);
            r.draw_text(
                if ru { "Свёрнутые окна" } else { "Minimized windows" },
                PAD as f32,
                hidden_header_y as f32,
                (px - PAD - 6).max(60) as f32,
                22.0,
                FontKind::Xs,
                TextAlign::Left,
                pal.muted,
            );
            let pill_bg = if self.hover_restore_all {
                pal.accent_soft
            } else {
                pal.card_bg
            };
            r.fill_rounded_rect(px as f32, py as f32, pw as f32, ph as f32, 7.0, pill_bg);
            r.stroke_rounded_rect(
                px as f32,
                py as f32,
                pw as f32,
                ph as f32,
                7.0,
                1.0,
                if self.hover_restore_all {
                    pal.accent
                } else {
                    pal.border
                },
            );
            r.draw_text(
                if ru { "Вернуть все" } else { "Restore all" },
                px as f32,
                py as f32,
                pw as f32,
                ph as f32,
                FontKind::Xs,
                TextAlign::Center,
                if self.hover_restore_all {
                    pal.accent
                } else {
                    pal.text
                },
            );

            let tiles_y = hidden_header_y + HIDDEN_HEADER_H;
            for (i, hw) in self.hidden_windows.iter().enumerate() {
                let col = (i as i32) % cols;
                let row = (i as i32) / cols;
                let tx = (PAD + col * (TILE_SIZE + TILE_GAP)) as f32;
                let ty = (tiles_y + row * (TILE_SIZE + TILE_GAP)) as f32;
                let hov = self.hover_hidden_idx == Some(i);
                let tile_bg = if hov {
                    pal.card_hover
                } else if pal.text.r < 0.5 {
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

                let icon_box = 22.0f32;
                let icon_off = (TILE_SIZE as f32 - icon_box) * 0.5;
                let drew = if !hw.hicon.is_invalid() {
                    r.draw_hicon(hw.hicon, tx + icon_off, ty + icon_off, icon_box)
                } else {
                    false
                };
                if !drew && !hw.exe_path.is_empty() {
                    let _ = r.draw_file_icon(&hw.exe_path, tx + icon_off, ty + icon_off, icon_box);
                } else if !drew {
                    let initial = hw.title.chars().next().unwrap_or('•').to_string();
                    r.draw_text(
                        &initial,
                        tx,
                        ty,
                        TILE_SIZE as f32,
                        TILE_SIZE as f32,
                        FontKind::BodyBold,
                        TextAlign::Center,
                        pal.text,
                    );
                }
                // Subtle accent corner dot visually marks a minimized window vs native tray icons.
                r.fill_circle(tx + TILE_SIZE as f32 - 7.5, ty + 7.5, 2.5, pal.accent);
            }
        }

        let tip = if self.drag_active {
            Some(if ru {
                "Отпустите над панелью задач, чтобы закрепить в трее"
            } else {
                "Drop on taskbar to pin to tray"
            })
        } else if self.hover_restore_all {
            Some(if ru {
                "Вернуть все свёрнутые окна на панель задач"
            } else {
                "Restore all minimized windows to taskbar"
            })
        } else if let Some(hhi) = self.hover_hidden_idx {
            self.hidden_windows
                .get(hhi)
                .map(|hw| hw.title.as_str())
                .filter(|t| !t.is_empty())
        } else {
            self.hover_idx
                .and_then(|i| self.icons.get(i))
                .map(|ic| ic.tooltip.as_str())
                .filter(|t| !t.is_empty())
        };
        if let Some(tip_text) = tip {
            r.draw_text(
                tip_text,
                10.0,
                (h - FOOTER_H - 4) as f32,
                (w - 20) as f32,
                FOOTER_H as f32,
                FontKind::Xs,
                TextAlign::Center,
                if self.drag_active { pal.accent } else { pal.muted },
            );
        }
    }

    pub fn on_mouse_move(&mut self, lx: i32, ly: i32, sx: i32, sy: i32) -> bool {
        if self.drag_idx.is_some() {
            let moved_far = (sx - self.drag_start_sx).abs() > 7 || (sy - self.drag_start_sy).abs() > 7;
            if moved_far && !self.drag_active {
                self.drag_active = true;
                return true;
            }
        }
        let (cols, _native_rows, hidden_rows, hidden_header_y) = self.layout_metrics();
        let (w, _) = self.desired_size();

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

        let mut found_hidden = None;
        let mut found_restore_all = false;
        if hidden_rows > 0 {
            let (px, py, pw, ph) = self.restore_all_pill_rect(w, hidden_header_y);
            if lx >= px && lx <= px + pw && ly >= py && ly <= py + ph {
                found_restore_all = true;
            } else {
                let tiles_y = hidden_header_y + HIDDEN_HEADER_H;
                for i in 0..self.hidden_windows.len() {
                    let col = (i as i32) % cols;
                    let row = (i as i32) / cols;
                    let tx = PAD + col * (TILE_SIZE + TILE_GAP);
                    let ty = tiles_y + row * (TILE_SIZE + TILE_GAP);
                    if lx >= tx && lx <= tx + TILE_SIZE && ly >= ty && ly <= ty + TILE_SIZE {
                        found_hidden = Some(i);
                        break;
                    }
                }
            }
        }

        let changed = found != self.hover_idx
            || found_hidden != self.hover_hidden_idx
            || found_restore_all != self.hover_restore_all;
        self.hover_idx = found;
        self.hover_hidden_idx = found_hidden;
        self.hover_restore_all = found_restore_all;
        changed
    }

    #[allow(clippy::too_many_arguments)]
    pub fn on_mouse_down(
        &mut self,
        lx: i32,
        ly: i32,
        screen_x: i32,
        screen_y: i32,
        right: bool,
        dbl: bool,
        shift: bool,
    ) -> TrayOverflowAction {
        self.on_mouse_move(lx, ly, screen_x, screen_y);
        if self.hover_restore_all && !right {
            return TrayOverflowAction::RestoreAllHidden;
        }
        if let Some(hhi) = self.hover_hidden_idx
            && let Some(hw) = self.hidden_windows.get(hhi)
        {
            if right {
                return TrayOverflowAction::HiddenWindowMenu {
                    hwnd: hw.hwnd,
                    title: hw.title.clone(),
                    total_hidden: self.hidden_windows.len(),
                    sx: screen_x,
                    sy: screen_y,
                };
            }
            return TrayOverflowAction::RestoreHiddenWindow(hw.hwnd);
        }
        let Some(i) = self.hover_idx else {
            return TrayOverflowAction::None;
        };
        let Some(icon) = self.icons.get(i) else {
            return TrayOverflowAction::None;
        };
        if right {
            if shift {
                dispatch_overflow_icon(icon, screen_x, screen_y, true, false);
                return TrayOverflowAction::None;
            }
            return TrayOverflowAction::ContextMenu {
                title: icon.tooltip.clone(),
                owner_hwnd: icon.owner_hwnd.0 as isize,
                uid: icon.uid,
                callback_msg: icon.callback_msg,
                version: icon.version,
                exe_path: icon.exe_path.clone(),
                sx: screen_x,
                sy: screen_y,
            };
        }
        if dbl {
            dispatch_overflow_icon(icon, screen_x, screen_y, false, true);
            return TrayOverflowAction::Close;
        }
        self.drag_idx = Some(i);
        self.drag_start_sx = screen_x;
        self.drag_start_sy = screen_y;
        self.drag_active = false;
        TrayOverflowAction::Capture
    }

    pub fn on_mouse_up(
        &mut self,
        sx: i32,
        sy: i32,
        dropped_on_tray: bool,
        on_promoted: Option<Box<dyn FnOnce() + Send>>,
    ) -> TrayOverflowAction {
        let Some(idx) = self.drag_idx.take() else {
            return TrayOverflowAction::None;
        };
        let was_drag = std::mem::take(&mut self.drag_active);
        let Some(icon) = self.icons.get(idx) else {
            return TrayOverflowAction::Redraw;
        };
        if was_drag {
            if dropped_on_tray {
                set_tray_icon_promoted_async_with_callback(
                    icon.owner_hwnd,
                    icon.uid,
                    icon.exe_path.clone(),
                    true,
                    0,
                    on_promoted,
                );
                return TrayOverflowAction::Promoted;
            }
            return TrayOverflowAction::Redraw;
        }
        dispatch_overflow_icon(icon, sx, sy, false, false);
        TrayOverflowAction::Close
    }
}

#[allow(clippy::too_many_arguments)]
pub fn dispatch_tray_icon_raw(
    owner_hwnd: HWND,
    uid: u32,
    callback_msg: u32,
    version: u32,
    sx: i32,
    sy: i32,
    right: bool,
    dbl: bool,
) {
    if owner_hwnd.is_invalid() || callback_msg == 0 {
        return;
    }
    let packed_pt = (((sy as u16) as u32) << 16) | ((sx as u16) as u32);
    let packed_id = ((uid as u16) as u32) << 16;
    let send = |msg_id: u32| {
        let (wp, lp) = if version >= 4 {
            (
                WPARAM(packed_pt as usize),
                LPARAM((packed_id | (msg_id & 0xFFFF)) as isize),
            )
        } else {
            (WPARAM(uid as usize), LPARAM(msg_id as isize))
        };
        unsafe {
            let _ = PostMessageW(Some(owner_hwnd), callback_msg, wp, lp);
        }
    };
    unsafe {
        let mut pid = 0u32;
        GetWindowThreadProcessId(owner_hwnd, Some(&mut pid));
        if pid != 0 {
            let _ = AllowSetForegroundWindow(pid);
        }
        let _ = AllowSetForegroundWindow(ASFW_ANY);
    }
    if right {
        send(WM_RBUTTONDOWN);
        send(WM_RBUTTONUP);
        if version >= 4 {
            send(WM_CONTEXTMENU);
        }
    } else if dbl {
        send(WM_LBUTTONDBLCLK);
        if version >= 4 {
            send(WM_LBUTTONUP);
            send(NIN_SELECT);
        }
    } else {
        send(WM_LBUTTONDOWN);
        send(WM_LBUTTONUP);
        if version >= 4 {
            send(NIN_SELECT);
        }
    }
}

fn dispatch_overflow_icon(icon: &OverflowIcon, sx: i32, sy: i32, right: bool, dbl: bool) {
    dispatch_tray_icon_raw(
        icon.owner_hwnd,
        icon.uid,
        icon.callback_msg,
        icon.version,
        sx,
        sy,
        right,
        dbl,
    );
}

// ============================================================================
// Live Visible Tray Toolbar Query (eliminates stale slot / TaskMgr->Network bugs)
// ============================================================================

/// Enumerates ALL `ToolbarWindow32` descendants inside `TrayNotifyWnd` (both User Promoted under
/// `SysPager` and System Promoted direct child) so no icon is missed or double-counted.
pub fn find_all_tray_toolbars(notify: HWND) -> Vec<HWND> {
    struct Ctx {
        out: Vec<HWND>,
    }
    unsafe extern "system" fn cb(hwnd: HWND, lp: LPARAM) -> BOOL {
        let ctx = unsafe { &mut *(lp.0 as *mut Ctx) };
        if win32_api::get_class_name(hwnd) == "ToolbarWindow32" {
            ctx.out.push(hwnd);
        }
        BOOL(1)
    }
    let mut ctx = Ctx { out: Vec::new() };
    unsafe {
        let _ = EnumChildWindows(Some(notify), Some(cb), LPARAM(&mut ctx as *mut _ as isize));
    }
    ctx.out
}

/// Live-queries `TrayNotifyWnd`'s `ToolbarWindow32` controls at screen point `(sx, sy)` (<0.2ms).
/// Used to verify Volume/Network vs dynamic third-party icons (e.g. Task Manager) and to read
/// tooltips + drag targets without relying on potentially stale cached coordinates.
pub fn read_visible_tray_icon_at(sx: i32, sy: i32) -> Option<LiveTrayIconInfo> {
    let tray = unsafe { FindWindowW(windows::core::w!("Shell_TrayWnd"), PCWSTR::null()).ok()? };
    let notify = win32_api::find_child_by_class(tray, "TrayNotifyWnd")?;
    for tb in find_all_tray_toolbars(notify) {
        if let Some(info) = read_toolbar_icon_at_screen(tb, sx, sy) {
            return Some(info);
        }
    }
    None
}

fn read_toolbar_icon_at_screen(tb: HWND, sx: i32, sy: i32) -> Option<LiveTrayIconInfo> {
    unsafe {
        let mut pid = 0u32;
        GetWindowThreadProcessId(tb, Some(&mut pid));
        if pid == 0 {
            return None;
        }
        let mut count_res = 0usize;
        if SendMessageTimeoutW(
            tb,
            TB_BUTTONCOUNT,
            WPARAM(0),
            LPARAM(0),
            SMTO_ABORTIFHUNG,
            250,
            Some(&mut count_res),
        )
        .0 == 0
            || count_res == 0
        {
            return None;
        }
        let count = count_res.min(64);
        let proc_h = OpenProcess(PROCESS_VM_OPERATION | PROCESS_VM_READ, false, pid).ok()?;
        let remote = VirtualAllocEx(proc_h, None, 1024, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE);
        if remote.is_null() {
            let _ = CloseHandle(proc_h);
            return None;
        }

        let mut found = None;
        for i in 0..count {
            let mut ok_btn = 0usize;
            if SendMessageTimeoutW(
                tb,
                TB_GETBUTTON,
                WPARAM(i),
                LPARAM(remote as isize),
                SMTO_ABORTIFHUNG,
                150,
                Some(&mut ok_btn),
            )
            .0 == 0
                || ok_btn == 0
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
                || (btn.fs_state & 0x08) != 0
            {
                continue;
            }

            let mut ok_rc = 0usize;
            if SendMessageTimeoutW(
                tb,
                TB_GETITEMRECT,
                WPARAM(i),
                LPARAM(remote as isize),
                SMTO_ABORTIFHUNG,
                150,
                Some(&mut ok_rc),
            )
            .0 == 0
                || ok_rc == 0
            {
                continue;
            }
            let mut rc = RECT::default();
            if ReadProcessMemory(
                proc_h,
                remote,
                (&mut rc as *mut RECT) as *mut c_void,
                std::mem::size_of::<RECT>(),
                None,
            )
            .is_err()
                || rc.right <= rc.left
                || rc.bottom <= rc.top
            {
                continue;
            }
            let mut tl = POINT { x: rc.left, y: rc.top };
            let mut br = POINT { x: rc.right, y: rc.bottom };
            let _ = ClientToScreen(tb, &mut tl);
            let _ = ClientToScreen(tb, &mut br);
            let screen_rc = RECT {
                left: tl.x,
                top: tl.y,
                right: br.x,
                bottom: br.y,
            };
            if sx < screen_rc.left || sx >= screen_rc.right || sy < screen_rc.top || sy >= screen_rc.bottom {
                continue;
            }

            let mut td = TrayData64::default();
            if btn.dw_data != 0 {
                let _ = ReadProcessMemory(
                    proc_h,
                    btn.dw_data as *const c_void,
                    (&mut td as *mut TrayData64) as *mut c_void,
                    std::mem::size_of::<TrayData64>(),
                    None,
                );
            }

            let mut tooltip = String::new();
            let mut text_res = 0usize;
            if SendMessageTimeoutW(
                tb,
                TB_GETBUTTONTEXTW,
                WPARAM(btn.id_command as usize),
                LPARAM(remote as isize),
                SMTO_ABORTIFHUNG,
                150,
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
                        .to_string();
                }
            }
            let owner = HWND(td.hwnd as usize as *mut c_void);
            let exe_path = if !owner.is_invalid() {
                owner_exe_path(owner).unwrap_or_default()
            } else {
                String::new()
            };
            found = Some(LiveTrayIconInfo {
                owner_hwnd: owner,
                uid: td.uid,
                callback_msg: td.callback_msg,
                version: td.version,
                tooltip,
                exe_path,
                rect: screen_rc,
            });
            break;
        }

        let _ = VirtualFreeEx(proc_h, remote, 0, MEM_RELEASE);
        let _ = CloseHandle(proc_h);
        found
    }
}

// ============================================================================
// Windows 10 Native COM ITrayNotifyWin8::SetPreference (Promote / Demote Icon)
// ============================================================================

const CLSID_TRAY_NOTIFY: GUID = GUID::from_u128(0x25DEAD04_1EAC_4911_9E3A_AD0A4AB560FD);
const IID_ITRAY_NOTIFY_WIN8: GUID = GUID::from_u128(0xD133CE13_3537_48BA_93A7_AFCD5D2053B4);
const IID_INOTIFICATION_CB: GUID = GUID::from_u128(0xD782CCBA_AFB0_43F1_94DB_FDA3779EACCB);
const IID_IUNKNOWN: GUID = GUID::from_u128(0x00000000_0000_0000_C000_000000000046);

/// Exact 96-byte `NOTIFYITEM` layout verified against Windows 10 `ActXPrxy.dll` MIDL stub (`size=96`).
#[repr(C)]
#[derive(Clone, Copy)]
struct NotifyItemRaw {
    exe_name: PWSTR,
    icon_text: PWSTR,
    hicon: HICON,
    hwnd: HWND,
    preference: u32,
    uid: u32,
    guid_item: GUID,
    flags_a: u32,
    index_b: u32,
    callback_msg: u32,
    reserved_d: u32,
    reserved_e: u32,
    _pad1: u32,
    notification_id: PWSTR,
    reserved_f: u32,
    _pad2: u32,
}

#[repr(C)]
struct ITrayNotifyWin8Vtbl {
    query_interface: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    register_callback: unsafe extern "system" fn(*mut c_void, *mut c_void, *mut u32) -> HRESULT,
    unregister_callback: unsafe extern "system" fn(*mut c_void, u32) -> HRESULT,
    set_preference: unsafe extern "system" fn(*mut c_void, *const NotifyItemRaw) -> HRESULT,
    enable_auto_tray: unsafe extern "system" fn(*mut c_void, BOOL) -> HRESULT,
    do_action: unsafe extern "system" fn(*mut c_void, *const NotifyItemRaw, u32) -> HRESULT,
}

#[repr(C)]
struct ITrayNotifyWin8Raw {
    vtbl: *const ITrayNotifyWin8Vtbl,
}

#[repr(C)]
struct INotificationCbVtbl {
    query_interface: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    notify: unsafe extern "system" fn(*mut c_void, u32, *const NotifyItemRaw) -> HRESULT,
}

#[derive(Clone)]
struct CapturedNotifyItem {
    exe_name: String,
    icon_text: String,
    hwnd: HWND,
    uid: u32,
    guid_item: GUID,
    flags_a: u32,
    index_b: u32,
    callback_msg: u32,
    reserved_d: u32,
    reserved_e: u32,
    notification_id: String,
    reserved_f: u32,
}

#[repr(C)]
struct CaptureCbObject {
    vtbl: *const INotificationCbVtbl,
    ref_cnt: std::sync::atomic::AtomicU32,
    target_hwnd: isize,
    target_uid: u32,
    target_exe_low: String,
    matched: Mutex<Option<CapturedNotifyItem>>,
}

unsafe extern "system" fn cb_qi(
    this: *mut c_void,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    if ppv.is_null() || riid.is_null() {
        return HRESULT(-2147467261); // E_POINTER
    }
    let id = unsafe { *riid };
    if id == IID_IUNKNOWN || id == IID_INOTIFICATION_CB {
        unsafe {
            *ppv = this;
            cb_add_ref(this);
        }
        HRESULT(0)
    } else {
        unsafe { *ppv = std::ptr::null_mut() };
        HRESULT(-2147467262) // E_NOINTERFACE
    }
}

unsafe extern "system" fn cb_add_ref(this: *mut c_void) -> u32 {
    let obj = unsafe { &*(this as *const CaptureCbObject) };
    obj.ref_cnt.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1
}

unsafe extern "system" fn cb_release(this: *mut c_void) -> u32 {
    let obj = unsafe { &*(this as *const CaptureCbObject) };
    let prev = obj.ref_cnt.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    if prev == 1 {
        unsafe {
            drop(Box::from_raw(this as *mut CaptureCbObject));
        }
    }
    prev.saturating_sub(1)
}

unsafe extern "system" fn cb_notify(
    this: *mut c_void,
    _event: u32,
    item: *const NotifyItemRaw,
) -> HRESULT {
    if item.is_null() {
        return HRESULT(0);
    }
    let obj = unsafe { &*(this as *const CaptureCbObject) };
    let it = unsafe { &*item };
    let exe = unsafe { pwstr_to_string(it.exe_name) };
    let text = unsafe { pwstr_to_string(it.icon_text) };
    let exact_hwnd_uid = it.hwnd.0 as isize == obj.target_hwnd && it.uid == obj.target_uid;
    let exe_match = !obj.target_exe_low.is_empty() && exe.to_lowercase() == obj.target_exe_low;
    if (exact_hwnd_uid || exe_match)
        && let Ok(mut g) = obj.matched.lock()
    {
        let notification_id = unsafe { pwstr_to_string(it.notification_id) };
        let replace = g.is_none() || exact_hwnd_uid;
        if replace {
            *g = Some(CapturedNotifyItem {
                exe_name: exe,
                icon_text: text,
                hwnd: it.hwnd,
                uid: it.uid,
                guid_item: it.guid_item,
                flags_a: it.flags_a,
                index_b: it.index_b,
                callback_msg: it.callback_msg,
                reserved_d: it.reserved_d,
                reserved_e: it.reserved_e,
                notification_id,
                reserved_f: it.reserved_f,
            });
        }
    }
    HRESULT(0)
}

unsafe fn pwstr_to_string(p: PWSTR) -> String {
    if p.0.is_null() {
        return String::new();
    }
    unsafe { p.to_string().unwrap_or_default() }
}

static CB_VTBL: INotificationCbVtbl = INotificationCbVtbl {
    query_interface: cb_qi,
    add_ref: cb_add_ref,
    release: cb_release,
    notify: cb_notify,
};

const TRAY_PREF_MAGIC: u32 = 0x5446_5052; // "TFPR"
const TRAY_PREF_VERSION: u32 = 1;
const TRAY_PREF_SYNC_MAGIC: usize = 0x5446_5052; // "TFPR"
const OVERFLOW_SYNC_MAGIC: usize = 0x5446_4F56; // "TFOV"
const TRAY_PREF_MAPPING_NAME: PCWSTR = windows::core::w!("Local\\TaskbarFlow_TrayPref_v1");

#[repr(C)]
struct SharedTrayPrefCmd {
    magic: u32,
    version: u32,
    suppress_overflow: AtomicU32,
    seq: AtomicU32,
    done_seq: AtomicU32,
    result_hr: AtomicI32,
    heartbeat_tick: AtomicU64,
    owner_hwnd: u64,
    uid: u32,
    preference: u32,
    guid_data1: u32,
    guid_data2: u16,
    guid_data3: u16,
    guid_data4: [u8; 8],
    flags_a: u32,
    index_b: u32,
    callback_msg: u32,
    reserved_d: u32,
    reserved_e: u32,
    reserved_f: u32,
    exe_name: [u16; 260],
    icon_text: [u16; 260],
    notification_id: [u16; 128],
}

const _: () = assert!(std::mem::size_of::<SharedTrayPrefCmd>() == 1384);

struct TrayPrefShm {
    _mapping: HANDLE,
    view: *mut SharedTrayPrefCmd,
}

unsafe impl Send for TrayPrefShm {}
unsafe impl Sync for TrayPrefShm {}

static TRAY_PREF_SHM: OnceLock<TrayPrefShm> = OnceLock::new();
static TRAY_PREF_CALL_LOCK: Mutex<()> = Mutex::new(());

fn tray_pref_shm() -> Option<*mut SharedTrayPrefCmd> {
    let shm = TRAY_PREF_SHM.get_or_init(|| {
        let size = std::mem::size_of::<SharedTrayPrefCmd>() as u32;
        let mut sd = PSECURITY_DESCRIPTOR::default();
        let has_sd = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                windows::core::w!("D:(A;;GA;;;AU)"),
                SDDL_REVISION_1,
                &mut sd,
                None,
            )
            .is_ok()
        };
        let sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd.0,
            bInheritHandle: BOOL(0),
        };
        let mapping = unsafe {
            CreateFileMappingW(
                windows::Win32::Foundation::INVALID_HANDLE_VALUE,
                has_sd.then_some(&sa as *const SECURITY_ATTRIBUTES),
                PAGE_READWRITE,
                0,
                size,
                TRAY_PREF_MAPPING_NAME,
            )
            .unwrap_or_default()
        };
        if has_sd && !sd.0.is_null() {
            unsafe {
                let _ = LocalFree(Some(HLOCAL(sd.0)));
            }
        }
        if mapping.is_invalid() {
            return TrayPrefShm {
                _mapping: HANDLE::default(),
                view: std::ptr::null_mut(),
            };
        }
        let addr = unsafe { MapViewOfFile(mapping, FILE_MAP_ALL_ACCESS, 0, 0, size as usize) };
        if addr.Value.is_null() {
            unsafe {
                let _ = CloseHandle(mapping);
            }
            return TrayPrefShm {
                _mapping: HANDLE::default(),
                view: std::ptr::null_mut(),
            };
        }
        let ptr = addr.Value as *mut SharedTrayPrefCmd;
        unsafe {
            if (*ptr).magic != TRAY_PREF_MAGIC || (*ptr).version != TRAY_PREF_VERSION {
                std::ptr::write_bytes(ptr, 0, 1);
                (*ptr).magic = TRAY_PREF_MAGIC;
                (*ptr).version = TRAY_PREF_VERSION;
            }
            (*ptr).suppress_overflow.store(0, Ordering::Release);
            (*ptr).heartbeat_tick.store(GetTickCount64(), Ordering::Release);
        }
        TrayPrefShm {
            _mapping: mapping,
            view: ptr,
        }
    });
    (!shm.view.is_null()).then_some(shm.view)
}

/// Refreshes the liveness heartbeat read by `TaskbarFlowHook.dll` for `NotifyIconOverflowWindow` suppression.
pub fn pulse_overflow_heartbeat() {
    if let Some(ptr) = tray_pref_shm() {
        let now = unsafe { GetTickCount64() };
        unsafe { (*ptr).heartbeat_tick.store(now, Ordering::Release) };
    }
}

/// Pings `NotifyIconOverflowWindow` so a newly attached `TaskbarFlowHook.dll` applies cloak immediately
/// on startup or after an Explorer restart (no-op when overflow suppression is disabled).
pub fn resync_native_overflow_cloak() {
    if crate::os_compat::is_win11_xaml_cached() {
        return;
    }
    let Some(ptr) = tray_pref_shm() else {
        return;
    };
    if unsafe { (*ptr).suppress_overflow.load(Ordering::Acquire) } == 0 {
        return;
    }
    unsafe {
        if let Ok(ov) = FindWindowW(windows::core::w!("NotifyIconOverflowWindow"), PCWSTR::null())
            && !ov.is_invalid()
        {
            let _ = SendMessageCallbackW(
                ov,
                WM_NULL,
                WPARAM(OVERFLOW_SYNC_MAGIC),
                LPARAM(0),
                None,
                0,
            );
        }
    }
}

/// Toggles in-process `DWMWA_CLOAK` + `WS_EX_TRANSPARENT` on Explorer's native `NotifyIconOverflowWindow`
/// so the gray system tray popup never flashes while our Liquid Glass tray overflow is enabled.
pub fn set_native_overflow_cloaked(cloak: bool) {
    if cloak && crate::os_compat::is_win11_xaml_cached() {
        return;
    }
    if let Some(ptr) = tray_pref_shm() {
        let now = unsafe { GetTickCount64() };
        unsafe {
            (*ptr).heartbeat_tick.store(now, Ordering::Release);
            (*ptr).suppress_overflow.store(u32::from(cloak), Ordering::Release);
        }
    }
    unsafe {
        let Ok(ov) = FindWindowW(windows::core::w!("NotifyIconOverflowWindow"), PCWSTR::null())
        else {
            return;
        };
        if ov.is_invalid() {
            return;
        }
        if cloak {
            let _ = SendMessageCallbackW(
                ov,
                WM_NULL,
                WPARAM(OVERFLOW_SYNC_MAGIC),
                LPARAM(0),
                None,
                0,
            );
        } else {
            let mut res = 0usize;
            let _ = SendMessageTimeoutW(
                ov,
                WM_NULL,
                WPARAM(OVERFLOW_SYNC_MAGIC),
                LPARAM(0),
                SMTO_ABORTIFHUNG,
                150,
                Some(&mut res),
            );
            let val: i32 = 0;
            let _ = DwmSetWindowAttribute(
                ov,
                DWMWA_CLOAK,
                (&val as *const i32).cast(),
                std::mem::size_of::<i32>() as u32,
            );
            let ex = GetWindowLongPtrW(ov, GWL_EXSTYLE) as u32;
            if (ex & WS_EX_TRANSPARENT.0) != 0 {
                let _ = SetWindowLongPtrW(ov, GWL_EXSTYLE, (ex & !WS_EX_TRANSPARENT.0) as isize);
            }
        }
    }
}

fn write_utf16_fixed<const N: usize>(dst: &mut [u16; N], s: &str) {
    dst.fill(0);
    for (slot, unit) in dst.iter_mut().take(N.saturating_sub(1)).zip(s.encode_utf16()) {
        *slot = unit;
    }
}

fn set_tray_icon_promoted_via_hook(cap: &CapturedNotifyItem, pref: u32) -> bool {
    let Some(ptr) = tray_pref_shm() else {
        return false;
    };
    let Ok(tray) = (unsafe { FindWindowW(windows::core::w!("Shell_TrayWnd"), PCWSTR::null()) })
    else {
        return false;
    };
    if tray.is_invalid() {
        return false;
    }
    let _guard = TRAY_PREF_CALL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let cmd = unsafe { &mut *ptr };
    cmd.owner_hwnd = cap.hwnd.0 as usize as u64;
    cmd.uid = cap.uid;
    cmd.preference = pref;
    cmd.guid_data1 = cap.guid_item.data1;
    cmd.guid_data2 = cap.guid_item.data2;
    cmd.guid_data3 = cap.guid_item.data3;
    cmd.guid_data4 = cap.guid_item.data4;
    cmd.flags_a = cap.flags_a;
    cmd.index_b = cap.index_b;
    cmd.callback_msg = cap.callback_msg;
    cmd.reserved_d = cap.reserved_d;
    cmd.reserved_e = cap.reserved_e;
    cmd.reserved_f = cap.reserved_f;
    write_utf16_fixed(&mut cmd.exe_name, &cap.exe_name);
    write_utf16_fixed(&mut cmd.icon_text, &cap.icon_text);
    write_utf16_fixed(&mut cmd.notification_id, &cap.notification_id);

    let next_seq = cmd
        .seq
        .load(Ordering::Acquire)
        .max(cmd.done_seq.load(Ordering::Acquire))
        .wrapping_add(1)
        .max(1);
    cmd.result_hr.store(-1, Ordering::Release);
    cmd.seq.store(next_seq, Ordering::Release);

    let mut res = 0usize;
    let sent = unsafe {
        SendMessageTimeoutW(
            tray,
            WM_NULL,
            WPARAM(TRAY_PREF_SYNC_MAGIC),
            LPARAM(0),
            SMTO_ABORTIFHUNG,
            1500,
            Some(&mut res),
        )
    };
    sent.0 != 0
        && cmd.done_seq.load(Ordering::Acquire) == next_seq
        && cmd.result_hr.load(Ordering::Acquire) >= 0
}

/// Promotes (`promote = true`) or hides into `^` (`promote = false`) a specific tray icon
/// via in-process `ITrayNotifyWin8::SetPreference` inside `TaskbarFlowHook.dll`.
pub fn set_tray_icon_promoted_async(owner_hwnd: HWND, uid: u32, exe_path: String, promote: bool) {
    set_tray_icon_promoted_async_with_callback(owner_hwnd, uid, exe_path, promote, 0, None);
}

/// Promotes (`promote = true`) or hides into `^` (`promote = false`) a specific tray icon
/// via in-process `ITrayNotifyWin8::SetPreference` inside `TaskbarFlowHook.dll` (never opens
/// the native overflow window or Settings).
pub fn set_tray_icon_promoted_async_with_callback(
    owner_hwnd: HWND,
    uid: u32,
    exe_path: String,
    promote: bool,
    delay_ms: u64,
    on_done: Option<Box<dyn FnOnce() + Send>>,
) {
    let raw_hwnd = owner_hwnd.0 as isize;
    std::thread::spawn(move || {
        if delay_ms > 0 {
            std::thread::sleep(std::time::Duration::from_millis(delay_ms));
        }
        let _ = set_tray_icon_promoted_sync(HWND(raw_hwnd as *mut c_void), uid, &exe_path, promote);
        if let Some(cb) = on_done {
            cb();
        }
    });
}

pub fn set_tray_icon_promoted_sync(
    owner_hwnd: HWND,
    uid: u32,
    exe_path: &str,
    promote: bool,
) -> bool {
    const _: () = assert!(std::mem::size_of::<NotifyItemRaw>() == 96);
    unsafe {
        let com_ok = CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok();
        let ok = (|| -> bool {
            let Ok(unk): windows::core::Result<windows::core::IUnknown> =
                CoCreateInstance(&CLSID_TRAY_NOTIFY, None, CLSCTX_LOCAL_SERVER)
            else {
                return false;
            };
            let mut raw_tn: *mut c_void = std::ptr::null_mut();
            if unk.query(&IID_ITRAY_NOTIFY_WIN8, &mut raw_tn).is_err() || raw_tn.is_null() {
                return false;
            }
            let tn = raw_tn as *mut ITrayNotifyWin8Raw;
            let vtbl = &*(*tn).vtbl;

            let cb_box = Box::into_raw(Box::new(CaptureCbObject {
                vtbl: &CB_VTBL,
                ref_cnt: std::sync::atomic::AtomicU32::new(1),
                target_hwnd: owner_hwnd.0 as isize,
                target_uid: uid,
                target_exe_low: exe_path.to_lowercase(),
                matched: Mutex::new(None),
            }));
            let mut cookie = 0u32;
            let reg_hr = (vtbl.register_callback)(raw_tn, cb_box.cast(), &mut cookie);
            let captured = (*cb_box).matched.lock().ok().and_then(|g| g.clone());
            if reg_hr.is_ok() {
                let _ = (vtbl.unregister_callback)(raw_tn, cookie);
            }

            let pref = if promote { 2u32 } else { 0u32 };
            let cap = captured.unwrap_or_else(|| CapturedNotifyItem {
                exe_name: exe_path.to_string(),
                icon_text: String::new(),
                hwnd: owner_hwnd,
                uid,
                guid_item: GUID::zeroed(),
                flags_a: 0,
                index_b: 0,
                callback_msg: 0,
                reserved_d: 0,
                reserved_e: 0,
                notification_id: String::new(),
                reserved_f: 0,
            });

            // Fast path: execute `CTrayNotify::SetPreference` directly inside Explorer's taskbar STA thread.
            if set_tray_icon_promoted_via_hook(&cap, pref) {
                (vtbl.release)(raw_tn);
                cb_release(cb_box.cast());
                return true;
            }

            // Fallback: direct out-of-proc COM call (works on older Win10 builds without PFN gate).
            let mut exe_w: Vec<u16> = cap.exe_name.encode_utf16().chain(Some(0)).collect();
            let mut txt_w: Vec<u16> = cap.icon_text.encode_utf16().chain(Some(0)).collect();
            let mut nid_w: Vec<u16> = if cap.notification_id.is_empty() {
                Vec::new()
            } else {
                cap.notification_id.encode_utf16().chain(Some(0)).collect()
            };
            let item = NotifyItemRaw {
                exe_name: PWSTR(exe_w.as_mut_ptr()),
                icon_text: PWSTR(txt_w.as_mut_ptr()),
                hicon: HICON::default(),
                hwnd: cap.hwnd,
                preference: pref,
                uid: cap.uid,
                guid_item: cap.guid_item,
                flags_a: cap.flags_a,
                index_b: cap.index_b,
                callback_msg: cap.callback_msg,
                reserved_d: cap.reserved_d,
                reserved_e: cap.reserved_e,
                _pad1: 0,
                notification_id: if nid_w.is_empty() {
                    PWSTR::null()
                } else {
                    PWSTR(nid_w.as_mut_ptr())
                },
                reserved_f: cap.reserved_f,
                _pad2: 0,
            };
            let sp_hr = (vtbl.set_preference)(raw_tn, &item);
            (vtbl.release)(raw_tn);
            cb_release(cb_box.cast());
            sp_hr.is_ok()
        })();
        if com_ok {
            CoUninitialize();
        }
        ok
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
                    prev_owned
                } else {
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

fn clone_owner_icon(owner: HWND, raw_hicon: u64) -> HICON {
    let try_copy = |h: HICON| -> HICON {
        if h.is_invalid() {
            return HICON::default();
        }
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
