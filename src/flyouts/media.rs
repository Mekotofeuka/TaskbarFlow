//! Compact Windows GSMTC media mini-player for the Volume flyout.
//!
//! Lifecycle contract:
//! - Zero background threads, zero WinRT subscriptions, and zero CPU/RAM overhead when the
//!   Volume flyout is closed or `media_controls_enabled = false`.
//! - Starts a dedicated MTA worker thread only while the Volume flyout is open, and unregisters
//!   all WinRT event handlers cleanly on `Drop`.
//! - All cross-process WinRT async calls are bounded by a timeout so a hung browser tab never
//!   stalls either the worker or the UI thread.

use crate::flyout_canvas::{FlyoutRenderer, FontKind, RgbaF, TextAlign, ThemePalette};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use windows::Foundation::TypedEventHandler;
use windows_future::{AsyncOperationCompletedHandler, AsyncStatus, IAsyncOperation};
use windows::Media::Control::{
    GlobalSystemMediaTransportControlsSession as Session,
    GlobalSystemMediaTransportControlsSessionManager as Manager,
    GlobalSystemMediaTransportControlsSessionPlaybackControls as Controls,
    GlobalSystemMediaTransportControlsSessionPlaybackStatus as Status,
};
use windows::Storage::Streams::{DataReader, IRandomAccessStreamReference};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_WICPixelFormat32bppPBGRA, IWICBitmapSource, IWICImagingFactory,
    WICBitmapDitherTypeNone, WICBitmapInterpolationModeFant, WICBitmapPaletteTypeCustom,
    WICDecodeMetadataCacheOnLoad, WICRect,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;
use windows::core::Interface;

pub const MEDIA_STRIP_H: f32 = 66.0;

const ART_PX: u32 = 88;
const MAX_ART_BYTES: u32 = 8 * 1024 * 1024;
const BURST_DEBOUNCE: Duration = Duration::from_millis(90);
const ART_RETRY_DELAY: Duration = Duration::from_millis(1500);
const ASYNC_TIMEOUT: Duration = Duration::from_millis(450);
const MANAGER_TIMEOUT: Duration = Duration::from_millis(1200);

const INITIAL_WAIT: Duration = Duration::from_millis(45);
const LAST_MEDIA_TTL: Duration = Duration::from_secs(20);

type CachedMediaSlot = Option<(Instant, Option<MediaSnapshot>)>;

static NEXT_ART_ID: AtomicU64 = AtomicU64::new(1);
static LAST_MEDIA: OnceLock<Mutex<CachedMediaSlot>> = OnceLock::new();

#[derive(Debug)]
pub struct MediaArtwork {
    pub id: u64,
    pub size: u32,
    pub pbgra: Vec<u8>,
}

#[derive(Clone, Debug)]
pub struct MediaSnapshot {
    pub title: String,
    pub artist: String,
    pub app: String,
    pub playing: bool,
    pub can_previous: bool,
    pub can_next: bool,
    pub can_toggle: bool,
    pub source_index: usize,
    pub source_count: usize,
    pub artwork: Option<Arc<MediaArtwork>>,
}

