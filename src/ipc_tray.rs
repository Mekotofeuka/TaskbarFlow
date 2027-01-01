use crate::config::{Config, EngineTelemetry, UiTheme};
use crate::engine::{EngineCommand, EngineHandle};
use crate::os_compat::OsProfile;
use crate::scheduler;
use crate::win32_api;
use serde::{Deserialize, Serialize};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, RwLock};
use std::thread::JoinHandle;
use std::time::Duration;
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, HANDLE, HWND, LPARAM, LRESULT, POINT, RECT, WAIT_OBJECT_0, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPV5HEADER, CreateBitmap, CreateDIBSection, DeleteObject, DIB_RGB_COLORS, GetDC,
    HGDIOBJ, ReleaseDC,
};
use windows::Win32::Storage::FileSystem::{
    FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE, FindCloseChangeNotification,
    FindFirstChangeNotificationW, FindNextChangeNotification,
};
use windows::Win32::System::DataExchange::COPYDATASTRUCT;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::RemoteDesktop::{
    NOTIFY_FOR_THIS_SESSION, WTSRegisterSessionNotification, WTSUnRegisterSessionNotification,
};
use windows::Win32::System::Threading::{
    CreateEventW, CreateMutexW, INFINITE, SetEvent, WaitForMultipleObjects,
};
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIM_ADD, NIM_DELETE, NIM_MODIFY,
    NOTIFYICONDATAW, NOTIFYICONIDENTIFIER, Shell_NotifyIconGetRect, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon,
    DestroyMenu, DestroyWindow, DispatchMessageW, EVENT_OBJECT_CLOAKED, EVENT_OBJECT_CREATE,
    EVENT_OBJECT_DESTROY, EVENT_OBJECT_HIDE, EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_REORDER,
    EVENT_OBJECT_SHOW, EVENT_OBJECT_UNCLOAKED, EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_MINIMIZEEND,
    EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MOVESIZEEND, FindWindowW, GetCursorPos, GetMessageW,
    GetSystemMetrics, HICON, ICONINFO, KillTimer, MF_CHECKED, MF_SEPARATOR, MF_STRING, MF_UNCHECKED,
    MSG, PostMessageW, PostQuitMessage, RegisterClassW, RegisterWindowMessageW, SM_CXSMICON,
    SMTO_ABORTIFHUNG, SendMessageTimeoutW, SetForegroundWindow, SetTimer, TPM_BOTTOMALIGN,
    TPM_LEFTALIGN, TPM_RIGHTBUTTON, TrackPopupMenu, TranslateMessage, WINDOW_EX_STYLE,
    WINDOW_STYLE, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WM_APP, WM_COMMAND, WM_COPYDATA,
    WM_DESTROY, WM_DISPLAYCHANGE, WM_LBUTTONUP, WM_NULL, WM_POWERBROADCAST, WM_RBUTTONUP,
    WM_SETTINGCHANGE, WM_TIMER, WM_WTSSESSION_CHANGE, WNDCLASSW, WTS_SESSION_LOCK,
    WTS_SESSION_UNLOCK,
};
use windows::core::PCWSTR;

const DAEMON_CLASS: PCWSTR = windows::core::w!("TaskbarFlow_Daemon_IPC");
const MUTEX_NAME: PCWSTR = windows::core::w!("Local\\TaskbarFlow_Daemon_SingleInstance");
const IPC_MAGIC: usize = 0x5442_4631; // "TBF1"

const WM_TRAY_CALLBACK: u32 = WM_APP + 1;
const WM_CONFIG_FILE_CHANGED: u32 = WM_APP + 2;
const WM_DISPLAYS_TRAY_CALLBACK: u32 = WM_APP + 3;
const TRAY_DISPLAYS_UID: u32 = 2;
const TIMER_TELEMETRY_ID: usize = 1;
const TIMER_CONFIG_SAVE_ID: usize = 2;
const TIMER_RECALC_COALESCE_ID: usize = 3;

const SPI_SETDESKWALLPAPER: usize = 0x0014;
const SPI_SETWORKAREA: usize = 0x002F;
const PBT_APMRESUMESUSPEND: usize = 0x0007;
const PBT_APMPOWERSTATUSCHANGE: usize = 0x000A;
const PBT_APMRESUMEAUTOMATIC: usize = 0x0012;

const MENU_OPEN_UI: usize = 1001;
const MENU_TOGGLE_PAUSE: usize = 1002;
const MENU_RESTART_ENGINE: usize = 1003;
const MENU_REVERT_EXIT: usize = 1004;
const MENU_OPEN_FOLDER: usize = 1005;
const MENU_DISPLAYS_OPEN: usize = 1101;
const MENU_DISPLAYS_LINK: usize = 1102;
const MENU_DISPLAYS_NIGHT: usize = 1103;
const MENU_DISPLAYS_AWAKE_OFF: usize = 1110;
const MENU_DISPLAYS_AWAKE_30M: usize = 1111;
const MENU_DISPLAYS_AWAKE_1H: usize = 1112;
const MENU_DISPLAYS_AWAKE_2H: usize = 1113;
const MENU_DISPLAYS_AWAKE_INF: usize = 1114;
const UI_WINDOW_TITLE: PCWSTR = windows::core::w!("TaskbarFlow Studio");

/// Opens Windows Explorer with the current `TaskbarFlow.exe` selected.
pub fn open_app_folder() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let raw = exe.to_string_lossy();
    let clean = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
    let mut cmd = Command::new("explorer.exe");
    cmd.raw_arg(format!("/select,\"{clean}\""));
    let _ = cmd.spawn();
}

#[derive(Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "cmd", rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)]
pub enum IpcRequest {
    ApplyConfig { config: Config },
    SetTheme { theme: UiTheme },
    SetLang { lang: String },
    FlushTelemetry,
    OpenUi,
    TogglePause,
    RestartEngine,
    StopDaemon,
    StopLegacyTaskbarX,
    SetAutostart { enabled: bool, delay_sec: u32 },
    OpenFlyout { kind: String },
    SetKeepAwake { spec: String },
}

pub fn telemetry_file_path() -> PathBuf {
    std::env::temp_dir().join("taskbarflow-telemetry.json")
}

pub fn find_daemon_hwnd() -> Option<HWND> {
    // SAFETY: Standard FindWindowW lookup by exact window class.
    let hwnd = unsafe { FindWindowW(DAEMON_CLASS, PCWSTR::null()) }.ok()?;
    if hwnd.is_invalid() { None } else { Some(hwnd) }
}

pub fn send_ipc(req: &IpcRequest) -> bool {
    let Some(hwnd) = find_daemon_hwnd() else {
        return false;
    };
    let Ok(json) = serde_json::to_vec(req) else {
        return false;
    };
    let cds = COPYDATASTRUCT {
        dwData: IPC_MAGIC,
        cbData: json.len() as u32,
        lpData: json.as_ptr() as *mut _,
    };
    let mut result = 0usize;
    // SAFETY: SendMessageTimeoutW is bounded (1500ms) and cds points to live stack/vec data.
    unsafe {
        SendMessageTimeoutW(
            hwnd,
            WM_COPYDATA,
            WPARAM(0),
            LPARAM((&cds as *const COPYDATASTRUCT) as isize),
            SMTO_ABORTIFHUNG,
            1500,
            Some(&mut result),
        )
        .0 != 0
    }
}

