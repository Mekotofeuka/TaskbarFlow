use crate::config::{Config, RgbaColor, TaskbarStyleMode, UiTheme};
use crate::win32_api;
use std::collections::HashMap;
use std::sync::Once;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION, COLORONCOLOR,
    CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, HBITMAP,
    HDC, HGDIOBJ, PaintDesktop, ReleaseDC, SRCCOPY, SelectObject, SetStretchBltMode,
    SetViewportOrgEx, StretchBlt,
};
use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, EnumChildWindows, EnumWindows, FindWindowExW,
    GW_HWNDNEXT, GWL_EXSTYLE, GetWindow, GetWindowLongPtrW, HWND_NOTOPMOST, HWND_TOPMOST,
    IsIconic, IsWindowVisible, PW_RENDERFULLCONTENT, RegisterClassW, SW_HIDE, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOREDRAW, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, SetWindowPos, ShowWindow, ULW_ALPHA,
    UpdateLayeredWindow, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::{BOOL, PCWSTR};

const GLASS_CLASS_NAME: PCWSTR = windows::core::w!("TaskbarFlow_LiquidGlass");
static REGISTER_ONCE: Once = Once::new();

const LIVE_ECO_INTERVAL_AC: Duration = Duration::from_millis(100); // 10 FPS recommended eco mode
const LIVE_ECO_INTERVAL_BAT: Duration = Duration::from_millis(200); // 5 FPS on battery
const LIVE_IDLE_PROBE_INTERVAL: Duration = Duration::from_millis(750); // low-CPU probe when paused/static

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GlassPill {
    pub x1: i32,
    pub y1: i32,
    pub x2: i32,
    pub y2: i32,
    pub radius: i32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GlassRenderKey {
    pub rect: (i32, i32, i32, i32),
    pub pills: Vec<GlassPill>,
    pub segmented: bool,
    pub refraction: u8,
    pub dispersion: u8,
    pub blur: u8,
    pub specular: u8,
    pub tint: RgbaColor,
    pub opacity: u8,
}

/// Captures `hwnd` via `PrintWindow(PW_RENDERFULLCONTENT)` into a transient DIB sized to the
/// window up to the bottom of the intersecting strip, copies ONLY the exact intersecting rectangle
/// into `dst`, and frees the temporary DIB immediately so steady-state daemon RAM stays minimal.
fn capture_window_slice(
    hwnd: HWND,
    win_rect: RECT,
    clip_rect: RECT,
    dst_rect: RECT,
    dst: &mut [u8],
) -> bool {
    if win32_api::is_hung_window(hwnd) {
        return false;
    }
    let ww = win_rect.right - win_rect.left;
    let wh = win_rect.bottom - win_rect.top;
    if ww <= 0 || wh <= 0 {
        return false;
    }
    let ix1 = dst_rect.left.max(clip_rect.left).max(win_rect.left);
    let iy1 = dst_rect.top.max(clip_rect.top).max(win_rect.top);
    let ix2 = dst_rect.right.min(clip_rect.right).min(win_rect.right);
    let iy2 = dst_rect.bottom.min(clip_rect.bottom).min(win_rect.bottom);
    let cw = ix2 - ix1;
    let ch = iy2 - iy1;
    if cw <= 0 || ch <= 0 {
        return false;
    }

    // DWM PW_RENDERFULLCONTENT ignores SetViewportOrgEx and always blits starting at (0, 0)
    // of the target window. Allocate up to `iy2 - win_rect.top` rows transiently, extract the
    // exact intersecting strip, and release the DIB immediately (0 B persistent overhead).
    let cap_w = ww;
    let cap_h = (iy2 - win_rect.top).clamp(1, wh);

    // SAFETY: Allocates and frees one transient top-down 32-bit DIB scoped to this call.
    unsafe {
        let screen_dc = GetDC(None);
        if screen_dc.is_invalid() {
            return false;
        }
        let mem_dc = CreateCompatibleDC(Some(screen_dc));
        let _ = ReleaseDC(None, screen_dc);
        if mem_dc.is_invalid() {
            return false;
        }
        let (dib, bits) = create_top_down_dib(mem_dc, cap_w, cap_h);
        if dib.is_invalid() || bits.is_null() {
            if !dib.is_invalid() {
                let _ = DeleteObject(HGDIOBJ(dib.0));
            }
            let _ = DeleteDC(mem_dc);
            return false;
        }
        let old = SelectObject(mem_dc, HGDIOBJ(dib.0));

        let t0 = Instant::now();
        let mut ok = PrintWindow(hwnd, mem_dc, PRINT_WINDOW_FLAGS(PW_RENDERFULLCONTENT)).as_bool();
        if !ok && t0.elapsed() < Duration::from_millis(25) && !win32_api::is_hung_window(hwnd) {
            ok = PrintWindow(hwnd, mem_dc, PRINT_WINDOW_FLAGS(0)).as_bool();
        }

        let mut copied = false;
        if ok {
            let cap_w_u = cap_w as usize;
            let cap_h_u = cap_h as usize;
            let pixels = std::slice::from_raw_parts(bits as *const u8, cap_w_u * cap_h_u * 4);
            let sx0 = (ix1 - win_rect.left) as usize;
            let sy0 = (iy1 - win_rect.top) as usize;
            let copy_w = cw as usize;
            let copy_h = ch as usize;

            // Reject completely black blank captures from DRM/unrendered surfaces by probing 3 rows.
            let has_content = [copy_h / 4, copy_h / 2, (copy_h * 3) / 4].into_iter().any(|ry| {
                let row_off = (sy0 + ry.min(copy_h.saturating_sub(1))) * cap_w_u;
                let sample_start = (row_off + sx0) * 4;
                let sample_end = (sample_start + copy_w * 4).min(pixels.len());
                pixels[sample_start..sample_end]
                    .chunks_exact(4)
                    .step_by(8)
                    .any(|p| p[0] > 2 || p[1] > 2 || p[2] > 2)
            });

            if has_content {
                let dst_w = (dst_rect.right - dst_rect.left) as usize;
                let dx0 = (ix1 - dst_rect.left) as usize;
                let dy0 = (iy1 - dst_rect.top) as usize;
                for row in 0..copy_h {
                    let src_off = ((sy0 + row) * cap_w_u + sx0) * 4;
                    let dst_off = ((dy0 + row) * dst_w + dx0) * 4;
                    dst[dst_off..dst_off + copy_w * 4]
                        .copy_from_slice(&pixels[src_off..src_off + copy_w * 4]);
                }
                copied = true;
            }
        }

        let _ = SelectObject(mem_dc, old);
        let _ = DeleteObject(HGDIOBJ(dib.0));
        let _ = DeleteDC(mem_dc);
        copied
    }
}

struct BackdropOverlay {
    hwnd: HWND,
    visible: bool,
    offset_dirty: bool,
    last_key: Option<GlassRenderKey>,
    last_bg_hash: u64,
    blurred_valid: bool,
    last_blur: u8,
    last_rect: (i32, i32, i32, i32),

    // Per-monitor taskbar-strip wallpaper cache (~300 KB, never a 16 MB full-screen snapshot).
    wp_strip_buf: Vec<u8>,
    wp_valid: bool,
    wp_is_live: bool,
    wp_live_animating: bool,
    wp_static_streak: u8,
    wp_black_streak: u8,
    wp_strip_hash: u64,
    last_wp_capture: Option<Instant>,

    // Cached overlapping-window signature & capture timestamps to avoid 400ms full-window PrintWindow readbacks.
    last_overlap_sig: Vec<(u64, RECT, RECT)>,
    last_overlap_capture: Option<Instant>,
    overlap_valid: bool,

    src_buf: Vec<u8>,
    tmp_buf: Vec<u8>,
    out_buf: Vec<u8>,
    present_dc: HDC,
    present_dib: HBITMAP,
    present_old: HGDIOBJ,
    present_bits: *mut u8,
    present_dims: (i32, i32),
}

impl BackdropOverlay {
    fn free_present_surface(&mut self) {
        // SAFETY: Frees cached GDI surface owned exclusively by this overlay.
        unsafe {
            if !self.present_dc.is_invalid() {
                if !self.present_old.is_invalid() {
                    let _ = SelectObject(self.present_dc, self.present_old);
                    self.present_old = HGDIOBJ::default();
                }
                if !self.present_dib.is_invalid() {
                    let _ = DeleteObject(HGDIOBJ(self.present_dib.0));
                    self.present_dib = HBITMAP::default();
                }
                let _ = DeleteDC(self.present_dc);
                self.present_dc = HDC::default();
            }
        }
        self.present_bits = std::ptr::null_mut();
        self.present_dims = (0, 0);
    }

    fn present(&mut self, x: i32, y: i32, w: i32, h: i32) {
        // SAFETY: Reuses a persistent top-down DIB across 240Hz frames, recreating only on resize.
        unsafe {
            let screen_dc = GetDC(None);
            if screen_dc.is_invalid() {
                return;
            }
            if self.present_dims != (w, h) || self.present_dc.is_invalid() || self.present_bits.is_null() {
                self.free_present_surface();
                let mem_dc = CreateCompatibleDC(Some(screen_dc));
                let (dib, bits) = create_top_down_dib(mem_dc, w, h);
                if !dib.is_invalid() && !bits.is_null() {
                    let old = SelectObject(mem_dc, HGDIOBJ(dib.0));
                    self.present_dc = mem_dc;
                    self.present_dib = dib;
                    self.present_old = old;
                    self.present_bits = bits as *mut u8;
                    self.present_dims = (w, h);
                } else {
                    if !dib.is_invalid() {
                        let _ = DeleteObject(HGDIOBJ(dib.0));
                    }
                    let _ = DeleteDC(mem_dc);
                    let _ = ReleaseDC(None, screen_dc);
                    return;
                }
            }
            std::ptr::copy_nonoverlapping(self.out_buf.as_ptr(), self.present_bits, self.out_buf.len());
            let dst_pt = POINT { x, y };
            let size = SIZE { cx: w, cy: h };
            let src_pt = POINT { x: 0, y: 0 };
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            let _ = UpdateLayeredWindow(
                self.hwnd,
                Some(screen_dc),
                Some(&dst_pt),
                Some(&size),
                Some(self.present_dc),
                Some(&src_pt),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            );
            let _ = ReleaseDC(None, screen_dc);
        }
    }
}

impl Drop for BackdropOverlay {
    fn drop(&mut self) {
        self.free_present_surface();
        if win32_api::is_valid_window(self.hwnd) {
            // SAFETY: Destroys our own overlay window created on this thread.
            unsafe {
                let _ = DestroyWindow(self.hwnd);
            }
        }
    }
}

pub struct LiquidGlassManager {
    overlays: HashMap<u64, BackdropOverlay>,
}

pub struct GlassUpdate<'a> {
    pub tray_id: u64,
    pub tray_hwnd: HWND,
    pub tray_rect: RECT,
    pub pills: Vec<GlassPill>,
    pub cfg: &'a Config,
    pub opacity: u8,
    pub force_redraw: bool,
    pub animating: bool,
    pub on_battery: bool,
}