impl PartialEq for MediaSnapshot {
    fn eq(&self, other: &Self) -> bool {
        self.title == other.title
            && self.artist == other.artist
            && self.app == other.app
            && self.playing == other.playing
            && self.can_previous == other.can_previous
            && self.can_next == other.can_next
            && self.can_toggle == other.can_toggle
            && self.source_index == other.source_index
            && self.source_count == other.source_count
            && self.artwork.as_ref().map(|a| a.id) == other.artwork.as_ref().map(|a| a.id)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaTransport {
    Previous,
    PlayPause,
    Next,
    NextSource,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PauseOutcome {
    pub playing_found: usize,
    pub paused_ok: usize,
}

enum WorkerMsg {
    Read,
    Transport(MediaTransport),
    Quit,
}

struct SharedMedia {
    snapshot: Mutex<Option<MediaSnapshot>>,
    generation: AtomicU64,
    first_done: Mutex<bool>,
    first_cv: Condvar,
}

pub struct MediaWatcher {
    tx: Sender<WorkerMsg>,
    shared: Arc<SharedMedia>,
    last_seen_gen: u64,
    cached: Option<MediaSnapshot>,
    handle: Option<JoinHandle<()>>,
}

impl MediaWatcher {
    pub fn start(notify_hwnd: HWND, notify_msg: u32) -> Self {
        let (tx, rx) = mpsc::channel::<WorkerMsg>();
        let warm = LAST_MEDIA
            .get_or_init(|| Mutex::new(None))
            .lock()
            .ok()
            .and_then(|g| {
                g.as_ref()
                    .filter(|(at, _)| at.elapsed() < LAST_MEDIA_TTL)
                    .map(|(_, s)| s.clone())
            });
        let had_warm = warm.is_some();
        let initial_cached = warm.flatten();
        let shared = Arc::new(SharedMedia {
            snapshot: Mutex::new(initial_cached.clone()),
            generation: AtomicU64::new(0),
            first_done: Mutex::new(false),
            first_cv: Condvar::new(),
        });
        let worker_shared = Arc::clone(&shared);
        let wake = tx.clone();
        let hwnd_raw = notify_hwnd.0 as isize;

        let handle = thread::Builder::new()
            .name("tf-media".into())
            .spawn(move || {
                run_media_worker(rx, wake, worker_shared, hwnd_raw, notify_msg);
            })
            .ok();

        let mut watcher = Self {
            tx,
            shared,
            last_seen_gen: 0,
            cached: initial_cached,
            handle,
        };
        // On cold open, wait briefly (<=45 ms) so the Volume flyout renders at final height
        // in frame 0 without the media strip popping in mid-animation.
        if !had_warm && watcher.handle.is_some() {
            if let Ok(done) = watcher.shared.first_done.lock() {
                if !*done {
                    let _ = watcher.shared.first_cv.wait_timeout(done, INITIAL_WAIT);
                } else {
                    drop(done);
                }
            }
            let _ = watcher.sync();
        }
        watcher
    }

    /// Pulls any fresh snapshot published by the background worker without blocking.
    /// Returns `true` when the displayed media state changed.
    pub fn sync(&mut self) -> bool {
        let g = self.shared.generation.load(Ordering::Acquire);
        if g == self.last_seen_gen {
            return false;
        }
        self.last_seen_gen = g;
        let next = self.shared.snapshot.lock().ok().and_then(|s| s.clone());
        let changed = self.cached != next;
        self.cached = next;
        changed
    }

    pub fn current(&self) -> Option<&MediaSnapshot> {
        self.cached.as_ref()
    }

    pub fn send(&mut self, cmd: MediaTransport) {
        if cmd == MediaTransport::PlayPause
            && let Some(ref mut cur) = self.cached
        {
            cur.playing = !cur.playing;
        }
        let _ = self.tx.send(WorkerMsg::Transport(cmd));
    }
}

impl Drop for MediaWatcher {
    fn drop(&mut self) {
        let _ = self.tx.send(WorkerMsg::Quit);
        // Never block UI close waiting for a stuck WinRT call; the worker exits as soon as it wakes.
        let _ = self.handle.take();
    }
}

/// Pauses only sessions that are currently `Playing` (never toggles paused players on).
/// Safe to invoke from a background thread; every WinRT call has a strict timeout.
pub fn pause_all_playing_sessions() -> PauseOutcome {
    struct MtaGuard(bool);
    impl Drop for MtaGuard {
        fn drop(&mut self) {
            if self.0 {
                unsafe { CoUninitialize() };
            }
        }
    }
    let init_ok = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() };
    let _guard = MtaGuard(init_ok);

    let Some(mgr) = request_manager() else {
        return PauseOutcome::default();
    };
    let Ok(list) = mgr.GetSessions() else {
        return PauseOutcome::default();
    };
    let count = list.Size().unwrap_or(0);
    let mut out = PauseOutcome::default();
    for i in 0..count {
        let Ok(s) = list.GetAt(i) else { continue };
        if session_status(&s) != Some(Status::Playing) {
            continue;
        }
        out.playing_found += 1;
        if let Ok(op) = s.TryPauseAsync()
            && wait_async_timeout(&op, ASYNC_TIMEOUT).unwrap_or(false)
        {
            out.paused_ok += 1;
        }
    }
    out
}

fn wait_async_timeout<T: windows::core::RuntimeType + 'static>(
    op: &IAsyncOperation<T>,
    timeout: Duration,
) -> Option<T> {
    if op.Status().ok() == Some(AsyncStatus::Completed) {
        return op.GetResults().ok();
    }
    let pair = Arc::new((Mutex::new(false), Condvar::new()));
    let pair_cb = Arc::clone(&pair);
    let handler = AsyncOperationCompletedHandler::new(move |_, _| {
        let (lock, cvar) = &*pair_cb;
        if let Ok(mut done) = lock.lock() {
            *done = true;
            cvar.notify_one();
        }
        Ok(())
    });
    if op.SetCompleted(&handler).is_err() {
        return None;
    }
    let (lock, cvar) = &*pair;
    let deadline = Instant::now() + timeout;
    let mut done = lock.lock().ok()?;
    while !*done {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            let _ = op.Cancel();
            return None;
        }
        let (g, res) = cvar.wait_timeout(done, rem).ok()?;
        done = g;
        if res.timed_out() && !*done {
            let _ = op.Cancel();
            return None;
        }
    }
    if op.Status().ok() == Some(AsyncStatus::Completed) {
        op.GetResults().ok()
    } else {
        None
    }
}

fn request_manager() -> Option<Manager> {
    let op = Manager::RequestAsync().ok()?;
    wait_async_timeout(&op, MANAGER_TIMEOUT)
}

fn session_status(s: &Session) -> Option<Status> {
    s.GetPlaybackInfo().ok().and_then(|i| i.PlaybackStatus().ok())
}

fn session_aumid(s: &Session) -> String {
    s.SourceAppUserModelId()
        .map(|id| id.to_string())
        .unwrap_or_default()
}

fn session_timeline_ms(s: &Session) -> (i64, i64, Option<i64>) {
    let Ok(t) = s.GetTimelineProperties() else {
        return (0, 0, None);
    };
    let updated = t
        .LastUpdatedTime()
        .ok()
        .map(|d| d.UniversalTime)
        .filter(|&u| u > 0);
    let (Ok(start), Ok(end), Ok(pos)) = (t.StartTime(), t.EndTime(), t.Position()) else {
        return (0, 0, updated);
    };
    let span = end.Duration.saturating_sub(start.Duration).max(0);
    let rel = pos.Duration.saturating_sub(start.Duration).clamp(0, span);
    (rel / 10_000, span / 10_000, updated)
}

fn live_status(status: Option<Status>) -> bool {
    !matches!(status, None | Some(Status::Closed) | Some(Status::Stopped))
}