pub fn read_telemetry_snapshot() -> EngineTelemetry {
    let path = telemetry_file_path();
    let Ok(raw) = std::fs::read_to_string(path) else {
        return EngineTelemetry::default();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

pub fn spawn_ui_process() {
    if let Ok(exe) = std::env::current_exe()
        && let Ok(child) = Command::new(exe).arg("--ui").spawn()
    {
        win32_api::allow_child_foreground(child.id());
    }
}

struct DaemonCtx {
    daemon_hwnd: RwLock<usize>,
    config: RwLock<Config>,
    config_dirty: AtomicBool,
    config_path: PathBuf,
    engine_tx: crate::engine::EngineSender,
    telemetry: Arc<RwLock<EngineTelemetry>>,
    initial_telem_written: AtomicBool,
    last_telem_bytes: RwLock<Vec<u8>>,
    taskbar_created_msg: u32,
    tray_added: RwLock<bool>,
    displays_tray_added: RwLock<bool>,
    displays_tray_hicon: RwLock<usize>,
    recalc_pending: AtomicBool,
    tray_changed_pending: AtomicBool,
    explorer_hooks: RwLock<Vec<usize>>,
}

static DAEMON_CTX: OnceLock<Arc<DaemonCtx>> = OnceLock::new();

pub struct InstanceGuard(HANDLE);

impl Drop for InstanceGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: Closes mutex handle acquired in try_acquire_single_instance.
            unsafe {
                let _ = windows::Win32::Foundation::CloseHandle(self.0);
            }
        }
    }
}

pub fn try_acquire_single_instance() -> Option<InstanceGuard> {
    // SAFETY: Creates a named local mutex; ERROR_ALREADY_EXISTS means another daemon is running.
    unsafe {
        let handle = CreateMutexW(None, false, MUTEX_NAME).ok()?;
        if GetLastError() == windows::Win32::Foundation::ERROR_ALREADY_EXISTS {
            let _ = windows::Win32::Foundation::CloseHandle(handle);
            return None;
        }
        Some(InstanceGuard(handle))
    }
}

pub fn run_daemon(
    initial_cfg: Config,
    config_path: PathBuf,
    os_profile: OsProfile,
    open_ui_on_start: bool,
) -> anyhow::Result<()> {
    let _guard = match try_acquire_single_instance() {
        Some(g) => g,
        None => {
            let _ = send_ipc(&IpcRequest::ApplyConfig { config: initial_cfg });
            if open_ui_on_start {
                let _ = send_ipc(&IpcRequest::OpenUi);
            }
            return Ok(());
        }
    };

    let engine = EngineHandle::spawn(initial_cfg.clone(), os_profile);
    // SAFETY: RegisterWindowMessageW returns a unique system-wide message ID for Explorer restarts.
    let taskbar_created_msg = unsafe { RegisterWindowMessageW(windows::core::w!("TaskbarCreated")) };

    let ctx = Arc::new(DaemonCtx {
        daemon_hwnd: RwLock::new(0),
        config: RwLock::new(initial_cfg.clone()),
        config_dirty: AtomicBool::new(false),
        config_path,
        engine_tx: engine.tx.clone(),
        telemetry: Arc::clone(&engine.telemetry),
        initial_telem_written: AtomicBool::new(false),
        last_telem_bytes: RwLock::new(Vec::new()),
        taskbar_created_msg,
        tray_added: RwLock::new(false),
        displays_tray_added: RwLock::new(false),
        displays_tray_hicon: RwLock::new(0),
        recalc_pending: AtomicBool::new(false),
        tray_changed_pending: AtomicBool::new(false),
        explorer_hooks: RwLock::new(Vec::new()),
    });
    let _ = DAEMON_CTX.set(Arc::clone(&ctx));

    let hwnd = create_daemon_window()?;
    if let Ok(mut h) = ctx.daemon_hwnd.write() {
        *h = hwnd.0 as usize;
    }

    // Kernel-level zero-polling watcher for external edits to `config.toml` (CLI / AI / text editor).
    let config_watcher = spawn_config_watcher(ctx.config_path.clone(), hwnd);

    // Permit IPC & TaskbarCreated through UIPI in case daemon was started elevated.
    win32_api::allow_message_through_uipi(hwnd, WM_COPYDATA);
    if taskbar_created_msg != 0 {
        win32_api::allow_message_through_uipi(hwnd, taskbar_created_msg);
    }

    if initial_cfg.show_tray_icon {
        add_tray_icon(hwnd, &ctx);
    }
    sync_displays_tray_icon(hwnd, &ctx, &initial_cfg);

    // SAFETY: Subscribe to session lock/unlock events and WinEvent hooks (zero polling latency).
    unsafe {
        let _ = WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION);
        let _ = SetTimer(Some(hwnd), TIMER_TELEMETRY_ID, 1500, None);
    }
    let global_hooks = install_global_win_events();
    reinstall_explorer_win_events(&ctx);

    // Write initial snapshot immediately only if engine already published live monitors;
    // otherwise TIMER_TELEMETRY_ID flushes once as soon as monitors are populated.
    if should_write_initial_telemetry_ctx(&ctx) {
        write_telemetry_file(&ctx);
        ctx.initial_telem_written.store(true, Ordering::Release);
    }

    if open_ui_on_start {
        spawn_ui_process();
    }

    // Win32 message pump.
    let mut msg = MSG::default();
    // SAFETY: Standard Win32 message loop for hidden IPC/tray window.
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        drop(config_watcher);
        flush_pending_config_save(&ctx);
        for h in global_hooks {
            let _ = UnhookWinEvent(h);
        }
        unhook_explorer_win_events(&ctx);
        let _ = WTSUnRegisterSessionNotification(hwnd);
        remove_tray_icon(hwnd, &ctx);
        remove_displays_tray_icon(hwnd, &ctx);
        crate::flyouts::brightness::shutdown_all();
        let _ = DestroyWindow(hwnd);
    }

    engine.shutdown();
    let _ = std::fs::remove_file(telemetry_file_path());
    Ok(())
}

struct ConfigWatcherGuard {
    stop_event: HANDLE,
    join: Option<JoinHandle<()>>,
}

impl Drop for ConfigWatcherGuard {
    fn drop(&mut self) {
        if !self.stop_event.is_invalid() {
            // SAFETY: Signals the watcher thread to break out of WaitForMultipleObjects cleanly.
            unsafe {
                let _ = SetEvent(self.stop_event);
            }
        }
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
        if !self.stop_event.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.stop_event);
            }
        }
    }
}

