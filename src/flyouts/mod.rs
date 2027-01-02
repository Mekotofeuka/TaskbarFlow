pub mod brightness;
pub mod bt_battery;
pub mod clock;
pub mod context_menu;
pub mod displays;
pub mod jump_list;
pub mod language;
pub mod media;
pub mod mic;
pub mod mixer;
pub mod network;
pub mod previews;
pub mod search_index;
pub mod sleep_timer;
pub mod start_menu;
pub mod text_input;
pub mod tray_overflow;
pub mod volume;
pub mod wheel_volume;

use crate::config::Config;
use crate::engine::EngineCommand;
use crate::flyout_canvas::{FlyoutRenderer, WM_CMD_ICONS_READY};
use crate::liquid_glass::{self, FlyoutBackdropCache};
use crate::win32_api;
use crate::flyouts::displays::{DisplaysAction, DisplaysState};
use clock::{ClockAction, ClockState};
use context_menu::{ContextMenuAction, ContextMenuRow, ContextMenuState};
use language::LanguageState;
use mixer::{MixerAction, MixerState};
use network::{NetworkAction, NetworkState};
use previews::{PreviewClickResult, PreviewMenuAction, PreviewState};
use search_index::{SearchEntry, SearchFilter, SearchIndex, SearchSort};
use start_menu::{SEARCH_RESULTS_LIMIT, StartAction, StartMenuState};
use std::cell::UnsafeCell;
use std::ffi::c_void;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicIsize, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock};
use std::thread;
use std::time::{Duration, Instant};
use tray_overflow::{TrayOverflowAction, TrayOverflowState};
use volume::{VolumeAction, VolumeState};
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, LRESULT, POINT, RECT, WAIT_OBJECT_0, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, ClientToScreen, CreateBitmap, CreateDIBSection,
    DIB_RGB_COLORS, DeleteObject, GetDC, GetMonitorInfoW, HBITMAP, HGDIOBJ,
    MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint, ReleaseDC,
};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::Diagnostics::Debug::ReadProcessMemory;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{
    MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAllocEx, VirtualFreeEx,
};
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Threading::{
    AttachThreadInput, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateWaitableTimerExW,
    GetCurrentThread, GetCurrentThreadId, INFINITE, OpenProcess, PROCESS_VM_OPERATION,
    PROCESS_VM_READ, SetThreadPriority, SetWaitableTimer, THREAD_PRIORITY_TIME_CRITICAL,
};
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, RegisterHotKey,
    ReleaseCapture, SendInput, SetActiveWindow, SetCapture, SetFocus, TME_LEAVE, TRACKMOUSEEVENT,
    TrackMouseEvent, UnregisterHotKey, VIRTUAL_KEY, VK_BACK, VK_CONTROL, VK_DOWN, VK_ESCAPE,
    VK_LBUTTON, VK_LWIN, VK_MBUTTON, VK_MENU, VK_RBUTTON, VK_RETURN, VK_RWIN, VK_SHIFT, VK_UP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, ASFW_ANY, BringWindowToTop, CS_DBLCLKS, CallNextHookEx,
    CreateIconIndirect, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
    EVENT_OBJECT_SHOW, FindWindowExW, GetCursorPos, GetForegroundWindow, GetMessageW,
    GetShellWindow, GetWindowThreadProcessId, HCURSOR, HHOOK, HWND_TOPMOST, ICONINFO, IDC_ARROW,
    IDC_HAND, IDC_IBEAM, IsWindowVisible, KBDLLHOOKSTRUCT, KillTimer, LoadCursorW, MSG, MSLLHOOKSTRUCT,
    MsgWaitForMultipleObjects, PM_REMOVE, PeekMessageW, PostMessageW, PostQuitMessage, QS_ALLINPUT,
    RegisterClassW, SMTO_ABORTIFHUNG, SW_HIDE, SW_SHOW, SW_SHOWNOACTIVATE, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, SendMessageTimeoutW, SetCursor, SetForegroundWindow,
    SetTimer, SetWindowPos, SetWindowsHookExW, ShowWindow, ShowWindowAsync, TranslateMessage,
    UnhookWindowsHookEx, WH_KEYBOARD_LL, WH_MOUSE_LL, WINEVENT_OUTOFCONTEXT,
    WINEVENT_SKIPOWNPROCESS, WM_ACTIVATE, WM_APP, WM_CAPTURECHANGED, WM_CHAR, WM_HOTKEY,
    WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN,
    WM_MBUTTONUP, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_QUIT, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SETCURSOR,
    WM_SYSKEYDOWN, WM_SYSKEYUP, WM_TIMER, WM_XBUTTONDOWN, WNDCLASSW, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::PCWSTR;

const FLYOUT_CLASS: PCWSTR = windows::core::w!("TaskbarFlow_LiquidFlyout");
const PREVIEW_CLASS: PCWSTR = windows::core::w!("TaskbarFlow_LiquidPreview");
const SLEEP_BADGE_CLASS: PCWSTR = windows::core::w!("TaskbarFlow_SleepBadge");

const WM_CMD_OPEN: u32 = WM_APP + 50;
const WM_CMD_CLOSE: u32 = WM_APP + 51;
const WM_CMD_CONFIG: u32 = WM_APP + 52;
const WM_CMD_SHUTDOWN: u32 = WM_APP + 53;
const WM_CMD_HOVER_CHECK: u32 = WM_APP + 54;
const WM_CMD_REFRESH_RECTS: u32 = WM_APP + 55;
const WM_CMD_OPEN_PREVIEW: u32 = WM_APP + 56;
const WM_CMD_OPEN_START_AT_CURSOR: u32 = WM_APP + 58;
const WM_CMD_BACKDROP_READY: u32 = WM_APP + 59;
const WM_CMD_REINSTALL_HOOKS: u32 = WM_APP + 60;
const WM_CMD_TOGGLE_GROUP_PREVIEW: u32 = WM_APP + 61;
const WM_CMD_SEARCH_READY: u32 = WM_APP + 62;
const WM_CMD_OPEN_CONTEXT_MENU: u32 = WM_APP + 63;
const WM_CMD_CONTEXT_MENU_READY: u32 = WM_APP + 64;
const WM_CMD_TRAY_DRAG_DEMOTE: u32 = WM_APP + 65;
const WM_CMD_LIVE_TRAY_CLICK: u32 = WM_APP + 66;
const WM_CMD_MEDIA_READY: u32 = WM_APP + 67;
const WM_CMD_WHEEL_VOLUME: u32 = WM_APP + 68;
const WM_CMD_MIDDLE_MUTE_VOLUME: u32 = WM_APP + 69;
const WM_CMD_SHOW_VOL_OSD: u32 = WM_APP + 70;
const WM_CMD_DISPLAYS_READY: u32 = WM_APP + 71;
const WM_CMD_WHEEL_BRIGHTNESS: u32 = WM_APP + 72;
const WM_CMD_BATTERY_READY: u32 = WM_APP + 73;

const CTX_TAG_QUEUED: usize = 0;
const CTX_TAG_CLOCK: usize = 1;
const CTX_TAG_NETWORK: usize = 2;
const CTX_TAG_TRAY_ICON: usize = 3;
const CTX_TAG_TASKBAR_AUTO: usize = 4;
const CTX_TAG_VOLUME: usize = 5;
const CTX_TAG_LANGUAGE: usize = 6;
const CTX_TAG_OVERFLOW_BTN: usize = 7;

const TB_BUTTONCOUNT: u32 = 0x0418;
const TB_GETBUTTON: u32 = 0x0417;
const TB_GETITEMRECT: u32 = 0x041D;
const TB_GETBUTTONTEXTW: u32 = 0x044B;

const TIMER_LIVE_TICK: usize = 101;
const TIMER_HOVER_POLL: usize = 103;
const TIMER_HEARTBEAT: usize = 105;
const TIMER_CARET_BLINK: usize = 106;
const TIMER_MIC_TOAST: usize = 107;
const TIMER_VOL_OSD: usize = 108;

const ANIM_DURATION_SECS: f32 = 0.17;
const PREVIEW_ANIM_SECS: f32 = 0.14;
const LIVE_BG_INTERVAL: Duration = Duration::from_millis(50);
const WATCHDOG_TIMEOUT_MS: u64 = 3000;
const MAX_WATCHDOG_AUTO_RECOVERIES: u32 = 3;
const PREVIEW_LEAVE_DEBOUNCE: Duration = Duration::from_millis(160);
const PREVIEW_SWITCH_DEBOUNCE: Duration = Duration::from_millis(60);
const PREVIEW_SWITCH_SETTLE: Duration = Duration::from_millis(50);
const TRAY_TOOLTIP_DELAY: Duration = Duration::from_millis(350);
const PREVIEW_CLOSE_COOLDOWN: Duration = Duration::from_millis(240);
const TASKBAR_CLICK_PREVIEW_COOLDOWN_MS: u64 = 350;
const IDLE_TRIM_DELAY: Duration = Duration::from_secs(8);
const REMINDER_CHECK_INTERVAL: Duration = Duration::from_secs(15);
const LLKHF_INJECTED_MASK: u32 = 0x10;

// Lock-free bitmask for SharedFlyoutState::enabled_flags (read by WH_MOUSE_LL / WH_KEYBOARD_LL with 0 locks).
const FLAG_PAUSED: u32 = 1 << 0;
const FLAG_VOLUME: u32 = 1 << 1;
const FLAG_CLOCK: u32 = 1 << 2;
const FLAG_NETWORK: u32 = 1 << 3;
const FLAG_OVERFLOW: u32 = 1 << 4;
const FLAG_START: u32 = 1 << 5;
const FLAG_LANGUAGE: u32 = 1 << 6;
const FLAG_PREVIEWS: u32 = 1 << 7;
const FLAG_MIXER: u32 = 1 << 8;
const FLAG_WHEEL_VOL_ICON: u32 = 1 << 9;
const FLAG_WHEEL_TASKBAR_EMPTY: u32 = 1 << 10;
const FLAG_MID_MUTE_VOL: u32 = 1 << 11;
const FLAG_DISPLAYS: u32 = 1 << 12;

fn pack_enabled_flags(cfg: &Config) -> u32 {
    let mut f = 0u32;
    if cfg.paused { f |= FLAG_PAUSED; }
    if cfg.flyout_volume { f |= FLAG_VOLUME; }
    if cfg.flyout_mixer { f |= FLAG_MIXER; }
    if cfg.flyout_displays { f |= FLAG_DISPLAYS; }
    if cfg.flyout_clock { f |= FLAG_CLOCK; }
    if cfg.flyout_network { f |= FLAG_NETWORK; }
    if cfg.flyout_tray_overflow { f |= FLAG_OVERFLOW; }
    if cfg.flyout_start { f |= FLAG_START; }
    if cfg.flyout_language { f |= FLAG_LANGUAGE; }
    if cfg.flyout_previews { f |= FLAG_PREVIEWS; }
    match cfg.wheel_volume_mode.as_str() {
        "volume_icon" => f |= FLAG_WHEEL_VOL_ICON,
        "taskbar_empty" => f |= FLAG_WHEEL_VOL_ICON | FLAG_WHEEL_TASKBAR_EMPTY,
        _ => {}
    }
    if cfg.middle_click_mute_volume {
        f |= FLAG_MID_MUTE_VOL;
    }
    f
}

fn kind_flag(kind: FlyoutKind) -> u32 {
    match kind {
        FlyoutKind::Volume => FLAG_VOLUME,
        FlyoutKind::Mixer => FLAG_MIXER,
        FlyoutKind::Displays => FLAG_DISPLAYS,
        FlyoutKind::Clock => FLAG_CLOCK,
        FlyoutKind::Network => FLAG_NETWORK,
        FlyoutKind::TrayOverflow => FLAG_OVERFLOW,
        FlyoutKind::StartMenu => FLAG_START,
        FlyoutKind::Language => FLAG_LANGUAGE,
    }
}

const MAX_SLOT_RECTS: usize = 4;

#[derive(Clone, Copy)]
struct RectSlot {
    len: u8,
    items: [RECT; MAX_SLOT_RECTS],
}

impl Default for RectSlot {
    fn default() -> Self {
        Self {
            len: 0,
            items: [RECT::default(); MAX_SLOT_RECTS],
        }
    }
}

impl RectSlot {
    fn from_slice(src: &[RECT]) -> Self {
        let mut out = Self::default();
        let n = src.len().min(MAX_SLOT_RECTS);
        out.len = n as u8;
        out.items[..n].copy_from_slice(&src[..n]);
        out
    }

    fn contains(&self, pt: POINT) -> bool {
        let n = (self.len as usize).min(MAX_SLOT_RECTS);
        self.items[..n].iter().any(|&r| pt_in_rect(pt, r))
    }
}

const MAX_MULTI_BUTTON_RECTS: usize = 24;

#[derive(Clone, Copy)]
struct MultiButtonSlot {
    len: u8,
    items: [RECT; MAX_MULTI_BUTTON_RECTS],
}

impl Default for MultiButtonSlot {
    fn default() -> Self {
        Self {
            len: 0,
            items: [RECT::default(); MAX_MULTI_BUTTON_RECTS],
        }
    }
}

impl MultiButtonSlot {
    fn from_slice(src: &[RECT]) -> Self {
        let mut out = Self::default();
        let n = src.len().min(MAX_MULTI_BUTTON_RECTS);
        out.len = n as u8;
        out.items[..n].copy_from_slice(&src[..n]);
        out
    }

    fn contains(&self, pt: POINT) -> bool {
        let n = (self.len as usize).min(MAX_MULTI_BUTTON_RECTS);
        self.items[..n].iter().any(|&r| pt_in_rect(pt, r))
    }
}

const MAX_EMPTY_RECTS: usize = 8;

#[derive(Clone, Copy)]
struct EmptyStripSlot {
    len: u8,
    items: [RECT; MAX_EMPTY_RECTS],
}

impl Default for EmptyStripSlot {
    fn default() -> Self {
        Self {
            len: 0,
            items: [RECT::default(); MAX_EMPTY_RECTS],
        }
    }
}

impl EmptyStripSlot {
    fn from_slice(src: &[RECT]) -> Self {
        let mut out = Self::default();
        let n = src.len().min(MAX_EMPTY_RECTS);
        out.len = n as u8;
        out.items[..n].copy_from_slice(&src[..n]);
        out
    }

    fn contains(&self, pt: POINT) -> bool {
        let n = (self.len as usize).min(MAX_EMPTY_RECTS);
        self.items[..n].iter().any(|&r| pt_in_rect(pt, r))
    }
}

#[derive(Clone, Copy, Default)]
struct HookRectSnapshot {
    start: RectSlot,
    clock: RectSlot,
    chevron: RectSlot,
    volume: RectSlot,
    mirror_volume: RectSlot,
    displays_icon: RectSlot,
    mirror_displays_icon: RectSlot,
    network: RectSlot,
    language: RectSlot,
    notify: RectSlot,
    mirror: RectSlot,
    taskbar: RectSlot,
    empty_taskbar: EmptyStripSlot,
    multi_buttons: MultiButtonSlot,
}

impl HookRectSnapshot {
    fn from_cached(
        c: &CachedHitRects,
        multi_rects: &[RECT],
        mirror_rects: &[RECT],
        mirror_volume_rects: &[RECT],
        displays_icon_rects: &[RECT],
        mirror_displays_icon_rects: &[RECT],
        empty_taskbar_rects: &[RECT],
    ) -> Self {
        Self {
            start: RectSlot::from_slice(&c.start_rects),
            clock: RectSlot::from_slice(&c.clock_rects),
            chevron: RectSlot::from_slice(&c.chevron_rects),
            volume: RectSlot::from_slice(&c.volume_rects),
            mirror_volume: RectSlot::from_slice(mirror_volume_rects),
            displays_icon: RectSlot::from_slice(displays_icon_rects),
            mirror_displays_icon: RectSlot::from_slice(mirror_displays_icon_rects),
            network: RectSlot::from_slice(&c.network_rects),
            language: RectSlot::from_slice(&c.language_rects),
            notify: RectSlot::from_slice(&c.notify_rects),
            mirror: RectSlot::from_slice(mirror_rects),
            taskbar: RectSlot::from_slice(&c.taskbar_rects),
            empty_taskbar: EmptyStripSlot::from_slice(empty_taskbar_rects),
            multi_buttons: MultiButtonSlot::from_slice(multi_rects),
        }
    }

    fn hit_flyout(&self, pt: POINT) -> Option<FlyoutKind> {
        if self.start.contains(pt) {
            Some(FlyoutKind::StartMenu)
        } else if self.clock.contains(pt) {
            Some(FlyoutKind::Clock)
        } else if self.chevron.contains(pt) {
            Some(FlyoutKind::TrayOverflow)
        } else if self.volume.contains(pt) {
            Some(FlyoutKind::Volume)
        } else if self.network.contains(pt) {
            Some(FlyoutKind::Network)
        } else if self.language.contains(pt) {
            Some(FlyoutKind::Language)
        } else {
            None
        }
    }
}

/// Wait-free seqlock for `WH_MOUSE_LL` hit-test rectangles (<50ns read, zero mutex/RwLock contention).
struct HookRectsSeqLock {
    seq: AtomicU64,
    data: UnsafeCell<HookRectSnapshot>,
}

// SAFETY: Single writer (`run_rects_sync_thread`) synchronizes with readers via Acquire/Release `seq` fence.
unsafe impl Sync for HookRectsSeqLock {}

impl HookRectsSeqLock {
    fn new() -> Self {
        Self {
            seq: AtomicU64::new(0),
            data: UnsafeCell::new(HookRectSnapshot::default()),
        }
    }

    fn store(&self, snap: HookRectSnapshot) {
        let s = self.seq.load(Ordering::Relaxed);
        self.seq.store(s.wrapping_add(1), Ordering::Release);
        std::sync::atomic::fence(Ordering::Release);
        unsafe {
            *self.data.get() = snap;
        }
        std::sync::atomic::fence(Ordering::Release);
        self.seq.store(s.wrapping_add(2), Ordering::Release);
    }

    fn try_read(&self) -> Option<HookRectSnapshot> {
        for _ in 0..2 {
            let s1 = self.seq.load(Ordering::Acquire);
            if (s1 & 1) != 0 {
                continue;
            }
            let snap = unsafe { std::ptr::read_volatile(self.data.get()) };
            std::sync::atomic::fence(Ordering::Acquire);
            let s2 = self.seq.load(Ordering::Acquire);
            if s1 == s2 {
                return Some(snap);
            }
        }
        None
    }
}

static MONO_ORIGIN: OnceLock<Instant> = OnceLock::new();

fn mono_ms() -> u64 {
    let origin = MONO_ORIGIN.get_or_init(Instant::now);
    origin.elapsed().as_millis() as u64
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
pub enum FlyoutKind {
    Volume = 1,
    Clock = 2,
    Network = 3,
    TrayOverflow = 4,
    StartMenu = 5,
    Language = 6,
    Mixer = 7,
    Displays = 8,
}

impl FlyoutKind {
    fn from_usize(v: usize) -> Option<Self> {
        match v {
            1 => Some(Self::Volume),
            2 => Some(Self::Clock),
            3 => Some(Self::Network),
            4 => Some(Self::TrayOverflow),
            5 => Some(Self::StartMenu),
            6 => Some(Self::Language),
            7 => Some(Self::Mixer),
            8 => Some(Self::Displays),
            _ => None,
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "volume" | "audio" => Some(Self::Volume),
            "mixer" | "volume_mixer" | "app_mixer" => Some(Self::Mixer),
            "displays" | "display" | "brightness" | "screen" | "screens" => Some(Self::Displays),
            "clock" | "calendar" => Some(Self::Clock),
            "network" | "net" => Some(Self::Network),
            "tray_overflow" | "overflow" | "chevron" => Some(Self::TrayOverflow),
            "start" | "start_menu" => Some(Self::StartMenu),
            "language" | "lang" | "keyboard" | "input" => Some(Self::Language),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Default)]
struct CachedHitRects {
    start_rects: Vec<RECT>,
    clock_rects: Vec<RECT>,
    chevron_rects: Vec<RECT>,
    volume_rects: Vec<RECT>,
    network_rects: Vec<RECT>,
    language_rects: Vec<RECT>,
    notify_rects: Vec<RECT>,
    tasklist_rects: Vec<RECT>,
    taskbar_rects: Vec<RECT>,
    taskbar_buttons: Vec<win32_api::TaskbarButtonInfo>,
}

const SLOT_FLYOUT: usize = 0;
const SLOT_PREVIEW: usize = 1;

struct BackdropRequest {
    generation: u64,
    rect: RECT,
    exclude_hwnd: isize,
    cfg: Config,
    radius: i32,
    force: bool,
}

struct BackdropResult {
    generation: u64,
    rect: RECT,
    cfg_sig: u64,
    bg_buf: Vec<u8>,
    luma: f32,
}

#[derive(Default)]
struct BackdropWorker {
    pending: Mutex<[Option<BackdropRequest>; 2]>,
    ready: Mutex<[Option<BackdropResult>; 2]>,
    recycle: Mutex<[Vec<u8>; 2]>,
    trim_requested: AtomicBool,
    cv: Condvar,
    ready_cv: Condvar,
}

impl BackdropWorker {
    fn submit(&self, slot: usize, req: BackdropRequest) {
        if let Ok(mut guard) = self.pending.lock() {
            guard[slot] = Some(req);
            self.cv.notify_one();
        }
    }

    fn take_ready(&self, slot: usize) -> Option<BackdropResult> {
        self.ready.lock().ok().and_then(|mut g| g[slot].take())
    }

    /// Waits briefly for a matching backdrop generation before frame 0 so compact flyouts
    /// appear with real Liquid Glass immediately (zero dark->light swap mid-animation).
    fn take_ready_wait(&self, slot: usize, generation: u64, timeout: Duration) -> Option<BackdropResult> {
        let deadline = Instant::now() + timeout;
        let Ok(mut g) = self.ready.lock() else {
            return None;
        };
        loop {
            if g[slot].as_ref().is_some_and(|r| r.generation == generation) {
                return g[slot].take();
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return None;
            }
            let Ok((next, res)) = self.ready_cv.wait_timeout(g, rem) else {
                return None;
            };
            g = next;
            if res.timed_out() {
                if g[slot].as_ref().is_some_and(|r| r.generation == generation) {
                    return g[slot].take();
                }
                return None;
            }
        }
    }

    fn return_buffer(&self, slot: usize, buf: Vec<u8>) {
        if buf.capacity() > 0
            && let Ok(mut g) = self.recycle.lock()
        {
            g[slot] = buf;
        }
    }

    fn request_trim(&self) {
        if let Ok(mut g) = self.recycle.lock() {
            g[0] = Vec::new();
            g[1] = Vec::new();
        }
        if let Ok(mut g) = self.ready.lock() {
            g[0] = None;
            g[1] = None;
        }
        self.trim_requested.store(true, Ordering::Release);
        if let Ok(_g) = self.pending.lock() {
            self.cv.notify_one();
        }
    }
}

struct SearchRequest {
    generation: u64,
    query: String,
    filter: SearchFilter,
    sort: SearchSort,
    drive_filter: Option<char>,
    limit: usize,
}

struct SearchResultPayload {
    generation: u64,
    results: Vec<SearchEntry>,
    indexed_count: usize,
}

#[derive(Default)]
struct SearchWorker {
    pending: Mutex<Option<SearchRequest>>,
    ready: Mutex<Option<SearchResultPayload>>,
    cv: Condvar,
}

impl SearchWorker {
    fn submit(&self, req: SearchRequest) {
        if let Ok(mut g) = self.pending.lock() {
            *g = Some(req);
            self.cv.notify_one();
        }
    }

    fn take_ready(&self) -> Option<SearchResultPayload> {
        self.ready.lock().ok().and_then(|mut g| g.take())
    }
}

#[derive(Debug, Clone)]
enum ContextMenuRequest {
    EmptyTaskbar { sx: i32, sy: i32 },
    AppButton { label: String, sx: i32, sy: i32 },
    Network { sx: i32, sy: i32 },
    Volume { sx: i32, sy: i32 },
    Displays { sx: i32, sy: i32 },
    Language { sx: i32, sy: i32 },
    Clock { sx: i32, sy: i32 },
    TrayIcon { src_x: i32, src_y: i32, sx: i32, sy: i32 },
    OverflowIcon {
        title: String,
        owner_hwnd: isize,
        uid: u32,
        callback_msg: u32,
        version: u32,
        exe_path: String,
        sx: i32,
        sy: i32,
    },
    HiddenWindow {
        hwnd: isize,
        title: String,
        total_hidden: usize,
        sx: i32,
        sy: i32,
    },
}

struct ReadyJumpListMenu {
    generation: u64,
    sx: i32,
    sy: i32,
    jl: jump_list::AppJumpList,
    running_hwnds: Vec<isize>,
}

struct SharedFlyoutState {
    cfg: RwLock<Config>,
    rects: RwLock<CachedHitRects>,
    hook_rects: HookRectsSeqLock,
    enabled_flags: AtomicU32,
    flyout_hwnd: AtomicIsize,
    preview_hwnd: AtomicIsize,
    flyout_visible: AtomicBool,
    preview_visible: AtomicBool,
    preview_menu_open: AtomicBool,
    flyout_captured: AtomicBool,
    // Lock-free atomic geometry so WH_MOUSE_LL NEVER blocks on a mutex/RwLock.
    active_l: AtomicI32,
    active_t: AtomicI32,
    active_r: AtomicI32,
    active_b: AtomicI32,
    preview_l: AtomicI32,
    preview_t: AtomicI32,
    preview_r: AtomicI32,
    preview_b: AtomicI32,
    anchor_x: AtomicI32,
    anchor_y: AtomicI32,
    ctx_x: AtomicI32,
    ctx_y: AtomicI32,
    tray_demote_x: AtomicI32,
    tray_demote_y: AtomicI32,
    context_menu_gen: AtomicU64,
    hook_thread_id: AtomicU32,
    explorer_pid: AtomicU32,
    ui_heartbeat_ms: AtomicU64,
    last_taskbar_click_ms: AtomicU64,
    watchdog_armed: AtomicBool,
    manual_emergency_stop: AtomicBool,
    shutdown_requested: AtomicBool,
    session_locked: AtomicBool,
    hover_poll_active: AtomicBool,
    rects_dirty: AtomicBool,
    buttons_gen: AtomicU64,
    rects_event: Option<win32_api::WakeEvent>,
    rects_sync_lock: Mutex<()>,
    rects_sync_cv: Condvar,
    backdrop: BackdropWorker,
    pending_context_menu: Mutex<Option<ContextMenuRequest>>,
    ready_jump_list: Mutex<Option<ReadyJumpListMenu>>,
    engine_tx: Mutex<Option<crate::engine::EngineSender>>,
}

impl SharedFlyoutState {
    fn request_rects_refresh(&self) {
        self.rects_dirty.store(true, Ordering::Release);
        if let Some(ev) = &self.rects_event {
            ev.signal();
        }
        if let Ok(_g) = self.rects_sync_lock.lock() {
            self.rects_sync_cv.notify_one();
        }
    }

    fn notify_engine_recalc(&self) {
        if let Ok(g) = self.engine_tx.lock()
            && let Some(tx) = g.as_ref()
        {
            let _ = tx.send(EngineCommand::TriggerRecalc);
        }
    }
}

static SHARED: OnceLock<Arc<SharedFlyoutState>> = OnceLock::new();
static MOUSE_HOOK_RAW: AtomicIsize = AtomicIsize::new(0);
static KBD_HOOK_RAW: AtomicIsize = AtomicIsize::new(0);

// Hook-thread-local state (accessed ONLY on the single LL-hook thread).
static WIN_KEY_DOWN: AtomicBool = AtomicBool::new(false);
static WIN_COMBO_USED: AtomicBool = AtomicBool::new(false);
static SUPPRESS_NEXT_LBUTTONUP: AtomicBool = AtomicBool::new(false);
static SUPPRESS_NEXT_RBUTTONUP: AtomicBool = AtomicBool::new(false);
static SUPPRESS_NEXT_MBUTTONUP: AtomicBool = AtomicBool::new(false);
static TRAY_DRAG_ACTIVE: AtomicBool = AtomicBool::new(false);
static TRAY_DRAG_START_X: AtomicI32 = AtomicI32::new(0);
static TRAY_DRAG_START_Y: AtomicI32 = AtomicI32::new(0);

/// Immediately unhooks both global LL input hooks (safe to call from panic hook, watchdog, or hotkey).
pub fn emergency_unhook_all() {
    let mh = MOUSE_HOOK_RAW.swap(0, Ordering::AcqRel);
    if mh != 0 {
        unsafe {
            let _ = UnhookWindowsHookEx(HHOOK(mh as *mut c_void));
        }
    }
    let kh = KBD_HOOK_RAW.swap(0, Ordering::AcqRel);
    if kh != 0 {
        unsafe {
            let _ = UnhookWindowsHookEx(HHOOK(kh as *mut c_void));
        }
    }
}

fn log_watchdog_event(reason: &str) {
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        let log_dir = PathBuf::from(local).join("TaskbarFlow").join("logs");
        let _ = std::fs::create_dir_all(&log_dir);
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_dir.join("watchdog.log"))
        {
            let _ = writeln!(f, "[pid={} +{}ms] emergency recovery: {reason}", std::process::id(), mono_ms());
        }
    }
}

/// Immediately restores user control: unhooks LL hooks, uncloaks native thumbnails, restores taskbars, hides overlays.
fn emergency_recovery_now(shared: &SharedFlyoutState, reason: &str) {
    shared.watchdog_armed.store(false, Ordering::Release);
    shared.flyout_visible.store(false, Ordering::Release);
    shared.preview_visible.store(false, Ordering::Release);
    shared.flyout_captured.store(false, Ordering::Release);
    emergency_unhook_all();
    previews::deactivate_live_preview();
    previews::set_native_thumbnail_cloaked(false);
    tray_overflow::set_native_overflow_cloaked(false);
    win32_api::emergency_restore_taskbars();
    let fhwnd = HWND(shared.flyout_hwnd.load(Ordering::Acquire) as *mut c_void);
    if !fhwnd.is_invalid() {
        unsafe {
            let _ = ShowWindowAsync(fhwnd, SW_HIDE);
            let _ = PostMessageW(Some(fhwnd), WM_CMD_CLOSE, WPARAM(0), LPARAM(0));
        }
    }
    let phwnd = HWND(shared.preview_hwnd.load(Ordering::Acquire) as *mut c_void);
    if !phwnd.is_invalid() {
        unsafe {
            let _ = ShowWindowAsync(phwnd, SW_HIDE);
        }
    }
    log_watchdog_event(reason);
}

/// Hides native Windows `tooltips_class32` popups owned by Explorer (or near the taskbar/cursor
/// from shell helpers like `ctfmon.exe`/`ShellExperienceHost.exe`) so they never clash with Liquid Glass.
fn hide_explorer_tooltips(explorer_pid: u32) {
    const TTM_POP: u32 = 0x041C;
    let mut pt = POINT::default();
    let have_pt = unsafe { GetCursorPos(&mut pt) }.is_ok();
    let near_bar = have_pt
        && SHARED
            .get()
            .and_then(|s| s.hook_rects.try_read())
            .is_some_and(|snap| snap.taskbar.contains(pt) || snap.mirror.contains(pt));
    unsafe {
        let cls = windows::core::w!("tooltips_class32");
        let mut prev = HWND::default();
        for _ in 0..32 {
            let next = FindWindowExW(
                None,
                if prev.is_invalid() { None } else { Some(prev) },
                cls,
                PCWSTR::null(),
            )
            .unwrap_or_default();
            if next.is_invalid() || next == prev {
                break;
            }
            if IsWindowVisible(next).as_bool() {
                let mut pid = 0u32;
                GetWindowThreadProcessId(next, Some(&mut pid));
                let is_explorer = explorer_pid != 0 && pid == explorer_pid;
                let is_shell_near_bar = !is_explorer
                    && near_bar
                    && win32_api::get_window_rect(next).is_some_and(|r| {
                        pt.x >= r.left - 160
                            && pt.x <= r.right + 160
                            && pt.y >= r.top - 160
                            && pt.y <= r.bottom + 160
                    });
                if is_explorer || is_shell_near_bar {
                    let _ = PostMessageW(Some(next), TTM_POP, WPARAM(0), LPARAM(0));
                    let _ = ShowWindowAsync(next, SW_HIDE);
                }
            }
            prev = next;
        }
    }
}

pub struct FlyoutHandle {
    shared: Arc<SharedFlyoutState>,
    joins: Mutex<Vec<thread::JoinHandle<()>>>,
}

impl FlyoutHandle {
    pub fn spawn(initial_cfg: Config, engine_tx: crate::engine::EngineSender) -> Self {
        let initial_flags = pack_enabled_flags(&initial_cfg);
        let shared = SHARED
            .get_or_init(|| {
                Arc::new(SharedFlyoutState {
                    cfg: RwLock::new(initial_cfg.clone()),
                    rects: RwLock::new(CachedHitRects::default()),
                    hook_rects: HookRectsSeqLock::new(),
                    enabled_flags: AtomicU32::new(initial_flags),
                    flyout_hwnd: AtomicIsize::new(0),
                    preview_hwnd: AtomicIsize::new(0),
                    flyout_visible: AtomicBool::new(false),
                    preview_visible: AtomicBool::new(false),
                    preview_menu_open: AtomicBool::new(false),
                    flyout_captured: AtomicBool::new(false),
                    active_l: AtomicI32::new(0),
                    active_t: AtomicI32::new(0),
                    active_r: AtomicI32::new(0),
                    active_b: AtomicI32::new(0),
                    preview_l: AtomicI32::new(0),
                    preview_t: AtomicI32::new(0),
                    preview_r: AtomicI32::new(0),
                    preview_b: AtomicI32::new(0),
                    anchor_x: AtomicI32::new(0),
                    anchor_y: AtomicI32::new(0),
                    ctx_x: AtomicI32::new(0),
                    ctx_y: AtomicI32::new(0),
                    tray_demote_x: AtomicI32::new(0),
                    tray_demote_y: AtomicI32::new(0),
                    context_menu_gen: AtomicU64::new(0),
                    hook_thread_id: AtomicU32::new(0),
                    explorer_pid: AtomicU32::new(win32_api::find_explorer_pid().unwrap_or(0)),
                    ui_heartbeat_ms: AtomicU64::new(mono_ms()),
                    last_taskbar_click_ms: AtomicU64::new(0),
                    watchdog_armed: AtomicBool::new(false),
                    manual_emergency_stop: AtomicBool::new(false),
                    shutdown_requested: AtomicBool::new(false),
                    session_locked: AtomicBool::new(false),
                    hover_poll_active: AtomicBool::new(false),
                    rects_dirty: AtomicBool::new(true),
                    buttons_gen: AtomicU64::new(0),
                    rects_event: win32_api::WakeEvent::new(),
                    rects_sync_lock: Mutex::new(()),
                    rects_sync_cv: Condvar::new(),
                    backdrop: BackdropWorker::default(),
                    pending_context_menu: Mutex::new(None),
                    ready_jump_list: Mutex::new(None),
                    engine_tx: Mutex::new(None),
                })
            })
            .clone();

        shared.shutdown_requested.store(false, Ordering::Release);
        shared.manual_emergency_stop.store(false, Ordering::Release);
        shared.hover_poll_active.store(false, Ordering::Release);
        shared.rects_dirty.store(true, Ordering::Release);
        shared.ui_heartbeat_ms.store(mono_ms(), Ordering::Release);
        shared.enabled_flags.store(initial_flags, Ordering::Release);
        if let Ok(mut g) = shared.engine_tx.lock() {
            *g = Some(engine_tx);
        }
        if let Ok(mut g) = shared.cfg.write() {
            *g = initial_cfg;
        }

        let mut joins = Vec::with_capacity(5);

        let ui_shared = Arc::clone(&shared);
        joins.push(thread::spawn(move || run_flyout_ui_thread(ui_shared)));

        let hook_shared = Arc::clone(&shared);
        joins.push(thread::spawn(move || run_input_hook_thread(hook_shared)));

        let sync_shared = Arc::clone(&shared);
        joins.push(thread::spawn(move || run_rects_sync_thread(sync_shared)));

        let bg_shared = Arc::clone(&shared);
        joins.push(thread::spawn(move || run_backdrop_worker(bg_shared)));

        let wd_shared = Arc::clone(&shared);
        joins.push(thread::spawn(move || run_watchdog_thread(wd_shared)));

        Self {
            shared,
            joins: Mutex::new(joins),
        }
    }

