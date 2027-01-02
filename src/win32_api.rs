use crate::config::{RgbaColor, TaskbarStyleMode};
use std::ffi::c_void;
use std::sync::OnceLock;
use windows::Win32::Foundation::{COLORREF, CloseHandle, HANDLE, HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWMWA_CLOAK, DWMWA_CLOAKED, DWMWA_EXCLUDED_FROM_PEEK, DWMWA_EXTENDED_FRAME_BOUNDS,
    DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
    DwmExtendFrameIntoClientArea, DwmFlush, DwmGetWindowAttribute, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    CombineRgn, CreateRectRgn, CreateRoundRectRgn, CreateSolidBrush, DeleteObject,
    GetMonitorInfoW, GetWindowRgnBox, HGDIOBJ, HRGN, MONITOR_DEFAULTTONEAREST, MONITORINFOEXW,
    MonitorFromPoint, MonitorFromWindow, RGN_OR, SetWindowRgn,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
use windows::Win32::System::ProcessStatus::{
    EmptyWorkingSet, GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
};
use windows::Win32::Storage::FileSystem::{
    MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
};
use windows::Win32::System::Threading::{
    CreateEventW, GetCurrentProcess, INFINITE, SetEvent,
};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Accessibility::{
    AccessibleChildren, AccessibleObjectFromWindow, IAccessible,
};
use windows::Win32::UI::Controls::MARGINS;
use windows::Win32::UI::Shell::{
    ITaskbarList2, SetCurrentProcessExplicitAppUserModelID, TaskbarList,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, ChangeWindowMessageFilterEx, DisableProcessWindowsGhosting,
    DispatchMessageW, EnumWindows, FindWindowExW, FindWindowW, GCLP_HBRBACKGROUND, GW_HWNDNEXT,
    GW_HWNDPREV, GW_OWNER, GWL_EXSTYLE, GWL_STYLE, GetClassNameW, GetForegroundWindow,
    GetSystemMetrics, GetTopWindow, GetWindow, GetWindowLongPtrW, GetWindowPlacement,
    GetWindowRect, GetWindowThreadProcessId, HICON, HWND_TOPMOST, ICON_BIG, ICON_SMALL,
    IDI_APPLICATION, IMAGE_ICON, IsHungAppWindow, IsIconic, IsWindow, IsWindowVisible, IsZoomed,
    LR_DEFAULTSIZE, LR_SHARED, LWA_ALPHA, LoadIconW, LoadImageW, MSG, MSGFLT_ALLOW,
    MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx, OBJID_CLIENT, PM_REMOVE, PeekMessageW,
    PostMessageW, QS_ALLINPUT, SM_CXICON, SM_CXSMICON, SW_HIDE,
    SW_SHOW, SW_SHOWMAXIMIZED, SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSENDCHANGING,
    SWP_NOSIZE, SWP_NOZORDER, SendMessageW, SetClassLongPtrW,
    SetLayeredWindowAttributes, SetWindowLongPtrW, SetWindowPos, ShowWindowAsync, TranslateMessage,
    WINDOWPLACEMENT, WM_DWMCOLORIZATIONCOLORCHANGED, WM_DWMCOMPOSITIONCHANGED, WM_SETICON,
    WM_THEMECHANGED, WS_CAPTION, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_EX_TRANSPARENT, WS_VISIBLE,
};
use windows::core::{BOOL, Interface, PCWSTR};

pub const ROLE_SYSTEM_TOOLBAR: i32 = 22;
const ROLE_SYSTEM_WHITESPACE: i32 = 59;
const STATE_SYSTEM_INVISIBLE: i32 = 0x8000;
const STATE_SYSTEM_HASPOPUP: i32 = 0x4000_0000;

#[repr(C)]
#[derive(Clone, Copy)]
struct AccentPolicy {
    accent_state: u32,
    accent_flags: u32,
    gradient_color: u32,
    animation_id: u32,
}

#[repr(C)]
struct WindowCompositionAttributeData {
    attribute: u32,
    data: *mut c_void,
    size_of_data: usize,
}

const WCA_ACCENT_POLICY: u32 = 19;

type SetWindowCompositionAttributeFn =
    unsafe extern "system" fn(HWND, *mut WindowCompositionAttributeData) -> BOOL;

fn load_set_wca() -> Option<SetWindowCompositionAttributeFn> {
    static FN_PTR: OnceLock<Option<SetWindowCompositionAttributeFn>> = OnceLock::new();
    *FN_PTR.get_or_init(|| {
        // SAFETY: user32.dll is always loaded in GUI processes; symbol name is NUL-terminated ASCII.
        unsafe {
            let hmod = GetModuleHandleW(windows::core::w!("user32.dll")).ok()?;
            let proc = GetProcAddress(hmod, windows::core::s!("SetWindowCompositionAttribute"))?;
            Some(std::mem::transmute::<
                unsafe extern "system" fn() -> isize,
                SetWindowCompositionAttributeFn,
            >(proc))
        }
    })
}

/// RAII owner for a GDI HRGN. Automatically calls DeleteObject on drop unless ownership
/// was transferred to Windows via `into_raw()` (e.g. after a successful `SetWindowRgn`).
pub struct OwnedRegion(HRGN);

impl OwnedRegion {
    pub fn rect(left: i32, top: i32, right: i32, bottom: i32) -> Option<Self> {
        // SAFETY: CreateRectRgn returns a new GDI region handle or null on failure.
        let rgn = unsafe { CreateRectRgn(left, top, right, bottom) };
        if rgn.is_invalid() { None } else { Some(Self(rgn)) }
    }

    pub fn round_rect(
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
        radius: i32,
    ) -> Option<Self> {
        let w = (right - left).max(1);
        let h = (bottom - top).max(1);
        let diam = (radius.max(0) * 2).min(w).min(h);
        // CreateRoundRectRgn treats right/bottom as exclusive-1 in GDI; +1 keeps the exact
        // bottom/right screen pixel rows clickable (Fitts's law).
        // SAFETY: CreateRoundRectRgn returns a new GDI region handle or null on failure.
        let rgn = unsafe { CreateRoundRectRgn(left, top, right + 1, bottom + 1, diam, diam) };
        if rgn.is_invalid() { None } else { Some(Self(rgn)) }
    }

    pub fn union_with(&mut self, other: &OwnedRegion) {
        // SAFETY: Both handles are valid live HRGNs owned by OwnedRegion.
        unsafe {
            let _ = CombineRgn(Some(self.0), Some(self.0), Some(other.0), RGN_OR);
        }
    }

    /// Applies this region to `hwnd`. On success Windows takes ownership of the HRGN;
    /// on failure Drop cleans it up.
    pub fn apply_to(self, hwnd: HWND) -> bool {
        // SAFETY: hwnd is validated by caller; self.0 is a valid HRGN.
        let res = unsafe { SetWindowRgn(hwnd, Some(self.0), true) };
        if res != 0 {
            std::mem::forget(self);
            true
        } else {
            false
        }
    }
}

impl Drop for OwnedRegion {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: self.0 is owned exclusively by this struct and not transferred to Windows.
            unsafe {
                let _ = DeleteObject(HGDIOBJ(self.0.0));
            }
        }
    }
}

