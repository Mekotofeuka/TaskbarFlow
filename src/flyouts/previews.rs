use crate::config::Config;
use crate::flyout_canvas::{FlyoutRenderer, FontKind, RgbaF, TextAlign};
use crate::win32_api::{self, TaskbarButtonInfo};
use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};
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
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_ALL_ACCESS, MapViewOfFile, PAGE_READWRITE,
};
use windows::Win32::System::SystemInformation::GetTickCount64;
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, ASFW_ANY, AppendMenuW, BringWindowToTop, CreatePopupMenu,
    DestroyMenu, EnumWindows, FindWindowExW, GA_ROOT, GWL_EXSTYLE, GWL_STYLE, GetAncestor,
    GetClassNameW, GetWindow, GetWindowLongPtrW, GetWindowTextLengthW, GetWindowTextW,
    GetWindowThreadProcessId, GW_OWNER, IsIconic, IsWindowVisible, IsZoomed, MF_CHECKED,
    MF_GRAYED, MF_SEPARATOR, MF_STRING, PostMessageW, SMTO_ABORTIFHUNG, SW_MAXIMIZE, SW_MINIMIZE, SW_RESTORE,
    SendMessageCallbackW, SendMessageTimeoutW, SetForegroundWindow, SetWindowLongPtrW,
    ShowWindowAsync, SwitchToThisWindow, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON,
    TrackPopupMenuEx, WM_CANCELMODE, WM_CLOSE, WM_NULL, WS_EX_APPWINDOW, WS_EX_TOOLWINDOW,
    WS_EX_TRANSPARENT, WS_VISIBLE, WindowFromPoint,
};
use windows::core::{BOOL, HRESULT, HSTRING, PCSTR, PCWSTR, PWSTR};

const CARD_W: i32 = 228;
const CARD_H: i32 = 166;
const SINGLE_CARD_W: i32 = 252;
const SINGLE_CARD_H: i32 = 178;
const CARD_GAP: i32 = 8;
const PAD: i32 = 8;
const HEADER_H: i32 = 30;
const TOOLTIP_H: i32 = 34;
const PEEK_HOVER_DELAY: Duration = Duration::from_millis(120);

type DwmpActivateLivePreviewFn = unsafe extern "system" fn(
    u32,
    HWND,
    HWND,
    u32,
    usize,
    usize,
) -> HRESULT;

static LIVE_PREVIEW_FN: OnceLock<Option<DwmpActivateLivePreviewFn>> = OnceLock::new();
static LIVE_PREVIEW_ACTIVE: AtomicBool = AtomicBool::new(false);

fn dwmp_activate_live_preview() -> Option<DwmpActivateLivePreviewFn> {
    *LIVE_PREVIEW_FN.get_or_init(|| unsafe {
        let name = windows::core::w!("dwmapi.dll");
        let hmod = GetModuleHandleW(name).or_else(|_| LoadLibraryW(name)).ok()?;
        let proc = GetProcAddress(hmod, PCSTR(113 as *const u8))?;
        Some(std::mem::transmute::<
            unsafe extern "system" fn() -> isize,
            DwmpActivateLivePreviewFn,
        >(proc))
    })
}

/// Activates native Windows DWM Aero Peek for `target_hwnd`, keeping `caller_hwnd` (the preview strip) on top.
pub fn activate_live_preview(target_hwnd: HWND, caller_hwnd: HWND) {
    if target_hwnd.is_invalid() || !win32_api::is_valid_window(target_hwnd) {
        return;
    }
    if let Some(f) = dwmp_activate_live_preview() {
        // SAFETY: Ordinal #113 in dwmapi.dll (DwmpActivateLivePreview); Win64 caller-clean ABI safely passes 0 for reserved args 5..6.
        let hr = unsafe { f(1, target_hwnd, caller_hwnd, 1, 0, 0) };
        if hr.is_ok() {
            LIVE_PREVIEW_ACTIVE.store(true, Ordering::Release);
        }
    }
}

/// Deactivates DWM Aero Peek if currently active (idempotent and safe from any cleanup/recovery path).
pub fn deactivate_live_preview() {
    if !LIVE_PREVIEW_ACTIVE.swap(false, Ordering::AcqRel) {
        return;
    }
    if let Some(f) = dwmp_activate_live_preview() {
        unsafe {
            let _ = f(0, HWND::default(), HWND::default(), 1, 0, 0);
        }
    }
}

#[derive(Debug, Clone)]
pub struct PreviewWindowItem {
    pub hwnd: HWND,
    pub title: String,
    pub exe_path: String,
    pub thumb_handle: isize,
    pub fit_rect: RECT,
    pub is_pinned: bool,
}

pub struct PreviewState {
    pub group_label: String,
    pub tooltip_label: Option<String>,
    pub anchor_rect: RECT,
    pub items: Vec<PreviewWindowItem>,
    pub hover_idx: Option<usize>,
    pub hover_close: Option<usize>,
    pub hover_pin: Option<usize>,
    pub hover_move: Option<usize>,
    pub show_window_actions: bool,
    pub monitor_count: usize,
    pub peek_hwnd: Option<HWND>,
    pub peek_pending: Option<(HWND, Instant)>,
    pub window_rect: RECT,
}

impl PreviewState {
    pub fn empty() -> Self {
        Self {
            group_label: String::new(),
            tooltip_label: None,
            anchor_rect: RECT::default(),
            items: Vec::new(),
            hover_idx: None,
            hover_close: None,
            hover_pin: None,
            hover_move: None,
            show_window_actions: true,
            monitor_count: 1,
            peek_hwnd: None,
            peek_pending: None,
            window_rect: RECT::default(),
        }
    }

