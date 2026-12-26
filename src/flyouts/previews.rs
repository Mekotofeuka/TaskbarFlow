use crate::config::Config;
use crate::flyout_canvas::{FlyoutRenderer, FontKind, RgbaF, TextAlign};
use crate::win32_api::{self, TaskbarButtonInfo};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use windows::Win32::Foundation::{
    CloseHandle, HANDLE, HLOCAL, HWND, INVALID_HANDLE_VALUE, LPARAM, LocalFree, POINT, RECT,
    WPARAM,
};
use windows::Win32::Graphics::Dwm::{
    DWM_THUMBNAIL_PROPERTIES, DWM_TNP_OPACITY, DWM_TNP_RECTDESTINATION,
    DWM_TNP_SOURCECLIENTAREAONLY, DWM_TNP_VISIBLE, DwmQueryThumbnailSourceSize,
    DwmRegisterThumbnail, DwmUnregisterThumbnail, DwmUpdateThumbnailProperties,
};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_ALL_ACCESS, MapViewOfFile, PAGE_READWRITE,
};
use windows::Win32::System::SystemInformation::GetTickCount64;
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, ASFW_ANY, BringWindowToTop, EnumWindows, FindWindowExW, GA_ROOT,
    GWL_EXSTYLE, GWL_STYLE, GetAncestor, GetClassNameW, GetWindow, GetWindowLongPtrW,
    GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, GW_OWNER, IsIconic,
    IsWindowVisible, PostMessageW, SMTO_ABORTIFHUNG, SW_RESTORE, SendMessageCallbackW,
    SendMessageTimeoutW, SetForegroundWindow, SetWindowLongPtrW, ShowWindowAsync,
    SwitchToThisWindow, WM_CLOSE, WM_NULL, WS_EX_APPWINDOW, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT,
    WS_VISIBLE, WindowFromPoint,
};
use windows::core::{BOOL, PCWSTR, PWSTR};

const CARD_W: i32 = 228;
const CARD_H: i32 = 166;
const CARD_GAP: i32 = 10;
const PAD: i32 = 12;
const HEADER_H: i32 = 30;

#[derive(Debug, Clone)]
pub struct PreviewWindowItem {
    pub hwnd: HWND,
    pub title: String,
    pub exe_path: String,
    pub thumb_handle: isize,
    pub fit_rect: RECT,
}

pub struct PreviewState {
    pub group_label: String,
    pub anchor_rect: RECT,
    pub items: Vec<PreviewWindowItem>,
    pub hover_idx: Option<usize>,
    pub hover_close: Option<usize>,
    pub window_rect: RECT,
}

impl PreviewState {
    pub fn empty() -> Self {
        Self {
            group_label: String::new(),
            anchor_rect: RECT::default(),
            items: Vec::new(),
            hover_idx: None,
            hover_close: None,
            window_rect: RECT::default(),
        }
    }

    pub fn unregister_all(&mut self) {
        for item in &mut self.items {
            if item.thumb_handle != 0 {
                // SAFETY: Releases DWM thumbnail handle previously created by DwmRegisterThumbnail.
                unsafe {
                    let _ = DwmUnregisterThumbnail(item.thumb_handle);
                }
                item.thumb_handle = 0;
            }
        }
    }

