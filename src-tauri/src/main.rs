// Cuecast — a modern macOS screen recorder with camera bubble and a teleprompter
// that never shows up in your recording.

mod capture;
mod desktop;
mod media;
mod sideaudio;
mod native;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{TrayIcon, TrayIconBuilder};
use tauri::{
    AppHandle, Emitter, LogicalSize, Manager, RunEvent, WebviewUrl,
    WebviewWindowBuilder, WindowEvent,
};
use tauri_plugin_global_shortcut::{Code, GlobalShortcutExt, Modifiers, Shortcut, ShortcutState};

use native::{make_overlay, OverlayOptions};
#[cfg(debug_assertions)]
use tauri::Listener;

const LEVEL_FLOATING: isize = 3;
const LEVEL_STATUS: isize = 25;
const LEVEL_SCREENSAVER: isize = 1000;

// ---------------------------------------------------------------------------
// State
// ---------------------------------------------------------------------------

#[derive(Deserialize, Serialize, Clone, Debug)]
struct StartArgs {
    #[serde(flatten)]
    req: capture::RecordRequest,
    camera: bool,
    hide_icons: bool,
    countdown: u32,
    prompter_auto: bool,
}

struct AppState {
    settings: Mutex<Value>,
    settings_path: PathBuf,
    last_start: Mutex<Option<StartArgs>>,
    discard: AtomicBool,
    restart: AtomicBool,
    busy: AtomicBool,
    tray: Mutex<Option<TrayIcon>>,
}

fn default_settings() -> Value {
    let movies = dirs::video_dir()
        .unwrap_or_else(|| dirs::home_dir().unwrap_or_default().join("Movies"))
        .join("Cuecast");
    json!({
        "output_dir": movies.to_string_lossy(),
        "format": "mp4",
        "quality": "high",
        "resolution": "1080",
        "codec": "h264",
        "fps": 60,
        "show_cursor": true,
        "show_clicks": true,
        "countdown": 3,
        "hide_icons": false,
        "system_audio": true,
        "system_volume": 100,
        "mic_volume": 100,
        "mic_id": "default",
        "camera_enabled": false,
        "camera_id": "",
        "camera_shape": "circle",
        "camera_size": 220,
        "camera_mirror": true,
        "mode": "display",
        "display_id": null,
        "window_id": null,
        "area": null,
        "prompter": {
            "text": "Welcome to today's lesson!\n\nThis is your teleprompter. Paste your script here — only you can see it. It is never captured in the recording.\n\nTips:\n• Press Space to play or pause scrolling.\n• Use ↑ / ↓ to change the speed.\n• Scroll with your trackpad to jump around.\n\nLook close to your camera while reading, speak slowly and smile. Good luck!",
            "font_size": 34,
            "speed": 30,
            "width": 640,
            "height": 260,
            "opacity": 0.86,
            "mirror": false,
            "auto_start": true,
            "line_height": 1.5,
            "align": "center",
            "guide": true
        }
    })
}

fn merge_json(base: &mut Value, patch: &Value) {
    match (base, patch) {
        (Value::Object(b), Value::Object(p)) => {
            for (k, v) in p {
                if v.is_object() && b.get(k).map(|x| x.is_object()).unwrap_or(false) {
                    merge_json(b.get_mut(k).unwrap(), v);
                } else {
                    b.insert(k.clone(), v.clone());
                }
            }
        }
        (b, p) => *b = p.clone(),
    }
}

fn setting(app: &AppHandle, key: &str) -> Value {
    let st = app.state::<AppState>();
    let s = st.settings.lock().unwrap_or_else(|p| p.into_inner());
    s.get(key).cloned().unwrap_or(Value::Null)
}

/// Messages to show in the main window once it has loaded (startup problems, recoveries).
static NOTICES: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn add_notice(msg: String) {
    capture::lock(&NOTICES).push(msg);
}

#[tauri::command]
fn take_notices() -> Vec<String> {
    std::mem::take(&mut *capture::lock(&NOTICES))
}

/// Free bytes on the volume holding `path`.
fn free_bytes(path: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return None;
    }
    Some(st.f_bavail as u64 * st.f_frsize as u64)
}

/// Stop recording when less than this is left on disk.
const MIN_FREE_BYTES: u64 = 1_000_000_000;

/// Makes sure recordings can be written before anything visible happens.
fn check_output_dir(app: &AppHandle) -> Result<PathBuf, String> {
    let dir = output_dir(app);
    let probe = dir.join(".cuecast-write-test");
    if std::fs::create_dir_all(&dir).is_err() || std::fs::write(&probe, b"ok").is_err() {
        return Err(format!(
            "Cuecast can’t save to “{}”. The folder may be on a disconnected drive or read-only. Choose another folder in Settings.",
            dir.display()
        ));
    }
    let _ = std::fs::remove_file(&probe);
    if let Some(free) = free_bytes(&dir) {
        if free < 2 * MIN_FREE_BYTES {
            return Err(format!(
                "There’s only {:.1} GB free on the disk where recordings are saved. Free up some space (at least 2 GB) and try again.",
                free as f64 / 1e9
            ));
        }
    }
    Ok(dir)
}

fn output_dir(app: &AppHandle) -> PathBuf {
    let dir = setting(app, "output_dir")
        .as_str()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(default_settings()["output_dir"].as_str().unwrap()));
    let _ = std::fs::create_dir_all(&dir);
    dir
}

// ---------------------------------------------------------------------------
// Settings commands
// ---------------------------------------------------------------------------

#[tauri::command]
fn get_settings(state: tauri::State<'_, AppState>) -> Value {
    state.settings.lock().unwrap_or_else(|p| p.into_inner()).clone()
}

#[tauri::command]
fn set_settings(app: AppHandle, state: tauri::State<'_, AppState>, patch: Value) -> Value {
    let full = {
        let mut s = state.settings.lock().unwrap_or_else(|p| p.into_inner());
        merge_json(&mut s, &patch);
        s.clone()
    };
    if let Ok(text) = serde_json::to_string_pretty(&full) {
        // Write-then-rename so a crash mid-write can never corrupt the settings.
        let tmp = state.settings_path.with_extension("json.tmp");
        if std::fs::write(&tmp, text).is_ok() {
            let _ = std::fs::rename(&tmp, &state.settings_path);
        }
    }
    let _ = app.emit("settings-changed", json!({ "settings": full, "patch": patch }));
    full
}

// ---------------------------------------------------------------------------
// Sources / devices / permissions
// ---------------------------------------------------------------------------

#[tauri::command]
async fn list_sources() -> Result<capture::Sources, String> {
    tauri::async_runtime::spawn_blocking(capture::list_sources)
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn thumbnail(kind: String, id: u32, max_width: Option<f64>) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || capture::thumbnail(&kind, id, max_width.unwrap_or(320.0)))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn list_devices() -> media::Devices {
    tauri::async_runtime::spawn_blocking(media::list_devices)
        .await
        .unwrap_or(media::Devices { microphones: vec![], cameras: vec![] })
}

#[tauri::command]
fn get_permissions() -> media::Permissions {
    media::permissions()
}

#[tauri::command]
async fn request_permission(kind: String) -> bool {
    tauri::async_runtime::spawn_blocking(move || media::request_permission(&kind))
        .await
        .unwrap_or(false)
}

#[tauri::command]
fn open_privacy_settings(kind: String) {
    let anchor = match kind.as_str() {
        "microphone" => "Privacy_Microphone",
        "camera" => "Privacy_Camera",
        _ => "Privacy_ScreenCapture",
    };
    let _ = std::process::Command::new("open")
        .arg(format!("x-apple.systempreferences:com.apple.preference.security?{anchor}"))
        .status();
}

// ---------------------------------------------------------------------------
// Camera bubble
// ---------------------------------------------------------------------------

fn camera_dims(app: &AppHandle) -> (f64, f64) {
    let size = setting(app, "camera_size").as_f64().unwrap_or(220.0).clamp(120.0, 480.0);
    let shape = setting(app, "camera_shape").as_str().unwrap_or("circle").to_string();
    match shape.as_str() {
        "wide" => (size * 16.0 / 9.0, size),
        _ => (size, size),
    }
}

