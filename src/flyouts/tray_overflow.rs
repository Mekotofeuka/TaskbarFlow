use crate::config::Config;
use crate::flyout_canvas::{FlyoutRenderer, FontKind, TextAlign};
use crate::win32_api;
use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::Mutex;
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::ClientToScreen;
use windows::Win32::System::Com::{
    CLSCTX_LOCAL_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::Win32::System::Diagnostics::Debug::ReadProcessMemory;
use windows::Win32::System::Memory::{
    MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAllocEx, VirtualFreeEx,
};
use windows::Win32::System::ProcessStatus::GetModuleFileNameExW;
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_VM_OPERATION, PROCESS_VM_READ,
};
use windows::Win32::UI::Controls::{TB_BUTTONCOUNT, TB_GETBUTTON, TB_GETBUTTONTEXTW, TB_GETITEMRECT};
use windows::Win32::UI::Shell::NIN_SELECT;
use windows::Win32::UI::WindowsAndMessaging::{
    ASFW_ANY, AllowSetForegroundWindow, BM_CLICK, CopyIcon, DestroyIcon, EnumChildWindows,
    FindWindowW, GCLP_HICON, GCLP_HICONSM, GetClassLongPtrW, GetCursorPos, GetWindowRect,
    GetWindowThreadProcessId, HICON, HWND_TOPMOST, IsWindowVisible, PostMessageW,
    SMTO_ABORTIFHUNG, SWP_NOACTIVATE, SWP_NOSIZE, SendMessageTimeoutW, SetForegroundWindow,
    SetWindowPos, WM_CONTEXTMENU, WM_GETICON, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_RBUTTONDOWN, WM_RBUTTONUP,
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

pub struct TrayOverflowState {
    pub icons: Vec<OverflowIcon>,
    pub hover_idx: Option<usize>,
    pub drag_idx: Option<usize>,
    pub drag_start_sx: i32,
    pub drag_start_sy: i32,
    pub drag_active: bool,
    pending_native_drag: Option<(isize, u32, i32, i32)>,
}

impl TrayOverflowState {
    pub fn refresh_new() -> Self {
        Self {
            icons: read_overflow_icons(None),
            hover_idx: None,
            drag_idx: None,
            drag_start_sx: 0,
            drag_start_sy: 0,
            drag_active: false,
            pending_native_drag: None,
        }
    }

    pub fn take_pending_native_drag(&mut self) -> Option<(isize, u32, i32, i32)> {
        self.pending_native_drag.take()
    }

    pub fn refresh_live(&mut self) -> bool {
        let old_sig: Vec<(isize, u32, u64, String)> = self
            .icons
            .iter()
            .map(|ic| (ic.owner_hwnd.0 as isize, ic.uid, ic.raw_hicon, ic.tooltip.clone()))
            .collect();

        let mut prev_map: HashMap<(isize, u32), (u64, HICON)> =
            HashMap::with_capacity(self.icons.len());
        for ic in &mut self.icons {
            let owned = std::mem::take(&mut ic.hicon);
            prev_map.insert((ic.owner_hwnd.0 as isize, ic.uid), (ic.raw_hicon, owned));
        }

        let fresh = read_overflow_icons(Some(&mut prev_map));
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
        (w.max(204), h.clamp(100, 420))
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

        let tip = if self.drag_active {
            Some(if ru {
                "Отпустите над панелью задач, чтобы закрепить в трее"
            } else {
                "Drop on taskbar to pin to tray"
            })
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
        if let Some(di) = self.drag_idx {
            let moved_far = (sx - self.drag_start_sx).abs() > 7 || (sy - self.drag_start_sy).abs() > 7;
            if moved_far && !self.drag_active {
                self.drag_active = true;
                if let Some(icon) = self.icons.get(di) {
                    self.pending_native_drag =
                        Some((icon.owner_hwnd.0 as isize, icon.uid, sx, sy));
                }
                return true;
            }
        }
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

    pub fn on_mouse_up(&mut self, sx: i32, sy: i32, dropped_on_tray: bool) -> TrayOverflowAction {
        let Some(idx) = self.drag_idx.take() else {
            return TrayOverflowAction::None;
        };
        let was_drag = std::mem::take(&mut self.drag_active);
        let Some(icon) = self.icons.get(idx) else {
            return TrayOverflowAction::Redraw;
        };
        if was_drag {
            if dropped_on_tray {
                set_tray_icon_promoted_async(icon.owner_hwnd, icon.uid, icon.exe_path.clone(), true);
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

/// Hands off an in-progress user mouse drag from our Liquid Glass overflow popup directly to
/// Windows Explorer's native `NotifyIconOverflowWindow` without moving the user's cursor.
/// Positions the native overflow popup so the target icon sits under `(cur_sx, cur_sy)` and posts
/// `WM_LBUTTONDOWN` while the physical left button is already held, letting Explorer run its own
/// native OLE drag-and-drop onto the visible taskbar tray (bypassing the Win10 22H2 UWP package
/// restriction on `ITrayNotifyWin8::SetPreference` cleanly and safely).
pub fn handoff_native_overflow_drag(owner_hwnd: HWND, uid: u32, cur_sx: i32, cur_sy: i32) -> bool {
    if owner_hwnd.is_invalid() {
        return false;
    }
    unsafe {
        let Ok(tray) = FindWindowW(windows::core::w!("Shell_TrayWnd"), PCWSTR::null()) else {
            return false;
        };
        let Some(notify) = win32_api::find_child_by_class(tray, "TrayNotifyWnd") else {
            return false;
        };
        let Some(chevron) = win32_api::find_child_by_class(notify, "Button") else {
            return false;
        };
        let Ok(overflow) =
            FindWindowW(windows::core::w!("NotifyIconOverflowWindow"), PCWSTR::null())
        else {
            return false;
        };
        let Some(tb) = win32_api::find_child_by_class(overflow, "ToolbarWindow32") else {
            return false;
        };

        if !IsWindowVisible(overflow).as_bool() {
            let _ = SendMessageTimeoutW(
                chevron,
                BM_CLICK,
                WPARAM(0),
                LPARAM(0),
                SMTO_ABORTIFHUNG,
                250,
                None,
            );
            for _ in 0..10 {
                if IsWindowVisible(overflow).as_bool() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(8));
            }
        }
        if !IsWindowVisible(overflow).as_bool() {
            return false;
        }

        let Some((item_cx, item_cy)) = find_toolbar_item_center(tb, owner_hwnd, uid) else {
            return false;
        };
        let mut screen_center = POINT {
            x: item_cx,
            y: item_cy,
        };
        if !ClientToScreen(tb, &mut screen_center).as_bool() {
            return false;
        }
        let mut ov_rc = RECT::default();
        if GetWindowRect(overflow, &mut ov_rc).is_err() {
            return false;
        }
        let mut live_pt = POINT { x: cur_sx, y: cur_sy };
        let _ = GetCursorPos(&mut live_pt);
        let new_x = ov_rc.left + (live_pt.x - screen_center.x);
        let new_y = ov_rc.top + (live_pt.y - screen_center.y);
        let _ = SetWindowPos(
            overflow,
            Some(HWND_TOPMOST),
            new_x,
            new_y,
            0,
            0,
            SWP_NOSIZE | SWP_NOACTIVATE,
        );

        let mut pid = 0u32;
        GetWindowThreadProcessId(overflow, Some(&mut pid));
        if pid != 0 {
            let _ = AllowSetForegroundWindow(pid);
        }
        let _ = SetForegroundWindow(overflow);

        const MK_LBUTTON: usize = 0x0001;
        let lp = (((item_cy as u16) as u32) << 16) | ((item_cx as u16) as u32);
        let _ = PostMessageW(Some(tb), WM_LBUTTONDOWN, WPARAM(MK_LBUTTON), LPARAM(lp as isize));
        true
    }
}

fn find_toolbar_item_center(tb: HWND, target_owner: HWND, target_uid: u32) -> Option<(i32, i32)> {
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

        let mut center = None;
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
                || btn.dw_data == 0
            {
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
            if owner != target_owner || td.uid != target_uid {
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
            .0 != 0
                && ok_rc != 0
            {
                let mut rc = RECT::default();
                if ReadProcessMemory(
                    proc_h,
                    remote,
                    (&mut rc as *mut RECT) as *mut c_void,
                    std::mem::size_of::<RECT>(),
                    None,
                )
                .is_ok()
                    && rc.right > rc.left
                    && rc.bottom > rc.top
                {
                    center = Some(((rc.left + rc.right) / 2, (rc.top + rc.bottom) / 2));
                    break;
                }
            }
        }

        let _ = VirtualFreeEx(proc_h, remote, 0, MEM_RELEASE);
        let _ = CloseHandle(proc_h);
        center
    }
}

/// Promotes (`promote = true`) or hides into `^` (`promote = false`) a specific tray icon
/// via `ITrayNotifyWin8::SetPreference` where supported by Explorer (never opens Settings on failure).
pub fn set_tray_icon_promoted_async(owner_hwnd: HWND, uid: u32, exe_path: String, promote: bool) {
    let raw_hwnd = owner_hwnd.0 as isize;
    std::thread::spawn(move || {
        let _ = set_tray_icon_promoted_sync(HWND(raw_hwnd as *mut c_void), uid, &exe_path, promote);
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

            let pref = if promote { 2u32 } else { 0u32 };
            let sp_hr = if let Some(cap) = captured {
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
                (vtbl.set_preference)(raw_tn, &item)
            } else {
                let mut exe_w: Vec<u16> = exe_path.encode_utf16().chain(Some(0)).collect();
                let mut txt_w: Vec<u16> = vec![0];
                let item = NotifyItemRaw {
                    exe_name: PWSTR(exe_w.as_mut_ptr()),
                    icon_text: PWSTR(txt_w.as_mut_ptr()),
                    hicon: HICON::default(),
                    hwnd: owner_hwnd,
                    preference: pref,
                    uid,
                    guid_item: GUID::zeroed(),
                    flags_a: 0,
                    index_b: 0,
                    callback_msg: 0,
                    reserved_d: 0,
                    reserved_e: 0,
                    _pad1: 0,
                    notification_id: PWSTR::null(),
                    reserved_f: 0,
                    _pad2: 0,
                };
                (vtbl.set_preference)(raw_tn, &item)
            };
            if reg_hr.is_ok() {
                let _ = (vtbl.unregister_callback)(raw_tn, cookie);
            }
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