/// Sleeps in the Windows kernel on directory notifications (0% idle CPU, 0 wakeups/sec).
/// Notifies the daemon window whenever `config.toml` changes externally.
fn spawn_config_watcher(config_path: PathBuf, daemon_hwnd: HWND) -> Option<ConfigWatcherGuard> {
    let dir = config_path.parent()?.to_path_buf();
    let stop_event = unsafe { CreateEventW(None, true, false, PCWSTR::null()).ok()? };
    let stop_raw = stop_event.0 as usize;
    let hwnd_raw = daemon_hwnd.0 as usize;

    let join = std::thread::Builder::new()
        .name("tf-config-watch".to_string())
        .spawn(move || {
            let stop_h = HANDLE(stop_raw as *mut _);
            let mut dir_wide: Vec<u16> = dir.as_os_str().encode_wide().collect();
            dir_wide.push(0);

            // SAFETY: Watches the directory containing `config.toml` for writes and atomic renames.
            let change_h = unsafe {
                FindFirstChangeNotificationW(
                    PCWSTR(dir_wide.as_ptr()),
                    false,
                    FILE_NOTIFY_CHANGE_LAST_WRITE | FILE_NOTIFY_CHANGE_FILE_NAME,
                )
            };
            let Ok(change_h) = change_h else {
                return;
            };
            if change_h.is_invalid() {
                return;
            }

            let handles = [stop_h, change_h];
            loop {
                let wait = unsafe { WaitForMultipleObjects(&handles, false, INFINITE) };
                if wait == WAIT_OBJECT_0 {
                    break;
                }
                if wait.0 == WAIT_OBJECT_0.0 + 1 {
                    // Coalesce rapid write + atomic rename bursts without spinning.
                    std::thread::sleep(Duration::from_millis(120));
                    if config_path.exists() {
                        unsafe {
                            let _ = PostMessageW(
                                Some(HWND(hwnd_raw as *mut _)),
                                WM_CONFIG_FILE_CHANGED,
                                WPARAM(0),
                                LPARAM(0),
                            );
                        }
                    }
                    if unsafe { FindNextChangeNotification(change_h) }.is_err() {
                        break;
                    }
                } else {
                    break;
                }
            }
            unsafe {
                let _ = FindCloseChangeNotification(change_h);
            }
        })
        .ok()?;

    Some(ConfigWatcherGuard {
        stop_event,
        join: Some(join),
    })
}

fn create_daemon_window() -> anyhow::Result<HWND> {
    // SAFETY: Registers and creates our hidden message-only-capable top-level window
    // (top-level invisible window, not HWND_MESSAGE, so it receives TaskbarCreated & WM_DISPLAYCHANGE).
    unsafe {
        let hinst = GetModuleHandleW(None)?;
        let wc = WNDCLASSW {
            lpfnWndProc: Some(daemon_wndproc),
            hInstance: hinst.into(),
            lpszClassName: DAEMON_CLASS,
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            DAEMON_CLASS,
            windows::core::w!("TaskbarFlow Daemon"),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            None,
            None,
            Some(hinst.into()),
            None,
        )?;
        Ok(hwnd)
    }
}

/// Displays a Windows tray balloon/toast notification via the daemon's tray icon (e.g. calendar reminders).
pub fn show_tray_notification(title: &str, body: &str) {
    let Some(ctx) = DAEMON_CTX.get() else {
        return;
    };
    let raw_hwnd = ctx.daemon_hwnd.read().map(|g| *g).unwrap_or(0);
    if raw_hwnd == 0 {
        return;
    }
    let hwnd = HWND(raw_hwnd as *mut std::ffi::c_void);
    let tray_added = ctx.tray_added.read().map(|g| *g).unwrap_or(false);
    let mut nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        uFlags: NIF_INFO,
        dwInfoFlags: NIIF_INFO,
        ..Default::default()
    };
    for (dst, src) in nid
        .szInfoTitle
        .iter_mut()
        .take(63)
        .zip(title.encode_utf16())
    {
        *dst = src;
    }
    for (dst, src) in nid.szInfo.iter_mut().take(255).zip(body.encode_utf16()) {
        *dst = src;
    }
    // SAFETY: Updates the daemon tray icon with a balloon/toast notification.
    unsafe {
        if tray_added {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
        } else {
            let icon_px = GetSystemMetrics(SM_CXSMICON).max(16);
            nid.uFlags |= NIF_ICON | NIF_TIP;
            nid.hIcon = win32_api::load_embedded_icon(icon_px);
            let _ = Shell_NotifyIconW(NIM_ADD, &nid);
            let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
        }
    }
}

fn add_tray_icon(hwnd: HWND, ctx: &DaemonCtx) {
    // SAFETY: Queries standard small icon size for crisp DPI-matched tray rendering.
    let icon_px = unsafe { GetSystemMetrics(SM_CXSMICON) }.max(16);
    let mut nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
        uCallbackMessage: WM_TRAY_CALLBACK,
        hIcon: win32_api::load_embedded_icon(icon_px),
        ..Default::default()
    };
    let tip = "TaskbarFlow — клик: настройки";
    for (dst, src) in nid.szTip.iter_mut().zip(tip.encode_utf16()) {
        *dst = src;
    }
    // SAFETY: Adds tray icon owned by `hwnd`.
    unsafe {
        if Shell_NotifyIconW(NIM_ADD, &nid).as_bool()
            && let Ok(mut g) = ctx.tray_added.write()
        {
            *g = true;
        }
    }
}

fn remove_tray_icon(hwnd: HWND, ctx: &DaemonCtx) {
    let is_added = ctx.tray_added.read().map(|g| *g).unwrap_or(false);
    if !is_added {
        return;
    }
    let nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        ..Default::default()
    };
    // SAFETY: Removes tray icon owned by `hwnd`.
    unsafe {
        let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
    }
    if let Ok(mut g) = ctx.tray_added.write() {
        *g = false;
    }
}

/// Returns the screen bounding rect of our optional Displays/Brightness tray icon (for flyout
/// anchoring and zero-latency mouse-wheel brightness scrolling).
pub fn displays_tray_icon_rect() -> Option<RECT> {
    let ctx = DAEMON_CTX.get()?;
    if !ctx.displays_tray_added.read().map(|g| *g).unwrap_or(false) {
        return None;
    }
    let raw_hwnd = ctx.daemon_hwnd.read().map(|g| *g).unwrap_or(0);
    if raw_hwnd == 0 {
        return None;
    }
    let id = NOTIFYICONIDENTIFIER {
        cbSize: std::mem::size_of::<NOTIFYICONIDENTIFIER>() as u32,
        hWnd: HWND(raw_hwnd as *mut std::ffi::c_void),
        uID: TRAY_DISPLAYS_UID,
        ..Default::default()
    };
    // SAFETY: Standard Shell query returning the taskbar icon rectangle.
    let rc = unsafe { Shell_NotifyIconGetRect(&id) }.ok()?;
    if rc.right > rc.left && rc.bottom > rc.top {
        Some(rc)
    } else {
        None
    }
}

