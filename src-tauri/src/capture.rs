//! ScreenCaptureKit engine: enumerates displays / windows, renders thumbnails and
//! records the screen (plus system audio and microphone) straight to a movie file
//! with `SCRecordingOutput`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Mutex, OnceLock};
use std::time::Duration;

use base64::Engine;
use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::{NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{define_class, msg_send, AllocAnyThread, DefinedClass};
use objc2_app_kit::{NSBitmapImageFileType, NSBitmapImageRep};
use objc2_av_foundation::{
    AVFileTypeMPEG4, AVFileTypeQuickTimeMovie, AVVideoCodecTypeH264, AVVideoCodecTypeHEVC,
};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_core_graphics::{CGDisplayIsBuiltin, CGImage, CGMainDisplayID};
use objc2_core_media::{CMSampleBuffer, CMTime};
use objc2_foundation::{NSArray, NSDictionary, NSError, NSString, NSURL};
use objc2_screen_capture_kit::*;
use serde::{Deserialize, Serialize};

/// Wrapper that lets us move Objective-C objects across threads. All objects we
/// wrap are documented by Apple as thread-safe for the way we use them.
pub struct SendBox<T>(pub T);
unsafe impl<T> Send for SendBox<T> {}
unsafe impl<T> Sync for SendBox<T> {}

fn err_text(err: *mut NSError) -> String {
    if err.is_null() {
        return "Unknown error".into();
    }
    unsafe { friendly_error((*err).code(), (*err).localizedDescription().to_string()) }
}

fn err_code(err: *mut NSError) -> isize {
    if err.is_null() {
        0
    } else {
        unsafe { (*err).code() }
    }
}

/// ScreenCaptureKit error code: Screen Recording isn't allowed.
const ERR_DENIED: isize = -3801;
/// ScreenCaptureKit error code: the microphone could not be started.
const ERR_MIC_START: isize = -3820;

/// Plain-language messages for the ScreenCaptureKit errors a teacher can hit.
pub fn friendly_error(code: isize, msg: String) -> String {
    match code {
        ERR_DENIED => "Screen Recording permission was denied. Allow Cuecast in System Settings → Privacy & Security → Screen & System Audio Recording, then reopen Cuecast.".into(),
        -3815 => "The window or display being recorded is no longer available.".into(),
        -3818 => "System audio couldn’t be started. Try turning “System audio” off.".into(),
        -3820 => "The microphone couldn’t be started. It may be unplugged, in use, or blocked in System Settings.".into(),
        -3821 => "macOS stopped the recording (for example the Mac went to sleep, the screen was locked or a display was disconnected). Everything recorded up to that point was saved.".into(),
        _ => msg,
    }
}

/// Poison-tolerant lock: a panic elsewhere must never take the recorder down with it.
pub fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

// ---------------------------------------------------------------------------
// Events
// ---------------------------------------------------------------------------

/// Every event carries the generation of the session it belongs to, so a late
/// event from an old session can never act on a newer recording.
#[derive(Debug, Clone)]
pub enum CaptureEvent {
    Started,
    StoppedBySystem,
    Finished,
    Failed(String),
}

type EventSink = Box<dyn Fn(u64, CaptureEvent) + Send + Sync>;
static EVENT_SINK: OnceLock<EventSink> = OnceLock::new();

pub fn set_event_sink(f: impl Fn(u64, CaptureEvent) + Send + Sync + 'static) {
    let _ = EVENT_SINK.set(Box::new(f));
}

fn emit(generation: u64, ev: CaptureEvent) {
    if let Some(sink) = EVENT_SINK.get() {
        sink(generation, ev);
    }
}

// ---------------------------------------------------------------------------
// Delegate (SCStreamDelegate + SCRecordingOutputDelegate + SCStreamOutput)
// ---------------------------------------------------------------------------

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "CuecastCaptureDelegate"]
    #[ivars = u64]
    struct CaptureDelegate;

    unsafe impl NSObjectProtocol for CaptureDelegate {}

    unsafe impl SCStreamDelegate for CaptureDelegate {
        #[unsafe(method(stream:didStopWithError:))]
        fn stream_did_stop(&self, _stream: &SCStream, error: &NSError) {
            if failed_while_starting(*self.ivars(), error) {
                return;
            }
            let generation = *self.ivars();
            if generation != GENERATION.load(Ordering::SeqCst) {
                return; // an old session
            }
            // Code -3817 = user stopped the stream from the system menu. The
            // recording output then finalizes the file and reports back itself.
            if error.code() == -3817 {
                on_system_stop(generation);
            } else {
                let msg = friendly_error(error.code(), error.localizedDescription().to_string());
                emit(generation, CaptureEvent::Failed(msg));
            }
        }
    }

    unsafe impl SCStreamOutput for CaptureDelegate {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn stream_did_output(
            &self,
            stream: &SCStream,
            buffer: &CMSampleBuffer,
            kind: SCStreamOutputType,
        ) {
            // Frames are written by SCRecordingOutput. Audio is also saved
            // separately when custom volumes are set (see sideaudio).
            let src = if kind == SCStreamOutputType::Audio {
                crate::sideaudio::Source::System
            } else if kind == SCStreamOutputType::Microphone {
                crate::sideaudio::Source::Mic
            } else {
                if kind == SCStreamOutputType::Screen {
                    crate::sideaudio::on_frame(stream as *const SCStream as usize, unsafe {
                        buffer.presentation_time_stamp().seconds()
                    });
                }
                return;
            };
            if unsafe { buffer.is_valid() && buffer.data_is_ready() } {
                crate::sideaudio::note_level(src, unsafe { peak_level(buffer) });
                crate::sideaudio::on_buffer(stream as *const SCStream as usize, src, buffer);
            }
        }
    }

    unsafe impl SCRecordingOutputDelegate for CaptureDelegate {
        #[unsafe(method(recordingOutputDidStartRecording:))]
        fn did_start(&self, output: &SCRecordingOutput) {
            lock(&OUTPUT_STARTS).push((addr(output), std::time::Instant::now()));
            crate::sideaudio::output_started(addr(output));
            emit(*self.ivars(), CaptureEvent::Started);
        }

        #[unsafe(method(recordingOutput:didFailWithError:))]
        fn did_fail(&self, output: &SCRecordingOutput, error: &NSError) {
            // A segment being closed by a pause: the pause reports it, the session goes on.
            if signal_segment_done(output, false) {
                return;
            }
            if failed_while_starting(*self.ivars(), error) {
                return;
            }
            let generation = *self.ivars();
            if generation == GENERATION.load(Ordering::SeqCst) {
                let msg = friendly_error(error.code(), error.localizedDescription().to_string());
                emit(generation, CaptureEvent::Failed(msg));
            }
        }

        #[unsafe(method(recordingOutputDidFinishRecording:))]
        fn did_finish(&self, output: &SCRecordingOutput) {
            on_output_finished(*self.ivars(), output);
        }
    }
);

impl CaptureDelegate {
    fn new(generation: u64) -> Retained<Self> {
        let this = Self::alloc().set_ivars(generation);
        unsafe { msg_send![super(this), init] }
    }
}