pub fn clear_window_region(hwnd: HWND) {
    // Skip SetWindowRgn(None, true) when no region is set so Explorer doesn't perform
    // an unnecessary synchronous redraw on Shell_TrayWnd during startup.
    // SAFETY: GetWindowRgnBox returns 0 (ERROR) when `hwnd` has no custom region.
    unsafe {
        let mut box_rect = RECT::default();
        if GetWindowRgnBox(hwnd, &mut box_rect).0 != 0 {
            let _ = SetWindowRgn(hwnd, None, true);
        }
    }
}

pub fn hwnd_to_u64(hwnd: HWND) -> u64 {
    hwnd.0 as usize as u64
}

pub fn is_valid_window(hwnd: HWND) -> bool {
    // SAFETY: IsWindow safely accepts any HWND value.
    !hwnd.is_invalid() && unsafe { IsWindow(Some(hwnd)).as_bool() }
}

pub fn get_class_name(hwnd: HWND) -> String {
    let mut buf = [0u16; 128];
    // SAFETY: buf is valid writable memory of length 128.
    let len = unsafe { GetClassNameW(hwnd, &mut buf) };
    if len <= 0 {
        String::new()
    } else {
        String::from_utf16_lossy(&buf[..len as usize])
    }
}

pub fn find_window_by_class(class_name: &str) -> Option<HWND> {
    let wide: Vec<u16> = class_name.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: wide is NUL-terminated UTF-16.
    let hwnd = unsafe { FindWindowW(PCWSTR(wide.as_ptr()), PCWSTR::null()) }.ok()?;
    if hwnd.is_invalid() { None } else { Some(hwnd) }
}

pub fn find_child_by_class(parent: HWND, class_name: &str) -> Option<HWND> {
    let wide: Vec<u16> = class_name.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: wide is NUL-terminated UTF-16.
    let hwnd =
        unsafe { FindWindowExW(Some(parent), None, PCWSTR(wide.as_ptr()), PCWSTR::null()) }
            .ok()?;
    if hwnd.is_invalid() { None } else { Some(hwnd) }
}

pub fn get_window_rect(hwnd: HWND) -> Option<RECT> {
    let mut r = RECT::default();
    // SAFETY: r is valid writable RECT.
    unsafe { GetWindowRect(hwnd, &mut r) }.ok()?;
    Some(r)
}

/// Returns the visible DWM frame bounds (excluding invisible 8px Win10 resize shadows),
/// falling back to `GetWindowRect` if DWM is unavailable.
pub fn get_extended_frame_bounds(hwnd: HWND) -> Option<RECT> {
    let mut r = RECT::default();
    // SAFETY: r is a valid writable RECT out-param for DWMWA_EXTENDED_FRAME_BOUNDS.
    let ok = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&mut r as *mut RECT).cast(),
            std::mem::size_of::<RECT>() as u32,
        )
    };
    if ok.is_ok() && r.right > r.left && r.bottom > r.top {
        Some(r)
    } else {
        get_window_rect(hwnd)
    }
}

/// Loads the embedded application icon (RT_GROUP_ICON ID = 1) at the requested pixel size.
pub fn load_embedded_icon(size: i32) -> HICON {
    // MAKEINTRESOURCEW(1): winresource embeds `assets/icon.ico` under integer resource ID 1.
    let res_id = PCWSTR(std::ptr::without_provenance::<u16>(1));
    // SAFETY: Standard Win32 resource icon lookup with fallback to IDI_APPLICATION.
    unsafe {
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        if let Ok(h) = LoadImageW(
            Some(hinst.into()),
            res_id,
            IMAGE_ICON,
            size,
            size,
            LR_SHARED,
        ) && !h.is_invalid()
        {
            return HICON(h.0);
        }
        if let Ok(h) = LoadImageW(
            Some(hinst.into()),
            res_id,
            IMAGE_ICON,
            0,
            0,
            LR_SHARED | LR_DEFAULTSIZE,
        ) && !h.is_invalid()
        {
            return HICON(h.0);
        }
        LoadIconW(None, IDI_APPLICATION).unwrap_or_default()
    }
}

/// Assigns crisp small (titlebar) and big (taskbar/Alt+Tab) embedded icons to a window.
pub fn apply_window_icon(hwnd: HWND) {
    // SAFETY: GetSystemMetrics and SendMessageW(WM_SETICON) are safe on our own window.
    unsafe {
        let sm = GetSystemMetrics(SM_CXSMICON).max(16);
        let lg = GetSystemMetrics(SM_CXICON).max(32);
        let h_sm = load_embedded_icon(sm);
        let h_lg = load_embedded_icon(lg);
        if !h_sm.is_invalid() {
            let _ = SendMessageW(hwnd, WM_SETICON, Some(WPARAM(ICON_SMALL as usize)), Some(LPARAM(h_sm.0 as isize)));
        }
        if !h_lg.is_invalid() {
            let _ = SendMessageW(hwnd, WM_SETICON, Some(WPARAM(ICON_BIG as usize)), Some(LPARAM(h_lg.0 as isize)));
        }
    }
}

