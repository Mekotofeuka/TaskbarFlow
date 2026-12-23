//! Native 1-to-1 clickable mirror of the primary system tray (`TrayNotifyWnd`) onto secondary
//! Windows 10 monitors (`Shell_SecondaryTrayWnd`). Runs a dedicated lightweight Win32 message loop
//! that sleeps on `GetMessageW` (0% CPU) when disabled.
//!
//! Click routing never warps the user's cursor (`SetCursorPos` / `SendInput` are never called):
//! - Toolbar icons (`ToolbarWindow32`) are resolved via `TB_GETBUTTON` + `TRAYDATA` and dispatched
//!   directly with right-monitor screen coordinates (`NOTIFYICON_VERSION_4`) or cursor-local v0/v3
//!   callbacks, plus UI Automation `InvokePattern` for Windows 10 XAML flyouts (Volume, Network).
//! - Chevron (`^`), Clock, Show Desktop, and Input Indicator dispatch directly to their Win32
//!   controls without moving the mouse.
//! - Any system flyout or popup menu spawned on the primary monitor (`NotifyIconOverflowWindow`,
//!   `Windows.UI.Core.CoreWindow`, `#32768`, `Xaml_WindowedPopupClass`) is relocated to the clicked
//!   secondary monitor right above the mirrored tray.

use crate::display_mgr::tray_bgra_to_premul_overlay;
use crate::win32_api;
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{CloseHandle, COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
    CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC,
    GetMonitorInfoW, HBITMAP, HDC, HGDIOBJ, MONITOR_DEFAULTTONEAREST, MONITORINFO,
    MonitorFromPoint, ReleaseDC, SelectObject,
};
use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::Win32::System::Diagnostics::Debug::ReadProcessMemory;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{
    MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAllocEx, VirtualFreeEx,
};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_VM_OPERATION, PROCESS_VM_READ,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, HWINEVENTHOOK, IUIAutomation, IUIAutomationInvokePattern, SetWinEventHook,
    TreeScope_Descendants, UIA_InvokePatternId, UnhookWinEvent,
};
use windows::Win32::UI::Controls::{
    TB_BUTTONCOUNT, TB_GETBUTTON, TB_GETITEMRECT, TBSTATE_HIDDEN, WM_MOUSELEAVE,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent};
use windows::Win32::UI::WindowsAndMessaging::{
    ASFW_ANY, AllowSetForegroundWindow, BM_CLICK, CS_DBLCLKS, CreateWindowExW, DefWindowProcW,
    DestroyWindow, DispatchMessageW, EVENT_SYSTEM_CAPTUREEND, EVENT_SYSTEM_FOREGROUND,
    EnumChildWindows, FindWindowExW, FindWindowW, GW_HWNDPREV, GWLP_USERDATA,
    GetForegroundWindow, GetMessageW, GetWindow, GetWindowLongPtrW, GetWindowRect,
    GetWindowThreadProcessId, HWND_TOPMOST, IDC_ARROW, IsWindowVisible, KillTimer, LoadCursorW,
    MA_NOACTIVATE, MSG, PW_RENDERFULLCONTENT, PostMessageW, PostQuitMessage, RegisterClassW,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, SendMessageW, SetCursor,
    SetTimer, SetWindowLongPtrW, SetWindowPos, TranslateMessage, ULW_ALPHA, UpdateLayeredWindow,
    WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WM_APP, WM_CONTEXTMENU,
    WM_INPUTLANGCHANGEREQUEST, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN,
    WM_MBUTTONUP, WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SETCURSOR,
    WM_TIMER, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_POPUP,
};
use windows::core::{BOOL, Interface, PCWSTR};

const MIRROR_CLASS: PCWSTR = windows::core::w!("TaskbarFlow_TrayMirror");
const CMD_CLASS: PCWSTR = windows::core::w!("TaskbarFlow_TrayMirrorCmd");
const WM_SYNC_TARGETS: u32 = WM_APP + 1;
const WM_FORCE_REDRAW: u32 = WM_APP + 2;
const WM_STOP_THREAD: u32 = WM_APP + 3;
const WM_ENSURE_ZORDER: u32 = WM_APP + 4;
const WM_HOVER_REDRAW: u32 = WM_APP + 5;
const TIMER_REFRESH_ID: usize = 1;
const TIMER_REFRESH_MS: u32 = 400;

const NIN_SELECT: u32 = 0x0400;
const MK_LBUTTON_WP: usize = 0x0001;
const MK_RBUTTON_WP: usize = 0x0002;
const INPUTLANGCHANGE_FORWARD: usize = 0x0002;

static REGISTER_ONCE: Once = Once::new();
static ACTIVE_CMD_HWND: AtomicIsize = AtomicIsize::new(0);

