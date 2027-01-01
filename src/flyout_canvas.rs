use crate::config::{Config, UiTheme};
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D_RECT_F, D2D_SIZE_F, D2D_SIZE_U, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F,
    D2D1_FIGURE_BEGIN_FILLED, D2D1_FIGURE_END_CLOSED, D2D1_PIXEL_FORMAT,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1_ANTIALIAS_MODE_PER_PRIMITIVE, D2D1_ARC_SEGMENT, D2D1_ARC_SIZE_LARGE, D2D1_ARC_SIZE_SMALL,
    D2D1_BITMAP_INTERPOLATION_MODE_LINEAR, D2D1_BITMAP_INTERPOLATION_MODE_NEAREST_NEIGHBOR,
    D2D1_BITMAP_PROPERTIES, D2D1_DRAW_TEXT_OPTIONS_CLIP, D2D1_ELLIPSE,
    D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_LAYER_OPTIONS_NONE, D2D1_LAYER_PARAMETERS,
    D2D1_RENDER_TARGET_PROPERTIES, D2D1_RENDER_TARGET_TYPE_SOFTWARE, D2D1_ROUNDED_RECT,
    D2D1_SWEEP_DIRECTION_CLOCKWISE, D2D1_SWEEP_DIRECTION_COUNTER_CLOCKWISE,
    D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE, D2D1CreateFactory, ID2D1Bitmap, ID2D1DCRenderTarget,
    ID2D1Factory, ID2D1SolidColorBrush,
};
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL,
    DWRITE_FONT_WEIGHT_LIGHT, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_WEIGHT_SEMI_BOLD,
    DWRITE_HIT_TEST_METRICS, DWRITE_MEASURING_MODE_NATURAL, DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
    DWRITE_PARAGRAPH_ALIGNMENT_NEAR, DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_LEADING,
    DWRITE_TEXT_ALIGNMENT_TRAILING, DWRITE_TRIMMING, DWRITE_TRIMMING_GRANULARITY_CHARACTER,
    DWRITE_WORD_WRAPPING_NO_WRAP, DWriteCreateFactory, IDWriteFactory, IDWriteTextFormat,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
    CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, HBITMAP,
    HDC, HGDIOBJ, HPALETTE, ReleaseDC, SelectObject,
};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_WICPixelFormat32bppPBGRA, IWICBitmapSource, IWICImagingFactory,
    WICBitmapDitherTypeNone, WICBitmapInterpolationModeFant, WICBitmapPaletteTypeCustom,
    WICBitmapUseAlpha, WICDecodeMetadataCacheOnLoad,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    CoUninitialize, IPersistFile, STGM_READ,
};
use windows::Win32::UI::Shell::{
    ExtractIconExW, IShellItemImageFactory, IShellLinkW, SHCreateItemFromParsingName, SHFILEINFOW,
    SHGFI_ICON, SHGFI_LARGEICON, SHGetFileInfoW, SIIGBF_BIGGERSIZEOK, SIIGBF_ICONONLY,
    SLGP_RAWPATH, ShellLink,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DestroyIcon, HICON, PostMessageW, ULW_ALPHA, UpdateLayeredWindow, WM_APP,
};
use windows::Win32::Foundation::GENERIC_READ;
use windows::core::{BOOL, HSTRING, Interface, PCWSTR};

pub const WM_CMD_ICONS_READY: u32 = WM_APP + 57;
const ICON_NOTIFY_BATCH_MAX: usize = 4;
const ICON_NOTIFY_MAX_DELAY: Duration = Duration::from_millis(40);

fn should_flush_icon_batch(batch_count: usize, elapsed: Duration) -> bool {
    batch_count >= ICON_NOTIFY_BATCH_MAX
        || (batch_count > 0 && elapsed >= ICON_NOTIFY_MAX_DELAY)
}

fn post_icons_ready(hwnd: &AtomicIsize, pending: &AtomicBool) {
    let raw = hwnd.load(Ordering::Acquire);
    if raw != 0 && !pending.swap(true, Ordering::AcqRel) {
        unsafe {
            let _ = PostMessageW(
                Some(HWND(raw as *mut c_void)),
                WM_CMD_ICONS_READY,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }
}

struct DecodedIcon {
    width: u32,
    height: u32,
    bgra: Vec<u8>,
}

struct IconLoader {
    req_tx: mpsc::Sender<(String, u32)>,
    res_rx: mpsc::Receiver<((String, u32), Option<DecodedIcon>)>,
    notify_hwnd: Arc<AtomicIsize>,
    notify_pending: Arc<AtomicBool>,
    pending: HashSet<(String, u32)>,
}

impl IconLoader {
    fn spawn() -> Self {
        let (req_tx, req_rx) = mpsc::channel::<(String, u32)>();
        let (res_tx, res_rx) = mpsc::channel::<((String, u32), Option<DecodedIcon>)>();
        let notify_hwnd = Arc::new(AtomicIsize::new(0));
        let notify_pending = Arc::new(AtomicBool::new(false));
        let worker_hwnd = Arc::clone(&notify_hwnd);
        let worker_pending = Arc::clone(&notify_pending);

        thread::spawn(move || {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            }
            let wic: Option<IWICImagingFactory> =
                unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok() };
            if let Some(wic) = wic {
                while let Ok((path, target_px)) = req_rx.recv() {
                    let decoded = decode_file_icon_pixels(&wic, &path, target_px);
                    if res_tx.send(((path, target_px), decoded)).is_err() {
                        break;
                    }
                    let mut batch_count = 1usize;
                    let mut batch_start = Instant::now();
                    // Flush incrementally so visible tiles appear immediately instead of waiting for all 90+ queued icons.
                    while let Ok((p2, px2)) = req_rx.try_recv() {
                        let d2 = decode_file_icon_pixels(&wic, &p2, px2);
                        if res_tx.send(((p2, px2), d2)).is_err() {
                            batch_count = 0;
                            break;
                        }
                        batch_count += 1;
                        if should_flush_icon_batch(batch_count, batch_start.elapsed()) {
                            post_icons_ready(&worker_hwnd, &worker_pending);
                            batch_count = 0;
                            batch_start = Instant::now();
                        }
                    }
                    if batch_count > 0 {
                        post_icons_ready(&worker_hwnd, &worker_pending);
                    }
                }
            }
            unsafe {
                CoUninitialize();
            }
        });

        Self {
            req_tx,
            res_rx,
            notify_hwnd,
            notify_pending,
            pending: HashSet::new(),
        }
    }

    fn set_notify_hwnd(&self, hwnd: HWND) {
        self.notify_hwnd.store(hwnd.0 as isize, Ordering::Release);
    }

    fn request(&mut self, key: (String, u32)) {
        if key.0.is_empty() || !self.pending.insert(key.clone()) {
            return;
        }
        let _ = self.req_tx.send(key);
    }
}

#[derive(Debug, Clone, Copy)]
pub struct RgbaF {
    pub r: f32,
    pub g: f32,
    pub b: f32,
    pub a: f32,
}

impl RgbaF {
    pub const fn new(r: f32, g: f32, b: f32, a: f32) -> Self {
        Self { r, g, b, a }
    }

    pub const fn rgb(r: u8, g: u8, b: u8, a: f32) -> Self {
        Self {
            r: r as f32 / 255.0,
            g: g as f32 / 255.0,
            b: b as f32 / 255.0,
            a,
        }
    }