fn create_sun_tray_hicon(size_px: i32, dark_taskbar: bool) -> HICON {
    let sz = size_px.clamp(16, 64) as usize;
    let bmi = BITMAPV5HEADER {
        bV5Size: std::mem::size_of::<BITMAPV5HEADER>() as u32,
        bV5Width: sz as i32,
        bV5Height: -(sz as i32),
        bV5Planes: 1,
        bV5BitCount: 32,
        bV5Compression: BI_RGB,
        bV5RedMask: 0x00FF_0000,
        bV5GreenMask: 0x0000_FF00,
        bV5BlueMask: 0x0000_00FF,
        bV5AlphaMask: 0xFF00_0000,
        ..Default::default()
    };
    let mut bits_ptr: *mut std::ffi::c_void = std::ptr::null_mut();
    // SAFETY: Builds a crisp procedural 32-bit ARGB sun HICON in memory and frees temporary GDI bitmaps.
    unsafe {
        let sdc = GetDC(None);
        let color_bmp = CreateDIBSection(
            Some(sdc),
            (&bmi as *const BITMAPV5HEADER).cast(),
            DIB_RGB_COLORS,
            &mut bits_ptr,
            None,
            0,
        );
        let _ = ReleaseDC(None, sdc);
        let Ok(color_bmp) = color_bmp else {
            return win32_api::load_embedded_icon(size_px);
        };
        if color_bmp.is_invalid() || bits_ptr.is_null() {
            return win32_api::load_embedded_icon(size_px);
        }

        let pixels = std::slice::from_raw_parts_mut(bits_ptr as *mut u8, sz * sz * 4);
        pixels.fill(0);
        let (cr, cg, cb) = if dark_taskbar {
            (248u8, 248u8, 252u8)
        } else {
            (32u8, 36u8, 44u8)
        };
        let cx = (sz as f32 - 1.0) * 0.5;
        let cy = cx;
        let scale = sz as f32 / 16.0;
        let ring_r = 3.2 * scale;
        let ring_half_w = 0.72 * scale;
        let ray_in = 5.0 * scale;
        let ray_out = 7.1 * scale;
        let ray_half_w = 0.68 * scale;

        let ray_dirs: [(f32, f32); 8] = std::array::from_fn(|i| {
            let a = (i as f32) * (std::f32::consts::TAU / 8.0);
            (a.cos(), a.sin())
        });

        for y in 0..sz {
            for x in 0..sz {
                let dx = x as f32 - cx;
                let dy = y as f32 - cy;
                let dist = (dx * dx + dy * dy).sqrt();
                let ring_cov = (ring_half_w + 0.65 - (dist - ring_r).abs()).clamp(0.0, 1.0);
                let mut ray_cov = 0.0f32;
                for &(ux, uy) in &ray_dirs {
                    let proj = dx * ux + dy * uy;
                    if proj >= ray_in - 0.6 && proj <= ray_out + 0.6 {
                        let perp = (dx * uy - dy * ux).abs();
                        let end_fade = (proj - (ray_in - 0.6))
                            .min((ray_out + 0.6) - proj)
                            .clamp(0.0, 1.0);
                        let c = ((ray_half_w + 0.55 - perp).clamp(0.0, 1.0)) * end_fade;
                        if c > ray_cov {
                            ray_cov = c;
                        }
                    }
                }
                let alpha = ring_cov.max(ray_cov).clamp(0.0, 1.0);
                if alpha > 0.01 {
                    let a8 = (alpha * 255.0).round() as u8;
                    let off = (y * sz + x) * 4;
                    pixels[off] = cb;
                    pixels[off + 1] = cg;
                    pixels[off + 2] = cr;
                    pixels[off + 3] = a8;
                }
            }
        }

        let mask_bmp = CreateBitmap(sz as i32, sz as i32, 1, 1, None);
        let ii = ICONINFO {
            fIcon: true.into(),
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: mask_bmp,
            hbmColor: color_bmp,
        };
        let icon = CreateIconIndirect(&ii).unwrap_or_default();
        let _ = DeleteObject(HGDIOBJ(color_bmp.0));
        let _ = DeleteObject(HGDIOBJ(mask_bmp.0));
        if icon.is_invalid() {
            win32_api::load_embedded_icon(size_px)
        } else {
            icon
        }
    }
}

fn add_displays_tray_icon(hwnd: HWND, ctx: &DaemonCtx, cfg: &Config) {
    let icon_px = unsafe { GetSystemMetrics(SM_CXSMICON) }.max(16);
    let dark_bar = cfg.ui_theme != UiTheme::Light;
    let hicon = create_sun_tray_hicon(icon_px, dark_bar);
    let mut nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_DISPLAYS_UID,
        uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
        uCallbackMessage: WM_DISPLAYS_TRAY_CALLBACK,
        hIcon: hicon,
        ..Default::default()
    };
    let tip = if cfg.ui_lang == "ru" {
        "Экраны и яркость — клик: шторка, колёсико: яркость"
    } else {
        "Displays & Brightness — click: flyout, wheel: brightness"
    };
    for (dst, src) in nid.szTip.iter_mut().take(127).zip(tip.encode_utf16()) {
        *dst = src;
    }
    let already = ctx.displays_tray_added.read().map(|g| *g).unwrap_or(false);
    let ok = unsafe {
        Shell_NotifyIconW(if already { NIM_MODIFY } else { NIM_ADD }, &nid).as_bool()
    };
    if ok {
        if let Ok(mut g) = ctx.displays_tray_added.write() {
            *g = true;
        }
        let prev = ctx
            .displays_tray_hicon
            .write()
            .map(|mut g| std::mem::replace(&mut *g, hicon.0 as usize))
            .unwrap_or(0);
        if prev != 0 && prev != hicon.0 as usize {
            unsafe {
                let _ = DestroyIcon(HICON(prev as *mut std::ffi::c_void));
            }
        }
    } else if !hicon.is_invalid() {
        unsafe {
            let _ = DestroyIcon(hicon);
        }
    }
}

fn remove_displays_tray_icon(hwnd: HWND, ctx: &DaemonCtx) {
    let is_added = ctx.displays_tray_added.read().map(|g| *g).unwrap_or(false);
    if is_added {
        let nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: TRAY_DISPLAYS_UID,
            ..Default::default()
        };
        unsafe {
            let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
        }
        if let Ok(mut g) = ctx.displays_tray_added.write() {
            *g = false;
        }
    }
    let prev = ctx
        .displays_tray_hicon
        .write()
        .map(|mut g| std::mem::take(&mut *g))
        .unwrap_or(0);
    if prev != 0 {
        unsafe {
            let _ = DestroyIcon(HICON(prev as *mut std::ffi::c_void));
        }
    }
}

fn sync_displays_tray_icon(hwnd: HWND, ctx: &DaemonCtx, cfg: &Config) {
    if cfg.flyout_displays && !cfg.paused {
        add_displays_tray_icon(hwnd, ctx, cfg);
    } else {
        remove_displays_tray_icon(hwnd, ctx);
        crate::flyouts::brightness::shutdown_all();
    }
}