/// Drains pending Win32 messages on the current COM-STA thread (needed for Liquid Glass overlays).
pub fn pump_thread_messages() {
    let mut msg = MSG::default();
    // SAFETY: Standard non-blocking thread message pump.
    unsafe {
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

pub fn set_window_pos_xy(hwnd: HWND, x: i32, y: i32) {
    let flags = SWP_NOSIZE | SWP_ASYNCWINDOWPOS | SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOSENDCHANGING;
    // SAFETY: SetWindowPos with SWP_ASYNCWINDOWPOS never deadlocks on cross-process Explorer HWNDs.
    unsafe {
        let _ = SetWindowPos(hwnd, None, x, y, 0, 0, flags);
    }
}

pub fn disable_ghosting() {
    // SAFETY: Standard process-wide opt-out of Win32 window ghosting.
    unsafe {
        DisableProcessWindowsGhosting();
    }
}

pub fn set_app_user_model_id() {
    // SAFETY: Registers a stable AUMID so Windows groups Studio window & icon consistently.
    unsafe {
        let _ = SetCurrentProcessExplicitAppUserModelID(windows::core::w!("TaskbarFlow.Studio"));
    }
}

pub fn allow_message_through_uipi(hwnd: HWND, msg: u32) {
    // SAFETY: Allows IPC / TaskbarCreated even if daemon was launched elevated.
    unsafe {
        let _ = ChangeWindowMessageFilterEx(hwnd, msg, MSGFLT_ALLOW, None);
    }
}

pub fn allow_child_foreground(pid: u32) {
    // SAFETY: Permits newly spawned Studio UI process to take foreground focus cleanly.
    unsafe {
        let _ = AllowSetForegroundWindow(pid);
    }
}

pub fn is_hung_window(hwnd: HWND) -> bool {
    // SAFETY: Non-blocking kernel-state check for unresponsive foreign windows.
    unsafe { IsHungAppWindow(hwnd).as_bool() }
}

pub fn find_explorer_pid() -> Option<u32> {
    let tray = find_window_by_class("Shell_TrayWnd")?;
    let mut pid = 0u32;
    // SAFETY: Standard Win32 PID query on taskbar HWND.
    unsafe {
        GetWindowThreadProcessId(tray, Some(&mut pid));
    }
    (pid != 0).then_some(pid)
}

/// Best-effort synchronous restore invoked from our panic hook so Explorer isn't left broken.
pub fn emergency_restore_taskbars() {
    crate::smart_autohide::emergency_restore_all();
    for (tray_hwnd, is_primary) in enumerate_taskbar_windows() {
        if !is_valid_window(tray_hwnd) {
            continue;
        }
        clear_window_region(tray_hwnd);
        set_window_opacity(tray_hwnd, 100);
        reset_taskbar_composition(tray_hwnd);
        if let Some(s) = find_child_by_class(tray_hwnd, "Start") {
            set_window_visible(s, true);
        }
        let cls = if is_primary { "TrayNotifyWnd" } else { "ClockButton" };
        if let Some(t) = find_child_by_class(tray_hwnd, cls) {
            set_window_visible(t, true);
        }
    }
    crate::flyouts::previews::set_native_thumbnail_cloaked(false);
    crate::flyouts::tray_overflow::set_native_overflow_cloaked(false);
}

/// Returns true when an auto-hide taskbar is currently tucked off-screen (<= 6px visible inside monitor).
pub fn is_taskbar_autohidden(tray_hwnd: HWND, tray_rect: RECT) -> bool {
    let Some(mon) = monitor_info_for_window(tray_hwnd) else {
        return false;
    };
    let ix1 = tray_rect.left.max(mon.bounds.left);
    let iy1 = tray_rect.top.max(mon.bounds.top);
    let ix2 = tray_rect.right.min(mon.bounds.right);
    let iy2 = tray_rect.bottom.min(mon.bounds.bottom);
    let vis_w = (ix2 - ix1).max(0);
    let vis_h = (iy2 - iy1).max(0);
    vis_w <= 6 || vis_h <= 6
}

pub fn is_window_visible(hwnd: HWND) -> bool {
    if !is_valid_window(hwnd) {
        return false;
    }
    unsafe { IsWindowVisible(hwnd).as_bool() }
}

pub fn set_window_visible(hwnd: HWND, visible: bool) {
    if !is_valid_window(hwnd) {
        return;
    }
    // SAFETY: ShowWindowAsync never blocks waiting on Explorer's UI thread.
    unsafe {
        let _ = ShowWindowAsync(hwnd, if visible { SW_SHOW } else { SW_HIDE });
    }
}

pub fn set_window_opacity(hwnd: HWND, opacity_pct: u8) {
    if !is_valid_window(hwnd) {
        return;
    }
    let pct = opacity_pct.clamp(10, 100);
    // SAFETY: Preserves existing GWL_EXSTYLE flags rather than clobbering them.
    unsafe {
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let layered = WS_EX_LAYERED.0 as isize;
        if pct >= 100 {
            if (ex & layered) != 0 {
                let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA);
                SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex & !layered);
            }
        } else {
            if (ex & layered) == 0 {
                SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex | layered);
            }
            let alpha = ((u16::from(pct) * 255) / 100) as u8;
            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), alpha, LWA_ALPHA);
        }
    }
}

pub fn compute_accent_policy(mode: TaskbarStyleMode, color: RgbaColor) -> (u32, u32, u32) {
    match mode {
        TaskbarStyleMode::Default => (0, 0, 0),
        TaskbarStyleMode::Transparent | TaskbarStyleMode::LiquidGlass => (2, 2, 0x0000_0000),
        TaskbarStyleMode::Blur => (3, 2, color.to_abgr()),
        TaskbarStyleMode::Acrylic => {
            // Windows 10 acrylic requires alpha >= 1 or DWM renders solid black.
            let mut c = color;
            if c.a == 0 {
                c.a = 1;
            }
            (4, 2, c.to_abgr())
        }
        TaskbarStyleMode::TransparentGradient => (2, 2, color.to_abgr()),
        TaskbarStyleMode::Opaque => {
            let mut c = color;
            c.a = 255;
            (1, 2, c.to_abgr())
        }
    }
}

pub fn apply_accent_style(hwnd: HWND, mode: TaskbarStyleMode, color: RgbaColor) {
    let Some(set_wca) = load_set_wca() else {
        return;
    };
    let (accent_state, accent_flags, gradient_color) = compute_accent_policy(mode, color);

    let mut policy = AccentPolicy {
        accent_state,
        accent_flags,
        gradient_color,
        animation_id: 0,
    };
    let mut data = WindowCompositionAttributeData {
        attribute: WCA_ACCENT_POLICY,
        data: (&mut policy as *mut AccentPolicy).cast(),
        size_of_data: std::mem::size_of::<AccentPolicy>(),
    };
    // SAFETY: policy and data live for the duration of the synchronous Win32 call.
    unsafe {
        let _ = set_wca(hwnd, &mut data);
    }
}

pub fn reset_taskbar_composition(hwnd: HWND) {
    apply_accent_style(hwnd, TaskbarStyleMode::Default, RgbaColor::default());
    // SAFETY: PostMessageW is asynchronous and cannot deadlock if Explorer is busy.
    unsafe {
        let _ = PostMessageW(Some(hwnd), WM_THEMECHANGED, WPARAM(1), LPARAM(0));
        let _ = PostMessageW(Some(hwnd), WM_DWMCOLORIZATIONCOLORCHANGED, WPARAM(1), LPARAM(0));
        let _ = PostMessageW(Some(hwnd), WM_DWMCOMPOSITIONCHANGED, WPARAM(1), LPARAM(0));
    }
}

pub fn notify_composition_changed(hwnd: HWND) {
    // SAFETY: PostMessageW is non-blocking.
    unsafe {
        let _ = PostMessageW(Some(hwnd), WM_DWMCOMPOSITIONCHANGED, WPARAM(1), LPARAM(0));
    }
}

pub fn dwm_flush() {
    let start = std::time::Instant::now();
    // SAFETY: DwmFlush blocks until next DWM composition frame (vsync).
    let ok = unsafe { DwmFlush().is_ok() };
    // Guard against 100% CPU busy-spin when session is locked or display is off (DwmFlush returns immediately).
    if !ok || start.elapsed() < std::time::Duration::from_millis(1) {
        std::thread::sleep(std::time::Duration::from_millis(4));
    }
}

pub fn set_excluded_from_peek(hwnd: HWND, excluded: bool) {
    if !is_valid_window(hwnd) {
        return;
    }
    let val: BOOL = BOOL::from(excluded);
    // SAFETY: DwmSetWindowAttribute copies `val` synchronously; keeps taskbar overlays visible during Aero Peek.
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_EXCLUDED_FROM_PEEK,
            (&val as *const BOOL).cast(),
            std::mem::size_of::<BOOL>() as u32,
        );
    }
}

pub fn set_dark_titlebar(hwnd: HWND, dark: bool) {
    let val: BOOL = BOOL::from(dark);
    // SAFETY: DwmSetWindowAttribute copies `val` synchronously.
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            (&val as *const BOOL).cast(),
            std::mem::size_of::<BOOL>() as u32,
        );
    }
}

pub fn set_window_cloaked(hwnd: HWND, cloaked: bool) {
    let val: BOOL = BOOL::from(cloaked);
    // SAFETY: DWMWA_CLOAK hides/reveals the window at DWM composition time so WebView2 renders
    // its first GPU frame before becoming visible (zero white flash).
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_CLOAK,
            (&val as *const BOOL).cast(),
            std::mem::size_of::<BOOL>() as u32,
        );
    }
}