// ---------------------------------------------------------------------------
// Shareable content
// ---------------------------------------------------------------------------

pub(crate) fn shareable_content() -> Result<Retained<SCShareableContent>, String> {
    shareable_content_with(true)
}

fn shareable_content_with(on_screen_only: bool) -> Result<Retained<SCShareableContent>, String> {
    let mut tries = 0;
    loop {
        match read_content(on_screen_only) {
            // macOS now and then says "denied" for a moment although it is allowed
            // (seen with several apps asking at once). Really denied fails at once.
            Err((ERR_DENIED, _)) if tries < 4 && crate::media::permissions().screen => {
                tries += 1;
                log::warn!("screen list refused although it is allowed; trying again");
                std::thread::sleep(Duration::from_millis(250));
            }
            r => return r.map_err(|(_, message)| message),
        }
    }
}

fn read_content(on_screen_only: bool) -> Result<Retained<SCShareableContent>, (isize, String)> {
    let (tx, rx) =
        mpsc::channel::<Result<SendBox<Retained<SCShareableContent>>, (isize, String)>>();
    let tx = Mutex::new(Some(tx));
    let block = RcBlock::new(move |content: *mut SCShareableContent, err: *mut NSError| {
        let res = match unsafe { Retained::retain(content) } {
            Some(c) => Ok(SendBox(c)),
            None => Err((err_code(err), err_text(err))),
        };
        if let Some(tx) = tx.lock().unwrap_or_else(|p| p.into_inner()).take() {
            let _ = tx.send(res);
        }
    });
    unsafe {
        SCShareableContent::getShareableContentExcludingDesktopWindows_onScreenWindowsOnly_completionHandler(
            true, on_screen_only, &block,
        );
    }
    match rx.recv_timeout(Duration::from_secs(10)) {
        Ok(Ok(c)) => Ok(c.0),
        Ok(Err(e)) => Err(e),
        Err(_) => Err((
            0,
            "Timed out while reading shareable content. Is Screen Recording permission granted?"
                .into(),
        )),
    }
}

#[derive(Serialize, Clone, Debug)]
pub struct DisplayInfo {
    pub id: u32,
    pub name: String,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub pixel_width: i64,
    pub pixel_height: i64,
    pub is_main: bool,
    pub builtin: bool,
    pub number: usize,
}

#[derive(Serialize, Clone, Debug)]
pub struct WindowInfo {
    pub id: u32,
    pub title: String,
    pub app: String,
    pub bundle_id: String,
    pub width: f64,
    pub height: f64,
}

#[derive(Serialize, Clone, Debug)]
pub struct Sources {
    pub displays: Vec<DisplayInfo>,
    pub windows: Vec<WindowInfo>,
}

const HIDDEN_APPS: &[&str] = &[
    "com.apple.dock",
    "com.apple.WindowManager",
    "com.apple.controlcenter",
    "com.apple.notificationcenterui",
    "com.apple.Spotlight",
    "com.apple.systemuiserver",
    "com.apple.wallpaper.agent",
    "com.apple.screencaptureui",
    "com.apple.TextInputMenuAgent",
];

pub fn list_sources() -> Result<Sources, String> {
    let content = shareable_content()?;
    let main_id = CGMainDisplayID();
    let own_pid = std::process::id() as i32;

    let mut displays = Vec::new();
    unsafe {
        for (i, d) in content.displays().iter().enumerate() {
            let id = d.displayID();
            let f = d.frame();
            let builtin = CGDisplayIsBuiltin(id);
            let name = if builtin {
                "Built-in Display".to_string()
            } else {
                format!("Display {}", i + 1)
            };
            let filter = SCContentFilter::initWithDisplay_excludingWindows(
                SCContentFilter::alloc(),
                &d,
                &NSArray::new(),
            );
            let scale = filter.pointPixelScale() as f64;
            displays.push(DisplayInfo {
                id,
                name,
                x: f.origin.x,
                y: f.origin.y,
                width: f.size.width,
                height: f.size.height,
                pixel_width: (f.size.width * scale).round() as i64,
                pixel_height: (f.size.height * scale).round() as i64,
                is_main: id == main_id,
                builtin,
                number: if builtin { 0 } else { i + 1 },
            });
        }
    }
    displays.sort_by_key(|d| !d.is_main);

    let mut windows = Vec::new();
    unsafe {
        for w in content.windows().iter() {
            if w.windowLayer() != 0 || !w.isOnScreen() {
                continue;
            }
            let f = w.frame();
            if f.size.width < 120.0 || f.size.height < 80.0 {
                continue;
            }
            let Some(app) = w.owningApplication() else {
                continue;
            };
            if app.processID() == own_pid {
                continue;
            }
            let bundle = app.bundleIdentifier().to_string();
            if HIDDEN_APPS.contains(&bundle.as_str()) {
                continue;
            }
            let app_name = app.applicationName().to_string();
            let title = w.title().map(|t| t.to_string()).unwrap_or_default();
            if app_name.is_empty() && title.is_empty() {
                continue;
            }
            windows.push(WindowInfo {
                id: w.windowID(),
                title,
                app: app_name,
                bundle_id: bundle,
                width: f.size.width,
                height: f.size.height,
            });
        }
    }
    Ok(Sources { displays, windows })
}

// ---------------------------------------------------------------------------
// Thumbnails
// ---------------------------------------------------------------------------

fn cgimage_to_jpeg_data_url(img: &CGImage) -> Option<String> {
    let rep = NSBitmapImageRep::initWithCGImage(NSBitmapImageRep::alloc(), img);
    let props = NSDictionary::new();
    let data =
        unsafe { rep.representationUsingType_properties(NSBitmapImageFileType::JPEG, &props) }?;
    let b64 = base64::engine::general_purpose::STANDARD.encode(data.to_vec());
    Some(format!("data:image/jpeg;base64,{b64}"))
}

/// Shows a whole display as a recording does: without Cuecast's own windows,
/// except the camera bubble.
pub(crate) unsafe fn display_filter(
    content: &SCShareableContent,
    display: &SCDisplay,
    camera: Option<&SCWindow>,
) -> Retained<SCContentFilter> {
    let own_pid = std::process::id() as i32;
    let own = content
        .applications()
        .iter()
        .find(|a| a.processID() == own_pid);
    let apps: Vec<_> = own.into_iter().collect();
    let excepted: Vec<_> = content
        .windows()
        .iter()
        .filter(|w| camera.is_some_and(|c| c.windowID() == w.windowID()))
        .collect();
    SCContentFilter::initWithDisplay_excludingApplications_exceptingWindows(
        SCContentFilter::alloc(),
        display,
        &NSArray::from_retained_slice(&apps),
        &NSArray::from_retained_slice(&excepted),
    )
}