fn track_ended(playing: bool, pos_ms: i64, len_ms: i64) -> bool {
    !playing && len_ms > 0 && pos_ms >= len_ms.saturating_sub(500)
}

fn is_usable_session(s: &Session) -> bool {
    let st = session_status(s);
    if !live_status(st) {
        return false;
    }
    let playing = st == Some(Status::Playing);
    if playing {
        return true;
    }
    let (pos, len, _) = session_timeline_ms(s);
    !track_ended(false, pos, len)
}

type ArtKey = (String, String, String);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ArtNext {
    Done,
    RetryLater,
}

#[derive(Default)]
struct ArtState {
    key: Option<ArtKey>,
    art: Option<Arc<MediaArtwork>>,
    fresh: bool,
    misses: u8,
}

impl ArtState {
    fn picture(&self) -> Option<Arc<MediaArtwork>> {
        self.art.clone()
    }

    fn needs_decode(&self, key: &ArtKey) -> bool {
        self.key.as_ref() != Some(key) || !self.fresh
    }

    fn clear(&mut self) {
        self.key = None;
        self.art = None;
        self.fresh = false;
        self.misses = 0;
    }

    fn offer(&mut self, key: ArtKey, decoded: Option<(Vec<u8>, u32)>) -> ArtNext {
        let same_app = self.key.as_ref().is_some_and(|k| k.0 == key.0);
        if self.key.as_ref() != Some(&key) {
            self.misses = 0;
        }
        self.key = Some(key);
        match decoded {
            Some((pbgra, size)) => {
                let id = NEXT_ART_ID.fetch_add(1, Ordering::Relaxed);
                self.art = Some(Arc::new(MediaArtwork { id, size, pbgra }));
                self.fresh = true;
                self.misses = 0;
                ArtNext::Done
            }
            None => {
                self.fresh = false;
                self.misses = self.misses.saturating_add(1);
                if same_app && self.art.is_some() && self.misses < 2 {
                    ArtNext::RetryLater
                } else {
                    self.art = None;
                    ArtNext::Done
                }
            }
        }
    }
}

struct MediaReader {
    wake: Sender<WorkerMsg>,
    wic: Option<IWICImagingFactory>,
    attached: Option<(Session, String, i64, i64)>,
    picked_aumid: Option<String>,
    art: ArtState,
}