impl LiquidGlassManager {
    pub fn new() -> Self {
        Self {
            overlays: HashMap::new(),
        }
    }

    pub fn invalidate_wallpaper(&mut self) {
        for ov in self.overlays.values_mut() {
            ov.wp_valid = false;
            ov.last_key = None;
            ov.blurred_valid = false;
        }
    }

    pub fn hide_for(&mut self, tray_id: u64) {
        if let Some(ov) = self.overlays.get_mut(&tray_id)
            && ov.visible
        {
            // SAFETY: Hide our own overlay window.
            unsafe {
                let _ = ShowWindow(ov.hwnd, SW_HIDE);
            }
            ov.visible = false;
            ov.wp_live_animating = false;
        }
    }

    /// Moves an existing visible glass backdrop synchronously with a sliding taskbar
    /// without triggering an expensive pixel-shader redraw.
    pub fn set_offset_for(&mut self, tray_id: u64, left: i32, top: i32) {
        if let Some(ov) = self.overlays.get_mut(&tray_id)
            && ov.visible
        {
            ov.offset_dirty = true;
            // SAFETY: Repositions our own overlay HWND without changing size, Z-order, or focus.
            unsafe {
                let _ = SetWindowPos(
                    ov.hwnd,
                    None,
                    left,
                    top,
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
        }
    }

    pub fn clear_all(&mut self) {
        self.overlays.clear();
    }

    pub fn retain_live(&mut self, live_ids: &[u64]) {
        self.overlays.retain(|id, _| live_ids.contains(id));
    }

    /// Returns the poll interval (ms) for live wallpaper backdrop updates according to `glass_fps`.
    /// `0` = Eco adaptive (10 FPS AC / 5 FPS battery while live wallpaper animates, 0% idle CPU);
    /// `1` = Static (1 frame, never re-read); `5..=360` = fixed target FPS.
    pub fn next_live_poll_ms(&self, glass_fps: u32, on_battery: bool) -> Option<u64> {
        if glass_fps == 1 {
            return None;
        }
        let any_live = self.overlays.values().any(|ov| ov.visible && ov.wp_is_live);
        if !any_live {
            return None;
        }
        if glass_fps >= 5 {
            let hz = if on_battery { glass_fps.min(15) } else { glass_fps };
            return Some((1000 / u64::from(hz)).max(4));
        }
        let any_anim = self
            .overlays
            .values()
            .any(|ov| ov.visible && ov.wp_is_live && ov.wp_live_animating);
        if any_anim {
            Some(if on_battery {
                LIVE_ECO_INTERVAL_BAT.as_millis() as u64
            } else {
                LIVE_ECO_INTERVAL_AC.as_millis() as u64
            })
        } else {
            None
        }
    }

    /// Updates or renders the liquid-glass backdrop sitting directly behind `tray_hwnd`.
    pub fn update(&mut self, req: GlassUpdate<'_>) {
        let GlassUpdate {
            tray_id,
            tray_hwnd,
            tray_rect,
            pills,
            cfg,
            opacity,
            force_redraw,
            animating,
            on_battery,
        } = req;
        let w = (tray_rect.right - tray_rect.left).max(0);
        let h = (tray_rect.bottom - tray_rect.top).max(0);
        if w <= 0 || h <= 0 {
            self.hide_for(tray_id);
            return;
        }

        let ov = self.overlays.entry(tray_id).or_insert_with(|| {
            let hwnd = create_overlay_window();
            BackdropOverlay {
                hwnd,
                visible: false,
                offset_dirty: false,
                last_key: None,
                last_bg_hash: 0,
                blurred_valid: false,
                last_blur: u8::MAX,
                last_rect: (0, 0, 0, 0),
                wp_strip_buf: Vec::new(),
                wp_valid: false,
                wp_is_live: false,
                wp_live_animating: false,
                wp_static_streak: 0,
                wp_black_streak: 0,
                wp_strip_hash: 0,
                last_wp_capture: None,
                last_overlap_sig: Vec::new(),
                last_overlap_capture: None,
                overlap_valid: false,
                src_buf: Vec::new(),
                tmp_buf: Vec::new(),
                out_buf: Vec::new(),
                present_dc: HDC::default(),
                present_dib: HBITMAP::default(),
                present_old: HGDIOBJ::default(),
                present_bits: std::ptr::null_mut(),
                present_dims: (0, 0),
            }
        });

        if !win32_api::is_valid_window(ov.hwnd) {
            ov.hwnd = create_overlay_window();
            ov.visible = false;
            ov.last_key = None;
            ov.blurred_valid = false;
            ov.wp_valid = false;
        }
        if ov.hwnd.is_invalid() {
            return;
        }

        let rect_key = (tray_rect.left, tray_rect.top, w, h);
        let key = GlassRenderKey {
            rect: rect_key,
            pills,
            segmented: cfg.taskbar_segments,
            refraction: cfg.glass_refraction,
            dispersion: cfg.glass_dispersion,
            blur: cfg.glass_blur,
            specular: cfg.glass_specular,
            tint: cfg.style_color,
            opacity,
        };

        let needed = (w as usize) * (h as usize) * 4;
        if ov.src_buf.len() != needed {
            ov.src_buf.resize(needed, 0);
            ov.tmp_buf.resize(needed, 0);
            ov.out_buf.resize(needed, 0);
            ov.wp_strip_buf.resize(needed, 0);
            ov.blurred_valid = false;
            ov.wp_valid = false;
        }
        if ov.last_rect != rect_key {
            ov.wp_valid = false;
            ov.overlap_valid = false;
        }

        // Reuse the cached blurred strip during VSync pill animations for sub-millisecond frames.
        let reuse_blur = animating
            && ov.blurred_valid
            && ov.last_rect == rect_key
            && ov.last_blur == cfg.glass_blur;

        let bg_hash = if reuse_blur {
            ov.last_bg_hash
        } else {
            let captured_new = compose_backdrop_strip(
                ov,
                tray_rect,
                tray_hwnd,
                cfg.glass_fps,
                on_battery,
                force_redraw,
            );
            if captured_new || !ov.blurred_valid {
                fast_hash_pixels(&ov.src_buf)
            } else {
                ov.last_bg_hash
            }
        };

        let bg_changed = !ov.blurred_valid
            || ov.last_bg_hash != bg_hash
            || ov.last_rect != rect_key
            || ov.last_blur != cfg.glass_blur;
        let needs_paint = force_redraw || ov.last_key.as_ref() != Some(&key) || bg_changed;

        if needs_paint {
            if bg_changed {
                let blur_r = usize::from(key.blur);
                if blur_r == 0 {
                    ov.tmp_buf.copy_from_slice(&ov.src_buf);
                } else {
                    // Blur the entire strip so cached `tmp_buf` stays valid as segmented pills
                    // animate or expand into new X ranges without sampling zeroed pixels.
                    separable_box_blur(
                        &ov.src_buf,
                        &mut ov.tmp_buf,
                        &mut ov.out_buf,
                        w as usize,
                        h as usize,
                        blur_r,
                    );
                }
                ov.blurred_valid = true;
                ov.last_blur = key.blur;
                ov.last_rect = rect_key;
            }
            render_liquid_glass_pixels(&ov.tmp_buf, &mut ov.out_buf, w as usize, h as usize, &key);
            ov.present(tray_rect.left, tray_rect.top, w, h);
            ov.offset_dirty = false;
            ov.last_key = Some(key);
            ov.last_bg_hash = bg_hash;
        }

        // Keep overlay in the exact same topmost Z-band as `tray_hwnd`, directly behind it.
        // Win32 SetWindowPos(ov, tray_hwnd) cannot promote a non-topmost window into the topmost
        // band on primary Shell_TrayWnd, so synchronize WS_EX_TOPMOST first before Z-ordering.
        // SAFETY: Both HWNDs are valid; SWP_NOACTIVATE never steals focus.
        unsafe {
            let need_show = !ov.visible;
            let need_reposition = ov.offset_dirty;
            let tray_topmost = win32_api::is_window_topmost(tray_hwnd);
            let ov_topmost = win32_api::is_window_topmost(ov.hwnd);
            let band_mismatch = tray_topmost != ov_topmost;
            let already_behind = !need_show
                && !need_reposition
                && !band_mismatch
                && is_overlay_directly_behind_tray(tray_hwnd, ov.hwnd);
            if need_show || need_reposition || band_mismatch || !already_behind {
                if band_mismatch {
                    let band = if tray_topmost {
                        HWND_TOPMOST
                    } else {
                        HWND_NOTOPMOST
                    };
                    let _ = SetWindowPos(
                        ov.hwnd,
                        Some(band),
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOREDRAW,
                    );
                }
                let mut flags = SWP_NOSIZE | SWP_NOACTIVATE;
                if !need_reposition {
                    flags |= SWP_NOMOVE;
                }
                if need_show {
                    flags |= SWP_SHOWWINDOW;
                    ov.visible = true;
                }
                let _ = SetWindowPos(
                    ov.hwnd,
                    Some(tray_hwnd),
                    tray_rect.left,
                    tray_rect.top,
                    0,
                    0,
                    flags,
                );
                ov.offset_dirty = false;
            }
        }
    }
}

/// Returns `true` when `ov_hwnd` sits below `tray_hwnd` with no visible unrelated app windows
/// wedged between them (ignoring hidden shell windows such as `TaskListThumbnailWnd` and our own flyouts).
fn is_overlay_directly_behind_tray(tray_hwnd: HWND, ov_hwnd: HWND) -> bool {
    unsafe {
        let mut cur = tray_hwnd;
        for _ in 0..24 {
            let Ok(next) = GetWindow(cur, GW_HWNDNEXT) else {
                return false;
            };
            if next.is_invalid() {
                return false;
            }
            if next == ov_hwnd {
                return true;
            }
            if IsWindowVisible(next).as_bool() {
                let cls = win32_api::get_class_name(next);
                if !matches!(
                    cls.as_str(),
                    "Shell_TrayWnd"
                        | "Shell_SecondaryTrayWnd"
                        | "TaskbarFlow_LiquidFlyout"
                        | "TaskbarFlow_LiquidPreview"
                        | "TaskbarFlow_TrayMirror"
                        | "TaskbarFlow_LiquidGlass"
                ) {
                    return false;
                }
            }
            cur = next;
        }
        false
    }
}

unsafe extern "system" fn glass_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: Standard default window procedure.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn create_overlay_window() -> HWND {
    REGISTER_ONCE.call_once(|| {
        // SAFETY: Registers a minimal popup window class once per process.
        unsafe {
            let hinst = GetModuleHandleW(None).unwrap_or_default();
            let wc = WNDCLASSW {
                lpfnWndProc: Some(glass_wndproc),
                hInstance: hinst.into(),
                lpszClassName: GLASS_CLASS_NAME,
                ..Default::default()
            };
            let _ = RegisterClassW(&wc);
        }
    });

    // SAFETY: Creates a click-through, non-activating, layered topmost backdrop window (hidden
    // until positioned behind `tray_hwnd`, and demoted to HWND_NOTOPMOST if `tray_hwnd` is not topmost).
    let hwnd = unsafe {
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST,
            GLASS_CLASS_NAME,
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
    win32_api::set_excluded_from_peek(hwnd, true);
    hwnd
}

/// Finds the wallpaper `WorkerW` sitting behind `SHELLDLL_DefView`.
fn find_wallpaper_workerw() -> Option<HWND> {
    struct State {
        workerw: Option<HWND>,
    }

    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: lparam points to State on the caller's stack during EnumWindows.
        let state = unsafe { &mut *(lparam.0 as *mut State) };
        let def_view = unsafe {
            FindWindowExW(Some(hwnd), None, windows::core::w!("SHELLDLL_DefView"), PCWSTR::null())
        };
        if let Ok(dv) = def_view
            && !dv.is_invalid()
            && let Ok(w) = unsafe {
                FindWindowExW(None, Some(hwnd), windows::core::w!("WorkerW"), PCWSTR::null())
            }
            && !w.is_invalid()
        {
            state.workerw = Some(w);
            return BOOL(0);
        }
        BOOL(1)
    }

    let mut state = State { workerw: None };
    // SAFETY: Synchronous EnumWindows scan.
    unsafe {
        let _ = EnumWindows(Some(enum_proc), LPARAM((&mut state as *mut State) as isize));
    }
    state.workerw
}

/// Finds a visible live animated wallpaper child window (e.g., Wallpaper Engine `WPEDesktopDX11Window`,
/// Lively Wallpaper, Sucrose, mpv) inside the wallpaper `WorkerW` that covers `tray_rect`.
fn find_live_wallpaper_window(tray_rect: RECT) -> Option<(HWND, RECT)> {
    let workerw = find_wallpaper_workerw()?;

    struct ChildState {
        tray_rect: RECT,
        found: Option<(HWND, RECT)>,
    }

    unsafe extern "system" fn child_enum(hwnd: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: lparam points to ChildState during EnumChildWindows.
        let st = unsafe { &mut *(lparam.0 as *mut ChildState) };
        if !unsafe { IsWindowVisible(hwnd).as_bool() } {
            return BOOL(1);
        }
        if let Some(r) = win32_api::get_window_rect(hwnd) {
            let ix1 = r.left.max(st.tray_rect.left);
            let iy1 = r.top.max(st.tray_rect.top);
            let ix2 = r.right.min(st.tray_rect.right);
            let iy2 = r.bottom.min(st.tray_rect.bottom);
            if (ix2 - ix1) > 16 && (iy2 - iy1) > 8 && (r.right - r.left) >= 320 && (r.bottom - r.top) >= 240 {
                st.found = Some((hwnd, r));
                return BOOL(0);
            }
        }
        BOOL(1)
    }

    let mut st = ChildState {
        tray_rect,
        found: None,
    };
    // SAFETY: Synchronous EnumChildWindows scan on wallpaper WorkerW.
    unsafe {
        let _ = EnumChildWindows(
            Some(workerw),
            Some(child_enum),
            LPARAM((&mut st as *mut ChildState) as isize),
        );
    }
    st.found
}

/// Captures ONLY the `tray_rect` strip of the static Windows desktop wallpaper via `PaintDesktop`
/// (~300 KB instead of 16 MB full virtual desktop).
fn capture_static_wallpaper_strip(tray_rect: RECT, out_bgra: &mut [u8]) -> bool {
    let w = tray_rect.right - tray_rect.left;
    let h = tray_rect.bottom - tray_rect.top;
    if w <= 0 || h <= 0 {
        return false;
    }
    // SAFETY: Top-down strip DIB with viewport shifted to `-tray_rect.{left,top}` so PaintDesktop
    // renders strictly the taskbar band.
    unsafe {
        let screen_dc = GetDC(None);
        if screen_dc.is_invalid() {
            return false;
        }
        let mem_dc = CreateCompatibleDC(Some(screen_dc));
        let (dib, bits) = create_top_down_dib(mem_dc, w, h);
        let mut ok = false;
        if !dib.is_invalid() && !bits.is_null() {
            let old = SelectObject(mem_dc, HGDIOBJ(dib.0));
            let _ = SetViewportOrgEx(mem_dc, -tray_rect.left, -tray_rect.top, None);
            if PaintDesktop(mem_dc).as_bool() {
                std::ptr::copy_nonoverlapping(bits as *const u8, out_bgra.as_mut_ptr(), out_bgra.len());
                for px in out_bgra.chunks_exact_mut(4) {
                    px[3] = 255;
                }
                ok = true;
            }
            let _ = SelectObject(mem_dc, old);
            let _ = DeleteObject(HGDIOBJ(dib.0));
        }
        let _ = DeleteDC(mem_dc);
        let _ = ReleaseDC(None, screen_dc);
        ok
    }
}

unsafe fn create_top_down_dib(hdc: HDC, w: i32, h: i32) -> (HBITMAP, *mut std::ffi::c_void) {
    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h, // top-down
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
    let hbm = unsafe { CreateDIBSection(Some(hdc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) }
        .unwrap_or_default();
    (hbm, bits)
}

/// Checks whether a set of opaque overlapping rectangles covers 100% of `tray_rect` along its
/// primary axis (so hidden wallpaper layers behind them don't need to be captured or computed).
fn is_rect_fully_covered(tray_rect: RECT, rects: &[RECT]) -> bool {
    let tw = tray_rect.right - tray_rect.left;
    let th = tray_rect.bottom - tray_rect.top;
    if tw <= 0 || th <= 0 || rects.is_empty() {
        return false;
    }
    let horizontal = tw >= th;
    let (target_start, target_end) = if horizontal {
        (tray_rect.left, tray_rect.right)
    } else {
        (tray_rect.top, tray_rect.bottom)
    };

    let mut spans: Vec<(i32, i32)> = Vec::with_capacity(rects.len());
    for r in rects {
        if horizontal {
            if r.top <= tray_rect.top && r.bottom >= tray_rect.bottom {
                let s = r.left.max(target_start);
                let e = r.right.min(target_end);
                if e > s {
                    spans.push((s, e));
                }
            }
        } else if r.left <= tray_rect.left && r.right >= tray_rect.right {
            let s = r.top.max(target_start);
            let e = r.bottom.min(target_end);
            if e > s {
                spans.push((s, e));
            }
        }
    }
    if spans.is_empty() {
        return false;
    }
    spans.sort_unstable_by_key(|&(s, _)| s);
    let mut covered = target_start;
    for (s, e) in spans {
        if s > covered {
            return false;
        }
        if e > covered {
            covered = e;
        }
        if covered >= target_end {
            return true;
        }
    }
    covered >= target_end
}

/// Zero-double-computation backdrop compositor:
/// 1. If opaque overlapping windows cover 100% of `tray_rect`, skips wallpaper capture entirely.
const OVERLAP_IDLE_REFRESH: Duration = Duration::from_secs(3);
const OVERLAP_BURST_COOLDOWN: Duration = Duration::from_millis(220);

fn should_recapture_overlap(
    prev_sig: &[(u64, RECT, RECT)],
    cur_sig: &[(u64, RECT, RECT)],
    overlap_valid: bool,
    elapsed: Duration,
    force_redraw: bool,
) -> bool {
    if force_redraw || !overlap_valid {
        return true;
    }
    if cur_sig != prev_sig {
        // Coalesce window open/close/resize storms (e.g. Telegram launch) so DWM readbacks don't spike CPU.
        return cur_sig.is_empty() || elapsed >= OVERLAP_BURST_COOLDOWN;
    }
    // Unchanged overlapping windows: refresh gently every 3s instead of hammering PrintWindow at 400ms.
    !cur_sig.is_empty() && elapsed >= OVERLAP_IDLE_REFRESH
}

/// Composes the taskbar backdrop strip into `ov.src_buf`, returning `true` if `src_buf` was updated.
/// 1. If opaque desktop windows completely cover `tray_rect`, skips wallpaper capture and caches
///    the overlapping window readback across idle ticks.
/// 2. Otherwise, if a live animated wallpaper (Wallpaper Engine / Lively / etc.) covers this monitor,
///    captures ONLY that live layer (never static `PaintDesktop` behind it) with adaptive refresh.
/// 3. Otherwise, captures ONLY the 40px static wallpaper strip ONCE via `PaintDesktop`.
/// 4. Composites any partially overlapping non-hung windows on top only when geometry/timer requires it.
fn compose_backdrop_strip(
    ov: &mut BackdropOverlay,
    tray_rect: RECT,
    tray_hwnd: HWND,
    glass_fps: u32,
    on_battery: bool,
    force_redraw: bool,
) -> bool {
    let overlapping = find_overlapping_windows(tray_rect, tray_hwnd, ov.hwnd);
    let cur_sig: Vec<(u64, RECT, RECT)> = overlapping
        .iter()
        .map(|&(h, r, e)| (win32_api::hwnd_to_u64(h), r, e))
        .collect();
    let overlap_ext: Vec<RECT> = overlapping.iter().map(|(_, _, ext)| *ext).collect();
    let fully_occluded = is_rect_fully_covered(tray_rect, &overlap_ext);
    let overlap_elapsed = ov
        .last_overlap_capture
        .map_or(Duration::MAX, |t| t.elapsed());
    let need_overlap_capture = should_recapture_overlap(
        &ov.last_overlap_sig,
        &cur_sig,
        ov.overlap_valid,
        overlap_elapsed,
        force_redraw,
    );

    if fully_occluded && overlapping.len() == 1 {
        ov.wp_live_animating = false;
        if !need_overlap_capture {
            return false;
        }
        let &(whwnd, wrect, erect) = &overlapping[0];
        if capture_window_slice(whwnd, wrect, erect, tray_rect, &mut ov.src_buf) {
            ov.last_overlap_sig = cur_sig;
            ov.last_overlap_capture = Some(Instant::now());
            ov.overlap_valid = true;
            return true;
        }
    }

    // Resolve ONLY the active topmost wallpaper layer (live animated OR static Windows wallpaper).
    let mut wp_updated = false;
    if let Some((live_hwnd, live_rect)) = find_live_wallpaper_window(tray_rect) {
        let switched_to_live = !ov.wp_is_live;
        ov.wp_is_live = true;
        let should_capture = if !ov.wp_valid || switched_to_live {
            true
        } else if glass_fps == 1 {
            false
        } else if glass_fps >= 5 {
            let hz = if on_battery { glass_fps.min(15) } else { glass_fps };
            ov.last_wp_capture
                .is_none_or(|t| t.elapsed() >= Duration::from_millis((1000 / u64::from(hz)).max(4)))
        } else {
            let active_interval = if on_battery {
                LIVE_ECO_INTERVAL_BAT
            } else {
                LIVE_ECO_INTERVAL_AC
            };
            let min_interval = if ov.wp_live_animating {
                active_interval
            } else {
                LIVE_IDLE_PROBE_INTERVAL
            };
            ov.last_wp_capture.is_none_or(|t| t.elapsed() >= min_interval)
        };
        if should_capture {
            let ok = capture_window_slice(
                live_hwnd,
                live_rect,
                live_rect,
                tray_rect,
                &mut ov.wp_strip_buf,
            );
            ov.last_wp_capture = Some(Instant::now());
            if ok {
                ov.wp_black_streak = 0;
                let h = fast_hash_pixels(&ov.wp_strip_buf);
                if ov.wp_valid && h != ov.wp_strip_hash {
                    ov.wp_live_animating = true;
                    ov.wp_static_streak = 0;
                    wp_updated = true;
                } else if !ov.wp_valid {
                    wp_updated = true;
                } else {
                    ov.wp_static_streak = ov.wp_static_streak.saturating_add(1);
                    if ov.wp_static_streak >= 3 {
                        ov.wp_live_animating = false;
                    }
                }
                ov.wp_strip_hash = h;
                ov.wp_valid = true;
            } else {
                ov.wp_black_streak = ov.wp_black_streak.saturating_add(1);
                // Live wallpaper stopped/turned solid black (3 consecutive blank captures) or first frame:
                // fall back to the real desktop background instead of freezing the stale frame forever.
                if !ov.wp_valid || ov.wp_black_streak >= 3 {
                    let mut probe_buf = vec![0u8; ov.wp_strip_buf.len()];
                    if capture_static_wallpaper_strip(tray_rect, &mut probe_buf) {
                        let h = fast_hash_pixels(&probe_buf);
                        if !ov.wp_valid || h != ov.wp_strip_hash {
                            ov.wp_strip_buf.copy_from_slice(&probe_buf);
                            ov.wp_strip_hash = h;
                            wp_updated = true;
                        }
                        ov.wp_valid = true;
                        ov.wp_live_animating = false;
                    }
                }
            }
        }
    } else {
        let switched_to_static = ov.wp_is_live;
        ov.wp_is_live = false;
        ov.wp_live_animating = false;
        ov.wp_static_streak = 0;
        ov.wp_black_streak = 0;
        if !ov.wp_valid || switched_to_static || force_redraw {
            let mut probe_buf = vec![0u8; ov.wp_strip_buf.len()];
            if capture_static_wallpaper_strip(tray_rect, &mut probe_buf) {
                let h = fast_hash_pixels(&probe_buf);
                if !ov.wp_valid || switched_to_static || h != ov.wp_strip_hash {
                    ov.wp_strip_buf.copy_from_slice(&probe_buf);
                    ov.wp_strip_hash = h;
                    wp_updated = true;
                }
                ov.wp_valid = true;
            } else if !ov.wp_valid {
                for px in ov.wp_strip_buf.chunks_exact_mut(4) {
                    px.copy_from_slice(&[36, 30, 24, 255]);
                }
                ov.wp_strip_hash = fast_hash_pixels(&ov.wp_strip_buf);
                wp_updated = true;
            }
        }
    }

    if !wp_updated && !need_overlap_capture {
        return false;
    }

    ov.src_buf.copy_from_slice(&ov.wp_strip_buf);
    for &(whwnd, wrect, erect) in overlapping.iter().rev() {
        let _ = capture_window_slice(whwnd, wrect, erect, tray_rect, &mut ov.src_buf);
    }
    ov.last_overlap_sig = cur_sig;
    ov.last_overlap_capture = Some(Instant::now());
    ov.overlap_valid = true;
    true
}

fn find_overlapping_windows(
    tray_rect: RECT,
    tray_hwnd: HWND,
    overlay_hwnd: HWND,
) -> Vec<(HWND, RECT, RECT)> {
    struct State {
        tray_rect: RECT,
        tray_hwnd: HWND,
        overlay_hwnd: HWND,
        found: Vec<(HWND, RECT, RECT)>,
    }

    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: lparam points to State during EnumWindows.
        let st = unsafe { &mut *(lparam.0 as *mut State) };
        if st.found.len() >= 2 || hwnd == st.tray_hwnd || hwnd == st.overlay_hwnd {
            return BOOL(1);
        }
        // SAFETY: Read-only window visibility & extended style checks.
        unsafe {
            if !IsWindowVisible(hwnd).as_bool()
                || IsIconic(hwnd).as_bool()
                || win32_api::is_window_cloaked(hwnd)
            {
                return BOOL(1);
            }
            // Skip transparent/layered overlays & widgets (NVIDIA GeForce Overlay, Rainmeter, Discord, tooltips).
            let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
            let skip_mask = WS_EX_TOOLWINDOW.0
                | WS_EX_NOACTIVATE.0
                | WS_EX_TRANSPARENT.0
                | WS_EX_TOPMOST.0;
            if (ex & skip_mask) != 0 {
                return BOOL(1);
            }
        }
        let cls = win32_api::get_class_name(hwnd);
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
                | "Windows.UI.Core.CoreWindow"
        ) {
            return BOOL(1);
        }
        let Some(r) = win32_api::get_window_rect(hwnd) else {
            return BOOL(1);
        };
        let Some(ext) = win32_api::get_extended_frame_bounds(hwnd) else {
            return BOOL(1);
        };
        let ix1 = ext.left.max(st.tray_rect.left);
        let iy1 = ext.top.max(st.tray_rect.top);
        let ix2 = ext.right.min(st.tray_rect.right);
        let iy2 = ext.bottom.min(st.tray_rect.bottom);
        let intersects = (ix2 - ix1) > 8
            && (iy2 - iy1) > 4
            && (ext.right - ext.left) > 40
            && (ext.bottom - ext.top) > 40;
        if intersects {
            st.found.push((hwnd, r, ext));
        }
        BOOL(1)
    }

    let mut st = State {
        tray_rect,
        tray_hwnd,
        overlay_hwnd,
        found: Vec::with_capacity(2),
    };
    // SAFETY: Synchronous EnumWindows scan.
    unsafe {
        let _ = EnumWindows(Some(enum_proc), LPARAM((&mut st as *mut State) as isize));
    }
    st.found
}

/// Renders optical Liquid Glass pills from a pre-blurred backdrop buffer `tmp` into `out`.
fn render_liquid_glass_pixels(
    tmp: &[u8],
    out: &mut [u8],
    w: usize,
    h: usize,
    key: &GlassRenderKey,
) {
    // Clear output (transparent outside glass pills).
    out.fill(0);

    // Physical Cauchy glass dispersion order: Red bends least, Green middle, Blue most (R < G < B).
    let refr = f32::from(key.refraction);
    let disp = f32::from(key.dispersion) * 0.018;
    let scale_r = refr * (1.0 - disp).max(0.0);
    let scale_g = refr;
    let scale_b = refr * (1.0 + disp);

    let tint_a = f32::from(key.tint.a) / 255.0 * 0.45;
    let tint_r = f32::from(key.tint.r);
    let tint_g = f32::from(key.tint.g);
    let tint_b = f32::from(key.tint.b);
    let spec_strength = f32::from(key.specular) / 100.0;
    let global_alpha = f32::from(key.opacity) / 100.0;

    let max_x = (w.saturating_sub(1)) as f32;
    let max_y = (h.saturating_sub(1)) as f32;
    let full_bar_strip = !key.segmented;

    for pill in &key.pills {
        let px1 = pill.x1.max(0) as usize;
        let py1 = pill.y1.max(0) as usize;
        let px2 = (pill.x2 as usize).min(w);
        let py2 = (pill.y2 as usize).min(h);
        if px2 <= px1 || py2 <= py1 {
            continue;
        }

        let cx = (px1 + px2) as f32 * 0.5;
        let cy = (py1 + py2) as f32 * 0.5;
        let half_w = (px2 - px1) as f32 * 0.5;
        let half_h = (py2 - py1) as f32 * 0.5;
        let r = (pill.radius as f32).min(half_w).min(half_h).max(0.0);
        let bezel = (half_w.min(half_h) * 0.68).clamp(8.0, 22.0);
        let flat_ribbon = full_bar_strip && pill.radius == 0;
        let horizontal_ribbon = (px2 - px1) >= (py2 - py1);
        // Smooth corner gradient radius avoids hard 45-degree diagonal artifacts when r is small.
        let r_grad = r.max(6.0).min(half_w).min(half_h);

        for y in py1..py2 {
            let fy = y as f32 + 0.5 - cy;
            let row_off = y * w * 4;
            for x in px1..px2 {
                let fx = x as f32 + 0.5 - cx;

                let (dist, nx, ny) = if flat_ribbon {
                    // Full-width / full-height docked glass strip: bend only along the cross-axis rim.
                    if horizontal_ribbon {
                        let d = fy.abs() - half_h;
                        (d, 0.0f32, if fy < 0.0 { -1.0f32 } else { 1.0f32 })
                    } else {
                        let d = fx.abs() - half_w;
                        (d, if fx < 0.0 { -1.0f32 } else { 1.0f32 }, 0.0f32)
                    }
                } else {
                    let qx = fx.abs() - (half_w - r);
                    let qy = fy.abs() - (half_h - r);
                    let ox = qx.max(0.0);
                    let oy = qy.max(0.0);
                    let out_len = (ox * ox + oy * oy).sqrt();
                    let d = out_len + qx.max(qy).min(0.0) - r;

                    // Continuous C1 normal via rounded inner corner box so corners never tear diagonally.
                    let gx = (fx.abs() - (half_w - r_grad)).max(0.0);
                    let gy = (fy.abs() - (half_h - r_grad)).max(0.0);
                    let glen = (gx * gx + gy * gy).sqrt();
                    let (mut n_x, mut n_y) = if glen > 1e-4 {
                        (gx / glen, gy / glen)
                    } else {
                        let dx = (half_w - fx.abs()).max(0.001);
                        let dy = (half_h - fy.abs()).max(0.001);
                        let wx = 1.0 / (dx * dx);
                        let wy = 1.0 / (dy * dy);
                        let inv = 1.0 / (wx * wx + wy * wy).sqrt();
                        (wx * inv, wy * inv)
                    };
                    if fx < 0.0 {
                        n_x = -n_x;
                    }
                    if fy < 0.0 {
                        n_y = -n_y;
                    }
                    (d, n_x, n_y)
                };

                if dist >= 0.75 {
                    continue;
                }
                // 1.5px cubic smoothstep anti-aliasing removes jagged corner steps on 100% DPI.
                let aa_t = ((0.75 - dist) / 1.5).clamp(0.0, 1.0);
                let cov = aa_t * aa_t * (3.0 - 2.0 * aa_t);

                // Inward depth from bezel edge [0 at rim -> 1 in flat center].
                let inner_d = (-dist).max(0.0);
                let depth = (inner_d / bezel).clamp(0.0, 1.0);
                // Convex lens profile: strongest bend near the rim, calm flat glass in the core.
                let bend = (1.0 - depth) * (1.0 - depth);

                // Sample R, G, B at chromatically offset refracted coordinates.
                let bx = x as f32;
                let by = y as f32;
                let rr = sample_bilinear_ch(
                    tmp,
                    w,
                    (bx - nx * bend * scale_r).clamp(0.0, max_x),
                    (by - ny * bend * scale_r).clamp(0.0, max_y),
                    2,
                );
                let gg = sample_bilinear_ch(
                    tmp,
                    w,
                    (bx - nx * bend * scale_g).clamp(0.0, max_x),
                    (by - ny * bend * scale_g).clamp(0.0, max_y),
                    1,
                );
                let bb = sample_bilinear_ch(
                    tmp,
                    w,
                    (bx - nx * bend * scale_b).clamp(0.0, max_x),
                    (by - ny * bend * scale_b).clamp(0.0, max_y),
                    0,
                );

                // Slight saturation lift inside liquid glass + user tint.
                let luma = 0.299 * rr + 0.587 * gg + 0.114 * bb;
                let mut r_col = luma + (rr - luma) * 1.14;
                let mut g_col = luma + (gg - luma) * 1.14;
                let mut b_col = luma + (bb - luma) * 1.14;

                r_col = r_col * (1.0 - tint_a) + tint_r * tint_a;
                g_col = g_col * (1.0 - tint_a) + tint_g * tint_a;
                b_col = b_col * (1.0 - tint_a) + tint_b * tint_a;

                // Subtle contrast veil over very bright backdrops so white taskbar clock/Start stay legible.
                if tint_a < 0.05 && luma > 185.0 {
                    let dim = ((luma - 185.0) / 70.0).clamp(0.0, 1.0) * 0.16;
                    r_col *= 1.0 - dim;
                    g_col *= 1.0 - dim;
                    b_col *= 1.0 - dim;
                }

                // Fresnel specular highlights (crisp top/left glass lip + softer opposite caustics).
                let rim_in = (1.0 - (inner_d / 2.4).clamp(0.0, 1.0)).powi(2);
                let rim = rim_in * cov;
                let spec_damp = 1.0 - ((luma - 200.0) / 80.0).clamp(0.0, 0.55);
                let top_sheen = ((-ny).max(0.0) * 0.72 + (-nx).max(0.0) * 0.28 + 0.15)
                    * rim
                    * 110.0
                    * spec_strength
                    * spec_damp;
                let bottom_caustic = (ny.max(0.0) * 0.72 + nx.max(0.0) * 0.28)
                    * rim
                    * 38.0
                    * spec_strength
                    * spec_damp;
                let body_gloss = (1.0 - ((y - py1) as f32 / (py2 - py1) as f32)).powi(2)
                    * 14.0
                    * spec_strength
                    * spec_damp;

                let highlight = top_sheen + bottom_caustic + body_gloss;
                r_col = (r_col + highlight).clamp(0.0, 255.0);
                g_col = (g_col + highlight).clamp(0.0, 255.0);
                b_col = (b_col + highlight * 1.05).clamp(0.0, 255.0);

                // Premultiplied BGRA output required by UpdateLayeredWindow(AC_SRC_ALPHA).
                let a = (cov * global_alpha).clamp(0.0, 1.0);
                let idx = row_off + x * 4;
                out[idx] = (b_col * a) as u8;
                out[idx + 1] = (g_col * a) as u8;
                out[idx + 2] = (r_col * a) as u8;
                out[idx + 3] = (a * 255.0) as u8;
            }
        }
    }
}

#[inline]
fn sample_bilinear_ch(buf: &[u8], w: usize, fx: f32, fy: f32, ch: usize) -> f32 {
    let x0 = fx.floor() as usize;
    let y0 = fy.floor() as usize;
    let x1 = (x0 + 1).min(w - 1);
    let max_y = (buf.len() / (w * 4)).saturating_sub(1);
    let y1 = (y0 + 1).min(max_y);
    let tx = fx - x0 as f32;
    let ty = fy - y0 as f32;

    let i00 = (y0 * w + x0) * 4 + ch;
    let i10 = (y0 * w + x1) * 4 + ch;
    let i01 = (y1 * w + x0) * 4 + ch;
    let i11 = (y1 * w + x1) * 4 + ch;

    let top = f32::from(buf[i00]) * (1.0 - tx) + f32::from(buf[i10]) * tx;
    let bot = f32::from(buf[i01]) * (1.0 - tx) + f32::from(buf[i11]) * tx;
    top * (1.0 - ty) + bot * ty
}

fn separable_box_blur(src: &[u8], dst: &mut [u8], scratch: &mut [u8], w: usize, h: usize, r: usize) {
    if w == 0 || h == 0 {
        return;
    }
    let r = r.min(12);
    let diam = (r * 2 + 1) as u32;

    // Horizontal pass: src -> scratch
    for y in 0..h {
        let row = y * w * 4;
        let mut sb = 0u32;
        let mut sg = 0u32;
        let mut sr = 0u32;
        for dx in 0..=r {
            let x = dx.min(w - 1);
            let i = row + x * 4;
            sb += u32::from(src[i]);
            sg += u32::from(src[i + 1]);
            sr += u32::from(src[i + 2]);
        }
        sb += u32::from(src[row]) * r as u32;
        sg += u32::from(src[row + 1]) * r as u32;
        sr += u32::from(src[row + 2]) * r as u32;

        for x in 0..w {
            let o = row + x * 4;
            scratch[o] = (sb / diam) as u8;
            scratch[o + 1] = (sg / diam) as u8;
            scratch[o + 2] = (sr / diam) as u8;
            scratch[o + 3] = 255;

            let add_x = (x + r + 1).min(w - 1);
            let sub_x = x.saturating_sub(r);
            let ia = row + add_x * 4;
            let is = row + sub_x * 4;
            sb = sb + u32::from(src[ia]) - u32::from(src[is]);
            sg = sg + u32::from(src[ia + 1]) - u32::from(src[is + 1]);
            sr = sr + u32::from(src[ia + 2]) - u32::from(src[is + 2]);
        }
    }

    // Vertical pass: scratch -> dst
    for x in 0..w {
        let mut sb = 0u32;
        let mut sg = 0u32;
        let mut sr = 0u32;
        for dy in 0..=r {
            let y = dy.min(h - 1);
            let i = (y * w + x) * 4;
            sb += u32::from(scratch[i]);
            sg += u32::from(scratch[i + 1]);
            sr += u32::from(scratch[i + 2]);
        }
        let top_i = x * 4;
        sb += u32::from(scratch[top_i]) * r as u32;
        sg += u32::from(scratch[top_i + 1]) * r as u32;
        sr += u32::from(scratch[top_i + 2]) * r as u32;

        for y in 0..h {
            let o = (y * w + x) * 4;
            dst[o] = (sb / diam) as u8;
            dst[o + 1] = (sg / diam) as u8;
            dst[o + 2] = (sr / diam) as u8;
            dst[o + 3] = 255;

            let add_y = (y + r + 1).min(h - 1);
            let sub_y = y.saturating_sub(r);
            let ia = (add_y * w + x) * 4;
            let is = (sub_y * w + x) * 4;
            sb = sb + u32::from(scratch[ia]) - u32::from(scratch[is]);
            sg = sg + u32::from(scratch[ia + 1]) - u32::from(scratch[is + 1]);
            sr = sr + u32::from(scratch[ia + 2]) - u32::from(scratch[is + 2]);
        }
    }
}

fn fast_hash_pixels(buf: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for chunk in buf.chunks(64) {
        if chunk.len() >= 4 {
            let px = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
            h ^= u64::from(px);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
    }
    h
}

/// Captures the live desktop + underlying windows behind `rect` and renders a rounded Liquid Glass
/// (matching the taskbar optical pipeline 1:1) premultiplied-BGRA backdrop into `out_bgra`.
#[derive(Default)]
pub struct FlyoutBackdropCache {
    src: Vec<u8>,
    wp_buf: Vec<u8>,
    wp_rect: RECT,
    wp_valid: bool,
    wp_is_live: bool,
    half_a: Vec<u8>,
    half_b: Vec<u8>,
    last_hash: u64,
    last_dims: (usize, usize),
    last_cfg_sig: u64,
}

impl FlyoutBackdropCache {
    /// Releases all retained pixel buffers back to the OS allocator when flyouts are idle.
    pub fn release_buffers(&mut self) {
        self.src = Vec::new();
        self.wp_buf = Vec::new();
        self.half_a = Vec::new();
        self.half_b = Vec::new();
        self.wp_valid = false;
        self.last_hash = 0;
        self.last_dims = (0, 0);
    }
}

/// Computes a config signature for flyout backdrop caching so callers can reuse rendered frames.
pub fn flyout_cfg_sig(cfg: &Config, radius: i32) -> u64 {
    let is_dark = cfg.ui_theme == UiTheme::Dark;
    ((cfg.taskbar_style as u64) << 56)
        ^ ((u64::from(cfg.glass_blur)) << 48)
        ^ ((u64::from(cfg.glass_refraction)) << 40)
        ^ ((u64::from(cfg.glass_dispersion)) << 32)
        ^ ((u64::from(cfg.glass_specular)) << 24)
        ^ ((radius as u64 & 0xFF) << 16)
        ^ (u64::from(cfg.style_color.to_abgr()) << 1)
        ^ u64::from(is_dark)
}

/// Ultra-fast (<0.2ms) 16×16 screen color sample behind `rect` so the very first frame of a
/// Liquid Glass flyout/preview matches real backdrop brightness (eliminates dark→light flash).
pub fn sample_screen_avg_color(rect: RECT) -> Option<(u8, u8, u8)> {
    let sw = rect.right - rect.left;
    let sh = rect.bottom - rect.top;
    if sw <= 0 || sh <= 0 {
        return None;
    }
    const N: i32 = 16;
    unsafe {
        let sdc = GetDC(None);
        if sdc.is_invalid() {
            return None;
        }
        let mdc = CreateCompatibleDC(Some(sdc));
        if mdc.is_invalid() {
            let _ = ReleaseDC(None, sdc);
            return None;
        }
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: N,
                biHeight: -N,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
        let Ok(hbm) = CreateDIBSection(Some(mdc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) else {
            let _ = DeleteDC(mdc);
            let _ = ReleaseDC(None, sdc);
            return None;
        };
        if bits.is_null() {
            let _ = DeleteObject(HGDIOBJ(hbm.0));
            let _ = DeleteDC(mdc);
            let _ = ReleaseDC(None, sdc);
            return None;
        }
        let old = SelectObject(mdc, HGDIOBJ(hbm.0));
        let _ = SetStretchBltMode(mdc, COLORONCOLOR);
        let ok = StretchBlt(mdc, 0, 0, N, N, Some(sdc), rect.left, rect.top, sw, sh, SRCCOPY).as_bool();
        let out = if ok {
            let px = std::slice::from_raw_parts(bits as *const u8, (N * N * 4) as usize);
            let mut sr = 0u64;
            let mut sg = 0u64;
            let mut sb = 0u64;
            let cnt = (N * N) as u64;
            for c in px.chunks_exact(4) {
                sb += u64::from(c[0]);
                sg += u64::from(c[1]);
                sr += u64::from(c[2]);
            }
            Some(((sr / cnt) as u8, (sg / cnt) as u8, (sb / cnt) as u8))
        } else {
            None
        };
        let _ = SelectObject(mdc, old);
        let _ = DeleteObject(HGDIOBJ(hbm.0));
        let _ = DeleteDC(mdc);
        let _ = ReleaseDC(None, sdc);
        out
    }
}

pub fn sample_screen_luma(rect: RECT) -> Option<f32> {
    let (r, g, b) = sample_screen_avg_color(rect)?;
    Some(0.299 * f32::from(r) + 0.587 * f32::from(g) + 0.114 * f32::from(b))
}

/// Renders a <1ms translucent rounded panel without any `PrintWindow`/DWM IPC so flyouts open instantly
/// while the background backdrop worker captures live underlying windows asynchronously.
pub fn render_instant_flyout_fallback(
    rect: RECT,
    cfg: &Config,
    radius: i32,
    out_bgra: &mut Vec<u8>,
) -> f32 {
    let w = (rect.right - rect.left).max(1) as usize;
    let h = (rect.bottom - rect.top).max(1) as usize;
    let len = w * h * 4;
    if out_bgra.len() != len {
        out_bgra.resize(len, 0);
    }
    let is_opaque = matches!(cfg.taskbar_style, TaskbarStyleMode::Opaque | TaskbarStyleMode::Default);
    let mut is_dark = cfg.ui_theme == UiTheme::Dark;
    let tint = if cfg.style_color.a > 12 {
        cfg.style_color
    } else if !is_opaque
        && let Some((sr, sg, sb)) = sample_screen_avg_color(rect)
    {
        let src_luma = 0.299 * f32::from(sr) + 0.587 * f32::from(sg) + 0.114 * f32::from(sb);
        // Mirror the adaptive bright/dark glass veil from `render_flyout_glass_pixels` so
        // frame 0 matches the async blurred backdrop seamlessly (zero dark->light flash).
        if src_luma > 145.0 {
            is_dark = false;
            let bright_t = ((src_luma - 145.0) / 110.0).clamp(0.0, 1.0);
            let veil = 0.28 + 0.16 * bright_t;
            RgbaColor {
                r: (f32::from(sr) * (1.0 - veil) + 250.0 * veil).round().clamp(0.0, 255.0) as u8,
                g: (f32::from(sg) * (1.0 - veil) + 252.0 * veil).round().clamp(0.0, 255.0) as u8,
                b: (f32::from(sb) * (1.0 - veil) + 255.0 * veil).round().clamp(0.0, 255.0) as u8,
                a: 224,
            }
        } else {
            is_dark = true;
            // Match render_flyout_glass_pixels body gloss + subtle lift so fallback never flashes dark->light.
            let lift = 10.0;
            RgbaColor {
                r: (f32::from(sr) + lift).round().clamp(0.0, 255.0) as u8,
                g: (f32::from(sg) + lift).round().clamp(0.0, 255.0) as u8,
                b: (f32::from(sb) + lift + 2.0).round().clamp(0.0, 255.0) as u8,
                a: 248,
            }
        }
    } else if is_dark {
        RgbaColor { r: 28, g: 32, b: 42, a: 248 }
    } else {
        RgbaColor { r: 242, g: 246, b: 252, a: 248 }
    };
    let alpha = if is_opaque { 244 } else { 248 };
    render_solid_rounded_panel(out_bgra, w, h, radius, tint, is_dark, alpha);
    0.299 * f32::from(tint.r) + 0.587 * f32::from(tint.g) + 0.114 * f32::from(tint.b)
}

/// Captures and renders the live Liquid Glass backdrop for a flyout rect.
/// Returns `Some(avg_luma)` when `out_bgra` was updated, or `None` when pixels behind the flyout did not change.
pub fn render_flyout_backdrop_cached(
    rect: RECT,
    exclude_hwnd: HWND,
    cfg: &Config,
    radius: i32,
    force: bool,
    cache: &mut FlyoutBackdropCache,
    out_bgra: &mut [u8],
) -> Option<f32> {
    let w = (rect.right - rect.left).max(1) as usize;
    let h = (rect.bottom - rect.top).max(1) as usize;
    let len = w * h * 4;
    if out_bgra.len() < len {
        return Some(if cfg.ui_theme == UiTheme::Light { 220.0 } else { 32.0 });
    }

    let is_dark = cfg.ui_theme == UiTheme::Dark;
    let cfg_sig = flyout_cfg_sig(cfg, radius);

    if matches!(cfg.taskbar_style, TaskbarStyleMode::Opaque | TaskbarStyleMode::Default) {
        if !force && cache.last_dims == (w, h) && cache.last_cfg_sig == cfg_sig {
            return None;
        }
        let solid_tint = if cfg.style_color.a > 12 {
            cfg.style_color
        } else if is_dark {
            RgbaColor { r: 22, g: 26, b: 36, a: 242 }
        } else {
            RgbaColor { r: 244, g: 247, b: 252, a: 242 }
        };
        render_solid_rounded_panel(out_bgra, w, h, radius, solid_tint, is_dark, 242);
        cache.last_dims = (w, h);
        cache.last_cfg_sig = cfg_sig;
        cache.last_hash = 1;
        return Some(
            0.299 * f32::from(solid_tint.r)
                + 0.587 * f32::from(solid_tint.g)
                + 0.114 * f32::from(solid_tint.b),
        );
    }

    if cache.src.len() != len {
        cache.src.resize(len, 0);
    }
    if cache.wp_buf.len() != len {
        cache.wp_buf.resize(len, 0);
        cache.wp_valid = false;
    }
    if cache.wp_rect != rect {
        cache.wp_valid = false;
    }

    // Capture desktop wallpaper first, caching the last good live Wallpaper Engine frame so a
    // single transient DX11 PrintWindow miss NEVER flickers to static Windows wallpaper.
    if let Some((live_hwnd, live_rect)) = find_live_wallpaper_window(rect) {
        let ok = capture_window_slice(live_hwnd, live_rect, live_rect, rect, &mut cache.wp_buf);
        if ok {
            cache.wp_valid = true;
            cache.wp_is_live = true;
            cache.wp_rect = rect;
        } else if !cache.wp_valid || force {
            if capture_static_wallpaper_strip(rect, &mut cache.wp_buf) {
                cache.wp_valid = true;
                cache.wp_is_live = false;
                cache.wp_rect = rect;
            } else if !cache.wp_valid {
                let fill = if is_dark { [24, 20, 18, 255] } else { [238, 234, 230, 255] };
                for px in cache.wp_buf.chunks_exact_mut(4) {
                    px.copy_from_slice(&fill);
                }
            }
        }
    } else if !cache.wp_valid || cache.wp_is_live || force {
        if capture_static_wallpaper_strip(rect, &mut cache.wp_buf) {
            cache.wp_valid = true;
            cache.wp_is_live = false;
            cache.wp_rect = rect;
        } else if !cache.wp_valid {
            let fill = if is_dark { [24, 20, 18, 255] } else { [238, 234, 230, 255] };
            for px in cache.wp_buf.chunks_exact_mut(4) {
                px.copy_from_slice(&fill);
            }
        }
    }
    cache.src.copy_from_slice(&cache.wp_buf);

    let overlapping = find_overlapping_windows_max(rect, HWND::default(), exclude_hwnd, 6);
    for &(whwnd, wrect, erect) in overlapping.iter().rev() {
        let _ = capture_window_slice(whwnd, wrect, erect, rect, &mut cache.src);
    }

    let src_hash = fast_hash_pixels(&cache.src);
    if !force
        && cache.last_dims == (w, h)
        && cache.last_cfg_sig == cfg_sig
        && cache.last_hash == src_hash
    {
        return None;
    }

    // Compact tooltips (<=360x120) blur at 1x native resolution so live wallpaper/window
    // refraction stays crisp and genuinely glassy instead of smearing into a flat solid pill.
    let compact_tooltip = w <= 360 && h <= 120;
    let (blur_buf, bw, bh) = if compact_tooltip {
        let blur_r = match cfg.taskbar_style {
            TaskbarStyleMode::LiquidGlass => usize::from(cfg.glass_blur).clamp(2, 6),
            TaskbarStyleMode::Blur | TaskbarStyleMode::Acrylic => 5,
            TaskbarStyleMode::Transparent | TaskbarStyleMode::TransparentGradient => 2,
            _ => 3,
        };
        if cache.half_a.len() != len {
            cache.half_a.resize(len, 0);
        }
        if cache.half_b.len() != len {
            cache.half_b.resize(len, 0);
        }
        separable_box_blur(&cache.src, &mut cache.half_b, &mut cache.half_a, w, h, blur_r);
        (&cache.half_b[..len], w, h)
    } else {
        // Fast 2x downsampled blur keeps live 30-60 FPS Liquid Glass silky even on 680x580 Start Menu.
        let blur_r = match cfg.taskbar_style {
            TaskbarStyleMode::LiquidGlass => usize::from(cfg.glass_blur).max(6),
            TaskbarStyleMode::Blur | TaskbarStyleMode::Acrylic => 12,
            TaskbarStyleMode::Transparent | TaskbarStyleMode::TransparentGradient => 4,
            _ => 6,
        };
        let hw = (w / 2).max(1);
        let hh = (h / 2).max(1);
        let hlen = hw * hh * 4;
        if cache.half_a.len() != hlen {
            cache.half_a.resize(hlen, 0);
        }
        if cache.half_b.len() != hlen {
            cache.half_b.resize(hlen, 0);
        }
        downsample_2x(&cache.src, w, h, &mut cache.half_a, hw, hh);
        let half_blur = (blur_r / 2).max(1);
        separable_box_blur(&cache.half_a, &mut cache.half_b, &mut cache.src[..hlen], hw, hh, half_blur);
        (&cache.half_b[..hlen], hw, hh)
    };

    let (refraction, dispersion, specular, tint) = match cfg.taskbar_style {
        TaskbarStyleMode::LiquidGlass => (
            cfg.glass_refraction,
            cfg.glass_dispersion,
            cfg.glass_specular.max(60),
            cfg.style_color,
        ),
        TaskbarStyleMode::Acrylic | TaskbarStyleMode::Blur => (
            6,
            2,
            52,
            if cfg.style_color.a > 12 {
                cfg.style_color
            } else if is_dark {
                RgbaColor { r: 20, g: 24, b: 36, a: 140 }
            } else {
                RgbaColor { r: 244, g: 247, b: 252, a: 140 }
            },
        ),
        _ => (0, 0, 40, cfg.style_color),
    };

    let avg_luma = render_flyout_glass_pixels(
        blur_buf,
        bw,
        bh,
        &mut out_bgra[..len],
        w,
        h,
        radius,
        refraction,
        dispersion,
        specular,
        tint,
    );

    cache.last_hash = src_hash;
    cache.last_dims = (w, h);
    cache.last_cfg_sig = cfg_sig;
    Some(avg_luma)
}

fn downsample_2x(src: &[u8], w: usize, h: usize, dst: &mut [u8], hw: usize, hh: usize) {
    let row_stride = w * 4;
    for y in 0..hh {
        let sy0 = (y * 2).min(h - 1);
        let sy1 = (sy0 + 1).min(h - 1);
        let r0 = sy0 * row_stride;
        let r1 = sy1 * row_stride;
        let out_row = y * hw * 4;
        for x in 0..hw {
            let sx0 = (x * 2).min(w - 1) * 4;
            let sx1 = ((x * 2) + 1).min(w - 1) * 4;
            let i00 = r0 + sx0;
            let i01 = r0 + sx1;
            let i10 = r1 + sx0;
            let i11 = r1 + sx1;
            let o = out_row + x * 4;
            dst[o] = ((u16::from(src[i00]) + u16::from(src[i01]) + u16::from(src[i10]) + u16::from(src[i11]) + 2) >> 2) as u8;
            dst[o + 1] = ((u16::from(src[i00 + 1]) + u16::from(src[i01 + 1]) + u16::from(src[i10 + 1]) + u16::from(src[i11 + 1]) + 2) >> 2) as u8;
            dst[o + 2] = ((u16::from(src[i00 + 2]) + u16::from(src[i01 + 2]) + u16::from(src[i10 + 2]) + u16::from(src[i11 + 2]) + 2) >> 2) as u8;
            dst[o + 3] = 255;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_flyout_glass_pixels(
    blur_half: &[u8],
    hw: usize,
    hh: usize,
    out: &mut [u8],
    w: usize,
    h: usize,
    radius: i32,
    refraction: u8,
    dispersion: u8,
    specular: u8,
    tint: RgbaColor,
) -> f32 {
    out.fill(0);

    let refr = f32::from(refraction);
    let disp = f32::from(dispersion) * 0.018;
    let scale_r = refr * (1.0 - disp).max(0.0);
    let scale_g = refr;
    let scale_b = refr * (1.0 + disp);

    let tint_a = f32::from(tint.a) / 255.0 * 0.40;
    let tint_r = f32::from(tint.r);
    let tint_g = f32::from(tint.g);
    let tint_b = f32::from(tint.b);
    let spec_strength = f32::from(specular) / 100.0;

    let sx_scale = (hw.saturating_sub(1)) as f32 / (w.saturating_sub(1).max(1)) as f32;
    let sy_scale = (hh.saturating_sub(1)) as f32 / (h.saturating_sub(1).max(1)) as f32;
    let max_hx = (hw.saturating_sub(1)) as f32;
    let max_hy = (hh.saturating_sub(1)) as f32;

    let cx = w as f32 * 0.5;
    let cy = h as f32 * 0.5;
    let half_w = cx;
    let half_h = cy;
    let r = (radius as f32).min(half_w).min(half_h).max(0.0);
    let bezel = (half_w.min(half_h) * 0.52).clamp(6.0, 24.0);
    let r_grad = r.max(6.0).min(half_w).min(half_h);
    let sample_margin_y = (h / 5).min(12);
    let sample_margin_x = (w / 6).min(12);

    let mut luma_sum = 0.0f64;
    let mut luma_cnt = 0u64;

    for y in 0..h {
        let fy = y as f32 + 0.5 - cy;
        let row_off = y * w * 4;
        let sample_row = y >= sample_margin_y && y + sample_margin_y < h && (y & 3) == 0;
        let top_gloss = (1.0 - (y as f32 / h as f32)).powi(2);

        for x in 0..w {
            let fx = x as f32 + 0.5 - cx;
            let qx = fx.abs() - (half_w - r);
            let qy = fy.abs() - (half_h - r);
            let ox = qx.max(0.0);
            let oy = qy.max(0.0);
            let dist = (ox * ox + oy * oy).sqrt() + qx.max(qy).min(0.0) - r;
            if dist >= 0.75 {
                continue;
            }
            let aa_t = ((0.75 - dist) / 1.5).clamp(0.0, 1.0);
            let cov = aa_t * aa_t * (3.0 - 2.0 * aa_t);

            let gx = (fx.abs() - (half_w - r_grad)).max(0.0);
            let gy = (fy.abs() - (half_h - r_grad)).max(0.0);
            let glen = (gx * gx + gy * gy).sqrt();
            let (mut nx, mut ny) = if glen > 1e-4 {
                (gx / glen, gy / glen)
            } else {
                let dx = (half_w - fx.abs()).max(0.001);
                let dy = (half_h - fy.abs()).max(0.001);
                let wx = 1.0 / (dx * dx);
                let wy = 1.0 / (dy * dy);
                let inv = 1.0 / (wx * wx + wy * wy).sqrt();
                (wx * inv, wy * inv)
            };
            if fx < 0.0 {
                nx = -nx;
            }
            if fy < 0.0 {
                ny = -ny;
            }

            let inner_d = (-dist).max(0.0);
            let depth = (inner_d / bezel).clamp(0.0, 1.0);
            let bend = (1.0 - depth) * (1.0 - depth);

            let bx = x as f32;
            let by = y as f32;
            let rr = sample_bilinear_ch(
                blur_half,
                hw,
                ((bx - nx * bend * scale_r) * sx_scale).clamp(0.0, max_hx),
                ((by - ny * bend * scale_r) * sy_scale).clamp(0.0, max_hy),
                2,
            );
            let gg = sample_bilinear_ch(
                blur_half,
                hw,
                ((bx - nx * bend * scale_g) * sx_scale).clamp(0.0, max_hx),
                ((by - ny * bend * scale_g) * sy_scale).clamp(0.0, max_hy),
                1,
            );
            let bb = sample_bilinear_ch(
                blur_half,
                hw,
                ((bx - nx * bend * scale_b) * sx_scale).clamp(0.0, max_hx),
                ((by - ny * bend * scale_b) * sy_scale).clamp(0.0, max_hy),
                0,
            );

            // Vivid Liquid Glass saturation lift + optional user tint (no muddy gray darkening on white!).
            let luma = 0.299 * rr + 0.587 * gg + 0.114 * bb;
            let mut r_col = luma + (rr - luma) * 1.18;
            let mut g_col = luma + (gg - luma) * 1.18;
            let mut b_col = luma + (bb - luma) * 1.18;

            r_col = r_col * (1.0 - tint_a) + tint_r * tint_a;
            g_col = g_col * (1.0 - tint_a) + tint_g * tint_a;
            b_col = b_col * (1.0 - tint_a) + tint_b * tint_a;

            // Luminous crystal frost lift on bright glass so panels stay clean white-crystal instead of gray.
            if luma > 150.0 {
                let bright_t = ((luma - 150.0) / 105.0).clamp(0.0, 1.0);
                let lift = 0.18 * bright_t;
                r_col = r_col * (1.0 - lift) + 248.0 * lift;
                g_col = g_col * (1.0 - lift) + 250.0 * lift;
                b_col = b_col * (1.0 - lift) + 255.0 * lift;
            }

            // Crisp Fresnel specular inner bevel (1.0..3.0px inside edge) + top liquid sheen.
            let inner_rim = (1.0 - ((inner_d - 0.9).abs() / 2.0).clamp(0.0, 1.0)).powi(2) * cov;
            let top_sheen = ((-ny).max(0.0) * 0.72 + (-nx).max(0.0) * 0.28 + 0.20)
                * inner_rim
                * 135.0
                * spec_strength;
            let bottom_caustic = (ny.max(0.0) * 0.72 + nx.max(0.0) * 0.28)
                * inner_rim
                * 48.0
                * spec_strength;
            let body_gloss = top_gloss * 16.0 * spec_strength;

            let highlight = top_sheen + bottom_caustic + body_gloss;
            r_col = (r_col + highlight).clamp(0.0, 255.0);
            g_col = (g_col + highlight).clamp(0.0, 255.0);
            b_col = (b_col + highlight * 1.06).clamp(0.0, 255.0);

            // Delicate 1.2px outer glass hairline so light glass cleanly separates from pure white windows.
            if inner_d < 1.25 {
                let edge_t = (1.0 - inner_d / 1.25).clamp(0.0, 1.0);
                if luma > 145.0 {
                    let k = edge_t * 0.18;
                    r_col = r_col * (1.0 - k) + 18.0 * k;
                    g_col = g_col * (1.0 - k) + 28.0 * k;
                    b_col = b_col * (1.0 - k) + 48.0 * k;
                } else {
                    let k = edge_t * 0.34 * spec_strength.max(0.45);
                    r_col = r_col * (1.0 - k) + 255.0 * k;
                    g_col = g_col * (1.0 - k) + 255.0 * k;
                    b_col = b_col * (1.0 - k) + 255.0 * k;
                }
            }

            if sample_row && x >= sample_margin_x && x + sample_margin_x < w && (x & 3) == 0 {
                luma_sum += f64::from(0.299 * r_col + 0.587 * g_col + 0.114 * b_col);
                luma_cnt += 1;
            }

            let idx = row_off + x * 4;
            out[idx] = (b_col * cov) as u8;
            out[idx + 1] = (g_col * cov) as u8;
            out[idx + 2] = (r_col * cov) as u8;
            out[idx + 3] = (cov * 255.0) as u8;
        }
    }

    if luma_cnt > 0 {
        (luma_sum / luma_cnt as f64) as f32
    } else {
        40.0
    }
}

fn render_solid_rounded_panel(
    out: &mut [u8],
    w: usize,
    h: usize,
    radius: i32,
    tint: RgbaColor,
    is_dark: bool,
    alpha_u8: u8,
) {
    let len = w * h * 4;
    out[..len].fill(0);
    let cx = w as f32 * 0.5;
    let cy = h as f32 * 0.5;
    let hw = cx;
    let hh = cy;
    let r = (radius as f32).min(hw).min(hh).max(0.0);
    let base_a = f32::from(alpha_u8) / 255.0;
    let border_add = if is_dark { 45.0f32 } else { -35.0f32 };

    for y in 0..h {
        let fy = y as f32 + 0.5 - cy;
        let row = y * w * 4;
        for x in 0..w {
            let fx = x as f32 + 0.5 - cx;
            let qx = fx.abs() - (hw - r);
            let qy = fy.abs() - (hh - r);
            let d = (qx.max(0.0).hypot(qy.max(0.0))) + qx.max(qy).min(0.0) - r;
            if d >= 0.75 {
                continue;
            }
            let t = ((0.75 - d) / 1.5).clamp(0.0, 1.0);
            let cov = t * t * (3.0 - 2.0 * t);
            let rim = if d > -1.3 { 1.0 } else { 0.0 };
            let cr = (f32::from(tint.r) + border_add * rim).clamp(0.0, 255.0);
            let cg = (f32::from(tint.g) + border_add * rim).clamp(0.0, 255.0);
            let cb = (f32::from(tint.b) + border_add * rim).clamp(0.0, 255.0);
            let a = (cov * base_a).clamp(0.0, 1.0);
            let idx = row + x * 4;
            out[idx] = (cb * a) as u8;
            out[idx + 1] = (cg * a) as u8;
            out[idx + 2] = (cr * a) as u8;
            out[idx + 3] = (a * 255.0) as u8;
        }
    }
}

fn find_overlapping_windows_max(
    tray_rect: RECT,
    tray_hwnd: HWND,
    overlay_hwnd: HWND,
    limit: usize,
) -> Vec<(HWND, RECT, RECT)> {
    struct State {
        tray_rect: RECT,
        tray_hwnd: HWND,
        overlay_hwnd: HWND,
        limit: usize,
        found: Vec<(HWND, RECT, RECT)>,
    }

    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: lparam points to State during EnumWindows.
        let st = unsafe { &mut *(lparam.0 as *mut State) };
        if st.found.len() >= st.limit || hwnd == st.tray_hwnd || hwnd == st.overlay_hwnd {
            return BOOL(1);
        }
        unsafe {
            if !IsWindowVisible(hwnd).as_bool()
                || IsIconic(hwnd).as_bool()
                || win32_api::is_window_cloaked(hwnd)
            {
                return BOOL(1);
            }
            let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
            let skip_mask = WS_EX_TOOLWINDOW.0
                | WS_EX_NOACTIVATE.0
                | WS_EX_TRANSPARENT.0
                | WS_EX_TOPMOST.0;
            if (ex & skip_mask) != 0 {
                return BOOL(1);
            }
        }
        let cls = win32_api::get_class_name(hwnd);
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
                | "Windows.UI.Core.CoreWindow"
        ) {
            return BOOL(1);
        }
        let Some(r) = win32_api::get_window_rect(hwnd) else {
            return BOOL(1);
        };
        let Some(ext) = win32_api::get_extended_frame_bounds(hwnd) else {
            return BOOL(1);
        };
        let ix1 = ext.left.max(st.tray_rect.left);
        let iy1 = ext.top.max(st.tray_rect.top);
        let ix2 = ext.right.min(st.tray_rect.right);
        let iy2 = ext.bottom.min(st.tray_rect.bottom);
        if (ix2 - ix1) > 8
            && (iy2 - iy1) > 4
            && (ext.right - ext.left) > 40
            && (ext.bottom - ext.top) > 40
        {
            st.found.push((hwnd, r, ext));
        }
        BOOL(1)
    }

    let mut st = State {
        tray_rect,
        tray_hwnd,
        overlay_hwnd,
        limit,
        found: Vec::with_capacity(limit),
    };
    unsafe {
        let _ = EnumWindows(Some(enum_proc), LPARAM((&mut st as *mut State) as isize));
    }
    st.found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT { left, top, right, bottom }
    }

    #[test]
    fn occlusion_detects_full_and_partial_taskbar_coverage() {
        let tray = r(0, 1040, 1920, 1080);
        assert!(!is_rect_fully_covered(tray, &[]));
        assert!(!is_rect_fully_covered(tray, &[r(0, 1040, 1000, 1080)]));
        assert!(is_rect_fully_covered(tray, &[r(0, 1000, 1920, 1080)]));
        // Two tiled windows spanning 100% of taskbar width
        assert!(is_rect_fully_covered(
            tray,
            &[r(960, 1000, 1920, 1080), r(0, 1000, 960, 1080)]
        ));
        // 1px gap leaves wallpaper visible -> NOT fully covered
        assert!(!is_rect_fully_covered(
            tray,
            &[r(961, 1000, 1920, 1080), r(0, 1000, 960, 1080)]
        ));
    }

    #[test]
    fn overlap_recapture_skips_idle_and_coalesces_bursts() {
        let sig_a = vec![(1u64, r(0, 0, 1920, 1080), r(0, 0, 1920, 1080))];
        let sig_b = vec![(2u64, r(0, 0, 1920, 1080), r(0, 0, 1920, 1080))];
        assert!(!should_recapture_overlap(&sig_a, &sig_a, true, Duration::from_millis(400), false));
        assert!(should_recapture_overlap(&sig_a, &sig_a, true, Duration::from_secs(3), false));
        assert!(!should_recapture_overlap(&sig_a, &sig_b, true, Duration::from_millis(50), false));
        assert!(should_recapture_overlap(&sig_a, &sig_b, true, Duration::from_millis(250), false));
        assert!(should_recapture_overlap(&sig_a, &[], true, Duration::from_millis(10), false));
        assert!(!should_recapture_overlap(&[], &[], true, Duration::from_secs(10), false));
    }

    #[test]
    fn full_strip_blur_keeps_moved_pill_non_black() {
        let (w, h) = (400usize, 40usize);
        let mut src = vec![0u8; w * h * 4];
        for px in src.chunks_exact_mut(4) {
            px.copy_from_slice(&[60, 120, 40, 255]); // BGRA teal backdrop
        }
        let mut tmp = vec![0u8; w * h * 4];
        let mut out = vec![0u8; w * h * 4];
        separable_box_blur(&src, &mut tmp, &mut out, w, h, 4);

        // Render a segmented pill moved into the middle of the strip without re-blurring.
        let key = GlassRenderKey {
            rect: (0, 0, w as i32, h as i32),
            pills: vec![GlassPill {
                x1: 140,
                y1: 1,
                x2: 260,
                y2: 39,
                radius: 12,
            }],
            segmented: true,
            refraction: 10,
            dispersion: 8,
            blur: 4,
            specular: 40,
            tint: RgbaColor { r: 0, g: 0, b: 0, a: 0 },
            opacity: 100,
        };
        render_liquid_glass_pixels(&tmp, &mut out, w, h, &key);
        let mid = (20 * w + 200) * 4;
        assert!(out[mid + 1] > 80, "expected green glass core, got BGRA={:?}", &out[mid..mid + 4]);
        assert_eq!(out[mid + 3], 255);
    }
}