pub fn thumbnail(
    kind: &str,
    id: u32,
    max_width: f64,
    camera: Option<u32>,
) -> Result<String, String> {
    let content = shareable_content()?;
    let (filter, w, h) = unsafe {
        if kind == "window" {
            let win = content
                .windows()
                .iter()
                .find(|w| w.windowID() == id)
                .ok_or("Window not found")?;
            let f = win.frame();
            let filter =
                SCContentFilter::initWithDesktopIndependentWindow(SCContentFilter::alloc(), &win);
            (filter, f.size.width, f.size.height)
        } else {
            let d = content
                .displays()
                .iter()
                .find(|d| d.displayID() == id)
                .ok_or("Display not found")?;
            let f = d.frame();
            let cam = content
                .windows()
                .iter()
                .find(|w| Some(w.windowID()) == camera);
            let filter = display_filter(&content, &d, cam.as_deref());
            (filter, f.size.width, f.size.height)
        }
    };
    let ratio = (max_width / w).min(1.0) * 2.0;
    let config = unsafe { SCStreamConfiguration::new() };
    unsafe {
        config.setWidth(((w * ratio) as usize).max(2));
        config.setHeight(((h * ratio) as usize).max(2));
        config.setShowsCursor(false);
        // Fill the whole image even when it is larger than the source's pixels
        // (non-Retina displays), instead of leaving the picture in one corner.
        config.setScalesToFit(true);
    }

    let (tx, rx) = mpsc::channel::<Option<String>>();
    let tx = Mutex::new(Some(tx));
    let block = RcBlock::new(move |img: *mut CGImage, _err: *mut NSError| {
        let url = if img.is_null() {
            None
        } else {
            cgimage_to_jpeg_data_url(unsafe { &*img })
        };
        if let Some(tx) = tx.lock().unwrap_or_else(|p| p.into_inner()).take() {
            let _ = tx.send(url);
        }
    });
    unsafe {
        SCScreenshotManager::captureImageWithFilter_configuration_completionHandler(
            &filter,
            &config,
            Some(&block),
        );
    }
    rx.recv_timeout(Duration::from_secs(8))
        .ok()
        .flatten()
        .ok_or_else(|| "Could not capture thumbnail".into())
}

// ---------------------------------------------------------------------------
// Recording
// ---------------------------------------------------------------------------

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Area {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct RecordRequest {
    /// "display" | "window" | "area"
    pub mode: String,
    pub display_id: Option<u32>,
    pub window_id: Option<u32>,
    /// Area in points, relative to the display's top-left corner.
    pub area: Option<Area>,
    pub mic_id: Option<String>,
    pub system_audio: bool,
    pub show_cursor: bool,
    pub show_clicks: bool,
    pub fps: u32,
    /// "h264" | "hevc"
    pub codec: String,
    /// "mp4" | "mov"
    pub format: String,
    /// Output resolution cap: "native" | "2160" | "1440" | "1080" | "720".
    #[serde(default = "default_resolution")]
    pub resolution: String,
    /// Volumes, 1.0 = as captured (0…2).
    #[serde(default = "one")]
    pub system_volume: f64,
    #[serde(default = "one")]
    pub mic_volume: f64,
}

fn one() -> f64 {
    1.0
}

fn default_resolution() -> String {
    "native".into()
}

/// Fits a pixel size inside the box for `resolution` (e.g. "1080" = 1920×1080,
/// either orientation), preserving aspect ratio and never upscaling.
pub fn fit_resolution(w: f64, h: f64, resolution: &str) -> (f64, f64) {
    let short: f64 = match resolution {
        "2160" => 2160.0,
        "1440" => 1440.0,
        "1080" => 1080.0,
        "720" => 720.0,
        _ => return (w, h),
    };
    let long = short * 16.0 / 9.0;
    let (lw, sh) = if w >= h { (w, h) } else { (h, w) };
    let k = (long / lw).min(short / sh).min(1.0);
    (w * k, h * k)
}

/// A recording is a sequence of segments: pausing finalizes the current
/// segment file while the stream keeps running; resuming starts a new one.
/// The segments are stitched together (losslessly) when recording stops.
struct Session {
    stream: Retained<SCStream>,
    /// Kept to start more streams (file rotation) and to update the filter.
    filter: Retained<SCContentFilter>,
    config: Retained<SCStreamConfiguration>,
    /// `None` while paused.
    output: Option<Retained<SCRecordingOutput>>,
    delegate: Retained<CaptureDelegate>,
    /// Final file path.
    path: PathBuf,
    segments: Vec<PathBuf>,
    /// Per segment: where it should end when joining (seconds), when the next
    /// segment overlaps it (file rotation). `None` = use the whole file.
    cuts: Vec<Option<f64>>,
    codec: String,
    format: String,
    /// Seconds recorded in already-finished segments.
    done_secs: f64,
}

static SESSION: Mutex<Option<SendBox<Session>>> = Mutex::new(None);
/// Set while `pause()` waits for a segment to be finalized: (output address,
/// channel receiving `true` = written, `false` = failed).
static SEGMENT_DONE: Mutex<Option<(usize, mpsc::Sender<bool>)>> = Mutex::new(None);

fn addr(o: &SCRecordingOutput) -> usize {
    o as *const SCRecordingOutput as usize
}

/// Reports the end of a segment that a pause is waiting for. Returns false if
/// `output` isn't the one being paused.
fn signal_segment_done(output: &SCRecordingOutput, ok: bool) -> bool {
    let mut guard = lock(&SEGMENT_DONE);
    if guard
        .as_ref()
        .map(|(a, _)| *a == addr(output))
        .unwrap_or(false)
    {
        if let Some((_, tx)) = guard.take() {
            let _ = tx.send(ok);
        }
        return true;
    }
    false
}
/// Serializes pause / resume / stop so they never interleave.
static OP_LOCK: Mutex<()> = Mutex::new(());
/// True once a stop (user or system) has begun for the current session.
static STOPPING: AtomicBool = AtomicBool::new(false);
/// Incremented for every new session, so stale timers can tell sessions apart.
static GENERATION: AtomicU64 = AtomicU64::new(0);
/// First error reported for the current session.
static LAST_ERROR: Mutex<Option<String>> = Mutex::new(None);

/// Identifier of the current (or most recent) session.
pub fn generation() -> u64 {
    GENERATION.load(Ordering::SeqCst)
}

pub fn is_stopping() -> bool {
    STOPPING.load(Ordering::SeqCst)
}

pub fn set_error(msg: String) {
    let mut e = LAST_ERROR.lock().unwrap_or_else(|p| p.into_inner());
    if e.is_none() {
        *e = Some(msg);
    }
}

pub fn take_error() -> Option<String> {
    LAST_ERROR.lock().unwrap_or_else(|p| p.into_inner()).take()
}

fn op_lock() -> std::sync::MutexGuard<'static, ()> {
    OP_LOCK.lock().unwrap_or_else(|p| p.into_inner())
}

fn on_output_finished(generation: u64, output: &SCRecordingOutput) {
    if signal_segment_done(output, true) {
        return; // a pause finalized its segment
    }
    if generation != GENERATION.load(Ordering::SeqCst) {
        return; // an old session
    }
    // Only the session's *current* output ending means the recording is over
    // (a late report from an earlier, paused segment is ignored).
    let is_current = lock(&SESSION)
        .as_ref()
        .and_then(|s| s.0.output.as_ref().map(|o| addr(o) == addr(output)))
        .unwrap_or(false);
    if is_current {
        STOPPING.store(true, Ordering::SeqCst);
        emit(generation, CaptureEvent::Finished);
    }
}