pub fn apply_window_bg_brush(hwnd: HWND, r: u8, g: u8, b: u8) {
    let colorref = COLORREF(u32::from(r) | (u32::from(g) << 8) | (u32::from(b) << 16));
    // SAFETY: Replaces class background brush so WM_ERASEBKGND paints theme color, never white.
    unsafe {
        let brush = CreateSolidBrush(colorref);
        if !brush.is_invalid() {
            let prev = SetClassLongPtrW(hwnd, GCLP_HBRBACKGROUND, brush.0 as isize);
            if prev > 0xFFFF {
                let _ = DeleteObject(HGDIOBJ(prev as *mut c_void));
            }
        }
    }
}

pub fn enable_frameless_shadow(hwnd: HWND) {
    let margins = MARGINS {
        cxLeftWidth: 0,
        cxRightWidth: 0,
        cyTopHeight: 1,
        cyBottomHeight: 0,
    };
    let corner = DWMWCP_ROUND.0;
    // SAFETY: Extends 1px DWM frame for crisp native drop shadow + rounded corners on Win11.
    unsafe {
        let _ = DwmExtendFrameIntoClientArea(hwnd, &margins);
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&corner as *const i32).cast(),
            std::mem::size_of::<i32>() as u32,
        );
    }
}

pub fn trim_working_set() {
    // SAFETY: Trims unused cold pages from the daemon's working set without affecting live state.
    unsafe {
        let _ = EmptyWorkingSet(GetCurrentProcess());
    }
}

/// Hints Windows to treat cold pages of this background daemon as low-priority instead of
/// forcing periodic `EmptyWorkingSet` page-fault storms on HDDs.
pub fn set_low_memory_priority() {
    #[repr(C)]
    struct MemoryPriorityInformation {
        memory_priority: u32,
    }
    const PROCESS_MEMORY_PRIORITY: u32 = 0;
    const MEMORY_PRIORITY_LOW: u32 = 2;
    unsafe extern "system" {
        fn SetProcessInformation(
            hprocess: HANDLE,
            process_information_class: u32,
            process_information: *const c_void,
            process_information_size: u32,
        ) -> i32;
    }
    let info = MemoryPriorityInformation {
        memory_priority: MEMORY_PRIORITY_LOW,
    };
    unsafe {
        let _ = SetProcessInformation(
            GetCurrentProcess(),
            PROCESS_MEMORY_PRIORITY,
            (&info as *const MemoryPriorityInformation).cast(),
            std::mem::size_of::<MemoryPriorityInformation>() as u32,
        );
    }
}

/// Atomically replaces `dst` with `src` using `MoveFileExW(REPLACE_EXISTING | WRITE_THROUGH)`.
pub fn atomic_replace_file(src: &std::path::Path, dst: &std::path::Path) -> bool {
    let src_w: Vec<u16> = src
        .as_os_str()
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let dst_w: Vec<u16> = dst
        .as_os_str()
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        MoveFileExW(
            PCWSTR(src_w.as_ptr()),
            PCWSTR(dst_w.as_ptr()),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
        .is_ok()
    }
}

pub fn is_any_fullscreen_foreground() -> bool {
    !monitors_with_fullscreen_windows().is_empty()
}

/// Lightweight auto-reset Win32 event allowing STA threads to sleep via `MsgWaitForMultipleObjectsEx`
/// while still pumping COM/WinEvent/broadcast messages immediately with 0 idle polling.
pub struct WakeEvent {
    handle: HANDLE,
}

unsafe impl Send for WakeEvent {}
unsafe impl Sync for WakeEvent {}

impl WakeEvent {
    pub fn new() -> Option<Self> {
        let h = unsafe { CreateEventW(None, false, false, PCWSTR::null()) }.ok()?;
        Some(Self { handle: h })
    }

    pub fn signal(&self) {
        unsafe {
            let _ = SetEvent(self.handle);
        }
    }

    /// Waits up to `timeout_ms` (`None` = `INFINITE`) for either this event or any Win32/COM message,
    /// pumping messages immediately so STA threads never stall broadcasts or WinEvent callbacks.
    pub fn wait_pumping(&self, timeout_ms: Option<u32>) {
        let handles = [self.handle];
        let limit = timeout_ms.unwrap_or(INFINITE);
        let start = std::time::Instant::now();
        loop {
            pump_thread_messages();
            let rem = if limit == INFINITE {
                INFINITE
            } else {
                let elapsed = start.elapsed().as_millis().min(u128::from(limit)) as u32;
                let left = limit.saturating_sub(elapsed);
                if left == 0 {
                    return;
                }
                left
            };
            let res = unsafe {
                MsgWaitForMultipleObjectsEx(
                    Some(&handles),
                    rem,
                    QS_ALLINPUT,
                    MWMO_INPUTAVAILABLE,
                )
            };
            if res == windows::Win32::Foundation::WAIT_EVENT(1) {
                pump_thread_messages();
                continue;
            }
            return;
        }
    }
}

impl Drop for WakeEvent {
    fn drop(&mut self) {
        if !self.handle.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.handle);
            }
        }
    }
}

pub fn is_win11_xaml_taskbar() -> bool {
    let Some(tray) = find_window_by_class("Shell_TrayWnd") else {
        return false;
    };
    find_child_by_class(tray, "Windows.UI.Composition.DesktopWindowContentBridge").is_some()
}

pub struct MonitorInfo {
    pub name: String,
    pub bounds: RECT,
    pub work: RECT,
}

pub fn monitor_info_for_window(hwnd: HWND) -> Option<MonitorInfo> {
    // SAFETY: MonitorFromWindow + GetMonitorInfoW with properly initialized cbSize.
    unsafe {
        let hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        if hmon.is_invalid() {
            return None;
        }
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        if !GetMonitorInfoW(hmon, &mut info.monitorInfo).as_bool() {
            return None;
        }
        let nul = info.szDevice.iter().position(|&c| c == 0).unwrap_or(info.szDevice.len());
        let name = String::from_utf16_lossy(&info.szDevice[..nul]);
        Some(MonitorInfo {
            name,
            bounds: info.monitorInfo.rcMonitor,
            work: info.monitorInfo.rcWork,
        })
    }
}

pub fn enumerate_taskbar_windows() -> Vec<(HWND, bool)> {
    struct State {
        list: Vec<(HWND, bool)>,
    }

    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: lparam is a valid mutable pointer to State for the duration of EnumWindows.
        let state = unsafe { &mut *(lparam.0 as *mut State) };
        let cls = get_class_name(hwnd);
        if cls == "Shell_TrayWnd" {
            state.list.push((hwnd, true));
        } else if cls == "Shell_SecondaryTrayWnd" {
            state.list.push((hwnd, false));
        }
        BOOL(1)
    }

    let mut state = State { list: Vec::with_capacity(4) };
    // SAFETY: enum_proc only borrows state synchronously during EnumWindows.
    unsafe {
        let _ = EnumWindows(Some(enum_proc), LPARAM((&mut state as *mut State) as isize));
    }

    if !state.list.iter().any(|(_, p)| *p)
        && let Some(primary) = find_window_by_class("Shell_TrayWnd")
    {
        state.list.insert(0, (primary, true));
    }
    state.list
}