fn show_displays_tray_menu(hwnd: HWND, ctx: &DaemonCtx) {
    let (link_all, night_on, is_ru) = ctx
        .config
        .read()
        .map(|c| (c.displays_link_all, c.night_light_enabled, c.ui_lang == "ru"))
        .unwrap_or((false, false, false));
    let awake = crate::flyouts::brightness::keep_awake_status();
    unsafe {
        let Ok(hmenu) = CreatePopupMenu() else { return };
        let (l_open, l_link, l_night, l_off, l_30, l_1h, l_2h, l_inf, l_cfg) = if is_ru {
            (
                windows::core::w!("Открыть шторку «Экраны»"),
                windows::core::w!("Связать все мониторы"),
                windows::core::w!("Ночной свет"),
                windows::core::w!("Не гасить экран: Выкл"),
                windows::core::w!("Не гасить экран: 30 мин"),
                windows::core::w!("Не гасить экран: 1 час"),
                windows::core::w!("Не гасить экран: 2 часа"),
                windows::core::w!("Не гасить экран: Пока не выключу"),
                windows::core::w!("Настройки TaskbarFlow"),
            )
        } else {
            (
                windows::core::w!("Open Displays flyout"),
                windows::core::w!("Link all monitors"),
                windows::core::w!("Night Light"),
                windows::core::w!("Keep screen on: Off"),
                windows::core::w!("Keep screen on: 30 min"),
                windows::core::w!("Keep screen on: 1 hour"),
                windows::core::w!("Keep screen on: 2 hours"),
                windows::core::w!("Keep screen on: Indefinite"),
                windows::core::w!("TaskbarFlow Studio"),
            )
        };
        let chk = |b: bool| MF_STRING | if b { MF_CHECKED } else { MF_UNCHECKED };
        let _ = AppendMenuW(hmenu, MF_STRING, MENU_DISPLAYS_OPEN, l_open);
        let _ = AppendMenuW(hmenu, chk(link_all), MENU_DISPLAYS_LINK, l_link);
        let _ = AppendMenuW(hmenu, chk(night_on), MENU_DISPLAYS_NIGHT, l_night);
        let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR::null());
        let is_off = awake.mode == crate::flyouts::brightness::KeepAwakeMode::Off;
        let is_inf = awake.mode == crate::flyouts::brightness::KeepAwakeMode::Indefinite;
        let is_t = |s: u64| {
            awake.mode == crate::flyouts::brightness::KeepAwakeMode::Timed && awake.total_secs == s
        };
        let _ = AppendMenuW(hmenu, chk(is_off), MENU_DISPLAYS_AWAKE_OFF, l_off);
        let _ = AppendMenuW(hmenu, chk(is_t(1800)), MENU_DISPLAYS_AWAKE_30M, l_30);
        let _ = AppendMenuW(hmenu, chk(is_t(3600)), MENU_DISPLAYS_AWAKE_1H, l_1h);
        let _ = AppendMenuW(hmenu, chk(is_t(7200)), MENU_DISPLAYS_AWAKE_2H, l_2h);
        let _ = AppendMenuW(hmenu, chk(is_inf), MENU_DISPLAYS_AWAKE_INF, l_inf);
        let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(hmenu, MF_STRING, MENU_OPEN_UI, l_cfg);

        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd);
        let _ = TrackPopupMenu(
            hmenu,
            TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RIGHTBUTTON,
            pt.x,
            pt.y,
            Some(0),
            hwnd,
            None,
        );
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(hmenu);
    }
}

fn show_tray_menu(hwnd: HWND, ctx: &DaemonCtx) {
    let (paused, is_ru) = ctx
        .config
        .read()
        .map(|c| (c.paused, c.ui_lang == "ru"))
        .unwrap_or((false, false));
    // SAFETY: Builds native Win32 popup menu and tracks selection synchronously.
    unsafe {
        let Ok(hmenu) = CreatePopupMenu() else { return };
        let (lbl_open, lbl_pause, lbl_rescan, lbl_folder, lbl_exit) = if is_ru {
            (
                windows::core::w!("Настройки TaskbarFlow"),
                windows::core::w!("Пауза (вернуть панель влево)"),
                windows::core::w!("Пересканировать мониторы"),
                windows::core::w!("Открыть папку программы"),
                windows::core::w!("Сбросить панель и выйти"),
            )
        } else {
            (
                windows::core::w!("TaskbarFlow Studio"),
                windows::core::w!("Pause (restore left alignment)"),
                windows::core::w!("Rescan monitors"),
                windows::core::w!("Open app folder"),
                windows::core::w!("Revert & Exit"),
            )
        };
        let _ = AppendMenuW(hmenu, MF_STRING, MENU_OPEN_UI, lbl_open);
        let _ = AppendMenuW(
            hmenu,
            MF_STRING | if paused { MF_CHECKED } else { MF_UNCHECKED },
            MENU_TOGGLE_PAUSE,
            lbl_pause,
        );
        let _ = AppendMenuW(hmenu, MF_STRING, MENU_RESTART_ENGINE, lbl_rescan);
        let _ = AppendMenuW(hmenu, MF_STRING, MENU_OPEN_FOLDER, lbl_folder);
        let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(hmenu, MF_STRING, MENU_REVERT_EXIT, lbl_exit);

        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd);
        let _ = TrackPopupMenu(
            hmenu,
            TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RIGHTBUTTON,
            pt.x,
            pt.y,
            Some(0),
            hwnd,
            None,
        );
        // Required per MSDN Q135788 so clicking outside dismisses the tray menu cleanly.
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(hmenu);
    }
}

/// Global WinEvents are limited strictly to top-level window focus/minimize/move/cloak transitions.
fn install_global_win_events() -> Vec<HWINEVENTHOOK> {
    let ranges = [
        (EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND),
        (EVENT_SYSTEM_MOVESIZEEND, EVENT_SYSTEM_MOVESIZEEND),
        (EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MINIMIZEEND),
        (EVENT_OBJECT_CLOAKED, EVENT_OBJECT_UNCLOAKED),
    ];
    let mut hooks = Vec::with_capacity(ranges.len());
    for (min, max) in ranges {
        // SAFETY: Out-of-context WinEvent hook runs callback on this thread's message pump.
        let h = unsafe {
            SetWinEventHook(
                min,
                max,
                None,
                Some(win_event_proc),
                0,
                0,
                WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
            )
        };
        if !h.is_invalid() {
            hooks.push(h);
        }
    }
    hooks
}

fn unhook_explorer_win_events(ctx: &DaemonCtx) {
    if let Ok(mut list) = ctx.explorer_hooks.write() {
        for raw in list.drain(..) {
            // SAFETY: Unhooks previously registered HWINEVENTHOOK.
            unsafe {
                let _ = UnhookWinEvent(HWINEVENTHOOK(raw as *mut _));
            }
        }
    }
}

/// High-frequency structural events (CREATE/DESTROY/SHOW/HIDE/REORDER/LOCATIONCHANGE) are scoped
/// strictly to `explorer.exe`'s PID so foreign apps (browsers, IDEs, games) cause 0 WinEvent traffic.
fn reinstall_explorer_win_events(ctx: &DaemonCtx) {
    unhook_explorer_win_events(ctx);
    let Some(explorer_pid) = win32_api::find_explorer_pid() else {
        return;
    };
    let ranges = [
        (EVENT_OBJECT_CREATE, EVENT_OBJECT_DESTROY),
        (EVENT_OBJECT_SHOW, EVENT_OBJECT_HIDE),
        (EVENT_OBJECT_REORDER, EVENT_OBJECT_REORDER),
        (EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_LOCATIONCHANGE),
    ];
    let mut installed = Vec::with_capacity(ranges.len());
    for (min, max) in ranges {
        // SAFETY: Out-of-context WinEvent hook scoped exclusively to explorer.exe PID.
        let h = unsafe {
            SetWinEventHook(
                min,
                max,
                None,
                Some(win_event_proc),
                explorer_pid,
                0,
                WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
            )
        };
        if !h.is_invalid() {
            installed.push(h.0 as usize);
        }
    }
    if let Ok(mut list) = ctx.explorer_hooks.write() {
        *list = installed;
    }
}