impl MediaReader {
    fn new(wake: Sender<WorkerMsg>) -> Self {
        let wic = unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_ALL).ok() };
        Self {
            wake,
            wic,
            attached: None,
            picked_aumid: None,
            art: ArtState::default(),
        }
    }

    fn usable_sessions(mgr: &Manager) -> Vec<Session> {
        let Ok(list) = mgr.GetSessions() else {
            return Vec::new();
        };
        let mut rows: Vec<(Session, bool, Option<i64>)> = Vec::new();
        for i in 0..list.Size().unwrap_or(0) {
            let Ok(s) = list.GetAt(i) else { continue };
            if !is_usable_session(&s) {
                continue;
            }
            let playing = session_status(&s) == Some(Status::Playing);
            let (_, _, updated) = session_timeline_ms(&s);
            rows.push((s, playing, updated));
        }
        // Playing sessions first, then newest timeline update first.
        rows.sort_by(|a, b| {
            b.1.cmp(&a.1).then_with(|| match (a.2, b.2) {
                (Some(x), Some(y)) => y.cmp(&x),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => std::cmp::Ordering::Equal,
            })
        });
        rows.into_iter().map(|(s, _, _)| s).collect()
    }

    fn next_source(&mut self, mgr: &Manager) {
        let all = Self::usable_sessions(mgr);
        if all.len() <= 1 {
            self.picked_aumid = None;
            return;
        }
        let cur_idx = self
            .attached
            .as_ref()
            .and_then(|(s, ..)| all.iter().position(|x| x == s));
        let next_idx = cur_idx.map_or(0, |i| (i + 1) % all.len());
        self.picked_aumid = all.get(next_idx).map(session_aumid);
    }

    fn read(&mut self, mgr: &Manager) -> Option<MediaSnapshot> {
        let all = Self::usable_sessions(mgr);
        if all.is_empty() {
            self.detach();
            self.picked_aumid = None;
            self.art.clear();
            return None;
        }

        let picked = self
            .picked_aumid
            .as_ref()
            .and_then(|want| all.iter().find(|s| session_aumid(s) == *want).cloned());
        if picked.is_none() {
            self.picked_aumid = None;
        }

        let current_sys = mgr
            .GetCurrentSession()
            .ok()
            .filter(|s| all.iter().any(|x| x == s));

        let session = picked
            .or_else(|| {
                current_sys
                    .as_ref()
                    .filter(|s| session_status(s) == Some(Status::Playing))
                    .cloned()
            })
            .or_else(|| {
                all.iter()
                    .find(|s| session_status(s) == Some(Status::Playing))
                    .cloned()
            })
            .or(current_sys)
            .unwrap_or_else(|| all[0].clone());

        let source_count = all.len();
        let source_index = all.iter().position(|x| *x == session).unwrap_or(0);
        let aumid = session_aumid(&session);

        if self.attached.as_ref().is_none_or(|(s, ..)| *s != session) {
            self.detach();
            let wake1 = self.wake.clone();
            let t1 = session
                .PlaybackInfoChanged(&TypedEventHandler::new(move |_, _| {
                    let _ = wake1.send(WorkerMsg::Read);
                    Ok(())
                }))
                .unwrap_or(0);
            let wake2 = self.wake.clone();
            let t2 = session
                .MediaPropertiesChanged(&TypedEventHandler::new(move |_, _| {
                    let _ = wake2.send(WorkerMsg::Read);
                    Ok(())
                }))
                .unwrap_or(0);
            self.attached = Some((session.clone(), aumid.clone(), t1, t2));
        }

        let app = friendly_app_name(&aumid);
        let (playing, can_previous, can_next, can_toggle) = match session.GetPlaybackInfo() {
            Ok(info) => {
                let c = info.Controls().ok();
                let flag = |f: fn(&Controls) -> windows::core::Result<bool>| {
                    c.as_ref().and_then(|x| f(x).ok()).unwrap_or(false)
                };
                (
                    info.PlaybackStatus().ok() == Some(Status::Playing),
                    flag(|x| x.IsPreviousEnabled()),
                    flag(|x| x.IsNextEnabled()),
                    flag(|x| x.IsPlayPauseToggleEnabled())
                        || flag(|x| x.IsPlayEnabled())
                        || flag(|x| x.IsPauseEnabled()),
                )
            }
            Err(_) => (false, false, false, false),
        };

        let mut title = String::new();
        let mut artist = String::new();
        if let Ok(op) = session.TryGetMediaPropertiesAsync()
            && let Some(props) = wait_async_timeout(&op, ASYNC_TIMEOUT)
        {
            title = props.Title().map(|s| s.to_string()).unwrap_or_default();
            artist = props.Artist().map(|s| s.to_string()).unwrap_or_default();
            let key = (app.clone(), title.clone(), artist.clone());
            if self.art.needs_decode(&key) {
                let decoded = props
                    .Thumbnail()
                    .ok()
                    .and_then(|r| read_thumbnail_bytes(&r))
                    .and_then(|bytes| {
                        self.wic
                            .as_ref()
                            .and_then(|w| decode_square_artwork_wic(w, &bytes, ART_PX))
                    });
                if self.art.offer(key, decoded) == ArtNext::RetryLater {
                    let wake = self.wake.clone();
                    let _ = thread::Builder::new().name("tf-art-retry".into()).spawn(move || {
                        thread::sleep(ART_RETRY_DELAY);
                        let _ = wake.send(WorkerMsg::Read);
                    });
                }
            }
        }

        // Hide ghost sessions that have neither a title nor active playback.
        if title.trim().is_empty() && artist.trim().is_empty() && !playing {
            return None;
        }

        Some(MediaSnapshot {
            title,
            artist,
            app,
            playing,
            can_previous,
            can_next,
            can_toggle,
            source_index,
            source_count,
            artwork: self.art.picture(),
        })
    }

    fn send_transport(&self, cmd: MediaTransport) {
        let Some((ref s, ..)) = self.attached else {
            return;
        };
        let op = match cmd {
            MediaTransport::Previous => s.TrySkipPreviousAsync(),
            MediaTransport::PlayPause => s.TryTogglePlayPauseAsync(),
            MediaTransport::Next => s.TrySkipNextAsync(),
            MediaTransport::NextSource => return,
        };
        if let Ok(op) = op {
            let _ = wait_async_timeout(&op, ASYNC_TIMEOUT);
        }
    }

    fn detach(&mut self) {
        if let Some((s, _, t1, t2)) = self.attached.take() {
            if t1 != 0 {
                let _ = s.RemovePlaybackInfoChanged(t1);
            }
            if t2 != 0 {
                let _ = s.RemoveMediaPropertiesChanged(t2);
            }
        }
    }
}

fn run_media_worker(
    rx: mpsc::Receiver<WorkerMsg>,
    wake: Sender<WorkerMsg>,
    shared: Arc<SharedMedia>,
    hwnd_raw: isize,
    notify_msg: u32,
) {
    let init_ok = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() };
    let Some(mgr) = request_manager() else {
        if let Ok(mut d) = shared.first_done.lock() {
            *d = true;
            shared.first_cv.notify_all();
        }
        if init_ok {
            unsafe { CoUninitialize() };
        }
        return;
    };

    let wake_s = wake.clone();
    let t_sessions = mgr
        .SessionsChanged(&TypedEventHandler::new(move |_, _| {
            let _ = wake_s.send(WorkerMsg::Read);
            Ok(())
        }))
        .ok();
    let wake_c = wake.clone();
    let t_current = mgr
        .CurrentSessionChanged(&TypedEventHandler::new(move |_, _| {
            let _ = wake_c.send(WorkerMsg::Read);
            Ok(())
        }))
        .ok();

    let mut reader = MediaReader::new(wake);
    let mut last: Option<MediaSnapshot> = None;

    let publish = |next: Option<MediaSnapshot>, last: &mut Option<MediaSnapshot>, notify_ui: bool| {
        if let Ok(mut cache) = LAST_MEDIA.get_or_init(|| Mutex::new(None)).lock() {
            *cache = Some((Instant::now(), next.clone()));
        }
        if *last != next {
            *last = next.clone();
            if let Ok(mut g) = shared.snapshot.lock() {
                *g = next;
            }
            shared.generation.fetch_add(1, Ordering::AcqRel);
            if notify_ui && hwnd_raw != 0 && notify_msg != 0 {
                unsafe {
                    let _ = PostMessageW(
                        Some(HWND(hwnd_raw as *mut std::ffi::c_void)),
                        notify_msg,
                        WPARAM(0),
                        LPARAM(0),
                    );
                }
            }
        }
    };

    let initial_snap = reader.read(&mgr);
    publish(initial_snap, &mut last, true);
    if let Ok(mut d) = shared.first_done.lock() {
        *d = true;
        shared.first_cv.notify_all();
    }

    'outer: while let Ok(msg) = rx.recv() {
        match msg {
            WorkerMsg::Quit => break,
            WorkerMsg::Transport(MediaTransport::NextSource) => {
                reader.next_source(&mgr);
            }
            WorkerMsg::Transport(cmd) => {
                reader.send_transport(cmd);
            }
            WorkerMsg::Read => {}
        }

        // Coalesce burst WinRT notifications within 90 ms before reading metadata/artwork.
        loop {
            match rx.recv_timeout(BURST_DEBOUNCE) {
                Ok(WorkerMsg::Quit) => break 'outer,
                Ok(WorkerMsg::Transport(MediaTransport::NextSource)) => reader.next_source(&mgr),
                Ok(WorkerMsg::Transport(cmd)) => reader.send_transport(cmd),
                Ok(WorkerMsg::Read) => continue,
                Err(_) => break,
            }
        }
        publish(reader.read(&mgr), &mut last, true);
    }

    reader.detach();
    if let Some(t) = t_sessions {
        let _ = mgr.RemoveSessionsChanged(t);
    }
    if let Some(t) = t_current {
        let _ = mgr.RemoveCurrentSessionChanged(t);
    }
    if init_ok {
        unsafe { CoUninitialize() };
    }
}