pub fn is_window_cloaked(hwnd: HWND) -> bool {
    let mut cloaked: u32 = 0;
    // SAFETY: cloaked is a valid u32 out-param.
    let res = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&mut cloaked as *mut u32).cast(),
            std::mem::size_of::<u32>() as u32,
        )
    };
    res.is_ok() && cloaked != 0
}

fn is_shell_or_desktop_class(cls: &str) -> bool {
    matches!(
        cls,
        "Progman"
            | "WorkerW"
            | "Shell_TrayWnd"
            | "Shell_SecondaryTrayWnd"
            | "Windows.UI.Core.CoreWindow"
            | "TaskListThumbnailWnd"
            | "TaskbarFlow_LiquidGlass"
            | "TaskbarFlow_LiquidFlyout"
            | "TaskbarFlow_LiquidPreview"
            | "TaskbarFlow_TrayMirror"
    )
}

fn is_shell_flyout_class(cls: &str) -> bool {
    matches!(
        cls,
        "Windows.UI.Core.CoreWindow"
            | "NotifyIconOverflowWindow"
            | "#32768"
            | "Xaml_WindowedPopupClass"
            | "Shell_InputSwitchTopLevelWindow"
            | "TaskListThumbnailWnd"
            | "TaskbarFlow_LiquidFlyout"
    )
}

/// Returns the `Shell_TrayWnd` or `Shell_SecondaryTrayWnd` on the monitor containing `(x, y)`.
pub fn find_taskbar_for_point(x: i32, y: i32) -> Option<HWND> {
    // SAFETY: Standard read-only Win32 monitor lookup.
    let target_mon = unsafe { MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST) };
    if target_mon.is_invalid() {
        return None;
    }
    enumerate_taskbar_windows()
        .into_iter()
        .map(|(hwnd, _)| hwnd)
        .find(|&hwnd| unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) } == target_mon)
}

pub fn is_window_topmost(hwnd: HWND) -> bool {
    // SAFETY: Read-only extended style query.
    unsafe { (GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST.0) != 0 }
}