fn on_system_stop(generation: u64) {
    STOPPING.store(true, Ordering::SeqCst);
    emit(generation, CaptureEvent::StoppedBySystem);
    // While paused there is no recording output left to report back. Wait for
    // any in-flight pause to finish writing its segment before deciding.
    std::thread::spawn(move || {
        let _op = op_lock();
        if GENERATION.load(Ordering::SeqCst) == generation && is_paused() {
            emit(generation, CaptureEvent::Finished);
        }
    });
}

pub fn is_recording() -> bool {
    SESSION.lock().unwrap_or_else(|p| p.into_inner()).is_some()
}

pub fn is_paused() -> bool {
    lock(&SESSION)
        .as_ref()
        .map(|s| s.0.output.is_none())
        .unwrap_or(false)
}

pub fn current_path() -> Option<PathBuf> {
    SESSION
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
        .map(|s| s.0.path.clone())
}

fn secs(t: CMTime) -> f64 {
    if t.timescale > 0 {
        t.value as f64 / t.timescale as f64
    } else {
        0.0
    }
}

pub fn recorded_seconds() -> f64 {
    let guard = SESSION.lock().unwrap_or_else(|p| p.into_inner());
    match guard.as_ref() {
        Some(s) => {
            let live =
                s.0.output
                    .as_ref()
                    .map(|o| secs(unsafe { o.recordedDuration() }))
                    .unwrap_or(0.0);
            s.0.done_secs + live
        }
        None => 0.0,
    }
}

/// Window + camera recordings crop a display to the window; this keeps the crop
/// on the window when it is moved, resized or dragged to another display.
#[derive(Clone, Copy)]
struct Follow {
    window_id: u32,
    camera_id: u32,
    frame: CGRect,
    display_id: u32,
}
static FOLLOW: Mutex<Option<Follow>> = Mutex::new(None);

/// Frame (global points, top-left origin) of an on-screen window.
pub fn window_frame(window_id: u32) -> Option<(f64, f64, f64, f64)> {
    let content = shareable_content().ok()?;
    unsafe {
        let w = content
            .windows()
            .iter()
            .find(|w| w.windowID() == window_id)?;
        let f = w.frame();
        Some((f.origin.x, f.origin.y, f.size.width, f.size.height))
    }
}

/// Last frame seen while the window is being moved, and since when.
static FOLLOW_PENDING: Mutex<Option<(CGRect, std::time::Instant)>> = Mutex::new(None);

fn same_rect(a: &CGRect, b: &CGRect) -> bool {
    (a.origin.x - b.origin.x).abs() < 0.5
        && (a.origin.y - b.origin.y).abs() < 0.5
        && (a.size.width - b.size.width).abs() < 0.5
        && (a.size.height - b.size.height).abs() < 0.5
}

/// Re-aims a window + camera recording at the window's current position, once
/// the window has stopped moving. ScreenCaptureKit ends a recording output if
/// the stream is reconfigured, so the recording continues seamlessly in a new
/// chunk aimed at the new position instead. Returns how far the window moved
/// (points), so the camera bubble can follow.
pub fn follow_tick() -> Option<(f64, f64)> {
    let f = (*lock(&FOLLOW))?;
    if !is_recording() || is_stopping() || is_paused() {
        return None;
    }
    let content = shareable_content().ok()?;
    unsafe {
        let windows = content.windows();
        let win = windows.iter().find(|w| w.windowID() == f.window_id)?; // closed / minimized
        let wf = win.frame();
        if same_rect(&wf, &f.frame) {
            lock(&FOLLOW_PENDING).take();
            return None;
        }
        // Wait until the window has been still for a moment (end of a drag).
        {
            let mut pending = lock(&FOLLOW_PENDING);
            match *pending {
                Some((r, since)) if same_rect(&r, &wf) => {
                    if since.elapsed() < Duration::from_millis(400) {
                        return None;
                    }
                }
                _ => {
                    *pending = Some((wf, std::time::Instant::now()));
                    return None;
                }
            }
            pending.take();
        }
        let displays = content.displays();
        let cx = wf.origin.x + wf.size.width / 2.0;
        let cy = wf.origin.y + wf.size.height / 2.0;
        let disp = displays.iter().find(|d| {
            let r = d.frame();
            cx >= r.origin.x
                && cx < r.origin.x + r.size.width
                && cy >= r.origin.y
                && cy < r.origin.y + r.size.height
        })?;
        let df = disp.frame();
        {
            let guard = lock(&SESSION);
            let s = &guard.as_ref()?.0;
            // Only affects streams created from now on (the running one keeps its copy).
            s.config.setSourceRect(CGRect::new(
                CGPoint::new(wf.origin.x - df.origin.x, wf.origin.y - df.origin.y),
                wf.size,
            ));
        }
        if disp.displayID() != f.display_id {
            let mut list = vec![win.clone()];
            // The bubble may be hidden now (camera off) and shown again later: keep it.
            let cam = windows
                .iter()
                .find(|w| w.windowID() == f.camera_id)
                .or_else(|| {
                    let all = shareable_content_with(false).ok()?;
                    all.windows().iter().find(|w| w.windowID() == f.camera_id)
                });
            if let Some(cam) = cam {
                list.push(cam);
            }
            let filter = SCContentFilter::initWithDisplay_includingWindows(
                SCContentFilter::alloc(),
                &disp,
                &NSArray::from_retained_slice(&list),
            );
            if let Some(s) = lock(&SESSION).as_mut() {
                s.0.filter = filter;
            }
        }
        *lock(&FOLLOW) = Some(Follow {
            frame: wf,
            display_id: disp.displayID(),
            ..f
        });
        if let Err(e) = rotate() {
            log::warn!("could not re-aim at the moved window: {e}");
        } else {
            log::info!("following the recorded window to its new position");
        }
        Some((
            wf.origin.x - f.frame.origin.x,
            wf.origin.y - f.frame.origin.y,
        ))
    }
}

/// The file being recorded now (or last, while stopping).
pub fn last_segment() -> Option<PathBuf> {
    lock(&SESSION)
        .as_ref()
        .and_then(|s| s.0.segments.last().cloned())
}

/// Tells the user that a part of the recording is missing.
fn part_lost(seconds: f64) {
    log::error!("a part of {seconds:.1} s could not be written");
    if seconds > 1.0 {
        let _ = lock(&crate::WARNING).get_or_insert(crate::PART_LOST.into());
    }
}

/// Hidden sidecar with the rotation cuts of `path`'s chunks.
pub fn cuts_path(path: &Path) -> PathBuf {
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Cuecast");
    path.with_file_name(format!(".{stem}.cuts.json"))
}