    pub fn load_for_group(
        &mut self,
        host_hwnd: HWND,
        label: String,
        anchor_rect: RECT,
        work_area: RECT,
    ) -> Option<RECT> {
        self.unregister_all();
        let windows = find_windows_for_taskbar_button(&label);
        if windows.is_empty() {
            self.items.clear();
            return None;
        }
        let max_cards = (((work_area.right - work_area.left) - 24) / (CARD_W + CARD_GAP)).clamp(1, 6) as usize;
        self.items = windows.into_iter().take(max_cards).collect();
        self.group_label = label;
        self.anchor_rect = anchor_rect;
        self.hover_idx = None;
        self.hover_close = None;

        let n = self.items.len() as i32;
        let total_w = PAD * 2 + n * CARD_W + (n - 1).max(0) * CARD_GAP;
        let total_h = PAD * 2 + CARD_H;

        let cx = (anchor_rect.left + anchor_rect.right) / 2;
        let x = (cx - total_w / 2).clamp(work_area.left + 8, (work_area.right - total_w - 8).max(work_area.left + 8));
        let y = (anchor_rect.top - total_h - 10).max(work_area.top + 8);
        self.window_rect = RECT {
            left: x,
            top: y,
            right: x + total_w,
            bottom: y + total_h,
        };

        // Register zero-CPU live DWM thumbnails for every matched window.
        for (i, item) in self.items.iter_mut().enumerate() {
            let dst = card_thumb_rect(i);
            unsafe {
                if let Ok(ht) = DwmRegisterThumbnail(host_hwnd, item.hwnd) {
                    item.thumb_handle = ht;
                    let fit_dst = fit_thumbnail_aspect(ht, dst);
                    item.fit_rect = fit_dst;
                    let props = DWM_THUMBNAIL_PROPERTIES {
                        dwFlags: DWM_TNP_RECTDESTINATION
                            | DWM_TNP_VISIBLE
                            | DWM_TNP_OPACITY
                            | DWM_TNP_SOURCECLIENTAREAONLY,
                        rcDestination: fit_dst,
                        opacity: 255,
                        fVisible: BOOL(1),
                        fSourceClientAreaOnly: BOOL(1),
                        ..Default::default()
                    };
                    let _ = DwmUpdateThumbnailProperties(ht, &props);
                }
            }
        }
        Some(self.window_rect)
    }

    pub fn render(&self, r: &mut FlyoutRenderer, cfg: &Config) {
        let pal = r.palette(cfg);
        for (i, item) in self.items.iter().enumerate() {
            let cx = (PAD + (i as i32) * (CARD_W + CARD_GAP)) as f32;
            let cy = PAD as f32;
            let cw = CARD_W as f32;
            let ch = CARD_H as f32;
            let is_hov = self.hover_idx == Some(i);
            r.fill_rounded_rect(
                cx,
                cy,
                cw,
                ch,
                12.0,
                if is_hov { pal.card_hover } else { pal.card_bg },
            );
            if is_hov {
                r.stroke_rounded_rect(cx, cy, cw, ch, 12.0, 1.2, pal.accent);
            }
            if !item.exe_path.is_empty() {
                let _ = r.draw_file_icon(&item.exe_path, cx + 8.0, cy + 7.0, 16.0);
            }
            r.draw_text(
                &item.title,
                cx + 28.0,
                cy + 2.0,
                cw - 56.0,
                HEADER_H as f32 - 2.0,
                FontKind::Xs,
                TextAlign::Left,
                pal.text,
            );
            // Close button `×`
            let bx = cx + cw - 26.0;
            let by = cy + 5.0;
            let close_hov = self.hover_close == Some(i);
            if close_hov {
                r.fill_rounded_rect(bx, by, 20.0, 20.0, 6.0, pal.danger);
            }
            r.draw_text(
                "×",
                bx,
                by - 1.0,
                20.0,
                20.0,
                FontKind::BodyBold,
                TextAlign::Center,
                if close_hov {
                    RgbaF::rgb(255, 255, 255, 1.0)
                } else {
                    pal.muted
                },
            );
            // Subtle hairline border fitted tightly to the live DWM thumbnail rect (no dark letterbox bars!)
            let tr = if item.fit_rect.right > item.fit_rect.left {
                item.fit_rect
            } else {
                card_thumb_rect(i)
            };
            r.stroke_rounded_rect(
                tr.left as f32 - 0.5,
                tr.top as f32 - 0.5,
                (tr.right - tr.left) as f32 + 1.0,
                (tr.bottom - tr.top) as f32 + 1.0,
                4.0,
                1.0,
                pal.border,
            );
        }
    }