fn read_thumbnail_bytes(stream_ref: &IRandomAccessStreamReference) -> Option<Vec<u8>> {
    let op = stream_ref.OpenReadAsync().ok()?;
    let stream = wait_async_timeout(&op, ASYNC_TIMEOUT)?;
    let size = u32::try_from(stream.Size().ok()?)
        .ok()
        .filter(|&n| n > 0 && n <= MAX_ART_BYTES)?;
    let input = stream.GetInputStreamAt(0).ok()?;
    let reader = DataReader::CreateDataReader(&input).ok()?;
    let load_op = reader.LoadAsync(size).ok()?;
    let _ = wait_async_timeout(&load_op, ASYNC_TIMEOUT)?;
    let mut buf = vec![0u8; size as usize];
    reader.ReadBytes(&mut buf).ok()?;
    Some(buf)
}

/// Decodes arbitrary JPEG/PNG/BMP artwork bytes via Windows Imaging Component (WIC)
/// into a center-cropped square premultiplied BGRA bitmap (`target_px` x `target_px`).
fn decode_square_artwork_wic(
    wic: &IWICImagingFactory,
    bytes: &[u8],
    target_px: u32,
) -> Option<(Vec<u8>, u32)> {
    if bytes.is_empty() || target_px == 0 {
        return None;
    }
    unsafe {
        let stream = wic.CreateStream().ok()?;
        stream.InitializeFromMemory(bytes).ok()?;
        let decoder = wic
            .CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnLoad)
            .ok()?;
        let frame = decoder.GetFrame(0).ok()?;
        let mut bw = 0u32;
        let mut bh = 0u32;
        frame.GetSize(&mut bw, &mut bh).ok()?;
        if bw == 0 || bh == 0 {
            return None;
        }
        let side = bw.min(bh);
        let crop_x = ((bw - side) / 2) as i32;
        let crop_y = ((bh - side) / 2) as i32;

        let cropped: IWICBitmapSource = if bw != bh {
            let clipper = wic.CreateBitmapClipper().ok()?;
            let rc = WICRect {
                X: crop_x,
                Y: crop_y,
                Width: side as i32,
                Height: side as i32,
            };
            clipper.Initialize(&frame, &rc).ok()?;
            clipper.cast().ok()?
        } else {
            frame.cast().ok()?
        };

        let scaler = wic.CreateBitmapScaler().ok()?;
        scaler
            .Initialize(
                &cropped,
                target_px,
                target_px,
                WICBitmapInterpolationModeFant,
            )
            .ok()?;

        let conv = wic.CreateFormatConverter().ok()?;
        conv.Initialize(
            &scaler,
            &GUID_WICPixelFormat32bppPBGRA,
            WICBitmapDitherTypeNone,
            None,
            0.0,
            WICBitmapPaletteTypeCustom,
        )
        .ok()?;

        let stride = target_px * 4;
        let mut pbgra = vec![0u8; (stride * target_px) as usize];
        conv.CopyPixels(std::ptr::null(), stride, &mut pbgra).ok()?;
        Some((pbgra, target_px))
    }
}