fn segment_path(path: &Path, n: usize) -> PathBuf {
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Cuecast");
    let ext = path.extension().and_then(|s| s.to_str()).unwrap_or("mp4");
    path.with_file_name(format!(".{stem}.part{n}.{ext}"))
}

/// Creates a new segment output and attaches it to the (running) stream.
unsafe fn add_segment(s: &mut Session) -> Result<(), String> {
    let stream = s.stream.clone();
    add_segment_to(s, &stream)
}

/// Creates a new segment output on `stream` and makes it the current output.
unsafe fn add_segment_to(s: &mut Session, stream: &SCStream) -> Result<(), String> {
    let seg = segment_path(&s.path, s.segments.len() + 1);
    let _ = std::fs::remove_file(&seg);
    let rec_config = SCRecordingOutputConfiguration::new();
    rec_config.setOutputURL(&NSURL::fileURLWithPath(&NSString::from_str(
        &seg.to_string_lossy(),
    )));
    let codec = if s.codec == "hevc" {
        AVVideoCodecTypeHEVC
    } else {
        AVVideoCodecTypeH264
    };
    if let Some(codec) = codec {
        rec_config.setVideoCodecType(codec);
    }
    let ftype = if s.format == "mov" {
        AVFileTypeQuickTimeMovie
    } else {
        AVFileTypeMPEG4
    };
    if let Some(ftype) = ftype {
        rec_config.setOutputFileType(ftype);
    }
    let output = SCRecordingOutput::initWithConfiguration_delegate(
        SCRecordingOutput::alloc(),
        &rec_config,
        ProtocolObject::from_ref(&*s.delegate),
    );
    stream
        .addRecordingOutput_error(&output)
        .map_err(|e| e.localizedDescription().to_string())?;
    crate::sideaudio::begin(
        s.segments.len(),
        stream as *const SCStream as usize,
        addr(&output),
        &seg,
    );
    s.output = Some(output);
    s.segments.push(seg);
    s.cuts.push(None);
    Ok(())
}

/// Seconds written to the current segment file (0 while paused).
pub fn live_segment_seconds() -> f64 {
    lock(&SESSION)
        .as_ref()
        .and_then(|s| {
            s.0.output
                .as_ref()
                .map(|o| secs(unsafe { o.recordedDuration() }))
        })
        .unwrap_or(0.0)
}

static ROTATION_UNSUPPORTED: AtomicBool = AtomicBool::new(false);
/// When each recording output started writing (by output address).
static OUTPUT_STARTS: Mutex<Vec<(usize, std::time::Instant)>> = Mutex::new(Vec::new());

fn started_at(o: &SCRecordingOutput) -> Option<std::time::Instant> {
    lock(&OUTPUT_STARTS)
        .iter()
        .rev()
        .find(|(a, _)| *a == addr(o))
        .map(|(_, t)| *t)
}

/// (system audio, microphone) actually being captured in this session.
pub fn audio_sources() -> (bool, bool) {
    lock(&SESSION)
        .as_ref()
        .map(|s| unsafe { (s.0.config.capturesAudio(), s.0.config.captureMicrophone()) })
        .unwrap_or((false, false))
}

/// Peak sample level (0…1) of an audio buffer (float or 16-bit PCM).
pub(crate) unsafe fn peak_level(buf: &CMSampleBuffer) -> f32 {
    let Some(fmt) = buf.format_description() else {
        return 0.0;
    };
    let asbd = objc2_core_media::CMAudioFormatDescriptionGetStreamBasicDescription(&fmt);
    if asbd.is_null() {
        return 0.0;
    }
    let (flags, bits) = ((*asbd).mFormatFlags, (*asbd).mBitsPerChannel);
    let Some(block) = buf.data_buffer() else {
        return 0.0;
    };
    let len = block.data_length().min(1 << 16);
    let mut bytes = vec![0u8; len];
    let Some(ptr) = std::ptr::NonNull::new(bytes.as_mut_ptr().cast()) else {
        return 0.0;
    };
    if block.copy_data_bytes(0, len, ptr) != 0 {
        return 0.0;
    }
    let is_float = flags & 1 != 0; // kAudioFormatFlagIsFloat
    if is_float && bits == 32 {
        bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| f32::from_ne_bytes(*c).abs())
            .fold(0.0, f32::max)
    } else if bits == 16 {
        bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| (i16::from_ne_bytes(*c) as f32 / 32768.0).abs())
            .fold(0.0, f32::max)
    } else {
        0.0
    }
    .min(1.0)
}

/// Creates a stream for `filter`/`config` with a (no-op) screen output attached.
unsafe fn new_stream(
    filter: &SCContentFilter,
    config: &SCStreamConfiguration,
    delegate: &CaptureDelegate,
) -> Result<Retained<SCStream>, String> {
    let stream = SCStream::initWithFilter_configuration_delegate(
        SCStream::alloc(),
        filter,
        config,
        Some(ProtocolObject::from_ref(delegate)),
    );
    // A screen output keeps the pipeline flowing; SCRecordingOutput does the writing.
    let queue = dispatch2::DispatchQueue::new("app.cuecast.frames", None);
    stream
        .addStreamOutput_type_sampleHandlerQueue_error(
            ProtocolObject::from_ref(delegate),
            SCStreamOutputType::Screen,
            Some(&queue),
        )
        .map_err(|e| e.localizedDescription().to_string())?;
    {
        // System audio and microphone, delivered separately: for the live level
        // meter, and kept as separate tracks in the project. One queue each.
        if config.captureMicrophone() {
            let mic_queue = dispatch2::DispatchQueue::new("app.cuecast.mic", None);
            stream
                .addStreamOutput_type_sampleHandlerQueue_error(
                    ProtocolObject::from_ref(delegate),
                    SCStreamOutputType::Microphone,
                    Some(&mic_queue),
                )
                .map_err(|e| e.localizedDescription().to_string())?;
        }
        if config.capturesAudio() {
            let audio_queue = dispatch2::DispatchQueue::new("app.cuecast.audio", None);
            stream
                .addStreamOutput_type_sampleHandlerQueue_error(
                    ProtocolObject::from_ref(delegate),
                    SCStreamOutputType::Audio,
                    Some(&audio_queue),
                )
                .map_err(|e| e.localizedDescription().to_string())?;
        }
    }
    Ok(stream)
}

/// The recording that is starting, and why it failed. macOS may end a stream
/// before or without answering the start request; only the delegate hears of it.
struct Starting {
    generation: u64,
    failure: Option<(isize, String)>,
}
static STARTING: Mutex<Option<Starting>> = Mutex::new(None);

/// Keeps the first failure of a recording that is still starting for `start`.
fn failed_while_starting(generation: u64, error: &NSError) -> bool {
    match lock(&STARTING).as_mut() {
        Some(s) if s.generation == generation => {
            s.failure.get_or_insert_with(|| {
                let text = error.localizedDescription().to_string();
                (error.code(), friendly_error(error.code(), text))
            });
            true
        }
        _ => false,
    }
}

/// macOS dropped Cuecast's connection to its screen recording service.
fn connection_lost(code: isize) -> bool {
    matches!(code, -3804 | -3805)
}