#[tauri::command]
fn open_camera(app: AppHandle) -> Result<(), String> {
    let (w, h) = camera_dims(&app);
    if let Some(win) = app.get_webview_window("camera") {
        let _ = win.set_size(LogicalSize::new(w, h));
        let _ = win.show();
        return Ok(());
    }
    let display_id = setting(&app, "display_id").as_u64().map(|v| v as u32);
    let (dx, dy, _dw, dh) = native::display_bounds(display_id);
    WebviewWindowBuilder::new(&app, "camera", WebviewUrl::App("camera.html".into()))
        .title("Camera")
        .inner_size(w, h)
        .position(dx + 48.0, dy + dh - h - 110.0)
        .transparent(true)
        .decorations(false)
        .shadow(false)
        .resizable(false)
        .always_on_top(true)
        .skip_taskbar(true)
        .visible_on_all_workspaces(true)
        .focused(false)
        .accept_first_mouse(true)
        .build()
        .map_err(|e| e.to_string())?;
    make_overlay(
        &app,
        "camera",
        OverlayOptions { exclude_from_capture: false, level: LEVEL_STATUS, click_through: false },
    );
    Ok(())
}

#[tauri::command]
fn close_camera(app: AppHandle) {
    if let Some(w) = app.get_webview_window("camera") {
        let _ = w.close();
    }
}

#[tauri::command]
fn resize_camera(app: AppHandle) {
    let (w, h) = camera_dims(&app);
    if let Some(win) = app.get_webview_window("camera") {
        let _ = win.set_size(LogicalSize::new(w, h));
    }
}

// ---------------------------------------------------------------------------
// Teleprompter
// ---------------------------------------------------------------------------

#[tauri::command]
fn open_prompter(app: AppHandle) -> Result<(), String> {
    // While recording, keep keyboard focus in the app being presented (e.g. Keynote).
    let recording = capture::is_recording() || app.state::<AppState>().busy.load(Ordering::SeqCst);
    if let Some(win) = app.get_webview_window("prompter") {
        let _ = win.show();
        if !recording {
            let _ = win.set_focus();
        }
        let _ = app.emit("prompter-visibility", true);
        return Ok(());
    }
    let p = setting(&app, "prompter");
    let w = p["width"].as_f64().unwrap_or(640.0);
    let h = p["height"].as_f64().unwrap_or(260.0);
    let display_id = setting(&app, "display_id").as_u64().map(|v| v as u32);
    let (dx, dy, dw, _dh) = native::display_bounds(display_id);
    WebviewWindowBuilder::new(&app, "prompter", WebviewUrl::App("prompter.html".into()))
        .title("Teleprompter")
        .inner_size(w, h)
        .min_inner_size(320.0, 140.0)
        .position(dx + (dw - w) / 2.0, dy + 38.0)
        .transparent(true)
        .decorations(false)
        .shadow(false)
        .resizable(true)
        .always_on_top(true)
        .skip_taskbar(true)
        .visible_on_all_workspaces(true)
        .accept_first_mouse(true)
        .focused(!recording)
        .build()
        .map_err(|e| e.to_string())?;
    make_overlay(
        &app,
        "prompter",
        OverlayOptions { exclude_from_capture: true, level: LEVEL_STATUS, click_through: false },
    );
    let _ = app.emit("prompter-visibility", true);
    Ok(())
}

#[tauri::command]
fn close_prompter(app: AppHandle) {
    // Hidden, not destroyed, so the reading position survives hide/show.
    if let Some(w) = app.get_webview_window("prompter") {
        let _ = app.emit("prompter-control", "pause");
        let _ = w.hide();
    }
    let _ = app.emit("prompter-visibility", false);
}

fn prompter_visible(app: &AppHandle) -> bool {
    app.get_webview_window("prompter")
        .map(|w| w.is_visible().unwrap_or(false))
        .unwrap_or(false)
}

#[tauri::command]
fn toggle_prompter(app: AppHandle) -> Result<(), String> {
    if prompter_visible(&app) {
        close_prompter(app);
        Ok(())
    } else {
        open_prompter(app)
    }
}

#[tauri::command]
fn prompter_control(app: AppHandle, action: String) {
    let _ = app.emit("prompter-control", action);
}

// ---------------------------------------------------------------------------
// Area selection
// ---------------------------------------------------------------------------

#[tauri::command]
fn select_area(app: AppHandle, display_id: Option<u32>) -> Result<(), String> {
    if let Some(w) = app.get_webview_window("area") {
        let _ = w.close();
    }
    let (dx, dy, dw, dh) = native::display_bounds(display_id);
    let id = display_id.unwrap_or_else(|| objc2_core_graphics::CGMainDisplayID());
    WebviewWindowBuilder::new(&app, "area", WebviewUrl::App(format!("area.html?display={id}").into()))
        .title("Select Area")
        .inner_size(dw, dh)
        .position(dx, dy)
        .transparent(true)
        .decorations(false)
        .shadow(false)
        .resizable(false)
        .always_on_top(true)
        .skip_taskbar(true)
        .focused(true)
        .accept_first_mouse(true)
        .build()
        .map_err(|e| e.to_string())?;
    make_overlay(
        &app,
        "area",
        OverlayOptions { exclude_from_capture: true, level: LEVEL_SCREENSAVER, click_through: false },
    );
    if let Some(main) = app.get_webview_window("main") {
        let _ = main.hide();
    }
    if let Some(w) = app.get_webview_window("area") {
        let _ = w.set_focus();
    }
    Ok(())
}

#[tauri::command]
fn finish_area(app: AppHandle, area: Option<Value>) {
    if let Some(w) = app.get_webview_window("area") {
        let _ = w.close();
    }
    show_main(&app);
    let _ = app.emit("area-selected", area);
}

// ---------------------------------------------------------------------------
// Recording
// ---------------------------------------------------------------------------

fn show_main(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
    }
}

fn close_window(app: &AppHandle, label: &str) {
    if let Some(w) = app.get_webview_window(label) {
        let _ = w.close();
    }
}

fn recording_display(args: &StartArgs) -> Option<u32> {
    args.req.display_id
}

fn show_hud(app: &AppHandle, display_id: Option<u32>) {
    close_window(app, "hud");
    let (dx, dy, dw, dh) = native::display_bounds(display_id);
    let (w, h) = (440.0, 64.0);
    if WebviewWindowBuilder::new(app, "hud", WebviewUrl::App("hud.html".into()))
        .title("Recording")
        .inner_size(w, h)
        .position(dx + (dw - w) / 2.0, dy + dh - h - 96.0)
        .transparent(true)
        .decorations(false)
        .shadow(false)
        .resizable(false)
        .always_on_top(true)
        .skip_taskbar(true)
        .visible_on_all_workspaces(true)
        .focused(false)
        .accept_first_mouse(true)
        .build()
        .is_ok()
    {
        make_overlay(
            app,
            "hud",
            OverlayOptions { exclude_from_capture: true, level: LEVEL_STATUS + 1, click_through: false },
        );
    }
}

fn show_area_frame(app: &AppHandle, display_id: Option<u32>, area: &capture::Area) {
    close_window(app, "frame");
    let (dx, dy, _, _) = native::display_bounds(display_id);
    let pad = 6.0;
    if WebviewWindowBuilder::new(app, "frame", WebviewUrl::App("frame.html".into()))
        .title("Area")
        .inner_size(area.width + pad * 2.0, area.height + pad * 2.0)
        .position(dx + area.x - pad, dy + area.y - pad)
        .transparent(true)
        .decorations(false)
        .shadow(false)
        .resizable(false)
        .always_on_top(true)
        .skip_taskbar(true)
        .visible_on_all_workspaces(true)
        .focused(false)
        .build()
        .is_ok()
    {
        make_overlay(
            app,
            "frame",
            OverlayOptions { exclude_from_capture: true, level: LEVEL_FLOATING, click_through: true },
        );
    }
}

/// Set by ⌘⇧9 / the menu bar during the countdown to cancel the start.
static CANCEL_COUNTDOWN: AtomicBool = AtomicBool::new(false);

