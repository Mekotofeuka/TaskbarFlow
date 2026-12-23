//! Native 1-to-1 clickable mirror of the primary system tray (`TrayNotifyWnd`) onto secondary
//! Windows 10 monitors (`Shell_SecondaryTrayWnd`). Runs a dedicated lightweight Win32 message loop
//! that sleeps on `GetMessageW` (0% CPU) when disabled.

use crate::display_mgr::tray_bgra_to_premul_overlay;
use crate::win32_api;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
    CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, HBITMAP,
    HDC, HGDIOBJ, ReleaseDC, SelectObject,
};
use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN,
    MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEINPUT, SendInput,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CS_DBLCLKS, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GWLP_USERDATA,
    GetCursorPos, GetMessageW, GetWindowLongPtrW, HWND_TOPMOST, IDC_ARROW, KillTimer, LoadCursorW,
    MA_NOACTIVATE, MSG, PW_RENDERFULLCONTENT, PostMessageW,
    PostQuitMessage, RegisterClassW, SWP_NOACTIVATE, SWP_SHOWWINDOW, SetCursor,
    SetCursorPos, SetTimer, SetWindowLongPtrW, SetWindowPos, TranslateMessage,
    ULW_ALPHA, UpdateLayeredWindow, WM_APP, WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_MBUTTONUP,
    WM_MOUSEACTIVATE, WM_RBUTTONUP, WM_SETCURSOR, WM_TIMER, WNDCLASSW, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};
use windows::core::PCWSTR;

const MIRROR_CLASS: PCWSTR = windows::core::w!("TaskbarFlow_TrayMirror");
const CMD_CLASS: PCWSTR = windows::core::w!("TaskbarFlow_TrayMirrorCmd");
const WM_SYNC_TARGETS: u32 = WM_APP + 1;
const WM_FORCE_REDRAW: u32 = WM_APP + 2;
const WM_STOP_THREAD: u32 = WM_APP + 3;
const TIMER_REFRESH_ID: usize = 1;
const TIMER_REFRESH_MS: u32 = 400;

static REGISTER_ONCE: Once = Once::new();
static CLICK_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Clone, PartialEq)]
pub struct MirrorTarget {
    pub tray_id: u64,
    pub dst_rect: RECT,
    pub src_notify_hwnd: u64,
    pub src_rect: RECT,
}

#[derive(Clone, Copy)]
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

        // Wait briefly for command HWND creation (typically <1ms).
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
}

struct WindowClickCtx {
    cmd_hwnd: HWND,
    src_rect: RECT,
    dst_rect: RECT,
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

    let mut windows: HashMap<u64, MirrorWindow> = HashMap::new();
    let mut timer_active = false;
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
                        apply_targets(cmd_hwnd, &mut windows, &targets, &mut timer_active);
                        redraw_all(&mut windows, true);
                        continue;
                    }
                    WM_FORCE_REDRAW => {
                        redraw_all(&mut windows, true);
                        continue;
                    }
                    WM_TIMER => {
                        if !windows.is_empty() {
                            redraw_all(&mut windows, false);
                        }
                        continue;
                    }
                    WM_STOP_THREAD => {
                        if timer_active {
                            let _ = KillTimer(Some(cmd_hwnd), TIMER_REFRESH_ID);
                        }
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
    shared.cmd_hwnd.store(0, Ordering::Release);
    windows.clear();
}