/// Starts `stream`; on failure returns (error code, message). `failure` is asked
/// for one reported in another way meanwhile.
pub(crate) unsafe fn start_stream(
    stream: &SCStream,
    failure: impl Fn() -> Option<(isize, String)>,
) -> Result<(), (isize, String)> {
    let (tx, rx) = mpsc::channel::<(isize, String)>();
    let tx = Mutex::new(Some(tx));
    let block = RcBlock::new(move |err: *mut NSError| {
        let res = (
            err_code(err),
            if err.is_null() {
                String::new()
            } else {
                err_text(err)
            },
        );
        if let Some(tx) = lock(&tx).take() {
            let _ = tx.send(res);
        }
    });
    stream.startCaptureWithCompletionHandler(Some(&block));
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    let result = loop {
        let answer = rx.recv_timeout(Duration::from_millis(50));
        if let Some(e) = failure() {
            return Err(e);
        }
        if answer.is_ok() || std::time::Instant::now() > deadline {
            break answer;
        }
    };
    match result {
        Ok((0, _)) => Ok(()),
        Ok(e) => Err(e),
        Err(_) => Err((
            0,
            "Starting the recording took too long. Please try again.".to_string(),
        )),
    }
}

/// Continues the recording in a new file without any gap. ScreenCaptureKit
/// allows only one recording output per stream, so a second stream is started
/// for the next chunk; the two overlap briefly and the overlap is cut when
/// joining. A crash then loses at most the current chunk, not the recording.
pub fn rotate() -> Result<(), String> {
    if ROTATION_UNSUPPORTED.load(Ordering::SeqCst) {
        return Err("rotation unsupported".into());
    }
    let _op = op_lock();
    if is_stopping() {
        return Err("The recording is stopping".into());
    }
    let (filter, config, delegate, old_stream, old) = {
        let guard = lock(&SESSION);
        let s = &guard.as_ref().ok_or("Not recording")?.0;
        let old = s.output.clone().ok_or("Paused")?;
        (
            s.filter.clone(),
            s.config.clone(),
            s.delegate.clone(),
            s.stream.clone(),
            old,
        )
    };
    unsafe {
        let new_stream = new_stream(&filter, &config, &delegate)?;
        // Attach the new chunk's output, then start its stream (the old one keeps recording).
        let new = {
            let mut guard = lock(&SESSION);
            let attached = (|| -> Result<_, String> {
                let s = &mut guard.as_mut().ok_or("Not recording")?.0;
                add_segment_to(s, &new_stream)?;
                // The old chunk stays "current" (for the timer) until the switch below.
                s.output
                    .replace(old.clone())
                    .ok_or_else(|| "no output".to_string())
            })();
            match attached {
                Ok(n) => n,
                Err(e) => {
                    drop(guard);
                    abandon_stream(new_stream);
                    return Err(e);
                }
            }
        };

        if let Err((_, e)) = start_stream(&new_stream, || None) {
            // Roll back: keep recording into the old chunk.
            let mut guard = lock(&SESSION);
            if let Some(s) = guard.as_mut() {
                s.0.output = Some(old);
                if let Some(seg) = s.0.segments.pop() {
                    let _ = std::fs::remove_file(seg);
                }
                s.0.cuts.pop();
                crate::sideaudio::discard(s.0.segments.len());
            }
            ROTATION_UNSUPPORTED.store(true, Ordering::SeqCst);
            abandon_stream(new_stream);
            return Err(format!("rotation unsupported: {e}"));
        }
        // Wait until the new chunk is writing.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while started_at(&new).is_none() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        // Let both chunks record the same ~0.6 s, so the join can line them up
        // exactly on the shared audio.
        std::thread::sleep(Duration::from_millis(600));
        let (tx, rx) = mpsc::channel();
        *lock(&SEGMENT_DONE) = Some((addr(&old), tx));
        {
            let mut guard = lock(&SESSION);
            let Some(session) = guard.as_mut() else {
                // The recording ended during the overlap: stop the new stream too,
                // or it would keep capturing until Cuecast quits.
                drop(guard);
                *lock(&SEGMENT_DONE) = None;
                abandon_stream(new_stream);
                return Err("Not recording".into());
            };
            let s = &mut session.0;
            // Where the new chunk begins on the old chunk's timeline (refined from
            // the shared audio when joining; recordedDuration is too coarse for this).
            let cut = match (started_at(&old), started_at(&new)) {
                (Some(a), Some(b)) => b.saturating_duration_since(a).as_secs_f64(),
                _ => (secs(old.recordedDuration()) - secs(new.recordedDuration())).max(0.0),
            };
            let n = s.segments.len();
            if n >= 2 {
                s.cuts[n - 2] = Some(cut);
                crate::sideaudio::end_later(n - 2);
            }
            s.done_secs += cut;
            // Remember the cuts on disk too, so crash recovery can join seamlessly.
            let _ = std::fs::write(
                cuts_path(&s.path),
                serde_json::to_string(&s.cuts).unwrap_or_default(),
            );
            s.stream = new_stream;
            s.output = Some(new.clone());
        }
        // Stopping the old stream closes the old chunk's file.
        let length = secs(old.recordedDuration());
        let _ = old_stream.removeRecordingOutput_error(&old);
        match rx.recv_timeout(Duration::from_secs(15)) {
            Ok(true) => {}
            Ok(false) => part_lost(length),
            Err(_) => {
                lock(&SEGMENT_DONE).take();
                log::warn!("previous chunk did not report back in time");
            }
        }
        abandon_stream(old_stream);
    }
    let keep = SendBox(old);
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(30));
        drop(keep);
    });
    Ok(())
}

/// Pauses: finalizes the current segment. Returns once the segment file is complete.
pub fn pause() -> Result<(), String> {
    let _op = op_lock();
    if is_stopping() {
        return Err("The recording is stopping".into());
    }
    let (tx, rx) = mpsc::channel();
    let (stream, output, index, length) = {
        let mut guard = SESSION.lock().unwrap_or_else(|p| p.into_inner());
        let s = &mut guard.as_mut().ok_or("Not recording")?.0;
        let output = s.output.take().ok_or("Already paused")?;
        let length = secs(unsafe { output.recordedDuration() });
        s.done_secs += length;
        let index = s.segments.len().saturating_sub(1);
        (s.stream.clone(), output, index, length)
    };
    // Call into ScreenCaptureKit without holding the session lock.
    *lock(&SEGMENT_DONE) = Some((addr(&output), tx));
    if let Err(e) = unsafe { stream.removeRecordingOutput_error(&output) } {
        lock(&SEGMENT_DONE).take();
        if let Some(s) = SESSION.lock().unwrap_or_else(|p| p.into_inner()).as_mut() {
            s.0.done_secs -= length;
            s.0.output = Some(output);
        }
        return Err(e.localizedDescription().to_string());
    }
    // Only now: had the pause failed, the recording and its separate audio go on.
    crate::sideaudio::end_later(index);
    match rx.recv_timeout(Duration::from_secs(15)) {
        Ok(true) => {}
        // The segment failed (e.g. paused right after starting); it is skipped when joining.
        Ok(false) => part_lost(length),
        Err(_) => {
            lock(&SEGMENT_DONE).take();
            log::warn!("a paused segment did not report back in time");
        }
    }
    // Keep the output alive a little longer in case it is still closing its file.
    let keep = SendBox(output);
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(30));
        drop(keep);
    });
    Ok(())
}