pub fn is_above_in_zorder(upper: HWND, lower: HWND) -> bool {
    // SAFETY: Walks Z-order upwards from `lower` via `GW_HWNDPREV` (demoted taskbar can sit >300 deep).
    unsafe {
        let mut cur = lower;
        for _ in 0..512 {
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

/// Notifies Windows Shell's `CGlobalRudeWindowManager` via `ITaskbarList2::MarkFullscreenWindow`
/// whether `hwnd` should suppress the taskbar's topmost state.
pub fn mark_fullscreen_window(hwnd: HWND, fullscreen: bool) -> bool {
    if !is_valid_window(hwnd) {
        return false;
    }
    // SAFETY: Caller threads (engine and flyout UI) initialize STA COM at startup.
    unsafe {
        let Ok(tbl) = CoCreateInstance::<_, ITaskbarList2>(&TaskbarList, None, CLSCTX_INPROC_SERVER)
        else {
            return false;
        };
        if tbl.HrInit().is_err() {
            return false;
        }
        tbl.MarkFullscreenWindow(hwnd, fullscreen).is_ok()
    }
}

/// Returns visible, non-cloaked top-level windows currently covering `tray_hwnd`'s monitor
/// in true-fullscreen geometry (candidates tracked by Windows' `CGlobalRudeWindowManager`).
pub fn find_fullscreen_windows_on_monitor(tray_hwnd: HWND) -> Vec<HWND> {
    let mut out = Vec::new();
    if !is_valid_window(tray_hwnd) {
        return out;
    }
    let Some(mon) = monitor_info_for_window(tray_hwnd) else {
        return out;
    };
    let skip_ex =
        WS_EX_TOOLWINDOW.0 | WS_EX_NOACTIVATE.0 | WS_EX_TRANSPARENT.0 | WS_EX_LAYERED.0;
    // SAFETY: Read-only top-level Z-order enumeration and geometry checks.
    unsafe {
        let Ok(mut cur) = GetTopWindow(None) else {
            return out;
        };
        for _ in 0..256 {
            if cur.is_invalid() {
                break;
            }
            if cur != tray_hwnd && IsWindowVisible(cur).as_bool() && !IsIconic(cur).as_bool() {
                let mut r = RECT::default();
                if GetWindowRect(cur, &mut r).is_ok()
                    && rect_intersects_interior(r, mon.bounds, 16)
                {
                    let cls = get_class_name(cur);
                    if !is_shell_or_desktop_class(&cls) && !is_shell_flyout_class(&cls) {
                        let ex = GetWindowLongPtrW(cur, GWL_EXSTYLE) as u32;
                        if (ex & skip_ex) == 0
                            && !is_window_cloaked(cur)
                            && is_window_true_fullscreen(cur, r, &mon)
                        {
                            out.push(cur);
                        }
                    }
                }
            }
            match GetWindow(cur, GW_HWNDNEXT) {
                Ok(next) if !next.is_invalid() => cur = next,
                _ => break,
            }
        }
    }
    out
}

/// Demotes `tray_hwnd` directly behind `behind_hwnd` without stealing focus or blocking Explorer.
pub fn demote_window_behind(tray_hwnd: HWND, behind_hwnd: HWND) {
    if !is_valid_window(tray_hwnd) || !is_valid_window(behind_hwnd) {
        return;
    }
    // SAFETY: SWP_NOSENDCHANGING bypasses Explorer CTray's WM_WINDOWPOSCHANGING veto;
    // SWP_ASYNCWINDOWPOS avoids cross-process deadlock on Explorer's taskbar thread.
    unsafe {
        let _ = SetWindowPos(
            tray_hwnd,
            Some(behind_hwnd),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOSENDCHANGING | SWP_ASYNCWINDOWPOS,
        );
    }
}

/// Restores `tray_hwnd` to the topmost band after a prior fullscreen demotion.
pub fn promote_window_topmost(tray_hwnd: HWND) {
    if !is_valid_window(tray_hwnd) {
        return;
    }
    // SAFETY: SWP_NOSENDCHANGING bypasses Explorer CTray's RudeApp WM_WINDOWPOSCHANGING veto.
    // Run synchronously when Explorer is responsive so WS_EX_TOPMOST is committed before return
    // (SWP_ASYNCWINDOWPOS queues below SendMessage and can race with LiquidGlass/RudeApp checks).
    let mut flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOSENDCHANGING;
    if is_hung_window(tray_hwnd) {
        flags |= SWP_ASYNCWINDOWPOS;
    }
    unsafe {
        let _ = SetWindowPos(
            tray_hwnd,
            Some(HWND_TOPMOST),
            0,
            0,
            0,
            0,
            flags,
        );
    }
}

fn rect_covers(outer: RECT, inner: RECT) -> bool {
    outer.left <= inner.left
        && outer.top <= inner.top
        && outer.right >= inner.right
        && outer.bottom >= inner.bottom
}

fn rect_intersects_interior(a: RECT, b: RECT, min_overlap: i32) -> bool {
    let ow = a.right.min(b.right) - a.left.max(b.left);
    let oh = a.bottom.min(b.bottom) - a.top.max(b.top);
    ow >= min_overlap && oh >= min_overlap
}

fn rect_center_in(r: RECT, bounds: RECT) -> bool {
    if r.right <= r.left || r.bottom <= r.top {
        return false;
    }
    let cx = r.left + (r.right - r.left) / 2;
    let cy = r.top + (r.bottom - r.top) / 2;
    cx >= bounds.left && cx < bounds.right && cy >= bounds.top && cy < bounds.bottom
}

fn is_true_fullscreen_rect(rect: RECT, bounds: RECT, work: RECT) -> bool {
    let covers_monitor = rect_covers(rect, bounds);
    let is_just_work_area = rect.left == work.left
        && rect.top == work.top
        && rect.right == work.right
        && rect.bottom == work.bottom
        && (work.left != bounds.left
            || work.top != bounds.top
            || work.right != bounds.right
            || work.bottom != bounds.bottom);
    covers_monitor && !is_just_work_area
}

fn is_window_true_fullscreen(hwnd: HWND, rect: RECT, mon: &MonitorInfo) -> bool {
    let is_zoomed = unsafe { IsZoomed(hwnd).as_bool() };
    let style = unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) as u32 };
    // A normal maximized window with a title bar (e.g. when smart auto-hide expands work area
    // to full monitor bounds) is NOT a true-fullscreen game or video.
    if is_zoomed && (style & WS_CAPTION.0) == WS_CAPTION.0 {
        return false;
    }
    let ext = get_extended_frame_bounds(hwnd).unwrap_or(rect);
    is_true_fullscreen_rect(ext, mon.bounds, mon.work)
        || (!is_zoomed && is_true_fullscreen_rect(rect, mon.bounds, mon.work))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskbarFullscreenState {
    None,
    CoveredBehind(HWND),
    CoveredNeedsDemote(HWND),
}

/// Inspects top-level Z-order on `tray_hwnd`'s monitor to determine whether an unoccluded
/// true-fullscreen window covers the monitor, and whether Explorer erroneously left `tray_hwnd`
/// stacked above it (e.g. Win10 `Shell_SecondaryTrayWnd` re-promoting when focus is on monitor 1).
pub fn inspect_taskbar_fullscreen(tray_hwnd: HWND) -> TaskbarFullscreenState {
    if !is_valid_window(tray_hwnd) {
        return TaskbarFullscreenState::None;
    }
    let Some(mon) = monitor_info_for_window(tray_hwnd) else {
        return TaskbarFullscreenState::None;
    };
    let has_reserved_work_area = mon.work.left != mon.bounds.left
        || mon.work.top != mon.bounds.top
        || mon.work.right != mon.bounds.right
        || mon.work.bottom != mon.bounds.bottom;

    // SAFETY: Read-only Win32 Z-order, foreground, and geometry queries.
    unsafe {
        if !IsWindowVisible(tray_hwnd).as_bool() {
            return TaskbarFullscreenState::None;
        }
        // Never fight the user when they explicitly focused the taskbar, its owned mirror/popup,
        // or a non-fullscreen window / Start menu on this same monitor.
        let fg = GetForegroundWindow();
        if !fg.is_invalid() {
            if fg == tray_hwnd || GetWindow(fg, GW_OWNER).ok() == Some(tray_hwnd) {
                return TaskbarFullscreenState::None;
            }
            if IsWindowVisible(fg).as_bool()
                && !IsIconic(fg).as_bool()
                && !is_window_cloaked(fg)
                && let Some(fg_rect) = get_window_rect(fg)
                && rect_center_in(fg_rect, mon.bounds)
                && !is_window_true_fullscreen(fg, fg_rect, &mon)
            {
                return TaskbarFullscreenState::None;
            }
        }

        let Ok(mut cur) = GetTopWindow(None) else {
            return TaskbarFullscreenState::None;
        };
        let mut seen_tray = false;
        let skip_ex =
            WS_EX_TOOLWINDOW.0 | WS_EX_NOACTIVATE.0 | WS_EX_TRANSPARENT.0 | WS_EX_LAYERED.0;

        for _ in 0..256 {
            if cur.is_invalid() {
                break;
            }
            if cur == tray_hwnd {
                seen_tray = true;
            } else if IsWindowVisible(cur).as_bool() && !IsIconic(cur).as_bool() {
                let mut r = RECT::default();
                if GetWindowRect(cur, &mut r).is_ok()
                    && rect_intersects_interior(r, mon.bounds, 16)
                {
                    let cls = get_class_name(cur);
                    if is_shell_flyout_class(&cls) {
                        if !is_window_cloaked(cur) && rect_center_in(r, mon.bounds) {
                            return TaskbarFullscreenState::None;
                        }
                    } else if !is_shell_or_desktop_class(&cls) {
                        let ex = GetWindowLongPtrW(cur, GWL_EXSTYLE) as u32;
                        if (ex & skip_ex) == 0 && !is_window_cloaked(cur) {
                            if is_window_true_fullscreen(cur, r, &mon) {
                                return if !seen_tray {
                                    TaskbarFullscreenState::CoveredBehind(cur)
                                } else if has_reserved_work_area {
                                    TaskbarFullscreenState::CoveredNeedsDemote(cur)
                                } else {
                                    TaskbarFullscreenState::None
                                };
                            }
                            let ext = get_extended_frame_bounds(cur).unwrap_or(r);
                            // A normal non-topmost app window stacked above any fullscreen window
                            // on this monitor means the user brought a desktop window in front.
                            if (ex & WS_EX_TOPMOST.0) == 0
                                && rect_intersects_interior(ext, mon.bounds, 64)
                            {
                                return TaskbarFullscreenState::None;
                            }
                        }
                    }
                }
            }
            match GetWindow(cur, GW_HWNDNEXT) {
                Ok(next) if !next.is_invalid() => cur = next,
                _ => break,
            }
        }
        TaskbarFullscreenState::None
    }
}

/// Returns monitor device names that currently have at least one visible, non-cloaked maximized window.
pub fn monitors_with_maximized_windows() -> Vec<String> {
    struct State {
        monitors: Vec<String>,
    }

    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: lparam is a valid State pointer for the duration of EnumWindows.
        let state = unsafe { &mut *(lparam.0 as *mut State) };
        // SAFETY: Read-only window state queries on hwnd.
        unsafe {
            if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
                return BOOL(1);
            }
            let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
            if (style & WS_VISIBLE.0) == 0 {
                return BOOL(1);
            }
            let mut wp = WINDOWPLACEMENT {
                length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
                ..Default::default()
            };
            if GetWindowPlacement(hwnd, &mut wp).is_err() || wp.showCmd != SW_SHOWMAXIMIZED.0 as u32 {
                return BOOL(1);
            }
        }
        if is_window_cloaked(hwnd) {
            return BOOL(1);
        }
        let cls = get_class_name(hwnd);
        if matches!(cls.as_str(), "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd") {
            return BOOL(1);
        }
        if let Some(mi) = monitor_info_for_window(hwnd)
            && !state.monitors.iter().any(|m| m == &mi.name)
        {
            state.monitors.push(mi.name);
        }
        BOOL(1)
    }

    let mut state = State { monitors: Vec::with_capacity(4) };
    // SAFETY: enum_proc runs synchronously inside EnumWindows.
    unsafe {
        let _ = EnumWindows(Some(enum_proc), LPARAM((&mut state as *mut State) as isize));
    }
    state.monitors
}