    pub fn update_config(&self, mut cfg: Config) {
        self.shared
            .enabled_flags
            .store(pack_enabled_flags(&cfg), Ordering::Release);
        if let Ok(mut g) = self.shared.cfg.write() {
            // Preserve live Start Menu column prefs managed directly by the flyout UI.
            cfg.start_apps_view = g.start_apps_view.clone();
            cfg.start_apps_sort = g.start_apps_sort.clone();
            *g = cfg;
        }
        let hwnd = HWND(self.shared.flyout_hwnd.load(Ordering::Acquire) as *mut c_void);
        if !hwnd.is_invalid() {
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_CMD_CONFIG, WPARAM(0), LPARAM(0));
            }
        }
    }

    /// Triggers a Liquid Flyout anchored at `(anchor_x, anchor_y)` (used by secondary tray mirror & hooks).
    pub fn open_at(&self, kind: FlyoutKind, anchor_x: i32, anchor_y: i32) -> bool {
        if !is_kind_enabled(&self.shared, kind) {
            return false;
        }
        self.shared.anchor_x.store(anchor_x, Ordering::Release);
        self.shared.anchor_y.store(anchor_y, Ordering::Release);
        let hwnd = HWND(self.shared.flyout_hwnd.load(Ordering::Acquire) as *mut c_void);
        if hwnd.is_invalid() {
            return false;
        }
        unsafe {
            let _ = PostMessageW(Some(hwnd), WM_CMD_OPEN, WPARAM(kind as usize), LPARAM(0));
        }
        true
    }

    pub fn open_by_name(&self, name: &str) -> bool {
        let hwnd = HWND(self.shared.flyout_hwnd.load(Ordering::Acquire) as *mut c_void);
        if hwnd.is_invalid() {
            return false;
        }
        let lower = name.trim().to_ascii_lowercase();
        if lower == "close" || lower == "none" {
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_CMD_CLOSE, WPARAM(0), LPARAM(0));
            }
            return true;
        }
        if lower == "preview" || lower == "previews" {
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_CMD_OPEN_PREVIEW, WPARAM(0), LPARAM(0));
            }
            return true;
        }
        if lower == "vol_osd" || lower == "volume_osd" {
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_CMD_SHOW_VOL_OSD, WPARAM(0), LPARAM(0));
            }
            return true;
        }
        if matches!(
            lower.as_str(),
            "ctx_taskbar" | "ctx_clock" | "ctx_network" | "ctx_explorer" | "ctx_displays" | "displays_menu"
        ) {
            let work = monitor_work_area(960, 540);
            let req = match lower.as_str() {
                "ctx_taskbar" => ContextMenuRequest::EmptyTaskbar {
                    sx: work.left + 480,
                    sy: work.bottom,
                },
                "ctx_clock" => ContextMenuRequest::Clock {
                    sx: work.right - 90,
                    sy: work.bottom,
                },
                "ctx_network" => ContextMenuRequest::Network {
                    sx: work.right - 160,
                    sy: work.bottom,
                },
                "ctx_displays" | "displays_menu" => {
                    let mut pt = POINT::default();
                    let (sx, sy) = if lower == "displays_menu"
                        && unsafe { GetCursorPos(&mut pt) }.is_ok()
                    {
                        (pt.x, pt.y)
                    } else if let Some(rc) = crate::ipc_tray::displays_tray_icon_rect() {
                        ((rc.left + rc.right) / 2, rc.top)
                    } else {
                        (work.right - 130, work.bottom)
                    };
                    ContextMenuRequest::Displays { sx, sy }
                }
                _ => ContextMenuRequest::AppButton {
                    label: "Проводник".to_string(),
                    sx: work.left + 260,
                    sy: work.bottom,
                },
            };
            return enqueue_context_menu_request(&self.shared, req);
        }
        let Some(kind) = FlyoutKind::from_name(&lower) else {
            return false;
        };
        let (ax, ay) = self.default_anchor_for(kind);
        self.open_at(kind, ax, ay)
    }

    pub fn notify_rects_dirty(&self) {
        self.shared.request_rects_refresh();
    }

    pub fn set_session_locked(&self, locked: bool) {
        self.shared.session_locked.store(locked, Ordering::Release);
        if !locked {
            self.shared.request_rects_refresh();
        }
    }

    fn default_anchor_for(&self, kind: FlyoutKind) -> (i32, i32) {
        let work = monitor_work_area(960, 540);
        if let Ok(r) = self.shared.rects.read() {
            let first = match kind {
                FlyoutKind::StartMenu => r.start_rects.first(),
                FlyoutKind::Clock => r.clock_rects.first(),
                FlyoutKind::TrayOverflow => r.chevron_rects.first(),
                FlyoutKind::Volume | FlyoutKind::Mixer => r.volume_rects.first(),
                FlyoutKind::Displays => {
                    if let Some(rc) = crate::ipc_tray::displays_tray_icon_rect() {
                        return ((rc.left + rc.right) / 2, rc.top);
                    }
                    r.volume_rects.first().or_else(|| r.notify_rects.first())
                }
                FlyoutKind::Network => r.network_rects.first(),
                FlyoutKind::Language => r.language_rects.first(),
            };
            if let Some(rc) = first {
                return ((rc.left + rc.right) / 2, rc.top);
            }
        }
        match kind {
            FlyoutKind::StartMenu => (work.left + 32, work.bottom),
            _ => (work.right - 120, work.bottom),
        }
    }

    pub fn shutdown(&self) {
        self.shared.shutdown_requested.store(true, Ordering::Release);
        self.shared.watchdog_armed.store(false, Ordering::Release);
        self.shared.backdrop.cv.notify_all();
        if let Some(ev) = &self.shared.rects_event {
            ev.signal();
        }
        if let Ok(_g) = self.shared.rects_sync_lock.lock() {
            self.shared.rects_sync_cv.notify_all();
        }
        emergency_unhook_all();
        previews::set_native_thumbnail_cloaked(false);
        tray_overflow::set_native_overflow_cloaked(false);
        let hwnd = HWND(self.shared.flyout_hwnd.load(Ordering::Acquire) as *mut c_void);
        if !hwnd.is_invalid() {
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_CMD_SHUTDOWN, WPARAM(0), LPARAM(0));
            }
        }
        let hook_tid = self.shared.hook_thread_id.load(Ordering::Acquire);
        if hook_tid != 0 {
            unsafe {
                let _ = windows::Win32::UI::WindowsAndMessaging::PostThreadMessageW(
                    hook_tid,
                    windows::Win32::UI::WindowsAndMessaging::WM_QUIT,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
        if let Ok(mut guard) = self.joins.lock() {
            for j in guard.drain(..) {
                let _ = j.join();
            }
        }
    }
}

/// Convenience helper for `tray_mirror.rs` to route secondary-monitor clicks into our Liquid Flyouts.
pub fn try_open_from_mirror(kind: FlyoutKind, anchor_x: i32, anchor_y: i32) -> bool {
    let Some(shared) = SHARED.get() else {
        return false;
    };
    if !is_kind_enabled(shared, kind) {
        return false;
    }
    shared.anchor_x.store(anchor_x, Ordering::Release);
    shared.anchor_y.store(anchor_y, Ordering::Release);
    let hwnd = HWND(shared.flyout_hwnd.load(Ordering::Acquire) as *mut c_void);
    if hwnd.is_invalid() {
        return false;
    }
    unsafe {
        let _ = PostMessageW(Some(hwnd), WM_CMD_OPEN, WPARAM(kind as usize), LPARAM(0));
    }
    true
}

/// Returns true while any Liquid Flyout, thumbnail preview, or preview context menu is open.
pub fn is_any_flyout_open() -> bool {
    SHARED.get().is_some_and(|s| {
        s.flyout_visible.load(Ordering::Acquire)
            || s.preview_visible.load(Ordering::Acquire)
            || s.preview_menu_open.load(Ordering::Acquire)
    })
}

/// Immediately closes any open Liquid Flyout (used by `tray_mirror.rs` on non-flyout clicks).
pub fn close_active_flyout() {
    let Some(shared) = SHARED.get() else {
        return;
    };
    if !shared.flyout_visible.load(Ordering::Acquire) {
        return;
    }
    let hwnd = HWND(shared.flyout_hwnd.load(Ordering::Acquire) as *mut c_void);
    if !hwnd.is_invalid() {
        unsafe {
            let _ = PostMessageW(Some(hwnd), WM_CMD_CLOSE, WPARAM(0), LPARAM(0));
        }
    }
}

fn enqueue_context_menu_request(shared: &SharedFlyoutState, req: ContextMenuRequest) -> bool {
    let hwnd = HWND(shared.flyout_hwnd.load(Ordering::Acquire) as *mut c_void);
    if hwnd.is_invalid() {
        return false;
    }
    if let Ok(mut g) = shared.pending_context_menu.lock() {
        *g = Some(req);
    } else {
        return false;
    }
    unsafe {
        let _ = PostMessageW(
            Some(hwnd),
            WM_CMD_OPEN_CONTEXT_MENU,
            WPARAM(CTX_TAG_QUEUED),
            LPARAM(0),
        );
    }
    true
}

/// Routes a right-click on the secondary monitor tray mirror into our Liquid Glass context menu.
pub fn try_open_context_menu_from_mirror(
    kind: &str,
    src_x: i32,
    src_y: i32,
    sx: i32,
    sy: i32,
) -> bool {
    let Some(shared) = SHARED.get() else {
        return false;
    };
    if (shared.enabled_flags.load(Ordering::Acquire) & FLAG_PAUSED) != 0 {
        return false;
    }
    let req = match kind {
        "clock" => ContextMenuRequest::Clock { sx, sy },
        "network" => ContextMenuRequest::Network { sx, sy },
        "volume" => ContextMenuRequest::Volume { sx, sy },
        "language" => ContextMenuRequest::Language { sx, sy },
        "overflow_btn" => ContextMenuRequest::EmptyTaskbar { sx, sy },
        "tray_icon" => {
            if let Some(info) = tray_overflow::read_visible_tray_icon_at(src_x, src_y) {
                match classify_tray_tooltip(&info.tooltip) {
                    Some(FlyoutKind::Volume) => ContextMenuRequest::Volume { sx, sy },
                    Some(FlyoutKind::Network) => ContextMenuRequest::Network { sx, sy },
                    _ => ContextMenuRequest::TrayIcon {
                        src_x,
                        src_y,
                        sx,
                        sy,
                    },
                }
            } else {
                return false;
            }
        }
        _ => return false,
    };
    enqueue_context_menu_request(shared, req)
}

/// Checks whether a mirrored primary-tray click at `(src_x, src_y)` hits the LIVE Volume or Network icon,
/// and if enabled opens our Liquid Flyout anchored at `(anchor_x, anchor_y)` on the secondary monitor.
pub fn try_open_tray_icon_from_mirror(
    src_x: i32,
    src_y: i32,
    anchor_x: i32,
    anchor_y: i32,
) -> bool {
    let Some(shared) = SHARED.get() else {
        return false;
    };
    // Live-verify the actual ToolbarWindow32 icon at (src_x, src_y) (<0.2ms) so dynamic tray icons
    // (e.g. Task Manager shifting into Network's old slot) are never misrouted into Volume/Network.
    if let Some(info) = tray_overflow::read_visible_tray_icon_at(src_x, src_y) {
        let live_kind = classify_tray_tooltip(&info.tooltip);
        if let Some(k @ (FlyoutKind::Volume | FlyoutKind::Network)) = live_kind {
            return try_open_from_mirror(k, anchor_x, anchor_y);
        }
        if !info.tooltip.is_empty() || info.callback_msg != 0 {
            shared.request_rects_refresh();
            return false;
        }
    }
    let pt = POINT { x: src_x, y: src_y };
    let kind = shared.rects.read().ok().and_then(|r| {
        if r.volume_rects.iter().any(|&rc| pt_in_rect(pt, rc)) {
            Some(FlyoutKind::Volume)
        } else if r.network_rects.iter().any(|&rc| pt_in_rect(pt, rc)) {
            Some(FlyoutKind::Network)
        } else {
            None
        }
    });
    kind.is_some_and(|k| try_open_from_mirror(k, anchor_x, anchor_y))
}

fn is_kind_enabled(shared: &SharedFlyoutState, kind: FlyoutKind) -> bool {
    let flags = shared.enabled_flags.load(Ordering::Acquire);
    (flags & FLAG_PAUSED) == 0 && (flags & kind_flag(kind)) != 0
}

fn are_previews_enabled(shared: &SharedFlyoutState) -> bool {
    let flags = shared.enabled_flags.load(Ordering::Acquire);
    (flags & FLAG_PAUSED) == 0 && (flags & FLAG_PREVIEWS) != 0
}

fn are_overflow_enabled(shared: &SharedFlyoutState) -> bool {
    let flags = shared.enabled_flags.load(Ordering::Acquire);
    (flags & FLAG_PAUSED) == 0 && (flags & FLAG_OVERFLOW) != 0
}

/// Dedicated STA background thread for taskbar hit-rect & MSAA button scanning so Explorer IPC never stalls UI or hooks.
fn run_rects_sync_thread(shared: Arc<SharedFlyoutState>) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }
    let mut last_full: Option<Instant> = None;
    while !shared.shutdown_requested.load(Ordering::Acquire) {
        if !shared.session_locked.load(Ordering::Acquire) {
            previews::pulse_thumbnail_heartbeat();
            tray_overflow::pulse_overflow_heartbeat();
            let dirty = shared.rects_dirty.swap(false, Ordering::AcqRel);
            if dirty || last_full.is_none_or(|t| t.elapsed() >= Duration::from_secs(15)) {
                if let Some(pid) = win32_api::find_explorer_pid() {
                    shared.explorer_pid.store(pid, Ordering::Release);
                }
                refresh_hit_rects(&shared);
                last_full = Some(Instant::now());
            }
        }
        if shared.shutdown_requested.load(Ordering::Acquire) {
            break;
        }
        if !shared.rects_dirty.load(Ordering::Acquire) {
            if let Some(ev) = &shared.rects_event {
                ev.wait_pumping(Some(15_000));
            } else if let Ok(guard) = shared.rects_sync_lock.lock() {
                let _ = shared
                    .rects_sync_cv
                    .wait_timeout(guard, Duration::from_secs(15));
            }
        }
    }
    unsafe {
        CoUninitialize();
    }
}

/// Dedicated background worker for `PrintWindow` + Liquid Glass blur so the UI thread NEVER stalls on hung windows.
fn run_backdrop_worker(shared: Arc<SharedFlyoutState>) {
    let mut caches = [FlyoutBackdropCache::default(), FlyoutBackdropCache::default()];
    loop {
        let mut next: Option<(usize, BackdropRequest)> = None;
        {
            let Ok(mut pending) = shared.backdrop.pending.lock() else {
                break;
            };
            while pending[SLOT_FLYOUT].is_none()
                && pending[SLOT_PREVIEW].is_none()
                && !shared.backdrop.trim_requested.load(Ordering::Acquire)
                && !shared.shutdown_requested.load(Ordering::Acquire)
            {
                let Ok(g) = shared.backdrop.cv.wait(pending) else {
                    return;
                };
                pending = g;
            }
            if shared.shutdown_requested.load(Ordering::Acquire) {
                break;
            }
            if let Some(req) = pending[SLOT_FLYOUT].take() {
                next = Some((SLOT_FLYOUT, req));
            } else if let Some(req) = pending[SLOT_PREVIEW].take() {
                next = Some((SLOT_PREVIEW, req));
            }
        }
        if shared.backdrop.trim_requested.swap(false, Ordering::AcqRel) {
            caches[0].release_buffers();
            caches[1].release_buffers();
            if next.is_none() {
                continue;
            }
        }
        let Some((slot, req)) = next else {
            continue;
        };
        let w = (req.rect.right - req.rect.left).max(1) as usize;
        let h = (req.rect.bottom - req.rect.top).max(1) as usize;
        let len = w * h * 4;
        let mut buf = shared
            .backdrop
            .recycle
            .lock()
            .ok()
            .map(|mut r| std::mem::take(&mut r[slot]))
            .unwrap_or_default();
        if buf.len() != len {
            buf.resize(len, 0);
        }

        let exclude = HWND(req.exclude_hwnd as *mut c_void);
        if let Some(luma) = liquid_glass::render_flyout_backdrop_cached(
            req.rect,
            exclude,
            &req.cfg,
            req.radius,
            req.force,
            &mut caches[slot],
            &mut buf,
        ) {
            let res = BackdropResult {
                generation: req.generation,
                rect: req.rect,
                cfg_sig: liquid_glass::flyout_cfg_sig(&req.cfg, req.radius),
                bg_buf: buf,
                luma,
            };
            let stale_buf = shared
                .backdrop
                .ready
                .lock()
                .ok()
                .and_then(|mut r| r[slot].replace(res))
                .map(|old| old.bg_buf);
            shared.backdrop.ready_cv.notify_all();
            if let Some(old) = stale_buf {
                shared.backdrop.return_buffer(slot, old);
            }
            let notify = HWND(shared.flyout_hwnd.load(Ordering::Acquire) as *mut c_void);
            if !notify.is_invalid() {
                unsafe {
                    let _ = PostMessageW(Some(notify), WM_CMD_BACKDROP_READY, WPARAM(slot), LPARAM(0));
                }
            }
        } else {
            shared.backdrop.return_buffer(slot, buf);
        }
    }
}

/// Dedicated async search worker for Start Menu so typing never stalls the UI thread.
fn run_search_worker(
    shared: Arc<SharedFlyoutState>,
    index: SearchIndex,
    worker: Arc<SearchWorker>,
) {
    loop {
        let req = {
            let Ok(mut pending) = worker.pending.lock() else {
                break;
            };
            while pending.is_none() && !shared.shutdown_requested.load(Ordering::Acquire) {
                let Ok(g) = worker.cv.wait(pending) else {
                    return;
                };
                pending = g;
            }
            if shared.shutdown_requested.load(Ordering::Acquire) {
                break;
            }
            pending.take()
        };
        let Some(req) = req else {
            continue;
        };
        let results = index.query_filtered_on_drive(
            &req.query,
            req.filter,
            req.sort,
            req.drive_filter,
            req.limit,
        );
        let indexed_count = index.indexed_file_count();
        if let Ok(mut ready) = worker.ready.lock() {
            *ready = Some(SearchResultPayload {
                generation: req.generation,
                results,
                indexed_count,
            });
        }
        let notify = HWND(shared.flyout_hwnd.load(Ordering::Acquire) as *mut c_void);
        if !notify.is_invalid() {
            unsafe {
                let _ = PostMessageW(Some(notify), WM_CMD_SEARCH_READY, WPARAM(0), LPARAM(0));
            }
        }
    }
}

fn track_mouse_leave(hwnd: HWND) {
    let mut tme = TRACKMOUSEEVENT {
        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
        dwFlags: TME_LEAVE,
        hwndTrack: hwnd,
        dwHoverTime: 0,
    };
    unsafe {
        let _ = TrackMouseEvent(&mut tme);
    }
}

/// Hard watchdog: if the flyout UI thread stops pumping for >3.0s while hooks are live, unhook & recover.
/// If the UI thread resumes pumping cleanly (3 fresh heartbeats), automatically re-install hooks (capped per session).
fn run_watchdog_thread(shared: Arc<SharedFlyoutState>) {
    let mut auto_recoveries = 0u32;
    let mut recovering = false;
    let mut last_seen_hb = 0u64;
    let mut fresh_hb_streak = 0u32;

    while !shared.shutdown_requested.load(Ordering::Acquire) {
        if let Ok(guard) = shared.rects_sync_lock.lock() {
            let _ = shared
                .rects_sync_cv
                .wait_timeout(guard, Duration::from_millis(1000));
        } else {
            thread::sleep(Duration::from_millis(1000));
        }
        if shared.shutdown_requested.load(Ordering::Acquire) {
            break;
        }
        if recovering {
            if shared.manual_emergency_stop.load(Ordering::Acquire) {
                recovering = false;
                continue;
            }
            let hb = shared.ui_heartbeat_ms.load(Ordering::Acquire);
            if hb > last_seen_hb {
                last_seen_hb = hb;
                fresh_hb_streak += 1;
                if fresh_hb_streak >= 3 {
                    let hook_tid = shared.hook_thread_id.load(Ordering::Acquire);
                    if hook_tid != 0 {
                        unsafe {
                            let _ = windows::Win32::UI::WindowsAndMessaging::PostThreadMessageW(
                                hook_tid,
                                WM_CMD_REINSTALL_HOOKS,
                                WPARAM(0),
                                LPARAM(0),
                            );
                        }
                        log_watchdog_event("UI thread resumed; re-installing input hooks");
                    }
                    auto_recoveries += 1;
                    recovering = false;
                    fresh_hb_streak = 0;
                }
            }
            continue;
        }
        if !shared.watchdog_armed.load(Ordering::Acquire) {
            continue;
        }
        let hooks_live =
            MOUSE_HOOK_RAW.load(Ordering::Acquire) != 0 || KBD_HOOK_RAW.load(Ordering::Acquire) != 0;
        if !hooks_live {
            continue;
        }
        let now = mono_ms();
        let last = shared.ui_heartbeat_ms.load(Ordering::Acquire);
        if now.saturating_sub(last) > WATCHDOG_TIMEOUT_MS {
            emergency_recovery_now(&shared, "flyout UI thread unresponsive > 3.0s");
            if !shared.manual_emergency_stop.load(Ordering::Acquire)
                && auto_recoveries < MAX_WATCHDOG_AUTO_RECOVERIES
            {
                recovering = true;
                last_seen_hb = shared.ui_heartbeat_ms.load(Ordering::Acquire);
                fresh_hb_streak = 0;
            }
        }
    }
}

// ============================================================================
// Flyout UI Thread (owns Direct2D renderer, layered windows, and state)
// ============================================================================

#[allow(clippy::large_enum_variant)]
enum ActiveFlyout {
    None,
    Volume(VolumeState),
    Mixer(MixerState),
    Displays(DisplaysState),
    Clock(ClockState),
    Network(NetworkState),
    TrayOverflow(TrayOverflowState),
    StartMenu(StartMenuState),
    Language(LanguageState),
    ContextMenu(ContextMenuState),
}

impl ActiveFlyout {
    fn kind(&self) -> Option<FlyoutKind> {
        match self {
            Self::None | Self::ContextMenu(_) => None,
            Self::Volume(_) => Some(FlyoutKind::Volume),
            Self::Mixer(_) => Some(FlyoutKind::Mixer),
            Self::Displays(_) => Some(FlyoutKind::Displays),
            Self::Clock(_) => Some(FlyoutKind::Clock),
            Self::Network(_) => Some(FlyoutKind::Network),
            Self::TrayOverflow(_) => Some(FlyoutKind::TrayOverflow),
            Self::StartMenu(_) => Some(FlyoutKind::StartMenu),
            Self::Language(_) => Some(FlyoutKind::Language),
        }
    }
}

struct UiThreadState {
    shared: Arc<SharedFlyoutState>,
    renderer: FlyoutRenderer,
    search_index: SearchIndex,
    search_worker: Arc<SearchWorker>,
    flyout_hwnd: HWND,
    preview_hwnd: HWND,
    active: ActiveFlyout,
    active_rect: RECT,
    active_bg: Vec<u8>,
    active_bg_rect: RECT,
    active_bg_cfg_sig: u64,
    active_bg_gen: u64,
    active_bg_luma: f32,
    cached_start_bg: Option<(RECT, u64, Vec<u8>, f32)>,
    anim_start: Option<Instant>,
    preview: PreviewState,
    preview_bg: Vec<u8>,
    preview_bg_rect: RECT,
    preview_bg_cfg_sig: u64,
    preview_bg_gen: u64,
    preview_bg_luma: f32,
    preview_anim_start: Option<Instant>,
    preview_pinned_until: Option<Instant>,
    preview_click_pinned: bool,
    preview_leave_since: Option<Instant>,
    last_preview_closed: Option<Instant>,
    last_preview_switch: Option<Instant>,
    last_hover_pt: POINT,
    was_on_taskbar_icons: bool,
    any_mouse_btn_was_down: bool,
    last_buttons_gen: u64,
    last_buttons_refresh_req: Option<Instant>,
    hover_candidate: Option<(String, RECT, Instant)>,
    switch_candidate: Option<(String, RECT, Instant)>,
    tray_hover_candidate: Option<(String, RECT, Instant)>,
    last_open_tick: Option<Instant>,
    last_closed: Option<(FlyoutKind, RECT, Instant)>,
    last_live_bg: Instant,
    prev_foreground: HWND,
    promoted_taskbar: Option<HWND>,
    promoted_tray_was_topmost: bool,
    unmarked_fullscreen: Vec<HWND>,
    last_tray_guard: Option<Instant>,
    focus_retry_pending: bool,
    caret_timer_active: bool,
    start_icons_prewarmed: bool,
    flyout_tracking_mouse: bool,
    preview_tracking_mouse: bool,
    idle_since: Option<Instant>,
    idle_trimmed: bool,
    last_reminder_check: Option<Instant>,
    registered_mic_hotkey: Option<String>,
    mic_toast_hwnd: HWND,
    mic_toast_renderer: Option<FlyoutRenderer>,
    sleep_badge_hwnd: HWND,
    sleep_badge_renderer: Option<FlyoutRenderer>,
    sleep_badge_visible: bool,
    wheel_acc: wheel_volume::WheelAccumulator,
    volume_osd: wheel_volume::VolumeOsd,
}

fn should_remark_fullscreen(fs_hwnd: HWND, restore_fg: Option<HWND>, current_fg: HWND) -> bool {
    restore_fg == Some(fs_hwnd) || current_fg == fs_hwnd
}

fn wait_for_taskbar_topmost(tray: HWND, max_ms: u64) -> bool {
    let start = Instant::now();
    while !win32_api::is_window_topmost(tray) {
        if start.elapsed() >= Duration::from_millis(max_ms) {
            return false;
        }
        thread::sleep(Duration::from_millis(5));
    }
    true
}

/// Deferred Win32 window operations executed strictly AFTER `UI_STATE` RefCell borrow is released,
/// preventing synchronous WndProc re-entrancy (`WM_ACTIVATE`/`WM_SETFOCUS`/`WM_CAPTURECHANGED`).
#[derive(Default)]
struct DeferredWinOps {
    show_flyout: Option<(HWND, RECT, bool)>,
    hide_flyout: Option<HWND>,
    focus_hwnd: Option<HWND>,
    show_preview: Option<(HWND, RECT, i32)>,
    hide_preview: Option<HWND>,
    set_capture: Option<HWND>,
    release_capture: bool,
    start_live_timer: Option<HWND>,
    stop_live_timer: Option<HWND>,
    start_caret_timer: Option<HWND>,
    stop_caret_timer: Option<HWND>,
    hide_explorer_tooltips_pid: u32,
    unmark_fullscreen: Vec<HWND>,
    remark_fullscreen: Vec<HWND>,
    promote_taskbar: Option<HWND>,
    reassert_taskbar: Option<(HWND, HWND)>,
    restore_foreground: Option<HWND>,
    context_action: Option<ContextMenuAction>,
    notify_engine: bool,
}