/// Shows the countdown. Returns false if the user cancelled it.
fn run_countdown(app: &AppHandle, seconds: u32, display_id: Option<u32>) -> bool {
    if seconds == 0 {
        return !CANCEL_COUNTDOWN.load(Ordering::SeqCst);
    }
    let (dx, dy, dw, dh) = native::display_bounds(display_id);
    let size = 260.0;
    if WebviewWindowBuilder::new(app, "countdown", WebviewUrl::App(format!("countdown.html?n={seconds}").into()))
        .title("Countdown")
        .inner_size(size, size)
        .position(dx + (dw - size) / 2.0, dy + (dh - size) / 2.0)
        .transparent(true)
        .decorations(false)
        .shadow(false)
        .resizable(false)
        .always_on_top(true)
        .skip_taskbar(true)
        .visible_on_all_workspaces(true)
        .focused(false)
        .build()
        .is_ok()
    {
        make_overlay(
            app,
            "countdown",
            OverlayOptions { exclude_from_capture: true, level: LEVEL_SCREENSAVER, click_through: true },
        );
    }
    let end = std::time::Instant::now() + Duration::from_millis(seconds as u64 * 1000 + 150);
    while std::time::Instant::now() < end {
        if CANCEL_COUNTDOWN.load(Ordering::SeqCst) {
            close_window(app, "countdown");
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    close_window(app, "countdown");
    // Let the countdown window disappear before the first frame.
    std::thread::sleep(Duration::from_millis(120));
    !CANCEL_COUNTDOWN.load(Ordering::SeqCst)
}

fn new_output_path(app: &AppHandle, format: &str) -> PathBuf {
    let ext = if format == "mov" { "mov" } else { "mp4" };
    let stamp = chrono::Local::now().format("%Y-%m-%d at %H.%M.%S");
    let dir = output_dir(app);
    let mut path = dir.join(format!("Cuecast {stamp}.{ext}"));
    let mut i = 2;
    while path.exists() {
        path = dir.join(format!("Cuecast {stamp} ({i}).{ext}"));
        i += 1;
    }
    path
}

/// ⌘⇧8 (pause) and ⌘⇧0 (prompter) are only claimed while recording, so they
/// don't steal those keys from other apps (e.g. Google Docs) the rest of the time.
fn set_recording_shortcuts(app: &AppHandle, recording: bool) {
    let gs = app.global_shortcut();
    for sc in [pause_shortcut(), prompter_shortcut()] {
        if recording {
            if !gs.is_registered(sc) {
                if let Err(e) = gs.register(sc) {
                    log::warn!("could not register shortcut {sc:?}: {e}");
                }
            }
        } else {
            let _ = gs.unregister(sc);
        }
    }
}

fn record_shortcut() -> Shortcut {
    Shortcut::new(Some(Modifiers::SUPER | Modifiers::SHIFT), Code::Digit9)
}
fn pause_shortcut() -> Shortcut {
    Shortcut::new(Some(Modifiers::SUPER | Modifiers::SHIFT), Code::Digit8)
}
fn prompter_shortcut() -> Shortcut {
    Shortcut::new(Some(Modifiers::SUPER | Modifiers::SHIFT), Code::Digit0)
}

fn set_tray_recording(app: &AppHandle, recording: bool) {
    set_recording_shortcuts(app, recording);
    let st = app.state::<AppState>();
    if let Some(tray) = st.tray.lock().unwrap_or_else(|p| p.into_inner()).as_ref() {
        if !recording {
            let _ = tray.set_title(None::<&str>);
        }
        let _ = tray.set_tooltip(Some(if recording { "Cuecast — recording" } else { "Cuecast" }));
    }
    if let Some(item) = TRAY_RECORD_ITEM.lock().unwrap_or_else(|p| p.into_inner()).as_ref() {
        let _ = item.0.set_text(if recording { "Stop Recording   ⌘⇧9" } else { "Start Recording   ⌘⇧9" });
    }
    if let Some(item) = TRAY_PAUSE_ITEM.lock().unwrap_or_else(|p| p.into_inner()).as_ref() {
        let _ = item.0.set_enabled(recording);
        let _ = item.0.set_text("Pause Recording   ⌘⇧8");
    }
}

static TRAY_RECORD_ITEM: Mutex<Option<capture::SendBox<MenuItem<tauri::Wry>>>> = Mutex::new(None);
static TRAY_PAUSE_ITEM: Mutex<Option<capture::SendBox<MenuItem<tauri::Wry>>>> = Mutex::new(None);

fn set_tray_paused(_app: &AppHandle, paused: bool) {
    if let Some(item) = TRAY_PAUSE_ITEM.lock().unwrap_or_else(|p| p.into_inner()).as_ref() {
        let _ = item.0.set_text(if paused { "Resume Recording   ⌘⇧8" } else { "Pause Recording   ⌘⇧8" });
    }
}

/// Warning from the current recording (e.g. started without the microphone).
static WARNING: Mutex<Option<String>> = Mutex::new(None);
const CANCELLED: &str = "\u{0}cancelled";

fn start_flow(app: AppHandle, args: StartArgs) -> Result<String, String> {
    let st = app.state::<AppState>();
    if FINALIZING.load(Ordering::SeqCst) {
        return Err("Cuecast is still saving the previous recording. Try again in a moment.".into());
    }
    if capture::is_recording() || st.busy.swap(true, Ordering::SeqCst) {
        return Err("Cuecast is already recording".into());
    }
    CANCEL_COUNTDOWN.store(false, Ordering::SeqCst);
    // A panic must never leave the app "busy" with its window hidden.
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| start_inner(&app, &args)))
        .unwrap_or_else(|_| Err("Something went wrong while starting the recording. Please try again.".into()));
    st.busy.store(false, Ordering::SeqCst);
    if let Err(e) = &result {
        desktop::restore_icons();
        close_window(&app, "countdown");
        if !QUITTING.load(Ordering::SeqCst) {
            show_main(&app);
        }
        if e == CANCELLED {
            let _ = app.emit("recording-state", json!({ "state": "idle", "cancelled": true }));
        } else {
            log::error!("start failed: {e}");
            let _ = app.emit("recording-state", json!({ "state": "idle", "error": e }));
        }
    }
    result
}

fn start_inner(app: &AppHandle, args: &StartArgs) -> Result<String, String> {
    let app = app.clone();
    let st = app.state::<AppState>();
    {
        if !media::permissions().screen {
            media::request_permission("screen");
            return Err("Cuecast needs Screen Recording permission. Enable it in System Settings → Privacy & Security → Screen & System Audio Recording, then quit and reopen Cuecast.".into());
        }
        check_output_dir(&app)?;
        *capture::lock(&WARNING) = None;
        *st.last_start.lock().unwrap_or_else(|p| p.into_inner()) = Some(args.clone());
        st.discard.store(false, Ordering::SeqCst);
        st.restart.store(false, Ordering::SeqCst);

        let display_id = recording_display(&args);
        if let Some(main) = app.get_webview_window("main") {
            let _ = main.hide();
        }
        if args.hide_icons {
            desktop::hide_icons();
        }
        if args.camera && app.get_webview_window("camera").is_none() {
            let _ = open_camera(app.clone());
            std::thread::sleep(Duration::from_millis(400));
        }
        if !args.camera {
            close_window(&app, "camera");
        }
        let _ = app.emit("recording-state", json!({ "state": "countdown" }));
        if !run_countdown(&app, args.countdown, display_id) {
            return Err(CANCELLED.into());
        }

        if args.camera && args.req.mode == "window" {
            place_camera_in_window(&app, args.req.window_id);
        }
        let camera_id = if args.camera { native::window_number(&app, "camera") } else { None };
        let path = new_output_path(&app, &args.req.format);
        let req = args.req.clone();
        if let Some(w) = capture::start(&req, &path, camera_id)? {
            *capture::lock(&WARNING) = Some(w);
        }
        log::info!("recording started: mode={} res={} fps={} codec={}", req.mode, req.resolution, req.fps, req.codec);

        show_hud(&app, display_id);
        if req.mode == "area" {
            if let Some(area) = &req.area {
                show_area_frame(&app, display_id, area);
            }
        }
        set_tray_recording(&app, true);
        let _ = app.emit(
            "recording-state",
            json!({ "state": "recording", "path": path.to_string_lossy() }),
        );
        if args.prompter_auto && prompter_visible(&app) {
            let _ = app.emit("prompter-control", "play");
        }
        spawn_ticker(app.clone(), capture::generation(), path.clone());
        if args.camera && req.mode == "window" {
            spawn_window_follow(app.clone(), capture::generation());
        }
        Ok(path.to_string_lossy().to_string())
    }
}