    pub fn on_mouse_move(&mut self, lx: i32, ly: i32) -> bool {
        let mut new_hov = None;
        let mut new_close = None;
        for i in 0..self.items.len() {
            let cx = PAD + (i as i32) * (CARD_W + CARD_GAP);
            let cy = PAD;
            if lx >= cx && lx <= cx + CARD_W && ly >= cy && ly <= cy + CARD_H {
                new_hov = Some(i);
                let bx = cx + CARD_W - 26;
                let by = cy + 5;
                if lx >= bx && lx <= bx + 20 && ly >= by && ly <= by + 20 {
                    new_close = Some(i);
                }
                break;
            }
        }
        let changed = new_hov != self.hover_idx || new_close != self.hover_close;
        self.hover_idx = new_hov;
        self.hover_close = new_close;
        changed
    }

    pub fn on_click(&mut self, lx: i32, ly: i32, middle: bool) -> PreviewClickResult {
        self.on_mouse_move(lx, ly);
        if let Some(i) = self.hover_close
            && !middle
            && let Some(item) = self.items.get(i)
        {
            close_target_window(item.hwnd);
            return PreviewClickResult::ClosedWindow;
        }
        if let Some(i) = self.hover_idx
            && let Some(item) = self.items.get(i)
        {
            if middle {
                close_target_window(item.hwnd);
                return PreviewClickResult::ClosedWindow;
            }
            activate_target_window(item.hwnd);
            return PreviewClickResult::Activated;
        }
        PreviewClickResult::None
    }
}