/// Returns monitor device names that currently have a visible true-fullscreen window
/// (works across secondary monitors even while focus is on primary, and includes UWP / Edge F11).
pub fn monitors_with_fullscreen_windows() -> Vec<String> {
    struct State {
        monitors: Vec<String>,
    }

    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: lparam is a valid State pointer for the duration of EnumWindows.
        let state = unsafe { &mut *(lparam.0 as *mut State) };
        // SAFETY: Read-only window visibility and style queries.
        unsafe {
            if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
                return BOOL(1);
            }
            let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
            let skip = WS_EX_TOOLWINDOW.0 | WS_EX_NOACTIVATE.0 | WS_EX_TRANSPARENT.0 | WS_EX_LAYERED.0;
            if (ex & skip) != 0 {
                return BOOL(1);
            }
        }
        if is_window_cloaked(hwnd) {
            return BOOL(1);
        }
        let cls = get_class_name(hwnd);
        if is_shell_or_desktop_class(&cls) {
            return BOOL(1);
        }
        let Some(rect) = get_extended_frame_bounds(hwnd) else {
            return BOOL(1);
        };
        let Some(mon) = monitor_info_for_window(hwnd) else {
            return BOOL(1);
        };
        if is_true_fullscreen_rect(rect, mon.bounds, mon.work)
            && !state.monitors.iter().any(|m| m == &mon.name)
        {
            state.monitors.push(mon.name);
        }
        BOOL(1)
    }

    let mut state = State {
        monitors: Vec::with_capacity(4),
    };
    // SAFETY: enum_proc runs synchronously inside EnumWindows.
    unsafe {
        let _ = EnumWindows(Some(enum_proc), LPARAM((&mut state as *mut State) as isize));
    }
    state.monitors
}