fn rotate_every() -> f64 {
    #[cfg(debug_assertions)]
    if let Some(v) = std::env::var("CUECAST_ROTATE_SECS").ok().and_then(|v| v.parse().ok()) {
        return v;
    }
    300.0
}

/// Puts the camera bubble in the bottom-left corner of the recorded window,
/// so it is inside the video.
fn place_camera_in_window(app: &AppHandle, window_id: Option<u32>) {
    let (Some(id), Some(cam)) = (window_id, app.get_webview_window("camera")) else { return };
    let Some((x, y, _w, h)) = capture::window_frame(id) else { return };
    let (_cw, ch) = camera_dims(app);
    let _ = cam.set_position(tauri::LogicalPosition::new(x + 24.0, y + h - ch - 24.0));
    std::thread::sleep(Duration::from_millis(150));
}

/// Keeps a window + camera recording aimed at the window (and the bubble on it).
fn spawn_window_follow(app: AppHandle, generation: u64) {
    std::thread::spawn(move || {
        while capture::is_recording() && capture::generation() == generation {
            if let Some((dx, dy)) = capture::follow_tick() {
                if let Some(cam) = app.get_webview_window("camera") {
                    if let (Ok(pos), Ok(scale)) = (cam.outer_position(), cam.scale_factor()) {
                        let p = pos.to_logical::<f64>(scale);
                        let _ = cam.set_position(tauri::LogicalPosition::new(p.x + dx, p.y + dy));
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    });
}

/// Updates the timer and watches free disk space for one session.
fn spawn_ticker(app: AppHandle, generation: u64, path: PathBuf) {
    std::thread::spawn(move || {
        let mut n = 0u32;
        while capture::is_recording() && capture::generation() == generation {
            let secs = capture::recorded_seconds();
            let _ = app.emit("recording-tick", secs);
            n += 1;
            // Start a new file every few minutes (seamlessly) so a crash or power
            // loss can only cost the last chunk.
            if n % 4 == 0 && !capture::is_stopping() && capture::live_segment_seconds() > rotate_every() {
                match capture::rotate() {
                    Ok(()) => log::info!("continued recording in a new chunk"),
                    Err(e) => log::warn!("{e}"),
                }
            }
            if n % 10 == 0 && !capture::is_stopping() {
                let dir = path.parent().unwrap_or(Path::new("/"));
                if free_bytes(dir).map(|f| f < MIN_FREE_BYTES).unwrap_or(false) {
                    log::error!("disk almost full; stopping recording");
                    capture::set_error("Your disk is almost full, so Cuecast stopped the recording to keep it safe. Everything up to that point was saved.".into());
                    let _ = stop_flow(&app);
                }
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    });
}

#[tauri::command]
async fn start_recording(app: AppHandle, args: StartArgs) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || start_flow(app, args))
        .await
        .map_err(|e| e.to_string())?
}

/// True from the moment a session is taken until its file is finalized.
static FINALIZING: AtomicBool = AtomicBool::new(false);
/// Set once the user asked to quit; suppresses restarts and window juggling.
static QUITTING: AtomicBool = AtomicBool::new(false);

/// If session `generation` hasn't reported back after `delay`, finish it anyway.
/// Scoped to one session so it can never end a newer recording.
fn spawn_fallback(app: &AppHandle, generation: u64, delay: Duration) {
    let app = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(delay);
        if let Some(session) = capture::take_session_if(generation) {
            log::warn!("recording output did not report back; finalizing anyway");
            finalize_session(&app, session);
        }
    });
}

fn stop_flow(app: &AppHandle) -> Result<(), String> {
    if !capture::is_recording() {
        return Err("Not recording".into());
    }
    let generation = capture::generation();
    if !app.state::<AppState>().discard.load(Ordering::SeqCst) {
        let _ = app.emit("recording-state", json!({ "state": "processing" }));
    }
    close_window(app, "hud");
    close_window(app, "frame");
    let _ = app.emit("prompter-control", "pause");
    if let Err(e) = capture::stop() {
        log::error!("stop: {e}");
        capture::set_error(e);
    }
    // Started only once the stream has stopped, so it never touches a file
    // that is still being written. Normally `Finished` arrives well before this.
    spawn_fallback(app, generation, Duration::from_secs(8));
    Ok(())
}

#[tauri::command]
async fn stop_recording(app: AppHandle) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || stop_flow(&app))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn discard_recording(app: AppHandle) -> Result<(), String> {
    app.state::<AppState>().discard.store(true, Ordering::SeqCst);
    tauri::async_runtime::spawn_blocking(move || stop_flow(&app))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn restart_recording(app: AppHandle) -> Result<(), String> {
    let st = app.state::<AppState>();
    st.discard.store(true, Ordering::SeqCst);
    st.restart.store(true, Ordering::SeqCst);
    tauri::async_runtime::spawn_blocking(move || stop_flow(&app))
        .await
        .map_err(|e| e.to_string())?
}

fn pause_flow(app: &AppHandle) -> Result<(), String> {
    capture::pause()?;
    let _ = app.emit("prompter-control", "pause");
    set_tray_paused(app, true);
    let _ = app.emit("recording-state", json!({ "state": "paused", "seconds": capture::recorded_seconds() }));
    Ok(())
}

fn resume_flow(app: &AppHandle) -> Result<(), String> {
    capture::resume()?;
    set_tray_paused(app, false);
    let auto = app
        .state::<AppState>()
        .last_start
        .lock()
        .unwrap()
        .as_ref()
        .map(|a| a.prompter_auto)
        .unwrap_or(false);
    if auto && prompter_visible(app) {
        let _ = app.emit("prompter-control", "play");
    }
    let _ = app.emit("recording-state", json!({ "state": "recording", "seconds": capture::recorded_seconds() }));
    Ok(())
}

fn toggle_pause_flow(app: &AppHandle) -> Result<(), String> {
    if !capture::is_recording() {
        return Err("Not recording".into());
    }
    if capture::is_paused() {
        resume_flow(app)
    } else {
        pause_flow(app)
    }
}

#[tauri::command]
async fn pause_recording(app: AppHandle) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || pause_flow(&app))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn resume_recording(app: AppHandle) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || resume_flow(&app))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn toggle_pause(app: AppHandle) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || toggle_pause_flow(&app))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
fn recording_status(app: AppHandle) -> Value {
    let state = if capture::is_recording() {
        if capture::is_paused() { "paused" } else { "recording" }
    } else if FINALIZING.load(Ordering::SeqCst) {
        "processing"
    } else if app.state::<AppState>().busy.load(Ordering::SeqCst) {
        "countdown"
    } else {
        "idle"
    };
    json!({
        "state": state,
        "prompter_open": prompter_visible(&app),
        "recording": capture::is_recording(),
        "paused": capture::is_paused(),
        "seconds": capture::recorded_seconds(),
        "path": capture::current_path().map(|p| p.to_string_lossy().to_string()),
    })
}

/// Called when the recording output reports that the last segment is written.
fn finish_recording(app: &AppHandle, generation: u64) {
    if let Some(session) = capture::take_session_if(generation) {
        finalize_session(app, session);
    }
}