impl Drop for PreviewState {
    fn drop(&mut self) {
        self.unregister_all();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewClickResult {
    None,
    Activated,
    ClosedWindow,
}

fn card_thumb_rect(idx: usize) -> RECT {
    let cx = PAD + (idx as i32) * (CARD_W + CARD_GAP);
    RECT {
        left: cx + 6,
        top: PAD + HEADER_H + 2,
        right: cx + CARD_W - 6,
        bottom: PAD + CARD_H - 6,
    }
}

fn fit_thumbnail_aspect(ht: isize, dst: RECT) -> RECT {
    // SAFETY: Queries source dimensions of a registered DWM thumbnail handle.
    let Ok(src) = (unsafe { DwmQueryThumbnailSourceSize(ht) }) else {
        return dst;
    };
    if src.cx <= 0 || src.cy <= 0 {
        return dst;
    }
    let dw = (dst.right - dst.left) as f32;
    let dh = (dst.bottom - dst.top) as f32;
    let scale = (dw / src.cx as f32).min(dh / src.cy as f32).min(1.0);
    let fw = (src.cx as f32 * scale).round() as i32;
    let fh = (src.cy as f32 * scale).round() as i32;
    let ox = dst.left + ((dst.right - dst.left) - fw) / 2;
    let oy = dst.top + ((dst.bottom - dst.top) - fh) / 2;
    RECT {
        left: ox,
        top: oy,
        right: ox + fw.max(1),
        bottom: oy + fh.max(1),
    }
}

pub(crate) fn is_taskbar_root_class(cls: &str) -> bool {
    matches!(cls, "Shell_TrayWnd" | "Shell_SecondaryTrayWnd")
}

/// Fast kernel-side check that screen point `(sx, sy)` is uncovered on a Windows taskbar surface.
pub fn is_point_on_taskbar_surface(sx: i32, sy: i32) -> bool {
    // SAFETY: Standard Win32 non-blocking hit-test.
    unsafe {
        let hit = WindowFromPoint(POINT { x: sx, y: sy });
        if hit.is_invalid() {
            return false;
        }
        let root = GetAncestor(hit, GA_ROOT);
        let root_cls = win32_api::get_class_name(if root.is_invalid() { hit } else { root });
        is_taskbar_root_class(&root_cls)
    }
}

/// Pure in-memory hit-test against background-cached `MSTaskListWClass` buttons (zero COM/IPC).
pub fn find_taskbar_button_at(
    buttons: &[TaskbarButtonInfo],
    sx: i32,
    sy: i32,
) -> Option<&TaskbarButtonInfo> {
    buttons.iter().find(|b| {
        b.has_popup
            && sx >= b.rect.left
            && sx < b.rect.right
            && sy >= b.rect.top
            && sy < b.rect.bottom
    })
}

fn is_running_window_suffix(tl: &str) -> bool {
    tl.contains("окн")
        || tl.contains("window")
        || tl.contains("запущен")
        || tl.contains("running")
}

/// Strips Windows taskbar button suffixes like `"Проводник\u{00A0}—1 запущенное окно"`,
/// `"Telegram — 1 запущенное окно"`, or `"Opera GX - 3 running windows"`.
pub fn normalize_taskbar_button_label(raw: &str) -> String {
    let mut s = raw.trim();
    for sep in ['—', '–'] {
        if let Some((head, tail)) = s.rsplit_once(sep)
            && is_running_window_suffix(&tail.trim().to_lowercase())
        {
            s = head.trim();
        }
    }
    if let Some((head, tail)) = s.rsplit_once(" - ")
        && is_running_window_suffix(&tail.trim().to_lowercase())
    {
        s = head.trim();
    }
    s.to_string()
}

pub fn first_live_window_label() -> Option<String> {
    enumerate_taskbar_app_windows()
        .into_iter()
        .find(|w| !w.title.trim().is_empty())
        .map(|w| w.title)
}

fn canonical_exe_alias(needle: &str) -> Option<&'static str> {
    match needle {
        "проводник" | "file explorer" | "windows explorer" => Some("explorer"),
        "диспетчер задач" | "task manager" => Some("taskmgr"),
        "блокнот" | "notepad" => Some("notepad"),
        "командная строка" | "command prompt" => Some("cmd"),
        _ => None,
    }
}

fn match_windows_for_label(raw_label: &str, all: Vec<PreviewWindowItem>) -> Vec<PreviewWindowItem> {
    let needle = normalize_taskbar_button_label(raw_label).to_lowercase();
    if needle.is_empty() {
        return Vec::new();
    }
    let alias_stem = canonical_exe_alias(&needle);

    // Score every window by specificity so an exact exe/app match NEVER pulls in an unrelated window
    // whose document/tab title happens to mention the app name (e.g. "T3MAIN / TaskbarFlow...").
    let mut best_tier = u8::MAX;
    let mut best_idx: Option<usize> = None;

    for (idx, w) in all.iter().enumerate() {
        let tl = w.title.to_lowercase();
        let stem = exe_stem(&w.exe_path).to_lowercase();
        let is_uwp_host = stem == "applicationframehost";

        let tier = if let Some(alias) = alias_stem {
            if stem == alias {
                0
            } else {
                continue;
            }
        } else if !is_uwp_host && !stem.is_empty() && stem == needle {
            0
        } else if tl == needle {
            1
        } else if !is_uwp_host
            && !stem.is_empty()
            && (needle.starts_with(&stem)
                || stem.starts_with(&needle)
                || (stem.len() >= 3 && needle.contains(&stem))
                || (needle.len() >= 3 && stem.contains(&needle)))
        {
            2
        } else if tl.starts_with(&needle)
            || tl.ends_with(&format!(" - {needle}"))
            || tl.ends_with(&format!(" — {needle}"))
        {
            3
        } else if tl.contains(&needle) || (!tl.is_empty() && needle.contains(&tl)) {
            4
        } else {
            continue;
        };

        if tier < best_tier {
            best_tier = tier;
            best_idx = Some(idx);
            if best_tier == 0 {
                break;
            }
        }
    }

    let Some(anchor_idx) = best_idx else {
        return Vec::new();
    };
    let anchor_exe = all[anchor_idx].exe_path.to_lowercase();
    let anchor_stem = exe_stem(&anchor_exe).to_lowercase();

    // Group strictly by executable (or exact UWP title when hosted by ApplicationFrameHost.exe).
    if anchor_stem == "applicationframehost" || anchor_exe.is_empty() {
        all.into_iter()
            .filter(|w| {
                let tl = w.title.to_lowercase();
                tl == needle || tl.starts_with(&needle)
            })
            .collect()
    } else {
        all.into_iter()
            .filter(|w| w.exe_path.to_lowercase() == anchor_exe)
            .collect()
    }
}

pub fn find_windows_for_taskbar_button(raw_label: &str) -> Vec<PreviewWindowItem> {
    match_windows_for_label(raw_label, enumerate_taskbar_app_windows())
}

fn enumerate_taskbar_app_windows() -> Vec<PreviewWindowItem> {
    struct State {
        out: Vec<PreviewWindowItem>,
    }

    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let st = unsafe { &mut *(lparam.0 as *mut State) };
        unsafe {
            if !IsWindowVisible(hwnd).as_bool() || win32_api::is_window_cloaked(hwnd) {
                return BOOL(1);
            }
            let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
            let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
            if (style & WS_VISIBLE.0) == 0 || (ex & WS_EX_TOOLWINDOW.0) != 0 {
                return BOOL(1);
            }
            let owner = GetWindow(hwnd, GW_OWNER).unwrap_or_default();
            if !owner.is_invalid() && (ex & WS_EX_APPWINDOW.0) == 0 {
                return BOOL(1);
            }
            let len = GetWindowTextLengthW(hwnd);
            if len <= 0 {
                return BOOL(1);
            }
            let mut cls_buf = [0u16; 64];
            let clen = GetClassNameW(hwnd, &mut cls_buf) as usize;
            let cls = String::from_utf16_lossy(&cls_buf[..clen]);
            if matches!(
                cls.as_str(),
                "Progman"
                    | "WorkerW"
                    | "Shell_TrayWnd"
                    | "Shell_SecondaryTrayWnd"
                    | "TaskbarFlow_LiquidGlass"
                    | "TaskbarFlow_LiquidFlyout"
                    | "TaskbarFlow_LiquidPreview"
                    | "TaskbarFlow_TrayMirror"
            ) {
                return BOOL(1);
            }
            let mut tbuf = vec![0u16; (len + 1) as usize];
            let got = GetWindowTextW(hwnd, &mut tbuf) as usize;
            let title = String::from_utf16_lossy(&tbuf[..got]);
            let exe_path = hwnd_exe_path(hwnd).unwrap_or_default();
            st.out.push(PreviewWindowItem {
                hwnd,
                title,
                exe_path,
                thumb_handle: 0,
                fit_rect: RECT::default(),
            });
        }
        BOOL(1)
    }