    pub fn is_tooltip_only(&self) -> bool {
        self.tooltip_label.is_some() && self.items.is_empty()
    }

    pub fn has_content(&self) -> bool {
        !self.items.is_empty() || self.tooltip_label.is_some()
    }

    pub fn clear_peek(&mut self) {
        self.peek_pending = None;
        self.peek_hwnd = None;
        deactivate_live_preview();
    }

    /// Drives Aero Peek activation when hovering a preview card (120ms initial dwell, instant switch between cards).
    pub fn sync_live_peek(&mut self, host_hwnd: HWND) {
        if self.is_tooltip_only()
            || self.hover_close.is_some()
            || self.hover_pin.is_some()
            || self.hover_move.is_some()
        {
            self.clear_peek();
            return;
        }
        let target = self.hover_idx.and_then(|i| self.items.get(i)).map(|it| it.hwnd);
        match target {
            Some(hwnd) => {
                if self.peek_hwnd == Some(hwnd) {
                    self.peek_pending = None;
                    return;
                }
                // Once Aero Peek is active, switching to a sibling window card is instantaneous (0ms).
                if self.peek_hwnd.is_some() {
                    self.peek_pending = None;
                    activate_live_preview(hwnd, host_hwnd);
                    self.peek_hwnd = Some(hwnd);
                    return;
                }
                match self.peek_pending {
                    Some((ph, since)) if ph == hwnd => {
                        if since.elapsed() >= PEEK_HOVER_DELAY {
                            self.peek_pending = None;
                            activate_live_preview(hwnd, host_hwnd);
                            self.peek_hwnd = Some(hwnd);
                        }
                    }
                    _ => {
                        self.peek_pending = Some((hwnd, Instant::now()));
                    }
                }
            }
            None => self.clear_peek(),
        }
    }

    pub fn clear_hover(&mut self) -> bool {
        let changed = self.hover_idx.is_some()
            || self.hover_close.is_some()
            || self.hover_pin.is_some()
            || self.hover_move.is_some();
        self.hover_idx = None;
        self.hover_close = None;
        self.hover_pin = None;
        self.hover_move = None;
        self.clear_peek();
        changed
    }

    pub fn unregister_all(&mut self) {
        self.clear_peek();
        let handles: Vec<isize> = self
            .items
            .iter_mut()
            .filter_map(|it| {
                let h = std::mem::replace(&mut it.thumb_handle, 0);
                (h != 0).then_some(h)
            })
            .collect();
        Self::unregister_handles(handles);
    }

    pub fn unregister_handles(handles: Vec<isize>) {
        for h in handles {
            if h != 0 {
                // SAFETY: Releases DWM thumbnail handle previously created by DwmRegisterThumbnail.
                unsafe {
                    let _ = DwmUnregisterThumbnail(h);
                }
            }
        }
    }

    fn take_existing_handles(&mut self) -> Vec<isize> {
        self.clear_peek();
        self.items
            .iter_mut()
            .filter_map(|it| {
                let h = std::mem::replace(&mut it.thumb_handle, 0);
                (h != 0).then_some(h)
            })
            .collect()
    }

    /// Commits newly registered DWM thumbnails after the layered host window has been resized and presented,
    /// eliminating the 1-frame black/misaligned flash on open and switch.
    pub fn commit_thumbnails(&self, opacity: u8) {
        for item in &self.items {
            if item.thumb_handle == 0 {
                continue;
            }
            let props = DWM_THUMBNAIL_PROPERTIES {
                dwFlags: DWM_TNP_RECTDESTINATION
                    | DWM_TNP_VISIBLE
                    | DWM_TNP_OPACITY
                    | DWM_TNP_SOURCECLIENTAREAONLY,
                rcDestination: item.fit_rect,
                opacity,
                fVisible: BOOL(1),
                fSourceClientAreaOnly: BOOL(1),
                ..Default::default()
            };
            unsafe {
                let _ = DwmUpdateThumbnailProperties(item.thumb_handle, &props);
            }
        }
    }

    /// Syncs DWM thumbnail opacity with layered window fade-in animation so thumbnails never pop in ahead of glass.
    pub fn set_thumbnails_opacity(&self, opacity: u8) {
        for item in &self.items {
            if item.thumb_handle == 0 {
                continue;
            }
            let props = DWM_THUMBNAIL_PROPERTIES {
                dwFlags: DWM_TNP_OPACITY,
                opacity,
                ..Default::default()
            };
            unsafe {
                let _ = DwmUpdateThumbnailProperties(item.thumb_handle, &props);
            }
        }
    }

    pub fn load_tooltip_staged(
        &mut self,
        raw_label: String,
        anchor_rect: RECT,
        work_area: RECT,
        renderer: &FlyoutRenderer,
    ) -> (Option<RECT>, Vec<isize>) {
        let old_handles = self.take_existing_handles();
        self.items.clear();
        let clean = normalize_taskbar_button_label(&raw_label);
        if clean.is_empty() {
            self.tooltip_label = None;
            return (None, old_handles);
        }
        let text_w = renderer.measure_text_x(&clean, clean.chars().count(), FontKind::Sm);
        let total_w = (text_w.ceil() as i32 + 28).clamp(64, 280);
        let total_h = TOOLTIP_H;
        let cx = (anchor_rect.left + anchor_rect.right) / 2;
        let x = (cx - total_w / 2).clamp(
            work_area.left + 8,
            (work_area.right - total_w - 8).max(work_area.left + 8),
        );
        let y = (anchor_rect.top - total_h - 8).max(work_area.top + 8);
        self.group_label = raw_label;
        self.tooltip_label = Some(clean);
        self.anchor_rect = anchor_rect;
        self.hover_idx = None;
        self.hover_close = None;
        self.hover_pin = None;
        self.hover_move = None;
        self.window_rect = RECT {
            left: x,
            top: y,
            right: x + total_w,
            bottom: y + total_h,
        };
        (Some(self.window_rect), old_handles)
    }