/// Joins segments, mixes audio and reports back. Runs once per session.
fn finalize_session(app: &AppHandle, (path, segments, cuts): (PathBuf, Vec<PathBuf>, Vec<Option<f64>>)) {
    FINALIZING.store(true, Ordering::SeqCst);
    let app = app.clone();
    std::thread::spawn(move || {
        let st = app.state::<AppState>();
        let mut error = capture::take_error();
        close_window(&app, "hud");
        close_window(&app, "frame");
        set_tray_recording(&app, false);
        desktop::restore_icons();
        let _ = app.emit("prompter-control", "pause");

        let discard = st.discard.swap(false, Ordering::SeqCst);
        let restart = st.restart.swap(false, Ordering::SeqCst);
        let mut exists = false;
        // Separately recorded system audio / microphone (custom volumes).
        sideaudio::end_all();
        let sides = sideaudio::take();
        if !discard {
            let (sys_gain, mic_gain) = sideaudio::gains();
            for (i, seg) in segments.iter().enumerate() {
                let Some(Some(side)) = sides.get(i) else { continue };
                if media::playable_seconds(seg) <= 0.0 {
                    continue;
                }
                #[cfg(debug_assertions)]
                if let Ok(dir) = std::env::var("CUECAST_SELFTEST_KEEP_ORIGINAL") {
                    let _ = std::fs::copy(seg, std::path::Path::new(&dir).join(format!("orig{}.mp4", i + 1)));
                    for f in side.files() {
                        let _ = std::fs::copy(&f, std::path::Path::new(&dir).join(format!("side{}-{}", i + 1, f.file_name().and_then(|n| n.to_str()).unwrap_or("x").rsplit('.').nth(1).unwrap_or("x"))));
                    }
                }
                match media::remix_audio(seg, side, sys_gain, mic_gain) {
                    Ok(()) => log::info!("applied volumes to part {} (system {:.0}%, mic {:.0}%)", i + 1, sys_gain * 100.0, mic_gain * 100.0),
                    Err(e) => {
                        log::error!("volumes: {e}");
                        let _ = capture::lock(&WARNING).get_or_insert("The volume settings couldn’t be applied, so the recording uses the original audio levels.".into());
                    }
                }
            }
        }
        for side in sides.iter().flatten() {
            for f in side.files() {
                let _ = std::fs::remove_file(f);
            }
        }
        if discard {
            for seg in &segments {
                let _ = std::fs::remove_file(seg);
            }
        } else {
            let _ = app.emit("recording-state", json!({ "state": "processing" }));
            let total: u64 = segments.iter().filter_map(|s| std::fs::metadata(s).ok()).map(|m| m.len()).sum();
            let room = path.parent().and_then(free_bytes).map(|f| f > total + total / 10).unwrap_or(true);
            let result = if segments.len() > 1 && !room {
                // Not enough space to join: keep the parts as separate, playable files.
                media::keep_parts(&segments, &path);
                Err("There wasn’t enough free disk space to join the paused parts, so each part was saved as a separate file.".to_string())
            } else {
                let secs: Vec<String> = segments.iter().map(|p| format!("{:.2}s", media::playable_seconds(p))).collect();
                log::info!("finalizing {} segment(s): {}", segments.len(), secs.join(", "));
                media::finalize_segments_cut(&segments, &cuts, &path)
            };
            let _ = std::fs::remove_file(capture::cuts_path(&path));
            if let Err(e) = result {
                log::error!("finalize: {e}");
                error.get_or_insert(e);
            }
            exists = media::playable_seconds(&path) > 0.0;
            if !exists && path.exists() {
                error.get_or_insert("The recording file couldn’t be completed and may not play.".into());
            }
        }
        if path.exists() {
            if exists {
                match media::merge_audio_tracks(&path) {
                    Ok(true) => log::info!("mixed system audio + microphone into one track"),
                    Ok(false) => {}
                    Err(e) => log::error!("audio mix: {e}"),
                }
            }
            media::make_visible(&path);
        }
        let warning = capture::lock(&WARNING).take();

        if restart && !QUITTING.load(Ordering::SeqCst) {
            FINALIZING.store(false, Ordering::SeqCst);
            let args = st.last_start.lock().unwrap_or_else(|p| p.into_inner()).clone();
            if let Some(args) = args {
                let app2 = app.clone();
                std::thread::spawn(move || {
                    let _ = start_flow(app2, args);
                });
                return;
            }
        }

        FINALIZING.store(false, Ordering::SeqCst);
        if !QUITTING.load(Ordering::SeqCst) {
            show_main(&app);
        }
        log::info!("recording finished: saved={} discarded={} error={:?}", !discard && exists, discard, error);
        let _ = app.emit(
            "recording-state",
            json!({
                "state": "idle",
                "finished": !discard && exists,
                "discarded": discard,
                "path": path.to_string_lossy(),
                "error": error,
                "warning": warning,
            }),
        );
    });
}

fn toggle_recording_from_anywhere(app: &AppHandle) {
    let starting = app.state::<AppState>().busy.load(Ordering::SeqCst);
    if capture::is_recording() {
        let app = app.clone();
        std::thread::spawn(move || {
            let _ = stop_flow(&app);
        });
    } else if starting {
        // Pressed again during the countdown: cancel.
        CANCEL_COUNTDOWN.store(true, Ordering::SeqCst);
    } else if !FINALIZING.load(Ordering::SeqCst) {
        // The main window starts the recording with its current settings
        // (it hides itself), so don't flash it on screen here.
        let _ = app.emit("shortcut-start", ());
    }
}

/// Quits after the current recording (if any) is safely written to disk.
fn graceful_quit(app: &AppHandle) {
    if QUITTING.swap(true, Ordering::SeqCst) {
        return;
    }
    CANCEL_COUNTDOWN.store(true, Ordering::SeqCst);
    let app = app.clone();
    std::thread::spawn(move || {
        if capture::is_recording() {
            log::info!("quit requested while recording; saving first");
            let _ = stop_flow(&app);
        }
        // Stopping takes seconds; joining a long paused recording can take minutes.
        // Never cut a save short — that is exactly what would lose the recording.
        let stop_deadline = std::time::Instant::now() + Duration::from_secs(30);
        while (capture::is_recording() && std::time::Instant::now() < stop_deadline)
            || FINALIZING.load(Ordering::SeqCst)
            || app.state::<AppState>().busy.load(Ordering::SeqCst)
        {
            std::thread::sleep(Duration::from_millis(100));
        }
        desktop::restore_icons();
        EXIT_OK.store(true, Ordering::SeqCst);
        app.exit(0);
    });
}

/// Set right before we exit on purpose, so the quit is no longer intercepted.
static EXIT_OK: AtomicBool = AtomicBool::new(false);
static APP_HANDLE: std::sync::OnceLock<AppHandle> = std::sync::OnceLock::new();

/// True while quitting now would lose (part of) a recording.
fn must_save_before_quit() -> bool {
    !EXIT_OK.load(Ordering::SeqCst)
        && (capture::is_recording() || FINALIZING.load(Ordering::SeqCst))
}

/// `applicationShouldTerminate:` for the app delegate. Tauri's delegate doesn't
/// implement it, so ⌘Q, Dock → Quit, logout and restart would kill the process
/// immediately and lose the recording. We cancel that, save, then quit.
extern "C" fn should_terminate(
    _this: *mut objc2::runtime::AnyObject,
    _cmd: objc2::runtime::Sel,
    _sender: *mut objc2::runtime::AnyObject,
) -> usize {
    const TERMINATE_CANCEL: usize = 0;
    const TERMINATE_NOW: usize = 1;
    let intercept = std::panic::catch_unwind(|| {
        if must_save_before_quit() {
            if let Some(app) = APP_HANDLE.get() {
                graceful_quit(app);
                return true;
            }
        }
        false
    })
    .unwrap_or(false);
    if intercept { TERMINATE_CANCEL } else { TERMINATE_NOW }
}

fn install_quit_guard() {
    use objc2::runtime::{AnyClass, Sel};
    unsafe {
        let Some(cls) = AnyClass::get(c"TaoAppDelegateParent") else {
            log::warn!("app delegate class not found; quit guard not installed");
            return;
        };
        let sel = Sel::register(c"applicationShouldTerminate:");
        let imp: objc2::runtime::Imp = std::mem::transmute(
            should_terminate as extern "C" fn(_, _, _) -> usize,
        );
        let added = objc2::ffi::class_addMethod(
            cls as *const AnyClass as *mut AnyClass,
            sel,
            imp,
            c"Q@:@".as_ptr(),
        );
        if !added.as_bool() {
            log::warn!("could not add applicationShouldTerminate:");
        }
    }
}