/// Gets COM `IAccessible` for a 64-bit HWND (no 32-bit truncation).
pub fn accessible_from_window(hwnd: HWND) -> Option<IAccessible> {
    let mut ptr: *mut c_void = std::ptr::null_mut();
    // SAFETY: AccessibleObjectFromWindow initializes `ptr` with an owned IAccessible ref on Ok.
    let res = unsafe {
        AccessibleObjectFromWindow(
            hwnd,
            OBJID_CLIENT.0 as u32,
            &IAccessible::IID,
            &mut ptr,
        )
    };
    if res.is_err() || ptr.is_null() {
        return None;
    }
    // SAFETY: `ptr` is a valid non-null IAccessible interface pointer with +1 refcount.
    Some(unsafe { IAccessible::from_raw(ptr) })
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IconsBounds {
    pub start_offset: i32,
    pub span: i32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TaskbarButtonInfo {
    pub label: String,
    pub rect: RECT,
    pub has_popup: bool,
}

/// Queries the MSAA accessible name at screen point `(sx, sy)` (for STA background threads only).
pub fn accessible_name_at(sx: i32, sy: i32) -> Option<String> {
    let mut acc = None;
    let mut var = VARIANT::default();
    // SAFETY: Standard MSAA point query on STA background thread.
    unsafe {
        if windows::Win32::UI::Accessibility::AccessibleObjectFromPoint(
            windows::Win32::Foundation::POINT { x: sx, y: sy },
            &mut acc,
            &mut var,
        )
        .is_err()
        {
            return None;
        }
        let acc = acc?;
        let name = acc.get_accName(&var).ok()?.to_string();
        if name.trim().is_empty() { None } else { Some(name) }
    }
}

/// Enumerates visible icon buttons inside `MSTaskListWClass` with exact screen rects & MSAA labels.
/// Must be called from an STA COM background thread (never from the flyout UI thread).
pub fn enumerate_tasklist_buttons(tasklist_hwnd: HWND) -> Vec<TaskbarButtonInfo> {
    let Some(acc) = accessible_from_window(tasklist_hwnd) else {
        return Vec::new();
    };
    let toolbar_owned;
    let toolbar = if is_toolbar_role(&acc) {
        &acc
    } else {
        let Some(tb) = find_toolbar_child(&acc) else {
            return Vec::new();
        };
        toolbar_owned = tb;
        &toolbar_owned
    };
    // SAFETY: Query child count on toolbar IAccessible.
    let Ok(count) = (unsafe { toolbar.accChildCount() }) else {
        return Vec::new();
    };
    if count <= 0 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(count as usize);
    for child_id in 1..=count {
        let child_var = VARIANT::from(child_id);
        // SAFETY: Valid 1-based child_id on toolbar IAccessible.
        if let Ok(role_var) = unsafe { toolbar.get_accRole(&child_var) }
            && i32::try_from(&role_var).ok() == Some(ROLE_SYSTEM_WHITESPACE)
        {
            continue;
        }
        // SAFETY: Valid 1-based child_id on toolbar IAccessible.
        let state_bits = unsafe { toolbar.get_accState(&child_var) }
            .ok()
            .and_then(|v| i32::try_from(&v).ok())
            .unwrap_or(0);
        if (state_bits & STATE_SYSTEM_INVISIBLE) != 0 {
            continue;
        }
        let mut l = 0i32;
        let mut t = 0i32;
        let mut w = 0i32;
        let mut h = 0i32;
        // SAFETY: Valid 1-based child_id on toolbar IAccessible.
        if unsafe { toolbar.accLocation(&mut l, &mut t, &mut w, &mut h, &child_var) }.is_err()
            || !(16..=260).contains(&w)
            || !(16..=90).contains(&h)
        {
            continue;
        }
        // SAFETY: Valid 1-based child_id on toolbar IAccessible.
        let Ok(name_bstr) = (unsafe { toolbar.get_accName(&child_var) }) else {
            continue;
        };
        let label = name_bstr.to_string();
        if label.trim().is_empty() {
            continue;
        }
        out.push(TaskbarButtonInfo {
            label,
            rect: RECT {
                left: l,
                top: t,
                right: l + w,
                bottom: t + h,
            },
            has_popup: (state_bits & STATE_SYSTEM_HASPOPUP) != 0,
        });
    }
    out
}

/// Measures the exact visual start offset and span of all visible taskbar icon buttons
/// inside `MSTaskListWClass` using MSAA `IAccessible` (works for horizontal & vertical panels).
pub fn measure_tasklist_icons_bounds(acc: &IAccessible, horizontal: bool) -> Option<IconsBounds> {
    let mut tl_left = 0i32;
    let mut tl_top = 0i32;
    let mut tl_w = 0i32;
    let mut tl_h = 0i32;
    // SAFETY: VARIANT::from(0i32) is CHILDID_SELF.
    unsafe {
        acc.accLocation(
            &mut tl_left,
            &mut tl_top,
            &mut tl_w,
            &mut tl_h,
            &VARIANT::from(0i32),
        )
        .ok()?;
    }

    let toolbar_owned;
    let toolbar = if is_toolbar_role(acc) {
        acc
    } else {
        toolbar_owned = find_toolbar_child(acc)?;
        &toolbar_owned
    };
    // SAFETY: Query child count on toolbar IAccessible.
    let count = unsafe { toolbar.accChildCount() }.ok()?;
    if count <= 0 {
        return Some(IconsBounds::default());
    }

    let tl_origin = if horizontal { tl_left } else { tl_top };
    let mut min_start = i32::MAX;
    let mut max_end = i32::MIN;

    // Scan all visible non-whitespace icon buttons so padding & span stay pixel-symmetric
    // on horizontal, vertical, RTL, and multi-column taskbars.
    for child_id in 1..=count {
        let child_var = VARIANT::from(child_id);
        // SAFETY: Valid child_id (1-based) on toolbar IAccessible.
        if let Ok(role_var) = unsafe { toolbar.get_accRole(&child_var) }
            && i32::try_from(&role_var).ok() == Some(ROLE_SYSTEM_WHITESPACE)
        {
            continue;
        }
        // SAFETY: Valid child_id (1-based) on toolbar IAccessible.
        if let Ok(state_var) = unsafe { toolbar.get_accState(&child_var) }
            && let Ok(state_bits) = i32::try_from(&state_var)
            && (state_bits & STATE_SYSTEM_INVISIBLE) != 0
        {
            continue;
        }
        let mut l = 0i32;
        let mut t = 0i32;
        let mut w = 0i32;
        let mut h = 0i32;
        // SAFETY: Valid child_id (1-based) on toolbar IAccessible.
        let ok = unsafe {
            toolbar
                .accLocation(&mut l, &mut t, &mut w, &mut h, &child_var)
                .is_ok()
        };
        if !ok || w <= 0 || h <= 0 {
            continue;
        }
        let (s, e) = if horizontal { (l, l + w) } else { (t, t + h) };
        if s < min_start {
            min_start = s;
        }
        if e > max_end {
            max_end = e;
        }
    }

    if min_start == i32::MAX || max_end <= min_start {
        return Some(IconsBounds::default());
    }
    Some(IconsBounds {
        start_offset: (min_start - tl_origin).max(0),
        span: (max_end - min_start).max(0),
    })
}

fn is_toolbar_role(acc: &IAccessible) -> bool {
    // SAFETY: accRole with CHILDID_SELF (0).
    unsafe { acc.get_accRole(&VARIANT::from(0i32)) }
        .ok()
        .and_then(|v| i32::try_from(&v).ok())
        == Some(ROLE_SYSTEM_TOOLBAR)
}

fn find_toolbar_child(acc: &IAccessible) -> Option<IAccessible> {
    // SAFETY: Query child count on container IAccessible.
    let count = unsafe { acc.accChildCount() }.ok()?;
    if count <= 0 || count > 64 {
        return None;
    }
    let mut children = vec![VARIANT::default(); count as usize];
    let mut obtained = 0i32;
    // SAFETY: children slice has length `count`; obtained receives actual count filled.
    let res = unsafe { AccessibleChildren(acc, 0, &mut children, &mut obtained) };
    if res.is_err() || obtained <= 0 {
        return None;
    }

    for var in children.into_iter().take(obtained as usize) {
        let Ok(dispatch) = windows::Win32::System::Com::IDispatch::try_from(&var) else {
            continue;
        };
        let Ok(child_acc) = dispatch.cast::<IAccessible>() else {
            continue;
        };
        // SAFETY: accRole with CHILDID_SELF (0).
        if let Ok(role_var) = unsafe { child_acc.get_accRole(&VARIANT::from(0i32)) }
            && let Ok(role_id) = i32::try_from(&role_var)
            && role_id == ROLE_SYSTEM_TOOLBAR
        {
            return Some(child_acc);
        }
    }
    None
}

pub fn is_on_battery() -> bool {
    let mut status = SYSTEM_POWER_STATUS::default();
    // SAFETY: status is valid writable struct.
    if unsafe { GetSystemPowerStatus(&mut status) }.is_ok() {
        status.ACLineStatus == 0
    } else {
        false
    }
}

pub fn current_process_ram_kb() -> u64 {
    let mut counters = PROCESS_MEMORY_COUNTERS {
        cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        ..Default::default()
    };
    // SAFETY: Query memory counters for current process.
    let ok = unsafe {
        GetProcessMemoryInfo(
            GetCurrentProcess(),
            &mut counters,
            std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        )
        .is_ok()
    };
    if ok { (counters.WorkingSetSize / 1024) as u64 } else { 0 }
}

pub fn is_studio_ui_open() -> bool {
    // SAFETY: Non-blocking title lookup for TaskbarFlow Studio window.
    unsafe {
        FindWindowW(PCWSTR::null(), windows::core::w!("TaskbarFlow Studio"))
            .is_ok_and(|h| !h.is_invalid())
    }
}

pub fn is_legacy_taskbarx_running() -> bool {
    // SAFETY: Native ToolHelp32 process enumeration (zero child processes spawned).
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return false;
        };
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut found = false;
        if Process32FirstW(snap, &mut entry).is_ok() {
            loop {
                let nul = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(entry.szExeFile.len());
                let name = String::from_utf16_lossy(&entry.szExeFile[..nul]);
                if name.eq_ignore_ascii_case("TaskbarX.exe") {
                    found = true;
                    break;
                }
                if Process32NextW(snap, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = windows::Win32::Foundation::CloseHandle(snap);
        found
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fullscreen_rect_distinguishes_true_fullscreen_from_maximized_and_other_monitor() {
        let d2_bounds = RECT { left: 1920, top: 0, right: 3840, bottom: 1080 };
        let d2_work = RECT { left: 1920, top: 0, right: 3840, bottom: 1040 };

        let brave_fs = RECT { left: 1920, top: 0, right: 3840, bottom: 1080 };
        let maximized_d2 = RECT { left: 1920, top: 0, right: 3840, bottom: 1040 };
        let d1_maximized_with_shadow = RECT { left: -8, top: -8, right: 1928, bottom: 1048 };
        let d1_ext = RECT { left: 0, top: 0, right: 1920, bottom: 1040 };

        assert!(is_true_fullscreen_rect(brave_fs, d2_bounds, d2_work));
        assert!(!is_true_fullscreen_rect(maximized_d2, d2_bounds, d2_work));
        assert!(!is_true_fullscreen_rect(d1_ext, d2_bounds, d2_work));
        // 8px DWM resize shadow leaking from D1 onto D2 must never count as a D2 window.
        assert!(!rect_intersects_interior(d1_maximized_with_shadow, d2_bounds, 16));
        assert!(!rect_intersects_interior(d1_ext, d2_bounds, 16));
        assert!(!rect_center_in(d1_ext, d2_bounds));
        assert!(rect_center_in(brave_fs, d2_bounds));
    }

    #[test]
    fn shell_flyout_and_desktop_classes_are_classified_consistently() {
        assert!(is_shell_flyout_class("Windows.UI.Core.CoreWindow"));
        assert!(is_shell_flyout_class("NotifyIconOverflowWindow"));
        assert!(is_shell_flyout_class("#32768"));
        assert!(is_shell_flyout_class("TaskbarFlow_LiquidFlyout"));
        assert!(!is_shell_flyout_class("Chrome_WidgetWin_1"));
        assert!(is_shell_or_desktop_class("TaskbarFlow_TrayMirror"));
        assert!(is_shell_or_desktop_class("TaskbarFlow_LiquidGlass"));
        assert!(is_shell_or_desktop_class("TaskbarFlow_LiquidFlyout"));
    }
}