    let mut st = State { out: Vec::new() };
    unsafe {
        let _ = EnumWindows(Some(enum_proc), LPARAM((&mut st as *mut State) as isize));
    }
    st.out
}

fn hwnd_exe_path(hwnd: HWND) -> Option<String> {
    // SAFETY: QueryFullProcessImageNameW works with PROCESS_QUERY_LIMITED_INFORMATION even for elevated apps.
    unsafe {
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 {
            return None;
        }
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 320];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len).is_ok();
        let _ = CloseHandle(h);
        if !ok || len == 0 {
            None
        } else {
            Some(String::from_utf16_lossy(&buf[..len as usize]))
        }
    }
}

fn exe_stem(path: &str) -> &str {
    std::path::Path::new(path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
}

fn activate_target_window(hwnd: HWND) {
    unsafe {
        let _ = AllowSetForegroundWindow(ASFW_ANY);
        if IsIconic(hwnd).as_bool() {
            // Asynchronous restore avoids cross-process SendMessage hangs if the target app is busy.
            let _ = ShowWindowAsync(hwnd, SW_RESTORE);
        }
        // SwitchToThisWindow reliably restores & foregrounds minimized/background windows without AttachThreadInput.
        SwitchToThisWindow(hwnd, true);
        let _ = BringWindowToTop(hwnd);
        let _ = SetForegroundWindow(hwnd);
    }
}

fn close_target_window(hwnd: HWND) {
    unsafe {
        let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
    }
}

const THUMB_MAGIC: u32 = 0x5446_5431; // "TFT1"
const THUMB_VERSION: u32 = 1;
const THUMB_SYNC_MAGIC: usize = 0x5446_5448; // "TFTH"
const THUMB_MAPPING_NAME: PCWSTR = windows::core::w!("Local\\TaskbarFlow_Thumb_v1");

#[repr(C)]
struct SharedThumbControl {
    magic: u32,
    version: u32,
    cloak_enabled: AtomicU32,
    _pad: u32,
    heartbeat_tick: AtomicU64,
}

struct ThumbControlShm {
    _mapping: HANDLE,
    view: *mut SharedThumbControl,
}

// SAFETY: Shared memory view points to atomic fields and lives for the process lifetime.
unsafe impl Send for ThumbControlShm {}
unsafe impl Sync for ThumbControlShm {}

static THUMB_SHM: OnceLock<ThumbControlShm> = OnceLock::new();

fn thumb_control() -> Option<&'static SharedThumbControl> {
    let shm = THUMB_SHM.get_or_init(|| {
        let size = std::mem::size_of::<SharedThumbControl>() as u32;
        let sddl = windows::core::w!("D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;IU)S:(ML;;NW;;;LW)");
        let mut sd = PSECURITY_DESCRIPTOR::default();
        let has_sd = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl,
                SDDL_REVISION_1,
                &mut sd,
                None,
            )
            .is_ok()
        };
        let sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd.0,
            bInheritHandle: false.into(),
        };
        let mapping = unsafe {
            CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                if has_sd { Some(&sa) } else { None },
                PAGE_READWRITE,
                0,
                size,
                THUMB_MAPPING_NAME,
            )
            .unwrap_or_default()
        };
        if has_sd && !sd.0.is_null() {
            unsafe {
                let _ = LocalFree(Some(HLOCAL(sd.0)));
            }
        }
        if mapping.is_invalid() {
            return ThumbControlShm {
                _mapping: HANDLE::default(),
                view: std::ptr::null_mut(),
            };
        }
        let addr = unsafe { MapViewOfFile(mapping, FILE_MAP_ALL_ACCESS, 0, 0, size as usize) };
        if addr.Value.is_null() {
            unsafe {
                let _ = CloseHandle(mapping);
            }
            return ThumbControlShm {
                _mapping: HANDLE::default(),
                view: std::ptr::null_mut(),
            };
        }
        let ptr = addr.Value as *mut SharedThumbControl;
        unsafe {
            (*ptr).magic = THUMB_MAGIC;
            (*ptr).version = THUMB_VERSION;
            (*ptr).cloak_enabled.store(0, Ordering::Release);
            (*ptr).heartbeat_tick.store(GetTickCount64(), Ordering::Release);
        }
        ThumbControlShm {
            _mapping: mapping,
            view: ptr,
        }
    });
    if shm.view.is_null() {
        None
    } else {
        // SAFETY: Valid process-lifetime shared memory view.
        Some(unsafe { &*shm.view })
    }
}