/// Finds recordings left behind by a crash / power loss / force quit and makes
/// them visible again (joining the parts when possible).
fn recover_orphans(app: &AppHandle) {
    let dir = output_dir(app);
    let Ok(rd) = std::fs::read_dir(&dir) else { return };
    let mut groups: std::collections::BTreeMap<String, Vec<(usize, PathBuf)>> = Default::default();
    for entry in rd.flatten() {
        let p = entry.path();
        let name = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        if name.ends_with(".cuts.json") {
            continue; // read below, with its chunks
        }
        if name.contains(".mixing.")
            || name.contains(".joining.")
            || name == ".cuecast-write-test"
            || (name.starts_with('.') && (name.ends_with(".system.m4a") || name.ends_with(".mic.m4a")))
        {
            let _ = std::fs::remove_file(&p); // incomplete temporary copies
            continue;
        }
        // ".{stem}.part{N}.{ext}"
        let Some(rest) = name.strip_prefix('.') else { continue };
        let Some((head, ext)) = rest.rsplit_once('.') else { continue };
        let Some((stem, n)) = head.rsplit_once(".part") else { continue };
        let Ok(n) = n.parse::<usize>() else { continue };
        groups.entry(format!("{stem}.{ext}")).or_default().push((n, p));
    }
    let mut recovered = 0;
    let mut lost = 0;
    for (final_name, mut parts) in groups {
        parts.sort();
        let sidecar = capture::cuts_path(&dir.join(&final_name));
        let saved_cuts: Vec<Option<f64>> = std::fs::read_to_string(&sidecar)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        let _ = std::fs::remove_file(&sidecar);
        // Keep each chunk's cut paired with it (by part number).
        let cut_of = |n: usize| saved_cuts.get(n.wrapping_sub(1)).copied().flatten();
        let mut good_cuts = Vec::new();
        let (good, bad): (Vec<_>, Vec<_>) = parts
            .into_iter()
            .map(|(n, p)| (cut_of(n), p))
            .partition(|(_, p)| media::playable_seconds(p) > 0.0);
        let good: Vec<PathBuf> = good.into_iter().map(|(c, p)| { good_cuts.push(c); p }).collect();
        let bad: Vec<PathBuf> = bad.into_iter().map(|(_, p)| p).collect();
        for p in &bad {
            // The part that was being written when the app died can't be played.
            log::warn!("unrecoverable part: {}", p.display());
            let _ = native::move_to_trash(&p.to_string_lossy());
            lost += 1;
        }
        if good.is_empty() {
            continue;
        }
        let mut target = dir.join(&final_name);
        if target.exists() {
            let stem = final_name.rsplit_once('.').map(|x| x.0).unwrap_or(&final_name).to_string();
            let ext = final_name.rsplit_once('.').map(|x| x.1).unwrap_or("mp4").to_string();
            target = dir.join(format!("{stem} (recovered).{ext}"));
        }
        if let Err(e) = media::finalize_segments_cut(&good, &good_cuts, &target) {
            log::warn!("recovery join: {e}");
        }
        media::make_visible(&target);
        recovered += 1;
    }
    if recovered > 0 {
        log::info!("recovered {recovered} recording(s)");
        add_notice(format!(
            "Cuecast closed unexpectedly last time. {recovered} recording{} {} recovered and saved to your recordings folder{}.",
            if recovered == 1 { "" } else { "s" },
            if recovered == 1 { "was" } else { "were" },
            if lost > 0 { " (the last few seconds before the crash couldn’t be saved)" } else { "" }
        ));
    } else if lost > 0 {
        add_notice("Cuecast closed unexpectedly while recording last time, and that recording couldn’t be saved. The damaged file was moved to the Trash.".into());
    }
}

// ---------------------------------------------------------------------------
// Library
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct RecordingFile {
    name: String,
    path: String,
    size: u64,
    modified: i64,
}

#[tauri::command]
fn list_recordings(app: AppHandle) -> Vec<RecordingFile> {
    let dir = output_dir(&app);
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for entry in rd.flatten() {
            let p = entry.path();
            let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("").to_lowercase();
            let fname = p.file_name().map(|f| f.to_string_lossy().to_string()).unwrap_or_default();
            if !(ext == "mp4" || ext == "mov")
                || fname.starts_with('.')
                || fname.contains(".mixing.")
                || fname.contains(".joining.")
            {
                continue;
            }
            let Ok(meta) = entry.metadata() else { continue };
            let modified = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0);
            out.push(RecordingFile {
                name: p.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default(),
                path: p.to_string_lossy().to_string(),
                size: meta.len(),
                modified,
            });
        }
    }
    out.sort_by(|a, b| b.modified.cmp(&a.modified));
    out
}

#[tauri::command]
async fn recording_meta(path: String) -> media::VideoMeta {
    tauri::async_runtime::spawn_blocking(move || media::video_meta(Path::new(&path)))
        .await
        .unwrap_or(media::VideoMeta { duration: 0.0, width: 0.0, height: 0.0, thumbnail: None })
}

/// Only recordings inside the recordings folder may be opened / revealed / trashed.
fn recording_path(app: &AppHandle, path: &str) -> Result<PathBuf, String> {
    let p = std::fs::canonicalize(path).map_err(|_| "That recording no longer exists.".to_string())?;
    let dir = std::fs::canonicalize(output_dir(app)).map_err(|e| e.to_string())?;
    let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("").to_lowercase();
    if p.starts_with(&dir) && (ext == "mp4" || ext == "mov") {
        Ok(p)
    } else {
        Err("Only recordings in your recordings folder can be opened here.".into())
    }
}

#[tauri::command]
fn open_file(app: AppHandle, path: String) -> Result<(), String> {
    let p = recording_path(&app, &path)?;
    let _ = std::process::Command::new("open").arg(&p).status();
    Ok(())
}

#[tauri::command]
fn reveal_file(app: AppHandle, path: String) -> Result<(), String> {
    let p = recording_path(&app, &path)?;
    let _ = std::process::Command::new("open").arg("-R").arg(&p).status();
    Ok(())
}

#[tauri::command]
fn trash_file(app: AppHandle, path: String) -> Result<(), String> {
    let p = recording_path(&app, &path)?;
    native::move_to_trash(&p.to_string_lossy())
}

/// After a click on the recording bar / camera bubble, give the keyboard back
/// to the app being presented.
#[tauri::command]
fn return_focus(app: AppHandle) {
    if capture::is_recording() {
        let _ = app.run_on_main_thread(native::return_focus);
    }
}

/// Update feed, set at build time: `CUECAST_UPDATE_URL=https://…/latest.json`.
const UPDATE_URL: Option<&str> = option_env!("CUECAST_UPDATE_URL");

fn updater(app: &AppHandle) -> Result<tauri_plugin_updater::Updater, String> {
    use tauri_plugin_updater::UpdaterExt;
    let url = UPDATE_URL.ok_or("Updates aren’t set up in this build.")?;
    app.updater_builder()
        .endpoints(vec![url.parse().map_err(|e: url::ParseError| e.to_string())?])
        .map_err(|e| e.to_string())?
        .build()
        .map_err(|e| e.to_string())
}

/// Returns the new version if one is available.
#[tauri::command]
async fn check_update(app: AppHandle) -> Result<Option<String>, String> {
    if UPDATE_URL.is_none() {
        return Ok(None);
    }
    let update = updater(&app)?.check().await.map_err(|e| e.to_string())?;
    Ok(update.map(|u| u.version))
}

#[tauri::command]
async fn install_update(app: AppHandle) -> Result<(), String> {
    if must_save_before_quit() || app.state::<AppState>().busy.load(Ordering::SeqCst) {
        return Err("Finish the recording before updating.".into());
    }
    let Some(update) = updater(&app)?.check().await.map_err(|e| e.to_string())? else {
        return Err("Cuecast is already up to date.".into());
    };
    log::info!("installing update {}", update.version);
    update
        .download_and_install(|_, _| {}, || {})
        .await
        .map_err(|e| e.to_string())?;
    desktop::restore_icons();
    app.restart();
}

#[tauri::command]
fn updates_enabled() -> bool {
    UPDATE_URL.is_some()
}