    /// Loads a multi-line tray/system Liquid Glass tooltip (e.g. Network adapters, Clock full date, Volume, Chevron).
    pub fn load_rich_tooltip_staged(
        &mut self,
        key: String,
        text: String,
        anchor_rect: RECT,
        work_area: RECT,
        renderer: &FlyoutRenderer,
    ) -> (Option<RECT>, Vec<isize>) {
        let old_handles = self.take_existing_handles();
        self.items.clear();
        let clean = text.trim().to_string();
        if clean.is_empty() {
            self.tooltip_label = None;
            return (None, old_handles);
        }
        let lines: Vec<&str> = clean.lines().take(4).collect();
        let mut max_w = 0.0f32;
        for line in &lines {
            let w = renderer.measure_text_x(line, line.chars().count(), FontKind::Sm);
            if w > max_w {
                max_w = w;
            }
        }
        let total_w = (max_w.ceil() as i32 + 28).clamp(80, 340);
        let total_h = (lines.len() as i32 * 20 + 14).clamp(TOOLTIP_H, 108);
        let cx = (anchor_rect.left + anchor_rect.right) / 2;
        let x = (cx - total_w / 2).clamp(
            work_area.left + 8,
            (work_area.right - total_w - 8).max(work_area.left + 8),
        );
        let y = (anchor_rect.top - total_h - 8).max(work_area.top + 8);
        self.group_label = key;
        self.tooltip_label = Some(clean);
        self.anchor_rect = anchor_rect;
        self.hover_idx = None;
        self.hover_close = None;
        self.hover_pin = None;
        self.hover_move = None;
        self.window_rect = RECT {
            left: x,
            top: y,
            right: x + total_w,
            bottom: y + total_h,
        };
        (Some(self.window_rect), old_handles)
    }