unsafe extern "system" fn win_event_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    id_child: i32,
    _thread: u32,
    _time: u32,
) {
    // Ignore non-window child object events (caret, scrollbars, DOM children) to keep idle CPU ~0%.
    if id_object != 0 || id_child != 0 {
        return;
    }
    let Some(ctx) = DAEMON_CTX.get() else { return };
    if matches!(
        event,
        EVENT_OBJECT_CREATE
            | EVENT_OBJECT_DESTROY
            | EVENT_OBJECT_SHOW
            | EVENT_OBJECT_HIDE
            | EVENT_OBJECT_LOCATIONCHANGE
            | EVENT_OBJECT_REORDER
    ) {
        let cls = win32_api::get_class_name(hwnd);
        if matches!(
            cls.as_str(),
            "TrayNotifyWnd"
                | "ToolbarWindow32"
                | "TrayClockWClass"
                | "InputIndicatorButton"
                | "TrayInputIndicatorWClass"
        ) {
            ctx.tray_changed_pending.store(true, Ordering::Release);
        } else if !matches!(
            cls.as_str(),
            "Shell_TrayWnd" | "Shell_SecondaryTrayWnd" | "MSTaskListWClass" | "ReBarWindow32"
        ) {
            return;
        }
    }

    // Coalesce burst WinEvents into a single 16ms wake-up so the engine channel can never back up.
    if !ctx.recalc_pending.swap(true, Ordering::AcqRel)
        && let Ok(h) = ctx.daemon_hwnd.read()
        && *h != 0
    {
        // SAFETY: Arms a 16ms one-shot coalescing timer on the daemon message window.
        unsafe {
            let _ = SetTimer(Some(HWND(*h as *mut _)), TIMER_RECALC_COALESCE_ID, 16, None);
        }
    }
}

fn schedule_debounced_config_save(hwnd: HWND, ctx: &DaemonCtx) {
    ctx.config_dirty.store(true, Ordering::Release);
    // SAFETY: Trailing 400ms debounce timer coalesces rapid UI slider drags into a single disk write.
    unsafe {
        let _ = SetTimer(Some(hwnd), TIMER_CONFIG_SAVE_ID, 400, None);
    }
}

fn flush_pending_config_save(ctx: &DaemonCtx) {
    if ctx.config_dirty.swap(false, Ordering::AcqRel)
        && let Ok(g) = ctx.config.read()
    {
        let _ = g.save(&ctx.config_path);
    }
}

unsafe fn read_lparam_wide_str(lparam: LPARAM) -> Option<String> {
    if lparam.0 == 0 {
        return None;
    }
    let ptr = lparam.0 as *const u16;
    let mut buf = Vec::with_capacity(32);
    for i in 0..64 {
        // SAFETY: WM_SETTINGCHANGE lParam (when non-zero) is a NUL-terminated UTF-16 string.
        let ch = unsafe { *ptr.add(i) };
        if ch == 0 {
            break;
        }
        buf.push(ch);
    }
    Some(String::from_utf16_lossy(&buf))
}