/// Resumes: starts writing a new segment.
pub fn resume() -> Result<(), String> {
    let _op = op_lock();
    if is_stopping() {
        return Err("The recording is stopping".into());
    }
    let mut guard = SESSION.lock().unwrap_or_else(|p| p.into_inner());
    let s = &mut guard.as_mut().ok_or("Not recording")?.0;
    if s.output.is_some() {
        return Err("Not paused".into());
    }
    unsafe { add_segment(s) }
}

fn even(v: f64) -> usize {
    let n = v.round().max(2.0) as usize;
    n - (n % 2)
}

/// Stops a stream that never became a session, keeping it alive until it has stopped.
pub(crate) fn abandon_stream(stream: Retained<SCStream>) {
    let keep = Mutex::new(Some(SendBox(stream.clone())));
    let block = RcBlock::new(move |_err: *mut NSError| {
        lock(&keep).take();
    });
    unsafe { stream.stopCaptureWithCompletionHandler(Some(&block)) };
}

/// Starts recording. `camera_window_id` is the CGWindowID of our floating camera
/// bubble (the only window of ours allowed to appear in the video).
/// Returns a warning when the recording started with reduced features.
pub fn start(
    req: &RecordRequest,
    path: &Path,
    camera_window_id: Option<u32>,
) -> Result<Option<String>, String> {
    // A rotation that failed in an earlier recording may work in this one.
    ROTATION_UNSUPPORTED.store(false, Ordering::SeqCst);
    if is_recording() {
        return Err("A recording is already in progress".into());
    }
    // Each attempt gets its own generation; events from failed attempts are ignored.
    let mut generation = GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
    let content = shareable_content()?;
    let own_pid = std::process::id() as i32;

    unsafe {
        let displays = content.displays();
        let windows = content.windows();

        // Our windows may all be hidden at this moment (main window hidden, HUD not
        // yet created), in which case we're missing from the on-screen list.
        let own_app = content
            .applications()
            .iter()
            .find(|a| a.processID() == own_pid)
            .or_else(|| {
                shareable_content_with(false)
                    .ok()
                    .and_then(|all| all.applications().iter().find(|a| a.processID() == own_pid))
            });
        if own_app.is_none() {
            log::warn!(
                "own application not found in shareable content; overlays rely on sharing type"
            );
        }
        let camera = camera_window_id.and_then(|cid| windows.iter().find(|w| w.windowID() == cid));

        let find_display = |id: Option<u32>| -> Result<Retained<SCDisplay>, String> {
            match id {
                Some(id) => displays
                    .iter()
                    .find(|d| d.displayID() == id)
                    .ok_or_else(|| "Selected display is no longer available".to_string()),
                None => displays
                    .iter()
                    .find(|d| d.displayID() == CGMainDisplayID())
                    .or_else(|| displays.firstObject())
                    .ok_or_else(|| "No display found".to_string()),
            }
        };

        // Filter that shows the whole display but hides every window of ours except the camera.
        let display_filter = |d: &SCDisplay| -> Retained<SCContentFilter> {
            match &own_app {
                Some(app) => {
                    let excepted: Retained<NSArray<SCWindow>> = match &camera {
                        Some(c) => NSArray::from_retained_slice(std::slice::from_ref(c)),
                        None => NSArray::new(),
                    };
                    SCContentFilter::initWithDisplay_excludingApplications_exceptingWindows(
                        SCContentFilter::alloc(),
                        d,
                        &NSArray::from_retained_slice(std::slice::from_ref(app)),
                        &excepted,
                    )
                }
                None => SCContentFilter::initWithDisplay_excludingWindows(
                    SCContentFilter::alloc(),
                    d,
                    &NSArray::new(),
                ),
            }
        };

        let config = SCStreamConfiguration::new();
        let filter: Retained<SCContentFilter>;
        let mut follow: Option<Follow> = None;
        let (out_w, out_h): (f64, f64);

        match req.mode.as_str() {
            "window" => {
                let wid = req.window_id.ok_or("No window selected")?;
                let win = windows
                    .iter()
                    .find(|w| w.windowID() == wid)
                    .ok_or("The selected window is no longer on screen")?;
                let wf = win.frame();
                if let Some(cam) = &camera {
                    // Composite the target window + camera bubble, cropped to the window.
                    let center = CGPoint::new(
                        wf.origin.x + wf.size.width / 2.0,
                        wf.origin.y + wf.size.height / 2.0,
                    );
                    let disp = displays
                        .iter()
                        .find(|d| {
                            let f = d.frame();
                            center.x >= f.origin.x
                                && center.x < f.origin.x + f.size.width
                                && center.y >= f.origin.y
                                && center.y < f.origin.y + f.size.height
                        })
                        .or_else(|| displays.firstObject())
                        .ok_or("No display found")?;
                    let df = disp.frame();
                    filter = SCContentFilter::initWithDisplay_includingWindows(
                        SCContentFilter::alloc(),
                        &disp,
                        &NSArray::from_retained_slice(&[win.clone(), cam.clone()]),
                    );
                    let src = CGRect::new(
                        CGPoint::new(wf.origin.x - df.origin.x, wf.origin.y - df.origin.y),
                        wf.size,
                    );
                    config.setSourceRect(src);
                    follow = Some(Follow {
                        window_id: wid,
                        camera_id: cam.windowID(),
                        frame: wf,
                        display_id: disp.displayID(),
                    });
                } else {
                    filter = SCContentFilter::initWithDesktopIndependentWindow(
                        SCContentFilter::alloc(),
                        &win,
                    );
                }
                out_w = wf.size.width;
                out_h = wf.size.height;
            }
            "area" => {
                let area = req.area.as_ref().ok_or("No area selected")?;
                let disp = find_display(req.display_id)?;
                filter = display_filter(&disp);
                config.setSourceRect(CGRect::new(
                    CGPoint::new(area.x, area.y),
                    CGSize::new(area.width, area.height),
                ));
                out_w = area.width;
                out_h = area.height;
            }
            _ => {
                let disp = find_display(req.display_id)?;
                filter = display_filter(&disp);
                let f = disp.frame();
                out_w = f.size.width;
                out_h = f.size.height;
            }
        }

        let scale = (filter.pointPixelScale() as f64).max(1.0);
        let (px_w, px_h) = fit_resolution(out_w * scale, out_h * scale, &req.resolution);
        let (frame_w, frame_h) = (even(px_w), even(px_h));
        config.setWidth(frame_w);
        config.setHeight(frame_h);
        // The H.264 hardware encoder is limited to 4096×2304; use HEVC beyond that.
        let codec = if req.codec == "h264"
            && (frame_w.max(frame_h) > 4096 || frame_w.min(frame_h) > 2304)
        {
            "hevc".to_string()
        } else {
            req.codec.clone()
        };
        // Downscaled output must fill the frame exactly (aspect is preserved above);
        // a recorded window may also be resized while recording.
        config.setScalesToFit(req.resolution != "native" || req.mode == "window");
        config.setMinimumFrameInterval(CMTime::new(1, req.fps.clamp(15, 120) as i32));
        config.setQueueDepth(8);
        config.setShowsCursor(req.show_cursor);
        config.setShowMouseClicks(req.show_clicks);

        config.setCapturesAudio(req.system_audio);
        config.setExcludesCurrentProcessAudio(true);
        config.setSampleRate(48_000);
        config.setChannelCount(2);
        if let Some(mic) = req.mic_id.as_ref().filter(|m| !m.is_empty()) {
            config.setCaptureMicrophone(true);
            if mic != "default" {
                config.setMicrophoneCaptureDeviceID(Some(&NSString::from_str(mic)));
            }
        }

        let wants_mic = req.mic_id.as_ref().map(|m| !m.is_empty()).unwrap_or(false);
        crate::sideaudio::reset(
            // Always kept separately (projects can be exported with other volumes later).
            req.system_audio || wants_mic,
            req.system_volume,
            req.mic_volume,
            req.system_audio,
            wants_mic,
        );
        // ScreenCaptureKit delivers no microphone audio from some devices while it
        // also records system audio; a backup recording of the mic covers that.
        crate::ownmic::stop();
        if req.system_audio && wants_mic {
            let mic = req.mic_id.clone().unwrap_or_default();
            if let Err(e) = crate::ownmic::start(&mic) {
                log::warn!("backup microphone recorder: {e}");
            }
        }
        // Debug builds: act as if the screen recorder couldn't start the microphone.
        #[cfg(debug_assertions)]
        if std::env::var("CUECAST_DEBUG_SCK_MIC_FAILS").is_ok() && wants_mic {
            config.setCaptureMicrophone(false);
            if !crate::ownmic::is_running()
                && crate::ownmic::start(&req.mic_id.clone().unwrap_or_default()).is_err()
            {
                crate::sideaudio::mic_dropped();
            }
        }
        let mut warning = None;
        let mut mic_retried = false;
        let mut reconnected = false;
        let session = loop {
            *lock(&STARTING) = Some(Starting {
                generation,
                failure: None,
            });
            let delegate = CaptureDelegate::new(generation);
            let stream = new_stream(&filter, &config, &delegate)?;
            lock(&SEGMENT_DONE).take();
            let mut session = Session {
                stream,
                filter: filter.clone(),
                config: config.clone(),
                output: None,
                delegate,
                path: path.to_path_buf(),
                segments: Vec::new(),
                cuts: Vec::new(),
                codec: codec.clone(),
                format: req.format.clone(),
                done_secs: 0.0,
            };
            add_segment(&mut session)?;
            let stream = session.stream.clone();
            let failed = || lock(&STARTING).as_ref().and_then(|s| s.failure.clone());
            let started = start_stream(&stream, failed);
            // From here on the delegate reports failures as events again.
            let late = lock(&STARTING).take().and_then(|s| s.failure);
            let failure = started.err().or(late);
            let Some((code, msg)) = failure else {
                break session;
            };

            // Late errors of this attempt must not end the next one.
            generation = GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
            // Never leave a half-started capture or an orphaned file behind.
            abandon_stream(stream);
            for seg in &session.segments {
                let _ = std::fs::remove_file(seg);
            }
            if code == ERR_MIC_START && wants_mic && !mic_retried {
                mic_retried = true;
                log::warn!("microphone failed to start; retrying without it");
                config.setCaptureMicrophone(false);
                // Cuecast's own recorder can still record it.
                let mic = req.mic_id.clone().unwrap_or_default();
                if !crate::ownmic::is_running() {
                    if let Err(e) = crate::ownmic::start(&mic) {
                        log::warn!("backup microphone recorder: {e}");
                    }
                }
                if !crate::ownmic::is_running() {
                    crate::sideaudio::mic_dropped();
                    warning = Some("The microphone couldn’t be started, so this recording has no microphone audio. Check that it’s plugged in and allowed in System Settings.".to_string());
                }
                continue;
            }
            if connection_lost(code) && !reconnected {
                log::warn!("macOS dropped the connection while starting; trying again");
                reconnected = true;
                std::thread::sleep(Duration::from_millis(300));
                continue;
            }
            return Err(msg);
        };

        STOPPING.store(false, Ordering::SeqCst);
        lock(&LAST_ERROR).take();
        lock(&OUTPUT_STARTS).retain(|(_, t)| t.elapsed() < Duration::from_secs(60));
        *lock(&SESSION) = Some(SendBox(session));
        *lock(&FOLLOW) = follow;
        Ok(warning)
    }
}