/// Converts a Windows SMTC `SourceAppUserModelId` into a clean short app name:
/// - `"Spotify.exe"` -> `"Spotify"`
/// - `"SpotifyAB.SpotifyMusic_zpdnekdrzrea0!Spotify"` -> `"Spotify"`
/// - `"Brave.ODQUBGWLU5WZHLISXDL6WY7HUM"` -> `"Brave"`
/// - `"308046B0AF4A39CB"` (Firefox install hash) -> `""`
pub fn friendly_app_name(aumid: &str) -> String {
    let s = aumid.trim();
    if s.is_empty() || is_install_hash(s) {
        return String::new();
    }
    let tail = s.rsplit_once('!').map_or(s, |(_, app)| app);
    let tail = tail.rsplit(['\\', '/']).next().unwrap_or(tail);
    let lower = tail.to_ascii_lowercase();
    let tail = if lower.ends_with(".exe") {
        &tail[..tail.len() - 4]
    } else {
        tail
    };
    let tail = if s.contains('!') {
        tail
    } else {
        tail.split('_').next().unwrap_or(tail)
    };
    let tail = tail
        .rsplit_once('.')
        .filter(|(name, hash)| !name.is_empty() && is_chromium_user_hash(hash))
        .map_or(tail, |(name, _)| name);
    let name = tail.rsplit('.').find(|p| !p.is_empty()).unwrap_or(tail);
    match name.to_ascii_lowercase().as_str() {
        "msedge" => return "Edge".to_string(),
        "chrome" => return "Chrome".to_string(),
        "brave" => return "Brave".to_string(),
        "firefox" => return "Firefox".to_string(),
        "vlc" => return "VLC".to_string(),
        "telegram" => return "Telegram".to_string(),
        "zunemusic" => return "Media Player".to_string(),
        _ => {}
    }
    let mut chars = name.chars();
    match chars.next() {
        Some(c) => c.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

fn is_chromium_user_hash(s: &str) -> bool {
    s.len() == 26
        && s.bytes()
            .all(|b| matches!(b, b'A'..=b'Z' | b'2'..=b'7'))
        && s.bytes().any(|b| b.is_ascii_digit())
}

fn is_install_hash(s: &str) -> bool {
    (12..=16).contains(&s.len())
        && s.bytes().all(|b| b.is_ascii_hexdigit())
        && s.bytes().any(|b| b.is_ascii_digit())
}

#[derive(Debug, Clone, Copy)]
pub struct MediaStripLayout {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub art_x: f32,
    pub art_y: f32,
    pub art_size: f32,
    pub text_x: f32,
    pub text_w: f32,
    pub prev_x: f32,
    pub play_x: f32,
    pub next_x: f32,
    pub btn_y: f32,
    pub btn_size: f32,
    pub source_x: f32,
    pub source_y: f32,
    pub source_w: f32,
    pub source_h: f32,
    pub has_switcher: bool,
}

impl MediaStripLayout {
    pub fn compute(x: f32, y: f32, w: f32, source_count: usize) -> Self {
        let art_size = 46.0;
        let art_x = x + 10.0;
        let art_y = y + (MEDIA_STRIP_H - art_size) * 0.5;
        let btn_size = 26.0;
        let btn_gap = 2.0;
        let controls_w = btn_size * 3.0 + btn_gap * 2.0;
        let prev_x = x + w - controls_w - 8.0;
        let play_x = prev_x + btn_size + btn_gap;
        let next_x = play_x + btn_size + btn_gap;
        let has_switcher = source_count > 1;
        let btn_y = if has_switcher {
            y + 28.0
        } else {
            y + (MEDIA_STRIP_H - btn_size) * 0.5
        };
        let source_w = 34.0;
        let source_h = 16.0;
        let source_x = x + w - source_w - 8.0;
        let source_y = y + 6.0;
        let text_x = art_x + art_size + 10.0;
        let text_w = (prev_x - text_x - 6.0).max(56.0);

        Self {
            x,
            y,
            w,
            art_x,
            art_y,
            art_size,
            text_x,
            text_w,
            prev_x,
            play_x,
            next_x,
            btn_y,
            btn_size,
            source_x,
            source_y,
            source_w,
            source_h,
            has_switcher,
        }
    }

    pub fn hit_test(&self, xf: f32, yf: f32, media: &MediaSnapshot) -> Option<MediaTransport> {
        if self.has_switcher
            && xf >= self.source_x
            && xf <= self.source_x + self.source_w
            && yf >= self.source_y
            && yf <= self.source_y + self.source_h
        {
            return Some(MediaTransport::NextSource);
        }
        if yf >= self.btn_y && yf <= self.btn_y + self.btn_size {
            if media.can_previous && xf >= self.prev_x && xf <= self.prev_x + self.btn_size {
                return Some(MediaTransport::Previous);
            }
            if media.can_toggle && xf >= self.play_x && xf <= self.play_x + self.btn_size {
                return Some(MediaTransport::PlayPause);
            }
            if media.can_next && xf >= self.next_x && xf <= self.next_x + self.btn_size {
                return Some(MediaTransport::Next);
            }
        }
        None
    }
}

/// Renders the compact Liquid Glass media mini-player strip.
/// Returns tooltip `(anchor_x, anchor_y, anchor_w, text)` when hovering a control button.
#[allow(clippy::too_many_arguments)]
pub fn render_media_strip(
    r: &mut FlyoutRenderer,
    media: &MediaSnapshot,
    layout: &MediaStripLayout,
    hover_x: i32,
    hover_y: i32,
    pal: ThemePalette,
    ru: bool,
) -> Option<(f32, f32, f32, String)> {
    r.fill_rounded_rect(layout.x, layout.y, layout.w, MEDIA_STRIP_H, 11.0, pal.card_bg);
    r.stroke_rounded_rect(
        layout.x,
        layout.y,
        layout.w,
        MEDIA_STRIP_H,
        11.0,
        1.0,
        pal.border,
    );

    // Artwork or clean fallback music note tile
    let mut drew_art = false;
    if let Some(ref art) = media.artwork {
        drew_art = r.draw_pbgra_rounded(
            art.id,
            art.size,
            &art.pbgra,
            layout.art_x,
            layout.art_y,
            layout.art_size,
            8.0,
        );
    }
    if !drew_art {
        r.fill_rounded_rect(
            layout.art_x,
            layout.art_y,
            layout.art_size,
            layout.art_size,
            8.0,
            RgbaF::new(pal.accent.r, pal.accent.g, pal.accent.b, 0.16),
        );
        r.stroke_rounded_rect(
            layout.art_x,
            layout.art_y,
            layout.art_size,
            layout.art_size,
            8.0,
            1.0,
            RgbaF::new(pal.accent.r, pal.accent.g, pal.accent.b, 0.30),
        );
        draw_music_note_glyph(
            r,
            layout.art_x + layout.art_size * 0.5,
            layout.art_y + layout.art_size * 0.5,
            pal.accent,
        );
    }

    // Track title + artist/app subtitle
    let title = if !media.title.trim().is_empty() {
        media.title.trim()
    } else if !media.app.is_empty() {
        media.app.as_str()
    } else if ru {
        "Воспроизведение"
    } else {
        "Now playing"
    };
    let subtitle = match (media.artist.trim().is_empty(), media.app.is_empty()) {
        (false, false) => format!("{} · {}", media.artist.trim(), media.app),
        (false, true) => media.artist.trim().to_string(),
        (true, false) => media.app.clone(),
        (true, true) => String::new(),
    };

    if subtitle.is_empty() {
        r.draw_text(
            title,
            layout.text_x,
            layout.y + 20.0,
            layout.text_w,
            24.0,
            FontKind::BodyBold,
            TextAlign::Left,
            pal.text,
        );
    } else {
        r.draw_text(
            title,
            layout.text_x,
            layout.y + 12.0,
            layout.text_w,
            21.0,
            FontKind::BodyBold,
            TextAlign::Left,
            pal.text,
        );
        r.draw_text(
            &subtitle,
            layout.text_x,
            layout.y + 34.0,
            layout.text_w,
            18.0,
            FontKind::Xs,
            TextAlign::Left,
            pal.muted,
        );
    }

    let hx = hover_x as f32;
    let hy = hover_y as f32;
    let mut tooltip: Option<(f32, f32, f32, String)> = None;

    // Multi-player switcher badge (`1/2`)
    if layout.has_switcher {
        let hov = hx >= layout.source_x
            && hx <= layout.source_x + layout.source_w
            && hy >= layout.source_y
            && hy <= layout.source_y + layout.source_h;
        r.fill_rounded_rect(
            layout.source_x,
            layout.source_y,
            layout.source_w,
            layout.source_h,
            6.0,
            if hov { pal.card_hover } else { pal.track_bg },
        );
        let badge = format!("{}/{}", media.source_index + 1, media.source_count);
        r.draw_text(
            &badge,
            layout.source_x,
            layout.source_y,
            layout.source_w,
            layout.source_h,
            FontKind::Xs,
            TextAlign::Center,
            if hov { pal.text } else { pal.muted },
        );
        if hov {
            let tip = if ru {
                format!(
                    "Следующий плеер ({}/{})",
                    media.source_index + 1,
                    media.source_count
                )
            } else {
                format!(
                    "Next player ({}/{})",
                    media.source_index + 1,
                    media.source_count
                )
            };
            tooltip = Some((layout.source_x, layout.source_y, layout.source_w, tip));
        }
    }

    let disabled = RgbaF::new(pal.muted.r, pal.muted.g, pal.muted.b, 0.35);

    // Previous button
    let prev_hov = media.can_previous
        && hx >= layout.prev_x
        && hx <= layout.prev_x + layout.btn_size
        && hy >= layout.btn_y
        && hy <= layout.btn_y + layout.btn_size;
    if prev_hov {
        r.fill_rounded_rect(
            layout.prev_x,
            layout.btn_y,
            layout.btn_size,
            layout.btn_size,
            7.0,
            pal.card_hover,
        );
        tooltip = Some((
            layout.prev_x,
            layout.btn_y,
            layout.btn_size,
            if ru { "Назад" } else { "Previous" }.to_string(),
        ));
    }
    draw_prev_glyph(
        r,
        layout.prev_x + layout.btn_size * 0.5,
        layout.btn_y + layout.btn_size * 0.5,
        if media.can_previous { pal.text } else { disabled },
    );

    // Play / Pause button
    let play_hov = media.can_toggle
        && hx >= layout.play_x
        && hx <= layout.play_x + layout.btn_size
        && hy >= layout.btn_y
        && hy <= layout.btn_y + layout.btn_size;
    let play_bg = if play_hov {
        RgbaF::new(pal.accent.r, pal.accent.g, pal.accent.b, 0.28)
    } else {
        RgbaF::new(pal.accent.r, pal.accent.g, pal.accent.b, 0.14)
    };
    if media.can_toggle {
        r.fill_rounded_rect(
            layout.play_x,
            layout.btn_y,
            layout.btn_size,
            layout.btn_size,
            7.0,
            play_bg,
        );
    }
    if play_hov {
        let tip = if media.playing {
            if ru { "Пауза" } else { "Pause" }
        } else if ru {
            "Воспроизвести"
        } else {
            "Play"
        };
        tooltip = Some((layout.play_x, layout.btn_y, layout.btn_size, tip.to_string()));
    }
    let play_col = if media.can_toggle { pal.text } else { disabled };
    if media.playing {
        draw_pause_glyph(
            r,
            layout.play_x + layout.btn_size * 0.5,
            layout.btn_y + layout.btn_size * 0.5,
            play_col,
        );
    } else {
        draw_play_glyph(
            r,
            layout.play_x + layout.btn_size * 0.5,
            layout.btn_y + layout.btn_size * 0.5,
            play_col,
        );
    }

    // Next button
    let next_hov = media.can_next
        && hx >= layout.next_x
        && hx <= layout.next_x + layout.btn_size
        && hy >= layout.btn_y
        && hy <= layout.btn_y + layout.btn_size;
    if next_hov {
        r.fill_rounded_rect(
            layout.next_x,
            layout.btn_y,
            layout.btn_size,
            layout.btn_size,
            7.0,
            pal.card_hover,
        );
        tooltip = Some((
            layout.next_x,
            layout.btn_y,
            layout.btn_size,
            if ru { "Вперёд" } else { "Next" }.to_string(),
        ));
    }
    draw_next_glyph(
        r,
        layout.next_x + layout.btn_size * 0.5,
        layout.btn_y + layout.btn_size * 0.5,
        if media.can_next { pal.text } else { disabled },
    );

    tooltip
}

fn draw_play_glyph(r: &FlyoutRenderer, cx: f32, cy: f32, color: RgbaF) {
    r.fill_triangle(
        cx - 3.2,
        cy - 5.2,
        cx + 5.0,
        cy,
        cx - 3.2,
        cy + 5.2,
        color,
    );
}

fn draw_pause_glyph(r: &FlyoutRenderer, cx: f32, cy: f32, color: RgbaF) {
    r.fill_rounded_rect(cx - 4.0, cy - 5.0, 2.7, 10.0, 1.0, color);
    r.fill_rounded_rect(cx + 1.3, cy - 5.0, 2.7, 10.0, 1.0, color);
}

fn draw_prev_glyph(r: &FlyoutRenderer, cx: f32, cy: f32, color: RgbaF) {
    r.fill_rounded_rect(cx - 4.8, cy - 4.6, 1.8, 9.2, 0.7, color);
    r.fill_triangle(
        cx + 4.4,
        cy - 4.6,
        cx - 2.4,
        cy,
        cx + 4.4,
        cy + 4.6,
        color,
    );
}

fn draw_next_glyph(r: &FlyoutRenderer, cx: f32, cy: f32, color: RgbaF) {
    r.fill_triangle(
        cx - 4.4,
        cy - 4.6,
        cx + 2.4,
        cy,
        cx - 4.4,
        cy + 4.6,
        color,
    );
    r.fill_rounded_rect(cx + 3.0, cy - 4.6, 1.8, 9.2, 0.7, color);
}

fn draw_music_note_glyph(r: &FlyoutRenderer, cx: f32, cy: f32, color: RgbaF) {
    r.fill_circle(cx - 4.0, cy + 5.5, 3.0, color);
    r.fill_circle(cx + 4.5, cy + 3.8, 3.0, color);
    r.draw_line(cx - 1.4, cy + 5.0, cx - 1.4, cy - 6.2, 1.8, color);
    r.draw_line(cx + 7.1, cy + 3.3, cx + 7.1, cy - 7.8, 1.8, color);
    r.draw_line(cx - 1.8, cy - 6.0, cx + 7.5, cy - 7.7, 2.3, color);
}

#[allow(dead_code)]
fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn friendly_app_name_cleans_paths_uwp_and_browser_hashes() {
        assert_eq!(friendly_app_name("Spotify.exe"), "Spotify");
        assert_eq!(
            friendly_app_name("SpotifyAB.SpotifyMusic_zpdnekdrzrea0!Spotify"),
            "Spotify"
        );
        assert_eq!(
            friendly_app_name("Brave.ODQUBGWLU5WZHLISXDL6WY7HUM"),
            "Brave"
        );
        assert_eq!(friendly_app_name("MSEdge"), "Edge");
        assert_eq!(friendly_app_name(r"C:\Program Files\VideoLAN\VLC\vlc.exe"), "VLC");
        assert_eq!(friendly_app_name("308046B0AF4A39CB"), "");
        assert_eq!(friendly_app_name(""), "");
    }

    #[test]
    fn ended_and_closed_sessions_are_filtered_out() {
        assert!(!live_status(None));
        assert!(!live_status(Some(Status::Closed)));
        assert!(!live_status(Some(Status::Stopped)));
        assert!(live_status(Some(Status::Playing)));
        assert!(live_status(Some(Status::Paused)));

        assert!(track_ended(false, 120_000, 120_000));
        assert!(track_ended(false, 119_700, 120_000));
        assert!(!track_ended(false, 60_000, 120_000));
        assert!(!track_ended(true, 120_000, 120_000));
        assert!(!track_ended(false, 0, 0));
    }

    #[test]
    fn art_state_retries_once_within_same_app_then_drops_stale_cover() {
        let mut art = ArtState::default();
        let k1 = ("Spotify".into(), "Track 1".into(), "Artist".into());
        let k2 = ("Spotify".into(), "Track 2".into(), "Artist".into());
        let k3 = ("Chrome".into(), "Video".into(), "".into());

        assert_eq!(art.offer(k1, Some((vec![1; 4], 1))), ArtNext::Done);
        let id1 = art.picture().unwrap().id;
        assert_eq!(art.offer(k2.clone(), None), ArtNext::RetryLater);
        assert_eq!(art.picture().unwrap().id, id1);
        assert_eq!(art.offer(k2, None), ArtNext::Done);
        assert!(art.picture().is_none());

        assert_eq!(art.offer(k3, Some((vec![2; 4], 1))), ArtNext::Done);
        assert_ne!(art.picture().unwrap().id, id1);
    }
}