#[tauri::command]
fn open_acknowledgements(app: AppHandle) -> Result<(), String> {
    let path = app
        .path()
        .resolve("THIRD_PARTY_LICENSES.txt", tauri::path::BaseDirectory::Resource)
        .map_err(|e| e.to_string())?;
    std::process::Command::new("open").arg("-e").arg(path).status().map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
fn show_main_window(app: AppHandle) {
    show_main(&app);
}

#[tauri::command]
fn relaunch(app: AppHandle) {
    if must_save_before_quit() {
        return;
    }
    desktop::restore_icons();
    app.restart();
}

#[tauri::command]
fn open_log_folder(app: AppHandle) {
    if let Ok(dir) = app.path().app_log_dir() {
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::process::Command::new("open").arg(dir).status();
    }
}

#[tauri::command]
fn open_output_dir(app: AppHandle) {
    let _ = std::process::Command::new("open").arg(output_dir(&app)).status();
}

// ---------------------------------------------------------------------------
// App
// ---------------------------------------------------------------------------

fn build_tray(app: &AppHandle) -> tauri::Result<TrayIcon> {
    let record = MenuItem::with_id(app, "tray-record", "Start Recording   ⌘⇧9", true, None::<&str>)?;
    *TRAY_RECORD_ITEM.lock().unwrap_or_else(|p| p.into_inner()) = Some(capture::SendBox(record.clone()));
    let pause = MenuItem::with_id(app, "tray-pause", "Pause Recording   ⌘⇧8", false, None::<&str>)?;
    *TRAY_PAUSE_ITEM.lock().unwrap_or_else(|p| p.into_inner()) = Some(capture::SendBox(pause.clone()));
    let prompter = MenuItem::with_id(app, "tray-prompter", "Show / Hide Teleprompter", true, None::<&str>)?;
    let show = MenuItem::with_id(app, "tray-show", "Open Cuecast", true, None::<&str>)?;
    let folder = MenuItem::with_id(app, "tray-folder", "Open Recordings Folder", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "tray-quit", "Quit Cuecast", true, None::<&str>)?;
    let menu = Menu::with_items(
        app,
        &[
            &record,
            &pause,
            &prompter,
            &PredefinedMenuItem::separator(app)?,
            &show,
            &folder,
            &PredefinedMenuItem::separator(app)?,
            &quit,
        ],
    )?;
    let icon = tauri::image::Image::from_bytes(include_bytes!("../icons/tray.png"))?;
    TrayIconBuilder::with_id("cuecast-tray")
        .icon_templated(icon)
        .tooltip("Cuecast")
        .menu(&menu)
        .show_menu_on_left_click(true)
        .on_menu_event(|app, event| match event.id().as_ref() {
            "tray-record" => toggle_recording_from_anywhere(app),
            "tray-pause" => {
                let app = app.clone();
                std::thread::spawn(move || {
                    let _ = toggle_pause_flow(&app);
                });
            }
            "tray-prompter" => {
                let _ = toggle_prompter(app.clone());
            }
            "tray-show" => show_main(app),
            "tray-folder" => open_output_dir(app.clone()),
            "tray-quit" => graceful_quit(app),
            _ => {}
        })
        .build(app)
}

/// Developer self-test (debug builds only): `CUECAST_SELFTEST=display|area|window cuecast`
#[cfg(debug_assertions)]
fn selftest(app: AppHandle, mode: String) {
    std::thread::sleep(Duration::from_secs(2));
    let sources = match capture::list_sources() {
        Ok(s) if !s.displays.is_empty() => s,
        other => {
            eprintln!("[selftest] no capturable display: {:?}", other.err());
            app.exit(1);
            return;
        }
    };
    let app2 = app.clone();
    app.listen_any("recording-state", move |e| {
        eprintln!("[selftest] state {}", e.payload());
        if e.payload().contains("\"idle\"") {
            let a = app2.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(500));
                a.exit(0);
            });
        }
    });
    eprintln!("[selftest] {} displays, {} windows", sources.displays.len(), sources.windows.len());
    for w in &sources.windows {
        eprintln!("[selftest] window {} '{}' / {} {}x{}", w.id, w.title, w.app, w.width, w.height);
    }
    let args: StartArgs = serde_json::from_value(json!({
        "mode": mode,
        "display_id": sources.displays[0].id,
        "window_id": std::env::var("CUECAST_SELFTEST_WINDOW_TITLE").ok()
            .and_then(|t| sources.windows.iter().find(|w| w.title.contains(&t)).map(|w| w.id))
            .or(sources.windows.first().map(|w| w.id)),
        "area": { "x": 100, "y": 100, "width": 800, "height": 450 },
        "mic_id": std::env::var("CUECAST_SELFTEST_MIC").unwrap_or_else(|_| "default".into()),
        "system_audio": std::env::var("CUECAST_SELFTEST_SYS").map(|v| v != "0").unwrap_or(true),
        "system_volume": std::env::var("CUECAST_SELFTEST_SYSVOL").ok().and_then(|v| v.parse::<f64>().ok()).unwrap_or(1.0),
        "mic_volume": std::env::var("CUECAST_SELFTEST_MICVOL").ok().and_then(|v| v.parse::<f64>().ok()).unwrap_or(1.0),
        "show_cursor": true,
        "show_clicks": true,
        "fps": 60,
        "codec": "h264",
        "format": "mp4",
        "resolution": std::env::var("CUECAST_SELFTEST_RES").unwrap_or_else(|_| "native".into()),
        "camera": std::env::var("CUECAST_SELFTEST_CAM").is_ok(),
        "hide_icons": false,
        "countdown": 0,
        "prompter_auto": false
    }))
    .unwrap();
    if std::env::var("CUECAST_SELFTEST_NOPROMPTER").is_err() {
        let _ = open_prompter(app.clone());
        std::thread::sleep(Duration::from_millis(800));
    }
    match start_flow(app.clone(), args) {
        Ok(p) => eprintln!("[selftest] recording to {p}"),
        Err(e) => {
            eprintln!("[selftest] start failed: {e}");
            app.exit(1);
            return;
        }
    }
    if std::env::var("CUECAST_SELFTEST_SLEEP").is_ok() {
        // Post "will sleep" inside this process only (other apps never see it).
        std::thread::sleep(Duration::from_secs(2));
        let _ = app.run_on_main_thread(|| unsafe {
            let ws = objc2_app_kit::NSWorkspace::sharedWorkspace();
            ws.notificationCenter().postNotificationName_object(objc2_app_kit::NSWorkspaceWillSleepNotification, None);
        });
        std::thread::sleep(Duration::from_secs(2));
        eprintln!("[selftest] after sleep notification: paused={} at {:.2}s", capture::is_paused(), capture::recorded_seconds());
        eprintln!("[selftest] resume: {:?}", resume_flow(&app));
        std::thread::sleep(Duration::from_secs(2));
        eprintln!("[selftest] stop: {:?}", stop_flow(&app));
        return;
    }
    if std::env::var("CUECAST_SELFTEST_QUIT").is_ok() {
        // Same message the Quit menu item / Dock / logout send.
        std::thread::sleep(Duration::from_secs(3));
        eprintln!("[selftest] sending terminate: at {:.2}s", capture::recorded_seconds());
        let _ = app.run_on_main_thread(|| {
            if let Some(mtm) = objc2::MainThreadMarker::new() {
                objc2_app_kit::NSApplication::sharedApplication(mtm).terminate(None);
            }
        });
        std::thread::sleep(Duration::from_secs(1));
        eprintln!("[selftest] still alive after terminate: recording={} finalizing={}", capture::is_recording(), FINALIZING.load(Ordering::SeqCst));
        return;
    }
    if std::env::var("CUECAST_SELFTEST_PAUSE").is_ok() {
        let beep = || { let _ = std::process::Command::new("afplay").arg("/System/Library/Sounds/Sosumi.aiff").status(); };
        std::thread::sleep(Duration::from_secs(2));
        eprintln!("[selftest] pause: {:?} at {:.2}s", pause_flow(&app), capture::recorded_seconds());
        std::thread::sleep(Duration::from_millis(500));
        beep(); // must NOT be in the video
        std::thread::sleep(Duration::from_millis(1500));
        eprintln!("[selftest] paused={} at {:.2}s", capture::is_paused(), capture::recorded_seconds());
        eprintln!("[selftest] resume: {:?}", resume_flow(&app));
        std::thread::sleep(Duration::from_millis(700));
        beep(); // must be in the video, ~2.7s in
        std::thread::sleep(Duration::from_millis(1000));
        if std::env::var("CUECAST_SELFTEST_PAUSE").as_deref() == Ok("end") {
            eprintln!("[selftest] pause before stop: {:?}", pause_flow(&app));
        }
    } else {
        let secs = std::env::var("CUECAST_SELFTEST_SECS").ok().and_then(|v| v.parse().ok()).unwrap_or(4);
        std::thread::sleep(Duration::from_secs(secs));
    }
    eprintln!("[selftest] recorded {:.2}s", capture::recorded_seconds());
    eprintln!("[selftest] stop: {:?}", stop_flow(&app));
}