unsafe extern "system" fn daemon_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if let Some(ctx) = DAEMON_CTX.get() {
        if msg == ctx.taskbar_created_msg && msg != 0 {
            let show_tray = ctx.config.read().map(|c| c.show_tray_icon).unwrap_or(true);
            if show_tray {
                add_tray_icon(hwnd, ctx);
            }
            if let Ok(cfg) = ctx.config.read().map(|g| g.clone()) {
                if let Ok(mut g) = ctx.displays_tray_added.write() {
                    *g = false;
                }
                sync_displays_tray_icon(hwnd, ctx, &cfg);
            }
            reinstall_explorer_win_events(ctx);
            let _ = ctx.engine_tx.send(EngineCommand::ReenumerateTaskbars);
            return LRESULT(0);
        }

        match msg {
            WM_DISPLAYCHANGE => {
                crate::flyouts::brightness::invalidate_cache();
                let _ = ctx.engine_tx.send(EngineCommand::ReenumerateTaskbars);
                return LRESULT(0);
            }
            WM_SETTINGCHANGE => {
                if wparam.0 == SPI_SETDESKWALLPAPER {
                    let _ = ctx.engine_tx.send(EngineCommand::InvalidateWallpaper);
                } else if wparam.0 == SPI_SETWORKAREA {
                    let _ = ctx.engine_tx.send(EngineCommand::ReenumerateTaskbars);
                } else if let Some(section) = unsafe { read_lparam_wide_str(lparam) }
                    && (section.eq_ignore_ascii_case("TraySettings")
                        || section.eq_ignore_ascii_case("ImmersiveColorSet"))
                {
                    let _ = ctx.engine_tx.send(EngineCommand::ReenumerateTaskbars);
                }
                return LRESULT(0);
            }
            WM_POWERBROADCAST => {
                if matches!(
                    wparam.0,
                    PBT_APMRESUMESUSPEND | PBT_APMRESUMEAUTOMATIC | PBT_APMPOWERSTATUSCHANGE
                ) {
                    crate::flyouts::brightness::invalidate_cache();
                    let _ = ctx.engine_tx.send(EngineCommand::ReenumerateTaskbars);
                }
                return LRESULT(0);
            }
            WM_WTSSESSION_CHANGE => {
                if wparam.0 == WTS_SESSION_LOCK as usize {
                    let _ = ctx.engine_tx.send(EngineCommand::SetSessionLocked(true));
                } else if wparam.0 == WTS_SESSION_UNLOCK as usize {
                    let _ = ctx.engine_tx.send(EngineCommand::SetSessionLocked(false));
                }
                return LRESULT(0);
            }
            WM_TIMER if wparam.0 == TIMER_RECALC_COALESCE_ID => {
                // SAFETY: Cancel one-shot coalesce timer before dispatching.
                unsafe {
                    let _ = KillTimer(Some(hwnd), TIMER_RECALC_COALESCE_ID);
                }
                ctx.recalc_pending.store(false, Ordering::Release);
                if ctx.tray_changed_pending.swap(false, Ordering::AcqRel) {
                    let _ = ctx.engine_tx.send(EngineCommand::TrayNotifyChanged);
                } else {
                    let _ = ctx.engine_tx.send(EngineCommand::TriggerRecalc);
                }
                return LRESULT(0);
            }
            WM_TIMER if wparam.0 == TIMER_CONFIG_SAVE_ID => {
                // SAFETY: Cancel one-shot debounce timer and persist config to disk.
                unsafe {
                    let _ = KillTimer(Some(hwnd), TIMER_CONFIG_SAVE_ID);
                }
                flush_pending_config_save(ctx);
                return LRESULT(0);
            }
            WM_TIMER if wparam.0 == TIMER_TELEMETRY_ID => {
                // Retry tray icon registration if Explorer was still starting at logon.
                let want_tray = ctx.config.read().map(|c| c.show_tray_icon).unwrap_or(true);
                let has_tray = ctx.tray_added.read().map(|g| *g).unwrap_or(false);
                if want_tray && !has_tray {
                    add_tray_icon(hwnd, ctx);
                }
                if let Ok(cfg) = ctx.config.read().map(|c| c.clone()) {
                    let want_disp = cfg.flyout_displays && !cfg.paused;
                    let has_disp = ctx.displays_tray_added.read().map(|g| *g).unwrap_or(false);
                    if want_disp && !has_disp {
                        add_displays_tray_icon(hwnd, ctx, &cfg);
                    }
                }
                // Flush once after engine populates monitors, then only while Studio UI is open.
                let need_initial = should_write_initial_telemetry_ctx(ctx);
                let ui_open = unsafe { FindWindowW(PCWSTR::null(), UI_WINDOW_TITLE) }
                    .is_ok_and(|h| !h.is_invalid());
                if need_initial || ui_open {
                    write_telemetry_file(ctx);
                    if need_initial {
                        ctx.initial_telem_written.store(true, Ordering::Release);
                    }
                }
                return LRESULT(0);
            }
            WM_TRAY_CALLBACK => {
                let mouse_msg = (lparam.0 & 0xFFFF) as u32;
                if mouse_msg == WM_LBUTTONUP {
                    write_telemetry_file(ctx);
                    spawn_ui_process();
                } else if mouse_msg == WM_RBUTTONUP {
                    show_tray_menu(hwnd, ctx);
                }
                return LRESULT(0);
            }
            WM_DISPLAYS_TRAY_CALLBACK => {
                let mouse_msg = (lparam.0 & 0xFFFF) as u32;
                if mouse_msg == WM_LBUTTONUP {
                    let _ = ctx
                        .engine_tx
                        .send(EngineCommand::OpenFlyout("displays".to_string()));
                } else if mouse_msg == WM_RBUTTONUP {
                    show_displays_tray_menu(hwnd, ctx);
                }
                return LRESULT(0);
            }
            WM_CONFIG_FILE_CHANGED => {
                apply_external_config_reload(hwnd, ctx);
                return LRESULT(0);
            }
            WM_COMMAND => {
                let id = wparam.0 & 0xFFFF;
                match id {
                    MENU_OPEN_UI => {
                        write_telemetry_file(ctx);
                        spawn_ui_process();
                    }
                    MENU_TOGGLE_PAUSE => handle_ipc(hwnd, ctx, IpcRequest::TogglePause),
                    MENU_RESTART_ENGINE => handle_ipc(hwnd, ctx, IpcRequest::RestartEngine),
                    MENU_OPEN_FOLDER => open_app_folder(),
                    MENU_REVERT_EXIT => handle_ipc(hwnd, ctx, IpcRequest::StopDaemon),
                    MENU_DISPLAYS_OPEN => {
                        let _ = ctx
                            .engine_tx
                            .send(EngineCommand::OpenFlyout("displays".to_string()));
                    }
                    MENU_DISPLAYS_LINK => {
                        if let Ok(mut g) = ctx.config.write() {
                            g.displays_link_all = !g.displays_link_all;
                            let next = g.clone();
                            let _ = next.save(&ctx.config_path);
                            ctx.config_dirty.store(false, Ordering::Release);
                            let _ = ctx.engine_tx.send(EngineCommand::ApplyConfig(next));
                        }
                    }
                    MENU_DISPLAYS_NIGHT => {
                        if let Ok(mut g) = ctx.config.write() {
                            g.night_light_enabled = !g.night_light_enabled;
                            let next = g.clone();
                            let _ = crate::flyouts::brightness::apply_night_light_preserving_software(
                                next.night_light_enabled,
                                next.night_light_warmth,
                                next.night_light_brightness,
                            );
                            let _ = next.save(&ctx.config_path);
                            ctx.config_dirty.store(false, Ordering::Release);
                            let _ = ctx.engine_tx.send(EngineCommand::ApplyConfig(next));
                        }
                    }
                    MENU_DISPLAYS_AWAKE_OFF => crate::flyouts::brightness::stop_keep_awake(),
                    MENU_DISPLAYS_AWAKE_30M => crate::flyouts::brightness::set_keep_awake(
                        crate::flyouts::brightness::KeepAwakeMode::Timed,
                        Some(1800),
                    ),
                    MENU_DISPLAYS_AWAKE_1H => crate::flyouts::brightness::set_keep_awake(
                        crate::flyouts::brightness::KeepAwakeMode::Timed,
                        Some(3600),
                    ),
                    MENU_DISPLAYS_AWAKE_2H => crate::flyouts::brightness::set_keep_awake(
                        crate::flyouts::brightness::KeepAwakeMode::Timed,
                        Some(7200),
                    ),
                    MENU_DISPLAYS_AWAKE_INF => crate::flyouts::brightness::set_keep_awake(
                        crate::flyouts::brightness::KeepAwakeMode::Indefinite,
                        None,
                    ),
                    _ => {}
                }
                return LRESULT(0);
            }
            WM_COPYDATA => {
                // SAFETY: lparam points to a valid COPYDATASTRUCT during WM_COPYDATA.
                let cds = unsafe { &*(lparam.0 as *const COPYDATASTRUCT) };
                if cds.dwData == IPC_MAGIC && !cds.lpData.is_null() && cds.cbData > 0 {
                    let bytes = unsafe {
                        std::slice::from_raw_parts(cds.lpData as *const u8, cds.cbData as usize)
                    };
                    if let Ok(req) = serde_json::from_slice::<IpcRequest>(bytes) {
                        handle_ipc(hwnd, ctx, req);
                        return LRESULT(1);
                    }
                }
                return LRESULT(0);
            }
            WM_DESTROY => {
                // SAFETY: Terminates the daemon message loop cleanly.
                unsafe { PostQuitMessage(0) };
                return LRESULT(0);
            }
            _ => {}
        }
    }
    // SAFETY: Default window procedure for unhandled messages.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn sync_start_prefs_from_disk(cfg: &mut Config, path: &std::path::Path) {
    if path.exists() {
        let disk = Config::load_or_default(path);
        cfg.start_apps_view = disk.start_apps_view;
        cfg.start_apps_sort = disk.start_apps_sort;
    }
}

/// Applies external edits to `config.toml` live without rewriting the file (avoids self-trigger loops).
fn apply_external_config_reload(hwnd: HWND, ctx: &DaemonCtx) {
    if ctx.config_dirty.load(Ordering::Acquire) {
        return;
    }
    let Ok(raw) = std::fs::read_to_string(&ctx.config_path) else {
        return;
    };
    let Ok(mut disk_cfg) = toml::from_str::<Config>(&raw) else {
        return;
    };
    disk_cfg.sanitize();

    let changed = if let Ok(mut guard) = ctx.config.write() {
        if *guard == disk_cfg {
            false
        } else {
            *guard = disk_cfg.clone();
            true
        }
    } else {
        false
    };
    if !changed {
        return;
    }

    if disk_cfg.show_tray_icon {
        let added = ctx.tray_added.read().map(|g| *g).unwrap_or(false);
        if !added {
            add_tray_icon(hwnd, ctx);
        }
    } else {
        remove_tray_icon(hwnd, ctx);
    }
    sync_displays_tray_icon(hwnd, ctx, &disk_cfg);

    if disk_cfg.paused {
        let _ = ctx.engine_tx.send(EngineCommand::RevertAndPause);
    } else {
        let _ = ctx.engine_tx.send(EngineCommand::ApplyConfig(disk_cfg));
    }
    write_telemetry_file(ctx);
}