/// Stops the capture. The `Finished` event is emitted once the last segment
/// has been fully written; call [`take_session`] afterwards.
pub fn stop() -> Result<(), String> {
    // Waits for an in-flight pause so we never finalize a half-written segment.
    let _op = op_lock();
    let (stream, paused) = {
        let guard = SESSION.lock().unwrap_or_else(|p| p.into_inner());
        let s = guard.as_ref().ok_or("Not recording")?;
        (s.0.stream.clone(), s.0.output.is_none())
    };
    if STOPPING.swap(true, Ordering::SeqCst) && !paused {
        return Ok(()); // already stopping; the recording output will report back
    }
    let (tx, rx) = mpsc::channel::<Option<String>>();
    let tx = Mutex::new(Some(tx));
    let block = RcBlock::new(move |err: *mut NSError| {
        let res = if err.is_null() {
            None
        } else {
            Some(err_text(err))
        };
        if let Some(tx) = tx.lock().unwrap_or_else(|p| p.into_inner()).take() {
            let _ = tx.send(res);
        }
    });
    unsafe { stream.stopCaptureWithCompletionHandler(Some(&block)) };
    let res = match rx.recv_timeout(Duration::from_secs(10)) {
        Ok(Some(e)) => Err(e),
        _ => Ok(()),
    };
    if paused {
        // Every segment is already finalized; nothing else will report back.
        emit(GENERATION.load(Ordering::SeqCst), CaptureEvent::Finished);
    }
    res
}

/// Drops the session (after its last segment is finalized) if it is still
/// `generation`, returning the final path plus the segment files and cuts.
/// `FINALIZING` is set before the session is gone, so the recording always
/// counts as either running or being saved. The caller must finalize it.
pub fn take_session_if(generation: u64) -> Option<(PathBuf, Vec<PathBuf>, Vec<Option<f64>>)> {
    let mut guard = SESSION.lock().unwrap_or_else(|p| p.into_inner());
    if guard.is_some() && GENERATION.load(Ordering::SeqCst) == generation {
        crate::FINALIZING.store(true, Ordering::SeqCst);
        guard
            .take()
            .map(|s| (s.0.path.clone(), s.0.segments.clone(), s.0.cuts.clone()))
    } else {
        None
    }
}