fn main() {
    let record_shortcut = record_shortcut();
    let prompter_shortcut = prompter_shortcut();
    let pause_shortcut = pause_shortcut();

    let app = tauri::Builder::default()
        // A second launch just brings the running Cuecast forward.
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            if !capture::is_recording() {
                show_main(app);
            }
        }))
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(
            tauri_plugin_log::Builder::new()
                .clear_targets()
                .target(tauri_plugin_log::Target::new(tauri_plugin_log::TargetKind::LogDir { file_name: None }))
                .target(tauri_plugin_log::Target::new(tauri_plugin_log::TargetKind::Stderr))
                .level(log::LevelFilter::Info)
                .max_file_size(2_000_000)
                .rotation_strategy(tauri_plugin_log::RotationStrategy::KeepOne)
                .build(),
        )
        .plugin(tauri_plugin_dialog::init())
        .plugin(
            tauri_plugin_global_shortcut::Builder::new()
                .with_handler(move |app, shortcut, event| {
                    if event.state() != ShortcutState::Pressed {
                        return;
                    }
                    if shortcut == &record_shortcut {
                        toggle_recording_from_anywhere(app);
                    } else if shortcut == &pause_shortcut {
                        let app = app.clone();
                        std::thread::spawn(move || {
                            let _ = toggle_pause_flow(&app);
                        });
                    } else if shortcut == &prompter_shortcut {
                        let _ = app.emit("prompter-control", "toggle");
                    }
                })
                .build(),
        )
        .setup(move |app| {
            let handle = app.handle().clone();
            let _ = APP_HANDLE.set(handle.clone());
            std::panic::set_hook(Box::new(|info| {
                log::error!("panic: {info}");
            }));
            log::info!("Cuecast {} starting", app.package_info().version);
            desktop::recover();
            install_quit_guard();
            {
                // Sleep, fast user switching or screen lock: pause so the part
                // recorded so far is safely written, instead of the system
                // killing the capture mid-file.
                let h = handle.clone();
                native::observe_system(move |reason| {
                    if !capture::is_recording() || capture::is_paused() || capture::is_stopping() {
                        return;
                    }
                    log::info!("pausing recording: {reason}");
                    let h2 = h.clone();
                    let (tx, rx) = std::sync::mpsc::channel();
                    std::thread::spawn(move || {
                        let _ = tx.send(pause_flow(&h2));
                    });
                    // Hold the notification briefly so the pause finishes before the Mac sleeps.
                    let _ = rx.recv_timeout(Duration::from_secs(5));
                });
            }
            let config_dir = app.path().app_config_dir().unwrap_or_else(|_| std::env::temp_dir());
            let _ = std::fs::create_dir_all(&config_dir);
            let settings_path = config_dir.join("settings.json");
            let mut settings = default_settings();
            if let Ok(text) = std::fs::read_to_string(&settings_path) {
                match serde_json::from_str::<Value>(&text) {
                    Ok(saved) if saved.is_object() => merge_json(&mut settings, &saved),
                    _ => {
                        // Keep the damaged file (it may hold the teacher's script) instead of overwriting it.
                        let backup = settings_path.with_file_name(format!(
                            "settings.corrupt-{}.json",
                            chrono::Local::now().format("%Y%m%d-%H%M%S")
                        ));
                        let _ = std::fs::rename(&settings_path, &backup);
                        log::error!("settings.json was unreadable; saved a copy as {}", backup.display());
                        add_notice(format!("Your settings file was damaged, so defaults were restored. A copy was kept at {}", backup.display()));
                    }
                }
            }
            app.manage(AppState {
                settings: Mutex::new(settings),
                settings_path,
                last_start: Mutex::new(None),
                discard: AtomicBool::new(false),
                restart: AtomicBool::new(false),
                busy: AtomicBool::new(false),
                tray: Mutex::new(None),
            });

            let sink_handle = handle.clone();
            capture::set_event_sink(move |generation, ev| {
                // Events from an older session must never act on the current one.
                if generation != capture::generation() {
                    return;
                }
                match ev {
                    capture::CaptureEvent::Started => {}
                    capture::CaptureEvent::StoppedBySystem => {
                        log::info!("recording stopped from the system menu");
                        let _ = sink_handle.emit("recording-state", json!({ "state": "processing" }));
                        close_window(&sink_handle, "hud");
                        close_window(&sink_handle, "frame");
                        spawn_fallback(&sink_handle, generation, Duration::from_secs(10));
                    }
                    capture::CaptureEvent::Finished => finish_recording(&sink_handle, generation),
                    capture::CaptureEvent::Failed(msg) => {
                        log::error!("capture failed: {msg}");
                        capture::set_error(msg);
                        // Stop the stream so the recording output can close its file,
                        // then finalize (the fallback covers outputs that never report back).
                        let app = sink_handle.clone();
                        std::thread::spawn(move || {
                            std::thread::sleep(Duration::from_millis(300));
                            if capture::generation() != generation {
                                return;
                            }
                            if capture::is_recording() && !capture::is_stopping() {
                                let _ = stop_flow(&app);
                            } else {
                                spawn_fallback(&app, generation, Duration::from_secs(10));
                            }
                        });
                    }
                }
            });

            if let Ok(tray) = build_tray(&handle) {
                *app.state::<AppState>().tray.lock().unwrap_or_else(|p| p.into_inner()) = Some(tray);
            }
            #[cfg(debug_assertions)]
            if let Ok(mode) = std::env::var("CUECAST_SELFTEST") {
                let h = handle.clone();
                std::thread::spawn(move || selftest(h, mode));
            }
            // Only start/stop is global all the time; pause and prompter keys are
            // claimed while recording (see set_recording_shortcuts).
            if let Err(e) = handle.global_shortcut().register(record_shortcut) {
                log::warn!("could not register ⌘⇧9: {e}");
                add_notice("The ⌘⇧9 shortcut is used by another app, so it won’t start recordings. You can still use the Record button or the menu bar icon.".into());
            }
            {
                let h = handle.clone();
                std::thread::spawn(move || recover_orphans(&h));
            }
            Ok(())
        })
        .on_window_event(|window, event| {
            if window.label() == "main" {
                if let WindowEvent::CloseRequested { api, .. } = event {
                    // Keep running in the menu bar.
                    api.prevent_close();
                    let _ = window.hide();
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            get_settings,
            set_settings,
            list_sources,
            thumbnail,
            list_devices,
            get_permissions,
            request_permission,
            open_privacy_settings,
            open_camera,
            close_camera,
            resize_camera,
            open_prompter,
            close_prompter,
            toggle_prompter,
            prompter_control,
            select_area,
            finish_area,
            start_recording,
            stop_recording,
            discard_recording,
            restart_recording,
            recording_status,
            pause_recording,
            resume_recording,
            toggle_pause,
            list_recordings,
            recording_meta,
            open_file,
            reveal_file,
            trash_file,
            open_output_dir,
            show_main_window,
            relaunch,
            open_log_folder,
            take_notices,
            return_focus,
            check_update,
            install_update,
            updates_enabled,
            open_acknowledgements,
        ])
        .build(tauri::generate_context!())
        .expect("error while building Cuecast");

    app.run(|app, event| match event {
        RunEvent::Reopen { .. } => show_main(app),
        RunEvent::ExitRequested { api, .. } => {
            if must_save_before_quit() {
                // Finish writing the recording first, then quit.
                api.prevent_exit();
                graceful_quit(app);
            }
        }
        RunEvent::Exit => desktop::restore_icons(),
        _ => {}
    });
}