impl DeferredWinOps {
    fn execute(self) {
        if self.hide_explorer_tooltips_pid != 0 {
            hide_explorer_tooltips(self.hide_explorer_tooltips_pid);
        }
        unsafe {
            if let Some(h) = self.stop_live_timer {
                let _ = KillTimer(Some(h), TIMER_LIVE_TICK);
            }
            if let Some(h) = self.stop_caret_timer {
                let _ = KillTimer(Some(h), TIMER_CARET_BLINK);
            }
            if self.release_capture {
                let _ = ReleaseCapture();
            }
            if let Some(h) = self.hide_preview {
                let _ = ShowWindow(h, SW_HIDE);
            }
            if let Some(h) = self.hide_flyout {
                let _ = ShowWindow(h, SW_HIDE);
            }
            if let Some(prev) = self.restore_foreground
                && win32_api::is_valid_window(prev)
                && IsWindowVisible(prev).as_bool()
            {
                let _ = SetForegroundWindow(prev);
            }
            if !self.remark_fullscreen.is_empty() {
                let cur_fg = GetForegroundWindow();
                for fs in self.remark_fullscreen {
                    if win32_api::is_valid_window(fs)
                        && IsWindowVisible(fs).as_bool()
                        && should_remark_fullscreen(fs, self.restore_foreground, cur_fg)
                    {
                        win32_api::mark_fullscreen_window(fs, true);
                    }
                }
            }
            // Tell Windows' CGlobalRudeWindowManager to release the monitor's rude fullscreen lock
            // so Explorer natively restores Shell_TrayWnd / Shell_SecondaryTrayWnd to HWND_TOPMOST.
            for &fs in &self.unmark_fullscreen {
                win32_api::mark_fullscreen_window(fs, false);
            }
            if let Some((h, rc, wants_focus)) = self.show_flyout {
                let flags = if wants_focus {
                    SWP_SHOWWINDOW
                } else {
                    SWP_SHOWWINDOW | SWP_NOACTIVATE
                };
                let _ = SetWindowPos(
                    h,
                    Some(HWND_TOPMOST),
                    rc.left,
                    rc.top + 16,
                    rc.right - rc.left,
                    rc.bottom - rc.top,
                    flags,
                );
                crate::tray_mirror::notify_zorder_check();
            }
            if let Some((h, rc, slide_y)) = self.show_preview {
                let _ = SetWindowPos(
                    h,
                    Some(HWND_TOPMOST),
                    rc.left,
                    rc.top + slide_y,
                    rc.right - rc.left,
                    rc.bottom - rc.top,
                    SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
                crate::tray_mirror::notify_zorder_check();
            }
            if let Some(h) = self.focus_hwnd {
                force_foreground(h);
            }
            if let Some(tray) = self.promote_taskbar {
                let promoted = if !self.unmark_fullscreen.is_empty() {
                    wait_for_taskbar_topmost(tray, 50)
                } else {
                    win32_api::is_window_topmost(tray)
                };
                if !promoted {
                    win32_api::promote_window_topmost(tray);
                }
                if let Some((h, _, _)) = self.show_flyout {
                    let _ = SetWindowPos(
                        h,
                        Some(HWND_TOPMOST),
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                    );
                }
            }
            if let Some((tray, flyout)) = self.reassert_taskbar {
                let promoted = if !self.unmark_fullscreen.is_empty() {
                    wait_for_taskbar_topmost(tray, 30)
                } else {
                    win32_api::is_window_topmost(tray)
                };
                if !promoted {
                    win32_api::promote_window_topmost(tray);
                }
                if win32_api::is_valid_window(flyout) {
                    let _ = SetWindowPos(
                        flyout,
                        Some(HWND_TOPMOST),
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                    );
                }
            }
            if let Some(h) = self.set_capture {
                let _ = SetCapture(h);
            }
            if let Some(h) = self.start_live_timer {
                let _ = SetTimer(Some(h), TIMER_LIVE_TICK, 500, None);
            }
            if let Some(h) = self.start_caret_timer {
                let _ = SetTimer(Some(h), TIMER_CARET_BLINK, 530, None);
            }
        }
        if let Some(action) = self.context_action {
            context_menu::execute_context_action(action);
        }
        if self.notify_engine
            && let Some(shared) = SHARED.get()
        {
            shared.notify_engine_recalc();
        }
    }
}

thread_local! {
    static UI_STATE: std::cell::RefCell<Option<Box<UiThreadState>>> = const { std::cell::RefCell::new(None) };
}

fn run_flyout_ui_thread(shared: Arc<SharedFlyoutState>) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }

    let Ok(renderer) = FlyoutRenderer::new() else {
        unsafe { CoUninitialize(); }
        return;
    };
    let start_enabled = shared.cfg.read().map(|c| c.flyout_start).unwrap_or(true);
    let search_index = SearchIndex::spawn_background(start_enabled);
    let search_worker = Arc::new(SearchWorker::default());
    let search_join = {
        let sw_shared = Arc::clone(&shared);
        let sw_index = search_index.clone();
        let sw_worker = Arc::clone(&search_worker);
        thread::spawn(move || run_search_worker(sw_shared, sw_index, sw_worker))
    };

    register_flyout_classes();
    let owner_hwnd = create_hidden_owner_window();
    let flyout_hwnd = create_flyout_window(FLYOUT_CLASS, false, Some(owner_hwnd));
    let preview_hwnd = create_flyout_window(PREVIEW_CLASS, true, None);
    if flyout_hwnd.is_invalid() || preview_hwnd.is_invalid() {
        unsafe {
            if !owner_hwnd.is_invalid() {
                let _ = DestroyWindow(owner_hwnd);
            }
            CoUninitialize();
        }
        return;
    }

    shared.flyout_hwnd.store(flyout_hwnd.0 as isize, Ordering::Release);
    shared.preview_hwnd.store(preview_hwnd.0 as isize, Ordering::Release);
    renderer.set_icon_notify_hwnd(flyout_hwnd);

    let st = Box::new(UiThreadState {
        shared: Arc::clone(&shared),
        renderer,
        search_index,
        search_worker: Arc::clone(&search_worker),
        flyout_hwnd,
        preview_hwnd,
        active: ActiveFlyout::None,
        active_rect: RECT::default(),
        active_bg: Vec::new(),
        active_bg_rect: RECT::default(),
        active_bg_cfg_sig: 0,
        active_bg_gen: 0,
        active_bg_luma: 40.0,
        cached_start_bg: None,
        anim_start: None,
        preview: PreviewState::empty(),
        preview_bg: Vec::new(),
        preview_bg_rect: RECT::default(),
        preview_bg_cfg_sig: 0,
        preview_bg_gen: 0,
        preview_bg_luma: 40.0,
        preview_anim_start: None,
        preview_pinned_until: None,
        preview_click_pinned: false,
        preview_leave_since: None,
        last_preview_closed: None,
        last_preview_switch: None,
        last_hover_pt: POINT { x: i32::MIN, y: i32::MIN },
        was_on_taskbar_icons: false,
        any_mouse_btn_was_down: false,
        last_buttons_gen: 0,
        last_buttons_refresh_req: None,
        hover_candidate: None,
        switch_candidate: None,
        tray_hover_candidate: None,
        last_open_tick: None,
        last_closed: None,
        last_live_bg: Instant::now(),
        prev_foreground: HWND::default(),
        promoted_taskbar: None,
        promoted_tray_was_topmost: false,
        unmarked_fullscreen: Vec::new(),
        last_tray_guard: None,
        focus_retry_pending: false,
        caret_timer_active: false,
        start_icons_prewarmed: false,
        flyout_tracking_mouse: false,
        preview_tracking_mouse: false,
        idle_since: Some(Instant::now()),
        idle_trimmed: false,
        last_reminder_check: None,
        registered_mic_hotkey: None,
        mic_toast_hwnd: HWND::default(),
        mic_toast_renderer: None,
        sleep_badge_hwnd: HWND::default(),
        sleep_badge_renderer: None,
        sleep_badge_visible: false,
        wheel_acc: wheel_volume::WheelAccumulator::new(),
        volume_osd: wheel_volume::VolumeOsd::new(),
    });

    UI_STATE.with(|cell| {
        if let Ok(mut slot) = cell.try_borrow_mut() {
            *slot = Some(st);
        }
    });
    let _ = with_ui(|st| st.sync_mic_hotkey());

    // Proactively enable in-process DWMWA_CLOAK on Explorer's TaskListThumbnailWnd / NotifyIconOverflowWindow.
    if are_previews_enabled(&shared) {
        previews::set_native_thumbnail_cloaked(true);
    }
    if are_overflow_enabled(&shared) {
        tray_overflow::set_native_overflow_cloaked(true);
    }

    // Install lightweight EVENT_OBJECT_SHOW-only hook for Explorer `tooltips_class32` suppression.
    // Never hook EVENT_OBJECT_LOCATIONCHANGE globally (causes OS-wide message storms on the UI thread).
    let tooltip_hook = unsafe {
        SetWinEventHook(
            EVENT_OBJECT_SHOW,
            EVENT_OBJECT_SHOW,
            None,
            Some(thumb_winevent_proc),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        )
    };

    // High-resolution waitable timer drives 240Hz entrance animations (4ms) & 30 FPS live glass backdrop (30ms) with 0% idle CPU.
    let hres_timer = unsafe {
        CreateWaitableTimerExW(
            None,
            PCWSTR::null(),
            CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
            0x001F_0003,
        )
        .ok()
    };

    unsafe {
        let _ = SetTimer(Some(flyout_hwnd), TIMER_HEARTBEAT, 1000, None);
    }

    shared.ui_heartbeat_ms.store(mono_ms(), Ordering::Release);
    shared.watchdog_armed.store(true, Ordering::Release);
    mixer::preload_lock_state();

    let mut msg = MSG::default();
    let mut running = !shared.shutdown_requested.load(Ordering::Acquire);
    let mut next_hres_due: Option<Instant> = None;
    while running {
        shared.ui_heartbeat_ms.store(mono_ms(), Ordering::Release);
        unsafe {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                if msg.message == WM_QUIT {
                    running = false;
                    break;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        if !running {
            break;
        }

        let wait_ms = with_ui(|st| st.next_highres_wait_ms()).flatten();
        // Frame-paced scheduling: never starve `tick_highres()` during high-rate 1000Hz WM_MOUSEMOVE bursts.
        if let Some(ms) = wait_ms {
            let now = Instant::now();
            let interval = Duration::from_millis(ms.max(1) as u64);
            let due = match next_hres_due {
                Some(d) if d <= now + interval => d,
                _ => now + interval,
            };
            if now >= due {
                let ops = with_ui(|st| st.tick_highres()).unwrap_or_default();
                ops.execute();
                next_hres_due = Some(Instant::now() + interval);
                continue;
            }
            next_hres_due = Some(due);
            let rem_ns = due.saturating_duration_since(now).as_nanos().max(1_000_000) as i64;
            unsafe {
                if let Some(timer) = hres_timer {
                    let due_100ns: i64 = -(rem_ns / 100).max(10_000);
                    let _ = SetWaitableTimer(timer, &due_100ns, 0, None, None, false);
                    let res = MsgWaitForMultipleObjects(Some(&[timer]), false, INFINITE, QS_ALLINPUT);
                    shared.ui_heartbeat_ms.store(mono_ms(), Ordering::Release);
                    if res == WAIT_OBJECT_0 || Instant::now() >= due {
                        let ops = with_ui(|st| st.tick_highres()).unwrap_or_default();
                        ops.execute();
                        next_hres_due = Some(Instant::now() + interval);
                    }
                } else {
                    let rem_ms = (rem_ns / 1_000_000).clamp(1, 50) as u32;
                    let _ = MsgWaitForMultipleObjects(None, false, rem_ms, QS_ALLINPUT);
                    shared.ui_heartbeat_ms.store(mono_ms(), Ordering::Release);
                }
            }
        } else {
            next_hres_due = None;
            unsafe {
                let _ = MsgWaitForMultipleObjects(None, false, INFINITE, QS_ALLINPUT);
                shared.ui_heartbeat_ms.store(mono_ms(), Ordering::Release);
            }
        }
    }

    shared.watchdog_armed.store(false, Ordering::Release);
    search_worker.cv.notify_all();
    let _ = search_join.join();
    // Drop UI_STATE BEFORE DestroyWindow so synchronous WM_DESTROY/WM_NCDESTROY never contends with RefCell.
    UI_STATE.with(|cell| {
        if let Ok(mut slot) = cell.try_borrow_mut() {
            *slot = None;
        }
    });

    unsafe {
        if let Some(timer) = hres_timer {
            let _ = CloseHandle(timer);
        }
        if !tooltip_hook.is_invalid() {
            let _ = UnhookWinEvent(tooltip_hook);
        }
        previews::set_native_thumbnail_cloaked(false);
        tray_overflow::set_native_overflow_cloaked(false);
        let _ = DestroyWindow(preview_hwnd);
        let _ = DestroyWindow(flyout_hwnd);
        if !owner_hwnd.is_invalid() {
            let _ = DestroyWindow(owner_hwnd);
        }
    }

    shared.flyout_hwnd.store(0, Ordering::Release);
    shared.preview_hwnd.store(0, Ordering::Release);
    unsafe {
        CoUninitialize();
    }
}

unsafe extern "system" fn thumb_winevent_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    _id_obj: i32,
    _id_child: i32,
    _tid: u32,
    _time: u32,
) {
    if event != EVENT_OBJECT_SHOW {
        return;
    }
    let Some(shared) = SHARED.get() else {
        return;
    };
    let previews_on = are_previews_enabled(shared);
    let flyout_open = shared.flyout_visible.load(Ordering::Acquire);
    let preview_open = shared.preview_visible.load(Ordering::Acquire);
    if !previews_on && !flyout_open && !preview_open {
        return;
    }
    let cls = win32_api::get_class_name(hwnd);
    if cls == "tooltips_class32" {
        const TTM_POP: u32 = 0x041C;
        let mut pt = POINT::default();
        let have_pt = unsafe { GetCursorPos(&mut pt) }.is_ok();
        let on_bar = have_pt
            && shared
                .hook_rects
                .try_read()
                .is_some_and(|snap| snap.taskbar.contains(pt) || snap.mirror.contains(pt));
        let suppress_tooltip = flyout_open || preview_open || (previews_on && on_bar);
        if suppress_tooltip {
            let exp_pid = shared.explorer_pid.load(Ordering::Acquire);
            let mut pid = 0u32;
            unsafe {
                GetWindowThreadProcessId(hwnd, Some(&mut pid));
            }
            let is_explorer = exp_pid != 0 && pid == exp_pid;
            let is_shell_near_bar = !is_explorer
                && on_bar
                && win32_api::get_window_rect(hwnd).is_some_and(|r| {
                    pt.x >= r.left - 160
                        && pt.x <= r.right + 160
                        && pt.y >= r.top - 160
                        && pt.y <= r.bottom + 160
                });
            if is_explorer || is_shell_near_bar {
                unsafe {
                    let _ = PostMessageW(Some(hwnd), TTM_POP, WPARAM(0), LPARAM(0));
                    let _ = ShowWindowAsync(hwnd, SW_HIDE);
                }
            }
        }
    }
}

fn with_ui<R>(f: impl FnOnce(&mut UiThreadState) -> R) -> Option<R> {
    UI_STATE.with(|cell| cell.try_borrow_mut().ok()?.as_deref_mut().map(f))
}

fn persist_start_prefs(shared: &Arc<SharedFlyoutState>, view: &str, sort: &str) {
    let snap = if let Ok(mut g) = shared.cfg.write() {
        g.start_apps_view = view.to_string();
        g.start_apps_sort = sort.to_string();
        Some(g.clone())
    } else {
        None
    };
    if let Some(cfg) = snap {
        std::thread::spawn(move || {
            let _ = cfg.save(&Config::config_path());
        });
    }
}

fn persist_displays_prefs(
    shared: &Arc<SharedFlyoutState>,
    link_all: bool,
    night_enabled: bool,
    night_warmth: u32,
) {
    let snap = if let Ok(mut g) = shared.cfg.write() {
        g.displays_link_all = link_all;
        g.night_light_enabled = night_enabled;
        g.night_light_warmth = night_warmth.min(100);
        Some(g.clone())
    } else {
        None
    };
    if let Some(cfg) = snap {
        std::thread::spawn(move || {
            let _ = cfg.save(&Config::config_path());
        });
    }
}

impl UiThreadState {
    fn cfg(&self) -> Config {
        self.shared.cfg.read().map(|g| g.clone()).unwrap_or_default()
    }

    fn maybe_prewarm_start_icons(&mut self) {
        if self.start_icons_prewarmed {
            return;
        }
        let tiles = self.search_index.pinned_tiles();
        if tiles.is_empty() {
            return;
        }
        self.start_icons_prewarmed = true;
        let apps = self.search_index.all_apps();
        let mut batch: Vec<(String, u32)> = Vec::with_capacity(tiles.len() + 18);
        for t in tiles.iter().take(12) {
            if !t.icon_path.is_empty() {
                batch.push((t.icon_path.clone(), 34));
            }
        }
        for a in apps.iter().take(18) {
            if !a.path.is_empty() {
                batch.push((a.path.clone(), 20));
            }
        }
        for t in tiles.iter().skip(12) {
            if !t.icon_path.is_empty() {
                batch.push((t.icon_path.clone(), 34));
            }
        }
        self.renderer.prewarm_icons(batch);
    }

    fn sync_mic_hotkey(&mut self) {
        let cfg = self.cfg();
        let desired = if !cfg.paused && cfg.mic_control_enabled && !cfg.mic_hotkey.is_empty() {
            Some(cfg.mic_hotkey.clone())
        } else {
            None
        };
        if desired == self.registered_mic_hotkey {
            return;
        }
        self.unregister_mic_hotkey();
        if let Some(ref spec) = desired
            && let Some(parsed) = mic::parse_hotkey(spec)
        {
            let ok = unsafe {
                RegisterHotKey(
                    Some(self.flyout_hwnd),
                    mic::HOTKEY_MIC_MUTE_ID,
                    parsed.win32_modifiers(),
                    parsed.vk,
                )
                .is_ok()
            };
            if ok {
                self.registered_mic_hotkey = Some(parsed.canonical);
            }
        }
    }

    fn unregister_mic_hotkey(&mut self) {
        if self.registered_mic_hotkey.take().is_some() {
            unsafe {
                let _ = UnregisterHotKey(Some(self.flyout_hwnd), mic::HOTKEY_MIC_MUTE_ID);
            }
        }
    }