fn handle_ipc(hwnd: HWND, ctx: &DaemonCtx, req: IpcRequest) {
    match req {
        IpcRequest::ApplyConfig { mut config } => {
            sync_start_prefs_from_disk(&mut config, &ctx.config_path);
            config.sanitize();
            let show_tray = config.show_tray_icon;
            if let Ok(mut g) = ctx.config.write() {
                *g = config.clone();
            }
            schedule_debounced_config_save(hwnd, ctx);
            if show_tray {
                let added = ctx.tray_added.read().map(|g| *g).unwrap_or(false);
                if !added {
                    add_tray_icon(hwnd, ctx);
                }
            } else {
                remove_tray_icon(hwnd, ctx);
            }
            sync_displays_tray_icon(hwnd, ctx, &config);
            let _ = ctx.engine_tx.send(EngineCommand::ApplyConfig(config));
            write_telemetry_file(ctx);
        }
        IpcRequest::SetTheme { theme } => {
            if let Ok(mut g) = ctx.config.write() {
                sync_start_prefs_from_disk(&mut g, &ctx.config_path);
                g.ui_theme = theme;
                let _ = g.save(&ctx.config_path);
                ctx.config_dirty.store(false, Ordering::Release);
            }
        }
        IpcRequest::SetLang { lang } => {
            if (lang == "ru" || lang == "en")
                && let Ok(mut g) = ctx.config.write()
            {
                sync_start_prefs_from_disk(&mut g, &ctx.config_path);
                g.ui_lang = lang;
                let _ = g.save(&ctx.config_path);
                ctx.config_dirty.store(false, Ordering::Release);
            }
        }
        IpcRequest::FlushTelemetry => {
            write_telemetry_file(ctx);
            if ctx
                .telemetry
                .read()
                .map(|t| t.running && !t.monitors.is_empty())
                .unwrap_or(false)
            {
                ctx.initial_telem_written.store(true, Ordering::Release);
            }
        }
        IpcRequest::OpenUi => {
            write_telemetry_file(ctx);
            spawn_ui_process();
        }
        IpcRequest::TogglePause => {
            let next_cfg = if let Ok(mut g) = ctx.config.write() {
                g.paused = !g.paused;
                let _ = g.save(&ctx.config_path);
                ctx.config_dirty.store(false, Ordering::Release);
                g.clone()
            } else {
                return;
            };
            if next_cfg.paused {
                remove_displays_tray_icon(hwnd, ctx);
                crate::flyouts::brightness::shutdown_all();
                let _ = ctx.engine_tx.send(EngineCommand::RevertAndPause);
            } else {
                sync_displays_tray_icon(hwnd, ctx, &next_cfg);
                let _ = ctx.engine_tx.send(EngineCommand::ApplyConfig(next_cfg));
            }
            write_telemetry_file(ctx);
        }
        IpcRequest::RestartEngine => {
            reinstall_explorer_win_events(ctx);
            let _ = ctx.engine_tx.send(EngineCommand::ReenumerateTaskbars);
        }
        IpcRequest::StopDaemon => {
            flush_pending_config_save(ctx);
            // SAFETY: Posts WM_QUIT to exit message loop and trigger EngineHandle::shutdown().
            unsafe { PostQuitMessage(0) };
        }
        IpcRequest::StopLegacyTaskbarX => {
            let tx = ctx.engine_tx.clone();
            std::thread::spawn(move || {
                scheduler::stop_legacy_taskbarx();
                let _ = tx.send(EngineCommand::ReenumerateTaskbars);
            });
        }
        IpcRequest::SetAutostart { enabled, delay_sec } => {
            if let Ok(mut g) = ctx.config.write() {
                g.startup_delay_sec = delay_sec;
                let _ = g.save(&ctx.config_path);
                ctx.config_dirty.store(false, Ordering::Release);
            }
            let tx = ctx.engine_tx.clone();
            std::thread::spawn(move || {
                if let Ok(exe) = std::env::current_exe() {
                    if enabled {
                        let _ = scheduler::enable(&exe, delay_sec);
                    } else {
                        let _ = scheduler::disable();
                    }
                }
                let _ = tx.send(EngineCommand::RefreshAutostart);
            });
            write_telemetry_file(ctx);
        }
        IpcRequest::OpenFlyout { kind } => {
            let _ = ctx.engine_tx.send(EngineCommand::OpenFlyout(kind));
        }
        IpcRequest::SetKeepAwake { spec } => {
            if let Ok((mode, secs)) = crate::flyouts::brightness::parse_keep_awake_spec(&spec) {
                crate::flyouts::brightness::set_keep_awake(mode, secs);
            }
        }
    }
}

fn should_write_initial_telemetry(already_written: bool, telem: &EngineTelemetry) -> bool {
    !already_written && telem.running && !telem.monitors.is_empty()
}

fn should_write_initial_telemetry_ctx(ctx: &DaemonCtx) -> bool {
    if ctx.initial_telem_written.load(Ordering::Acquire) {
        return false;
    }
    ctx.telemetry
        .read()
        .map(|t| should_write_initial_telemetry(false, &t))
        .unwrap_or(false)
}

fn write_telemetry_file(ctx: &DaemonCtx) {
    let Ok(guard) = ctx.telemetry.read() else { return };
    let Ok(json) = serde_json::to_vec(&*guard) else { return };
    if let Ok(prev) = ctx.last_telem_bytes.read()
        && *prev == json
    {
        return;
    }
    let path = telemetry_file_path();
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, &json).is_ok()
        && std::fs::rename(&tmp, &path).is_ok()
        && let Ok(mut prev) = ctx.last_telem_bytes.write()
    {
        *prev = json;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::MonitorTelemetry;

    #[test]
    fn initial_telemetry_waits_for_live_monitors_and_fires_once() {
        let empty = EngineTelemetry::default();
        assert!(!should_write_initial_telemetry(false, &empty));

        let running_empty = EngineTelemetry {
            running: true,
            ..EngineTelemetry::default()
        };
        assert!(!should_write_initial_telemetry(false, &running_empty));

        let populated = EngineTelemetry {
            running: true,
            daemon_ram_kb: 12000,
            monitors: vec![MonitorTelemetry {
                hwnd: 1,
                name: "DISPLAY1".into(),
                is_primary: true,
                orientation: "H".into(),
                screen_width: 1920,
                screen_height: 1080,
                icons_span: 400,
                target_pos: 760,
                current_pos: 760,
                has_maximized: false,
                is_fullscreen: false,
            }],
            ..EngineTelemetry::default()
        };
        assert!(should_write_initial_telemetry(false, &populated));
        assert!(!should_write_initial_telemetry(true, &populated));
    }

    #[test]
    fn flush_telemetry_ipc_roundtrips() {
        let raw = serde_json::to_string(&IpcRequest::FlushTelemetry).unwrap();
        let parsed: IpcRequest = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed, IpcRequest::FlushTelemetry);
    }
}