    pub fn load_for_group_staged(
        &mut self,
        host_hwnd: HWND,
        label: String,
        anchor_rect: RECT,
        work_area: RECT,
        show_window_actions: bool,
    ) -> (Option<RECT>, Vec<isize>) {
        let old_handles = self.take_existing_handles();
        self.tooltip_label = None;
        let windows = find_windows_for_taskbar_button(&label);
        if windows.is_empty() {
            self.items.clear();
            return (None, old_handles);
        }
        let max_cards = (((work_area.right - work_area.left) - 24) / (CARD_W + CARD_GAP)).clamp(1, 6) as usize;
        self.show_window_actions = show_window_actions;
        self.monitor_count = if show_window_actions {
            crate::window_actions::monitor_count()
        } else {
            1
        };
        self.items = windows
            .into_iter()
            .take(max_cards)
            .map(|mut item| {
                item.is_pinned = show_window_actions
                    && crate::window_actions::is_window_pinned(item.hwnd.0 as isize);
                item
            })
            .collect();
        self.group_label = label;
        self.anchor_rect = anchor_rect;
        self.hover_idx = None;
        self.hover_close = None;
        self.hover_pin = None;
        self.hover_move = None;

        self.compute_window_rect(work_area);

        // Register zero-CPU live DWM thumbnails HIDDEN first so `DwmQueryThumbnailSourceSize` works
        // for exact aspect fitting while preventing any 1-frame flash before UpdateLayeredWindow resizes host_hwnd.
        let single = self.items.len() == 1;
        for (i, item) in self.items.iter_mut().enumerate() {
            let dst = card_thumb_rect(i, single);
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
                        opacity: 0,
                        fVisible: BOOL(0),
                        fSourceClientAreaOnly: BOOL(1),
                        ..Default::default()
                    };
                    let _ = DwmUpdateThumbnailProperties(ht, &props);
                }
            }
        }
        (Some(self.window_rect), old_handles)
    }

    fn compute_window_rect(&mut self, work_area: RECT) {
        let n = self.items.len() as i32;
        let (total_w, total_h) = if n == 1 {
            (SINGLE_CARD_W, SINGLE_CARD_H)
        } else {
            (PAD * 2 + n * CARD_W + (n - 1).max(0) * CARD_GAP, PAD * 2 + CARD_H)
        };

        let cx = (self.anchor_rect.left + self.anchor_rect.right) / 2;
        let x = (cx - total_w / 2).clamp(
            work_area.left + 8,
            (work_area.right - total_w - 8).max(work_area.left + 8),
        );
        let y = (self.anchor_rect.top - total_h - 10).max(work_area.top + 8);
        self.window_rect = RECT {
            left: x,
            top: y,
            right: x + total_w,
            bottom: y + total_h,
        };
    }

    /// Removes one card (after sending `WM_CLOSE` to its window) and relayouts remaining thumbnails in place.
    /// Returns `None` if no cards remain (caller should close the preview window).
    pub fn remove_item_at(&mut self, idx: usize, work_area: RECT) -> Option<RECT> {
        if idx >= self.items.len() {
            return (!self.items.is_empty()).then_some(self.window_rect);
        }
        let removed = self.items.remove(idx);
        if removed.thumb_handle != 0 {
            unsafe {
                let _ = DwmUnregisterThumbnail(removed.thumb_handle);
            }
        }
        self.hover_idx = None;
        self.hover_close = None;
        self.hover_pin = None;
        self.hover_move = None;
        if self.items.is_empty() {
            return None;
        }
        self.compute_window_rect(work_area);
        let single = self.items.len() == 1;
        for (i, item) in self.items.iter_mut().enumerate() {
            let dst = card_thumb_rect(i, single);
            if item.thumb_handle != 0 {
                let fit_dst = fit_thumbnail_aspect(item.thumb_handle, dst);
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
                unsafe {
                    let _ = DwmUpdateThumbnailProperties(item.thumb_handle, &props);
                }
            } else {
                item.fit_rect = dst;
            }
        }
        Some(self.window_rect)
    }

    pub fn hit_card_index(&self, lx: i32, ly: i32) -> Option<usize> {
        let single = self.items.len() == 1;
        for i in 0..self.items.len() {
            let (cx, cy, cw, ch) = card_bounds(i, single);
            if lx >= cx && lx <= cx + cw && ly >= cy && ly <= cy + ch {
                return Some(i);
            }
        }
        None
    }

    pub fn render(&self, r: &mut FlyoutRenderer, cfg: &Config) {
        let pal = r.palette(cfg);
        if let Some(tip) = &self.tooltip_label
            && self.items.is_empty()
        {
            let w = (self.window_rect.right - self.window_rect.left) as f32;
            let h = (self.window_rect.bottom - self.window_rect.top) as f32;
            let lines: Vec<&str> = tip.lines().take(4).collect();
            if lines.len() <= 1 {
                r.draw_text(tip, 12.0, 0.0, w - 24.0, h, FontKind::Sm, TextAlign::Center, pal.text);
            } else {
                let start_y = 7.0;
                for (i, line) in lines.iter().enumerate() {
                    let fk = if i == 0 { FontKind::Sm } else { FontKind::Xs };
                    let col = if i == 0 { pal.text } else { pal.muted };
                    r.draw_text(
                        line,
                        12.0,
                        start_y + (i as f32) * 20.0,
                        w - 24.0,
                        20.0,
                        fk,
                        TextAlign::Left,
                        col,
                    );
                }
            }
            return;
        }
        let single = self.items.len() == 1;
        for (i, item) in self.items.iter().enumerate() {
            let (ix, iy, iw, ih) = card_bounds(i, single);
            let cx = ix as f32;
            let cy = iy as f32;
            let cw = iw as f32;
            let ch = ih as f32;
            let is_hov = self.hover_idx == Some(i);
            if single {
                // Single-window preview uses the Liquid Glass outer shell directly (no redundant nested box).
                if is_hov {
                    let rad = cfg.flyout_rounding as f32;
                    r.fill_rounded_rect(0.0, 0.0, cw, ch, rad, pal.card_hover);
                    r.stroke_rounded_rect(0.75, 0.75, cw - 1.5, ch - 1.5, rad, 1.3, pal.accent);
                }
            } else {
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
            }
            let hpad = if single { 10.0 } else { 8.0 };
            let vpad = if single { 7.0 } else { 5.0 };
            let show_pin = self.show_window_actions;
            let show_move = show_pin && self.monitor_count >= 2;
            let btn_count = 1 + usize::from(show_pin) + usize::from(show_move);
            let reserved_right = 24.0 + (btn_count as f32) * 22.0;

            if !item.exe_path.is_empty() {
                let _ = r.draw_file_icon(&item.exe_path, cx + hpad, cy + vpad + 2.0, 16.0);
            }
            let ru = cfg.ui_lang == "ru";
            let (header_text, header_col) = if self.hover_pin == Some(i) {
                let lbl = if item.is_pinned {
                    if ru { "Открепить сверху" } else { "Unpin from top" }
                } else if ru {
                    "Поверх всех окон"
                } else {
                    "Always on top"
                };
                (lbl, pal.accent)
            } else if self.hover_move == Some(i) {
                let lbl = if ru { "На другой экран" } else { "Move to screen" };
                (lbl, pal.accent)
            } else {
                (item.title.as_str(), pal.text)
            };
            r.draw_text(
                header_text,
                cx + hpad + 20.0,
                cy + vpad - 2.0,
                (cw - hpad * 2.0 - reserved_right).max(32.0),
                HEADER_H as f32 - 2.0,
                FontKind::Xs,
                TextAlign::Left,
                header_col,
            );

            let by = cy + vpad;
            // Close button `×`
            let bx_close = cx + cw - hpad - 20.0;
            let close_hov = self.hover_close == Some(i);
            if close_hov {
                r.fill_rounded_rect(bx_close, by, 20.0, 20.0, 6.0, pal.danger);
            }
            r.draw_text(
                "×",
                bx_close,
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

            // Always on Top pushpin button
            if show_pin {
                let bx_pin = bx_close - 22.0;
                let pin_hov = self.hover_pin == Some(i);
                if item.is_pinned {
                    let fill_a = if pin_hov { 0.34 } else { 0.22 };
                    r.fill_rounded_rect(
                        bx_pin,
                        by,
                        20.0,
                        20.0,
                        6.0,
                        RgbaF::new(pal.accent.r, pal.accent.g, pal.accent.b, fill_a),
                    );
                    r.stroke_rounded_rect(
                        bx_pin + 0.5,
                        by + 0.5,
                        19.0,
                        19.0,
                        6.0,
                        1.0,
                        RgbaF::new(pal.accent.r, pal.accent.g, pal.accent.b, 0.72),
                    );
                } else if pin_hov {
                    r.fill_rounded_rect(bx_pin, by, 20.0, 20.0, 6.0, pal.card_active);
                }
                let pc = if item.is_pinned {
                    pal.accent
                } else if pin_hov {
                    pal.text
                } else {
                    pal.muted
                };
                let px = bx_pin + 10.0;
                let py = by + 10.0;
                // 45-degree pushpin icon (tilted head + collar + needle).
                r.draw_line(px + 0.4, py - 4.5, px + 4.5, py - 0.4, 1.5, pc);
                r.draw_line(px + 1.2, py - 3.6, px - 1.4, py - 1.0, 1.2, pc);
                r.draw_line(px + 3.6, py - 1.2, px + 1.0, py + 1.4, 1.2, pc);
                r.draw_line(px - 2.2, py - 1.5, px + 1.5, py + 2.2, 1.4, pc);
                r.draw_line(px - 0.3, py + 0.3, px - 4.4, py + 4.4, 1.3, pc);

                // Move to another monitor button (shown only when >= 2 monitors exist)
                if show_move {
                    let bx_move = bx_pin - 22.0;
                    let move_hov = self.hover_move == Some(i);
                    if move_hov {
                        r.fill_rounded_rect(bx_move, by, 20.0, 20.0, 6.0, pal.card_active);
                    }
                    let mc = if move_hov { pal.accent } else { pal.muted };
                    let mx = bx_move + 10.0;
                    let my = by + 10.0;
                    // Screen rectangle + stand + right arrow.
                    r.stroke_rounded_rect(mx - 5.6, my - 4.0, 9.2, 6.8, 1.4, 1.15, mc);
                    r.draw_line(mx - 2.6, my + 4.1, mx + 0.6, my + 4.1, 1.15, mc);
                    r.draw_line(mx - 1.0, my - 0.6, mx + 5.4, my - 0.6, 1.35, mc);
                    r.draw_line(mx + 3.1, my - 2.7, mx + 5.4, my - 0.6, 1.25, mc);
                    r.draw_line(mx + 3.1, my + 1.5, mx + 5.4, my - 0.6, 1.25, mc);
                }
            }
            // Subtle hairline border fitted tightly to the live DWM thumbnail rect (no dark letterbox bars!)
            let tr = if item.fit_rect.right > item.fit_rect.left {
                item.fit_rect
            } else {
                card_thumb_rect(i, single)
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
        let mut new_pin = None;
        let mut new_move = None;
        let single = self.items.len() == 1;
        let hpad = if single { 10 } else { 8 };
        let vpad = if single { 7 } else { 5 };
        let show_pin = self.show_window_actions;
        let show_move = show_pin && self.monitor_count >= 2;
        for i in 0..self.items.len() {
            let (cx, cy, cw, ch) = card_bounds(i, single);
            if lx >= cx && lx <= cx + cw && ly >= cy && ly <= cy + ch {
                new_hov = Some(i);
                let bx_close = cx + cw - hpad - 20;
                let by = cy + vpad;
                if ly >= by && ly <= by + 20 {
                    if lx >= bx_close && lx <= bx_close + 20 {
                        new_close = Some(i);
                    } else if show_pin {
                        let bx_pin = bx_close - 22;
                        let bx_move = bx_pin - 22;
                        if lx >= bx_pin && lx <= bx_pin + 20 {
                            new_pin = Some(i);
                        } else if show_move && lx >= bx_move && lx <= bx_move + 20 {
                            new_move = Some(i);
                        }
                    }
                }
                break;
            }
        }
        let changed = new_hov != self.hover_idx
            || new_close != self.hover_close
            || new_pin != self.hover_pin
            || new_move != self.hover_move;
        self.hover_idx = new_hov;
        self.hover_close = new_close;
        self.hover_pin = new_pin;
        self.hover_move = new_move;
        changed
    }

    pub fn on_click(&mut self, lx: i32, ly: i32, middle: bool) -> PreviewClickResult {
        self.on_mouse_move(lx, ly);
        if !middle {
            if let Some(i) = self.hover_close
                && self.items.get(i).is_some()
            {
                self.clear_peek();
                return PreviewClickResult::CloseIndex(i);
            }
            if let Some(i) = self.hover_pin
                && self.items.get(i).is_some()
            {
                self.clear_peek();
                return PreviewClickResult::TogglePinIndex(i);
            }
            if let Some(i) = self.hover_move
                && self.items.get(i).is_some()
            {
                self.clear_peek();
                return PreviewClickResult::MoveMonitorIndex(i);
            }
        }
        if let Some(i) = self.hover_idx
            && let Some(target_hwnd) = self.items.get(i).map(|it| it.hwnd)
        {
            self.clear_peek();
            if middle {
                return PreviewClickResult::CloseIndex(i);
            }
            activate_target_window(target_hwnd);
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
    CloseIndex(usize),
    TogglePinIndex(usize),
    MoveMonitorIndex(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewMenuAction {
    None,
    Restore,
    Minimize,
    MinimizeToTray,
    TogglePin,
    MoveToMonitor(usize),
    Maximize,
    CloseOne,
    CloseAll,
}

const CMD_RESTORE: usize = 101;
const CMD_MINIMIZE: usize = 102;
const CMD_MAXIMIZE: usize = 103;
const CMD_CLOSE_ONE: usize = 104;
const CMD_CLOSE_ALL: usize = 105;
const CMD_MINIMIZE_TO_TRAY: usize = 106;
const CMD_TOGGLE_PIN: usize = 107;
const CMD_MOVE_MONITOR_BASE: usize = 200;

/// Displays a native Win32 context menu for a preview card at screen point `(sx, sy)`.
/// Must be called outside any `UI_STATE` borrow because `TrackPopupMenuEx` runs a modal message loop.
#[allow(clippy::too_many_arguments)]
pub fn show_card_context_menu(
    owner_hwnd: HWND,
    sx: i32,
    sy: i32,
    target_hwnd: HWND,
    group_count: usize,
    allow_minimize_to_tray: bool,
    allow_window_actions: bool,
    ru: bool,
) -> PreviewMenuAction {
    unsafe {
        let Ok(menu) = CreatePopupMenu() else {
            return PreviewMenuAction::None;
        };
        let minimized = IsIconic(target_hwnd).as_bool();
        let maximized = IsZoomed(target_hwnd).as_bool();

        let restore_lbl = HSTRING::from(if ru { "Восстановить" } else { "Restore" });
        let min_lbl = HSTRING::from(if ru { "Свернуть" } else { "Minimize" });
        let tray_lbl = HSTRING::from(if ru { "Свернуть в трей" } else { "Minimize to tray" });
        let max_lbl = HSTRING::from(if ru { "Развернуть" } else { "Maximize" });
        let close_lbl = HSTRING::from(if ru { "Закрыть окно" } else { "Close window" });

        let restore_flags = if minimized || maximized { MF_STRING } else { MF_STRING | MF_GRAYED };
        let min_flags = if !minimized { MF_STRING } else { MF_STRING | MF_GRAYED };
        let max_flags = if !maximized { MF_STRING } else { MF_STRING | MF_GRAYED };

        let _ = AppendMenuW(menu, restore_flags, CMD_RESTORE, PCWSTR(restore_lbl.as_ptr()));
        let _ = AppendMenuW(menu, min_flags, CMD_MINIMIZE, PCWSTR(min_lbl.as_ptr()));
        if allow_minimize_to_tray {
            let _ = AppendMenuW(menu, MF_STRING, CMD_MINIMIZE_TO_TRAY, PCWSTR(tray_lbl.as_ptr()));
        }
        let _ = AppendMenuW(menu, max_flags, CMD_MAXIMIZE, PCWSTR(max_lbl.as_ptr()));

        let mut move_targets: Vec<usize> = Vec::new();
        if allow_window_actions {
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            let pinned = crate::window_actions::is_window_pinned(target_hwnd.0 as isize);
            let pin_lbl = HSTRING::from(if ru { "Поверх всех окон" } else { "Always on top" });
            let pin_flags = if pinned { MF_STRING | MF_CHECKED } else { MF_STRING };
            let _ = AppendMenuW(menu, pin_flags, CMD_TOGGLE_PIN, PCWSTR(pin_lbl.as_ptr()));

            let monitors = crate::window_actions::list_monitors();
            if monitors.len() >= 2 {
                let cur_idx = crate::window_actions::window_monitor_index(
                    target_hwnd.0 as isize,
                    &monitors,
                );
                for m in monitors.iter().filter(|m| Some(m.index) != cur_idx) {
                    let short = if m.friendly_name.is_empty() {
                        String::new()
                    } else {
                        let s: String = m.friendly_name.chars().take(18).collect();
                        format!(" ({s})")
                    };
                    let txt = if ru {
                        format!("Перенести на экран {}{short}", m.index)
                    } else {
                        format!("Move to screen {}{short}", m.index)
                    };
                    let lbl = HSTRING::from(txt);
                    let cmd_id = CMD_MOVE_MONITOR_BASE + move_targets.len();
                    move_targets.push(m.index);
                    let _ = AppendMenuW(menu, MF_STRING, cmd_id, PCWSTR(lbl.as_ptr()));
                }
            }
        }

        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, CMD_CLOSE_ONE, PCWSTR(close_lbl.as_ptr()));
        if group_count > 1 {
            let all_txt = if ru {
                format!("Закрыть все окна ({group_count})")
            } else {
                format!("Close all windows ({group_count})")
            };
            let all_lbl = HSTRING::from(all_txt);
            let _ = AppendMenuW(menu, MF_STRING, CMD_CLOSE_ALL, PCWSTR(all_lbl.as_ptr()));
        }

        let _ = SetForegroundWindow(owner_hwnd);
        let cmd = TrackPopupMenuEx(
            menu,
            (TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY).0,
            sx,
            sy,
            owner_hwnd,
            None,
        )
        .0 as usize;
        let _ = DestroyMenu(menu);

        match cmd {
            CMD_RESTORE => PreviewMenuAction::Restore,
            CMD_MINIMIZE => PreviewMenuAction::Minimize,
            CMD_MINIMIZE_TO_TRAY => PreviewMenuAction::MinimizeToTray,
            CMD_TOGGLE_PIN => PreviewMenuAction::TogglePin,
            CMD_MAXIMIZE => PreviewMenuAction::Maximize,
            CMD_CLOSE_ONE => PreviewMenuAction::CloseOne,
            CMD_CLOSE_ALL => PreviewMenuAction::CloseAll,
            c if c >= CMD_MOVE_MONITOR_BASE => move_targets
                .get(c - CMD_MOVE_MONITOR_BASE)
                .copied()
                .map_or(PreviewMenuAction::None, PreviewMenuAction::MoveToMonitor),
            _ => PreviewMenuAction::None,
        }
    }
}

/// Parses taskbar button suffix (e.g. `"Проводник — 3 запущенных окна"`, `"Opera - 2 running windows"`)
/// and returns `true` if it reports 2 or more open windows in the group.
pub fn is_multi_window_label(raw: &str) -> bool {
    let s = raw.trim();
    for sep in ["—", "–", " - "] {
        if let Some((_, tail)) = s.rsplit_once(sep) {
            let tl = tail.trim().to_lowercase();
            if is_running_window_suffix(&tl) {
                let digits: String = tl.chars().skip_while(|c| !c.is_ascii_digit()).take_while(|c| c.is_ascii_digit()).collect();
                if let Ok(n) = digits.parse::<u32>()
                    && n >= 2
                {
                    return true;
                }
            }
        }
    }
    false
}

/// Clears any stuck hidden/cloaked native `TaskListThumbnailWnd` popup state in Explorer.
pub fn dismiss_native_thumbnail_if_visible() {
    unsafe {
        let cls = windows::core::w!("TaskListThumbnailWnd");
        let mut prev = HWND::default();
        for _ in 0..8 {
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
                let _ = PostMessageW(Some(next), WM_CANCELMODE, WPARAM(0), LPARAM(0));
            }
            prev = next;
        }
    }
}

fn card_bounds(idx: usize, single: bool) -> (i32, i32, i32, i32) {
    if single {
        (0, 0, SINGLE_CARD_W, SINGLE_CARD_H)
    } else {
        (PAD + (idx as i32) * (CARD_W + CARD_GAP), PAD, CARD_W, CARD_H)
    }
}

fn card_thumb_rect(idx: usize, single: bool) -> RECT {
    let (cx, cy, cw, ch) = card_bounds(idx, single);
    let pad_x = if single { 10 } else { 6 };
    let pad_b = if single { 10 } else { 6 };
    let top_off = if single { HEADER_H + 5 } else { HEADER_H + 2 };
    RECT {
        left: cx + pad_x,
        top: cy + top_off,
        right: cx + cw - pad_x,
        bottom: cy + ch - pad_b,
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

/// Fast kernel-side check that screen point `(sx, sy)` lands directly on our uncovered secondary tray mirror.
pub fn is_point_on_mirror_surface(sx: i32, sy: i32) -> bool {
    unsafe {
        let hit = WindowFromPoint(POINT { x: sx, y: sy });
        if hit.is_invalid() {
            return false;
        }
        let root = GetAncestor(hit, GA_ROOT);
        let root_cls = win32_api::get_class_name(if root.is_invalid() { hit } else { root });
        root_cls == "TaskbarFlow_TrayMirror"
    }
}

/// Pure in-memory hit-test against background-cached `MSTaskListWClass` buttons (running windows only).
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

/// Pure in-memory hit-test against ALL taskbar buttons (both running apps and unlaunched pinned icons).
pub fn find_any_taskbar_button_at(
    buttons: &[TaskbarButtonInfo],
    sx: i32,
    sy: i32,
) -> Option<&TaskbarButtonInfo> {
    buttons.iter().find(|b| {
        sx >= b.rect.left && sx < b.rect.right && sy >= b.rect.top && sy < b.rect.bottom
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

#[derive(Default)]
struct WindowOrderRegistry {
    next_seq: u64,
    seen: HashMap<isize, u64>,
}

impl WindowOrderRegistry {
    /// Assigns stable oldest-first sequence numbers from a Z-ordered window list (front-to-back).
    /// First-seen windows are numbered in reverse Z-order (oldest/bottom = smallest seq = leftmost card),
    /// and existing windows keep their original seq so focus switches never reshuffle preview cards.
    fn order_oldest_first(&mut self, mut items: Vec<PreviewWindowItem>) -> Vec<PreviewWindowItem> {
        let live: HashSet<isize> = items.iter().map(|w| w.hwnd.0 as isize).collect();
        self.seen.retain(|k, _| live.contains(k));
        for w in items.iter().rev() {
            let key = w.hwnd.0 as isize;
            self.seen.entry(key).or_insert_with(|| {
                self.next_seq += 1;
                self.next_seq
            });
        }
        items.sort_by_key(|w| self.seen.get(&(w.hwnd.0 as isize)).copied().unwrap_or(u64::MAX));
        items
    }
}

static WINDOW_ORDER_REGISTRY: OnceLock<Mutex<WindowOrderRegistry>> = OnceLock::new();

pub fn find_windows_for_taskbar_button(raw_label: &str) -> Vec<PreviewWindowItem> {
    let all = enumerate_taskbar_app_windows();
    let ordered = WINDOW_ORDER_REGISTRY
        .get_or_init(|| Mutex::new(WindowOrderRegistry::default()))
        .lock()
        .map(|mut reg| reg.order_oldest_first(all))
        .unwrap_or_default();
    match_windows_for_label(raw_label, ordered)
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
                is_pinned: false,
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

pub fn activate_target_window(hwnd: HWND) {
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

pub fn restore_target_window(hwnd: HWND) {
    unsafe {
        let _ = AllowSetForegroundWindow(ASFW_ANY);
        let _ = ShowWindowAsync(hwnd, SW_RESTORE);
        SwitchToThisWindow(hwnd, true);
        let _ = SetForegroundWindow(hwnd);
    }
}

pub fn minimize_target_window(hwnd: HWND) {
    unsafe {
        let _ = ShowWindowAsync(hwnd, SW_MINIMIZE);
    }
}

pub fn maximize_target_window(hwnd: HWND) {
    unsafe {
        let _ = AllowSetForegroundWindow(ASFW_ANY);
        let _ = ShowWindowAsync(hwnd, SW_MAXIMIZE);
        SwitchToThisWindow(hwnd, true);
        let _ = SetForegroundWindow(hwnd);
    }
}

pub fn close_target_window(hwnd: HWND) {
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
                is_pinned: false,
            },
            PreviewWindowItem {
                hwnd: HWND(11 as *mut _),
                title: "Steam".to_string(),
                exe_path: r"E:\Steam\bin\cef\cef.win64\steamwebhelper.exe".to_string(),
                thumb_handle: 0,
                fit_rect: RECT::default(),
                is_pinned: false,
            },
            PreviewWindowItem {
                hwnd: HWND(12 as *mut _),
                title: "Telegram (3047010)".to_string(),
                exe_path: r"E:\Программы\Telegram Desktop\Telegram.exe".to_string(),
                thumb_handle: 0,
                fit_rect: RECT::default(),
                is_pinned: false,
            },
            PreviewWindowItem {
                hwnd: HWND(13 as *mut _),
                title: "Оплата заказа — ЮKassa - Opera".to_string(),
                exe_path: r"E:\Opera GX\opera.exe".to_string(),
                thumb_handle: 0,
                fit_rect: RECT::default(),
                is_pinned: false,
            },
            PreviewWindowItem {
                hwnd: HWND(14 as *mut _),
                title: "Диспетчер задач".to_string(),
                exe_path: r"C:\Windows\System32\Taskmgr.exe".to_string(),
                thumb_handle: 0,
                fit_rect: RECT::default(),
                is_pinned: false,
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
                hwnd: HWND(std::ptr::dangling_mut()),
                title: "T3MAIN / TaskbarFlow: лаг Пуска, скролл поиска".to_string(),
                exe_path: r"C:\Apps\T3 Code (Nightly).exe".to_string(),
                thumb_handle: 0,
                fit_rect: RECT::default(),
                is_pinned: false,
            },
            PreviewWindowItem {
                hwnd: HWND(2 as *mut _),
                title: "TaskbarFlow Studio".to_string(),
                exe_path: r"E:\Программы\TaskbarFlow\TaskbarFlow.exe".to_string(),
                thumb_handle: 0,
                fit_rect: RECT::default(),
                is_pinned: false,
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
                is_pinned: false,
            },
            PreviewWindowItem {
                hwnd: HWND(11 as *mut _),
                title: "Steam".to_string(),
                exe_path: r"C:\Steam\steam.exe".to_string(),
                thumb_handle: 0,
                fit_rect: RECT::default(),
                is_pinned: false,
            },
        ];
        let matched = match_windows_for_label("Проводник — 1 запущенное окно", windows);
        assert_eq!(matched.len(), 1);
        assert_eq!(matched[0].title, "Загрузки");
    }

    #[test]
    fn window_order_keeps_oldest_left_and_stable_on_zorder_change() {
        let mk = |id: usize, title: &str| PreviewWindowItem {
            hwnd: HWND(id as *mut _),
            title: title.to_string(),
            exe_path: r"C:\Windows\explorer.exe".to_string(),
            thumb_handle: 0,
            fit_rect: RECT::default(),
            is_pinned: false,
        };
        let mut reg = WindowOrderRegistry::default();
        // EnumWindows returns front-to-back: W3 (newest/active), W2, W1 (oldest).
        let first = reg.order_oldest_first(vec![mk(3, "W3"), mk(2, "W2"), mk(1, "W1")]);
        assert_eq!(
            first.iter().map(|w| w.title.as_str()).collect::<Vec<_>>(),
            vec!["W1", "W2", "W3"]
        );
        // After user clicks W1 (now frontmost in Z-order) and opens W4: W1..W3 stay in place, W4 appends on right.
        let second = reg.order_oldest_first(vec![mk(1, "W1"), mk(4, "W4"), mk(3, "W3"), mk(2, "W2")]);
        assert_eq!(
            second.iter().map(|w| w.title.as_str()).collect::<Vec<_>>(),
            vec!["W1", "W2", "W3", "W4"]
        );
    }

    #[test]
    fn multi_window_label_detects_two_or_more_windows() {
        assert!(!is_multi_window_label("Проводник\u{00A0}—1 запущенное окно"));
        assert!(is_multi_window_label("Проводник\u{00A0}—3 запущенных окна"));
        assert!(is_multi_window_label("Opera GX - 2 running windows"));
        assert!(!is_multi_window_label("Discord"));
    }

    #[test]
    fn remove_item_at_keeps_preview_open_until_last_window_closed() {
        let mut st = PreviewState::empty();
        st.anchor_rect = RECT { left: 400, top: 1040, right: 448, bottom: 1080 };
        st.items = vec![
            PreviewWindowItem {
                hwnd: HWND(std::ptr::dangling_mut()),
                title: "First".into(),
                exe_path: String::new(),
                thumb_handle: 0,
                fit_rect: RECT::default(),
                is_pinned: false,
            },
            PreviewWindowItem {
                hwnd: HWND(2 as *mut _),
                title: "Second".into(),
                exe_path: String::new(),
                thumb_handle: 0,
                fit_rect: RECT::default(),
                is_pinned: false,
            },
        ];
        let work = RECT { left: 0, top: 0, right: 1920, bottom: 1040 };
        let r1 = st.remove_item_at(0, work);
        assert!(r1.is_some(), "preview should remain open with 1 card left");
        assert_eq!(st.items.len(), 1);
        assert_eq!(st.items[0].title, "Second");
        let r2 = st.remove_item_at(0, work);
        assert!(r2.is_none(), "preview should close when last card is removed");
    }
}