    fn show_mic_toast(&mut self, res: &mic::MicToggleResult) {
        let cfg = self.cfg();
        let ru = cfg.ui_lang == "ru";
        let muted = res.muted;
        let label = if muted {
            if cfg.mic_mute_all && res.affected_count > 1 {
                if ru { "Все микрофоны выкл." } else { "All microphones muted" }
            } else if ru {
                "Микрофон выключен"
            } else {
                "Microphone muted"
            }
        } else if cfg.mic_mute_all && res.affected_count > 1 {
            if ru { "Все микрофоны вкл." } else { "All microphones live" }
        } else if ru {
            "Микрофон включён"
        } else {
            "Microphone live"
        };
        let has_model = !res.device_model.is_empty();

        if self.mic_toast_hwnd.is_invalid() {
            let hwnd = unsafe {
                let hinst = GetModuleHandleW(None).unwrap_or_default();
                CreateWindowExW(
                    WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT,
                    windows::core::w!("STATIC"),
                    windows::core::w!(""),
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
                .unwrap_or_default()
            };
            if hwnd.is_invalid() {
                return;
            }
            win32_api::set_excluded_from_peek(hwnd, true);
            self.mic_toast_hwnd = hwnd;
        }

        if self.mic_toast_renderer.is_none() {
            let Ok(r) = FlyoutRenderer::new() else {
                return;
            };
            self.mic_toast_renderer = Some(r);
        }

        let Some(r) = self.mic_toast_renderer.as_mut() else {
            return;
        };

        let w = if has_model { 268i32 } else { 236i32 };
        let h = if has_model { 52i32 } else { 44i32 };
        let mut pt = POINT::default();
        let _ = unsafe { GetCursorPos(&mut pt) };
        let work = monitor_work_area(pt.x, pt.y);
        let x = work.left + (work.right - work.left - w) / 2;
        let y = work.bottom - h - 22;
        let bg_buf = vec![0u8; (w * h * 4) as usize];

        let is_dark = cfg.ui_theme != crate::config::UiTheme::Light;
        r.set_backdrop_luma(if is_dark { 24.0 } else { 220.0 });
        let pal = r.palette(&cfg);
        if r.begin_frame(w, h, &bg_buf) {
            let pill_bg = if is_dark {
                crate::flyout_canvas::RgbaF::new(0.08, 0.10, 0.14, 0.92)
            } else {
                crate::flyout_canvas::RgbaF::new(0.97, 0.98, 1.0, 0.95)
            };
            let accent_border = if muted { pal.danger } else { pal.success };
            r.fill_rounded_rect(1.0, 1.0, (w - 2) as f32, (h - 2) as f32, 14.0, pill_bg);
            r.stroke_rounded_rect(
                1.0,
                1.0,
                (w - 2) as f32,
                (h - 2) as f32,
                14.0,
                1.35,
                crate::flyout_canvas::RgbaF::new(
                    accent_border.r,
                    accent_border.g,
                    accent_border.b,
                    0.75,
                ),
            );
            mic::draw_mic_glyph(r, 26.0, (h as f32) * 0.5, muted, pal.success, pal.danger);
            if has_model {
                r.draw_text(
                    label,
                    46.0,
                    6.0,
                    (w - 58) as f32,
                    20.0,
                    crate::flyout_canvas::FontKind::BodyBold,
                    crate::flyout_canvas::TextAlign::Left,
                    pal.text,
                );
                r.draw_text(
                    &res.device_model,
                    46.0,
                    26.0,
                    (w - 58) as f32,
                    18.0,
                    crate::flyout_canvas::FontKind::Xs,
                    crate::flyout_canvas::TextAlign::Left,
                    pal.muted,
                );
            } else {
                r.draw_text(
                    label,
                    46.0,
                    0.0,
                    (w - 58) as f32,
                    h as f32,
                    crate::flyout_canvas::FontKind::BodyBold,
                    crate::flyout_canvas::TextAlign::Left,
                    pal.text,
                );
            }
            r.end_and_present(self.mic_toast_hwnd, x, y, 255);
        }

        unsafe {
            let _ = ShowWindow(self.mic_toast_hwnd, SW_SHOWNOACTIVATE);
            let _ = SetTimer(Some(self.flyout_hwnd), TIMER_MIC_TOAST, 1250, None);
        }
    }

    fn hide_mic_toast(&mut self) {
        unsafe {
            let _ = KillTimer(Some(self.flyout_hwnd), TIMER_MIC_TOAST);
            if !self.mic_toast_hwnd.is_invalid() {
                let _ = ShowWindow(self.mic_toast_hwnd, SW_HIDE);
            }
        }
        if let Some(r) = self.mic_toast_renderer.as_mut() {
            r.release_idle_surface();
        }
    }

    fn destroy_mic_toast(&mut self) {
        self.hide_mic_toast();
        self.mic_toast_renderer = None;
        if !self.mic_toast_hwnd.is_invalid() {
            unsafe {
                let _ = DestroyWindow(self.mic_toast_hwnd);
            }
            self.mic_toast_hwnd = HWND::default();
        }
    }

    fn sync_sleep_badge(&mut self) {
        let cfg = self.cfg();
        let snap = sleep_timer::snapshot();
        if !snap.active || cfg.paused || !cfg.sleep_timer_enabled {
            self.hide_sleep_badge();
            return;
        }

        if self.sleep_badge_hwnd.is_invalid() {
            let hwnd = unsafe {
                let hinst = GetModuleHandleW(None).unwrap_or_default();
                CreateWindowExW(
                    WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                    SLEEP_BADGE_CLASS,
                    windows::core::w!(""),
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
                .unwrap_or_default()
            };
            if hwnd.is_invalid() {
                return;
            }
            win32_api::set_excluded_from_peek(hwnd, true);
            self.sleep_badge_hwnd = hwnd;
        }

        if self.sleep_badge_renderer.is_none() {
            let Ok(r) = FlyoutRenderer::new() else {
                return;
            };
            self.sleep_badge_renderer = Some(r);
        }
        let Some(r) = self.sleep_badge_renderer.as_mut() else {
            return;
        };

        let time_str = sleep_timer::format_countdown(snap.remaining_secs);
        let w = if time_str.len() > 5 { 92i32 } else { 78i32 };
        let h = 26i32;

        // Anchor directly above the volume tray icon when known, otherwise bottom-right of work area.
        let vol_anchor = self
            .shared
            .hook_rects
            .try_read()
            .and_then(|s| (s.volume.len > 0).then_some(s.volume.items[0]));
        let (x, y) = if let Some(vr) = vol_anchor {
            let cx = (vr.left + vr.right) / 2;
            let work = monitor_work_area(cx, vr.top);
            let px = (cx - w / 2).clamp(work.left + 8, (work.right - w - 8).max(work.left + 8));
            let py = (work.bottom - h - 6).max(work.top + 8);
            (px, py)
        } else {
            let work = monitor_work_area(0, 0);
            ((work.right - w - 12).max(work.left + 8), (work.bottom - h - 6).max(work.top + 8))
        };

        let bg_buf = vec![0u8; (w * h * 4) as usize];
        let is_dark = cfg.ui_theme != crate::config::UiTheme::Light;
        r.set_backdrop_luma(if is_dark { 24.0 } else { 220.0 });
        let pal = r.palette(&cfg);
        if r.begin_frame(w, h, &bg_buf) {
            let pill_bg = if is_dark {
                crate::flyout_canvas::RgbaF::new(0.08, 0.10, 0.15, 0.90)
            } else {
                crate::flyout_canvas::RgbaF::new(0.97, 0.98, 1.0, 0.94)
            };
            let brd = if snap.fading {
                crate::flyout_canvas::RgbaF::new(pal.accent.r, pal.accent.g, pal.accent.b, 0.85)
            } else {
                crate::flyout_canvas::RgbaF::new(pal.accent.r, pal.accent.g, pal.accent.b, 0.45)
            };
            r.fill_rounded_rect(1.0, 1.0, (w - 2) as f32, (h - 2) as f32, 12.0, pill_bg);
            r.stroke_rounded_rect(1.0, 1.0, (w - 2) as f32, (h - 2) as f32, 12.0, 1.2, brd);
            r.fill_crescent_moon(15.0, (h as f32) * 0.5, 5.5, pal.accent);
            r.draw_text(
                &time_str,
                25.0,
                0.0,
                (w - 31) as f32,
                h as f32,
                crate::flyout_canvas::FontKind::Xs,
                crate::flyout_canvas::TextAlign::Center,
                if snap.fading { pal.accent } else { pal.text },
            );
            r.end_and_present(self.sleep_badge_hwnd, x, y, 255);
        }

        if !self.sleep_badge_visible {
            unsafe {
                let _ = ShowWindow(self.sleep_badge_hwnd, SW_SHOWNOACTIVATE);
            }
            self.sleep_badge_visible = true;
        }
    }

    fn hide_sleep_badge(&mut self) {
        if self.sleep_badge_visible && !self.sleep_badge_hwnd.is_invalid() {
            unsafe {
                let _ = ShowWindow(self.sleep_badge_hwnd, SW_HIDE);
            }
        }
        self.sleep_badge_visible = false;
        if let Some(r) = self.sleep_badge_renderer.as_mut() {
            r.release_idle_surface();
        }
    }

    fn destroy_sleep_badge(&mut self) {
        self.hide_sleep_badge();
        self.sleep_badge_renderer = None;
        if !self.sleep_badge_hwnd.is_invalid() {
            unsafe {
                let _ = DestroyWindow(self.sleep_badge_hwnd);
            }
            self.sleep_badge_hwnd = HWND::default();
        }
    }

    fn open_flyout(&mut self, kind: FlyoutKind) -> DeferredWinOps {
        let mut ops = DeferredWinOps::default();
        let ax = self.shared.anchor_x.load(Ordering::Acquire);
        let ay = self.shared.anchor_y.load(Ordering::Acquire);
        let target_work = monitor_work_area(ax, ay);
        let same_monitor = if self.active.kind() == Some(kind) {
            let cur_cx = self.active_rect.left + (self.active_rect.right - self.active_rect.left) / 2;
            let cur_cy = self.active_rect.top + (self.active_rect.bottom - self.active_rect.top) / 2;
            monitor_work_area(cur_cx, cur_cy) == target_work
        } else {
            false
        };
        // Toggle close only when clicking the same active flyout on the SAME monitor;
        // clicking the same icon on another monitor transfers the flyout there instead of closing.
        if self.active.kind() == Some(kind)
            && same_monitor
            && self.last_open_tick.is_none_or(|t| t.elapsed() > Duration::from_millis(120))
        {
            let mut close_ops = self.close_flyout();
            if kind == FlyoutKind::StartMenu && !self.prev_foreground.is_invalid() {
                close_ops.restore_foreground = Some(self.prev_foreground);
            }
            return close_ops;
        }
        if let Some((closed_kind, closed_work, at)) = self.last_closed
            && closed_kind == kind
            && closed_work == target_work
            && at.elapsed() < Duration::from_millis(150)
        {
            self.last_closed = None;
            return ops;
        }
        self.shared.context_menu_gen.fetch_add(1, Ordering::AcqRel);
        ops.hide_preview = self.close_preview().hide_preview;

        // Remember foreground window before focusing flyout (for Language layout switching).
        let fg = unsafe { GetForegroundWindow() };
        if !fg.is_invalid() && fg != self.flyout_hwnd && fg != self.preview_hwnd {
            let cls = win32_api::get_class_name(fg);
            if !matches!(cls.as_str(), "Shell_TrayWnd" | "Shell_SecondaryTrayWnd" | "TaskbarFlow_TrayMirror") {
                self.prev_foreground = fg;
            }
        }

        let cfg_snap = self.cfg();
        let ru = cfg_snap.ui_lang == "ru";

        self.active = match kind {
            FlyoutKind::Volume => ActiveFlyout::Volume(VolumeState::refresh_new(
                &cfg_snap,
                self.flyout_hwnd,
                WM_CMD_MEDIA_READY,
                WM_CMD_BATTERY_READY,
            )),
            FlyoutKind::Mixer => {
                let mut st = MixerState::open_fresh(&cfg_snap);
                st.set_work_area_height(target_work.bottom - target_work.top);
                st.prewarm_icons(&mut self.renderer);
                ActiveFlyout::Mixer(st)
            }
            FlyoutKind::Displays => ActiveFlyout::Displays(DisplaysState::open_fresh(
                &cfg_snap,
                self.flyout_hwnd,
                WM_CMD_DISPLAYS_READY,
            )),
            FlyoutKind::Clock => ActiveFlyout::Clock(ClockState::new()),
            FlyoutKind::Network => ActiveFlyout::Network(NetworkState::refresh_new()),
            FlyoutKind::TrayOverflow => {
                let st = TrayOverflowState::refresh_new();
                st.prewarm_icons(&mut self.renderer);
                ActiveFlyout::TrayOverflow(st)
            }
            FlyoutKind::StartMenu => {
                let cfg_snap = self.cfg();
                let st = StartMenuState::open_fresh(&self.search_index, &cfg_snap);
                st.prewarm_icons(&mut self.renderer);
                ActiveFlyout::StartMenu(st)
            }
            FlyoutKind::Language => ActiveFlyout::Language(LanguageState::refresh_new(self.prev_foreground, ru)),
        };

        self.layout_active(ax, ay);
        self.prepare_instant_active_bg(kind == FlyoutKind::StartMenu);
        self.active_bg_gen = self.active_bg_gen.wrapping_add(1);
        self.request_backdrop(SLOT_FLYOUT, true);
        if kind != FlyoutKind::StartMenu {
            self.try_await_initial_backdrop(Duration::from_millis(28));
        }
        self.anim_start = Some(Instant::now());
        self.last_open_tick = Some(Instant::now());
        self.last_live_bg = Instant::now();
        self.idle_since = None;
        self.idle_trimmed = false;
        self.flyout_tracking_mouse = false;
        self.shared.flyout_visible.store(true, Ordering::Release);
        self.shared.flyout_captured.store(false, Ordering::Release);

        // Render complete frame once at alpha=1, offset=+16px so DWM caches surface, then animate at 240Hz via pos+alpha only.
        self.redraw_active(1, 16);
        let wants_focus = matches!(kind, FlyoutKind::StartMenu | FlyoutKind::Language);
        self.focus_retry_pending = wants_focus;

        ops.hide_explorer_tooltips_pid = self.shared.explorer_pid.load(Ordering::Acquire);
        ops.show_flyout = Some((self.flyout_hwnd, self.active_rect, wants_focus));
        if wants_focus {
            ops.focus_hwnd = Some(self.flyout_hwnd);
        }
        let cx = self.active_rect.left + (self.active_rect.right - self.active_rect.left) / 2;
        let cy = self.active_rect.top + (self.active_rect.bottom - self.active_rect.top) / 2;
        let target_tray = win32_api::find_taskbar_for_point(cx, cy);
        self.promoted_taskbar = target_tray;
        self.promoted_tray_was_topmost = target_tray.is_some_and(win32_api::is_window_topmost);
        self.last_tray_guard = None;
        if let Some(tray) = target_tray {
            let fs_hwnds = win32_api::find_fullscreen_windows_on_monitor(tray);
            for &h in &fs_hwnds {
                if !self.unmarked_fullscreen.contains(&h) {
                    self.unmarked_fullscreen.push(h);
                }
            }
            if kind == FlyoutKind::StartMenu || !fs_hwnds.is_empty() {
                ops.unmark_fullscreen = fs_hwnds;
                ops.promote_taskbar = Some(tray);
            }
        }
        ops.notify_engine = true;
        if matches!(
            kind,
            FlyoutKind::Clock
                | FlyoutKind::Network
                | FlyoutKind::Volume
                | FlyoutKind::Mixer
                | FlyoutKind::Displays
                | FlyoutKind::TrayOverflow
        ) {
            ops.start_live_timer = Some(self.flyout_hwnd);
        } else {
            ops.stop_live_timer = Some(self.flyout_hwnd);
        }
        self.sync_caret_timer(&mut ops);
        ops
    }

    fn dispatch_context_menu_action(&mut self, action: ContextMenuAction) -> DeferredWinOps {
        match action {
            ContextMenuAction::OpenVolumeMixer => self.open_flyout(FlyoutKind::Mixer),
            ContextMenuAction::OpenDisplaysFlyout => self.open_flyout(FlyoutKind::Displays),
            ContextMenuAction::ToggleDisplaysLink => {
                let cfg = self.cfg();
                persist_displays_prefs(
                    &self.shared,
                    !cfg.displays_link_all,
                    cfg.night_light_enabled,
                    cfg.night_light_warmth,
                );
                self.close_flyout()
            }
            ContextMenuAction::ToggleNightLight => {
                let cfg = self.cfg();
                let next_on = !cfg.night_light_enabled;
                let _ = brightness::apply_night_light_preserving_software(
                    next_on,
                    cfg.night_light_warmth,
                    cfg.night_light_brightness,
                );
                persist_displays_prefs(
                    &self.shared,
                    cfg.displays_link_all,
                    next_on,
                    cfg.night_light_warmth,
                );
                self.close_flyout()
            }
            other => {
                let mut close_ops = self.close_flyout();
                close_ops.context_action = Some(other);
                self.shared.request_rects_refresh();
                close_ops
            }
        }
    }

    fn open_context_menu_state(&mut self, menu: ContextMenuState, ax: i32, ay: i32) -> DeferredWinOps {
        let mut ops = DeferredWinOps::default();
        self.shared.context_menu_gen.fetch_add(1, Ordering::AcqRel);
        ops.hide_preview = self.close_preview().hide_preview;
        menu.prewarm_icons(&mut self.renderer);
        self.shared.anchor_x.store(ax, Ordering::Release);
        self.shared.anchor_y.store(ay, Ordering::Release);
        self.active = ActiveFlyout::ContextMenu(menu);
        self.layout_active(ax, ay);
        self.prepare_instant_active_bg(false);
        self.active_bg_gen = self.active_bg_gen.wrapping_add(1);
        self.request_backdrop(SLOT_FLYOUT, true);
        self.try_await_initial_backdrop(Duration::from_millis(28));
        self.anim_start = Some(Instant::now());
        self.last_open_tick = Some(Instant::now());
        self.last_live_bg = Instant::now();
        self.idle_since = None;
        self.idle_trimmed = false;
        self.flyout_tracking_mouse = false;
        self.shared.flyout_visible.store(true, Ordering::Release);
        self.shared.flyout_captured.store(false, Ordering::Release);
        self.redraw_active(1, 16);
        self.focus_retry_pending = true;

        ops.hide_explorer_tooltips_pid = self.shared.explorer_pid.load(Ordering::Acquire);
        ops.show_flyout = Some((self.flyout_hwnd, self.active_rect, true));
        ops.focus_hwnd = Some(self.flyout_hwnd);
        ops.stop_live_timer = Some(self.flyout_hwnd);
        self.sync_caret_timer(&mut ops);
        ops
    }

    fn handle_context_menu_request(&mut self, req: ContextMenuRequest) -> DeferredWinOps {
        let ru = self.cfg().ui_lang == "ru";
        match req {
            ContextMenuRequest::EmptyTaskbar { sx, sy } => {
                let menu = context_menu::build_taskbar_menu(ru, &self.renderer);
                self.open_context_menu_state(menu, sx, sy)
            }
            ContextMenuRequest::Network { sx, sy } => {
                let menu = context_menu::build_network_menu(ru, &self.renderer);
                self.open_context_menu_state(menu, sx, sy)
            }
            ContextMenuRequest::Volume { sx, sy } => {
                let custom_mixer = self.cfg().flyout_mixer;
                let menu = context_menu::build_volume_menu(ru, custom_mixer, &self.renderer);
                self.open_context_menu_state(menu, sx, sy)
            }
            ContextMenuRequest::Displays { sx, sy } => {
                let cfg = self.cfg();
                let menu = context_menu::build_displays_menu(
                    ru,
                    cfg.displays_link_all,
                    cfg.night_light_enabled,
                    &self.renderer,
                );
                self.open_context_menu_state(menu, sx, sy)
            }
            ContextMenuRequest::Language { sx, sy } => {
                let menu = context_menu::build_language_menu(ru, &self.renderer);
                self.open_context_menu_state(menu, sx, sy)
            }
            ContextMenuRequest::Clock { sx, sy } => {
                let menu = context_menu::build_clock_menu(ru, &self.renderer);
                self.open_context_menu_state(menu, sx, sy)
            }
            ContextMenuRequest::TrayIcon { src_x, src_y, sx, sy } => {
                if let Some(info) = tray_overflow::read_visible_tray_icon_at(src_x, src_y) {
                    match classify_tray_tooltip(&info.tooltip) {
                        Some(FlyoutKind::Network) => {
                            let menu = context_menu::build_network_menu(ru, &self.renderer);
                            return self.open_context_menu_state(menu, sx, sy);
                        }
                        Some(FlyoutKind::Volume) => {
                            let custom_mixer = self.cfg().flyout_mixer;
                            let menu = context_menu::build_volume_menu(ru, custom_mixer, &self.renderer);
                            return self.open_context_menu_state(menu, sx, sy);
                        }
                        _ => {}
                    }
                    let tip_low = info.tooltip.to_lowercase();
                    if info.uid == 2
                        && (tip_low.contains("экраны и яркость") || tip_low.contains("displays & brightness"))
                    {
                        let cfg = self.cfg();
                        let menu = context_menu::build_displays_menu(
                            ru,
                            cfg.displays_link_all,
                            cfg.night_light_enabled,
                            &self.renderer,
                        );
                        return self.open_context_menu_state(menu, sx, sy);
                    }
                    let shift = unsafe { GetAsyncKeyState(i32::from(VK_SHIFT.0)) < 0 };
                    if !shift {
                        let mut ops = self.close_flyout();
                        ops.hide_preview = self.close_preview().hide_preview;
                        ops.context_action = Some(ContextMenuAction::NativeTrayMenu {
                            owner_hwnd: info.owner_hwnd.0 as isize,
                            uid: info.uid,
                            callback_msg: info.callback_msg,
                            version: info.version,
                            sx,
                            sy,
                        });
                        return ops;
                    }
                    let title = if !info.tooltip.is_empty() {
                        info.tooltip.lines().next().unwrap_or("").trim().to_string()
                    } else {
                        std::path::Path::new(&info.exe_path)
                            .file_stem()
                            .and_then(|s| s.to_str())
                            .unwrap_or("")
                            .to_string()
                    };
                    let menu = context_menu::build_tray_icon_menu(
                        &title,
                        info.owner_hwnd.0 as isize,
                        info.uid,
                        info.callback_msg,
                        info.version,
                        info.exe_path,
                        false,
                        sx,
                        sy,
                        ru,
                        &self.renderer,
                    );
                    self.open_context_menu_state(menu, sx, sy)
                } else {
                    let menu = context_menu::build_taskbar_menu(ru, &self.renderer);
                    self.open_context_menu_state(menu, sx, sy)
                }
            }
            ContextMenuRequest::OverflowIcon {
                title,
                owner_hwnd,
                uid,
                callback_msg,
                version,
                exe_path,
                sx,
                sy,
            } => {
                let shift = unsafe { GetAsyncKeyState(i32::from(VK_SHIFT.0)) < 0 };
                if !shift {
                    let mut ops = self.close_flyout();
                    ops.hide_preview = self.close_preview().hide_preview;
                    ops.context_action = Some(ContextMenuAction::NativeTrayMenu {
                        owner_hwnd,
                        uid,
                        callback_msg,
                        version,
                        sx,
                        sy,
                    });
                    return ops;
                }
                let clean_title = title.lines().next().unwrap_or("").trim();
                let menu = context_menu::build_tray_icon_menu(
                    clean_title,
                    owner_hwnd,
                    uid,
                    callback_msg,
                    version,
                    exe_path,
                    true,
                    sx,
                    sy,
                    ru,
                    &self.renderer,
                );
                self.open_context_menu_state(menu, sx, sy)
            }
            ContextMenuRequest::HiddenWindow {
                hwnd,
                title,
                total_hidden,
                sx,
                sy,
            } => {
                let menu = context_menu::build_hidden_window_menu(
                    hwnd,
                    &title,
                    total_hidden,
                    ru,
                    &self.renderer,
                );
                self.open_context_menu_state(menu, sx, sy)
            }
            ContextMenuRequest::AppButton { label, sx, sy } => {
                let menu_gen = self.shared.context_menu_gen.fetch_add(1, Ordering::AcqRel) + 1;
                let shared = Arc::clone(&self.shared);
                let hwnd_raw = self.flyout_hwnd.0 as isize;
                thread::spawn(move || {
                    let clean_name = previews::normalize_taskbar_button_label(&label);
                    let wins = previews::find_windows_for_taskbar_button(&label);
                    let running_hwnds: Vec<isize> = wins.iter().map(|w| w.hwnd.0 as isize).collect();
                    let first_hwnd = wins.first().map(|w| w.hwnd);
                    let exe_path = wins.first().map(|w| w.exe_path.clone()).unwrap_or_default();
                    let jl = jump_list::load_jump_list(&clean_name, &exe_path, first_hwnd, ru);
                    if shared.context_menu_gen.load(Ordering::Acquire) != menu_gen {
                        return;
                    }
                    if let Ok(mut g) = shared.ready_jump_list.lock() {
                        *g = Some(ReadyJumpListMenu {
                            generation: menu_gen,
                            sx,
                            sy,
                            jl,
                            running_hwnds,
                        });
                    }
                    let fhwnd = HWND(hwnd_raw as *mut c_void);
                    if !fhwnd.is_invalid() {
                        unsafe {
                            let _ = PostMessageW(
                                Some(fhwnd),
                                WM_CMD_CONTEXT_MENU_READY,
                                WPARAM(menu_gen as usize),
                                LPARAM(0),
                            );
                        }
                    }
                });
                DeferredWinOps::default()
            }
        }
    }

    fn apply_ready_jump_list(&mut self, expected_gen: u64) -> DeferredWinOps {
        let ready = self
            .shared
            .ready_jump_list
            .lock()
            .ok()
            .and_then(|mut g| g.take());
        let Some(ready) = ready else {
            return DeferredWinOps::default();
        };
        if ready.generation != expected_gen
            || ready.generation != self.shared.context_menu_gen.load(Ordering::Acquire)
        {
            return DeferredWinOps::default();
        }
        let cfg = self.cfg();
        let ru = cfg.ui_lang == "ru";
        let menu = context_menu::build_app_jump_list_menu(
            ready.jl,
            ready.running_hwnds,
            &cfg.minimize_to_tray_mode,
            cfg.window_actions_enabled && !cfg.paused,
            ru,
            &self.renderer,
        );
        self.open_context_menu_state(menu, ready.sx, ready.sy)
    }

    fn handle_live_tray_click(&mut self, expected: FlyoutKind) -> DeferredWinOps {
        let ax = self.shared.anchor_x.load(Ordering::Acquire);
        let ay = self.shared.anchor_y.load(Ordering::Acquire);
        if let Some(info) = tray_overflow::read_visible_tray_icon_at(ax, ay) {
            if let Some(live_kind @ (FlyoutKind::Volume | FlyoutKind::Network)) =
                classify_tray_tooltip(&info.tooltip)
            {
                if is_kind_enabled(&self.shared, live_kind) {
                    return self.open_flyout(live_kind);
                }
            } else if !info.tooltip.is_empty() || info.callback_msg != 0 {
                // Slot shifted (e.g. Task Manager now occupies Network's old slot): refresh cache & pass click natively.
                self.shared.request_rects_refresh();
                let ops = self.close_flyout();
                tray_overflow::dispatch_tray_icon_raw(
                    info.owner_hwnd,
                    info.uid,
                    info.callback_msg,
                    info.version,
                    ax,
                    ay,
                    false,
                    false,
                );
                return ops;
            }
        } else {
            self.shared.request_rects_refresh();
        }
        if is_kind_enabled(&self.shared, expected) {
            self.open_flyout(expected)
        } else {
            DeferredWinOps::default()
        }
    }

    fn sync_caret_timer(&mut self, ops: &mut DeferredWinOps) {
        let want = matches!(&self.active, ActiveFlyout::StartMenu(s) if s.wants_caret_timer())
            || matches!(&self.active, ActiveFlyout::Clock(s) if s.wants_caret_timer())
            || matches!(&self.active, ActiveFlyout::Volume(s) if s.wants_caret_timer())
            || matches!(&self.active, ActiveFlyout::Mixer(s) if s.wants_caret_timer());
        if want && !self.caret_timer_active {
            self.caret_timer_active = true;
            ops.start_caret_timer = Some(self.flyout_hwnd);
        } else if !want && self.caret_timer_active {
            self.caret_timer_active = false;
            ops.stop_caret_timer = Some(self.flyout_hwnd);
        }
    }

    fn next_highres_wait_ms(&self) -> Option<i64> {
        if self.anim_start.is_some() || self.preview_anim_start.is_some() {
            return Some(4); // ~250Hz for crisp entrance animations
        }
        if matches!(&self.active, ActiveFlyout::StartMenu(s) if s.middle_scroll_dir().is_some()) {
            return Some(6); // ~144-166Hz smooth middle-mouse autoscroll
        }
        if matches!(&self.active, ActiveFlyout::StartMenu(s) if s.is_scrolling())
            || matches!(&self.active, ActiveFlyout::Volume(v) if v.is_animating())
            || matches!(&self.active, ActiveFlyout::Mixer(m) if m.is_animating())
        {
            return Some(8); // ~125Hz frame-paced layered scroll & smooth dropdown resize
        }
        if matches!(&self.active, ActiveFlyout::Mixer(m) if m.is_meter_active())
            || matches!(&self.active, ActiveFlyout::Volume(v) if v.mic.is_meter_active())
        {
            return Some(16); // ~60 FPS silky-smooth live voice/audio meters while active
        }
        if matches!(&self.active, ActiveFlyout::Mixer(_))
            || matches!(&self.active, ActiveFlyout::Volume(v) if v.mic.available)
        {
            return Some(33); // ~30 FPS idle meter polling only while volume/mixer is open
        }
        if !matches!(self.active, ActiveFlyout::None) {
            return Some(50); // ~20 FPS async Liquid Glass backdrop updates while open
        }
        if self.shared.preview_visible.load(Ordering::Acquire) {
            return Some(50);
        }
        None
    }

    fn guard_promoted_taskbar(&mut self, ops: &mut DeferredWinOps) {
        if matches!(self.active, ActiveFlyout::None) {
            return;
        }
        let Some(tray) = self.promoted_taskbar else {
            return;
        };
        if !win32_api::is_valid_window(tray)
            || self.last_tray_guard.is_some_and(|t| t.elapsed() < Duration::from_millis(40))
        {
            return;
        }
        let is_topmost = win32_api::is_window_topmost(tray);
        let occluded_by_prev = !self.prev_foreground.is_invalid()
            && win32_api::is_valid_window(self.prev_foreground)
            && win32_api::is_above_in_zorder(self.prev_foreground, tray);
        if is_topmost && !occluded_by_prev {
            if !self.promoted_tray_was_topmost {
                self.promoted_tray_was_topmost = true;
                ops.notify_engine = true;
            }
            return;
        }
        self.promoted_tray_was_topmost = false;
        self.last_tray_guard = Some(Instant::now());
        let fs_hwnds = win32_api::find_fullscreen_windows_on_monitor(tray);
        for &h in &fs_hwnds {
            if !self.unmarked_fullscreen.contains(&h) {
                self.unmarked_fullscreen.push(h);
            }
        }
        ops.unmark_fullscreen = fs_hwnds;
        ops.reassert_taskbar = Some((tray, self.flyout_hwnd));
        ops.notify_engine = true;
    }

    fn tick_highres(&mut self) -> DeferredWinOps {
        let mut ops = DeferredWinOps::default();
        self.guard_promoted_taskbar(&mut ops);
        if let Some(start) = self.anim_start {
            let t = (start.elapsed().as_secs_f32() / ANIM_DURATION_SECS).clamp(0.0, 1.0);
            let ease = 1.0 - (1.0 - t).powi(4);
            let alpha = (255.0 * ease).round().clamp(1.0, 255.0) as u8;
            let slide = ((1.0 - ease) * 16.0).round() as i32;
            self.renderer.present_pos_alpha(
                self.flyout_hwnd,
                self.active_rect.left,
                self.active_rect.top + slide,
                alpha,
            );
            if self.focus_retry_pending
                && self.last_open_tick.is_none_or(|t| t.elapsed() >= Duration::from_millis(55))
            {
                self.focus_retry_pending = false;
                if unsafe { GetForegroundWindow() } != self.flyout_hwnd {
                    ops.focus_hwnd = Some(self.flyout_hwnd);
                }
            }
            if t >= 1.0 {
                self.anim_start = None;
                self.last_live_bg = Instant::now();
                // Final crisp redraw clears any stale hover that moved during the 170ms open slide.
                self.redraw_active(255, 0);
                if self.focus_retry_pending {
                    self.focus_retry_pending = false;
                    if unsafe { GetForegroundWindow() } != self.flyout_hwnd {
                        ops.focus_hwnd = Some(self.flyout_hwnd);
                    }
                }
            }
            return ops;
        }

        if let Some(start) = self.preview_anim_start {
            let rect = self.preview.window_rect;
            let t = (start.elapsed().as_secs_f32() / PREVIEW_ANIM_SECS).clamp(0.0, 1.0);
            let ease = 1.0 - (1.0 - t).powi(4);
            let alpha = (255.0 * ease).round().clamp(1.0, 255.0) as u8;
            let slide = ((1.0 - ease) * 10.0).round() as i32;
            self.renderer.present_pos_alpha(self.preview_hwnd, rect.left, rect.top + slide, alpha);
            self.preview.set_thumbnails_opacity(alpha);
            if t >= 1.0 {
                self.preview_anim_start = None;
                self.last_live_bg = Instant::now();
                self.redraw_preview(255, 0);
                self.preview.set_thumbnails_opacity(255);
            }
            return ops;
        }

        // During Start Menu scroll / scrollbar drag / middle-mouse scroll, skip backdrop capture for locked 240Hz smoothness.
        if let ActiveFlyout::StartMenu(s) = &mut self.active
            && s.is_scrolling()
        {
            if s.tick_scroll() {
                self.redraw_active(255, 0);
            }
            return ops;
        }
        if matches!(self.active, ActiveFlyout::Volume(_)) {
            let cfg_snap = self.cfg();
            let mut anim_changed = false;
            let mut anim_finished = false;
            let mut meter_changed = false;
            if let ActiveFlyout::Volume(v) = &mut self.active {
                let (ac, af) = v.tick_anim();
                anim_changed = ac;
                anim_finished = af;
                v.poll_pending_chime();
                meter_changed = v.tick_meters(&cfg_snap);
            }
            if anim_changed {
                self.relayout_and_redraw_active_smooth(anim_finished);
                return ops;
            }
            if meter_changed {
                self.redraw_active(255, 0);
            }
        }
        if matches!(self.active, ActiveFlyout::Mixer(_)) {
            let mut anim_changed = false;
            let mut anim_finished = false;
            let mut meter_changed = false;
            if let ActiveFlyout::Mixer(m) = &mut self.active {
                let (ac, af) = m.tick_anim();
                anim_changed = ac;
                anim_finished = af;
                m.poll_pending_chime();
                meter_changed = m.tick_meters();
            }
            if anim_changed {
                self.relayout_and_redraw_active_smooth(anim_finished);
                return ops;
            }
            if meter_changed {
                self.redraw_active(255, 0);
            }
        }

        if self.last_live_bg.elapsed() < LIVE_BG_INTERVAL {
            return ops;
        }
        self.last_live_bg = Instant::now();

        if !matches!(self.active, ActiveFlyout::None) {
            self.request_backdrop(SLOT_FLYOUT, false);
        }
        if self.shared.preview_visible.load(Ordering::Acquire) && self.preview.has_content() {
            self.request_backdrop(SLOT_PREVIEW, false);
        }
        ops
    }

    fn layout_active(&mut self, ax: i32, ay: i32) {
        let cfg_snap = self.cfg();
        let (w, h) = match &self.active {
            ActiveFlyout::Volume(s) => s.desired_size(&cfg_snap),
            ActiveFlyout::Mixer(s) => s.desired_size(),
            ActiveFlyout::Displays(s) => s.desired_size(&cfg_snap),
            ActiveFlyout::Clock(s) => s.desired_size(),
            ActiveFlyout::Network(s) => s.desired_size(),
            ActiveFlyout::TrayOverflow(s) => s.desired_size(),
            ActiveFlyout::StartMenu(s) => s.desired_size(),
            ActiveFlyout::Language(s) => s.desired_size(),
            ActiveFlyout::ContextMenu(s) => s.desired_size(),
            ActiveFlyout::None => return,
        };
        let work = monitor_work_area(ax, ay);
        let (x, y) = if matches!(self.active, ActiveFlyout::ContextMenu(_)) {
            let x = if ax + w + 8 <= work.right {
                ax.max(work.left + 8)
            } else {
                (ax - w).clamp(work.left + 8, (work.right - w - 8).max(work.left + 8))
            };
            let y = if ay - h - 6 >= work.top + 8 {
                (ay - h - 6).min((work.bottom - h - 8).max(work.top + 8))
            } else {
                (ay + 6).clamp(work.top + 8, (work.bottom - h - 8).max(work.top + 8))
            };
            (x, y)
        } else {
            let is_start = matches!(self.active, ActiveFlyout::StartMenu(_));
            let x = if is_start && ax < work.left + 120 {
                work.left + 12
            } else {
                (ax - w / 2).clamp(work.left + 10, (work.right - w - 10).max(work.left + 10))
            };
            let y = (work.bottom - h - 10).max(work.top + 10);
            (x, y)
        };
        self.active_rect = RECT {
            left: x,
            top: y,
            right: x + w,
            bottom: y + h,
        };
        self.shared.active_l.store(self.active_rect.left, Ordering::Release);
        self.shared.active_t.store(self.active_rect.top, Ordering::Release);
        self.shared.active_r.store(self.active_rect.right, Ordering::Release);
        self.shared.active_b.store(self.active_rect.bottom, Ordering::Release);
    }

    fn prepare_instant_active_bg(&mut self, is_start: bool) {
        let cfg = self.cfg();
        let sig = liquid_glass::flyout_cfg_sig(&cfg, cfg.flyout_rounding);
        let w = (self.active_rect.right - self.active_rect.left).max(1) as usize;
        let h = (self.active_rect.bottom - self.active_rect.top).max(1) as usize;
        let expected_len = w * h * 4;
        let live_luma = liquid_glass::sample_screen_luma(self.active_rect);
        let luma_matches = |cached_luma: f32| match live_luma {
            Some(cur) => (cur > 145.0) == (cached_luma > 145.0) && (cur - cached_luma).abs() < 45.0,
            None => true,
        };
        if self.active_bg_rect == self.active_rect
            && self.active_bg_cfg_sig == sig
            && self.active_bg.len() == expected_len
            && luma_matches(self.active_bg_luma)
        {
            return;
        }
        if is_start
            && let Some((rc, s, buf, luma)) = self.cached_start_bg.take()
        {
            if rc == self.active_rect && s == sig && buf.len() == expected_len && luma_matches(luma) {
                let old = std::mem::replace(&mut self.active_bg, buf);
                self.shared.backdrop.return_buffer(SLOT_FLYOUT, old);
                self.active_bg_rect = rc;
                self.active_bg_cfg_sig = s;
                self.active_bg_luma = luma;
                return;
            }
            self.shared.backdrop.return_buffer(SLOT_FLYOUT, buf);
        }
        self.active_bg_luma = liquid_glass::render_instant_flyout_fallback(
            self.active_rect,
            &cfg,
            cfg.flyout_rounding,
            &mut self.active_bg,
        );
        self.active_bg_rect = self.active_rect;
        self.active_bg_cfg_sig = sig;
    }

    fn preview_radius(&self, cfg: &Config) -> i32 {
        if self.preview.is_tooltip_only() {
            cfg.flyout_rounding.min(12)
        } else {
            cfg.flyout_rounding
        }
    }

    fn request_backdrop(&self, slot: usize, force: bool) {
        let cfg = self.cfg();
        let (generation, rect, exclude_hwnd, radius) = if slot == SLOT_FLYOUT {
            (
                self.active_bg_gen,
                self.active_rect,
                self.flyout_hwnd.0 as isize,
                cfg.flyout_rounding,
            )
        } else {
            (
                self.preview_bg_gen,
                self.preview.window_rect,
                self.preview_hwnd.0 as isize,
                self.preview_radius(&cfg),
            )
        };
        if rect.right <= rect.left || rect.bottom <= rect.top {
            return;
        }
        self.shared.backdrop.submit(
            slot,
            BackdropRequest {
                generation,
                rect,
                exclude_hwnd,
                radius,
                cfg,
                force,
            },
        );
    }

    fn apply_ready_backdrop(&mut self, slot: usize) {
        let Some(res) = self.shared.backdrop.take_ready(slot) else {
            return;
        };
        if slot == SLOT_FLYOUT {
            if res.generation != self.active_bg_gen
                || res.rect != self.active_rect
                || matches!(self.active, ActiveFlyout::None)
            {
                self.shared.backdrop.return_buffer(SLOT_FLYOUT, res.bg_buf);
                return;
            }
            let old = std::mem::replace(&mut self.active_bg, res.bg_buf);
            self.shared.backdrop.return_buffer(SLOT_FLYOUT, old);
            self.active_bg_rect = res.rect;
            self.active_bg_cfg_sig = res.cfg_sig;
            self.active_bg_luma = res.luma;
            if let Some(start) = self.anim_start {
                let t = (start.elapsed().as_secs_f32() / ANIM_DURATION_SECS).clamp(0.0, 1.0);
                let ease = 1.0 - (1.0 - t).powi(4);
                let alpha = (255.0 * ease).round().clamp(1.0, 255.0) as u8;
                let slide = ((1.0 - ease) * 16.0).round() as i32;
                self.redraw_active(alpha, slide);
            } else {
                self.redraw_active(255, 0);
            }
        } else if slot == SLOT_PREVIEW {
            if res.generation != self.preview_bg_gen
                || res.rect != self.preview.window_rect
                || !self.shared.preview_visible.load(Ordering::Acquire)
                || !self.preview.has_content()
            {
                self.shared.backdrop.return_buffer(SLOT_PREVIEW, res.bg_buf);
                return;
            }
            let old = std::mem::replace(&mut self.preview_bg, res.bg_buf);
            self.shared.backdrop.return_buffer(SLOT_PREVIEW, old);
            self.preview_bg_rect = res.rect;
            self.preview_bg_cfg_sig = res.cfg_sig;
            self.preview_bg_luma = res.luma;
            if let Some(start) = self.preview_anim_start {
                let t = (start.elapsed().as_secs_f32() / PREVIEW_ANIM_SECS).clamp(0.0, 1.0);
                let ease = 1.0 - (1.0 - t).powi(4);
                let alpha = (255.0 * ease).round().clamp(1.0, 255.0) as u8;
                let slide = ((1.0 - ease) * 10.0).round() as i32;
                self.redraw_preview(alpha, slide);
            } else {
                self.redraw_preview(255, 0);
            }
        }
    }

    fn redraw_active(&mut self, alpha: u8, slide_y: i32) {
        let w = self.active_rect.right - self.active_rect.left;
        let h = self.active_rect.bottom - self.active_rect.top;
        if w <= 0 || h <= 0 || matches!(self.active, ActiveFlyout::None) {
            return;
        }
        let cfg = self.cfg();
        self.renderer.set_backdrop_luma(self.active_bg_luma);
        if !self.renderer.begin_frame(w, h, &self.active_bg) {
            return;
        }
        match &self.active {
            ActiveFlyout::Volume(s) => s.render(&mut self.renderer, &cfg, w, h),
            ActiveFlyout::Mixer(s) => s.render(&mut self.renderer, &cfg, w, h),
            ActiveFlyout::Displays(s) => s.render(&mut self.renderer, &cfg, w, h),
            ActiveFlyout::Clock(s) => s.render(&mut self.renderer, &cfg, w, h),
            ActiveFlyout::Network(s) => s.render(&mut self.renderer, &cfg, w, h),
            ActiveFlyout::TrayOverflow(s) => s.render(&mut self.renderer, &cfg, w, h),
            ActiveFlyout::StartMenu(s) => s.render(&mut self.renderer, &cfg, w, h),
            ActiveFlyout::Language(s) => s.render(&mut self.renderer, &cfg, w, h),
            ActiveFlyout::ContextMenu(s) => s.render(&mut self.renderer, &cfg, w, h),
            ActiveFlyout::None => {}
        }
        self.renderer
            .end_and_present(self.flyout_hwnd, self.active_rect.left, self.active_rect.top + slide_y, alpha);
    }

    fn close_flyout(&mut self) -> DeferredWinOps {
        let mut ops = DeferredWinOps::default();
        self.shared.context_menu_gen.fetch_add(1, Ordering::AcqRel);
        if matches!(self.active, ActiveFlyout::None) {
            return ops;
        }
        let prev_kind = self.active.kind();
        if prev_kind == Some(FlyoutKind::StartMenu)
            && self.active_bg_rect == self.active_rect
            && !self.active_bg.is_empty()
        {
            let buf = std::mem::take(&mut self.active_bg);
            if let Some((_, _, old, _)) = self.cached_start_bg.replace((
                self.active_bg_rect,
                self.active_bg_cfg_sig,
                buf,
                self.active_bg_luma,
            )) {
                self.shared.backdrop.return_buffer(SLOT_FLYOUT, old);
            }
            self.active_bg_rect = RECT::default();
        }
        self.active_bg_gen = self.active_bg_gen.wrapping_add(1);
        if let Some(k) = prev_kind {
            let cx = self.active_rect.left + (self.active_rect.right - self.active_rect.left) / 2;
            let cy = self.active_rect.top + (self.active_rect.bottom - self.active_rect.top) / 2;
            self.last_closed = Some((k, monitor_work_area(cx, cy), Instant::now()));
        }
        self.active = ActiveFlyout::None;
        self.anim_start = None;
        self.focus_retry_pending = false;
        self.caret_timer_active = false;
        self.promoted_taskbar = None;
        self.promoted_tray_was_topmost = false;
        self.flyout_tracking_mouse = false;
        if !self.shared.preview_visible.load(Ordering::Acquire) {
            self.idle_since = Some(Instant::now());
            self.idle_trimmed = false;
        }
        ops.remark_fullscreen = std::mem::take(&mut self.unmarked_fullscreen);
        self.shared.flyout_visible.store(false, Ordering::Release);
        self.shared.flyout_captured.store(false, Ordering::Release);
        ops.stop_live_timer = Some(self.flyout_hwnd);
        ops.stop_caret_timer = Some(self.flyout_hwnd);
        ops.release_capture = true;
        ops.hide_flyout = Some(self.flyout_hwnd);
        ops.notify_engine = true;
        ops
    }

    fn present_staged_preview(&mut self, rect: RECT, old_handles: Vec<isize>, was_visible: bool) -> DeferredWinOps {
        let mut ops = DeferredWinOps::default();
        self.idle_since = None;
        self.idle_trimmed = false;
        self.preview_tracking_mouse = false;
        let cfg = self.cfg();
        let radius = self.preview_radius(&cfg);
        let sig = liquid_glass::flyout_cfg_sig(&cfg, radius);
        let expected_len = ((rect.right - rect.left).max(1) as usize)
            * ((rect.bottom - rect.top).max(1) as usize)
            * 4;
        let live_luma = liquid_glass::sample_screen_luma(rect);
        let preview_luma_ok = match live_luma {
            Some(cur) => {
                (cur > 145.0) == (self.preview_bg_luma > 145.0)
                    && (cur - self.preview_bg_luma).abs() < 45.0
            }
            None => true,
        };
        if self.preview_bg_rect != rect
            || self.preview_bg_cfg_sig != sig
            || self.preview_bg.len() != expected_len
            || !preview_luma_ok
        {
            self.preview_bg_luma = liquid_glass::render_instant_flyout_fallback(
                rect,
                &cfg,
                radius,
                &mut self.preview_bg,
            );
            self.preview_bg_rect = rect;
            self.preview_bg_cfg_sig = sig;
        }
        self.preview_bg_gen = self.preview_bg_gen.wrapping_add(1);
        self.request_backdrop(SLOT_PREVIEW, true);
        self.shared.preview_l.store(rect.left, Ordering::Release);
        self.shared.preview_t.store(rect.top, Ordering::Release);
        self.shared.preview_r.store(rect.right, Ordering::Release);
        self.shared.preview_b.store(rect.bottom, Ordering::Release);
        self.shared.preview_visible.store(true, Ordering::Release);
        self.preview_leave_since = None;
        self.last_preview_switch = Some(Instant::now());
        ops.hide_explorer_tooltips_pid = self.shared.explorer_pid.load(Ordering::Acquire);

        // Zero-flash staging: UpdateLayeredWindow resizes & paints host surface BEFORE thumbnails become visible.
        if was_visible {
            self.preview_anim_start = None;
            self.redraw_preview(255, 0);
            self.preview.commit_thumbnails(255);
            PreviewState::unregister_handles(old_handles);
            ops.show_preview = Some((self.preview_hwnd, rect, 0));
        } else {
            self.preview_anim_start = Some(Instant::now());
            self.redraw_preview(1, 10);
            self.preview.commit_thumbnails(1);
            PreviewState::unregister_handles(old_handles);
            ops.show_preview = Some((self.preview_hwnd, rect, 10));
        }
        ops
    }

    fn show_preview(&mut self, label: String, anchor_rect: RECT) -> DeferredWinOps {
        let was_visible = self.shared.preview_visible.load(Ordering::Acquire);
        let work = monitor_work_area(anchor_rect.left, anchor_rect.top);
        let cfg = self.cfg();
        let show_actions = cfg.window_actions_enabled && !cfg.paused;
        let (rect_opt, mut old_handles) = self.preview.load_for_group_staged(
            self.preview_hwnd,
            label.clone(),
            anchor_rect,
            work,
            show_actions,
        );
        let rect_opt = rect_opt.or_else(|| {
            let (r2, old2) = self
                .preview
                .load_tooltip_staged(label, anchor_rect, work, &self.renderer);
            old_handles.extend(old2);
            r2
        });
        let Some(rect) = rect_opt else {
            PreviewState::unregister_handles(old_handles);
            return self.close_preview();
        };
        self.present_staged_preview(rect, old_handles, was_visible)
    }

    fn show_rich_tooltip(&mut self, key: String, text: String, anchor_rect: RECT) -> DeferredWinOps {
        let was_visible = self.shared.preview_visible.load(Ordering::Acquire);
        let work = monitor_work_area(anchor_rect.left, anchor_rect.top);
        let (rect_opt, old_handles) = self
            .preview
            .load_rich_tooltip_staged(key, text, anchor_rect, work, &self.renderer);
        let Some(rect) = rect_opt else {
            PreviewState::unregister_handles(old_handles);
            return self.close_preview();
        };
        self.present_staged_preview(rect, old_handles, was_visible)
    }

    fn redraw_preview(&mut self, alpha: u8, slide_y: i32) {
        let rect = self.preview.window_rect;
        let w = rect.right - rect.left;
        let h = rect.bottom - rect.top;
        if w <= 0 || h <= 0 || !self.preview.has_content() {
            return;
        }
        let cfg = self.cfg();
        self.renderer.set_backdrop_luma(self.preview_bg_luma);
        if !self.renderer.begin_frame(w, h, &self.preview_bg) {
            return;
        }
        self.preview.render(&mut self.renderer, &cfg);
        self.renderer.end_and_present(self.preview_hwnd, rect.left, rect.top + slide_y, alpha);
    }

    fn close_preview(&mut self) -> DeferredWinOps {
        let mut ops = DeferredWinOps::default();
        self.preview_bg_gen = self.preview_bg_gen.wrapping_add(1);
        self.preview_pinned_until = None;
        self.preview_click_pinned = false;
        self.preview_anim_start = None;
        self.preview_leave_since = None;
        if !self.shared.preview_visible.swap(false, Ordering::AcqRel) {
            return ops;
        }
        self.last_preview_closed = Some(Instant::now());
        self.preview_tracking_mouse = false;
        self.preview.unregister_all();
        self.preview.items.clear();
        self.preview.tooltip_label = None;
        if matches!(self.active, ActiveFlyout::None) {
            self.idle_since = Some(Instant::now());
            self.idle_trimmed = false;
        }
        ops.hide_preview = Some(self.preview_hwnd);
        ops
    }

    fn close_preview_item(&mut self, idx: usize) -> DeferredWinOps {
        let Some(target_hwnd) = self.preview.items.get(idx).map(|it| it.hwnd) else {
            return DeferredWinOps::default();
        };
        previews::close_target_window(target_hwnd);
        let work = monitor_work_area(self.preview.anchor_rect.left, self.preview.anchor_rect.top);
        let Some(new_rect) = self.preview.remove_item_at(idx, work) else {
            self.shared.last_taskbar_click_ms.store(mono_ms(), Ordering::Release);
            self.shared.request_rects_refresh();
            return self.close_preview();
        };
        let cfg = self.cfg();
        let sig = liquid_glass::flyout_cfg_sig(&cfg, cfg.flyout_rounding);
        self.preview_bg_luma = liquid_glass::render_instant_flyout_fallback(
            new_rect,
            &cfg,
            cfg.flyout_rounding,
            &mut self.preview_bg,
        );
        self.preview_bg_rect = new_rect;
        self.preview_bg_cfg_sig = sig;
        self.preview_bg_gen = self.preview_bg_gen.wrapping_add(1);
        self.request_backdrop(SLOT_PREVIEW, true);
        self.shared.preview_l.store(new_rect.left, Ordering::Release);
        self.shared.preview_t.store(new_rect.top, Ordering::Release);
        self.shared.preview_r.store(new_rect.right, Ordering::Release);
        self.shared.preview_b.store(new_rect.bottom, Ordering::Release);
        self.preview_leave_since = None;
        self.preview_anim_start = None;
        self.redraw_preview(255, 0);
        self.shared.request_rects_refresh();
        DeferredWinOps {
            show_preview: Some((self.preview_hwnd, new_rect, 0)),
            ..DeferredWinOps::default()
        }
    }

    fn toggle_group_preview_at(&mut self, sx: i32, sy: i32) -> DeferredWinOps {
        let mut ops = self.close_flyout();
        let hit = self.shared.rects.try_read().ok().and_then(|r| {
            previews::find_taskbar_button_at(&r.taskbar_buttons, sx, sy)
                .map(|b| (b.label.clone(), b.rect))
        });
        let Some((lbl, rect)) = hit else {
            self.shared.request_rects_refresh();
            return ops;
        };
        let same_group = self.shared.preview_visible.load(Ordering::Acquire)
            && previews::normalize_taskbar_button_label(&self.preview.group_label)
                .eq_ignore_ascii_case(&previews::normalize_taskbar_button_label(&lbl));
        if same_group {
            let c = self.close_preview();
            if c.hide_preview.is_some() {
                ops.hide_preview = c.hide_preview;
            }
            return ops;
        }
        let show_ops = self.show_preview(lbl, rect);
        if show_ops.show_preview.is_some() {
            self.preview_click_pinned = true;
            ops.show_preview = show_ops.show_preview;
            ops.hide_explorer_tooltips_pid = show_ops.hide_explorer_tooltips_pid;
        }
        ops
    }

    fn hit_cached_taskbar_button(&self, pt: POINT) -> Option<(String, RECT)> {
        if !previews::is_point_on_taskbar_surface(pt.x, pt.y) {
            return None;
        }
        let guard = self.shared.rects.try_read().ok()?;
        let btn = previews::find_taskbar_button_at(&guard.taskbar_buttons, pt.x, pt.y)
            .or_else(|| previews::find_any_taskbar_button_at(&guard.taskbar_buttons, pt.x, pt.y))?;
        Some((btn.label.clone(), btn.rect))
    }

    fn schedule_start_search(&mut self) {
        if let ActiveFlyout::StartMenu(s) = &mut self.active {
            let search_gen = s.begin_async_query(&self.search_index);
            if s.search_pending {
                self.search_worker.submit(SearchRequest {
                    generation: search_gen,
                    query: s.input.text.clone(),
                    filter: s.search_filter,
                    sort: s.search_sort,
                    drive_filter: s.drive_filter,
                    limit: SEARCH_RESULTS_LIMIT,
                });
            }
        }
    }

    fn apply_ready_search(&mut self) {
        let Some(payload) = self.search_worker.take_ready() else {
            return;
        };
        if let ActiveFlyout::StartMenu(s) = &mut self.active
            && s.apply_async_results(payload.generation, payload.results, payload.indexed_count)
        {
            let batch: Vec<(String, u32)> = s
                .results
                .iter()
                .take(12)
                .filter(|e| !e.path.is_empty())
                .map(|e| (e.path.clone(), 24))
                .collect();
            if !batch.is_empty() {
                self.renderer.prewarm_icons(batch);
            }
            if self.anim_start.is_none() {
                self.redraw_active(255, 0);
            }
        }
    }

    fn try_await_initial_backdrop(&mut self, timeout: Duration) {
        if let Some(res) = self
            .shared
            .backdrop
            .take_ready_wait(SLOT_FLYOUT, self.active_bg_gen, timeout)
        {
            if res.rect == self.active_rect {
                let old = std::mem::replace(&mut self.active_bg, res.bg_buf);
                self.shared.backdrop.return_buffer(SLOT_FLYOUT, old);
                self.active_bg_rect = res.rect;
                self.active_bg_cfg_sig = res.cfg_sig;
                self.active_bg_luma = res.luma;
            } else {
                self.shared.backdrop.return_buffer(SLOT_FLYOUT, res.bg_buf);
            }
        }
    }

    fn current_anim_alpha_slide(&self) -> (u8, i32) {
        if let Some(start) = self.anim_start {
            let t = (start.elapsed().as_secs_f32() / ANIM_DURATION_SECS).clamp(0.0, 1.0);
            let ease = 1.0 - (1.0 - t).powi(4);
            let alpha = (255.0 * ease).round().clamp(1.0, 255.0) as u8;
            let slide = ((1.0 - ease) * 16.0).round() as i32;
            (alpha, slide)
        } else {
            (255, 0)
        }
    }

    fn relayout_and_redraw_active(&mut self) {
        let ax = self.shared.anchor_x.load(Ordering::Acquire);
        let ay = self.shared.anchor_y.load(Ordering::Acquire);
        self.layout_active(ax, ay);
        self.prepare_instant_active_bg(matches!(self.active, ActiveFlyout::StartMenu(_)));
        self.active_bg_gen = self.active_bg_gen.wrapping_add(1);
        self.request_backdrop(SLOT_FLYOUT, true);
        let (alpha, slide) = self.current_anim_alpha_slide();
        self.redraw_active(alpha, slide);
    }

    /// Lightweight frame-paced resize for smooth 120 FPS dropdown expand/collapse animations:
    /// avoids hammering DWM backdrop capture mid-flight, issuing one crisp refresh on settle.
    fn relayout_and_redraw_active_smooth(&mut self, request_final_backdrop: bool) {
        let ax = self.shared.anchor_x.load(Ordering::Acquire);
        let ay = self.shared.anchor_y.load(Ordering::Acquire);
        self.layout_active(ax, ay);
        self.prepare_instant_active_bg(false);
        if request_final_backdrop {
            self.active_bg_gen = self.active_bg_gen.wrapping_add(1);
            self.request_backdrop(SLOT_FLYOUT, true);
        }
        self.redraw_active(255, 0);
    }

    fn maybe_trim_idle_memory(&mut self) {
        if self.idle_trimmed
            || !matches!(self.active, ActiveFlyout::None)
            || self.shared.preview_visible.load(Ordering::Acquire)
        {
            return;
        }
        let Some(since) = self.idle_since else {
            return;
        };
        if since.elapsed() < IDLE_TRIM_DELAY {
            return;
        }
        self.idle_trimmed = true;
        self.active_bg = Vec::new();
        self.active_bg_rect = RECT::default();
        self.cached_start_bg = None;
        self.preview_bg = Vec::new();
        self.preview_bg_rect = RECT::default();
        self.shared.backdrop.request_trim();
        self.renderer.release_idle_surface();
        self.search_index.release_idle_memory();
    }

    fn maybe_check_due_reminders(&mut self) {
        if self.last_reminder_check.is_some_and(|t| t.elapsed() < REMINDER_CHECK_INTERVAL) {
            return;
        }
        self.last_reminder_check = Some(Instant::now());
        let ru = self.cfg().ui_lang == "ru";
        for (title, body) in clock::check_due_reminders(ru) {
            crate::ipc_tray::show_tray_notification(&title, &body);
        }
    }

    fn resolve_tray_tooltip_at(&self, pt: POINT) -> Option<(String, String, RECT)> {
        let ru = self.cfg().ui_lang == "ru";
        let (src_pt, mirror_offset, mirror_rect) =
            if let Some((sx, sy, mrect)) = crate::tray_mirror::map_mirror_point_to_primary_tray(pt.x, pt.y) {
                (POINT { x: sx, y: sy }, Some((pt.x - sx, pt.y - sy)), Some(mrect))
            } else if previews::is_point_on_taskbar_surface(pt.x, pt.y) {
                (pt, None, None)
            } else {
                return None;
            };

        let translate_anchor = |r: RECT| -> RECT {
            if let Some((dx, dy)) = mirror_offset {
                let mut out = RECT {
                    left: r.left + dx,
                    top: r.top + dy,
                    right: r.right + dx,
                    bottom: r.bottom + dy,
                };
                if let Some(mr) = mirror_rect {
                    out.top = mr.top;
                    out.bottom = mr.bottom;
                }
                out
            } else {
                r
            }
        };

        let guard = self.shared.rects.try_read().ok()?;
        if let Some(&rc) = guard.chevron_rects.iter().find(|&&r| pt_in_rect(src_pt, r)) {
            let txt = if ru {
                "Отображать скрытые значки"
            } else {
                "Show hidden icons"
            };
            return Some(("tray:chevron".into(), txt.into(), translate_anchor(rc)));
        }
        if let Some(&rc) = guard.clock_rects.iter().find(|&&r| pt_in_rect(src_pt, r)) {
            return Some((
                "tray:clock".into(),
                format_localized_clock_tooltip(ru),
                translate_anchor(rc),
            ));
        }
        if let Some(&rc) = guard.language_rects.iter().find(|&&r| pt_in_rect(src_pt, r)) {
            let lang = LanguageState::refresh_new(self.prev_foreground, ru);
            let txt = lang
                .items
                .iter()
                .find(|it| it.active)
                .map(|it| {
                    if it.subtitle.is_empty() {
                        it.name.clone()
                    } else {
                        format!("{}\n{}", it.name, it.subtitle)
                    }
                })
                .unwrap_or_else(|| {
                    if ru { "Язык ввода" } else { "Input indicator" }.to_string()
                });
            return Some(("tray:language".into(), txt, translate_anchor(rc)));
        }
        if guard.notify_rects.iter().any(|&r| pt_in_rect(src_pt, r)) {
            drop(guard);
            if let Some(info) = tray_overflow::read_visible_tray_icon_at(src_pt.x, src_pt.y) {
                let text = if !info.tooltip.trim().is_empty() {
                    info.tooltip.trim().to_string()
                } else {
                    win32_api::accessible_name_at(src_pt.x, src_pt.y).unwrap_or_default()
                };
                if !text.is_empty() {
                    let key = if !info.owner_hwnd.is_invalid() {
                        format!("tray:icon:{}:{}", info.owner_hwnd.0 as usize, info.uid)
                    } else {
                        format!("tray:slot:{}:{}", info.rect.left, info.rect.top)
                    };
                    return Some((key, text, translate_anchor(info.rect)));
                }
            }
        }
        None
    }

    fn poll_hover_preview(&mut self) -> DeferredWinOps {
        let preview_allowed = matches!(self.active, ActiveFlyout::None | ActiveFlyout::StartMenu(_));
        if !are_previews_enabled(&self.shared) || !preview_allowed {
            self.hover_candidate = None;
            self.switch_candidate = None;
            self.tray_hover_candidate = None;
            self.was_on_taskbar_icons = false;
            return self.close_preview();
        }
        // Never fight Windows Alt+Tab / Win+Tab task view overlays.
        let fg = unsafe { GetForegroundWindow() };
        if !fg.is_invalid() {
            let fg_cls = win32_api::get_class_name(fg);
            if matches!(
                fg_cls.as_str(),
                "MultitaskingViewFrame" | "XamlExplorerHostIslandWindow" | "TaskSwitcherWnd" | "ForegroundStaging"
            ) {
                self.hover_candidate = None;
                self.switch_candidate = None;
                self.tray_hover_candidate = None;
                return self.close_preview();
            }
        }
        // Keep preview open while its right-click context menu is active.
        if self.shared.preview_menu_open.load(Ordering::Acquire) {
            return DeferredWinOps::default();
        }
        let mut pt = POINT::default();
        if unsafe { GetCursorPos(&mut pt) }.is_err() {
            return DeferredWinOps::default();
        }

        // Suppress previews/tooltips while dragging or holding any mouse button outside the preview card.
        let any_btn_down = unsafe {
            GetAsyncKeyState(i32::from(VK_LBUTTON.0)) < 0
                || GetAsyncKeyState(i32::from(VK_RBUTTON.0)) < 0
                || GetAsyncKeyState(i32::from(VK_MBUTTON.0)) < 0
        };
        if any_btn_down {
            let clicking_preview = self.shared.preview_visible.load(Ordering::Acquire)
                && pt_in_rect(pt, self.preview.window_rect);
            if !clicking_preview {
                self.any_mouse_btn_was_down = true;
                self.hover_candidate = None;
                self.switch_candidate = None;
                self.tray_hover_candidate = None;
                return self.close_preview();
            }
        } else if self.any_mouse_btn_was_down {
            self.any_mouse_btn_was_down = false;
            self.hover_candidate = None;
            self.switch_candidate = None;
            self.tray_hover_candidate = None;
            self.shared.last_taskbar_click_ms.store(mono_ms(), Ordering::Release);
            self.shared.request_rects_refresh();
            return DeferredWinOps::default();
        }

        // Cooldown right after a click on the taskbar so previews never interfere with window activation.
        let last_click = self.shared.last_taskbar_click_ms.load(Ordering::Acquire);
        if !self.preview_click_pinned
            && last_click != 0
            && mono_ms().saturating_sub(last_click) < TASKBAR_CLICK_PREVIEW_COOLDOWN_MS
        {
            self.hover_candidate = None;
            self.switch_candidate = None;
            self.tray_hover_candidate = None;
            return self.close_preview();
        }
        if let Some(until) = self.preview_pinned_until {
            if Instant::now() < until {
                return DeferredWinOps::default();
            }
            self.preview_pinned_until = None;
        }

        let moved = (pt.x - self.last_hover_pt.x).abs() > 2 || (pt.y - self.last_hover_pt.y).abs() > 2;
        if moved {
            self.last_hover_pt = pt;
        }

        // Keep preview open while cursor is inside preview card, its anchor button, or the vertical bridge between them.
        if self.shared.preview_visible.load(Ordering::Acquire) {
            if self.preview.group_label.starts_with("tray:") {
                let ar = self.preview.anchor_rect;
                let in_anchor = pt.x >= ar.left - 4
                    && pt.x <= ar.right + 4
                    && pt.y >= ar.top - 4
                    && pt.y <= ar.bottom + 4;
                if in_anchor {
                    self.preview_leave_since = None;
                    return DeferredWinOps::default();
                }
                if let Some((key, text, rect)) = self.resolve_tray_tooltip_at(pt)
                    && key != self.preview.group_label
                {
                    return self.show_rich_tooltip(key, text, rect);
                }
                self.tray_hover_candidate = None;
                return self.close_preview();
            }

            if !self.preview.is_tooltip_only() {
                self.preview.sync_live_peek(self.preview_hwnd);
            }
            // Check taskbar buttons on EVERY tick (not only when `moved`) so fast glides never leave an old preview stuck.
            if let Some((lbl, r)) = self.hit_cached_taskbar_button(pt) {
                if lbl != self.preview.group_label {
                    let settled = match &self.switch_candidate {
                        Some((prev, _, since)) if prev == &lbl => {
                            since.elapsed() >= PREVIEW_SWITCH_SETTLE
                                && self.last_preview_switch.is_none_or(|t| t.elapsed() >= PREVIEW_SWITCH_DEBOUNCE)
                        }
                        _ => {
                            self.switch_candidate = Some((lbl.clone(), r, Instant::now()));
                            false
                        }
                    };
                    if settled {
                        self.switch_candidate = None;
                        self.preview_leave_since = None;
                        self.preview_click_pinned = false;
                        return self.show_preview(lbl, r);
                    }
                    return DeferredWinOps::default();
                }
                self.switch_candidate = None;
            } else {
                self.switch_candidate = None;
            }

            if self.preview_click_pinned {
                self.preview_leave_since = None;
                return DeferredWinOps::default();
            }
            let pr = self.preview.window_rect;
            let ar = self.preview.anchor_rect;
            if is_point_in_preview_zone(pt, pr, ar) {
                self.preview_leave_since = None;
                return DeferredWinOps::default();
            }
            // Hysteresis prevents open-close flickering when cursor brushes the edge for a single frame.
            match self.preview_leave_since {
                None => {
                    self.preview_leave_since = Some(Instant::now());
                    return DeferredWinOps::default();
                }
                Some(since) if since.elapsed() < PREVIEW_LEAVE_DEBOUNCE => {
                    return DeferredWinOps::default();
                }
                Some(_) => {
                    self.hover_candidate = None;
                    self.switch_candidate = None;
                    return self.close_preview();
                }
            }
        }

        // Brief cooldown after closing prevents immediate re-open oscillation on the exact same pixel.
        if self.last_preview_closed.is_some_and(|t| t.elapsed() < PREVIEW_CLOSE_COOLDOWN) {
            return DeferredWinOps::default();
        }

        // Non-blocking check that cursor is inside the taskbar icon strip (taskbar minus Start/Tray/Clock).
        let over_taskbar_icons = self
            .shared
            .rects
            .try_read()
            .map(|r| {
                let on_bar = r.taskbar_rects.iter().any(|rc| pt_in_rect(pt, *rc));
                if !on_bar {
                    return false;
                }
                let on_reserved = r.start_rects.iter().any(|rc| pt_in_rect(pt, *rc))
                    || r.notify_rects.iter().any(|rc| pt_in_rect(pt, *rc))
                    || r.clock_rects.iter().any(|rc| pt_in_rect(pt, *rc))
                    || r.chevron_rects.iter().any(|rc| pt_in_rect(pt, *rc))
                    || r.language_rects.iter().any(|rc| pt_in_rect(pt, *rc))
                    || r.volume_rects.iter().any(|rc| pt_in_rect(pt, *rc))
                    || r.network_rects.iter().any(|rc| pt_in_rect(pt, *rc));
                !on_reserved
            })
            .unwrap_or(false);
        if !over_taskbar_icons {
            self.hover_candidate = None;
            self.switch_candidate = None;
            self.was_on_taskbar_icons = false;

            // Check tray & secondary mirror Liquid Glass tooltips (350ms dwell).
            if let Some((key, _text, rect)) = self.resolve_tray_tooltip_at(pt) {
                let ops = DeferredWinOps {
                    hide_explorer_tooltips_pid: self.shared.explorer_pid.load(Ordering::Acquire),
                    ..DeferredWinOps::default()
                };
                match &self.tray_hover_candidate {
                    Some((prev_key, _, since)) if prev_key == &key => {
                        if since.elapsed() >= TRAY_TOOLTIP_DELAY {
                            self.tray_hover_candidate = None;
                            if let Some((fresh_key, fresh_text, fresh_rect)) = self.resolve_tray_tooltip_at(pt)
                                && fresh_key == key
                            {
                                return self.show_rich_tooltip(fresh_key, fresh_text, fresh_rect);
                            }
                        }
                    }
                    _ => {
                        self.tray_hover_candidate = Some((key, rect, Instant::now()));
                    }
                }
                return ops;
            } else {
                self.tray_hover_candidate = None;
            }
            return DeferredWinOps::default();
        }
        self.tray_hover_candidate = None;

        // On entering the taskbar icon strip, ensure native thumbnail cloak is synced (non-blocking)
        // and kick an async button-rect refresh so newly opened/shifted buttons are up to date in ~2ms.
        if !self.was_on_taskbar_icons {
            self.was_on_taskbar_icons = true;
            previews::set_native_thumbnail_cloaked(true);
            if are_overflow_enabled(&self.shared) {
                tray_overflow::set_native_overflow_cloaked(true);
            }
            if self
                .last_buttons_refresh_req
                .is_none_or(|t| t.elapsed() >= Duration::from_millis(400))
            {
                self.last_buttons_refresh_req = Some(Instant::now());
                self.shared.request_rects_refresh();
            }
        }

        let delay = Duration::from_millis(u64::from(self.cfg().flyout_preview_delay_ms));
        let cur_gen = self.shared.buttons_gen.load(Ordering::Acquire);
        let need_hit = moved || cur_gen != self.last_buttons_gen;

        if !need_hit {
            if let Some((lbl, _rect, since)) = self.hover_candidate.clone()
                && since.elapsed() >= delay
            {
                self.hover_candidate = None;
                // Re-verify cursor is still over the exact same button before showing.
                if let Some((cur_lbl, cur_rect)) = self.hit_cached_taskbar_button(pt)
                    && cur_lbl == lbl
                {
                    return self.show_preview(cur_lbl, cur_rect);
                }
            }
            return DeferredWinOps::default();
        }
        self.last_buttons_gen = cur_gen;

        let Some((lbl, rect)) = self.hit_cached_taskbar_button(pt) else {
            self.hover_candidate = None;
            if moved
                && self
                    .last_buttons_refresh_req
                    .is_none_or(|t| t.elapsed() >= Duration::from_millis(500))
            {
                self.last_buttons_refresh_req = Some(Instant::now());
                self.shared.request_rects_refresh();
            }
            return DeferredWinOps::default();
        };

        match &self.hover_candidate {
            Some((prev_lbl, _, since)) if prev_lbl == &lbl => {
                if since.elapsed() >= delay {
                    self.hover_candidate = None;
                    return self.show_preview(lbl, rect);
                }
            }
            _ => {
                self.hover_candidate = Some((lbl, rect, Instant::now()));
            }
        }
        DeferredWinOps::default()
    }
}

fn format_localized_clock_tooltip(ru: bool) -> String {
    let st = unsafe { GetLocalTime() };
    format_date_tooltip_parts(st.wYear, st.wMonth, st.wDay, st.wDayOfWeek, ru)
}

fn format_date_tooltip_parts(year: u16, month: u16, day: u16, dow: u16, ru: bool) -> String {
    if ru {
        const MONTHS_GEN: [&str; 12] = [
            "января", "февраля", "марта", "апреля", "мая", "июня",
            "июля", "августа", "сентября", "октября", "ноября", "декабря",
        ];
        const DAYS: [&str; 7] = [
            "Воскресенье", "Понедельник", "Вторник", "Среда",
            "Четверг", "Пятница", "Суббота",
        ];
        let m = MONTHS_GEN.get(month.saturating_sub(1) as usize).copied().unwrap_or("");
        let d = DAYS.get(dow as usize).copied().unwrap_or("");
        format!("{day} {m} {year} г.\n{d}")
    } else {
        const MONTHS: [&str; 12] = [
            "January", "February", "March", "April", "May", "June",
            "July", "August", "September", "October", "November", "December",
        ];
        const DAYS: [&str; 7] = [
            "Sunday", "Monday", "Tuesday", "Wednesday",
            "Thursday", "Friday", "Saturday",
        ];
        let m = MONTHS.get(month.saturating_sub(1) as usize).copied().unwrap_or("");
        let d = DAYS.get(dow as usize).copied().unwrap_or("");
        format!("{m} {day}, {year}\n{d}")
    }
}

fn is_point_in_preview_zone(pt: POINT, pr: RECT, ar: RECT) -> bool {
    let in_card = pt.x >= pr.left - 10 && pt.x <= pr.right + 10 && pt.y >= pr.top - 10 && pt.y <= pr.bottom + 10;
    let in_anchor = pt.x >= ar.left - 8 && pt.x <= ar.right + 8 && pt.y >= ar.top - 6 && pt.y <= ar.bottom + 6;
    let bridge_l = pr.left.min(ar.left) - 8;
    let bridge_r = pr.right.max(ar.right) + 8;
    let bridge_t = pr.bottom.min(ar.top);
    let bridge_b = ar.top.max(pr.bottom);
    let in_bridge = pt.x >= bridge_l && pt.x <= bridge_r && pt.y >= bridge_t && pt.y <= bridge_b + 4;
    in_card || in_anchor || in_bridge
}

unsafe extern "system" fn flyout_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_CMD_OPEN => {
            if let Some(kind) = FlyoutKind::from_usize(wparam.0) {
                let ops = with_ui(|st| st.open_flyout(kind)).unwrap_or_default();
                ops.execute();
            }
            LRESULT(0)
        }
        WM_CMD_LIVE_TRAY_CLICK => {
            if let Some(kind) = FlyoutKind::from_usize(wparam.0) {
                let ops = with_ui(|st| st.handle_live_tray_click(kind)).unwrap_or_default();
                ops.execute();
            }
            LRESULT(0)
        }
        WM_CMD_OPEN_CONTEXT_MENU => {
            let tag = wparam.0;
            let ops = with_ui(|st| {
                let req = match tag {
                    CTX_TAG_QUEUED => st
                        .shared
                        .pending_context_menu
                        .lock()
                        .ok()
                        .and_then(|mut g| g.take()),
                    CTX_TAG_CLOCK => Some(ContextMenuRequest::Clock {
                        sx: st.shared.ctx_x.load(Ordering::Acquire),
                        sy: st.shared.ctx_y.load(Ordering::Acquire),
                    }),
                    CTX_TAG_NETWORK => {
                        let sx = st.shared.ctx_x.load(Ordering::Acquire);
                        let sy = st.shared.ctx_y.load(Ordering::Acquire);
                        if let Some(info) = tray_overflow::read_visible_tray_icon_at(sx, sy)
                            && classify_tray_tooltip(&info.tooltip) != Some(FlyoutKind::Network)
                            && (!info.tooltip.is_empty() || info.callback_msg != 0)
                        {
                            st.shared.request_rects_refresh();
                            Some(ContextMenuRequest::TrayIcon {
                                src_x: sx,
                                src_y: sy,
                                sx,
                                sy,
                            })
                        } else {
                            Some(ContextMenuRequest::Network { sx, sy })
                        }
                    }
                    CTX_TAG_VOLUME => {
                        let sx = st.shared.ctx_x.load(Ordering::Acquire);
                        let sy = st.shared.ctx_y.load(Ordering::Acquire);
                        if let Some(info) = tray_overflow::read_visible_tray_icon_at(sx, sy)
                            && classify_tray_tooltip(&info.tooltip) != Some(FlyoutKind::Volume)
                            && (!info.tooltip.is_empty() || info.callback_msg != 0)
                        {
                            st.shared.request_rects_refresh();
                            Some(ContextMenuRequest::TrayIcon {
                                src_x: sx,
                                src_y: sy,
                                sx,
                                sy,
                            })
                        } else {
                            Some(ContextMenuRequest::Volume { sx, sy })
                        }
                    }
                    CTX_TAG_LANGUAGE => Some(ContextMenuRequest::Language {
                        sx: st.shared.ctx_x.load(Ordering::Acquire),
                        sy: st.shared.ctx_y.load(Ordering::Acquire),
                    }),
                    CTX_TAG_OVERFLOW_BTN => Some(ContextMenuRequest::EmptyTaskbar {
                        sx: st.shared.ctx_x.load(Ordering::Acquire),
                        sy: st.shared.ctx_y.load(Ordering::Acquire),
                    }),
                    CTX_TAG_TRAY_ICON => {
                        let sx = st.shared.ctx_x.load(Ordering::Acquire);
                        let sy = st.shared.ctx_y.load(Ordering::Acquire);
                        Some(ContextMenuRequest::TrayIcon {
                            src_x: sx,
                            src_y: sy,
                            sx,
                            sy,
                        })
                    }
                    CTX_TAG_TASKBAR_AUTO => {
                        let sx = st.shared.ctx_x.load(Ordering::Acquire);
                        let sy = st.shared.ctx_y.load(Ordering::Acquire);
                        let pt = POINT { x: sx, y: sy };
                        if let Some((label, _rect)) = st.hit_cached_taskbar_button(pt) {
                            Some(ContextMenuRequest::AppButton { label, sx, sy })
                        } else {
                            Some(ContextMenuRequest::EmptyTaskbar { sx, sy })
                        }
                    }
                    _ => None,
                };
                req.map(|r| st.handle_context_menu_request(r))
                    .unwrap_or_default()
            })
            .unwrap_or_default();
            ops.execute();
            LRESULT(0)
        }
        WM_CMD_CONTEXT_MENU_READY => {
            let menu_gen = wparam.0 as u64;
            let ops = with_ui(|st| st.apply_ready_jump_list(menu_gen)).unwrap_or_default();
            ops.execute();
            LRESULT(0)
        }
        WM_CMD_TRAY_DRAG_DEMOTE => {
            if let Some(shared) = SHARED.get() {
                let sx = shared.tray_demote_x.load(Ordering::Acquire);
                let sy = shared.tray_demote_y.load(Ordering::Acquire);
                if let Some(info) = tray_overflow::read_visible_tray_icon_at(sx, sy)
                    && !info.owner_hwnd.is_invalid()
                    && classify_tray_tooltip(&info.tooltip).is_none()
                {
                    let shared_cb = Arc::clone(shared);
                    tray_overflow::set_tray_icon_promoted_async_with_callback(
                        info.owner_hwnd,
                        info.uid,
                        info.exe_path,
                        false,
                        25,
                        Some(Box::new(move || {
                            shared_cb.request_rects_refresh();
                        })),
                    );
                }
            }
            LRESULT(0)
        }
        WM_CMD_OPEN_START_AT_CURSOR => {
            let mut pt = POINT::default();
            let _ = unsafe { GetCursorPos(&mut pt) };
            let work = monitor_work_area(pt.x, pt.y);
            let ops = with_ui(|st| {
                st.shared.anchor_x.store(work.left + 32, Ordering::Release);
                st.shared.anchor_y.store(work.bottom, Ordering::Release);
                st.open_flyout(FlyoutKind::StartMenu)
            })
            .unwrap_or_default();
            ops.execute();
            LRESULT(0)
        }
        WM_CMD_CLOSE => {
            let ops = with_ui(|st| {
                let mut o = st.close_flyout();
                let o2 = st.close_preview();
                if o2.hide_preview.is_some() {
                    o.hide_preview = o2.hide_preview;
                }
                o
            })
            .unwrap_or_default();
            ops.execute();
            LRESULT(0)
        }
        WM_CMD_REFRESH_RECTS => {
            if let Some(shared) = SHARED.get() {
                shared.request_rects_refresh();
            }
            LRESULT(0)
        }
        WM_CMD_BACKDROP_READY => {
            let _ = with_ui(|st| st.apply_ready_backdrop(wparam.0));
            LRESULT(0)
        }
        WM_CMD_SEARCH_READY => {
            let _ = with_ui(|st| st.apply_ready_search());
            LRESULT(0)
        }
        WM_CMD_ICONS_READY => {
            let _ = with_ui(|st| {
                if st.renderer.drain_ready_icons() {
                    if !matches!(st.active, ActiveFlyout::None) {
                        if let Some(start) = st.anim_start {
                            let t = (start.elapsed().as_secs_f32() / ANIM_DURATION_SECS).clamp(0.0, 1.0);
                            let ease = 1.0 - (1.0 - t).powi(4);
                            let alpha = (255.0 * ease).round().clamp(1.0, 255.0) as u8;
                            let slide = ((1.0 - ease) * 16.0).round() as i32;
                            st.redraw_active(alpha, slide);
                        } else {
                            st.redraw_active(255, 0);
                        }
                    } else if st.shared.preview_visible.load(Ordering::Acquire) {
                        if let Some(start) = st.preview_anim_start {
                            let t = (start.elapsed().as_secs_f32() / PREVIEW_ANIM_SECS).clamp(0.0, 1.0);
                            let ease = 1.0 - (1.0 - t).powi(4);
                            let alpha = (255.0 * ease).round().clamp(1.0, 255.0) as u8;
                            let slide = ((1.0 - ease) * 10.0).round() as i32;
                            st.redraw_preview(alpha, slide);
                        } else {
                            st.redraw_preview(255, 0);
                        }
                    }
                }
            });
            LRESULT(0)
        }
        WM_CMD_OPEN_PREVIEW => {
            let ops = with_ui(|st| {
                let mut o = st.close_flyout();
                let cached_btn = st.shared.rects.try_read().ok().and_then(|r| {
                    r.taskbar_buttons
                        .iter()
                        .find(|b| b.has_popup && !previews::find_windows_for_taskbar_button(&b.label).is_empty())
                        .cloned()
                });
                if let Some(btn) = cached_btn {
                    st.preview_pinned_until = Some(Instant::now() + Duration::from_secs(6));
                    o.show_preview = st.show_preview(btn.label, btn.rect).show_preview;
                } else if let Some(lbl) = previews::first_live_window_label() {
                    let anchor = st
                        .shared
                        .rects
                        .try_read()
                        .ok()
                        .and_then(|r| r.tasklist_rects.first().copied())
                        .unwrap_or(RECT {
                            left: 600,
                            top: 1040,
                            right: 648,
                            bottom: 1080,
                        });
                    let sample_rect = RECT {
                        left: (anchor.left + anchor.right) / 2 - 24,
                        top: anchor.top,
                        right: (anchor.left + anchor.right) / 2 + 24,
                        bottom: anchor.bottom,
                    };
                    st.preview_pinned_until = Some(Instant::now() + Duration::from_secs(6));
                    o.show_preview = st.show_preview(lbl, sample_rect).show_preview;
                }
                o
            })
            .unwrap_or_default();
            ops.execute();
            LRESULT(0)
        }
        WM_CMD_MEDIA_READY => {
            let _ = with_ui(|st| {
                let cfg_snap = st.cfg();
                let mut resized = false;
                let mut changed = false;
                if let ActiveFlyout::Volume(vol) = &mut st.active {
                    let prev_sz = vol.desired_size(&cfg_snap);
                    if vol.sync_media() {
                        changed = true;
                        resized = vol.desired_size(&cfg_snap) != prev_sz;
                    }
                }
                if changed {
                    if resized {
                        st.relayout_and_redraw_active();
                    } else {
                        let (alpha, slide) = st.current_anim_alpha_slide();
                        st.redraw_active(alpha, slide);
                    }
                }
            });
            LRESULT(0)
        }
        WM_CMD_BATTERY_READY => {
            let _ = with_ui(|st| {
                let cfg_snap = st.cfg();
                let mut resized = false;
                let mut changed = false;
                if let ActiveFlyout::Volume(vol) = &mut st.active {
                    let prev_sz = vol.desired_size(&cfg_snap);
                    if vol.sync_battery(&cfg_snap) {
                        changed = true;
                        resized = vol.desired_size(&cfg_snap) != prev_sz;
                    }
                }
                if changed {
                    if resized {
                        st.relayout_and_redraw_active();
                    } else {
                        let (alpha, slide) = st.current_anim_alpha_slide();
                        st.redraw_active(alpha, slide);
                    }
                }
            });
            LRESULT(0)
        }
        WM_CMD_DISPLAYS_READY => {
            let _ = with_ui(|st| {
                let cfg_snap = st.cfg();
                let resized = if let ActiveFlyout::Displays(disp) = &mut st.active {
                    let prev_sz = disp.desired_size(&cfg_snap);
                    let _ = disp.sync_from_probe();
                    disp.desired_size(&cfg_snap) != prev_sz
                } else {
                    return;
                };
                if resized {
                    st.relayout_and_redraw_active();
                } else {
                    let (alpha, slide) = st.current_anim_alpha_slide();
                    st.redraw_active(alpha, slide);
                }
            });
            LRESULT(0)
        }
        WM_CMD_WHEEL_BRIGHTNESS => {
            let delta = (wparam.0 as u16 as i16) as i32;
            let (cx, cy) = unpack_xy(lparam);
            let show_timer = with_ui(|st| {
                let cfg = st.cfg();
                if cfg.paused || !cfg.flyout_displays {
                    return false;
                }
                let ticks = st.wheel_acc.push(delta);
                if ticks == 0 {
                    return false;
                }
                let Some((avg_pct, _)) =
                    brightness::apply_wheel_brightness_ticks(ticks, cfg.displays_wheel_step)
                else {
                    return false;
                };
                if let ActiveFlyout::Displays(disp) = &mut st.active {
                    let _ = disp.sync_from_probe();
                    st.redraw_active(255, 0);
                    return false;
                }
                st.volume_osd.show_brightness(avg_pct, cx, cy, &cfg);
                true
            })
            .unwrap_or(false);
            if show_timer {
                unsafe {
                    let _ = SetTimer(Some(hwnd), TIMER_VOL_OSD, wheel_volume::OSD_HIDE_MS, None);
                }
            }
            LRESULT(0)
        }
        WM_CMD_WHEEL_VOLUME => {
            let delta = (wparam.0 as u16 as i16) as i32;
            let (cx, cy) = unpack_xy(lparam);
            let show_timer = with_ui(|st| {
                let cfg = st.cfg();
                if cfg.paused || cfg.wheel_volume_mode == "off" {
                    return false;
                }
                let ticks = st.wheel_acc.push(delta);
                if ticks == 0 {
                    return false;
                }
                let Some(osd) = wheel_volume::apply_wheel_ticks(ticks, cfg.wheel_volume_step) else {
                    return false;
                };
                match &mut st.active {
                    ActiveFlyout::Volume(vol) => {
                        vol.refresh(&cfg);
                        st.redraw_active(255, 0);
                        return false;
                    }
                    ActiveFlyout::Mixer(mix) => {
                        mix.refresh(&cfg);
                        st.redraw_active(255, 0);
                    }
                    _ => {}
                }
                st.volume_osd.show(osd, cx, cy, &cfg);
                true
            })
            .unwrap_or(false);
            if show_timer {
                unsafe {
                    let _ = SetTimer(Some(hwnd), TIMER_VOL_OSD, wheel_volume::OSD_HIDE_MS, None);
                }
            }
            LRESULT(0)
        }
        WM_CMD_MIDDLE_MUTE_VOLUME => {
            let (cx, cy) = unpack_xy(lparam);
            let show_timer = with_ui(|st| {
                let cfg = st.cfg();
                if cfg.paused || !cfg.middle_click_mute_volume {
                    return false;
                }
                let Some(osd) = wheel_volume::toggle_master_mute() else {
                    return false;
                };
                match &mut st.active {
                    ActiveFlyout::Volume(vol) => {
                        vol.refresh(&cfg);
                        st.redraw_active(255, 0);
                    }
                    ActiveFlyout::Mixer(mix) => {
                        mix.refresh(&cfg);
                        st.redraw_active(255, 0);
                    }
                    _ => {}
                }
                st.volume_osd.show(osd, cx, cy, &cfg);
                true
            })
            .unwrap_or(false);
            if show_timer {
                unsafe {
                    let _ = SetTimer(Some(hwnd), TIMER_VOL_OSD, wheel_volume::OSD_HIDE_MS, None);
                }
            }
            LRESULT(0)
        }
        WM_CMD_SHOW_VOL_OSD => {
            let show_timer = with_ui(|st| {
                let cfg = st.cfg();
                let (v, muted) = volume::read_master_volume_and_mute().unwrap_or((0.5, false));
                let pct = (v.clamp(0.0, 1.0) * 100.0).round() as u8;
                let mut pt = POINT::default();
                let _ = unsafe { GetCursorPos(&mut pt) };
                st.volume_osd
                    .show(wheel_volume::VolumeOsdState { pct, muted }, pt.x, pt.y, &cfg);
                true
            })
            .unwrap_or(false);
            if show_timer {
                unsafe {
                    let _ = SetTimer(Some(hwnd), TIMER_VOL_OSD, wheel_volume::OSD_HIDE_MS, None);
                }
            }
            LRESULT(0)
        }
        WM_CMD_CONFIG => {
            let ops = with_ui(|st| {
                st.sync_mic_hotkey();
                let cfg = st.cfg();
                let mut ops = DeferredWinOps::default();
                let previews_on = !cfg.paused && cfg.flyout_previews;
                previews::set_native_thumbnail_cloaked(previews_on);
                let overflow_on = !cfg.paused && cfg.flyout_tray_overflow;
                tray_overflow::set_native_overflow_cloaked(overflow_on);
                if !cfg.sleep_timer_enabled || cfg.paused {
                    sleep_timer::cancel();
                }
                if cfg.paused || (cfg.wheel_volume_mode == "off" && !cfg.middle_click_mute_volume) {
                    st.wheel_acc.reset();
                    st.volume_osd.hide();
                    unsafe {
                        let _ = KillTimer(Some(hwnd), TIMER_VOL_OSD);
                    }
                }
                st.sync_sleep_badge();
                if !previews_on {
                    ops = st.close_preview();
                }
                if !matches!(st.active, ActiveFlyout::None) {
                    let ax = st.shared.anchor_x.load(Ordering::Acquire);
                    let ay = st.shared.anchor_y.load(Ordering::Acquire);
                    let is_start = matches!(st.active, ActiveFlyout::StartMenu(_));
                    st.layout_active(ax, ay);
                    st.prepare_instant_active_bg(is_start);
                    st.active_bg_gen = st.active_bg_gen.wrapping_add(1);
                    st.request_backdrop(SLOT_FLYOUT, true);
                    st.redraw_active(255, 0);
                }
                ops
            })
            .unwrap_or_default();
            ops.execute();
            LRESULT(0)
        }
        WM_CMD_SHUTDOWN => {
            let ops = with_ui(|st| {
                st.unregister_mic_hotkey();
                st.destroy_mic_toast();
                st.destroy_sleep_badge();
                unsafe {
                    let _ = KillTimer(Some(hwnd), TIMER_VOL_OSD);
                }
                st.volume_osd.destroy();
                let mut o = st.close_flyout();
                let o2 = st.close_preview();
                if o2.hide_preview.is_some() {
                    o.hide_preview = o2.hide_preview;
                }
                o
            })
            .unwrap_or_default();
            ops.execute();
            unsafe { PostQuitMessage(0); }
            LRESULT(0)
        }
        WM_HOTKEY => {
            if (wparam.0 as i32) == mic::HOTKEY_MIC_MUTE_ID {
                let _ = with_ui(|st| {
                    let cfg = st.cfg();
                    if cfg.paused || !cfg.mic_control_enabled {
                        return;
                    }
                    if let Some(res) = mic::toggle_mic_mute_global(cfg.mic_mute_all) {
                        match &mut st.active {
                            ActiveFlyout::Volume(v) => {
                                v.mic.refresh();
                                st.redraw_active(255, 0);
                            }
                            ActiveFlyout::Mixer(m) => {
                                m.mic.refresh();
                                st.redraw_active(255, 0);
                            }
                            _ => {}
                        }
                        st.show_mic_toast(&res);
                    }
                });
            }
            LRESULT(0)
        }
        WM_CMD_HOVER_CHECK => {
            unsafe {
                let _ = SetTimer(Some(hwnd), TIMER_HOVER_POLL, 60, None);
            }
            let ops = with_ui(|st| {
                st.shared.hover_poll_active.store(true, Ordering::Release);
                st.poll_hover_preview()
            })
            .unwrap_or_default();
            ops.execute();
            LRESULT(0)
        }
        WM_CMD_TOGGLE_GROUP_PREVIEW => {
            let sx = wparam.0 as i32;
            let sy = lparam.0 as i32;
            let ops = with_ui(|st| st.toggle_group_preview_at(sx, sy)).unwrap_or_default();
            ops.execute();
            LRESULT(0)
        }
        WM_ACTIVATE => {
            if (wparam.0 & 0xFFFF) == 0 {
                let ops = with_ui(|st| {
                    // Keep TrayOverflow open when an app's right-click context menu takes foreground;
                    // outside clicks are dismissed cleanly by `ll_mouse_proc`.
                    if matches!(st.active, ActiveFlyout::TrayOverflow(_)) {
                        return DeferredWinOps::default();
                    }
                    if st.last_open_tick.is_none_or(|t| t.elapsed() > Duration::from_millis(260)) {
                        st.close_flyout()
                    } else {
                        DeferredWinOps::default()
                    }
                })
                .unwrap_or_default();
                ops.execute();
            } else {
                let needs_focus = with_ui(|st| {
                    matches!(
                        st.active,
                        ActiveFlyout::StartMenu(_)
                            | ActiveFlyout::Language(_)
                            | ActiveFlyout::ContextMenu(_)
                    ) || matches!(&st.active, ActiveFlyout::Clock(c) if c.is_editing_reminder())
                        || matches!(&st.active, ActiveFlyout::Volume(v) if v.is_editing())
                        || matches!(&st.active, ActiveFlyout::Mixer(m) if m.is_editing())
                })
                .unwrap_or(false);
                if needs_focus {
                    unsafe {
                        let _ = SetFocus(Some(hwnd));
                    }
                }
            }
            LRESULT(0)
        }
        WM_TIMER => {
            let id = wparam.0;
            if id == TIMER_HEARTBEAT {
                let now_ms = mono_ms();
                if let Some(shared) = SHARED.get() {
                    shared.ui_heartbeat_ms.store(now_ms, Ordering::Release);
                }
                previews::pulse_thumbnail_heartbeat();
                tray_overflow::pulse_overflow_heartbeat();
                mixer::enforce_locked_volumes_if_any(now_ms);
                let sleep_ticked = sleep_timer::tick_if_active();
                let _ = with_ui(|st| {
                    st.maybe_prewarm_start_icons();
                    st.maybe_check_due_reminders();
                    st.maybe_trim_idle_memory();
                    if sleep_ticked || st.sleep_badge_visible {
                        st.sync_sleep_badge();
                    }
                    if sleep_ticked
                        && matches!(st.active, ActiveFlyout::Mixer(_) | ActiveFlyout::Volume(_))
                    {
                        st.redraw_active(255, 0);
                    }
                });
                return LRESULT(0);
            }
            let ops = with_ui(|st| match id {
                TIMER_MIC_TOAST => {
                    st.hide_mic_toast();
                    DeferredWinOps::default()
                }
                TIMER_VOL_OSD => {
                    unsafe {
                        let _ = KillTimer(Some(hwnd), TIMER_VOL_OSD);
                    }
                    st.volume_osd.hide();
                    DeferredWinOps::default()
                }
                TIMER_LIVE_TICK => {
                    if st.anim_start.is_some() {
                        return DeferredWinOps::default();
                    }
                    let cfg_snap = st.cfg();
                    match &mut st.active {
                        ActiveFlyout::Clock(_) => st.redraw_active(255, 0),
                        ActiveFlyout::Network(net) => {
                            let prev_h = net.desired_size().1;
                            net.tick_refresh();
                            if net.desired_size().1 != prev_h {
                                let ax = st.shared.anchor_x.load(Ordering::Acquire);
                                let ay = st.shared.anchor_y.load(Ordering::Acquire);
                                st.layout_active(ax, ay);
                                st.prepare_instant_active_bg(false);
                                st.active_bg_gen = st.active_bg_gen.wrapping_add(1);
                                st.request_backdrop(SLOT_FLYOUT, true);
                            }
                            st.redraw_active(255, 0);
                        }
                        ActiveFlyout::Volume(vol)
                            if vol.drag_target.is_none()
                                && !vol.is_editing()
                                && !vol.is_animating() =>
                        {
                            let prev_sz = vol.desired_size(&cfg_snap);
                            if vol.refresh_live_tick(&cfg_snap) {
                                if vol.desired_size(&cfg_snap) != prev_sz {
                                    st.relayout_and_redraw_active();
                                } else {
                                    st.redraw_active(255, 0);
                                }
                            }
                        }
                        ActiveFlyout::Mixer(mix)
                            if !mix.is_dragging()
                                && !mix.is_editing()
                                && !mix.is_animating() =>
                        {
                            let prev_sz = mix.desired_size();
                            mix.refresh(&cfg_snap);
                            mix.prewarm_icons(&mut st.renderer);
                            if mix.desired_size() != prev_sz {
                                st.relayout_and_redraw_active();
                            } else {
                                st.redraw_active(255, 0);
                            }
                        }
                        ActiveFlyout::Displays(disp) => {
                            let prev_sz = disp.desired_size(&cfg_snap);
                            if disp.sync_live_tick() {
                                if disp.desired_size(&cfg_snap) != prev_sz {
                                    st.relayout_and_redraw_active();
                                } else {
                                    st.redraw_active(255, 0);
                                }
                            }
                        }
                        ActiveFlyout::TrayOverflow(ov) => {
                            let prev_sz = ov.desired_size();
                            if ov.refresh_live() {
                                ov.prewarm_icons(&mut st.renderer);
                                if ov.desired_size() != prev_sz {
                                    let ax = st.shared.anchor_x.load(Ordering::Acquire);
                                    let ay = st.shared.anchor_y.load(Ordering::Acquire);
                                    st.layout_active(ax, ay);
                                    st.prepare_instant_active_bg(false);
                                    st.active_bg_gen = st.active_bg_gen.wrapping_add(1);
                                    st.request_backdrop(SLOT_FLYOUT, true);
                                }
                                st.redraw_active(255, 0);
                            }
                        }
                        _ => {}
                    }
                    DeferredWinOps::default()
                }
                TIMER_CARET_BLINK => {
                    let wants_blink = matches!(&st.active, ActiveFlyout::StartMenu(s) if s.wants_caret_timer())
                        || matches!(&st.active, ActiveFlyout::Clock(s) if s.wants_caret_timer())
                        || matches!(&st.active, ActiveFlyout::Volume(s) if s.wants_caret_timer())
                        || matches!(&st.active, ActiveFlyout::Mixer(s) if s.wants_caret_timer());
                    if wants_blink && st.anim_start.is_none() {
                        st.redraw_active(255, 0);
                    }
                    DeferredWinOps::default()
                }
                TIMER_HOVER_POLL => {
                    let volume_open = matches!(st.active, ActiveFlyout::Volume(_) | ActiveFlyout::Mixer(_));
                    if let ActiveFlyout::Volume(v) = &mut st.active {
                        v.poll_pending_chime();
                    } else if let ActiveFlyout::Mixer(m) = &mut st.active {
                        m.poll_pending_chime();
                    }
                    let ops = st.poll_hover_preview();
                    let keep_polling = volume_open
                        || st.shared.preview_visible.load(Ordering::Acquire)
                        || st.hover_candidate.is_some()
                        || st.switch_candidate.is_some()
                        || st.tray_hover_candidate.is_some()
                        || st.was_on_taskbar_icons
                        || {
                            let mut pt = POINT::default();
                            unsafe { GetCursorPos(&mut pt) }.is_ok()
                                && st.shared.hook_rects.try_read().is_some_and(|snap| {
                                    snap.taskbar.contains(pt)
                                        || snap.notify.contains(pt)
                                        || snap.mirror.contains(pt)
                                })
                        };
                    if !keep_polling {
                        st.shared.hover_poll_active.store(false, Ordering::Release);
                        unsafe {
                            let _ = KillTimer(Some(hwnd), TIMER_HOVER_POLL);
                        }
                    }
                    ops
                }
                _ => DeferredWinOps::default(),
            })
            .unwrap_or_default();
            ops.execute();
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let (x, y) = unpack_xy(lparam);
            let _ = with_ui(|st| {
                if !st.flyout_tracking_mouse {
                    st.flyout_tracking_mouse = true;
                    track_mouse_leave(hwnd);
                }
                let w = st.active_rect.right - st.active_rect.left;
                let h = st.active_rect.bottom - st.active_rect.top;
                let cfg_snap = st.cfg();
                let ru = cfg_snap.ui_lang == "ru";
                let mut resized = false;
                let changed = match &mut st.active {
                    ActiveFlyout::Volume(s) => s.on_mouse_move(x, y, w, &cfg_snap),
                    ActiveFlyout::Mixer(s) => s.on_mouse_move(x, y, w, h, &cfg_snap),
                    ActiveFlyout::Displays(s) => s.on_mouse_move(x as f32, y as f32, w, h),
                    ActiveFlyout::Clock(s) => {
                        let c = s.on_mouse_move(x, y, w, ru);
                        if s.desired_size().1 != h {
                            resized = true;
                        }
                        c
                    }
                    ActiveFlyout::Network(s) => { s.on_mouse_move(x, y); true }
                    ActiveFlyout::TrayOverflow(s) => {
                        s.on_mouse_move(x, y, st.active_rect.left + x, st.active_rect.top + y)
                    }
                    ActiveFlyout::StartMenu(s) => s.on_mouse_move(x, y, w, Some(&st.renderer)),
                    ActiveFlyout::Language(s) => { s.on_mouse_move(x, y); true }
                    ActiveFlyout::ContextMenu(s) => s.on_mouse_move(x, y),
                    ActiveFlyout::None => false,
                };
                if resized {
                    st.relayout_and_redraw_active();
                } else if changed && st.anim_start.is_none() {
                    st.redraw_active(255, 0);
                }
            });
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            let _ = with_ui(|st| {
                st.flyout_tracking_mouse = false;
                let changed = match &mut st.active {
                    ActiveFlyout::StartMenu(s) => s.clear_hover(),
                    ActiveFlyout::Volume(s) if s.drag_target.is_none() => {
                        let had = s.hover_x != -1 || s.hover_y != -1;
                        s.hover_x = -1;
                        s.hover_y = -1;
                        had
                    }
                    ActiveFlyout::Mixer(s) if !s.is_dragging() => {
                        let had = s.hover_x != -1 || s.hover_y != -1;
                        s.hover_x = -1;
                        s.hover_y = -1;
                        had
                    }
                    ActiveFlyout::Clock(s) => {
                        let had = s.hover_x != -1 || s.hover_y != -1;
                        s.hover_x = -1;
                        s.hover_y = -1;
                        had
                    }
                    ActiveFlyout::Network(s) => {
                        let had = s.hover_x != -1 || s.hover_y != -1;
                        s.hover_x = -1;
                        s.hover_y = -1;
                        had
                    }
                    ActiveFlyout::Language(s) => {
                        let had = s.hover_x != -1 || s.hover_y != -1;
                        s.hover_x = -1;
                        s.hover_y = -1;
                        had
                    }
                    ActiveFlyout::TrayOverflow(s) if s.drag_idx.is_none() => {
                        s.on_mouse_move(-1, -1, -1, -1)
                    }
                    ActiveFlyout::ContextMenu(s) => s.on_mouse_move(-1, -1),
                    _ => false,
                };
                if changed && st.anim_start.is_none() {
                    st.redraw_active(255, 0);
                }
            });
            LRESULT(0)
        }
        WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_LBUTTONDBLCLK => {
            let (x, y) = unpack_xy(lparam);
            let right = msg == WM_RBUTTONDOWN;
            let dbl = msg == WM_LBUTTONDBLCLK;
            let shift = unsafe { GetAsyncKeyState(i32::from(VK_SHIFT.0)) < 0 };
            let ops = with_ui(|st| {
                let mut ops = DeferredWinOps::default();
                if matches!(st.active, ActiveFlyout::StartMenu(_) | ActiveFlyout::Language(_)) {
                    ops.focus_hwnd = Some(hwnd);
                }
                let w = st.active_rect.right - st.active_rect.left;
                let h = st.active_rect.bottom - st.active_rect.top;
                let sx = st.active_rect.left + x;
                let sy = st.active_rect.top + y;
                let cfg_snap = st.cfg();
                let ru = cfg_snap.ui_lang == "ru";
                match &mut st.active {
                    ActiveFlyout::Volume(s) if !right => {
                        match s.on_mouse_down(x, y, w, h, &cfg_snap) {
                            VolumeAction::Redraw => {
                                if s.drag_target.is_some() {
                                    st.shared.flyout_captured.store(true, Ordering::Release);
                                    ops.set_capture = Some(hwnd);
                                }
                                st.sync_caret_timer(&mut ops);
                                st.redraw_active(255, 0);
                            }
                            VolumeAction::FocusRedraw => {
                                ops.focus_hwnd = Some(hwnd);
                                st.sync_caret_timer(&mut ops);
                                st.redraw_active(255, 0);
                            }
                            VolumeAction::OpenMixer => {
                                return st.open_flyout(FlyoutKind::Mixer);
                            }
                            VolumeAction::Close => return st.close_flyout(),
                            VolumeAction::None => {}
                        }
                    }
                    ActiveFlyout::Mixer(s) if !right => match s.on_mouse_down(x, y, w, h, &cfg_snap) {
                        MixerAction::Redraw => {
                            if s.is_dragging() {
                                st.shared.flyout_captured.store(true, Ordering::Release);
                                ops.set_capture = Some(hwnd);
                            }
                            st.sync_caret_timer(&mut ops);
                            st.sync_sleep_badge();
                            st.redraw_active(255, 0);
                        }
                        MixerAction::FocusRedraw => {
                            ops.focus_hwnd = Some(hwnd);
                            st.sync_caret_timer(&mut ops);
                            st.redraw_active(255, 0);
                        }
                        MixerAction::ResizeRedraw => {
                            s.prewarm_icons(&mut st.renderer);
                            st.sync_caret_timer(&mut ops);
                            st.sync_sleep_badge();
                            st.relayout_and_redraw_active();
                        }
                        MixerAction::OpenVolume => {
                            return st.open_flyout(FlyoutKind::Volume);
                        }
                        MixerAction::Close => return st.close_flyout(),
                        MixerAction::None => {}
                    },
                    ActiveFlyout::Displays(s) if !right => {
                        match s.on_mouse_down(x as f32, y as f32, w, h) {
                            DisplaysAction::Redraw => {
                                st.shared.flyout_captured.store(true, Ordering::Release);
                                ops.set_capture = Some(hwnd);
                                st.redraw_active(255, 0);
                            }
                            DisplaysAction::ResizeAndRedraw => {
                                let (la, ne, nw) = (s.link_all, s.night_enabled, s.night_warmth);
                                persist_displays_prefs(&st.shared, la, ne, nw);
                                st.relayout_and_redraw_active();
                            }
                            DisplaysAction::PersistPrefs {
                                link_all,
                                night_enabled,
                                night_warmth,
                            } => {
                                persist_displays_prefs(&st.shared, link_all, night_enabled, night_warmth);
                                st.redraw_active(255, 0);
                            }
                            DisplaysAction::None => {}
                        }
                    }
                    ActiveFlyout::Clock(s) => {
                        match s.on_mouse_down(x, y, w, right, dbl, shift, ru) {
                            ClockAction::Redraw => {
                                st.sync_caret_timer(&mut ops);
                                st.redraw_active(255, 0);
                            }
                            ClockAction::ResizeRedraw => {
                                st.sync_caret_timer(&mut ops);
                                st.relayout_and_redraw_active();
                            }
                            ClockAction::FocusResizeRedraw => {
                                ops.focus_hwnd = Some(hwnd);
                                st.sync_caret_timer(&mut ops);
                                st.relayout_and_redraw_active();
                            }
                            ClockAction::CaptureRedraw => {
                                let resized = s.desired_size().1 != h;
                                st.shared.flyout_captured.store(true, Ordering::Release);
                                ops.set_capture = Some(hwnd);
                                st.sync_caret_timer(&mut ops);
                                if resized {
                                    st.relayout_and_redraw_active();
                                } else {
                                    st.redraw_active(255, 0);
                                }
                            }
                            ClockAction::None => {}
                        }
                    }
                    ActiveFlyout::Network(s) => match s.on_mouse_down(x, y, w, h, right) {
                        NetworkAction::Redraw => st.redraw_active(255, 0),
                        NetworkAction::Close => return st.close_flyout(),
                        NetworkAction::None => {}
                    },
                    ActiveFlyout::TrayOverflow(s) => {
                        match s.on_mouse_down(x, y, sx, sy, right, dbl, shift) {
                            TrayOverflowAction::Capture => {
                                st.shared.flyout_captured.store(true, Ordering::Release);
                                ops.set_capture = Some(hwnd);
                                st.redraw_active(255, 0);
                            }
                            TrayOverflowAction::Redraw => st.redraw_active(255, 0),
                            TrayOverflowAction::Close => return st.close_flyout(),
                            TrayOverflowAction::Promoted => {
                                st.shared.request_rects_refresh();
                                return st.close_flyout();
                            }
                            TrayOverflowAction::RestoreHiddenWindow(target_hwnd) => {
                                let _ = crate::tray_minimize::restore_window(HWND(
                                    target_hwnd as *mut c_void,
                                ));
                                st.shared.request_rects_refresh();
                                return st.close_flyout();
                            }
                            TrayOverflowAction::RestoreAllHidden => {
                                let _ = crate::tray_minimize::restore_all();
                                st.shared.request_rects_refresh();
                                return st.close_flyout();
                            }
                            TrayOverflowAction::HiddenWindowMenu {
                                hwnd: target_hwnd,
                                title,
                                total_hidden,
                                sx,
                                sy,
                            } => {
                                return st.handle_context_menu_request(
                                    ContextMenuRequest::HiddenWindow {
                                        hwnd: target_hwnd,
                                        title,
                                        total_hidden,
                                        sx,
                                        sy,
                                    },
                                );
                            }
                            TrayOverflowAction::ContextMenu {
                                title,
                                owner_hwnd,
                                uid,
                                callback_msg,
                                version,
                                exe_path,
                                sx,
                                sy,
                            } => {
                                return st.handle_context_menu_request(
                                    ContextMenuRequest::OverflowIcon {
                                        title,
                                        owner_hwnd,
                                        uid,
                                        callback_msg,
                                        version,
                                        exe_path,
                                        sx,
                                        sy,
                                    },
                                );
                            }
                            TrayOverflowAction::None => {}
                        }
                    }
                    ActiveFlyout::StartMenu(s) => {
                        let act = s.on_mouse_down(x, y, w, h, right, dbl, shift, Some(&st.renderer));
                        if let Some(launched) = s.take_launched_path() {
                            st.search_index.record_launch(&launched);
                        }
                        match act {
                            StartAction::ClearSearch => s.clear_query(&st.search_index),
                            StartAction::Requery => {
                                st.schedule_start_search();
                            }
                            StartAction::SaveStartPrefs => {
                                let v = s.apps_view.as_str();
                                let so = s.apps_sort.as_str();
                                persist_start_prefs(&st.shared, v, so);
                                s.refresh_apps(&st.search_index);
                            }
                            StartAction::TileOp | StartAction::ReleaseTileOp => {
                                s.apply_pending_tile_op(&st.search_index);
                                s.prewarm_icons(&mut st.renderer);
                            }
                            _ => {}
                        }
                        st.sync_caret_timer(&mut ops);
                        match act {
                            StartAction::Redraw
                            | StartAction::ClearSearch
                            | StartAction::Requery
                            | StartAction::SaveStartPrefs
                            | StartAction::TileOp => st.redraw_active(255, 0),
                            StartAction::CaptureRedraw => {
                                st.shared.flyout_captured.store(true, Ordering::Release);
                                ops.set_capture = Some(hwnd);
                                st.redraw_active(255, 0);
                            }
                            StartAction::ReleaseRedraw | StartAction::ReleaseTileOp => {
                                st.shared.flyout_captured.store(false, Ordering::Release);
                                ops.release_capture = true;
                                st.redraw_active(255, 0);
                            }
                            StartAction::Close => return st.close_flyout(),
                            StartAction::None => {}
                        }
                    }
                    ActiveFlyout::Language(s) if !right => {
                        if s.on_mouse_down(x, y, w, h) {
                            return st.close_flyout();
                        }
                    }
                    ActiveFlyout::ContextMenu(s) if !right => {
                        if let Some(action) = s.on_click(x, y) {
                            return st.dispatch_context_menu_action(action);
                        }
                    }
                    _ => {}
                }
                ops
            })
            .unwrap_or_default();
            ops.execute();
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let ops = with_ui(|st| {
                let mut ops = DeferredWinOps::default();
                match &mut st.active {
                    ActiveFlyout::Volume(s) => {
                        s.on_mouse_up();
                        st.shared.flyout_captured.store(false, Ordering::Release);
                        ops.release_capture = true;
                        st.redraw_active(255, 0);
                    }
                    ActiveFlyout::Mixer(s) => {
                        s.on_mouse_up();
                        st.shared.flyout_captured.store(false, Ordering::Release);
                        ops.release_capture = true;
                        st.redraw_active(255, 0);
                    }
                    ActiveFlyout::Displays(s) => {
                        let act = s.on_mouse_up();
                        st.shared.flyout_captured.store(false, Ordering::Release);
                        ops.release_capture = true;
                        if let DisplaysAction::PersistPrefs {
                            link_all,
                            night_enabled,
                            night_warmth,
                        } = act
                        {
                            persist_displays_prefs(&st.shared, link_all, night_enabled, night_warmth);
                        }
                        st.redraw_active(255, 0);
                    }
                    ActiveFlyout::Clock(s) => {
                        if matches!(s.on_mouse_up(), ClockAction::ResizeRedraw) {
                            st.shared.flyout_captured.store(false, Ordering::Release);
                            ops.release_capture = true;
                            st.relayout_and_redraw_active();
                        }
                    }
                    ActiveFlyout::StartMenu(s) => {
                        let act = s.on_mouse_up();
                        if let Some(launched) = s.take_launched_path() {
                            st.search_index.record_launch(&launched);
                        }
                        match act {
                            StartAction::ReleaseRedraw => {
                                st.shared.flyout_captured.store(false, Ordering::Release);
                                ops.release_capture = true;
                                st.redraw_active(255, 0);
                            }
                            StartAction::ReleaseTileOp => {
                                s.apply_pending_tile_op(&st.search_index);
                                s.prewarm_icons(&mut st.renderer);
                                st.shared.flyout_captured.store(false, Ordering::Release);
                                ops.release_capture = true;
                                st.redraw_active(255, 0);
                            }
                            StartAction::Close => return st.close_flyout(),
                            _ => {}
                        }
                    }
                    ActiveFlyout::TrayOverflow(s) => {
                        let mut pt = POINT::default();
                        let _ = unsafe { GetCursorPos(&mut pt) };
                        let dropped_on_tray = !pt_in_rect(pt, st.active_rect)
                            && (st.shared.rects.try_read().ok().is_some_and(|r| {
                                let over_chevron = r.chevron_rects.iter().any(|&rc| pt_in_rect(pt, rc));
                                !over_chevron
                                    && (r.notify_rects.iter().any(|&rc| pt_in_rect(pt, rc))
                                        || r.taskbar_rects.iter().any(|&rc| pt_in_rect(pt, rc)))
                            }) || crate::tray_mirror::current_mirror_rects()
                                .iter()
                                .any(|&rc| pt_in_rect(pt, rc)));
                        st.shared.flyout_captured.store(false, Ordering::Release);
                        ops.release_capture = true;
                        let shared_cb = Arc::clone(&st.shared);
                        let on_promoted: Option<Box<dyn FnOnce() + Send>> = dropped_on_tray
                            .then(|| {
                                Box::new(move || {
                                    shared_cb.request_rects_refresh();
                                }) as Box<dyn FnOnce() + Send>
                            });
                        match s.on_mouse_up(pt.x, pt.y, dropped_on_tray, on_promoted) {
                            TrayOverflowAction::Promoted => {
                                st.shared.request_rects_refresh();
                                let mut close_ops = st.close_flyout();
                                close_ops.release_capture = true;
                                return close_ops;
                            }
                            TrayOverflowAction::Close => {
                                let mut close_ops = st.close_flyout();
                                close_ops.release_capture = true;
                                return close_ops;
                            }
                            TrayOverflowAction::Redraw => st.redraw_active(255, 0),
                            _ => {}
                        }
                    }
                    _ => {}
                }
                ops
            })
            .unwrap_or_default();
            ops.execute();
            LRESULT(0)
        }
        WM_MBUTTONDOWN => {
            let (x, y) = unpack_xy(lparam);
            let mut mid_cursor_dir: Option<i8> = None;
            let mut stopped_mid = false;
            let ops = with_ui(|st| {
                let mut ops = DeferredWinOps::default();
                let w = st.active_rect.right - st.active_rect.left;
                if let ActiveFlyout::StartMenu(s) = &mut st.active {
                    match s.on_middle_down(x, y, w) {
                        StartAction::CaptureRedraw => {
                            st.shared.flyout_captured.store(true, Ordering::Release);
                            ops.set_capture = Some(hwnd);
                            mid_cursor_dir = s.middle_scroll_dir();
                            st.redraw_active(255, 0);
                        }
                        StartAction::ReleaseRedraw => {
                            st.shared.flyout_captured.store(false, Ordering::Release);
                            ops.release_capture = true;
                            stopped_mid = true;
                            st.redraw_active(255, 0);
                        }
                        _ => {}
                    }
                }
                ops
            })
            .unwrap_or_default();
            ops.execute();
            if let Some(dir) = mid_cursor_dir {
                unsafe {
                    if let Some(cur) = autoscroll_v_cursor(dir) {
                        let _ = SetCursor(Some(cur));
                    }
                }
            } else if stopped_mid {
                unsafe {
                    if let Ok(cur) = LoadCursorW(None, IDC_ARROW) {
                        let _ = SetCursor(Some(cur));
                    }
                }
            }
            LRESULT(0)
        }
        WM_MBUTTONUP => {
            let mut stopped_mid = false;
            let ops = with_ui(|st| {
                let mut ops = DeferredWinOps::default();
                if let ActiveFlyout::StartMenu(s) = &mut st.active
                    && matches!(s.on_middle_up(), StartAction::ReleaseRedraw)
                {
                    st.shared.flyout_captured.store(false, Ordering::Release);
                    ops.release_capture = true;
                    stopped_mid = true;
                    st.redraw_active(255, 0);
                }
                ops
            })
            .unwrap_or_default();
            ops.execute();
            if stopped_mid {
                unsafe {
                    if let Ok(cur) = LoadCursorW(None, IDC_ARROW) {
                        let _ = SetCursor(Some(cur));
                    }
                }
            }
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            let delta = ((wparam.0 >> 16) as i16) as i32;
            let (sx, sy) = unpack_xy(lparam);
            let _ = with_ui(|st| {
                let w = st.active_rect.right - st.active_rect.left;
                let lx = sx - st.active_rect.left;
                let ly = sy - st.active_rect.top;
                let disp_step = st.cfg().displays_wheel_step;
                match &mut st.active {
                    ActiveFlyout::Volume(s) => {
                        s.on_wheel(delta);
                        st.redraw_active(255, 0);
                    }
                    ActiveFlyout::Mixer(s) => {
                        let h = st.active_rect.bottom - st.active_rect.top;
                        if s.on_wheel(delta, ly, h) {
                            st.redraw_active(255, 0);
                        }
                    }
                    ActiveFlyout::Displays(s) => {
                        if s.on_wheel(lx as f32, ly as f32, w, delta, disp_step) {
                            st.redraw_active(255, 0);
                        }
                    }
                    ActiveFlyout::Clock(s) => {
                        s.on_wheel(delta);
                        st.redraw_active(255, 0);
                    }
                    ActiveFlyout::StartMenu(s) => {
                        s.on_mouse_move(lx, ly, w, None);
                        if s.on_wheel(delta) && s.tick_scroll() {
                            st.redraw_active(255, 0);
                        }
                    }
                    _ => {}
                }
            });
            LRESULT(0)
        }
        WM_KEYDOWN => {
            let vk = VIRTUAL_KEY(wparam.0 as u16);
            let ctrl = unsafe { GetAsyncKeyState(i32::from(VK_CONTROL.0)) < 0 };
            let shift = unsafe { GetAsyncKeyState(i32::from(VK_SHIFT.0)) < 0 };
            let ops = with_ui(|st| {
                let w = st.active_rect.right - st.active_rect.left;
                let cfg_snap = st.cfg();
                if vk == VK_ESCAPE {
                    if let ActiveFlyout::StartMenu(s) = &mut st.active {
                        if s.close_context_menu() {
                            st.redraw_active(255, 0);
                            return DeferredWinOps::default();
                        }
                        if s.cancel_middle_scroll() == StartAction::ReleaseRedraw {
                            st.shared.flyout_captured.store(false, Ordering::Release);
                            st.redraw_active(255, 0);
                            return DeferredWinOps {
                                release_capture: true,
                                ..Default::default()
                            };
                        }
                        if s.is_search_mode() {
                            s.clear_query(&st.search_index);
                            let mut ops = DeferredWinOps::default();
                            st.sync_caret_timer(&mut ops);
                            st.redraw_active(255, 0);
                            return ops;
                        }
                    } else if let ActiveFlyout::Clock(s) = &mut st.active {
                        if s.close_overlays() {
                            let mut ops = DeferredWinOps::default();
                            st.sync_caret_timer(&mut ops);
                            st.relayout_and_redraw_active();
                            return ops;
                        }
                    } else if let ActiveFlyout::Volume(s) = &mut st.active
                        && s.cancel_rename()
                    {
                        let mut ops = DeferredWinOps::default();
                        st.sync_caret_timer(&mut ops);
                        st.redraw_active(255, 0);
                        return ops;
                    } else if let ActiveFlyout::Mixer(s) = &mut st.active
                        && s.close_dropdowns()
                    {
                        let mut ops = DeferredWinOps::default();
                        st.sync_caret_timer(&mut ops);
                        st.redraw_active(255, 0);
                        return ops;
                    } else if let ActiveFlyout::Network(s) = &mut st.active
                        && s.close_context_menu()
                    {
                        st.redraw_active(255, 0);
                        return DeferredWinOps::default();
                    }
                    let prev = if matches!(st.active, ActiveFlyout::StartMenu(_))
                        && !st.prev_foreground.is_invalid()
                    {
                        Some(st.prev_foreground)
                    } else {
                        None
                    };
                    let mut ops = st.close_flyout();
                    ops.restore_foreground = prev;
                    return ops;
                }
                if let ActiveFlyout::StartMenu(s) = &mut st.active {
                    if !s.is_renaming_folder()
                        && ((vk == VK_UP && s.move_selection(-1)) || (vk == VK_DOWN && s.move_selection(1)))
                    {
                        st.redraw_active(255, 0);
                    } else if s.has_context_menu()
                        && let Some(act) = s.handle_context_menu_key(vk.0)
                    {
                        if let Some(launched) = s.take_launched_path() {
                            st.search_index.record_launch(&launched);
                        }
                        match act {
                            StartAction::TileOp | StartAction::ReleaseTileOp => {
                                s.apply_pending_tile_op(&st.search_index);
                                s.prewarm_icons(&mut st.renderer);
                                let mut ops = DeferredWinOps::default();
                                st.sync_caret_timer(&mut ops);
                                st.redraw_active(255, 0);
                                return ops;
                            }
                            StartAction::Close => return st.close_flyout(),
                            StartAction::Redraw => {
                                let mut ops = DeferredWinOps::default();
                                st.sync_caret_timer(&mut ops);
                                st.redraw_active(255, 0);
                                return ops;
                            }
                            _ => return DeferredWinOps::default(),
                        }
                    } else if vk == VK_RETURN && !s.is_renaming_folder() {
                        if s.launch_selected(ctrl) {
                            if let Some(launched) = s.take_launched_path() {
                                st.search_index.record_launch(&launched);
                            }
                            return st.close_flyout();
                        }
                    } else if s.on_key_down(vk.0, ctrl, shift, &st.search_index) {
                        let applied_tile = s.apply_pending_tile_op(&st.search_index);
                        if !applied_tile && s.search_pending {
                            st.search_worker.submit(SearchRequest {
                                generation: s.search_generation,
                                query: s.input.text.clone(),
                                filter: s.search_filter,
                                sort: s.search_sort,
                                drive_filter: s.drive_filter,
                                limit: SEARCH_RESULTS_LIMIT,
                            });
                        }
                        s.sync_search_scroll(&st.renderer, w);
                        let mut ops = DeferredWinOps::default();
                        st.sync_caret_timer(&mut ops);
                        st.redraw_active(255, 0);
                        return ops;
                    }
                } else if let ActiveFlyout::Clock(s) = &mut st.active {
                    let act = s.on_key_down(vk.0, ctrl, shift);
                    if !matches!(act, ClockAction::None) {
                        let mut ops = DeferredWinOps::default();
                        st.sync_caret_timer(&mut ops);
                        match act {
                            ClockAction::Redraw => st.redraw_active(255, 0),
                            ClockAction::ResizeRedraw => st.relayout_and_redraw_active(),
                            _ => {}
                        }
                        return ops;
                    }
                } else if let ActiveFlyout::Volume(s) = &mut st.active {
                    let act = s.on_key_down(vk.0, ctrl, shift, &cfg_snap);
                    if !matches!(act, VolumeAction::None) {
                        let mut ops = DeferredWinOps::default();
                        st.sync_caret_timer(&mut ops);
                        st.redraw_active(255, 0);
                        return ops;
                    }
                } else if let ActiveFlyout::Mixer(s) = &mut st.active {
                    let act = s.on_key_down(vk.0, ctrl, shift, &cfg_snap);
                    if !matches!(act, MixerAction::None) {
                        let mut ops = DeferredWinOps::default();
                        st.sync_caret_timer(&mut ops);
                        st.sync_sleep_badge();
                        st.redraw_active(255, 0);
                        return ops;
                    }
                } else if let ActiveFlyout::Language(s) = &mut st.active {
                    if (vk == VK_UP && s.move_selection(-1)) || (vk == VK_DOWN && s.move_selection(1)) {
                        st.redraw_active(255, 0);
                    } else if vk == VK_RETURN && s.activate_selected() {
                        return st.close_flyout();
                    }
                } else if let ActiveFlyout::ContextMenu(s) = &mut st.active {
                    if vk == VK_UP || vk == VK_DOWN {
                        let item_indices: Vec<usize> = s
                            .rows
                            .iter()
                            .enumerate()
                            .filter_map(|(i, r)| matches!(r, ContextMenuRow::Item { .. }).then_some(i))
                            .collect();
                        if !item_indices.is_empty() {
                            let next = match s.hover_idx.and_then(|h| item_indices.iter().position(|&i| i == h)) {
                                Some(pos) if vk == VK_DOWN => item_indices[(pos + 1) % item_indices.len()],
                                Some(pos) => item_indices[(pos + item_indices.len() - 1) % item_indices.len()],
                                None if vk == VK_DOWN => item_indices[0],
                                None => *item_indices.last().unwrap(),
                            };
                            s.hover_idx = Some(next);
                            st.redraw_active(255, 0);
                        }
                    } else if vk == VK_RETURN
                        && let Some(idx) = s.hover_idx
                        && let Some(ContextMenuRow::Item { action, .. }) = s.rows.get(idx).cloned()
                    {
                        return st.dispatch_context_menu_action(action);
                    }
                }
                DeferredWinOps::default()
            })
            .unwrap_or_default();
            ops.execute();
            LRESULT(0)
        }
        WM_CHAR => {
            if let Some(ch) = char::from_u32(wparam.0 as u32) {
                let ops = with_ui(|st| {
                    let mut ops = DeferredWinOps::default();
                    let w = st.active_rect.right - st.active_rect.left;
                    if let ActiveFlyout::StartMenu(s) = &mut st.active
                        && s.on_char(ch, &st.search_index)
                    {
                        if !s.is_renaming_folder() && s.search_pending {
                            st.search_worker.submit(SearchRequest {
                                generation: s.search_generation,
                                query: s.input.text.clone(),
                                filter: s.search_filter,
                                sort: s.search_sort,
                                drive_filter: s.drive_filter,
                                limit: SEARCH_RESULTS_LIMIT,
                            });
                        }
                        s.sync_search_scroll(&st.renderer, w);
                        st.sync_caret_timer(&mut ops);
                        st.redraw_active(255, 0);
                    } else if let ActiveFlyout::Clock(s) = &mut st.active
                        && s.on_char(ch)
                    {
                        st.redraw_active(255, 0);
                    } else if let ActiveFlyout::Volume(s) = &mut st.active
                        && s.on_char(ch)
                    {
                        st.redraw_active(255, 0);
                    } else if let ActiveFlyout::Mixer(s) = &mut st.active
                        && s.on_char(ch)
                    {
                        st.redraw_active(255, 0);
                    }
                    ops
                })
                .unwrap_or_default();
                ops.execute();
            }
            LRESULT(0)
        }
        WM_CAPTURECHANGED => {
            let _ = with_ui(|st| {
                st.shared.flyout_captured.store(false, Ordering::Release);
                let mut changed = false;
                match &mut st.active {
                    ActiveFlyout::Volume(s) => {
                        if s.drag_target.is_some() {
                            s.on_mouse_up();
                            changed = true;
                        }
                    }
                    ActiveFlyout::Mixer(s) => {
                        if s.is_dragging() {
                            s.on_mouse_up();
                            changed = true;
                        }
                    }
                    ActiveFlyout::Clock(s) => {
                        if matches!(s.on_mouse_up(), ClockAction::ResizeRedraw) {
                            changed = true;
                        }
                    }
                    ActiveFlyout::StartMenu(s) => {
                        if matches!(s.on_mouse_up(), StartAction::ReleaseRedraw | StartAction::ReleaseTileOp) {
                            s.apply_pending_tile_op(&st.search_index);
                            changed = true;
                        }
                        if s.cancel_middle_scroll() == StartAction::ReleaseRedraw {
                            changed = true;
                        }
                    }
                    ActiveFlyout::TrayOverflow(s) if s.drag_idx.is_some() => {
                        s.drag_idx = None;
                        s.drag_active = false;
                        changed = true;
                    }
                    _ => {}
                }
                if changed && st.anim_start.is_none() {
                    st.redraw_active(255, 0);
                }
            });
            LRESULT(0)
        }
        WM_SETCURSOR => {
            let (mid_dir, cursor_id) = with_ui(|st| {
                let w = st.active_rect.right - st.active_rect.left;
                let h = st.active_rect.bottom - st.active_rect.top;
                let mut pt = POINT::default();
                let have_pt = unsafe { GetCursorPos(&mut pt) }.is_ok();
                let lx = pt.x - st.active_rect.left;
                let ly = pt.y - st.active_rect.top;
                match &st.active {
                    ActiveFlyout::StartMenu(s) => {
                        if let Some(dir) = s.middle_scroll_dir() {
                            return (Some(dir), IDC_ARROW);
                        }
                        if have_pt && s.is_over_text_input_at(lx, ly, w, h) {
                            return (None, IDC_IBEAM);
                        }
                    }
                    ActiveFlyout::Clock(s) if have_pt && s.is_over_text_input_at(lx, ly, w) => {
                        return (None, IDC_IBEAM);
                    }
                    ActiveFlyout::TrayOverflow(s) if s.drag_active => {
                        return (None, IDC_HAND);
                    }
                    _ => {}
                }
                (None, IDC_ARROW)
            })
            .unwrap_or((None, IDC_ARROW));
            unsafe {
                if let Some(dir) = mid_dir
                    && let Some(cur) = autoscroll_v_cursor(dir)
                {
                    let _ = SetCursor(Some(cur));
                } else if let Ok(cur) = LoadCursorW(None, cursor_id) {
                    let _ = SetCursor(Some(cur));
                }
            }
            LRESULT(1)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// Builds crisp 32×32 ARGB browser-style vertical autoscroll cursors (neutral `▲ ● ▼`, up `▲`, down `▼`) once and caches them.
fn autoscroll_v_cursor(dir: i8) -> Option<HCURSOR> {
    static CURSORS: [OnceLock<isize>; 3] = [OnceLock::new(), OnceLock::new(), OnceLock::new()];
    let slot = match dir {
        d if d < 0 => 0usize,
        d if d > 0 => 2usize,
        _ => 1usize,
    };
    let raw = *CURSORS[slot].get_or_init(|| unsafe {
        const S: i32 = 32;
        let sdc = GetDC(None);
        if sdc.is_invalid() {
            return 0;
        }
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: S,
                biHeight: -S,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut c_void = std::ptr::null_mut();
        let Ok(color_bmp) = CreateDIBSection(Some(sdc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) else {
            let _ = ReleaseDC(None, sdc);
            return 0;
        };
        let _ = ReleaseDC(None, sdc);
        if bits.is_null() {
            let _ = DeleteObject(HGDIOBJ(color_bmp.0));
            return 0;
        }
        let buf = std::slice::from_raw_parts_mut(bits as *mut u8, (S * S * 4) as usize);
        buf.fill(0);

        let set_px = |buf: &mut [u8], x: i32, y: i32, r: u8, g: u8, b: u8, a: u8| {
            if (0..S).contains(&x) && (0..S).contains(&y) {
                let i = ((y * S + x) * 4) as usize;
                let af = u16::from(a);
                buf[i] = ((u16::from(b) * af) / 255) as u8;
                buf[i + 1] = ((u16::from(g) * af) / 255) as u8;
                buf[i + 2] = ((u16::from(r) * af) / 255) as u8;
                buf[i + 3] = a;
            }
        };

        let cx = 15.5f32;
        let cy = 15.5f32;
        // Center dot + translucent ring halo.
        for y in 0..S {
            for x in 0..S {
                let dx = x as f32 - cx;
                let dy = y as f32 - cy;
                let d = dx.hypot(dy);
                if d <= 2.3 {
                    set_px(buf, x, y, 22, 26, 34, 255);
                } else if d <= 3.6 {
                    set_px(buf, x, y, 255, 255, 255, 245);
                } else if (11.2..=12.6).contains(&d) {
                    set_px(buf, x, y, 255, 255, 255, 210);
                } else if (12.6..=13.5).contains(&d) {
                    set_px(buf, x, y, 22, 26, 34, 175);
                }
            }
        }
        let show_up = slot <= 1;
        let show_dn = slot >= 1;
        // Up triangle (y = 5..=9) and/or down triangle (y = 22..=26) with white outline + dark fill.
        for row in 0..=4i32 {
            let half = row;
            for dx in -(half + 1)..=(half + 1) {
                let is_outline = dx.abs() > half || row == 4;
                let (r, g, b, a) = if is_outline { (255, 255, 255, 245) } else { (22, 26, 34, 255) };
                if show_up {
                    set_px(buf, 16 + dx, 5 + row, r, g, b, a);
                }
                if show_dn {
                    set_px(buf, 16 + dx, 26 - row, r, g, b, a);
                }
            }
        }
        for dx in -4..=4i32 {
            if show_up {
                set_px(buf, 16 + dx, 9, 22, 26, 34, 255);
                set_px(buf, 16 + dx, 10, 255, 255, 255, 235);
            }
            if show_dn {
                set_px(buf, 16 + dx, 22, 22, 26, 34, 255);
                set_px(buf, 16 + dx, 21, 255, 255, 255, 235);
            }
        }

        let mask_bmp: HBITMAP = CreateBitmap(S, S, 1, 1, None);
        let ii = ICONINFO {
            fIcon: false.into(),
            xHotspot: 16,
            yHotspot: 16,
            hbmMask: mask_bmp,
            hbmColor: color_bmp,
        };
        let cur = CreateIconIndirect(&ii).ok();
        let _ = DeleteObject(HGDIOBJ(color_bmp.0));
        if !mask_bmp.is_invalid() {
            let _ = DeleteObject(HGDIOBJ(mask_bmp.0));
        }
        cur.map(|h| h.0 as isize).unwrap_or(0)
    });
    if raw == 0 {
        None
    } else {
        Some(HCURSOR(raw as *mut c_void))
    }
}

unsafe extern "system" fn preview_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_SETCURSOR => {
            unsafe {
                if let Ok(cur) = LoadCursorW(None, IDC_ARROW) {
                    let _ = SetCursor(Some(cur));
                }
            }
            LRESULT(1)
        }
        WM_MOUSEMOVE => {
            let (x, y) = unpack_xy(lparam);
            let _ = with_ui(|st| {
                if !st.preview_tracking_mouse {
                    st.preview_tracking_mouse = true;
                    track_mouse_leave(hwnd);
                }
                let changed = st.preview.on_mouse_move(x, y);
                if !st.preview.is_tooltip_only() {
                    st.preview.sync_live_peek(hwnd);
                }
                if changed && st.preview_anim_start.is_none() {
                    st.redraw_preview(255, 0);
                }
            });
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            let _ = with_ui(|st| {
                st.preview_tracking_mouse = false;
                if st.preview.clear_hover() && st.preview_anim_start.is_none() {
                    st.redraw_preview(255, 0);
                }
            });
            LRESULT(0)
        }
        WM_LBUTTONDOWN | WM_MBUTTONDOWN => {
            let (x, y) = unpack_xy(lparam);
            let middle = msg == WM_MBUTTONDOWN;
            let ops = with_ui(|st| {
                if middle && !st.cfg().middle_click_close_preview {
                    return DeferredWinOps::default();
                }
                match st.preview.on_click(x, y, middle) {
                    PreviewClickResult::Activated => {
                        st.shared.last_taskbar_click_ms.store(mono_ms(), Ordering::Release);
                        let mut ops = st.close_preview();
                        if matches!(st.active, ActiveFlyout::StartMenu(_)) {
                            let f_ops = st.close_flyout();
                            ops.hide_flyout = f_ops.hide_flyout;
                            ops.stop_live_timer = f_ops.stop_live_timer;
                            ops.stop_caret_timer = f_ops.stop_caret_timer;
                        }
                        ops
                    }
                    PreviewClickResult::CloseIndex(idx) => st.close_preview_item(idx),
                    PreviewClickResult::TogglePinIndex(idx) => {
                        if let Some(item) = st.preview.items.get_mut(idx) {
                            let res = crate::window_actions::toggle_pin_window(item.hwnd.0 as isize);
                            item.is_pinned = res.pinned;
                            st.redraw_preview(255, 0);
                        }
                        DeferredWinOps::default()
                    }
                    PreviewClickResult::MoveMonitorIndex(idx) => {
                        if let Some(item) = st.preview.items.get(idx) {
                            crate::window_actions::move_window_to_monitor_async(
                                item.hwnd.0 as isize,
                                crate::window_actions::MoveDestination::Next,
                            );
                        }
                        st.shared.last_taskbar_click_ms.store(mono_ms(), Ordering::Release);
                        st.close_preview()
                    }
                    PreviewClickResult::None => DeferredWinOps::default(),
                }
            })
            .unwrap_or_default();
            ops.execute();
            LRESULT(0)
        }
        WM_RBUTTONDOWN => LRESULT(0),
        WM_RBUTTONUP => {
            let (x, y) = unpack_xy(lparam);
            let ctx = with_ui(|st| {
                st.preview.clear_peek();
                let idx = st.preview.hit_card_index(x, y)?;
                let item = st.preview.items.get(idx)?;
                let sx = st.preview.window_rect.left + x;
                let sy = st.preview.window_rect.top + y;
                let cfg = st.cfg();
                let ru = cfg.ui_lang == "ru";
                let allow_tray = crate::tray_minimize::MinimizeToTrayMode::from_str(
                    &cfg.minimize_to_tray_mode,
                )
                .is_enabled();
                let allow_actions = cfg.window_actions_enabled && !cfg.paused;
                Some((
                    Arc::clone(&st.shared),
                    idx,
                    item.hwnd,
                    st.preview.items.len(),
                    sx,
                    sy,
                    allow_tray,
                    allow_actions,
                    ru,
                ))
            })
            .flatten();
            if let Some((shared, idx, target_hwnd, group_count, sx, sy, allow_tray, allow_actions, ru)) = ctx {
                shared.preview_menu_open.store(true, Ordering::Release);
                let action = previews::show_card_context_menu(
                    hwnd,
                    sx,
                    sy,
                    target_hwnd,
                    group_count,
                    allow_tray,
                    allow_actions,
                    ru,
                );
                shared.preview_menu_open.store(false, Ordering::Release);
                let ops = with_ui(|st| match action {
                    PreviewMenuAction::None => DeferredWinOps::default(),
                    PreviewMenuAction::Restore => {
                        previews::restore_target_window(target_hwnd);
                        st.shared.last_taskbar_click_ms.store(mono_ms(), Ordering::Release);
                        st.close_preview()
                    }
                    PreviewMenuAction::Minimize => {
                        previews::minimize_target_window(target_hwnd);
                        st.shared.last_taskbar_click_ms.store(mono_ms(), Ordering::Release);
                        st.close_preview()
                    }
                    PreviewMenuAction::MinimizeToTray => {
                        let mode = crate::tray_minimize::MinimizeToTrayMode::from_str(
                            &st.cfg().minimize_to_tray_mode,
                        );
                        let _ = crate::tray_minimize::hide_window(target_hwnd, mode);
                        st.shared.last_taskbar_click_ms.store(mono_ms(), Ordering::Release);
                        st.shared.request_rects_refresh();
                        st.close_preview()
                    }
                    PreviewMenuAction::TogglePin => {
                        let res = crate::window_actions::toggle_pin_window(target_hwnd.0 as isize);
                        if let Some(item) = st.preview.items.get_mut(idx) {
                            item.is_pinned = res.pinned;
                        }
                        st.redraw_preview(255, 0);
                        DeferredWinOps::default()
                    }
                    PreviewMenuAction::MoveToMonitor(mon_idx) => {
                        crate::window_actions::move_window_to_monitor_async(
                            target_hwnd.0 as isize,
                            crate::window_actions::MoveDestination::MonitorIndex(mon_idx),
                        );
                        st.shared.last_taskbar_click_ms.store(mono_ms(), Ordering::Release);
                        st.close_preview()
                    }
                    PreviewMenuAction::Maximize => {
                        previews::maximize_target_window(target_hwnd);
                        st.shared.last_taskbar_click_ms.store(mono_ms(), Ordering::Release);
                        st.close_preview()
                    }
                    PreviewMenuAction::CloseOne => st.close_preview_item(idx),
                    PreviewMenuAction::CloseAll => {
                        let hwnds: Vec<HWND> = st.preview.items.iter().map(|i| i.hwnd).collect();
                        for h in hwnds {
                            previews::close_target_window(h);
                        }
                        st.shared.last_taskbar_click_ms.store(mono_ms(), Ordering::Release);
                        st.shared.request_rects_refresh();
                        st.close_preview()
                    }
                })
                .unwrap_or_default();
                ops.execute();
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

// ============================================================================
// Ultra-lightweight Lock-Free Low-Level Input Hook Thread (<0.05ms per callback)
// ============================================================================

fn install_ll_hooks() {
    let (mouse_hook, kbd_hook) = unsafe {
        let mh = SetWindowsHookExW(WH_MOUSE_LL, Some(ll_mouse_proc), None, 0).unwrap_or_default();
        let kh = SetWindowsHookExW(WH_KEYBOARD_LL, Some(ll_kbd_proc), None, 0).unwrap_or_default();
        (mh, kh)
    };
    MOUSE_HOOK_RAW.store(mouse_hook.0 as isize, Ordering::Release);
    KBD_HOOK_RAW.store(kbd_hook.0 as isize, Ordering::Release);
}

fn run_input_hook_thread(shared: Arc<SharedFlyoutState>) {
    // Keep the lock-free WH_MOUSE_LL/WH_KEYBOARD_LL thread above normal UI apps (e.g. Taskmgr Prio 10-12)
    // so mouse movement never stalls waiting on LowLevelHooksTimeout.
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL);
    }
    let tid = unsafe { windows::Win32::System::Threading::GetCurrentThreadId() };
    shared.hook_thread_id.store(tid, Ordering::Release);

    if !shared.shutdown_requested.load(Ordering::Acquire) {
        install_ll_hooks();

        let mut msg = MSG::default();
        unsafe {
            while !shared.shutdown_requested.load(Ordering::Acquire)
                && GetMessageW(&mut msg, None, 0, 0).as_bool()
            {
                if msg.hwnd.is_invalid() && msg.message == WM_CMD_REINSTALL_HOOKS {
                    if !shared.shutdown_requested.load(Ordering::Acquire)
                        && !shared.manual_emergency_stop.load(Ordering::Acquire)
                        && MOUSE_HOOK_RAW.load(Ordering::Acquire) == 0
                        && KBD_HOOK_RAW.load(Ordering::Acquire) == 0
                    {
                        install_ll_hooks();
                        shared.ui_heartbeat_ms.store(mono_ms(), Ordering::Release);
                        shared.watchdog_armed.store(true, Ordering::Release);
                    }
                    continue;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            emergency_unhook_all();
        }
    }
    shared.hook_thread_id.store(0, Ordering::Release);
}

unsafe extern "system" fn ll_kbd_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0
        && let Some(shared) = SHARED.get()
    {
        let kb = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        // Ignore our own injected keys (0xE8 Win-mask) so they never mutate WIN_KEY_DOWN / WIN_COMBO_USED.
        if (kb.flags.0 & LLKHF_INJECTED_MASK) != 0 {
            return unsafe { CallNextHookEx(None, code, wparam, lparam) };
        }
        let vk = VIRTUAL_KEY(kb.vkCode as u16);
        let msg_u32 = wparam.0 as u32;

        // Emergency kill-switch hotkey: Ctrl+Alt+Shift+Backspace -> instant unhook + taskbar restore!
        if vk == VK_BACK && matches!(msg_u32, WM_KEYDOWN | WM_SYSKEYDOWN) {
            let ctrl = unsafe { GetAsyncKeyState(i32::from(VK_CONTROL.0)) < 0 };
            let alt = unsafe { GetAsyncKeyState(i32::from(VK_MENU.0)) < 0 };
            let shift = unsafe { GetAsyncKeyState(i32::from(VK_SHIFT.0)) < 0 };
            if ctrl && alt && shift {
                shared.manual_emergency_stop.store(true, Ordering::Release);
                emergency_recovery_now(shared, "hotkey Ctrl+Alt+Shift+Backspace");
                return LRESULT(1);
            }
        }

        if is_kind_enabled(shared, FlyoutKind::StartMenu) {
            let is_win = vk == VK_LWIN || vk == VK_RWIN;
            if is_win {
                if matches!(msg_u32, WM_KEYDOWN | WM_SYSKEYDOWN) {
                    if !WIN_KEY_DOWN.swap(true, Ordering::AcqRel) {
                        WIN_COMBO_USED.store(false, Ordering::Release);
                    }
                } else if matches!(msg_u32, WM_KEYUP | WM_SYSKEYUP) {
                    let was_down = WIN_KEY_DOWN.swap(false, Ordering::AcqRel);
                    let combo = WIN_COMBO_USED.swap(false, Ordering::AcqRel);
                    let shift_held = unsafe { GetAsyncKeyState(i32::from(VK_SHIFT.0)) < 0 };
                    if was_down && !combo && !shift_held {
                        // Inject unassigned mask key (0xE8) while Win is still logically held so Explorer
                        // cancels native Start, then let the real Win KEYUP pass through so Win never sticks.
                        inject_win_mask_key();
                        let hwnd = HWND(shared.flyout_hwnd.load(Ordering::Acquire) as *mut c_void);
                        if !hwnd.is_invalid() {
                            unsafe {
                                let _ = PostMessageW(
                                    Some(hwnd),
                                    WM_CMD_OPEN_START_AT_CURSOR,
                                    WPARAM(0),
                                    LPARAM(0),
                                );
                            }
                        }
                    }
                }
            } else if WIN_KEY_DOWN.load(Ordering::Acquire) && matches!(msg_u32, WM_KEYDOWN | WM_SYSKEYDOWN) {
                WIN_COMBO_USED.store(true, Ordering::Release);
            }
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

unsafe extern "system" fn ll_mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // Ultra-fast lock-free path (<0.05ms, zero mutexes, zero RwLocks).
    if code < 0 {
        return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    }
    let msg_u32 = wparam.0 as u32;
    if msg_u32 == WM_LBUTTONUP {
        if SUPPRESS_NEXT_LBUTTONUP.swap(false, Ordering::AcqRel) {
            TRAY_DRAG_ACTIVE.store(false, Ordering::Release);
            return LRESULT(1);
        }
        if TRAY_DRAG_ACTIVE.swap(false, Ordering::AcqRel)
            && let Some(shared) = SHARED.get()
        {
            let ms = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
            let pt = ms.pt;
            let sx = TRAY_DRAG_START_X.load(Ordering::Acquire);
            let sy = TRAY_DRAG_START_Y.load(Ordering::Acquire);
            if ((pt.x - sx).abs() > 10 || (pt.y - sy).abs() > 10)
                && shared.hook_rects.try_read().is_some_and(|snap| {
                    snap.chevron.contains(pt)
                        || (!snap.taskbar.contains(pt) && !snap.notify.contains(pt))
                })
            {
                shared.tray_demote_x.store(sx, Ordering::Release);
                shared.tray_demote_y.store(sy, Ordering::Release);
                let hwnd = HWND(shared.flyout_hwnd.load(Ordering::Acquire) as *mut c_void);
                if !hwnd.is_invalid() {
                    unsafe {
                        let _ = PostMessageW(Some(hwnd), WM_CMD_TRAY_DRAG_DEMOTE, WPARAM(0), LPARAM(0));
                    }
                }
            }
        }
        return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    }
    if msg_u32 == WM_RBUTTONUP {
        if SUPPRESS_NEXT_RBUTTONUP.swap(false, Ordering::AcqRel) {
            return LRESULT(1);
        }
        return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    }
    if msg_u32 == WM_MBUTTONUP {
        if SUPPRESS_NEXT_MBUTTONUP.swap(false, Ordering::AcqRel) {
            return LRESULT(1);
        }
        return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    }
    if msg_u32 == WM_MOUSEWHEEL {
        if let Some(shared) = SHARED.get() {
            let ms = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
            let pt = ms.pt;
            if shared.flyout_visible.load(Ordering::Acquire) {
                let ar = RECT {
                    left: shared.active_l.load(Ordering::Acquire),
                    top: shared.active_t.load(Ordering::Acquire),
                    right: shared.active_r.load(Ordering::Acquire),
                    bottom: shared.active_b.load(Ordering::Acquire),
                };
                if pt_in_rect(pt, ar) {
                    let hwnd = HWND(shared.flyout_hwnd.load(Ordering::Acquire) as *mut c_void);
                    if !hwnd.is_invalid() {
                        let lp = (((pt.y as u16) as usize) << 16) | ((pt.x as u16) as usize);
                        unsafe {
                            let _ = PostMessageW(
                                Some(hwnd),
                                WM_MOUSEWHEEL,
                                WPARAM(ms.mouseData as usize),
                                LPARAM(lp as isize),
                            );
                        }
                        return LRESULT(1);
                    }
                }
            }

            let flags = shared.enabled_flags.load(Ordering::Acquire);
            if (flags & FLAG_PAUSED) == 0
                && (flags & FLAG_DISPLAYS) != 0
                && unsafe { GetAsyncKeyState(i32::from(VK_SHIFT.0)) >= 0 }
                && let Some(snap) = shared.hook_rects.try_read()
            {
                let on_primary_disp = snap.displays_icon.contains(pt)
                    && previews::is_point_on_taskbar_surface(pt.x, pt.y);
                let on_mirror_disp = !on_primary_disp
                    && snap.mirror_displays_icon.contains(pt)
                    && previews::is_point_on_mirror_surface(pt.x, pt.y);
                if on_primary_disp || on_mirror_disp {
                    let hwnd = HWND(shared.flyout_hwnd.load(Ordering::Acquire) as *mut c_void);
                    if !hwnd.is_invalid() {
                        let delta_u16 = (ms.mouseData >> 16) as u16;
                        let lp = (((pt.y as i16 as u16) as usize) << 16)
                            | ((pt.x as i16 as u16) as usize);
                        unsafe {
                            let _ = PostMessageW(
                                Some(hwnd),
                                WM_CMD_WHEEL_BRIGHTNESS,
                                WPARAM(delta_u16 as usize),
                                LPARAM(lp as isize),
                            );
                        }
                        return LRESULT(1);
                    }
                }
            }

            if (flags & FLAG_PAUSED) == 0
                && (flags & FLAG_WHEEL_VOL_ICON) != 0
                && unsafe { GetAsyncKeyState(i32::from(VK_SHIFT.0)) >= 0 }
                && let Some(snap) = shared.hook_rects.try_read()
            {
                let on_primary_vol =
                    snap.volume.contains(pt) && previews::is_point_on_taskbar_surface(pt.x, pt.y);
                let on_mirror_vol = !on_primary_vol
                    && snap.mirror_volume.contains(pt)
                    && previews::is_point_on_mirror_surface(pt.x, pt.y);
                let on_empty_bar = !on_primary_vol
                    && !on_mirror_vol
                    && (flags & FLAG_WHEEL_TASKBAR_EMPTY) != 0
                    && snap.empty_taskbar.contains(pt)
                    && !snap.notify.contains(pt)
                    && !snap.mirror.contains(pt)
                    && previews::is_point_on_taskbar_surface(pt.x, pt.y);

                if on_primary_vol || on_mirror_vol || on_empty_bar {
                    let hwnd = HWND(shared.flyout_hwnd.load(Ordering::Acquire) as *mut c_void);
                    if !hwnd.is_invalid() {
                        let delta_u16 = (ms.mouseData >> 16) as u16;
                        let lp = (((pt.y as i16 as u16) as usize) << 16)
                            | ((pt.x as i16 as u16) as usize);
                        unsafe {
                            let _ = PostMessageW(
                                Some(hwnd),
                                WM_CMD_WHEEL_VOLUME,
                                WPARAM(delta_u16 as usize),
                                LPARAM(lp as isize),
                            );
                        }
                        return LRESULT(1);
                    }
                }
            }
        }
        return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    }
    if msg_u32 == WM_MOUSEMOVE {
        if let Some(shared) = SHARED.get()
            && !shared.hover_poll_active.load(Ordering::Relaxed)
            && (are_previews_enabled(shared) || shared.flyout_visible.load(Ordering::Relaxed))
        {
            let ms = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
            let pt = ms.pt;
            if shared.hook_rects.try_read().is_some_and(|snap| {
                snap.taskbar.contains(pt) || snap.notify.contains(pt) || snap.mirror.contains(pt)
            }) && !shared.hover_poll_active.swap(true, Ordering::AcqRel)
            {
                let hwnd = HWND(shared.flyout_hwnd.load(Ordering::Acquire) as *mut c_void);
                if !hwnd.is_invalid() {
                    unsafe {
                        let _ = PostMessageW(Some(hwnd), WM_CMD_HOVER_CHECK, WPARAM(0), LPARAM(0));
                    }
                }
            }
        }
        return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    }
    let is_down = matches!(
        msg_u32,
        WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN
    );
    if !is_down {
        return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    }

    let ms = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
    let pt = ms.pt;
    let Some(shared) = SHARED.get() else {
        return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    };

    let flyout_open = shared.flyout_visible.load(Ordering::Acquire);
    let preview_open = shared.preview_visible.load(Ordering::Acquire);

    // Lock-free atomic bounds check: if click is inside our visible flyout (or pointer is captured for drag), pass normally.
    if flyout_open {
        if shared.flyout_captured.load(Ordering::Acquire) {
            return unsafe { CallNextHookEx(None, code, wparam, lparam) };
        }
        let ar = RECT {
            left: shared.active_l.load(Ordering::Acquire),
            top: shared.active_t.load(Ordering::Acquire),
            right: shared.active_r.load(Ordering::Acquire),
            bottom: shared.active_b.load(Ordering::Acquire),
        };
        if pt_in_rect(pt, ar) {
            return unsafe { CallNextHookEx(None, code, wparam, lparam) };
        }
    }

    // Wait-free seqlock snapshot for taskbar hit targets (0 locks, <50ns).
    // Check multi-window taskbar group click BEFORE dismissing preview so clicking the same group toggles cleanly.
    let mut in_mirror = false;
    if let Some(snap) = shared.hook_rects.try_read() {
        in_mirror = snap.mirror.contains(pt);
        let shift_held = unsafe { GetAsyncKeyState(i32::from(VK_SHIFT.0)) < 0 };
        let flags = shared.enabled_flags.load(Ordering::Acquire);
        let paused = (flags & FLAG_PAUSED) != 0;

        if msg_u32 == WM_MBUTTONDOWN
            && !shift_held
            && !paused
            && (flags & FLAG_MID_MUTE_VOL) != 0
        {
            let hit_primary_vol = !in_mirror
                && snap.volume.contains(pt)
                && previews::is_point_on_taskbar_surface(pt.x, pt.y);
            let hit_mirror_vol = in_mirror
                && snap.mirror_volume.contains(pt)
                && previews::is_point_on_mirror_surface(pt.x, pt.y);
            if hit_primary_vol || hit_mirror_vol {
                let hwnd = HWND(shared.flyout_hwnd.load(Ordering::Acquire) as *mut c_void);
                if !hwnd.is_invalid() {
                    SUPPRESS_NEXT_MBUTTONUP.store(true, Ordering::Release);
                    let lp = (((pt.y as i16 as u16) as usize) << 16)
                        | ((pt.x as i16 as u16) as usize);
                    unsafe {
                        let _ = PostMessageW(
                            Some(hwnd),
                            WM_CMD_MIDDLE_MUTE_VOLUME,
                            WPARAM(0),
                            LPARAM(lp as isize),
                        );
                    }
                    return LRESULT(1);
                }
            }
        }
        let hit_kind = if msg_u32 == WM_LBUTTONDOWN && !shift_held {
            snap.hit_flyout(pt)
        } else {
            None
        };
        let in_taskbar = snap.taskbar.contains(pt);
        let hit_multi_group = msg_u32 == WM_LBUTTONDOWN
            && !shift_held
            && hit_kind.is_none()
            && are_previews_enabled(shared)
            && snap.multi_buttons.contains(pt);

        // Verify Z-order surface only when a click lands in a taskbar rect so fullscreen
        // apps/videos and overlapping windows never get intercepted by a hidden taskbar.
        if !in_mirror
            && (hit_kind.is_some() || hit_multi_group || in_taskbar)
            && previews::is_point_on_taskbar_surface(pt.x, pt.y)
        {
            if let Some(kind) = hit_kind {
                if matches!(kind, FlyoutKind::Volume | FlyoutKind::Network)
                    && is_kind_enabled(shared, kind)
                {
                    // Live-verify on UI thread (<0.2ms) so dynamic tray icons (e.g. Task Manager)
                    // shifting into Volume/Network's old slot are never misrouted.
                    shared.anchor_x.store(pt.x, Ordering::Release);
                    shared.anchor_y.store(pt.y, Ordering::Release);
                    let hwnd = HWND(shared.flyout_hwnd.load(Ordering::Acquire) as *mut c_void);
                    if !hwnd.is_invalid() {
                        SUPPRESS_NEXT_LBUTTONUP.store(true, Ordering::Release);
                        unsafe {
                            let _ = PostMessageW(
                                Some(hwnd),
                                WM_CMD_LIVE_TRAY_CLICK,
                                WPARAM(kind as usize),
                                LPARAM(0),
                            );
                        }
                        return LRESULT(1);
                    }
                } else if try_open_from_mirror(kind, pt.x, pt.y) {
                    SUPPRESS_NEXT_LBUTTONUP.store(true, Ordering::Release);
                    return LRESULT(1);
                }
            }
            if hit_multi_group {
                let hwnd = HWND(shared.flyout_hwnd.load(Ordering::Acquire) as *mut c_void);
                if !hwnd.is_invalid() {
                    SUPPRESS_NEXT_LBUTTONUP.store(true, Ordering::Release);
                    unsafe {
                        let _ = PostMessageW(
                            Some(hwnd),
                            WM_CMD_TOGGLE_GROUP_PREVIEW,
                            WPARAM(pt.x as usize),
                            LPARAM(pt.y as isize),
                        );
                    }
                    return LRESULT(1);
                }
            }
            // Arm visible-tray-icon drag onto `^` chevron (passes normal clicks through untouched).
            if msg_u32 == WM_LBUTTONDOWN
                && !shift_held
                && !paused
                && snap.notify.contains(pt)
                && hit_kind.is_none()
            {
                TRAY_DRAG_START_X.store(pt.x, Ordering::Release);
                TRAY_DRAG_START_Y.store(pt.y, Ordering::Release);
                TRAY_DRAG_ACTIVE.store(true, Ordering::Release);
            }
            // Immediately hide any hover tooltip/preview on right-click over taskbar/tray so it never
            // floats over either our Liquid Glass menu or a Shift+Right-click native Windows menu.
            if msg_u32 == WM_RBUTTONDOWN && (in_taskbar || snap.notify.contains(pt)) {
                shared.last_taskbar_click_ms.store(mono_ms(), Ordering::Release);
                if preview_open {
                    let hwnd = HWND(shared.flyout_hwnd.load(Ordering::Acquire) as *mut c_void);
                    if !hwnd.is_invalid() {
                        unsafe {
                            let _ = PostMessageW(Some(hwnd), WM_CMD_CLOSE, WPARAM(0), LPARAM(0));
                        }
                    }
                }
            }
            // Right-click on taskbar surface (without Shift) -> unified Liquid Glass context menu.
            // Shift+Right-click always passes through to native Windows menus.
            if msg_u32 == WM_RBUTTONDOWN && !shift_held && !paused {
                let ctx_tag = if snap.clock.contains(pt) {
                    Some(CTX_TAG_CLOCK)
                } else if snap.network.contains(pt) {
                    Some(CTX_TAG_NETWORK)
                } else if snap.volume.contains(pt) {
                    Some(CTX_TAG_VOLUME)
                } else if snap.language.contains(pt) {
                    Some(CTX_TAG_LANGUAGE)
                } else if snap.chevron.contains(pt) {
                    Some(CTX_TAG_OVERFLOW_BTN)
                } else if snap.notify.contains(pt) {
                    Some(CTX_TAG_TRAY_ICON)
                } else if snap.start.contains(pt) {
                    None
                } else if in_taskbar {
                    Some(CTX_TAG_TASKBAR_AUTO)
                } else {
                    None
                };
                if let Some(tag) = ctx_tag {
                    let hwnd = HWND(shared.flyout_hwnd.load(Ordering::Acquire) as *mut c_void);
                    if !hwnd.is_invalid() {
                        shared.ctx_x.store(pt.x, Ordering::Release);
                        shared.ctx_y.store(pt.y, Ordering::Release);
                        SUPPRESS_NEXT_RBUTTONUP.store(true, Ordering::Release);
                        unsafe {
                            let _ = PostMessageW(
                                Some(hwnd),
                                WM_CMD_OPEN_CONTEXT_MENU,
                                WPARAM(tag),
                                LPARAM(0),
                            );
                        }
                        return LRESULT(1);
                    }
                }
            }
            // Any click on a single-window taskbar icon triggers a short preview cooldown and clears stuck native thumbnails.
            if in_taskbar {
                shared.last_taskbar_click_ms.store(mono_ms(), Ordering::Release);
                if are_previews_enabled(shared) {
                    previews::dismiss_native_thumbnail_if_visible();
                }
            }
        }
    }

    // Close preview immediately on any click outside its card bounds (unless right-click context menu is active).
    if preview_open && !shared.preview_menu_open.load(Ordering::Acquire) {
        let pr = RECT {
            left: shared.preview_l.load(Ordering::Acquire),
            top: shared.preview_t.load(Ordering::Acquire),
            right: shared.preview_r.load(Ordering::Acquire),
            bottom: shared.preview_b.load(Ordering::Acquire),
        };
        if !pt_in_rect(pt, pr) {
            let hwnd = HWND(shared.flyout_hwnd.load(Ordering::Acquire) as *mut c_void);
            if !hwnd.is_invalid() {
                unsafe {
                    let _ = PostMessageW(Some(hwnd), WM_CMD_CLOSE, WPARAM(0), LPARAM(0));
                }
            }
        }
    }

    // Click landed anywhere outside our open flyout -> dismiss immediately!
    // Skip pre-closing when clicking a secondary tray mirror so `tray_mirror.rs` can transfer in 1 click.
    if flyout_open && !in_mirror {
        let hwnd = HWND(shared.flyout_hwnd.load(Ordering::Acquire) as *mut c_void);
        if !hwnd.is_invalid() {
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_CMD_CLOSE, WPARAM(0), LPARAM(0));
            }
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

struct ThreadInputGuard {
    cur_tid: u32,
    target_tid: u32,
    attached: bool,
}

impl ThreadInputGuard {
    fn attach(cur_tid: u32, target_hwnd: HWND) -> Self {
        if target_hwnd.is_invalid() || win32_api::is_hung_window(target_hwnd) {
            return Self {
                cur_tid,
                target_tid: 0,
                attached: false,
            };
        }
        let target_tid = unsafe { GetWindowThreadProcessId(target_hwnd, None) };
        let attached = target_tid != 0
            && target_tid != cur_tid
            && unsafe { AttachThreadInput(cur_tid, target_tid, true).as_bool() };
        Self {
            cur_tid,
            target_tid,
            attached,
        }
    }
}

impl Drop for ThreadInputGuard {
    fn drop(&mut self) {
        if self.attached {
            unsafe {
                let _ = AttachThreadInput(self.cur_tid, self.target_tid, false);
            }
        }
    }
}

fn force_foreground(hwnd: HWND) {
    unsafe {
        let _ = AllowSetForegroundWindow(ASFW_ANY);
        let cur_tid = GetCurrentThreadId();
        let fg = GetForegroundWindow();
        {
            let _guard = ThreadInputGuard::attach(cur_tid, fg);
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = BringWindowToTop(hwnd);
            let _ = SetForegroundWindow(hwnd);
            let _ = SetActiveWindow(hwnd);
            let _ = SetFocus(Some(hwnd));
        }

        if GetForegroundWindow() != hwnd {
            let shell = GetShellWindow();
            if shell != fg {
                let _guard = ThreadInputGuard::attach(cur_tid, shell);
                let _ = BringWindowToTop(hwnd);
                let _ = SetForegroundWindow(hwnd);
                let _ = SetActiveWindow(hwnd);
                let _ = SetFocus(Some(hwnd));
            }
        }
    }
}

pub fn classify_tray_tooltip(raw: &str) -> Option<FlyoutKind> {
    let lower = raw.to_lowercase();
    if lower.contains("динамик")
        || lower.contains("колонк")
        || lower.contains("наушник")
        || lower.contains("громкост")
        || lower.contains("без звука")
        || lower.contains("звук")
        || lower.contains("speaker")
        || lower.contains("volume")
        || lower.contains("audio")
        || lower.contains("headphone")
        || lower.contains("headset")
        || lower.contains("sound")
    {
        return Some(FlyoutKind::Volume);
    }
    if lower.contains("сеть")
        || lower.contains("интернет")
        || lower.contains("доступ к интернету")
        || lower.contains("без доступа")
        || lower.contains("подключение")
        || lower.contains("network")
        || lower.contains("internet")
        || lower.contains("wi-fi")
        || lower.contains("wifi")
        || lower.contains("ethernet")
    {
        return Some(FlyoutKind::Network);
    }
    None
}

#[repr(C)]
#[derive(Default)]
struct TbButtonHit64 {
    i_bitmap: i32,
    id_command: i32,
    fs_state: u8,
    fs_style: u8,
    _pad: [u8; 6],
    dw_data: usize,
    i_string: isize,
}

fn collect_tray_toolbar_targets(tb: HWND, volume_rects: &mut Vec<RECT>, network_rects: &mut Vec<RECT>) {
    unsafe {
        let mut pid = 0u32;
        GetWindowThreadProcessId(tb, Some(&mut pid));
        if pid == 0 {
            return;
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
            return;
        }
        let count = count_res.min(48);
        let Ok(proc_h) = OpenProcess(PROCESS_VM_OPERATION | PROCESS_VM_READ, false, pid) else {
            return;
        };
        let remote = VirtualAllocEx(proc_h, None, 1024, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE);
        if remote.is_null() {
            let _ = CloseHandle(proc_h);
            return;
        }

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
            let mut btn = TbButtonHit64::default();
            if ReadProcessMemory(
                proc_h,
                remote,
                (&mut btn as *mut TbButtonHit64) as *mut c_void,
                std::mem::size_of::<TbButtonHit64>(),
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
            let mut item_rc = RECT::default();
            if ReadProcessMemory(
                proc_h,
                remote,
                (&mut item_rc as *mut RECT) as *mut c_void,
                std::mem::size_of::<RECT>(),
                None,
            )
            .is_err()
                || item_rc.right <= item_rc.left
                || item_rc.bottom <= item_rc.top
            {
                continue;
            }
            let mut tl = POINT {
                x: item_rc.left,
                y: item_rc.top,
            };
            let mut br = POINT {
                x: item_rc.right,
                y: item_rc.bottom,
            };
            let _ = ClientToScreen(tb, &mut tl);
            let _ = ClientToScreen(tb, &mut br);
            let screen_rc = RECT {
                left: tl.x,
                top: tl.y,
                right: br.x,
                bottom: br.y,
            };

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

            let kind = classify_tray_tooltip(&tooltip).or_else(|| {
                // Background STA thread fallback when TB_GETBUTTONTEXTW is empty (never on UI thread or WH_MOUSE_LL).
                let cx = (screen_rc.left + screen_rc.right) / 2;
                let cy = (screen_rc.top + screen_rc.bottom) / 2;
                win32_api::accessible_name_at(cx, cy)
                    .and_then(|name| classify_tray_tooltip(&name))
            });

            match kind {
                Some(FlyoutKind::Volume) => volume_rects.push(screen_rc),
                Some(FlyoutKind::Network) => network_rects.push(screen_rc),
                _ => {}
            }
        }

        let _ = VirtualFreeEx(proc_h, remote, 0, MEM_RELEASE);
        let _ = CloseHandle(proc_h);
    }
}

fn inject_win_mask_key() {
    let inputs = [
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(0xE8),
                    ..Default::default()
                },
            },
        },
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(0xE8),
                    dwFlags: KEYEVENTF_KEYUP,
                    ..Default::default()
                },
            },
        },
    ];
    unsafe {
        let _ = SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
    }
}

fn refresh_hit_rects(shared: &SharedFlyoutState) {
    let mut cached = CachedHitRects::default();
    let mut empty_candidate_bars: Vec<RECT> = Vec::new();
    let mut blocked_rects: Vec<RECT> = Vec::new();
    let mut taskbars = win32_api::enumerate_taskbar_windows();
    // Ensure primary monitor taskbars come first so default anchors always prefer primary display.
    taskbars.sort_by_key(|&(_, is_primary)| !is_primary);
    for (tray, is_primary) in taskbars {
        let bar_rect = win32_api::get_window_rect(tray);
        if let Some(r) = bar_rect {
            cached.taskbar_rects.push(r);
        }
        // Collect all visible non-tasklist children on this taskbar (Start, Search, TaskView, News,
        // TrayNotifyWnd, ClockButton, toolbars) so `taskbar_empty` never hijacks any taskbar widget.
        unsafe {
            let mut child = HWND::default();
            for _ in 0..32 {
                child = FindWindowExW(
                    Some(tray),
                    if child.is_invalid() { None } else { Some(child) },
                    PCWSTR::null(),
                    PCWSTR::null(),
                )
                .unwrap_or_default();
                if child.is_invalid() {
                    break;
                }
                if !IsWindowVisible(child).as_bool() {
                    continue;
                }
                let cls = win32_api::get_class_name(child);
                if matches!(cls.as_str(), "ReBarWindow32" | "WorkerW" | "MSTaskListWClass") {
                    if cls == "ReBarWindow32" {
                        let mut sub = HWND::default();
                        for _ in 0..16 {
                            sub = FindWindowExW(
                                Some(child),
                                if sub.is_invalid() { None } else { Some(sub) },
                                PCWSTR::null(),
                                PCWSTR::null(),
                            )
                            .unwrap_or_default();
                            if sub.is_invalid() {
                                break;
                            }
                            if IsWindowVisible(sub).as_bool()
                                && win32_api::get_class_name(sub) != "MSTaskSwWClass"
                                && let Some(sr) = win32_api::get_window_rect(sub)
                            {
                                blocked_rects.push(sr);
                            }
                        }
                    }
                    continue;
                }
                if let Some(cr) = win32_api::get_window_rect(child) {
                    blocked_rects.push(cr);
                }
            }
        }
        if let Some(start) = win32_api::find_child_by_class(tray, "Start")
            && unsafe { IsWindowVisible(start).as_bool() }
            && let Some(r) = win32_api::get_window_rect(start)
        {
            cached.start_rects.push(r);
        }
        let tl_hwnd = if is_primary {
            win32_api::find_child_by_class(tray, "ReBarWindow32")
                .and_then(|r| win32_api::find_child_by_class(r, "MSTaskSwWClass"))
                .and_then(|s| win32_api::find_child_by_class(s, "MSTaskListWClass"))
        } else {
            win32_api::find_child_by_class(tray, "WorkerW")
                .and_then(|w| win32_api::find_child_by_class(w, "MSTaskListWClass"))
        }
        .or_else(|| win32_api::find_child_by_class(tray, "MSTaskListWClass"));
        if let Some(tl) = tl_hwnd {
            if let Some(r) = bar_rect {
                empty_candidate_bars.push(r);
            }
            if let Some(r) = win32_api::get_window_rect(tl) {
                cached.tasklist_rects.push(r);
            }
            cached
                .taskbar_buttons
                .extend(win32_api::enumerate_tasklist_buttons(tl));
        }
        if is_primary {
            if let Some(notify) = win32_api::find_child_by_class(tray, "TrayNotifyWnd")
                && unsafe { IsWindowVisible(notify).as_bool() }
            {
                if let Some(nr) = win32_api::get_window_rect(notify) {
                    cached.notify_rects.push(nr);
                }
                if let Some(clk) = win32_api::find_child_by_class(notify, "TrayClockWClass")
                    && unsafe { IsWindowVisible(clk).as_bool() }
                    && let Some(r) = win32_api::get_window_rect(clk)
                {
                    cached.clock_rects.push(r);
                }
                if let Some(chev) = win32_api::find_child_by_class(notify, "Button")
                    && unsafe { IsWindowVisible(chev).as_bool() }
                    && let Some(r) = win32_api::get_window_rect(chev)
                {
                    cached.chevron_rects.push(r);
                }
                if let Some(lang) = win32_api::find_child_by_class(notify, "TrayInputIndicatorWClass")
                    && unsafe { IsWindowVisible(lang).as_bool() }
                    && let Some(r) = win32_api::get_window_rect(lang)
                {
                    cached.language_rects.push(r);
                }
                for tb in tray_overflow::find_all_tray_toolbars(notify) {
                    collect_tray_toolbar_targets(tb, &mut cached.volume_rects, &mut cached.network_rects);
                }
            }
        } else if let Some(clk) = win32_api::find_child_by_class(tray, "ClockButton")
            && unsafe { IsWindowVisible(clk).as_bool() }
            && let Some(r) = win32_api::get_window_rect(clk)
        {
            cached.clock_rects.push(r);
        }
    }
    let multi_rects: Vec<RECT> = cached
        .taskbar_buttons
        .iter()
        .filter(|b| {
            b.has_popup
                && (previews::is_multi_window_label(&b.label)
                    || previews::find_windows_for_taskbar_button(&b.label).len() > 1)
        })
        .map(|b| b.rect)
        .collect();
    let mirror_mappings = crate::tray_mirror::current_mirror_mappings();
    let mirror_rects: Vec<RECT> = mirror_mappings.iter().map(|&(_, dst)| dst).collect();
    let mirror_volume_rects =
        wheel_volume::project_volume_rects_to_mirrors(&cached.volume_rects, &mirror_mappings);
    let displays_icon_rects: Vec<RECT> = crate::ipc_tray::displays_tray_icon_rect()
        .into_iter()
        .collect();
    let mirror_displays_icon_rects =
        wheel_volume::project_volume_rects_to_mirrors(&displays_icon_rects, &mirror_mappings);
    blocked_rects.extend(cached.taskbar_buttons.iter().map(|b| b.rect));
    blocked_rects.extend(cached.notify_rects.iter().copied());
    blocked_rects.extend(cached.clock_rects.iter().copied());
    blocked_rects.extend(cached.start_rects.iter().copied());
    blocked_rects.extend(mirror_rects.iter().copied());
    let empty_taskbar_rects =
        wheel_volume::compute_empty_taskbar_rects(&empty_candidate_bars, &blocked_rects);
    shared.hook_rects.store(HookRectSnapshot::from_cached(
        &cached,
        &multi_rects,
        &mirror_rects,
        &mirror_volume_rects,
        &displays_icon_rects,
        &mirror_displays_icon_rects,
        &empty_taskbar_rects,
    ));
    if let Ok(mut g) = shared.rects.write() {
        *g = cached;
    }
    shared.buttons_gen.fetch_add(1, Ordering::AcqRel);
}

fn register_flyout_classes() {
    unsafe {
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        let arrow = LoadCursorW(None, IDC_ARROW).unwrap_or_default();
        let wc1 = WNDCLASSW {
            style: CS_DBLCLKS,
            lpfnWndProc: Some(flyout_wnd_proc),
            hInstance: hinst.into(),
            hCursor: arrow,
            lpszClassName: FLYOUT_CLASS,
            ..Default::default()
        };
        let _ = RegisterClassW(&wc1);
        let wc2 = WNDCLASSW {
            lpfnWndProc: Some(preview_wnd_proc),
            hInstance: hinst.into(),
            hCursor: arrow,
            lpszClassName: PREVIEW_CLASS,
            ..Default::default()
        };
        let _ = RegisterClassW(&wc2);
        let wc3 = WNDCLASSW {
            lpfnWndProc: Some(sleep_badge_wnd_proc),
            hInstance: hinst.into(),
            hCursor: arrow,
            lpszClassName: SLEEP_BADGE_CLASS,
            ..Default::default()
        };
        let _ = RegisterClassW(&wc3);
    }
}

unsafe extern "system" fn sleep_badge_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_LBUTTONDOWN {
        let _ = with_ui(|st| {
            let mut rc = RECT::default();
            if unsafe { windows::Win32::UI::WindowsAndMessaging::GetWindowRect(hwnd, &mut rc) }.is_ok() {
                st.shared
                    .anchor_x
                    .store((rc.left + rc.right) / 2, Ordering::Release);
                st.shared.anchor_y.store(rc.bottom, Ordering::Release);
            }
            if !st.flyout_hwnd.is_invalid() {
                unsafe {
                    let _ = PostMessageW(
                        Some(st.flyout_hwnd),
                        WM_CMD_OPEN,
                        WPARAM(FlyoutKind::Mixer as usize),
                        LPARAM(0),
                    );
                }
            }
        });
        return LRESULT(0);
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn create_hidden_owner_window() -> HWND {
    // Hidden WS_EX_TOOLWINDOW owner suppresses taskbar button and Alt+Tab entry for the owned
    // flyout without marking the flyout itself WS_EX_TOOLWINDOW (which causes Explorer's CTray
    // RudeApp monitor to ignore the flyout and re-hide Shell_TrayWnd behind fullscreen games).
    unsafe {
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            windows::core::w!("STATIC"),
            windows::core::w!(""),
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
    }
}

fn create_flyout_window(class: PCWSTR, no_activate: bool, owner: Option<HWND>) -> HWND {
    let mut ex = WS_EX_LAYERED | WS_EX_TOPMOST;
    if no_activate {
        ex |= WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
    } else if owner.is_none_or(|h| h.is_invalid()) {
        ex |= WS_EX_TOOLWINDOW;
    }
    let hwnd = unsafe {
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        CreateWindowExW(
            ex,
            class,
            windows::core::w!(""),
            WS_POPUP,
            0,
            0,
            1,
            1,
            owner.filter(|h| !h.is_invalid()),
            None,
            Some(hinst.into()),
            None,
        )
        .unwrap_or_default()
    };
    win32_api::set_excluded_from_peek(hwnd, true);
    hwnd
}

fn monitor_work_area(x: i32, y: i32) -> RECT {
    if let Some(docked) = crate::smart_autohide::docked_work_area_for_point(x, y) {
        return docked;
    }
    unsafe {
        let hmon = MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(hmon, &mut mi).as_bool() {
            return mi.rcWork;
        }
    }
    RECT {
        left: 0,
        top: 0,
        right: 1920,
        bottom: 1040,
    }
}

fn pt_in_rect(pt: POINT, r: RECT) -> bool {
    pt.x >= r.left && pt.x < r.right && pt.y >= r.top && pt.y < r.bottom
}

fn unpack_xy(lp: LPARAM) -> (i32, i32) {
    let v = lp.0 as u32;
    ((v & 0xFFFF) as i16 as i32, ((v >> 16) & 0xFFFF) as i16 as i32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tray_tooltip_classification_covers_ru_and_en() {
        assert_eq!(
            classify_tray_tooltip("Динамики (Realtek High Definition Audio): 52%"),
            Some(FlyoutKind::Volume)
        );
        assert_eq!(
            classify_tray_tooltip("Speakers (USB Audio): Muted"),
            Some(FlyoutKind::Volume)
        );
        assert_eq!(
            classify_tray_tooltip("Сеть 2\nДоступ к интернету"),
            Some(FlyoutKind::Network)
        );
        assert_eq!(
            classify_tray_tooltip("Ethernet - Internet access"),
            Some(FlyoutKind::Network)
        );
        assert_eq!(classify_tray_tooltip("Telegram Desktop"), None);
    }

    #[test]
    fn preview_zone_includes_card_anchor_and_bridge() {
        let pr = RECT { left: 400, top: 840, right: 640, bottom: 1020 };
        let ar = RECT { left: 500, top: 1040, right: 548, bottom: 1080 };
        // Inside card
        assert!(is_point_in_preview_zone(POINT { x: 520, y: 900 }, pr, ar));
        // Inside anchor button
        assert!(is_point_in_preview_zone(POINT { x: 524, y: 1060 }, pr, ar));
        // Inside vertical gap/bridge between card and taskbar button
        assert!(is_point_in_preview_zone(POINT { x: 524, y: 1030 }, pr, ar));
        // Clamped card where anchor extends slightly past card right edge
        let clamped_pr = RECT { left: 1650, top: 840, right: 1910, bottom: 1020 };
        let edge_ar = RECT { left: 1870, top: 1040, right: 1918, bottom: 1080 };
        assert!(is_point_in_preview_zone(POINT { x: 1915, y: 1060 }, clamped_pr, edge_ar));
        // Far away
        assert!(!is_point_in_preview_zone(POINT { x: 100, y: 100 }, pr, ar));
    }

    #[test]
    fn seqlock_and_enabled_flags_roundtrip() {
        let seq = HookRectsSeqLock::new();
        let mut cached = CachedHitRects::default();
        cached.start_rects.push(RECT { left: 0, top: 1040, right: 48, bottom: 1080 });
        cached.taskbar_rects.push(RECT { left: 0, top: 1040, right: 1920, bottom: 1080 });
        seq.store(HookRectSnapshot::from_cached(&cached, &[], &[], &[], &[], &[], &[]));
        let snap = seq.try_read().expect("seqlock readable");
        assert!(snap.start.contains(POINT { x: 10, y: 1060 }));
        assert!(!snap.start.contains(POINT { x: 200, y: 1060 }));
        assert!(snap.taskbar.contains(POINT { x: 500, y: 1060 }));

        let cfg = Config {
            paused: false,
            flyout_start: true,
            flyout_previews: true,
            ..Config::default()
        };
        let flags = pack_enabled_flags(&cfg);
        assert_eq!(flags & FLAG_PAUSED, 0);
        assert_ne!(flags & FLAG_START, 0);
        assert_ne!(flags & FLAG_PREVIEWS, 0);
    }

    #[test]
    fn flyout_kind_from_name_parses_aliases() {
        assert_eq!(FlyoutKind::from_name("volume"), Some(FlyoutKind::Volume));
        assert_eq!(FlyoutKind::from_name("clock"), Some(FlyoutKind::Clock));
        assert_eq!(FlyoutKind::from_name("network"), Some(FlyoutKind::Network));
        assert_eq!(FlyoutKind::from_name("overflow"), Some(FlyoutKind::TrayOverflow));
        assert_eq!(FlyoutKind::from_name("language"), Some(FlyoutKind::Language));
        assert_eq!(FlyoutKind::from_name("lang"), Some(FlyoutKind::Language));
        assert_eq!(FlyoutKind::from_name("start"), Some(FlyoutKind::StartMenu));
        assert_eq!(FlyoutKind::from_name("unknown"), None);
    }

    #[test]
    fn hook_snapshot_hit_flyout_and_surface_class_guard() {
        let mut cached = CachedHitRects::default();
        cached.volume_rects.push(RECT { left: 1780, top: 1040, right: 1810, bottom: 1080 });
        cached.clock_rects.push(RECT { left: 1840, top: 1040, right: 1910, bottom: 1080 });
        let mirror = [RECT { left: 2800, top: 1040, right: 3100, bottom: 1080 }];
        let snap = HookRectSnapshot::from_cached(&cached, &[], &mirror, &[], &[], &[], &[]);
        assert_eq!(snap.hit_flyout(POINT { x: 1795, y: 1060 }), Some(FlyoutKind::Volume));
        assert_eq!(snap.hit_flyout(POINT { x: 1875, y: 1060 }), Some(FlyoutKind::Clock));
        assert_eq!(snap.hit_flyout(POINT { x: 960, y: 540 }), None);
        assert!(snap.mirror.contains(POINT { x: 2900, y: 1060 }));
        assert!(!snap.mirror.contains(POINT { x: 100, y: 1060 }));

        assert_eq!(
            format_date_tooltip_parts(2026, 12, 30, 3, true),
            "30 декабря 2026 г.\nСреда"
        );
        assert_eq!(
            format_date_tooltip_parts(2026, 12, 30, 3, false),
            "December 30, 2026\nWednesday"
        );

        assert!(previews::is_taskbar_root_class("Shell_TrayWnd"));
        assert!(previews::is_taskbar_root_class("Shell_SecondaryTrayWnd"));
        assert!(!previews::is_taskbar_root_class("Chrome_WidgetWin_1"));
        assert!(!previews::is_taskbar_root_class("TaskbarFlow_TrayMirror"));
    }

    #[test]
    fn remark_fullscreen_only_when_returning_to_fullscreen_window() {
        let fs = HWND(0x1001 as *mut c_void);
        let other = HWND(0x2002 as *mut c_void);
        // Toggle-close via Win/Esc restoring foreground to the fullscreen game -> remark immediately.
        assert!(should_remark_fullscreen(fs, Some(fs), other));
        // User clicked back into the fullscreen game -> remark immediately.
        assert!(should_remark_fullscreen(fs, None, fs));
        // User clicked another normal app or taskbar -> keep taskbar topmost (do not remark yet).
        assert!(!should_remark_fullscreen(fs, None, other));
        assert!(!should_remark_fullscreen(fs, Some(other), other));
    }

    #[test]
    #[ignore]
    fn live_verify_v14_contracts() {
        use std::collections::HashSet;
        use std::process::Command;

        // 1. Live tray toolbars & read_visible_tray_icon_at
        let tray = unsafe {
            windows::Win32::UI::WindowsAndMessaging::FindWindowW(
                windows::core::w!("Shell_TrayWnd"),
                PCWSTR::null(),
            )
            .unwrap_or_default()
        };
        let notify = win32_api::find_child_by_class(tray, "TrayNotifyWnd").expect("TrayNotifyWnd");
        let tbs = tray_overflow::find_all_tray_toolbars(notify);
        eprintln!("[LIVE] tray toolbars found: {}", tbs.len());
        assert!(!tbs.is_empty());
        let nr = win32_api::get_window_rect(notify).expect("notify rect");
        let mut live_icons = Vec::new();
        let mut seen = HashSet::new();
        let mut x = nr.left + 6;
        let cy = (nr.top + nr.bottom) / 2;
        while x < nr.right {
            if let Some(info) = tray_overflow::read_visible_tray_icon_at(x, cy)
                && seen.insert((info.owner_hwnd.0 as usize, info.uid, info.rect.left))
            {
                eprintln!(
                    "[LIVE] tray icon rect=({},{},{},{}) uid={} tip={:?} exe={:?}",
                    info.rect.left, info.rect.top, info.rect.right, info.rect.bottom,
                    info.uid, info.tooltip, info.exe_path
                );
                live_icons.push(info);
            }
            x += 12;
        }
        assert!(!live_icons.is_empty(), "expected at least 1 live visible tray icon");

        // 2. Live ITrayNotifyWin8 RegisterCallback + SetPreference safety check (never AVs; on Win10 22H2+
        // Explorer restricts SetPreference to SystemSettings.exe, so returns false cleanly and falls back).
        let ov = TrayOverflowState::refresh_new();
        if let Some(icon) = ov
            .icons
            .iter()
            .find(|i| !i.owner_hwnd.is_invalid() && i.exe_path.to_lowercase().contains("taskbarflow"))
        {
            let ok = tray_overflow::set_tray_icon_promoted_sync(
                icon.owner_hwnd,
                icon.uid,
                &icon.exe_path,
                false,
            );
            eprintln!("[LIVE] ITrayNotifyWin8::SetPreference on {:?} -> ok={ok} (no crash)", icon.tooltip);
        }

        // 3. Live launch_shell_target("notepad.exe") -> verify ParentProcessId == explorer.exe PID!
        let explorer_pid = win32_api::find_explorer_pid().expect("explorer pid");
        let before_pids: HashSet<u32> = list_notepad_pids().into_iter().map(|(p, _)| p).collect();
        search_index::launch_shell_target("notepad.exe", false);
        let mut spawned: Option<(u32, u32)> = None;
        for _ in 0..40 {
            thread::sleep(Duration::from_millis(100));
            for (pid, ppid) in list_notepad_pids() {
                if !before_pids.contains(&pid) {
                    spawned = Some((pid, ppid));
                    break;
                }
            }
            if spawned.is_some() {
                break;
            }
        }
        let (np_pid, np_ppid) = spawned.expect("notepad.exe did not launch within 4s");
        eprintln!(
            "[LIVE] notepad.exe PID={np_pid} ParentPID={np_ppid} (explorer={explorer_pid}, self={})",
            std::process::id()
        );
        let _ = Command::new("taskkill").args(["/PID", &np_pid.to_string(), "/F"]).output();
        assert_eq!(
            np_ppid, explorer_pid,
            "notepad.exe ParentProcessId ({np_ppid}) must equal explorer.exe ({explorer_pid})"
        );
    }

    fn list_notepad_pids() -> Vec<(u32, u32)> {
        let out = std::process::Command::new("powershell")
            .args([
                "-NoProfile",
                "-Command",
                "Get-CimInstance Win32_Process -Filter \"Name='notepad.exe'\" | ForEach-Object { \"$($_.ProcessId),$($_.ParentProcessId)\" }",
            ])
            .output()
            .ok();
        let Some(out) = out else {
            return Vec::new();
        };
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| {
                let (a, b) = l.trim().split_once(',')?;
                Some((a.parse().ok()?, b.parse().ok()?))
            })
            .collect()
    }
}