/// Refreshes the liveness heartbeat read by `TaskbarFlowHook.dll` inside `explorer.exe`.
pub fn pulse_thumbnail_heartbeat() {
    if let Some(ctrl) = thumb_control() {
        let now = unsafe { GetTickCount64() };
        ctrl.heartbeat_tick.store(now, Ordering::Release);
    }
}

/// Toggles native Windows `TaskListThumbnailWnd` cloaking via in-process `DWMWA_CLOAK` in `TaskbarFlowHook.dll`.
/// When `cloak == true`, uses non-blocking `SendMessageCallbackW`; when `false`, uses bounded timeout so
/// Explorer restores thumbnails before `HookBridge` detaches on shutdown.
pub fn set_native_thumbnail_cloaked(cloak: bool) {
    if let Some(ctrl) = thumb_control() {
        let now = unsafe { GetTickCount64() };
        ctrl.heartbeat_tick.store(now, Ordering::Release);
        ctrl.cloak_enabled.store(u32::from(cloak), Ordering::Release);
    }
    // Notify every per-monitor TaskListThumbnailWnd so CallWndProcHook applies/clears DWMWA_CLOAK immediately.
    unsafe {
        let cls = windows::core::w!("TaskListThumbnailWnd");
        let mut prev = HWND::default();
        for _ in 0..16 {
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
            if cloak {
                let _ = SendMessageCallbackW(
                    next,
                    WM_NULL,
                    WPARAM(THUMB_SYNC_MAGIC),
                    LPARAM(0),
                    None,
                    0,
                );
            } else {
                let mut res = 0usize;
                let _ = SendMessageTimeoutW(
                    next,
                    WM_NULL,
                    WPARAM(THUMB_SYNC_MAGIC),
                    LPARAM(0),
                    SMTO_ABORTIFHUNG,
                    150,
                    Some(&mut res),
                );
                // Fallback cleanup if hook was not attached yet or a previous run left WS_EX_TRANSPARENT set.
                let ex = GetWindowLongPtrW(next, GWL_EXSTYLE) as u32;
                if (ex & WS_EX_TRANSPARENT.0) != 0 {
                    let _ = SetWindowLongPtrW(next, GWL_EXSTYLE, (ex & !WS_EX_TRANSPARENT.0) as isize);
                }
            }
            prev = next;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_ru_and_en_taskbar_labels() {
        assert_eq!(
            normalize_taskbar_button_label("Telegram — 1 запущенное окно"),
            "Telegram"
        );
        assert_eq!(
            normalize_taskbar_button_label("Проводник\u{00A0}—1 запущенное окно"),
            "Проводник"
        );
        assert_eq!(
            normalize_taskbar_button_label("Браузер Opera GX\u{00A0}—1 запущенное окно"),
            "Браузер Opera GX"
        );
        assert_eq!(
            normalize_taskbar_button_label(
                "TaskbarFlow — Native Windows Taskbar Engine\u{00A0}—1 запущенное окно"
            ),
            "TaskbarFlow — Native Windows Taskbar Engine"
        );
        assert_eq!(
            normalize_taskbar_button_label("Opera GX - 3 running windows"),
            "Opera GX"
        );
    }

    #[test]
    fn hit_test_ignores_pinned_buttons_without_popup() {
        let buttons = vec![
            TaskbarButtonInfo {
                label: "Discord".to_string(),
                rect: RECT { left: 100, top: 1040, right: 149, bottom: 1080 },
                has_popup: false,
            },
            TaskbarButtonInfo {
                label: "Steam\u{00A0}—1 запущенное окно".to_string(),
                rect: RECT { left: 149, top: 1040, right: 198, bottom: 1080 },
                has_popup: true,
            },
        ];
        assert!(find_taskbar_button_at(&buttons, 120, 1060).is_none());
        let hit = find_taskbar_button_at(&buttons, 170, 1060).expect("running button should hit");
        assert_eq!(normalize_taskbar_button_label(&hit.label), "Steam");
    }

    #[test]
    fn real_ru_labels_match_expected_executables() {
        let windows = vec![
            PreviewWindowItem {
                hwnd: HWND(10 as *mut _),
                title: "Этот компьютер".to_string(),
                exe_path: r"C:\Windows\explorer.exe".to_string(),
                thumb_handle: 0,
                fit_rect: RECT::default(),
            },
            PreviewWindowItem {
                hwnd: HWND(11 as *mut _),
                title: "Steam".to_string(),
                exe_path: r"E:\Steam\bin\cef\cef.win64\steamwebhelper.exe".to_string(),
                thumb_handle: 0,
                fit_rect: RECT::default(),
            },
            PreviewWindowItem {
                hwnd: HWND(12 as *mut _),
                title: "Telegram (3047010)".to_string(),
                exe_path: r"E:\Программы\Telegram Desktop\Telegram.exe".to_string(),
                thumb_handle: 0,
                fit_rect: RECT::default(),
            },
            PreviewWindowItem {
                hwnd: HWND(13 as *mut _),
                title: "Оплата заказа — ЮKassa - Opera".to_string(),
                exe_path: r"E:\Opera GX\opera.exe".to_string(),
                thumb_handle: 0,
                fit_rect: RECT::default(),
            },
            PreviewWindowItem {
                hwnd: HWND(14 as *mut _),
                title: "Диспетчер задач".to_string(),
                exe_path: r"C:\Windows\System32\Taskmgr.exe".to_string(),
                thumb_handle: 0,
                fit_rect: RECT::default(),
            },
        ];
        assert_eq!(
            match_windows_for_label("Проводник\u{00A0}—1 запущенное окно", windows.clone())[0].title,
            "Этот компьютер"
        );
        assert_eq!(
            match_windows_for_label("Steam\u{00A0}—1 запущенное окно", windows.clone())[0].title,
            "Steam"
        );
        assert_eq!(
            match_windows_for_label("Telegram Desktop\u{00A0}—1 запущенное окно", windows.clone())[0].title,
            "Telegram (3047010)"
        );
        assert_eq!(
            match_windows_for_label("Браузер Opera GX\u{00A0}—1 запущенное окно", windows.clone())[0].title,
            "Оплата заказа — ЮKassa - Opera"
        );
        assert_eq!(
            match_windows_for_label("Диспетчер задач\u{00A0}—1 запущенное окно", windows)[0].title,
            "Диспетчер задач"
        );
    }

    #[test]
    fn exe_match_does_not_leak_unrelated_windows_with_matching_title_word() {
        let windows = vec![
            PreviewWindowItem {
                hwnd: HWND(1 as *mut _),
                title: "T3MAIN / TaskbarFlow: лаг Пуска, скролл поиска".to_string(),
                exe_path: r"C:\Apps\T3 Code (Nightly).exe".to_string(),
                thumb_handle: 0,
                fit_rect: RECT::default(),
            },
            PreviewWindowItem {
                hwnd: HWND(2 as *mut _),
                title: "TaskbarFlow Studio".to_string(),
                exe_path: r"E:\Программы\TaskbarFlow\TaskbarFlow.exe".to_string(),
                thumb_handle: 0,
                fit_rect: RECT::default(),
            },
        ];
        let matched = match_windows_for_label("TaskbarFlow — 1 запущенное окно", windows);
        assert_eq!(matched.len(), 1);
        assert_eq!(matched[0].title, "TaskbarFlow Studio");
    }

    #[test]
    fn russian_explorer_label_maps_to_explorer_exe() {
        let windows = vec![
            PreviewWindowItem {
                hwnd: HWND(10 as *mut _),
                title: "Загрузки".to_string(),
                exe_path: r"C:\Windows\explorer.exe".to_string(),
                thumb_handle: 0,
                fit_rect: RECT::default(),
            },
            PreviewWindowItem {
                hwnd: HWND(11 as *mut _),
                title: "Steam".to_string(),
                exe_path: r"C:\Steam\steam.exe".to_string(),
                thumb_handle: 0,
                fit_rect: RECT::default(),
            },
        ];
        let matched = match_windows_for_label("Проводник — 1 запущенное окно", windows);
        assert_eq!(matched.len(), 1);
        assert_eq!(matched[0].title, "Загрузки");
    }
}