    fn to_d2d(self) -> D2D1_COLOR_F {
        D2D1_COLOR_F {
            r: self.r,
            g: self.g,
            b: self.b,
            a: self.a,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ThemePalette {
    pub text: RgbaF,
    pub muted: RgbaF,
    pub card_bg: RgbaF,
    pub card_hover: RgbaF,
    pub card_active: RgbaF,
    pub border: RgbaF,
    pub divider: RgbaF,
    pub accent: RgbaF,
    pub accent_soft: RgbaF,
    pub track_bg: RgbaF,
    pub success: RgbaF,
    pub danger: RgbaF,
}

impl ThemePalette {
    pub fn for_backdrop(cfg: &Config, backdrop_luma: f32) -> Self {
        let is_light_surface = if cfg.taskbar_style == crate::config::TaskbarStyleMode::LiquidGlass
            || cfg.taskbar_style == crate::config::TaskbarStyleMode::Transparent
            || cfg.taskbar_style == crate::config::TaskbarStyleMode::TransparentGradient
        {
            // Adaptive Liquid Glass contrast (like iOS 26 / macOS Tahoe): dark ink on bright glass, crisp white on dark glass.
            backdrop_luma > 142.0
        } else {
            cfg.ui_theme == UiTheme::Light
        };

        let accent = if cfg.style_color.a > 24
            && (u16::from(cfg.style_color.r)
                + u16::from(cfg.style_color.g)
                + u16::from(cfg.style_color.b))
                > 90
        {
            RgbaF::rgb(cfg.style_color.r, cfg.style_color.g, cfg.style_color.b, 0.96)
        } else if is_light_surface {
            RgbaF::rgb(26, 108, 224, 0.98)
        } else {
            RgbaF::rgb(96, 168, 255, 0.98)
        };
        let accent_soft = RgbaF::new(accent.r, accent.g, accent.b, if is_light_surface { 0.18 } else { 0.26 });

        if is_light_surface {
            Self {
                text: RgbaF::rgb(14, 18, 28, 0.96),
                muted: RgbaF::rgb(52, 62, 78, 0.88),
                card_bg: RgbaF::rgb(255, 255, 255, 0.48),
                card_hover: RgbaF::rgb(20, 44, 86, 0.13),
                card_active: RgbaF::rgb(255, 255, 255, 0.88),
                border: RgbaF::rgb(18, 28, 46, 0.16),
                divider: RgbaF::rgb(18, 26, 40, 0.14),
                accent,
                accent_soft,
                track_bg: RgbaF::rgb(18, 26, 40, 0.18),
                success: RgbaF::rgb(18, 138, 68, 0.98),
                danger: RgbaF::rgb(218, 52, 68, 0.96),
            }
        } else {
            Self {
                text: RgbaF::rgb(248, 250, 255, 0.99),
                muted: RgbaF::rgb(212, 222, 240, 0.90),
                card_bg: RgbaF::rgb(14, 18, 28, 0.34),
                card_hover: RgbaF::rgb(255, 255, 255, 0.16),
                card_active: RgbaF::rgb(30, 40, 58, 0.68),
                border: RgbaF::rgb(255, 255, 255, 0.28),
                divider: RgbaF::rgb(255, 255, 255, 0.16),
                accent,
                accent_soft,
                track_bg: RgbaF::rgb(255, 255, 255, 0.24),
                success: RgbaF::rgb(72, 224, 136, 0.98),
                danger: RgbaF::rgb(248, 92, 106, 0.96),
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub enum FontKind {
    Xs,
    Sm,
    Body,
    BodyBold,
    Title,
    Num,
    Clock,
}

#[derive(Debug, Clone, Copy)]
pub enum TextAlign {
    Left,
    Center,
    Right,
}

/// `(requested_px, Some((bitmap, width, height)))`; `None` caches a failed load.
type SizedIcon = (u32, Option<(ID2D1Bitmap, f32, f32)>);

const ICON_CACHE_MAX_KEYS: usize = 128;

pub struct FlyoutRenderer {
    d2d: ID2D1Factory,
    _dwrite: IDWriteFactory,
    wic: IWICImagingFactory,
    rt: ID2D1DCRenderTarget,
    solid_brush: ID2D1SolidColorBrush,
    shadow_brush: ID2D1SolidColorBrush,
    f_xs: IDWriteTextFormat,
    f_sm: IDWriteTextFormat,
    f_body: IDWriteTextFormat,
    f_body_bold: IDWriteTextFormat,
    f_title: IDWriteTextFormat,
    f_num: IDWriteTextFormat,
    f_clock: IDWriteTextFormat,
    mem_dc: HDC,
    dib: HBITMAP,
    old_obj: HGDIOBJ,
    bits: *mut u8,
    dims: (i32, i32),
    backdrop_luma: f32,
    icon_cache: HashMap<String, (u64, Vec<SizedIcon>)>,
    icon_lru_tick: u64,
    icon_loader: IconLoader,
    media_art_cache: Option<(u64, ID2D1Bitmap)>,
}

impl FlyoutRenderer {
    pub fn new() -> anyhow::Result<Self> {
        // SAFETY: Initializes single-threaded Direct2D (software DC target to avoid loading D3D/GPU driver DLLs), DirectWrite, and WIC factories.
        unsafe {
            let d2d: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
            let dwrite: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            let wic: IWICImagingFactory =
                CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;

            let props = D2D1_RENDER_TARGET_PROPERTIES {
                r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                },
                dpiX: 96.0,
                dpiY: 96.0,
                ..Default::default()
            };
            let rt = d2d.CreateDCRenderTarget(&props)?;
            rt.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            let solid_brush = rt.CreateSolidColorBrush(&RgbaF::rgb(255, 255, 255, 1.0).to_d2d(), None)?;
            let shadow_brush = rt.CreateSolidColorBrush(&RgbaF::rgb(0, 0, 0, 0.42).to_d2d(), None)?;

            let f_xs = make_font(&dwrite, 11.5, DWRITE_FONT_WEIGHT_NORMAL)?;
            let f_sm = make_font(&dwrite, 12.5, DWRITE_FONT_WEIGHT_NORMAL)?;
            let f_body = make_font(&dwrite, 13.5, DWRITE_FONT_WEIGHT_NORMAL)?;
            let f_body_bold = make_font(&dwrite, 13.5, DWRITE_FONT_WEIGHT_SEMI_BOLD)?;
            let f_title = make_font(&dwrite, 15.5, DWRITE_FONT_WEIGHT_SEMI_BOLD)?;
            let f_num = make_font(&dwrite, 20.0, DWRITE_FONT_WEIGHT_SEMI_BOLD)?;
            let f_clock = make_font(&dwrite, 34.0, DWRITE_FONT_WEIGHT_LIGHT)?;

            Ok(Self {
                d2d,
                _dwrite: dwrite,
                wic,
                rt,
                solid_brush,
                shadow_brush,
                f_xs,
                f_sm,
                f_body,
                f_body_bold,
                f_title,
                f_num,
                f_clock,
                mem_dc: HDC::default(),
                dib: HBITMAP::default(),
                old_obj: HGDIOBJ::default(),
                bits: std::ptr::null_mut(),
                dims: (0, 0),
                backdrop_luma: 40.0,
                icon_cache: HashMap::new(),
                icon_lru_tick: 0,
                icon_loader: IconLoader::spawn(),
                media_art_cache: None,
            })
        }
    }

    pub fn set_icon_notify_hwnd(&self, hwnd: HWND) {
        self.icon_loader.set_notify_hwnd(hwnd);
    }

    fn icon_cache_has(&self, path: &str, target_px: u32) -> bool {
        self.icon_cache
            .get(path)
            .is_some_and(|(_, v)| v.iter().any(|(px, _)| *px == target_px))
    }

    fn evict_lru_icons_if_needed(&mut self) {
        if self.icon_cache.len() <= ICON_CACHE_MAX_KEYS {
            return;
        }
        let target = ICON_CACHE_MAX_KEYS.saturating_sub(24);
        let mut order: Vec<(u64, String)> = self
            .icon_cache
            .iter()
            .map(|(k, (tick, _))| (*tick, k.clone()))
            .collect();
        order.sort_unstable_by_key(|(tick, _)| *tick);
        let drop_n = self.icon_cache.len().saturating_sub(target);
        for (_, k) in order.into_iter().take(drop_n) {
            self.icon_cache.remove(&k);
        }
    }

    pub fn release_idle_surface(&mut self) {
        self.media_art_cache = None;
        self.free_surface();
    }

    pub fn prewarm_icons(&mut self, items: impl IntoIterator<Item = (String, u32)>) {
        for (path, size) in items {
            let target_px = size.clamp(16, 64);
            if !path.is_empty() && !self.icon_cache_has(&path, target_px) {
                self.icon_loader.request((path, target_px));
            }
        }
    }

    /// Uploads completed background-decoded icons into Direct2D bitmaps (non-blocking, <0.05ms per icon).
    /// Returns true if at least one newly decoded icon was uploaded.
    pub fn drain_ready_icons(&mut self) -> bool {
        self.icon_loader.notify_pending.store(false, Ordering::Release);
        let mut uploaded = false;
        while let Ok((key, decoded)) = self.icon_loader.res_rx.try_recv() {
            self.icon_loader.pending.remove(&key);
            let entry = decoded.and_then(|d| self.upload_decoded_icon(&d));
            if entry.is_some() {
                uploaded = true;
            }
            self.icon_lru_tick = self.icon_lru_tick.wrapping_add(1);
            let tick = self.icon_lru_tick;
            let (path, target_px) = key;
            let slot_entry = self.icon_cache.entry(path).or_insert_with(|| (tick, Vec::new()));
            slot_entry.0 = tick;
            if let Some(slot) = slot_entry.1.iter_mut().find(|(px, _)| *px == target_px) {
                slot.1 = entry;
            } else {
                slot_entry.1.push((target_px, entry));
            }
            self.evict_lru_icons_if_needed();
        }
        uploaded
    }

    fn upload_decoded_icon(&self, d: &DecodedIcon) -> Option<(ID2D1Bitmap, f32, f32)> {
        if d.width == 0 || d.height == 0 || d.bgra.len() < (d.width * d.height * 4) as usize {
            return None;
        }
        let props = D2D1_BITMAP_PROPERTIES {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0,
            dpiY: 96.0,
        };
        let sz = D2D_SIZE_U {
            width: d.width,
            height: d.height,
        };
        unsafe {
            let bmp = self
                .rt
                .CreateBitmap(sz, Some(d.bgra.as_ptr() as *const c_void), d.width * 4, &props)
                .ok()?;
            Some((bmp, d.width as f32, d.height as f32))
        }
    }

    fn ensure_surface(&mut self, w: i32, h: i32) -> bool {
        if self.dims == (w, h) && !self.mem_dc.is_invalid() && !self.bits.is_null() {
            return true;
        }
        self.free_surface();
        // SAFETY: Creates a persistent top-down 32-bit BGRA DIB for Direct2D BindDC + UpdateLayeredWindow.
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
            let dib = CreateDIBSection(Some(mem_dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0)
                .unwrap_or_default();
            if dib.is_invalid() || bits.is_null() {
                if !dib.is_invalid() {
                    let _ = DeleteObject(HGDIOBJ(dib.0));
                }
                let _ = DeleteDC(mem_dc);
                return false;
            }
            let old = SelectObject(mem_dc, HGDIOBJ(dib.0));
            self.mem_dc = mem_dc;
            self.dib = dib;
            self.old_obj = old;
            self.bits = bits as *mut u8;
            self.dims = (w, h);
            true
        }
    }

    fn free_surface(&mut self) {
        // SAFETY: Frees GDI surface owned exclusively by this renderer.
        unsafe {
            if !self.mem_dc.is_invalid() {
                if !self.old_obj.is_invalid() {
                    let _ = SelectObject(self.mem_dc, self.old_obj);
                    self.old_obj = HGDIOBJ::default();
                }
                if !self.dib.is_invalid() {
                    let _ = DeleteObject(HGDIOBJ(self.dib.0));
                    self.dib = HBITMAP::default();
                }
                let _ = DeleteDC(self.mem_dc);
                self.mem_dc = HDC::default();
            }
        }
        self.bits = std::ptr::null_mut();
        self.dims = (0, 0);
    }

    pub fn set_backdrop_luma(&mut self, luma: f32) {
        self.backdrop_luma = luma;
    }

    pub fn palette(&self, cfg: &Config) -> ThemePalette {
        ThemePalette::for_backdrop(cfg, self.backdrop_luma)
    }

    /// Begins a frame on the layered DIB from `bg_buf` and returns true if ready to draw + present.
    pub fn begin_frame(&mut self, w: i32, h: i32, bg_buf: &[u8]) -> bool {
        if w <= 0 || h <= 0 || !self.ensure_surface(w, h) {
            return false;
        }
        let len = (w as usize) * (h as usize) * 4;
        if bg_buf.len() < len {
            return false;
        }
        // SAFETY: `self.bits` is valid for `len` bytes matching `(w, h)`.
        unsafe {
            std::ptr::copy_nonoverlapping(bg_buf.as_ptr(), self.bits, len);
            let sub = RECT {
                left: 0,
                top: 0,
                right: w,
                bottom: h,
            };
            if self.rt.BindDC(self.mem_dc, &sub).is_err() {
                return false;
            }
            self.rt.BeginDraw();
        }
        true
    }

    pub fn end_and_present(&mut self, hwnd: HWND, x: i32, y: i32, alpha: u8) {
        let (w, h) = self.dims;
        if w <= 0 || h <= 0 {
            return;
        }
        // SAFETY: Ends Direct2D drawing on the bound DIB and presents via UpdateLayeredWindow.
        unsafe {
            let _ = self.rt.EndDraw(None, None);
            let screen_dc = GetDC(None);
            if screen_dc.is_invalid() {
                return;
            }
            let dst_pt = POINT { x, y };
            let size = SIZE { cx: w, cy: h };
            let src_pt = POINT { x: 0, y: 0 };
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: alpha,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            let _ = UpdateLayeredWindow(
                hwnd,
                Some(screen_dc),
                Some(&dst_pt),
                Some(&size),
                Some(self.mem_dc),
                Some(&src_pt),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            );
            let _ = ReleaseDC(None, screen_dc);
        }
    }

    /// Ultra-fast (<0.05ms) position + opacity update reusing DWM's cached layered surface for 240Hz animations.
    pub fn present_pos_alpha(&self, hwnd: HWND, x: i32, y: i32, alpha: u8) {
        unsafe {
            let dst_pt = POINT { x, y };
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: alpha,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            let _ = UpdateLayeredWindow(
                hwnd,
                None,
                Some(&dst_pt),
                None,
                None,
                None,
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            );
        }
    }

    pub fn push_clip(&self, x: f32, y: f32, w: f32, h: f32) {
        unsafe {
            let rect = D2D_RECT_F {
                left: x,
                top: y,
                right: x + w.max(0.0),
                bottom: y + h.max(0.0),
            };
            self.rt
                .PushAxisAlignedClip(&rect, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
        }
    }

    pub fn pop_clip(&self) {
        unsafe {
            self.rt.PopAxisAlignedClip();
        }
    }

    pub fn fill_rounded_rect(&self, x: f32, y: f32, w: f32, h: f32, r: f32, color: RgbaF) {
        if w <= 0.0 || h <= 0.0 || color.a <= 0.0 {
            return;
        }
        unsafe {
            self.solid_brush.SetColor(&color.to_d2d());
            let rr = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left: x,
                    top: y,
                    right: x + w,
                    bottom: y + h,
                },
                radiusX: r,
                radiusY: r,
            };
            self.rt.FillRoundedRectangle(&rr, &self.solid_brush);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn stroke_rounded_rect(
        &self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        r: f32,
        stroke_w: f32,
        color: RgbaF,
    ) {
        if w <= 0.0 || h <= 0.0 || color.a <= 0.0 {
            return;
        }
        unsafe {
            self.solid_brush.SetColor(&color.to_d2d());
            let rr = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left: x,
                    top: y,
                    right: x + w,
                    bottom: y + h,
                },
                radiusX: r,
                radiusY: r,
            };
            self.rt.DrawRoundedRectangle(&rr, &self.solid_brush, stroke_w, None);
        }
    }

    pub fn fill_circle(&self, cx: f32, cy: f32, r: f32, color: RgbaF) {
        if r <= 0.0 || color.a <= 0.0 {
            return;
        }
        unsafe {
            self.solid_brush.SetColor(&color.to_d2d());
            let mut ell = D2D1_ELLIPSE {
                radiusX: r,
                radiusY: r,
                ..Default::default()
            };
            ell.point.X = cx;
            ell.point.Y = cy;
            self.rt.FillEllipse(&ell, &self.solid_brush);
        }
    }

    pub fn stroke_circle(&self, cx: f32, cy: f32, r: f32, stroke_w: f32, color: RgbaF) {
        if r <= 0.0 || color.a <= 0.0 {
            return;
        }
        unsafe {
            self.solid_brush.SetColor(&color.to_d2d());
            let mut ell = D2D1_ELLIPSE {
                radiusX: r,
                radiusY: r,
                ..Default::default()
            };
            ell.point.X = cx;
            ell.point.Y = cy;
            self.rt.DrawEllipse(&ell, &self.solid_brush, stroke_w, None);
        }
    }

    pub fn draw_line(&self, x1: f32, y1: f32, x2: f32, y2: f32, stroke_w: f32, color: RgbaF) {
        unsafe {
            self.solid_brush.SetColor(&color.to_d2d());
            let mut p0 = D2D1_ELLIPSE::default().point;
            p0.X = x1;
            p0.Y = y1;
            let mut p1 = D2D1_ELLIPSE::default().point;
            p1.X = x2;
            p1.Y = y2;
            self.rt.DrawLine(p0, p1, &self.solid_brush, stroke_w, None);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn fill_triangle(
        &self,
        x1: f32,
        y1: f32,
        x2: f32,
        y2: f32,
        x3: f32,
        y3: f32,
        color: RgbaF,
    ) {
        if color.a <= 0.0 {
            return;
        }
        unsafe {
            let Ok(geo) = self.d2d.CreatePathGeometry() else {
                return;
            };
            let Ok(sink) = geo.Open() else {
                return;
            };
            let pt = |x: f32, y: f32| {
                let mut p = D2D1_ELLIPSE::default().point;
                p.X = x;
                p.Y = y;
                p
            };
            sink.BeginFigure(pt(x1, y1), D2D1_FIGURE_BEGIN_FILLED);
            sink.AddLine(pt(x2, y2));
            sink.AddLine(pt(x3, y3));
            sink.EndFigure(D2D1_FIGURE_END_CLOSED);
            if sink.Close().is_ok() {
                self.solid_brush.SetColor(&color.to_d2d());
                self.rt.FillGeometry(&geo, &self.solid_brush, None);
            }
        }
    }

    /// Draws a true transparent-cutout crescent moon using two Direct2D arcs (looks crisp on glass).
    pub fn fill_crescent_moon(&self, cx: f32, cy: f32, r: f32, color: RgbaF) {
        if r <= 0.0 || color.a <= 0.0 {
            return;
        }
        unsafe {
            let Ok(geo) = self.d2d.CreatePathGeometry() else {
                return;
            };
            let Ok(sink) = geo.Open() else {
                return;
            };
            // Top tip and right-bottom tip of the crescent
            let pt = |x: f32, y: f32| {
                let mut p = D2D1_ELLIPSE::default().point;
                p.X = x;
                p.Y = y;
                p
            };
            let start = pt(cx + r * 0.22, cy - r * 0.94);
            let end = pt(cx + r * 0.94, cy + r * 0.28);
            sink.BeginFigure(start, D2D1_FIGURE_BEGIN_FILLED);
            sink.AddArc(&D2D1_ARC_SEGMENT {
                point: end,
                size: D2D_SIZE_F {
                    width: r,
                    height: r,
                },
                rotationAngle: 0.0,
                sweepDirection: D2D1_SWEEP_DIRECTION_COUNTER_CLOCKWISE,
                arcSize: D2D1_ARC_SIZE_LARGE,
            });
            sink.AddArc(&D2D1_ARC_SEGMENT {
                point: start,
                size: D2D_SIZE_F {
                    width: r * 0.78,
                    height: r * 0.78,
                },
                rotationAngle: 0.0,
                sweepDirection: D2D1_SWEEP_DIRECTION_CLOCKWISE,
                arcSize: D2D1_ARC_SIZE_SMALL,
            });
            sink.EndFigure(D2D1_FIGURE_END_CLOSED);
            if sink.Close().is_ok() {
                self.solid_brush.SetColor(&color.to_d2d());
                self.rt.FillGeometry(&geo, &self.solid_brush, None);
            }
        }
    }

    /// Draws a premultiplied BGRA square bitmap (e.g. album artwork) clipped cleanly to a rounded rect.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_pbgra_rounded(
        &mut self,
        cache_key: u64,
        px_size: u32,
        pbgra: &[u8],
        x: f32,
        y: f32,
        draw_size: f32,
        radius: f32,
    ) -> bool {
        if px_size == 0 || pbgra.len() < (px_size * px_size * 4) as usize {
            return false;
        }
        let needs_upload = self
            .media_art_cache
            .as_ref()
            .is_none_or(|(k, _)| *k != cache_key);
        if needs_upload {
            let props = D2D1_BITMAP_PROPERTIES {
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                },
                dpiX: 96.0,
                dpiY: 96.0,
            };
            let sz = D2D_SIZE_U {
                width: px_size,
                height: px_size,
            };
            let bmp = unsafe {
                self.rt
                    .CreateBitmap(sz, Some(pbgra.as_ptr() as *const c_void), px_size * 4, &props)
                    .ok()
            };
            match bmp {
                Some(b) => self.media_art_cache = Some((cache_key, b)),
                None => return false,
            }
        }
        let Some((_, ref bmp)) = self.media_art_cache else {
            return false;
        };
        let dst = D2D_RECT_F {
            left: x,
            top: y,
            right: x + draw_size,
            bottom: y + draw_size,
        };
        unsafe {
            let rr = D2D1_ROUNDED_RECT {
                rect: dst,
                radiusX: radius,
                radiusY: radius,
            };
            if let Ok(clip_geo) = self.d2d.CreateRoundedRectangleGeometry(&rr)
                && let Ok(layer) = self.rt.CreateLayer(None)
            {
                let mut lp = D2D1_LAYER_PARAMETERS {
                    contentBounds: dst,
                    geometricMask: std::mem::ManuallyDrop::new(Some(clip_geo.into())),
                    maskAntialiasMode: D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
                    maskTransform: Default::default(),
                    opacity: 1.0,
                    opacityBrush: std::mem::ManuallyDrop::new(None),
                    layerOptions: D2D1_LAYER_OPTIONS_NONE,
                };
                // Identity 3x2 matrix for maskTransform
                lp.maskTransform.M11 = 1.0;
                lp.maskTransform.M22 = 1.0;
                self.rt.PushLayer(&lp, &layer);
                self.rt.DrawBitmap(
                    bmp,
                    Some(&dst),
                    1.0,
                    D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                    None,
                );
                self.rt.PopLayer();
                std::mem::ManuallyDrop::drop(&mut lp.geometricMask);
                return true;
            }
            self.rt.DrawBitmap(
                bmp,
                Some(&dst),
                1.0,
                D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                None,
            );
        }
        true
    }

    fn font_format(&self, font: FontKind) -> &IDWriteTextFormat {
        match font {
            FontKind::Xs => &self.f_xs,
            FontKind::Sm => &self.f_sm,
            FontKind::Body => &self.f_body,
            FontKind::BodyBold => &self.f_body_bold,
            FontKind::Title => &self.f_title,
            FontKind::Num => &self.f_num,
            FontKind::Clock => &self.f_clock,
        }
    }

    /// Returns the horizontal X offset in DIPs for character index `char_idx` within `text`.
    pub fn measure_text_x(&self, text: &str, char_idx: usize, font: FontKind) -> f32 {
        if text.is_empty() || char_idx == 0 {
            return 0.0;
        }
        let fmt = self.font_format(font);
        let wide: Vec<u16> = text.encode_utf16().collect();
        let utf16_pos = char_to_utf16_index(text, char_idx) as u32;
        unsafe {
            let _ = fmt.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_LEADING);
            let Ok(layout) = self._dwrite.CreateTextLayout(&wide, fmt, 4096.0, 40.0) else {
                return (char_idx as f32) * 7.6;
            };
            let mut pt_x = 0.0f32;
            let mut pt_y = 0.0f32;
            let mut metrics = DWRITE_HIT_TEST_METRICS::default();
            if layout
                .HitTestTextPosition(utf16_pos, false, &mut pt_x, &mut pt_y, &mut metrics)
                .is_ok()
            {
                return pt_x.max(0.0);
            }
        }
        (char_idx as f32) * 7.6
    }

    /// Maps a horizontal click offset `rel_x` (relative to text start) to the nearest character index.
    pub fn hit_test_text_char(&self, text: &str, rel_x: f32, font: FontKind) -> usize {
        let char_count = text.chars().count();
        if char_count == 0 || rel_x <= 0.0 {
            return 0;
        }
        let fmt = self.font_format(font);
        let wide: Vec<u16> = text.encode_utf16().collect();
        unsafe {
            let _ = fmt.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_LEADING);
            let Ok(layout) = self._dwrite.CreateTextLayout(&wide, fmt, 4096.0, 40.0) else {
                return ((rel_x / 7.6).round() as usize).min(char_count);
            };
            let mut is_trailing = BOOL(0);
            let mut is_inside = BOOL(0);
            let mut metrics = DWRITE_HIT_TEST_METRICS::default();
            if layout
                .HitTestPoint(rel_x, 10.0, &mut is_trailing, &mut is_inside, &mut metrics)
                .is_ok()
            {
                let mut utf16_idx = metrics.textPosition as usize;
                if is_trailing.as_bool() {
                    utf16_idx = utf16_idx.saturating_add(metrics.length as usize);
                }
                return utf16_to_char_index(text, utf16_idx);
            }
        }
        char_count
    }

    #[allow(clippy::too_many_arguments)]
    pub fn draw_text(
        &self,
        text: &str,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        font: FontKind,
        align: TextAlign,
        color: RgbaF,
    ) {
        if text.is_empty() || w <= 0.0 || h <= 0.0 {
            return;
        }
        let fmt = self.font_format(font);
        let mut stack_buf = [0u16; 128];
        let mut heap_buf: Vec<u16> = Vec::new();
        let wide: &[u16] = if text.len() <= stack_buf.len() {
            let mut n = 0usize;
            for u in text.encode_utf16() {
                if n < stack_buf.len() {
                    stack_buf[n] = u;
                    n += 1;
                }
            }
            &stack_buf[..n]
        } else {
            heap_buf.extend(text.encode_utf16());
            &heap_buf
        };
        unsafe {
            let _ = fmt.SetTextAlignment(match align {
                TextAlign::Left => DWRITE_TEXT_ALIGNMENT_LEADING,
                TextAlign::Center => DWRITE_TEXT_ALIGNMENT_CENTER,
                TextAlign::Right => DWRITE_TEXT_ALIGNMENT_TRAILING,
            });
            // Subtle drop shadow behind light ink on transparent glass keeps text razor-sharp over any wallpaper.
            let is_light_ink = (color.r + color.g + color.b) > 1.8 && color.a > 0.7;
            if is_light_ink {
                let srect = D2D_RECT_F {
                    left: x,
                    top: y + 1.0,
                    right: x + w,
                    bottom: y + h + 1.0,
                };
                self.rt.DrawText(
                    wide,
                    fmt,
                    &srect,
                    &self.shadow_brush,
                    D2D1_DRAW_TEXT_OPTIONS_CLIP,
                    DWRITE_MEASURING_MODE_NATURAL,
                );
            }
            self.solid_brush.SetColor(&color.to_d2d());
            let rect = D2D_RECT_F {
                left: x,
                top: y,
                right: x + w,
                bottom: y + h,
            };
            self.rt.DrawText(
                wide,
                fmt,
                &rect,
                &self.solid_brush,
                D2D1_DRAW_TEXT_OPTIONS_CLIP,
                DWRITE_MEASURING_MODE_NATURAL,
            );
        }
    }

    /// Draws `hicon` centered inside `(x, y, box_size, box_size)`.
    /// Never upscales tiny 16x16 tray icons (draws them 1:1 on integer pixels for zero blur);
    /// downscales larger icons cleanly via WIC Fant resampling.
    pub fn draw_hicon(&self, hicon: HICON, x: f32, y: f32, box_size: f32) -> bool {
        if hicon.is_invalid() {
            return false;
        }
        let target_px = box_size.round().clamp(16.0, 64.0) as u32;
        if let Some((bmp, dw, dh)) = self.bitmap_from_hicon(hicon, target_px) {
            let ox = (x + (box_size - dw) * 0.5).floor();
            let oy = (y + (box_size - dh) * 0.5).floor();
            let dst = D2D_RECT_F {
                left: ox,
                top: oy,
                right: ox + dw,
                bottom: oy + dh,
            };
            unsafe {
                self.rt.DrawBitmap(
                    &bmp,
                    Some(&dst),
                    1.0,
                    D2D1_BITMAP_INTERPOLATION_MODE_NEAREST_NEIGHBOR,
                    None,
                );
            }
            return true;
        }
        false
    }

    pub fn draw_file_icon(&mut self, path: &str, x: f32, y: f32, size: f32) -> bool {
        if path.is_empty() {
            return false;
        }
        let target_px = size.round().clamp(16.0, 64.0) as u32;
        if let Some((tick, slots)) = self.icon_cache.get_mut(path) {
            self.icon_lru_tick = self.icon_lru_tick.wrapping_add(1);
            *tick = self.icon_lru_tick;
            if let Some((_, entry)) = slots.iter().find(|(px, _)| *px == target_px) {
                if let Some((bmp, dw, dh)) = entry {
                    let ox = (x + (size - *dw) * 0.5).floor();
                    let oy = (y + (size - *dh) * 0.5).floor();
                    let dst = D2D_RECT_F {
                        left: ox,
                        top: oy,
                        right: ox + *dw,
                        bottom: oy + *dh,
                    };
                    unsafe {
                        self.rt.DrawBitmap(
                            bmp,
                            Some(&dst),
                            1.0,
                            D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                            None,
                        );
                    }
                    return true;
                }
                return false;
            }
        }
        // Never block UI rendering on shell/disk COM calls; queue async decode on STA worker.
        self.icon_loader.request((path.to_string(), target_px));
        false
    }

    fn bitmap_from_hicon(&self, hicon: HICON, target_px: u32) -> Option<(ID2D1Bitmap, f32, f32)> {
        // SAFETY: Converts an HICON to a crisp premultiplied 32-bit BGRA D2D bitmap via WIC.
        // Uses WIC Fant downscaling when shrinking; keeps <= target_px icons at native 1:1 size.
        unsafe {
            let wic_bmp = self.wic.CreateBitmapFromHICON(hicon).ok()?;
            let mut bw = 0u32;
            let mut bh = 0u32;
            wic_bmp.GetSize(&mut bw, &mut bh).ok()?;
            if bw == 0 || bh == 0 {
                return None;
            }
            let conv = self.wic.CreateFormatConverter().ok()?;
            if bw > target_px || bh > target_px {
                let scaler = self.wic.CreateBitmapScaler().ok()?;
                scaler
                    .Initialize(&wic_bmp, target_px, target_px, WICBitmapInterpolationModeFant)
                    .ok()?;
                conv.Initialize(
                    &scaler,
                    &GUID_WICPixelFormat32bppPBGRA,
                    WICBitmapDitherTypeNone,
                    None,
                    0.0,
                    WICBitmapPaletteTypeCustom,
                )
                .ok()?;
                let bmp = self.rt.CreateBitmapFromWicBitmap(&conv, None).ok()?;
                Some((bmp, target_px as f32, target_px as f32))
            } else {
                conv.Initialize(
                    &wic_bmp,
                    &GUID_WICPixelFormat32bppPBGRA,
                    WICBitmapDitherTypeNone,
                    None,
                    0.0,
                    WICBitmapPaletteTypeCustom,
                )
                .ok()?;
                let bmp = self.rt.CreateBitmapFromWicBitmap(&conv, None).ok()?;
                Some((bmp, bw as f32, bh as f32))
            }
        }
    }
}

impl Drop for FlyoutRenderer {
    fn drop(&mut self) {
        self.icon_cache.clear();
        self.free_surface();
    }
}

fn char_to_utf16_index(s: &str, char_idx: usize) -> usize {
    s.chars().take(char_idx).map(char::len_utf16).sum()
}

fn utf16_to_char_index(s: &str, utf16_idx: usize) -> usize {
    let mut acc = 0usize;
    for (ci, ch) in s.chars().enumerate() {
        let next = acc + ch.len_utf16();
        if utf16_idx < next {
            return ci;
        }
        acc = next;
    }
    s.chars().count()
}

/// Resolves a `.lnk` shortcut's target path via `IShellLinkW`, returning `None` if invalid or missing.
pub fn resolve_lnk_target(lnk_path: &str) -> Option<String> {
    if !lnk_path.to_ascii_lowercase().ends_with(".lnk") {
        return None;
    }
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
        let pf: IPersistFile = link.cast().ok()?;
        let wide = HSTRING::from(lnk_path);
        pf.Load(PCWSTR(wide.as_ptr()), STGM_READ).ok()?;

        let mut target_buf = [0u16; 520];
        if link
            .GetPath(&mut target_buf, std::ptr::null_mut(), SLGP_RAWPATH.0 as u32)
            .is_ok()
        {
            let len = target_buf.iter().position(|&c| c == 0).unwrap_or(target_buf.len());
            if len > 0 {
                let s = String::from_utf16_lossy(&target_buf[..len]);
                let expanded = expand_env_vars(&s);
                if !expanded.is_empty() && std::path::Path::new(&expanded).exists() {
                    return Some(expanded);
                }
            }
        }
    }
    None
}

/// Normalizes forward slashes to Windows backslashes so Shell/GDI APIs never fail on `/` paths
/// (e.g. `.lnk` IconLocation written as `E:/folder/tdata/AyuGram-default.ico`).
pub(crate) fn normalize_win_path(raw: &str) -> String {
    let trimmed = raw.trim().trim_matches('"');
    if trimmed.starts_with("shell:") {
        trimmed.to_string()
    } else {
        trimmed.replace('/', "\\")
    }
}

fn decode_file_icon_pixels(
    wic: &IWICImagingFactory,
    path: &str,
    target_px: u32,
) -> Option<DecodedIcon> {
    let norm = normalize_win_path(path);
    if norm.starts_with("shell:") {
        return decode_shell_item_pixels(wic, &norm, target_px, SIIGBF_ICONONLY | SIIGBF_BIGGERSIZEOK)
            .or_else(|| decode_shell_item_pixels(wic, &norm, target_px, SIIGBF_BIGGERSIZEOK));
    }

    let candidates: Vec<(String, i32)> = if norm.to_ascii_lowercase().ends_with(".lnk") {
        let mut cands = resolve_lnk_icon_candidates(&norm);
        cands.push((norm.clone(), 0));
        cands
    } else {
        vec![(norm, 0)]
    };

    for (cand, icon_idx) in candidates {
        if let Some(px) = decode_candidate_icon_pixels(wic, &cand, icon_idx, target_px) {
            return Some(px);
        }
    }
    None
}

fn decode_candidate_icon_pixels(
    wic: &IWICImagingFactory,
    path: &str,
    icon_idx: i32,
    target_px: u32,
) -> Option<DecodedIcon> {
    let lower = path.to_ascii_lowercase();
    if (lower.ends_with(".ico") || lower.ends_with(".png") || lower.ends_with(".bmp"))
        && let Some(px) = decode_wic_image_file(wic, path, target_px)
    {
        return Some(px);
    }

    if icon_idx != 0
        && let Some(px) = decode_extracted_icon_pixels(wic, path, icon_idx, target_px)
    {
        return Some(px);
    }

    if let Some(px) = decode_shell_item_pixels(wic, path, target_px, SIIGBF_ICONONLY | SIIGBF_BIGGERSIZEOK) {
        return Some(px);
    }

    if (lower.ends_with(".exe") || lower.ends_with(".dll") || lower.ends_with(".ico"))
        && let Some(px) = decode_extracted_icon_pixels(wic, path, icon_idx, target_px)
    {
        return Some(px);
    }

    let wide = HSTRING::from(path);
    let mut shfi = SHFILEINFOW::default();
    unsafe {
        let res = SHGetFileInfoW(
            PCWSTR(wide.as_ptr()),
            windows::Win32::Storage::FileSystem::FILE_FLAGS_AND_ATTRIBUTES(0),
            Some(&mut shfi),
            std::mem::size_of::<SHFILEINFOW>() as u32,
            SHGFI_ICON | SHGFI_LARGEICON,
        );
        if res == 0 || shfi.hIcon.is_invalid() {
            return None;
        }
        let px = decode_hicon_pixels(wic, shfi.hIcon, target_px);
        let _ = DestroyIcon(shfi.hIcon);
        px
    }
}

fn decode_extracted_icon_pixels(
    wic: &IWICImagingFactory,
    path: &str,
    icon_idx: i32,
    target_px: u32,
) -> Option<DecodedIcon> {
    let wide = HSTRING::from(path);
    let mut large = HICON::default();
    unsafe {
        let count = ExtractIconExW(PCWSTR(wide.as_ptr()), icon_idx, Some(&mut large), None, 1);
        if count == 0 || large.is_invalid() {
            return None;
        }
        let px = decode_hicon_pixels(wic, large, target_px);
        let _ = DestroyIcon(large);
        px
    }
}

fn decode_wic_image_file(
    wic: &IWICImagingFactory,
    path: &str,
    target_px: u32,
) -> Option<DecodedIcon> {
    let wide = HSTRING::from(path);
    unsafe {
        let decoder = wic
            .CreateDecoderFromFilename(
                PCWSTR(wide.as_ptr()),
                None,
                GENERIC_READ,
                WICDecodeMetadataCacheOnLoad,
            )
            .ok()?;
        let frame_count = decoder.GetFrameCount().unwrap_or(1).max(1);
        // Pick the best matching frame from multi-size `.ico` files (closest >= target_px, or largest).
        let mut best_idx = 0u32;
        let mut best_score = i64::MAX;
        for idx in 0..frame_count {
            if let Ok(frame) = decoder.GetFrame(idx) {
                let mut fw = 0u32;
                let mut fh = 0u32;
                if frame.GetSize(&mut fw, &mut fh).is_ok() && fw > 0 && fh > 0 {
                    let dim = fw.max(fh) as i64;
                    let tgt = target_px as i64;
                    let score = if dim >= tgt {
                        dim - tgt
                    } else {
                        10_000 + (tgt - dim)
                    };
                    if score < best_score {
                        best_score = score;
                        best_idx = idx;
                    }
                }
            }
        }
        let frame = decoder.GetFrame(best_idx).ok()?;
        let src: IWICBitmapSource = frame.cast().ok()?;
        scale_wic_source_to_pbgra(wic, &src, target_px)
    }
}

fn scale_wic_source_to_pbgra(
    wic: &IWICImagingFactory,
    src: &IWICBitmapSource,
    target_px: u32,
) -> Option<DecodedIcon> {
    unsafe {
        let mut bw = 0u32;
        let mut bh = 0u32;
        src.GetSize(&mut bw, &mut bh).ok()?;
        if bw == 0 || bh == 0 {
            return None;
        }
        let conv = wic.CreateFormatConverter().ok()?;
        if bw != target_px || bh != target_px {
            let scaler = wic.CreateBitmapScaler().ok()?;
            scaler
                .Initialize(src, target_px, target_px, WICBitmapInterpolationModeFant)
                .ok()?;
            conv.Initialize(
                &scaler,
                &GUID_WICPixelFormat32bppPBGRA,
                WICBitmapDitherTypeNone,
                None,
                0.0,
                WICBitmapPaletteTypeCustom,
            )
            .ok()?;
        } else {
            conv.Initialize(
                src,
                &GUID_WICPixelFormat32bppPBGRA,
                WICBitmapDitherTypeNone,
                None,
                0.0,
                WICBitmapPaletteTypeCustom,
            )
            .ok()?;
        }
        let stride = target_px * 4;
        let mut bgra = vec![0u8; (stride * target_px) as usize];
        conv.CopyPixels(std::ptr::null(), stride, &mut bgra).ok()?;
        // Reject completely transparent bitmaps so fallback sources get a chance.
        if !bgra.chunks_exact(4).any(|p| p[3] > 8) {
            return None;
        }
        Some(DecodedIcon {
            width: target_px,
            height: target_px,
            bgra,
        })
    }
}

fn decode_hicon_pixels(
    wic: &IWICImagingFactory,
    hicon: HICON,
    target_px: u32,
) -> Option<DecodedIcon> {
    unsafe {
        let wic_bmp = wic.CreateBitmapFromHICON(hicon).ok()?;
        let mut bw = 0u32;
        let mut bh = 0u32;
        wic_bmp.GetSize(&mut bw, &mut bh).ok()?;
        if bw == 0 || bh == 0 {
            return None;
        }
        let (out_w, out_h) = if bw > target_px || bh > target_px {
            (target_px, target_px)
        } else {
            (bw, bh)
        };
        let conv = wic.CreateFormatConverter().ok()?;
        if out_w != bw || out_h != bh {
            let scaler = wic.CreateBitmapScaler().ok()?;
            scaler
                .Initialize(&wic_bmp, out_w, out_h, WICBitmapInterpolationModeFant)
                .ok()?;
            conv.Initialize(
                &scaler,
                &GUID_WICPixelFormat32bppPBGRA,
                WICBitmapDitherTypeNone,
                None,
                0.0,
                WICBitmapPaletteTypeCustom,
            )
            .ok()?;
        } else {
            conv.Initialize(
                &wic_bmp,
                &GUID_WICPixelFormat32bppPBGRA,
                WICBitmapDitherTypeNone,
                None,
                0.0,
                WICBitmapPaletteTypeCustom,
            )
            .ok()?;
        }
        let stride = out_w * 4;
        let mut bgra = vec![0u8; (stride * out_h) as usize];
        conv.CopyPixels(std::ptr::null(), stride, &mut bgra).ok()?;
        Some(DecodedIcon {
            width: out_w,
            height: out_h,
            bgra,
        })
    }
}

fn resolve_lnk_icon_candidates(lnk_path: &str) -> Vec<(String, i32)> {
    let mut out = Vec::new();
    unsafe {
        let Ok(link): windows::core::Result<IShellLinkW> =
            CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)
        else {
            return out;
        };
        let Ok(pf): windows::core::Result<IPersistFile> = link.cast() else {
            return out;
        };
        let wide = HSTRING::from(lnk_path);
        if pf.Load(PCWSTR(wide.as_ptr()), STGM_READ).is_err() {
            return out;
        }

        let mut icon_buf = [0u16; 520];
        let mut icon_idx = 0i32;
        if link.GetIconLocation(&mut icon_buf, &mut icon_idx).is_ok() {
            let len = icon_buf.iter().position(|&c| c == 0).unwrap_or(icon_buf.len());
            if len > 0 {
                let s = String::from_utf16_lossy(&icon_buf[..len]);
                let expanded = normalize_win_path(&expand_env_vars(&s));
                if !expanded.is_empty() && std::path::Path::new(&expanded).exists() {
                    out.push((expanded, icon_idx));
                }
            }
        }

        let mut target_buf = [0u16; 520];
        if link.GetPath(&mut target_buf, std::ptr::null_mut(), SLGP_RAWPATH.0 as u32).is_ok() {
            let len = target_buf.iter().position(|&c| c == 0).unwrap_or(target_buf.len());
            if len > 0 {
                let s = String::from_utf16_lossy(&target_buf[..len]);
                let expanded = normalize_win_path(&expand_env_vars(&s));
                if !expanded.is_empty()
                    && std::path::Path::new(&expanded).exists()
                    && !out.iter().any(|(p, _)| p.eq_ignore_ascii_case(&expanded))
                {
                    out.push((expanded, 0));
                }
            }
        }
    }
    out
}

fn expand_env_vars(s: &str) -> String {
    let mut out = s.to_string();
    for var in ["APPDATA", "LOCALAPPDATA", "PROGRAMFILES", "PROGRAMFILES(X86)", "WINDIR", "USERPROFILE", "SYSTEMROOT"] {
        let token = format!("%{var}%");
        if out.to_ascii_uppercase().contains(&token)
            && let Ok(val) = std::env::var(var)
        {
            let lower_out = out.to_ascii_uppercase();
            if let Some(pos) = lower_out.find(&token) {
                out.replace_range(pos..pos + token.len(), &val);
            }
        }
    }
    out
}

fn decode_shell_item_pixels(
    wic: &IWICImagingFactory,
    path: &str,
    target_px: u32,
    flags: windows::Win32::UI::Shell::SIIGBF,
) -> Option<DecodedIcon> {
    unsafe {
        let wide = HSTRING::from(path);
        let factory: IShellItemImageFactory =
            SHCreateItemFromParsingName(PCWSTR(wide.as_ptr()), None).ok()?;
        let sz = SIZE {
            cx: target_px as i32,
            cy: target_px as i32,
        };
        let hbmp = factory.GetImage(sz, flags).ok()?;
        if hbmp.is_invalid() {
            return None;
        }
        let wic_res = wic.CreateBitmapFromHBITMAP(hbmp, HPALETTE::default(), WICBitmapUseAlpha);
        let _ = DeleteObject(HGDIOBJ(hbmp.0));
        let wic_bmp = wic_res.ok()?;
        let src: IWICBitmapSource = wic_bmp.cast().ok()?;
        scale_wic_source_to_pbgra(wic, &src, target_px)
    }
}

unsafe fn make_font(
    dwrite: &IDWriteFactory,
    size: f32,
    weight: windows::Win32::Graphics::DirectWrite::DWRITE_FONT_WEIGHT,
) -> windows::core::Result<IDWriteTextFormat> {
    let fmt = unsafe {
        dwrite.CreateTextFormat(
            windows::core::w!("Segoe UI"),
            None,
            weight,
            DWRITE_FONT_STYLE_NORMAL,
            DWRITE_FONT_STRETCH_NORMAL,
            size,
            windows::core::w!(""),
        )?
    };
    unsafe {
        let _ = fmt.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
        let _ = fmt.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
        let trimming = DWRITE_TRIMMING {
            granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER,
            delimiter: 0,
            delimiterCount: 0,
        };
        if let Ok(ellipsis) = dwrite.CreateEllipsisTrimmingSign(&fmt) {
            let _ = fmt.SetTrimming(&trimming, &ellipsis);
        } else {
            let _ = fmt.SetTrimming(&trimming, None);
        }
    }
    Ok(fmt)
}

#[allow(dead_code)]
pub fn set_top_align(fmt: &IDWriteTextFormat) {
    unsafe {
        let _ = fmt.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_NEAR);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::TaskbarStyleMode;

    #[test]
    fn adaptive_liquid_glass_palette_flips_ink_for_bright_vs_dark_backdrop() {
        let cfg = Config {
            taskbar_style: TaskbarStyleMode::LiquidGlass,
            ..Config::default()
        };
        let bright = ThemePalette::for_backdrop(&cfg, 220.0);
        let dark = ThemePalette::for_backdrop(&cfg, 35.0);
        assert!(bright.text.r < 0.2 && bright.text.g < 0.2, "bright glass needs dark ink");
        assert!(dark.text.r > 0.9 && dark.text.g > 0.9, "dark glass needs bright ink");
    }

    #[test]
    fn normalize_win_path_converts_forward_slashes_preserving_shell_uris() {
        assert_eq!(
            normalize_win_path("E:/telegram_soft/tdata/AyuGram-default.ico"),
            r"E:\telegram_soft\tdata\AyuGram-default.ico"
        );
        assert_eq!(
            normalize_win_path("shell:AppsFolder\\Microsoft.WindowsCalculator_8wekyb3d8bbwe!App"),
            "shell:AppsFolder\\Microsoft.WindowsCalculator_8wekyb3d8bbwe!App"
        );
    }

    #[test]
    fn icon_loader_flushes_incrementally_by_count_or_time() {
        assert!(!should_flush_icon_batch(0, Duration::from_millis(100)));
        assert!(!should_flush_icon_batch(3, Duration::from_millis(10)));
        assert!(should_flush_icon_batch(4, Duration::from_millis(1)));
        assert!(should_flush_icon_batch(1, Duration::from_millis(40)));
    }

    #[test]
    fn decode_file_icon_pixels_decodes_system_exe_and_existing_start_links() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        }
        let wic: IWICImagingFactory = unsafe {
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)
                .expect("WIC factory")
        };

        let notepad = std::env::var("WINDIR")
            .map(|w| format!(r"{w}\System32\notepad.exe"))
            .unwrap_or_else(|_| r"C:\Windows\System32\notepad.exe".to_string());
        let decoded = decode_file_icon_pixels(&wic, &notepad, 34)
            .expect("notepad.exe icon must decode");
        assert!(decoded.width > 0 && decoded.height > 0);
        assert!(decoded.bgra.chunks_exact(4).any(|p| p[3] > 8));

        if let Ok(appdata) = std::env::var("APPDATA") {
            let programs = format!(r"{appdata}\Microsoft\Windows\Start Menu\Programs");
            for name in ["AyuGram.lnk", "T3 Code (Nightly).lnk", "Tor Browser.lnk"] {
                let p = format!(r"{programs}\{name}");
                if std::path::Path::new(&p).exists() {
                    let icon = decode_file_icon_pixels(&wic, &p, 34)
                        .unwrap_or_else(|| panic!("{name} icon must decode cleanly"));
                    assert!(icon.bgra.chunks_exact(4).any(|px| px[3] > 8));
                }
            }
        }

        unsafe {
            CoUninitialize();
        }
    }
}