fn apply_targets(
    cmd_hwnd: HWND,
    windows: &mut HashMap<u64, MirrorWindow>,
    targets: &[MirrorTarget],
    timer_active: &mut bool,
) {
    let live_ids: Vec<u64> = targets.iter().map(|t| t.tray_id).collect();
    windows.retain(|id, _| live_ids.contains(id));

    for t in targets {
        if let Some(win) = windows.get_mut(&t.tray_id) {
            win.target = t.clone();
            // SAFETY: `ctx_box` is valid for the lifetime of `MirrorWindow`.
            unsafe {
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
}

fn create_mirror_window(cmd_hwnd: HWND, target: MirrorTarget) -> Option<MirrorWindow> {
    let ctx = Box::into_raw(Box::new(WindowClickCtx {
        cmd_hwnd,
        src_rect: target.src_rect,
        dst_rect: target.dst_rect,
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
    })
}

fn redraw_all(windows: &mut HashMap<u64, MirrorWindow>, force: bool) {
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

    for win in windows.values_mut() {
        let dst_w = (win.target.dst_rect.right - win.target.dst_rect.left).max(1);
        let dst_h = (win.target.dst_rect.bottom - win.target.dst_rect.top).max(1);
        let pos = (win.target.dst_rect.left, win.target.dst_rect.top);
        let sz = (dst_w, dst_h);

        if !force && win.last_hash == hash && win.last_size == sz && win.last_pos == pos {
            continue;
        }
        if present_mirror(win.hwnd, pos.0, pos.1, dst_w, dst_h, src_w, src_h, &premul) {
            win.last_hash = hash;
            win.last_size = sz;
            win.last_pos = pos;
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
) -> bool {
    // SAFETY: Allocates a transient DIB sized to `(dst_w, dst_h)`, blits centered tray pixels,
    // updates the layered overlay with per-pixel alpha, and frees GDI handles immediately.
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
        // Fill with alpha=1 transparent pixels so every point in the mirror catches clicks.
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

unsafe fn create_top_down_dib(hdc: HDC, w: i32, h: i32) -> (HBITMAP, *mut core::ffi::c_void) {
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
    let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
    let dib = unsafe {
        CreateDIBSection(Some(hdc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0).unwrap_or_default()
    };
    (dib, bits)
}

fn forward_click(cmd_hwnd: HWND, src_rect: RECT, dst_rect: RECT, lx: i32, ly: i32, kind: ClickKind) {
    if CLICK_IN_FLIGHT.swap(true, Ordering::AcqRel) {
        return;
    }
    let src_w = (src_rect.right - src_rect.left).max(1);
    let src_h = (src_rect.bottom - src_rect.top).max(1);
    let dst_w = (dst_rect.right - dst_rect.left).max(1);
    let dst_h = (dst_rect.bottom - dst_rect.top).max(1);

    let off_x = (dst_w - src_w).max(0);
    let off_y = (dst_h - src_h).max(0) / 2;
    let mapped_x = src_rect.left + (lx - off_x).clamp(0, src_w - 1);
    let mapped_y = src_rect.top + (ly - off_y).clamp(0, src_h - 1);
    let cmd_raw = cmd_hwnd.0 as isize;

    thread::spawn(move || {
        // SAFETY: Saves cursor position, routes a real Win32 mouse click to the exact 1-to-1
        // pixel on the primary `TrayNotifyWnd`, then restores the cursor back to the secondary monitor.
        unsafe {
            let mut orig = POINT::default();
            let have_orig = GetCursorPos(&mut orig).is_ok();
            let _ = SetCursorPos(mapped_x, mapped_y);
            thread::sleep(Duration::from_millis(6));

            let send_pair = |down, up| {
                let inputs = [
                    INPUT {
                        r#type: INPUT_MOUSE,
                        Anonymous: INPUT_0 {
                            mi: MOUSEINPUT {
                                dwFlags: down,
                                ..Default::default()
                            },
                        },
                    },
                    INPUT {
                        r#type: INPUT_MOUSE,
                        Anonymous: INPUT_0 {
                            mi: MOUSEINPUT {
                                dwFlags: up,
                                ..Default::default()
                            },
                        },
                    },
                ];
                let _ = SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
            };

            match kind {
                ClickKind::Left => send_pair(MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
                ClickKind::Right => send_pair(MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
                ClickKind::Middle => send_pair(MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
                ClickKind::LeftDouble => {
                    send_pair(MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP);
                    thread::sleep(Duration::from_millis(25));
                    send_pair(MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP);
                }
            }

            thread::sleep(Duration::from_millis(18));
            if have_orig {
                let _ = SetCursorPos(orig.x, orig.y);
            }
        }
        CLICK_IN_FLIGHT.store(false, Ordering::Release);

        // Prompt immediate redraws so tray state changes (volume/lang/icons) reflect right away.
        for delay in [90u64, 280] {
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
        WM_LBUTTONUP | WM_RBUTTONUP | WM_MBUTTONUP | WM_LBUTTONDBLCLK => {
            // SAFETY: Reads `WindowClickCtx` attached in `create_mirror_window`.
            let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const WindowClickCtx;
            if !ptr.is_null() {
                let ctx = unsafe { &*ptr };
                let lx = (lparam.0 & 0xFFFF) as i16 as i32;
                let ly = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                let kind = match msg {
                    WM_RBUTTONUP => ClickKind::Right,
                    WM_MBUTTONUP => ClickKind::Middle,
                    WM_LBUTTONDBLCLK => ClickKind::LeftDouble,
                    _ => ClickKind::Left,
                };
                forward_click(ctx.cmd_hwnd, ctx.src_rect, ctx.dst_rect, lx, ly, kind);
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