#[derive(Debug, Clone, PartialEq)]
pub struct MirrorTarget {
    pub tray_id: u64,
    pub dst_rect: RECT,
    pub src_notify_hwnd: u64,
    pub src_rect: RECT,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ClickKind {
    Left,
    Right,
    Middle,
    LeftDouble,
}

struct SharedMirrorState {
    targets: Mutex<Vec<MirrorTarget>>,
    cmd_hwnd: AtomicIsize,
}

pub struct TrayMirrorHandle {
    shared: Arc<SharedMirrorState>,
    last_targets: Vec<MirrorTarget>,
    join: Option<JoinHandle<()>>,
}

impl TrayMirrorHandle {
    pub fn new() -> Self {
        let shared = Arc::new(SharedMirrorState {
            targets: Mutex::new(Vec::new()),
            cmd_hwnd: AtomicIsize::new(0),
        });
        let worker_shared = Arc::clone(&shared);
        let join = thread::Builder::new()
            .name("tf-tray-mirror".to_string())
            .spawn(move || mirror_thread(worker_shared))
            .ok();

        for _ in 0..40 {
            if shared.cmd_hwnd.load(Ordering::Acquire) != 0 {
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
        Self {
            shared,
            last_targets: Vec::new(),
            join,
        }
    }

    pub fn sync_targets(&mut self, targets: Vec<MirrorTarget>) {
        if targets == self.last_targets {
            return;
        }
        self.last_targets = targets.clone();
        if let Ok(mut guard) = self.shared.targets.lock() {
            *guard = targets;
        }
        let raw = self.shared.cmd_hwnd.load(Ordering::Acquire);
        if raw != 0 {
            // SAFETY: Valid hidden command window owned by our mirror thread.
            unsafe {
                let _ = PostMessageW(Some(HWND(raw as *mut _)), WM_SYNC_TARGETS, WPARAM(0), LPARAM(0));
            }
        }
    }

    pub fn clear_all(&mut self) {
        self.sync_targets(Vec::new());
    }

    pub fn shutdown(mut self) {
        self.clear_all();
        let raw = self.shared.cmd_hwnd.load(Ordering::Acquire);
        if raw != 0 {
            // SAFETY: Tells mirror thread to destroy windows and exit its GetMessageW loop.
            unsafe {
                let _ = PostMessageW(Some(HWND(raw as *mut _)), WM_STOP_THREAD, WPARAM(0), LPARAM(0));
            }
        }
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

struct MirrorWindow {
    hwnd: HWND,
    target: MirrorTarget,
    ctx_box: *mut WindowClickCtx,
    last_hash: u64,
    last_size: (i32, i32),
    last_pos: (i32, i32),
    last_hover: Option<(RECT, bool)>,
}

struct WindowClickCtx {
    cmd_hwnd: HWND,
    tray_id: u64,
    src_notify_hwnd: u64,
    src_rect: RECT,
    dst_rect: RECT,
    slots: Vec<RECT>,
    hover_rect: Option<RECT>,
    pressed: bool,
    tracking_leave: bool,
}

struct CachedTrayCapture {
    src_w: i32,
    src_h: i32,
    premul: Vec<u8>,
    hash: u64,
    light_highlight: bool,
}

struct ZOrderHooks {
    fg: HWINEVENTHOOK,
    cap: HWINEVENTHOOK,
}

impl ZOrderHooks {
    fn install() -> Self {
        // SAFETY: Out-of-context WinEvent hooks on this message-loop thread; unhooked on drop.
        unsafe {
            let fg = SetWinEventHook(
                EVENT_SYSTEM_FOREGROUND,
                EVENT_SYSTEM_FOREGROUND,
                None,
                Some(zorder_win_event_proc),
                0,
                0,
                WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
            );
            let cap = SetWinEventHook(
                EVENT_SYSTEM_CAPTUREEND,
                EVENT_SYSTEM_CAPTUREEND,
                None,
                Some(zorder_win_event_proc),
                0,
                0,
                WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
            );
            Self { fg, cap }
        }
    }
}

impl Drop for ZOrderHooks {
    fn drop(&mut self) {
        // SAFETY: Unhooks valid WinEvent handles created by `install`.
        unsafe {
            if !self.fg.is_invalid() {
                let _ = UnhookWinEvent(self.fg);
            }
            if !self.cap.is_invalid() {
                let _ = UnhookWinEvent(self.cap);
            }
        }
    }
}

unsafe extern "system" fn zorder_win_event_proc(
    _hook: HWINEVENTHOOK,
    _event: u32,
    _hwnd: HWND,
    _id_object: i32,
    _id_child: i32,
    _event_thread: u32,
    _event_time: u32,
) {
    let raw = ACTIVE_CMD_HWND.load(Ordering::Acquire);
    if raw != 0 {
        // SAFETY: Valid hidden command window handle while mirror thread is alive.
        unsafe {
            let _ = PostMessageW(
                Some(HWND(raw as *mut c_void)),
                WM_ENSURE_ZORDER,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }
}

impl Drop for MirrorWindow {
    fn drop(&mut self) {
        if !self.hwnd.is_invalid() {
            // SAFETY: Detach user-data pointer before destroying the window.
            unsafe {
                SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
                let _ = DestroyWindow(self.hwnd);
            }
        }
        if !self.ctx_box.is_null() {
            // SAFETY: Reclaims Box allocated in `create_mirror_window`.
            unsafe {
                drop(Box::from_raw(self.ctx_box));
            }
        }
    }
}

fn mirror_thread(shared: Arc<SharedMirrorState>) {
    register_classes();

    // SAFETY: Creates one hidden command window owned by this thread for WM_APP / WM_TIMER dispatch.
    let cmd_hwnd = unsafe {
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
            None,
            None,
            Some(hinst.into()),
            None,
        )
        .unwrap_or_default()
    };
    if cmd_hwnd.is_invalid() {
        return;
    }
    shared.cmd_hwnd.store(cmd_hwnd.0 as isize, Ordering::Release);
    ACTIVE_CMD_HWND.store(cmd_hwnd.0 as isize, Ordering::Release);

    let mut windows: HashMap<u64, MirrorWindow> = HashMap::new();
    let mut timer_active = false;
    let mut zorder_hooks: Option<ZOrderHooks> = None;
    let mut cached_capture: Option<CachedTrayCapture> = None;
    let mut msg = MSG::default();

    // SAFETY: Standard Win32 message loop for this thread's command and mirror windows.
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if msg.hwnd == cmd_hwnd {
                match msg.message {
                    WM_SYNC_TARGETS => {
                        let targets = shared
                            .targets
                            .lock()
                            .map(|g| g.clone())
                            .unwrap_or_default();
                        apply_targets(
                            cmd_hwnd,
                            &mut windows,
                            &targets,
                            &mut timer_active,
                            &mut zorder_hooks,
                        );
                        redraw_all(&mut windows, &mut cached_capture, true);
                        ensure_zorder(&windows);
                        continue;
                    }
                    WM_FORCE_REDRAW => {
                        redraw_all(&mut windows, &mut cached_capture, true);
                        ensure_zorder(&windows);
                        continue;
                    }
                    WM_HOVER_REDRAW => {
                        if let Some(cap) = cached_capture.as_ref() {
                            redraw_hover_only(&mut windows, cap);
                        }
                        continue;
                    }
                    WM_ENSURE_ZORDER => {
                        ensure_zorder(&windows);
                        continue;
                    }
                    WM_TIMER => {
                        if !windows.is_empty() {
                            ensure_zorder(&windows);
                            redraw_all(&mut windows, &mut cached_capture, false);
                        }
                        continue;
                    }
                    WM_STOP_THREAD => {
                        if timer_active {
                            let _ = KillTimer(Some(cmd_hwnd), TIMER_REFRESH_ID);
                        }
                        zorder_hooks = None;
                        ACTIVE_CMD_HWND.store(0, Ordering::Release);
                        windows.clear();
                        let _ = DestroyWindow(cmd_hwnd);
                        PostQuitMessage(0);
                        break;
                    }
                    _ => {}
                }
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    ACTIVE_CMD_HWND.store(0, Ordering::Release);
    shared.cmd_hwnd.store(0, Ordering::Release);
    drop(zorder_hooks);
    windows.clear();
}

fn apply_targets(
    cmd_hwnd: HWND,
    windows: &mut HashMap<u64, MirrorWindow>,
    targets: &[MirrorTarget],
    timer_active: &mut bool,
    zorder_hooks: &mut Option<ZOrderHooks>,
) {
    let live_ids: Vec<u64> = targets.iter().map(|t| t.tray_id).collect();
    windows.retain(|id, _| live_ids.contains(id));

    for t in targets {
        if let Some(win) = windows.get_mut(&t.tray_id) {
            win.target = t.clone();
            // SAFETY: `ctx_box` is valid for the lifetime of `MirrorWindow`.
            unsafe {
                (*win.ctx_box).tray_id = t.tray_id;
                (*win.ctx_box).src_notify_hwnd = t.src_notify_hwnd;
                (*win.ctx_box).src_rect = t.src_rect;
                (*win.ctx_box).dst_rect = t.dst_rect;
            }
        } else if let Some(win) = create_mirror_window(cmd_hwnd, t.clone()) {
            windows.insert(t.tray_id, win);
        }
    }

    if !windows.is_empty() && !*timer_active {
        // SAFETY: Starts 400ms refresh timer on our own command window.
        unsafe {
            SetTimer(Some(cmd_hwnd), TIMER_REFRESH_ID, TIMER_REFRESH_MS, None);
        }
        *timer_active = true;
    } else if windows.is_empty() && *timer_active {
        // SAFETY: Stops timer so thread sleeps with 0% CPU when disabled.
        unsafe {
            let _ = KillTimer(Some(cmd_hwnd), TIMER_REFRESH_ID);
        }
        *timer_active = false;
    }

    if !windows.is_empty() && zorder_hooks.is_none() {
        *zorder_hooks = Some(ZOrderHooks::install());
    } else if windows.is_empty() && zorder_hooks.is_some() {
        *zorder_hooks = None;
    }
}

fn is_above_in_zorder(upper: HWND, lower: HWND) -> bool {
    // SAFETY: Walks Z-order upwards from `lower` via `GW_HWNDPREV`.
    unsafe {
        let mut cur = lower;
        for _ in 0..48 {
            match GetWindow(cur, GW_HWNDPREV) {
                Ok(prev) if !prev.is_invalid() => {
                    if prev == upper {
                        return true;
                    }
                    cur = prev;
                }
                _ => break,
            }
        }
        false
    }
}

/// Keeps each tray mirror strictly above its `Shell_SecondaryTrayWnd` even after the user clicks
/// empty space on the secondary taskbar (which activates and raises the taskbar in the topmost band).
fn ensure_zorder(windows: &HashMap<u64, MirrorWindow>) {
    for win in windows.values() {
        let sec_tray = HWND(win.target.tray_id as usize as *mut c_void);
        if !win32_api::is_valid_window(win.hwnd) || !win32_api::is_valid_window(sec_tray) {
            continue;
        }
        if !unsafe { IsWindowVisible(sec_tray) }.as_bool() {
            continue;
        }
        if !is_above_in_zorder(win.hwnd, sec_tray) {
            // SAFETY: Re-raises mirror above the secondary taskbar without stealing focus.
            unsafe {
                let _ = SetWindowPos(
                    win.hwnd,
                    Some(HWND_TOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
            }
        }
    }
}

fn create_mirror_window(cmd_hwnd: HWND, target: MirrorTarget) -> Option<MirrorWindow> {
    let ctx = Box::into_raw(Box::new(WindowClickCtx {
        cmd_hwnd,
        tray_id: target.tray_id,
        src_notify_hwnd: target.src_notify_hwnd,
        src_rect: target.src_rect,
        dst_rect: target.dst_rect,
        slots: Vec::new(),
        hover_rect: None,
        pressed: false,
        tracking_leave: false,
    }));
    // SAFETY: Creates our layered topmost clickable mirror window owned by this thread.
    let hwnd = unsafe {
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST,
            MIRROR_CLASS,
            PCWSTR::null(),
            WS_POPUP,
            target.dst_rect.left,
            target.dst_rect.top,
            (target.dst_rect.right - target.dst_rect.left).max(1),
            (target.dst_rect.bottom - target.dst_rect.top).max(1),
            None,
            None,
            Some(hinst.into()),
            None,
        )
        .ok()?
    };
    // SAFETY: Associates `ctx` with `hwnd`; detached and freed in `MirrorWindow::drop`.
    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, ctx as isize);
    }
    Some(MirrorWindow {
        hwnd,
        target,
        ctx_box: ctx,
        last_hash: 0,
        last_size: (0, 0),
        last_pos: (i32::MIN, i32::MIN),
        last_hover: None,
    })
}

fn detect_light_highlight(premul: &[u8]) -> bool {
    let mut sum_luma = 0u64;
    let mut count = 0u64;
    for px in premul.chunks_exact(4).step_by(8) {
        let a = u64::from(px[3]);
        if a > 120 {
            let luma = (u64::from(px[2]) * 77 + u64::from(px[1]) * 150 + u64::from(px[0]) * 29) >> 8;
            sum_luma += (luma * 255) / a;
            count += 1;
        }
    }
    count == 0 || (sum_luma / count) >= 115
}

fn redraw_all(
    windows: &mut HashMap<u64, MirrorWindow>,
    cached: &mut Option<CachedTrayCapture>,
    force: bool,
) {
    let Some(first) = windows.values().next() else {
        return;
    };
    let notify_hwnd = HWND(first.target.src_notify_hwnd as *mut _);
    if !win32_api::is_valid_window(notify_hwnd) {
        return;
    }
    let Some((src_w, src_h, premul)) = capture_tray_premul(notify_hwnd) else {
        return;
    };
    let hash = fnv1a_stride(&premul);
    let light_highlight = detect_light_highlight(&premul);
    let layout_changed = cached.as_ref().is_none_or(|c| {
        c.hash != hash || c.src_w != src_w || c.src_h != src_h
    });

    if layout_changed || force {
        for win in windows.values_mut() {
            let slots = compute_tray_slots(notify_hwnd, win.target.src_rect, win.target.dst_rect);
            // SAFETY: Single-threaded access on `mirror_thread`.
            unsafe {
                (*win.ctx_box).slots = slots;
            }
        }
    }

    for win in windows.values_mut() {
        let dst_w = (win.target.dst_rect.right - win.target.dst_rect.left).max(1);
        let dst_h = (win.target.dst_rect.bottom - win.target.dst_rect.top).max(1);
        let pos = (win.target.dst_rect.left, win.target.dst_rect.top);
        let sz = (dst_w, dst_h);
        let hover = unsafe { (*win.ctx_box).hover_rect.map(|r| (r, (*win.ctx_box).pressed)) };

        if !force
            && win.last_hash == hash
            && win.last_size == sz
            && win.last_pos == pos
            && win.last_hover == hover
        {
            continue;
        }
        if present_mirror(
            win.hwnd,
            pos.0,
            pos.1,
            dst_w,
            dst_h,
            src_w,
            src_h,
            &premul,
            hover,
            light_highlight,
        ) {
            win.last_hash = hash;
            win.last_size = sz;
            win.last_pos = pos;
            win.last_hover = hover;
        }
    }

    *cached = Some(CachedTrayCapture {
        src_w,
        src_h,
        premul,
        hash,
        light_highlight,
    });
}

fn redraw_hover_only(windows: &mut HashMap<u64, MirrorWindow>, cap: &CachedTrayCapture) {
    for win in windows.values_mut() {
        let hover = unsafe { (*win.ctx_box).hover_rect.map(|r| (r, (*win.ctx_box).pressed)) };
        if win.last_hover == hover {
            continue;
        }
        let dst_w = (win.target.dst_rect.right - win.target.dst_rect.left).max(1);
        let dst_h = (win.target.dst_rect.bottom - win.target.dst_rect.top).max(1);
        let pos = (win.target.dst_rect.left, win.target.dst_rect.top);
        if present_mirror(
            win.hwnd,
            pos.0,
            pos.1,
            dst_w,
            dst_h,
            cap.src_w,
            cap.src_h,
            &cap.premul,
            hover,
            cap.light_highlight,
        ) {
            win.last_hover = hover;
        }
    }
}

fn capture_tray_premul(notify: HWND) -> Option<(i32, i32, Vec<u8>)> {
    let rect = win32_api::get_window_rect(notify)?;
    let w = (rect.right - rect.left).clamp(0, 640);
    let h = (rect.bottom - rect.top).clamp(0, 96);
    if w < 16 || h < 16 {
        return None;
    }

    // SAFETY: Allocates one transient DIB, captures `TrayNotifyWnd` via PrintWindow, frees immediately.
    unsafe {
        let sdc = GetDC(None);
        if sdc.is_invalid() {
            return None;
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
            return None;
        }
        let old = SelectObject(mdc, HGDIOBJ(dib.0));
        let ok = PrintWindow(notify, mdc, PRINT_WINDOW_FLAGS(PW_RENDERFULLCONTENT)).as_bool();
        let px_len = (w as usize) * (h as usize) * 4;
        let pixels = std::slice::from_raw_parts(bits as *const u8, px_len);
        // Min alpha = 1 guarantees Win32 hit-testing catches clicks over empty tray gaps too.
        let premul = ok.then(|| tray_bgra_to_premul_overlay(pixels, w as usize, h as usize, 1));

        let _ = SelectObject(mdc, old);
        let _ = DeleteObject(HGDIOBJ(dib.0));
        let _ = DeleteDC(mdc);
        let _ = ReleaseDC(None, sdc);
        premul.map(|buf| (w, h, buf))
    }
}

#[allow(clippy::too_many_arguments)]
fn present_mirror(
    hwnd: HWND,
    dst_x: i32,
    dst_y: i32,
    dst_w: i32,
    dst_h: i32,
    src_w: i32,
    src_h: i32,
    src_premul: &[u8],
    hover: Option<(RECT, bool)>,
    light_highlight: bool,
) -> bool {
    // SAFETY: Allocates a transient DIB sized to `(dst_w, dst_h)`, blits centered tray pixels,
    // blends native hover/pressed highlight underneath icons, updates layered overlay, and frees GDI handles.
    unsafe {
        let sdc = GetDC(None);
        if sdc.is_invalid() {
            return false;
        }
        let mdc = CreateCompatibleDC(Some(sdc));
        let (dib, bits) = create_top_down_dib(mdc, dst_w, dst_h);
        if mdc.is_invalid() || dib.is_invalid() || bits.is_null() {
            if !dib.is_invalid() {
                let _ = DeleteObject(HGDIOBJ(dib.0));
            }
            if !mdc.is_invalid() {
                let _ = DeleteDC(mdc);
            }
            let _ = ReleaseDC(None, sdc);
            return false;
        }
        let dst_len = (dst_w as usize) * (dst_h as usize) * 4;
        let dst_buf = std::slice::from_raw_parts_mut(bits as *mut u8, dst_len);
        for px in dst_buf.chunks_exact_mut(4) {
            px[0] = 0;
            px[1] = 0;
            px[2] = 0;
            px[3] = 1;
        }

        let copy_w = src_w.min(dst_w) as usize;
        let copy_h = src_h.min(dst_h) as usize;
        let off_y = ((dst_h - src_h).max(0) / 2) as usize;
        let off_x = (dst_w - src_w).max(0) as usize;
        for y in 0..copy_h {
            let s_off = y * (src_w as usize) * 4;
            let d_off = ((y + off_y) * (dst_w as usize) + off_x) * 4;
            dst_buf[d_off..d_off + copy_w * 4]
                .copy_from_slice(&src_premul[s_off..s_off + copy_w * 4]);
        }

        if let Some((hr, pressed)) = hover {
            let ha: u32 = match (light_highlight, pressed) {
                (true, false) => 34,
                (true, true) => 56,
                (false, false) => 24,
                (false, true) => 42,
            };
            let hc: u32 = if light_highlight { ha } else { 0 };
            let x0 = hr.left.clamp(0, dst_w) as usize;
            let x1 = hr.right.clamp(0, dst_w) as usize;
            let y0 = hr.top.clamp(0, dst_h) as usize;
            let y1 = hr.bottom.clamp(0, dst_h) as usize;
            for y in y0..y1 {
                let row = y * (dst_w as usize);
                for x in x0..x1 {
                    let i = (row + x) * 4;
                    let sa = u32::from(dst_buf[i + 3]);
                    let inv = 255 - sa;
                    let add_c = (hc * inv + 127) / 255;
                    let add_a = (ha * inv + 127) / 255;
                    dst_buf[i] = (u32::from(dst_buf[i]) + add_c).min(255) as u8;
                    dst_buf[i + 1] = (u32::from(dst_buf[i + 1]) + add_c).min(255) as u8;
                    dst_buf[i + 2] = (u32::from(dst_buf[i + 2]) + add_c).min(255) as u8;
                    dst_buf[i + 3] = (sa + add_a).min(255) as u8;
                }
            }
        }

        let old = SelectObject(mdc, HGDIOBJ(dib.0));
        let dst_pt = POINT { x: dst_x, y: dst_y };
        let sz = SIZE { cx: dst_w, cy: dst_h };
        let src_pt = POINT { x: 0, y: 0 };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        let ok = UpdateLayeredWindow(
            hwnd,
            Some(sdc),
            Some(&dst_pt),
            Some(&sz),
            Some(mdc),
            Some(&src_pt),
            COLORREF(0),
            Some(&blend),
            ULW_ALPHA,
        )
        .is_ok();
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            dst_x,
            dst_y,
            dst_w,
            dst_h,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );

        let _ = SelectObject(mdc, old);
        let _ = DeleteObject(HGDIOBJ(dib.0));
        let _ = DeleteDC(mdc);
        let _ = ReleaseDC(None, sdc);
        ok
    }
}

fn fnv1a_stride(buf: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in buf.iter().step_by(4) {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

unsafe fn create_top_down_dib(hdc: HDC, w: i32, h: i32) -> (HBITMAP, *mut c_void) {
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
    let mut bits: *mut c_void = std::ptr::null_mut();
    let dib = unsafe {
        CreateDIBSection(Some(hdc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0).unwrap_or_default()
    };
    (dib, bits)
}

#[inline]
fn pack_i16_pair(lo: i32, hi: i32) -> usize {
    let l = (lo as i16 as u16) as usize;
    let h = (hi as i16 as u16) as usize;
    (h << 16) | l
}

fn monitor_work_area(x: i32, y: i32) -> RECT {
    // SAFETY: Standard Win32 monitor query by screen coordinates.
    unsafe {
        let hmon = MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(hmon, &mut mi).as_bool() {
            mi.rcWork
        } else {
            RECT {
                left: x - 400,
                top: 0,
                right: x + 400,
                bottom: y,
            }
        }
    }
}

/// Finds the smallest visible child HWND inside `notify` whose screen rect contains `(sx, sy)`.
fn find_child_at(notify: HWND, sx: i32, sy: i32) -> Option<(HWND, RECT, String)> {
    struct State {
        sx: i32,
        sy: i32,
        best: Option<(HWND, RECT, i64)>,
    }
    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let st = unsafe { &mut *(lparam.0 as *mut State) };
        if !unsafe { IsWindowVisible(hwnd) }.as_bool() {
            return BOOL(1);
        }
        let mut r = RECT::default();
        if unsafe { GetWindowRect(hwnd, &mut r) }.is_err() {
            return BOOL(1);
        }
        let w = r.right - r.left;
        let h = r.bottom - r.top;
        if w <= 0 || h <= 0 {
            return BOOL(1);
        }
        if st.sx >= r.left && st.sx < r.right && st.sy >= r.top && st.sy < r.bottom {
            let area = i64::from(w) * i64::from(h);
            let replace = match st.best {
                None => true,
                Some((_, _, best_area)) => area <= best_area,
            };
            if replace {
                st.best = Some((hwnd, r, area));
            }
        }
        BOOL(1)
    }

    let mut st = State {
        sx,
        sy,
        best: None,
    };
    // SAFETY: Enumerates direct and nested child windows of `TrayNotifyWnd`.
    unsafe {
        let _ = EnumChildWindows(Some(notify), Some(enum_proc), LPARAM(&mut st as *mut _ as isize));
    }
    let (hwnd, rect, _) = st.best?;
    let cls = win32_api::get_class_name(hwnd);
    Some((hwnd, rect, cls))
}

#[derive(Clone, Copy)]
struct TrayIconTarget {
    owner_hwnd: HWND,
    uid: u32,
    callback_msg: u32,
    version: u32,
}

/// Reads the visible `TBBUTTON` + `TRAYDATA` under `(client_x, client_y)` from Explorer's
/// `ToolbarWindow32` without injecting code or moving the mouse cursor.
fn find_toolbar_icon_at(toolbar: HWND, client_x: i32, client_y: i32) -> Option<TrayIconTarget> {
    // SAFETY: Uses documented cross-process `TB_GETBUTTON`/`TB_GETITEMRECT` + `ReadProcessMemory`
    // against same-integrity-level `explorer.exe`, freeing remote memory and process handle before return.
    unsafe {
        let mut pid = 0u32;
        GetWindowThreadProcessId(toolbar, Some(&mut pid));
        if pid == 0 {
            return None;
        }
        let count = SendMessageW(toolbar, TB_BUTTONCOUNT, Some(WPARAM(0)), Some(LPARAM(0))).0 as usize;
        if count == 0 || count > 256 {
            return None;
        }

        let hproc = OpenProcess(PROCESS_VM_READ | PROCESS_VM_OPERATION, false, pid).ok()?;
        let remote = VirtualAllocEx(hproc, None, 256, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE);
        if remote.is_null() {
            let _ = CloseHandle(hproc);
            return None;
        }

        let mut found: Option<TrayIconTarget> = None;
        let mut btn_buf = [0u8; 32]; // x64 TBBUTTON = 32 bytes
        let mut rc_buf = [0u8; 16];
        let mut td_buf = [0u8; 64];
        let mut read = 0usize;

        for i in 0..count {
            if SendMessageW(
                toolbar,
                TB_GETBUTTON,
                Some(WPARAM(i)),
                Some(LPARAM(remote as isize)),
            )
            .0 == 0
            {
                continue;
            }
            if ReadProcessMemory(
                hproc,
                remote,
                btn_buf.as_mut_ptr().cast(),
                btn_buf.len(),
                Some(&mut read),
            )
            .is_err()
            {
                continue;
            }
            let fs_state = btn_buf[8];
            if (fs_state as u32 & TBSTATE_HIDDEN) != 0 {
                continue;
            }

            if SendMessageW(
                toolbar,
                TB_GETITEMRECT,
                Some(WPARAM(i)),
                Some(LPARAM(remote as isize)),
            )
            .0 == 0
            {
                continue;
            }
            if ReadProcessMemory(
                hproc,
                remote,
                rc_buf.as_mut_ptr().cast(),
                rc_buf.len(),
                Some(&mut read),
            )
            .is_err()
            {
                continue;
            }
            let left = i32::from_le_bytes([rc_buf[0], rc_buf[1], rc_buf[2], rc_buf[3]]);
            let top = i32::from_le_bytes([rc_buf[4], rc_buf[5], rc_buf[6], rc_buf[7]]);
            let right = i32::from_le_bytes([rc_buf[8], rc_buf[9], rc_buf[10], rc_buf[11]]);
            let bottom = i32::from_le_bytes([rc_buf[12], rc_buf[13], rc_buf[14], rc_buf[15]]);
            if client_x < left || client_x >= right || client_y < top || client_y >= bottom {
                continue;
            }

            let dw_data = usize::from_le_bytes([
                btn_buf[16], btn_buf[17], btn_buf[18], btn_buf[19],
                btn_buf[20], btn_buf[21], btn_buf[22], btn_buf[23],
            ]);
            if dw_data == 0 {
                continue;
            }
            if ReadProcessMemory(
                hproc,
                dw_data as *const c_void,
                td_buf.as_mut_ptr().cast(),
                td_buf.len(),
                Some(&mut read),
            )
            .is_err()
            {
                continue;
            }
            let raw_hwnd = u64::from_le_bytes([
                td_buf[0], td_buf[1], td_buf[2], td_buf[3],
                td_buf[4], td_buf[5], td_buf[6], td_buf[7],
            ]);
            let uid = u32::from_le_bytes([td_buf[8], td_buf[9], td_buf[10], td_buf[11]]);
            let callback_msg = u32::from_le_bytes([td_buf[12], td_buf[13], td_buf[14], td_buf[15]]);
            let version = u32::from_le_bytes([td_buf[20], td_buf[21], td_buf[22], td_buf[23]]);
            if raw_hwnd != 0 && callback_msg != 0 {
                found = Some(TrayIconTarget {
                    owner_hwnd: HWND(raw_hwnd as usize as *mut c_void),
                    uid,
                    callback_msg,
                    version,
                });
                break;
            }
        }

        let _ = VirtualFreeEx(hproc, remote, 0, MEM_RELEASE);
        let _ = CloseHandle(hproc);
        found
    }
}

/// Invokes the UI Automation `InvokePattern` of the `TrayNotifyWnd` descendant at `(sx, sy)`.
/// Used for Windows 10 XAML flyout icons (Volume, Network, Windows Update, Show Desktop) without
/// moving the cursor.
fn invoke_uia_button_at(notify: HWND, sx: i32, sy: i32) -> bool {
    // SAFETY: Standard MTA COM UI Automation call confined to this worker thread.
    unsafe {
        let com_ok = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
        let res = (|| -> Option<bool> {
            let uia: IUIAutomation = CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).ok()?;
            let root = uia.ElementFromHandle(notify).ok()?;
            let cond = uia.CreateTrueCondition().ok()?;
            let arr = root.FindAll(TreeScope_Descendants, &cond).ok()?;
            let len = arr.Length().ok()?;
            let mut best_area = i64::MAX;
            let mut best_invoke: Option<IUIAutomationInvokePattern> = None;

            for i in 0..len {
                let Ok(el) = arr.GetElement(i) else { continue };
                let Ok(r) = el.CurrentBoundingRectangle() else { continue };
                let w = r.right - r.left;
                let h = r.bottom - r.top;
                if w <= 0 || h <= 0 {
                    continue;
                }
                if sx >= r.left && sx < r.right && sy >= r.top && sy < r.bottom {
                    let Ok(pat_unk) = el.GetCurrentPattern(UIA_InvokePatternId) else { continue };
                    let Ok(inv) = pat_unk.cast::<IUIAutomationInvokePattern>() else { continue };
                    let area = i64::from(w) * i64::from(h);
                    if area <= best_area {
                        best_area = area;
                        best_invoke = Some(inv);
                    }
                }
            }
            if let Some(inv) = best_invoke {
                Some(inv.Invoke().is_ok())
            } else {
                Some(false)
            }
        })();
        if com_ok {
            CoUninitialize();
        }
        res.unwrap_or(false)
    }
}

fn allow_target_foreground(hwnd: HWND) {
    // SAFETY: Grants the tray icon owner permission to bring its window/menu to the foreground.
    unsafe {
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid != 0 {
            let _ = AllowSetForegroundWindow(pid);
        }
    }
}

fn dispatch_tray_icon_callback(icon: TrayIconTarget, click_x: i32, click_y: i32, kind: ClickKind) {
    allow_target_foreground(icon.owner_hwnd);
    // SAFETY: Posts documented `Shell_NotifyIcon` callback messages directly to the tray icon's owner HWND.
    unsafe {
        if icon.version >= 4 {
            let wp = WPARAM(pack_i16_pair(click_x, click_y));
            let send = |msg_id: u32| {
                let lp = LPARAM(pack_i16_pair(msg_id as i32, icon.uid as i32) as isize);
                let _ = PostMessageW(Some(icon.owner_hwnd), icon.callback_msg, wp, lp);
            };
            match kind {
                ClickKind::Left => {
                    send(WM_LBUTTONDOWN);
                    send(WM_LBUTTONUP);
                    send(NIN_SELECT);
                }
                ClickKind::LeftDouble => {
                    send(WM_LBUTTONDBLCLK);
                    send(WM_LBUTTONUP);
                    send(NIN_SELECT);
                }
                ClickKind::Right => {
                    send(WM_RBUTTONDOWN);
                    thread::sleep(Duration::from_millis(8));
                    send(WM_RBUTTONUP);
                    send(WM_CONTEXTMENU);
                }
                ClickKind::Middle => {
                    send(WM_MBUTTONDOWN);
                    send(WM_MBUTTONUP);
                }
            }
        } else {
            let wp = WPARAM(icon.uid as usize);
            let send = |msg_id: u32| {
                let _ = PostMessageW(Some(icon.owner_hwnd), icon.callback_msg, wp, LPARAM(msg_id as isize));
            };
            match kind {
                ClickKind::Left => {
                    send(WM_LBUTTONDOWN);
                    thread::sleep(Duration::from_millis(8));
                    send(WM_LBUTTONUP);
                }
                ClickKind::LeftDouble => {
                    send(WM_LBUTTONDBLCLK);
                    send(WM_LBUTTONUP);
                }
                ClickKind::Right => {
                    send(WM_RBUTTONDOWN);
                    thread::sleep(Duration::from_millis(8));
                    send(WM_RBUTTONUP);
                    send(WM_CONTEXTMENU);
                }
                ClickKind::Middle => {
                    send(WM_MBUTTONDOWN);
                    send(WM_MBUTTONUP);
                }
            }
        }
    }
}

/// Enumerates exact interactive slot rectangles inside `TrayNotifyWnd` in mirror-local coordinates
/// so hover/pressed highlights match native Windows 10 tray tiles 1-to-1.
fn compute_tray_slots(notify: HWND, src_rect: RECT, dst_rect: RECT) -> Vec<RECT> {
    let src_w = (src_rect.right - src_rect.left).max(1);
    let src_h = (src_rect.bottom - src_rect.top).max(1);
    let dst_w = (dst_rect.right - dst_rect.left).max(1);
    let dst_h = (dst_rect.bottom - dst_rect.top).max(1);
    let off_x = (dst_w - src_w).max(0);
    let off_y = (dst_h - src_h).max(0) / 2;

    struct State {
        src_left: i32,
        src_top: i32,
        off_x: i32,
        off_y: i32,
        dst_h: i32,
        slots: Vec<RECT>,
        has_input_btn: bool,
        input_container: Option<RECT>,
    }

    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let st = unsafe { &mut *(lparam.0 as *mut State) };
        if !unsafe { IsWindowVisible(hwnd) }.as_bool() {
            return BOOL(1);
        }
        let mut r = RECT::default();
        if unsafe { GetWindowRect(hwnd, &mut r) }.is_err() || r.right <= r.left || r.bottom <= r.top
        {
            return BOOL(1);
        }
        let cls = win32_api::get_class_name(hwnd);
        let to_local = |sr: RECT| RECT {
            left: sr.left - st.src_left + st.off_x,
            top: (sr.top - st.src_top + st.off_y).clamp(0, st.dst_h),
            right: sr.right - st.src_left + st.off_x,
            bottom: (sr.bottom - st.src_top + st.off_y).clamp(0, st.dst_h),
        };
        match cls.as_str() {
            "Button" | "TrayClockWClass" | "TrayShowDesktopButtonWClass" => {
                st.slots.push(to_local(r));
            }
            "InputIndicatorButton" => {
                st.has_input_btn = true;
                st.slots.push(to_local(r));
            }
            "TrayInputIndicatorWClass" => {
                st.input_container = Some(to_local(r));
            }
            "ToolbarWindow32" => {
                for br in read_toolbar_item_rects(hwnd) {
                    st.slots.push(RECT {
                        left: (r.left + br.left) - st.src_left + st.off_x,
                        top: 0,
                        right: (r.left + br.right) - st.src_left + st.off_x,
                        bottom: st.dst_h,
                    });
                }
            }
            _ => {}
        }
        BOOL(1)
    }

    let mut st = State {
        src_left: src_rect.left,
        src_top: src_rect.top,
        off_x,
        off_y,
        dst_h,
        slots: Vec::with_capacity(12),
        has_input_btn: false,
        input_container: None,
    };
    // SAFETY: Enumerates visible child controls of `TrayNotifyWnd`.
    unsafe {
        let _ = EnumChildWindows(Some(notify), Some(enum_proc), LPARAM(&mut st as *mut _ as isize));
    }
    if !st.has_input_btn
        && let Some(rc) = st.input_container
    {
        st.slots.push(rc);
    }
    st.slots
}

fn read_toolbar_item_rects(toolbar: HWND) -> Vec<RECT> {
    let mut rects = Vec::new();
    // SAFETY: Reads visible toolbar button rectangles via `TB_GETBUTTON`/`TB_GETITEMRECT`.
    unsafe {
        let mut pid = 0u32;
        GetWindowThreadProcessId(toolbar, Some(&mut pid));
        if pid == 0 {
            return rects;
        }
        let count = SendMessageW(toolbar, TB_BUTTONCOUNT, Some(WPARAM(0)), Some(LPARAM(0))).0 as usize;
        if count == 0 || count > 128 {
            return rects;
        }
        let Ok(hproc) = OpenProcess(PROCESS_VM_READ | PROCESS_VM_OPERATION, false, pid) else {
            return rects;
        };
        let remote = VirtualAllocEx(hproc, None, 64, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE);
        if remote.is_null() {
            let _ = CloseHandle(hproc);
            return rects;
        }
        let mut btn_buf = [0u8; 32];
        let mut rc_buf = [0u8; 16];
        let mut read = 0usize;
        for i in 0..count {
            if SendMessageW(toolbar, TB_GETBUTTON, Some(WPARAM(i)), Some(LPARAM(remote as isize))).0 == 0
                || ReadProcessMemory(hproc, remote, btn_buf.as_mut_ptr().cast(), btn_buf.len(), Some(&mut read)).is_err()
            {
                continue;
            }
            if (btn_buf[8] as u32 & TBSTATE_HIDDEN) != 0 {
                continue;
            }
            if SendMessageW(toolbar, TB_GETITEMRECT, Some(WPARAM(i)), Some(LPARAM(remote as isize))).0 == 0
                || ReadProcessMemory(hproc, remote, rc_buf.as_mut_ptr().cast(), rc_buf.len(), Some(&mut read)).is_err()
            {
                continue;
            }
            let r = RECT {
                left: i32::from_le_bytes([rc_buf[0], rc_buf[1], rc_buf[2], rc_buf[3]]),
                top: i32::from_le_bytes([rc_buf[4], rc_buf[5], rc_buf[6], rc_buf[7]]),
                right: i32::from_le_bytes([rc_buf[8], rc_buf[9], rc_buf[10], rc_buf[11]]),
                bottom: i32::from_le_bytes([rc_buf[12], rc_buf[13], rc_buf[14], rc_buf[15]]),
            };
            if r.right > r.left && r.bottom > r.top {
                rects.push(r);
            }
        }
        let _ = VirtualFreeEx(hproc, remote, 0, MEM_RELEASE);
        let _ = CloseHandle(hproc);
    }
    rects
}

fn is_relocatable_popup_class(cls: &str) -> bool {
    matches!(
        cls,
        "NotifyIconOverflowWindow"
            | "Windows.UI.Core.CoreWindow"
            | "Xaml_WindowedPopupClass"
            | "Shell_InputSwitchTopLevelWindow"
            | "#32768"
            | "TopLevelWindowForOverflowXamlIsland"
    )
}

/// Enumerates ALL top-level windows across every Z-order band (including Windows 10 UWP
/// `ZBID_SYSTEM_TOOLS` flyouts like Volume, Network, and Clock that `EnumWindows` skips!).
fn for_each_top_window(mut f: impl FnMut(HWND) -> bool) {
    // SAFETY: Standard `FindWindowExW` sibling traversal across the desktop's top-level windows.
    unsafe {
        let mut cur: Option<HWND> = None;
        for _ in 0..4096 {
            let Ok(next) = FindWindowExW(None, cur, PCWSTR::null(), PCWSTR::null()) else {
                break;
            };
            if next.is_invalid() {
                break;
            }
            if !f(next) {
                break;
            }
            cur = Some(next);
        }
    }
}

fn snapshot_visible_popups() -> HashSet<u64> {
    let mut set = HashSet::new();
    for_each_top_window(|hwnd| {
        if !unsafe { IsWindowVisible(hwnd) }.as_bool() || win32_api::is_window_cloaked(hwnd) {
            return true;
        }
        let cls = win32_api::get_class_name(hwnd);
        if is_relocatable_popup_class(&cls) {
            set.insert(win32_api::hwnd_to_u64(hwnd));
        }
        true
    });
    set
}

fn find_new_popup_outside(before: &HashSet<u64>, target_work: RECT) -> Option<(HWND, RECT, bool)> {
    let target_w = (target_work.right - target_work.left).max(1);
    let target_h = (target_work.bottom - target_work.top).max(1);
    let mut found: Option<(HWND, RECT, bool)> = None;

    for_each_top_window(|hwnd| {
        if !unsafe { IsWindowVisible(hwnd) }.as_bool() || win32_api::is_window_cloaked(hwnd) {
            return true;
        }
        let id = win32_api::hwnd_to_u64(hwnd);
        if before.contains(&id) {
            return true;
        }
        let cls = win32_api::get_class_name(hwnd);
        if !is_relocatable_popup_class(&cls) {
            return true;
        }
        let mut r = RECT::default();
        if unsafe { GetWindowRect(hwnd, &mut r) }.is_err() {
            return true;
        }
        let w = r.right - r.left;
        let h = r.bottom - r.top;
        // Skip 1x1 shell host placeholders and full-monitor overlays (Start Menu / Text Input).
        if w < 40 || h < 40 {
            return true;
        }
        let is_core = cls == "Windows.UI.Core.CoreWindow";
        if is_core && w >= target_w - 40 && h >= target_h - 40 {
            return true;
        }
        let cx = (r.left + r.right) / 2;
        let cy = (r.top + r.bottom) / 2;
        let inside_target = cx >= target_work.left
            && cx <= target_work.right
            && cy >= target_work.top
            && cy <= target_work.bottom + 96;
        if !inside_target {
            found = Some((hwnd, r, is_core));
            return false;
        }
        true
    });
    found
}

/// Watches at 1ms cadence for a newly spawned system flyout/menu on the primary monitor and
/// relocates it cleanly onto the secondary monitor before DWM commits a visible frame on Monitor 1.
fn relocate_spawned_popup(
    before: HashSet<u64>,
    target_work: RECT,
    dst_rect: RECT,
    click_x: i32,
    known_overflow: Option<HWND>,
) {
    let start = Instant::now();
    let deadline = start + Duration::from_millis(650);
    let mut tracked: Option<(HWND, bool)> = None;
    let mut hold_until: Option<Instant> = None;

    while Instant::now() < deadline {
        if let Some((hwnd, is_core)) = tracked {
            if !win32_api::is_valid_window(hwnd)
                || !unsafe { IsWindowVisible(hwnd) }.as_bool()
                || win32_api::is_window_cloaked(hwnd)
            {
                break;
            }
            if let Some(r) = win32_api::get_window_rect(hwnd) {
                let cx = (r.left + r.right) / 2;
                if cx < target_work.left || cx > target_work.right {
                    move_popup_to_target(hwnd, r, target_work, dst_rect, click_x, is_core);
                }
            }
            if hold_until.is_some_and(|t| Instant::now() >= t) {
                break;
            }
        } else {
            if let Some(ov) = known_overflow
                && unsafe { IsWindowVisible(ov) }.as_bool()
                && !win32_api::is_window_cloaked(ov)
                && let Some(r) = win32_api::get_window_rect(ov)
                && (r.right - r.left) >= 40
            {
                move_popup_to_target(ov, r, target_work, dst_rect, click_x, false);
                tracked = Some((ov, false));
                hold_until = Some(Instant::now() + Duration::from_millis(240));
                continue;
            }
            if let Some((hwnd, r, is_core)) = find_new_popup_outside(&before, target_work) {
                move_popup_to_target(hwnd, r, target_work, dst_rect, click_x, is_core);
                tracked = Some((hwnd, is_core));
                hold_until = Some(Instant::now() + Duration::from_millis(260));
                continue;
            }
        }
        let sleep_ms = if start.elapsed() < Duration::from_millis(140) {
            1
        } else {
            5
        };
        thread::sleep(Duration::from_millis(sleep_ms));
    }
}

fn move_popup_to_target(
    hwnd: HWND,
    r: RECT,
    work: RECT,
    dst_rect: RECT,
    click_x: i32,
    align_right_edge: bool,
) {
    let w = (r.right - r.left).max(1);
    let h = (r.bottom - r.top).max(1);
    let max_x = (work.right - w).max(work.left);
    let new_x = if align_right_edge {
        max_x
    } else {
        (click_x - w / 2).clamp(work.left, max_x)
    };
    let max_y = (work.bottom - h).max(work.top);
    let new_y = (dst_rect.top - h).clamp(work.top, max_y);
    // SAFETY: Moves only newly-spawned flyout/menu window to the clicked secondary monitor.
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            None,
            new_x,
            new_y,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn forward_click(
    cmd_hwnd: HWND,
    tray_id: u64,
    src_notify_raw: u64,
    src_rect: RECT,
    dst_rect: RECT,
    lx: i32,
    ly: i32,
    kind: ClickKind,
) {
    let src_w = (src_rect.right - src_rect.left).max(1);
    let src_h = (src_rect.bottom - src_rect.top).max(1);
    let dst_w = (dst_rect.right - dst_rect.left).max(1);
    let dst_h = (dst_rect.bottom - dst_rect.top).max(1);

    let off_x = (dst_w - src_w).max(0);
    let off_y = (dst_h - src_h).max(0) / 2;
    let src_x = src_rect.left + (lx - off_x).clamp(0, src_w - 1);
    let src_y = src_rect.top + (ly - off_y).clamp(0, src_h - 1);
    let click_x = dst_rect.left + lx;
    let click_y = dst_rect.top + ly;
    let target_work = monitor_work_area(click_x, click_y);
    let cmd_raw = cmd_hwnd.0 as isize;
    // SAFETY: Snapshot foreground HWND and grant foreground permission right on click arrival.
    let prev_fg_raw = unsafe {
        let _ = AllowSetForegroundWindow(ASFW_ANY);
        GetForegroundWindow()
    }
    .0 as isize;

    thread::spawn(move || {
        let notify = HWND(src_notify_raw as usize as *mut c_void);
        if !win32_api::is_valid_window(notify) {
            return;
        }
        let before = snapshot_visible_popups();

        if let Some((child, child_rect, cls)) = find_child_at(notify, src_x, src_y) {
            let cx = (src_x - child_rect.left).max(0);
            let cy = (src_y - child_rect.top).max(0);
            let child_lp = LPARAM(pack_i16_pair(cx, cy) as isize);

            match cls.as_str() {
                "Button" => {
                    if matches!(kind, ClickKind::Left | ClickKind::LeftDouble) {
                        let overflow = unsafe {
                            FindWindowW(windows::core::w!("NotifyIconOverflowWindow"), PCWSTR::null())
                                .ok()
                                .filter(|h| !h.is_invalid())
                        };
                        let was_visible = overflow.is_some_and(|h| {
                            unsafe { IsWindowVisible(h) }.as_bool() && !win32_api::is_window_cloaked(h)
                        });
                        // SAFETY: Opens/toggles Explorer's overflow tray popup (`^`) without moving cursor.
                        unsafe {
                            let _ = PostMessageW(Some(child), BM_CLICK, WPARAM(0), LPARAM(0));
                        }
                        if !was_visible {
                            relocate_spawned_popup(before, target_work, dst_rect, click_x, overflow);
                        }
                    }
                }
                "ToolbarWindow32" => {
                    if let Some(icon) = find_toolbar_icon_at(child, cx, cy) {
                        let owner_cls = win32_api::get_class_name(icon.owner_hwnd);
                        let is_v4_left = icon.version >= 4 && matches!(kind, ClickKind::Left);
                        if is_v4_left {
                            if !invoke_uia_button_at(notify, src_x, src_y) {
                                dispatch_tray_icon_callback(icon, click_x, click_y, kind);
                            }
                            relocate_spawned_popup(before, target_work, dst_rect, click_x, None);
                        } else if owner_cls == "TrayiconMessageWindow"
                            && matches!(kind, ClickKind::Left)
                        {
                            // Task Manager minimizes to tray and restores on double-click; honor
                            // single click as well so secondary-tray clicks open it intuitively.
                            dispatch_tray_icon_callback(icon, click_x, click_y, ClickKind::LeftDouble);
                        } else {
                            dispatch_tray_icon_callback(icon, click_x, click_y, kind);
                            if matches!(kind, ClickKind::Right | ClickKind::Left) {
                                relocate_spawned_popup(before, target_work, dst_rect, click_x, None);
                            }
                        }
                    } else if matches!(kind, ClickKind::Left) {
                        let _ = invoke_uia_button_at(notify, src_x, src_y);
                        relocate_spawned_popup(before, target_work, dst_rect, click_x, None);
                    }
                }
                "TrayClockWClass" => {
                    match kind {
                        ClickKind::Left | ClickKind::LeftDouble => {
                            // Prefer the secondary taskbar's native hidden ClockButton so Windows
                            // spawns the Clock/Calendar flyout directly on the secondary monitor
                            // with zero flicker on the primary monitor.
                            let sec_tray = HWND(tray_id as usize as *mut c_void);
                            let sec_clock = win32_api::find_child_by_class(sec_tray, "ClockButton");
                            let target_clock = sec_clock.unwrap_or(child);
                            let lp = if sec_clock.is_some() {
                                LPARAM(pack_i16_pair(16, 16) as isize)
                            } else {
                                child_lp
                            };
                            // SAFETY: Posts direct click messages to Clock control without warping cursor.
                            unsafe {
                                let _ = PostMessageW(Some(target_clock), WM_MOUSEMOVE, WPARAM(0), lp);
                                let _ = PostMessageW(
                                    Some(target_clock),
                                    WM_LBUTTONDOWN,
                                    WPARAM(MK_LBUTTON_WP),
                                    lp,
                                );
                                thread::sleep(Duration::from_millis(12));
                                let _ = PostMessageW(Some(target_clock), WM_LBUTTONUP, WPARAM(0), lp);
                            }
                            relocate_spawned_popup(before, target_work, dst_rect, click_x, None);
                        }
                        ClickKind::Right => {
                            // SAFETY: Posts right-click + context menu to primary clock control.
                            unsafe {
                                let _ = PostMessageW(
                                    Some(child),
                                    WM_RBUTTONDOWN,
                                    WPARAM(MK_RBUTTON_WP),
                                    child_lp,
                                );
                                thread::sleep(Duration::from_millis(12));
                                let _ = PostMessageW(Some(child), WM_RBUTTONUP, WPARAM(0), child_lp);
                                let _ = PostMessageW(
                                    Some(child),
                                    WM_CONTEXTMENU,
                                    WPARAM(child.0 as usize),
                                    LPARAM(pack_i16_pair(click_x, click_y) as isize),
                                );
                            }
                            relocate_spawned_popup(before, target_work, dst_rect, click_x, None);
                        }
                        ClickKind::Middle => {}
                    }
                }
                "InputIndicatorButton" | "TrayInputIndicatorWClass" => {
                    if matches!(kind, ClickKind::Left | ClickKind::LeftDouble) {
                        let fg = HWND(prev_fg_raw as *mut c_void);
                        if win32_api::is_valid_window(fg) {
                            // SAFETY: Switches input language natively in the active foreground window.
                            unsafe {
                                let _ = PostMessageW(
                                    Some(fg),
                                    WM_INPUTLANGCHANGEREQUEST,
                                    WPARAM(INPUTLANGCHANGE_FORWARD),
                                    LPARAM(0),
                                );
                            }
                        }
                    }
                }
                "TrayShowDesktopButtonWClass" => {
                    if matches!(kind, ClickKind::Left | ClickKind::LeftDouble)
                        && !invoke_uia_button_at(notify, src_x, src_y)
                    {
                        // SAFETY: Fallback direct click on Show Desktop strip.
                        unsafe {
                            let _ = PostMessageW(
                                Some(child),
                                WM_LBUTTONDOWN,
                                WPARAM(MK_LBUTTON_WP),
                                child_lp,
                            );
                            thread::sleep(Duration::from_millis(12));
                            let _ = PostMessageW(Some(child), WM_LBUTTONUP, WPARAM(0), child_lp);
                        }
                    }
                }
                _ => {
                    if matches!(kind, ClickKind::Left) {
                        let _ = invoke_uia_button_at(notify, src_x, src_y);
                        relocate_spawned_popup(before, target_work, dst_rect, click_x, None);
                    }
                }
            }
        }

        for delay in [80u64, 240] {
            thread::sleep(Duration::from_millis(delay));
            // SAFETY: Valid hidden command window handle (if thread stopped, PostMessageW safely fails).
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(cmd_raw as *mut _)),
                    WM_FORCE_REDRAW,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
    });
}

fn register_classes() {
    REGISTER_ONCE.call_once(|| {
        // SAFETY: Registers mirror and command window classes once per process.
        unsafe {
            let hinst = GetModuleHandleW(None).unwrap_or_default();
            let cursor = LoadCursorW(None, IDC_ARROW).unwrap_or_default();
            let wc_mirror = WNDCLASSW {
                style: CS_DBLCLKS,
                lpfnWndProc: Some(mirror_wnd_proc),
                hInstance: hinst.into(),
                hCursor: cursor,
                lpszClassName: MIRROR_CLASS,
                ..Default::default()
            };
            let _ = RegisterClassW(&wc_mirror);

            let wc_cmd = WNDCLASSW {
                lpfnWndProc: Some(cmd_wnd_proc),
                hInstance: hinst.into(),
                lpszClassName: CMD_CLASS,
                ..Default::default()
            };
            let _ = RegisterClassW(&wc_cmd);
        }
    });
}

unsafe extern "system" fn cmd_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn slot_at(slots: &[RECT], lx: i32, ly: i32) -> Option<RECT> {
    slots
        .iter()
        .copied()
        .find(|r| lx >= r.left && lx < r.right && ly >= r.top && ly < r.bottom)
}

unsafe extern "system" fn mirror_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_SETCURSOR => {
            // SAFETY: Standard arrow cursor on hover.
            unsafe {
                if let Ok(cur) = LoadCursorW(None, IDC_ARROW) {
                    let _ = SetCursor(Some(cur));
                }
            }
            LRESULT(1)
        }
        WM_MOUSEMOVE => {
            let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut WindowClickCtx;
            if !ptr.is_null() {
                let ctx = unsafe { &mut *ptr };
                if !ctx.tracking_leave {
                    let mut tme = TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    if unsafe { TrackMouseEvent(&mut tme) }.is_ok() {
                        ctx.tracking_leave = true;
                    }
                }
                let lx = (lparam.0 & 0xFFFF) as i16 as i32;
                let ly = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                let next = slot_at(&ctx.slots, lx, ly);
                if next != ctx.hover_rect {
                    ctx.hover_rect = next;
                    unsafe {
                        let _ = PostMessageW(Some(ctx.cmd_hwnd), WM_HOVER_REDRAW, WPARAM(0), LPARAM(0));
                    }
                }
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut WindowClickCtx;
            if !ptr.is_null() {
                let ctx = unsafe { &mut *ptr };
                ctx.tracking_leave = false;
                if ctx.hover_rect.is_some() || ctx.pressed {
                    ctx.hover_rect = None;
                    ctx.pressed = false;
                    unsafe {
                        let _ = PostMessageW(Some(ctx.cmd_hwnd), WM_HOVER_REDRAW, WPARAM(0), LPARAM(0));
                    }
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN => {
            let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut WindowClickCtx;
            if !ptr.is_null() {
                let ctx = unsafe { &mut *ptr };
                let lx = (lparam.0 & 0xFFFF) as i16 as i32;
                let ly = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                ctx.hover_rect = slot_at(&ctx.slots, lx, ly);
                ctx.pressed = true;
                unsafe {
                    let _ = PostMessageW(Some(ctx.cmd_hwnd), WM_HOVER_REDRAW, WPARAM(0), LPARAM(0));
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONUP | WM_RBUTTONUP | WM_MBUTTONUP | WM_LBUTTONDBLCLK => {
            // SAFETY: Reads `WindowClickCtx` attached in `create_mirror_window`.
            let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut WindowClickCtx;
            if !ptr.is_null() {
                let ctx = unsafe { &mut *ptr };
                let lx = (lparam.0 & 0xFFFF) as i16 as i32;
                let ly = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                if ctx.pressed {
                    ctx.pressed = false;
                    unsafe {
                        let _ = PostMessageW(Some(ctx.cmd_hwnd), WM_HOVER_REDRAW, WPARAM(0), LPARAM(0));
                    }
                }
                let kind = match msg {
                    WM_RBUTTONUP => ClickKind::Right,
                    WM_MBUTTONUP => ClickKind::Middle,
                    WM_LBUTTONDBLCLK => ClickKind::LeftDouble,
                    _ => ClickKind::Left,
                };
                forward_click(
                    ctx.cmd_hwnd,
                    ctx.tray_id,
                    ctx.src_notify_hwnd,
                    ctx.src_rect,
                    ctx.dst_rect,
                    lx,
                    ly,
                    kind,
                );
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slot_at_hits_matching_tile_and_misses_gaps() {
        let slots = vec![
            RECT { left: 0, top: 0, right: 24, bottom: 40 },
            RECT { left: 24, top: 0, right: 48, bottom: 40 },
            RECT { left: 100, top: 0, right: 166, bottom: 40 },
        ];
        assert_eq!(slot_at(&slots, 12, 20), Some(slots[0]));
        assert_eq!(slot_at(&slots, 24, 0), Some(slots[1]));
        assert_eq!(slot_at(&slots, 70, 20), None);
        assert_eq!(slot_at(&slots, 165, 39), Some(slots[2]));
        assert_eq!(slot_at(&slots, 166, 20), None);
    }

    #[test]
    fn detect_light_highlight_adapts_to_dark_and_light_taskbar_icons() {
        // White text/icons on dark taskbar -> use light hover highlight.
        let white_icons: Vec<u8> = [255u8, 255, 255, 255].repeat(32);
        assert!(detect_light_highlight(&white_icons));
        // Dark text/icons on light taskbar -> use dark hover highlight.
        let dark_icons: Vec<u8> = [20u8, 20, 20, 255].repeat(32);
        assert!(!detect_light_highlight(&dark_icons));
    }
}
