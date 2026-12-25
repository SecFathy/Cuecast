// Cuecast — a modern macOS screen recorder with camera bubble and a teleprompter
// that never shows up in your recording.

mod capture;
mod courses;
mod desktop;
mod google;
mod i18n;
mod login;
mod mcp;
mod media;
mod native;
mod ownmic;
mod preview;
mod profiles;
mod project;
mod shortcuts;
mod sideaudio;
mod updates;
mod youtube;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tauri::menu::{
    AboutMetadata, CheckMenuItem, Menu, MenuItem, MenuItemKind, PredefinedMenuItem, Submenu,
};
use tauri::tray::{TrayIcon, TrayIconBuilder};
use tauri::{
    AppHandle, Emitter, LogicalSize, Manager, RunEvent, WebviewUrl, WebviewWindowBuilder,
    WindowEvent,
};
use tauri_plugin_global_shortcut::ShortcutState;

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
        "language": "system",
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
        "claude_control": false,
        "camera_enabled": false,
        "show_in_menu_bar": true,
        "show_in_dock": true,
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

fn setting_all(app: &AppHandle) -> Value {
    app.state::<AppState>()
        .settings
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone()
}

fn normalize_presence(settings: &mut Value) {
    let off = |k: &str| settings.get(k).and_then(Value::as_bool) == Some(false);
    if off("show_in_menu_bar") && off("show_in_dock") {
        settings["show_in_menu_bar"] = json!(true);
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

/// Debug test runs use their own folder and never touch the real one.
fn selftest_dir() -> Option<PathBuf> {
    if cfg!(debug_assertions) {
        std::env::var("CUECAST_SELFTEST_DIR")
            .ok()
            .map(PathBuf::from)
    } else {
        None
    }
}

fn output_dir(app: &AppHandle) -> PathBuf {
    if let Some(d) = selftest_dir() {
        let _ = std::fs::create_dir_all(&d);
        return d;
    }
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
    state
        .settings
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone()
}

#[tauri::command]
fn set_settings(app: AppHandle, state: tauri::State<'_, AppState>, patch: Value) -> Value {
    let full = {
        // Held while writing, so two saves can never mix their files or roll each other back.
        let mut s = state.settings.lock().unwrap_or_else(|p| p.into_inner());
        merge_json(&mut s, &patch);
        normalize_presence(&mut s);
        if let Ok(text) = serde_json::to_string_pretty(&*s) {
            // Write-then-rename so a crash mid-write can never corrupt the settings.
            if let Err(e) = google::write_private(&state.settings_path, &text) {
                log::error!("settings not saved: {e}");
                let _ = app.emit_to("main", "settings-not-saved", ());
            }
        }
        s.clone()
    };
    if let Some(on) = patch.get(mcp::SETTING).and_then(Value::as_bool) {
        mcp::apply(&app, on);
    }
    let _ = app.emit(
        "settings-changed",
        json!({ "settings": full, "patch": patch }),
    );
    if let Some(lang) = patch.get("language").and_then(Value::as_str) {
        if i18n::apply(lang) {
            refresh_tray_language(&app);
            let _ = app.emit("language-changed", i18n::code());
        }
    }
    full
}

#[tauri::command]
fn ui_language() -> &'static str {
    i18n::code()
}

// ---------------------------------------------------------------------------
// Keyboard shortcuts
// ---------------------------------------------------------------------------

#[tauri::command]
fn get_shortcuts() -> Value {
    shortcuts::describe()
}

/// Changes an action's shortcut: `accel` like "Cmd+Shift+Digit9", "" to turn it
/// off, or None to restore the default.
#[tauri::command]
fn set_shortcut(
    app: AppHandle,
    state: tauri::State<'_, AppState>,
    action: String,
    accel: Option<String>,
) -> Result<Value, String> {
    let a = shortcuts::Action::from_key(&action).ok_or("unknown action")?;
    let wanted = accel.unwrap_or_else(|| a.default_accel().to_string());
    let saved = shortcuts::set(&app, a, Some(wanted.as_str()).filter(|s| !s.is_empty()))?;
    set_settings(
        app.clone(),
        state,
        json!({ "shortcuts": { action: saved.unwrap_or_default() } }),
    );
    refresh_shortcut_labels(&app);
    Ok(shortcuts::describe())
}

/// While the user types a new shortcut, the current ones are released.
#[tauri::command]
fn suspend_shortcuts(app: AppHandle, on: bool) {
    shortcuts::suspend(&app, on);
}

fn refresh_shortcut_labels(app: &AppHandle) {
    let recording = capture::is_recording();
    if let Some(item) = tray_item(&TRAY_RECORD_ITEM) {
        let _ = item.set_text(with_shortcut(
            i18n::tr(if recording {
                "Stop Recording"
            } else {
                "Start Recording"
            }),
            shortcuts::Action::Record,
        ));
    }
    if let Some(item) = tray_item(&TRAY_PAUSE_ITEM) {
        let paused = capture::is_paused();
        let _ = item.set_text(with_shortcut(
            i18n::tr(if paused {
                "Resume Recording"
            } else {
                "Pause Recording"
            }),
            shortcuts::Action::Pause,
        ));
    }
    let _ = app.emit("shortcuts-changed", shortcuts::describe());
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
async fn thumbnail(
    app: AppHandle,
    kind: String,
    id: u32,
    max_width: Option<f64>,
) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let camera = camera_window(&app);
        capture::thumbnail(&kind, id, max_width.unwrap_or(320.0), camera)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// The camera bubble's window, while the camera is on.
fn camera_window(app: &AppHandle) -> Option<u32> {
    (setting(app, "camera_enabled") == true)
        .then(|| native::window_number(app, "camera"))
        .flatten()
}

#[tauri::command]
async fn preview_start(app: AppHandle, kind: String, id: u32) -> Result<u32, String> {
    tauri::async_runtime::spawn_blocking(move || {
        if app.state::<AppState>().busy.load(Ordering::SeqCst) {
            return Err("recording".into());
        }
        let cursor = setting(&app, "show_cursor") != false;
        preview::start(&kind, id, camera_window(&app), cursor)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// The next preview picture; see `preview::frame`.
#[tauri::command]
async fn preview_frame(id: u32, after: u32) -> tauri::ipc::Response {
    let bytes = tauri::async_runtime::spawn_blocking(move || preview::frame(id, after))
        .await
        .unwrap_or_default();
    tauri::ipc::Response::new(bytes)
}

#[tauri::command]
fn preview_stop() {
    preview::stop();
}

/// Starts the Record page's microphone meter. Fails with "blocked" without access.
#[tauri::command]
async fn mic_meter_start(app: AppHandle, mic: String) -> Result<u32, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let allowed = match media::permissions().microphone.as_str() {
            "granted" => true,
            "prompt" => media::request_permission("microphone"),
            _ => false,
        };
        if !allowed {
            return Err("blocked".into());
        }
        if app.state::<AppState>().busy.load(Ordering::SeqCst) || capture::is_recording() {
            return Err("recording".into());
        }
        ownmic::meter_start(&mic)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// The microphone's peak since the last call; null when the meter has ended.
#[tauri::command]
async fn mic_meter_level(id: u32) -> Option<f32> {
    tauri::async_runtime::spawn_blocking(move || ownmic::meter_level(id))
        .await
        .unwrap_or_default()
}

#[tauri::command]
async fn mic_meter_stop(id: u32) {
    let _ = tauri::async_runtime::spawn_blocking(move || ownmic::meter_stop(Some(id))).await;
}

#[tauri::command]
async fn mic_meter_stop_all() {
    let _ = tauri::async_runtime::spawn_blocking(|| ownmic::meter_stop(None)).await;
}

#[tauri::command]
async fn list_devices() -> media::Devices {
    tauri::async_runtime::spawn_blocking(media::list_devices)
        .await
        .unwrap_or(media::Devices {
            microphones: vec![],
            cameras: vec![],
        })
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
        .arg(format!(
            "x-apple.systempreferences:com.apple.preference.security?{anchor}"
        ))
        .status();
}

// ---------------------------------------------------------------------------
// Camera bubble
// ---------------------------------------------------------------------------

fn camera_dims(app: &AppHandle) -> (f64, f64) {
    let size = setting(app, "camera_size")
        .as_f64()
        .unwrap_or(220.0)
        .clamp(120.0, 480.0);
    let shape = setting(app, "camera_shape")
        .as_str()
        .unwrap_or("circle")
        .to_string();
    match shape.as_str() {
        "wide" => (size * 16.0 / 9.0, size),
        _ => (size, size),
    }
}

/// What the camera bubble shows: a recording starts only once there is a picture.
static CAMERA_STATE: AtomicU8 = AtomicU8::new(CAMERA_STARTING);
const CAMERA_STARTING: u8 = 0;
const CAMERA_READY: u8 = 1;
const CAMERA_FAILED: u8 = 2;
/// The current recording shows the camera.
static CAMERA_IN_VIDEO: AtomicBool = AtomicBool::new(false);
/// The camera bubble's window is part of the current recording, with or without a
/// picture so far: a camera that starts late still ends up in the video.
static BUBBLE_IN_VIDEO: AtomicBool = AtomicBool::new(false);
/// How much later than the voice the camera picture reaches a recording: the
/// camera, the bubble and the screen capture each hold a frame for a while.
/// Measured at 130 to 150 ms with a built-in camera; slightly less is used, since
/// a voice that comes a little early is less wrong than one that comes late.
const CAMERA_DELAY: f64 = 0.12;

#[tauri::command]
fn camera_status(state: String) {
    let s = match state.as_str() {
        "ready" => CAMERA_READY,
        "failed" => CAMERA_FAILED,
        _ => CAMERA_STARTING,
    };
    CAMERA_STATE.store(s, Ordering::SeqCst);
    if s == CAMERA_READY && BUBBLE_IN_VIDEO.load(Ordering::SeqCst) {
        CAMERA_IN_VIDEO.store(true, Ordering::SeqCst);
    }
}

/// Waits (briefly) until the camera bubble shows a picture. False if it doesn't.
fn wait_for_camera() -> bool {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        match CAMERA_STATE.load(Ordering::SeqCst) {
            CAMERA_READY => {
                // One more moment for that picture to reach the screen.
                std::thread::sleep(Duration::from_millis(80));
                return true;
            }
            CAMERA_FAILED => return false,
            _ => {}
        }
        if CANCEL_COUNTDOWN.load(Ordering::SeqCst) || std::time::Instant::now() > deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Moves the camera bubble into the recorded screen or area when it is outside,
/// where it would be missing from the video.
fn bring_camera_into(app: &AppHandle, args: &StartArgs, display_id: Option<u32>) {
    let Some(cam) = app.get_webview_window("camera") else {
        return;
    };
    let (dx, dy, dw, dh) = native::display_bounds(display_id);
    let (area, margin) = match (&args.req.area, args.req.mode.as_str()) {
        (Some(a), "area") => ((dx + a.x, dy + a.y, a.width, a.height), (24.0, 24.0)),
        _ => ((dx, dy, dw, dh), (48.0, 110.0)),
    };
    let (w, h) = camera_dims(app);
    let now = native::window_number(app, "camera").and_then(capture::window_frame);
    if let Some((x, y)) = camera_spot(now, (w, h), area, margin) {
        log::info!("camera bubble was outside the recording; moving it in");
        let _ = cam.set_position(tauri::LogicalPosition::new(x, y));
        std::thread::sleep(Duration::from_millis(150));
    }
}

type Rect = (f64, f64, f64, f64);

/// Where the bubble (`w`×`h`, now at `now`) has to go to be inside `area`: its
/// bottom-left corner. None if its centre is already inside.
fn camera_spot(
    now: Option<Rect>,
    (w, h): (f64, f64),
    (ax, ay, aw, ah): Rect,
    (mx, my): (f64, f64),
) -> Option<(f64, f64)> {
    if let Some((x, y, cw, ch)) = now {
        let (cx, cy) = (x + cw / 2.0, y + ch / 2.0);
        if cx >= ax && cx < ax + aw && cy >= ay && cy < ay + ah {
            return None;
        }
    }
    // In an area smaller than the bubble plus its margin, stay as far inside as possible.
    let x = ax + mx.min(((aw - w) / 2.0).max(0.0));
    let y = ay + (ah - h - my).max(((ah - h) / 2.0).max(0.0));
    Some((x, y))
}

#[tauri::command]
fn open_camera(app: AppHandle) -> Result<(), String> {
    let (w, h) = camera_dims(&app);
    if let Some(win) = app.get_webview_window("camera") {
        let _ = win.set_size(LogicalSize::new(w, h));
        let _ = win.show();
        return Ok(());
    }
    if capture::is_recording() {
        // The recording was set up without this window, so it would never show in it.
        return Err(i18n::tr("Turn the camera on before you start recording.").into());
    }
    CAMERA_STATE.store(CAMERA_STARTING, Ordering::SeqCst);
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
        OverlayOptions {
            exclude_from_capture: false,
            level: LEVEL_STATUS,
            click_through: false,
        },
    );
    Ok(())
}

#[tauri::command]
fn close_camera(app: AppHandle) {
    if let Some(w) = app.get_webview_window("camera") {
        if capture::is_recording() {
            // Only this very window can be in the video: keep it, so the camera
            // can be turned on again. It is closed when the recording ends.
            let _ = w.hide();
        } else {
            let _ = w.close();
        }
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
        OverlayOptions {
            exclude_from_capture: true,
            level: LEVEL_STATUS,
            click_through: false,
        },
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
    WebviewWindowBuilder::new(
        &app,
        "area",
        WebviewUrl::App(format!("area.html?display={id}").into()),
    )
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
        OverlayOptions {
            exclude_from_capture: true,
            level: LEVEL_SCREENSAVER,
            click_through: false,
        },
    );
    for label in ["main", "bar"] {
        if let Some(w) = app.get_webview_window(label) {
            let _ = w.hide();
        }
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
    // Back to where the selection was started from.
    if let Some(bar) = app.get_webview_window("bar") {
        let _ = bar.show();
        let _ = bar.set_focus();
    } else {
        show_main(&app);
    }
    let _ = app.emit("area-selected", area);
}

// ---------------------------------------------------------------------------
// Recording
// ---------------------------------------------------------------------------

static MAIN_SHOWN: AtomicBool = AtomicBool::new(false);

fn show_main(app: &AppHandle) {
    shut_bar(app);
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
        if !MAIN_SHOWN.swap(true, Ordering::SeqCst) {
            let _ = app.emit_to("main", "main-shown", ());
        }
    }
}

/// Closes the recorder bar, which stands in for the main window.
fn shut_bar(app: &AppHandle) {
    if app.get_webview_window("bar").is_some() {
        ownmic::meter_stop(None);
        close_window(app, "bar");
    }
}

/// Shows the recorder bar: a small floating window to choose what to record and
/// start, in place of the main window.
#[tauri::command]
fn open_bar(app: AppHandle) -> Result<(), String> {
    if capture::is_recording()
        || app.state::<AppState>().busy.load(Ordering::SeqCst)
        || FINALIZING.load(Ordering::SeqCst)
    {
        return Err("Cuecast is already recording".into());
    }
    if let Some(w) = app.get_webview_window("bar") {
        let _ = w.show();
        let _ = w.set_focus();
        return Ok(());
    }
    let display_id = setting(&app, "display_id").as_u64().map(|v| v as u32);
    let (dx, dy, dw, dh) = native::display_bounds(display_id);
    let (w, h) = (884.0_f64.min(dw), 74.0);
    WebviewWindowBuilder::new(&app, "bar", WebviewUrl::App("bar.html".into()))
        .title("Recorder Bar")
        .inner_size(w, h)
        .position(dx + (dw - w) / 2.0, dy + dh - h - 96.0)
        .transparent(true)
        .decorations(false)
        .shadow(false)
        .resizable(false)
        .always_on_top(true)
        .skip_taskbar(true)
        .visible_on_all_workspaces(true)
        .focused(true)
        .accept_first_mouse(true)
        .build()
        .map_err(|e| e.to_string())?;
    make_overlay(
        &app,
        "bar",
        OverlayOptions {
            exclude_from_capture: true,
            level: LEVEL_STATUS + 1,
            click_through: false,
        },
    );
    if let Some(main) = app.get_webview_window("main") {
        let _ = main.hide();
    }
    preview::stop();
    Ok(())
}

#[tauri::command]
fn close_bar(app: AppHandle) {
    show_main(&app);
}

#[tauri::command]
fn main_window_shown() -> bool {
    MAIN_SHOWN.load(Ordering::SeqCst)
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
    let (w, h) = (540.0, 64.0);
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
            OverlayOptions {
                exclude_from_capture: true,
                level: LEVEL_STATUS + 1,
                click_through: false,
            },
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
            OverlayOptions {
                exclude_from_capture: true,
                level: LEVEL_FLOATING,
                click_through: true,
            },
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
    if WebviewWindowBuilder::new(
        app,
        "countdown",
        WebviewUrl::App(format!("countdown.html?n={seconds}").into()),
    )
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
            OverlayOptions {
                exclude_from_capture: true,
                level: LEVEL_SCREENSAVER,
                click_through: true,
            },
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

/// True if a project folder holds any video file.
fn dir_has_video(dir: &Path) -> bool {
    std::fs::read_dir(dir)
        .map(|rd| {
            rd.flatten().any(|e| {
                let n = e.file_name().to_string_lossy().to_string();
                (!n.starts_with('.') || n.contains(".part"))
                    && (n.ends_with(".mp4") || n.ends_with(".mov"))
            })
        })
        .unwrap_or(false)
}

/// Menu item text with the action's current shortcut.
fn with_shortcut(text: &str, action: shortcuts::Action) -> String {
    let l = shortcuts::label_of(action);
    if l.is_empty() {
        text.to_string()
    } else {
        format!("{text}   {}", i18n::ltr(&l))
    }
}

/// A copy of a tray menu item. Changing its text waits for the main thread, so
/// the lock must be released first.
fn tray_item(
    slot: &Mutex<Option<capture::SendBox<MenuItem<tauri::Wry>>>>,
) -> Option<MenuItem<tauri::Wry>> {
    capture::lock(slot).as_ref().map(|i| i.0.clone())
}

fn set_tray_recording(app: &AppHandle, recording: bool) {
    shortcuts::set_recording(app, recording);
    let st = app.state::<AppState>();
    let tray = capture::lock(&st.tray).clone();
    if let Some(tray) = tray {
        if !recording {
            let _ = tray.set_title(None::<&str>);
        }
        let _ = tray.set_tooltip(Some(if recording {
            i18n::tr("Cuecast — recording")
        } else {
            "Cuecast"
        }));
    }
    if let Some(item) = tray_item(&TRAY_RECORD_ITEM) {
        let _ = item.set_text(with_shortcut(
            i18n::tr(if recording {
                "Stop Recording"
            } else {
                "Start Recording"
            }),
            shortcuts::Action::Record,
        ));
    }
    if let Some(item) = tray_item(&TRAY_PAUSE_ITEM) {
        let _ = item.set_enabled(recording);
        let _ = item.set_text(with_shortcut(
            i18n::tr("Pause Recording"),
            shortcuts::Action::Pause,
        ));
    }
}

static TRAY_RECORD_ITEM: Mutex<Option<capture::SendBox<MenuItem<tauri::Wry>>>> = Mutex::new(None);
static TRAY_PAUSE_ITEM: Mutex<Option<capture::SendBox<MenuItem<tauri::Wry>>>> = Mutex::new(None);
static TRAY_LOGIN_ITEM: Mutex<Option<capture::SendBox<CheckMenuItem<tauri::Wry>>>> =
    Mutex::new(None);

fn tray_login_item() -> Option<CheckMenuItem<tauri::Wry>> {
    capture::lock(&TRAY_LOGIN_ITEM)
        .as_ref()
        .map(|i| i.0.clone())
}

fn show_login_state(app: &AppHandle, state: login::State) {
    if let Some(item) = tray_login_item() {
        let _ = item.set_checked(state == login::State::On);
        let _ = item.set_text(i18n::tr(if state == login::State::NeedsApproval {
            "Open at Login (Needs Approval)"
        } else {
            "Open at Login"
        }));
    }
    let _ = app.emit_to("main", "open-at-login", state.as_str());
}

fn sync_login_state(app: &AppHandle) -> login::State {
    let state = login::state();
    show_login_state(app, state);
    state
}

#[tauri::command]
fn get_open_at_login(app: AppHandle) -> &'static str {
    sync_login_state(&app).as_str()
}

#[tauri::command]
fn set_open_at_login(app: AppHandle, enabled: bool) -> Result<&'static str, String> {
    let result = login::set_enabled(enabled);
    let state = sync_login_state(&app);
    result.map(|_| state.as_str())
}

#[tauri::command]
fn open_login_items() {
    login::open_login_items();
}

fn tray_login_clicked(app: &AppHandle) {
    let want = tray_login_item()
        .and_then(|i| i.is_checked().ok())
        .unwrap_or_else(|| login::state() != login::State::On);
    if let Err(e) = set_open_at_login(app.clone(), want) {
        log::warn!("open at login: {e}");
        show_main(app);
        let _ = app.emit_to("main", "login-error", e);
    }
}

static DOCK_SHOWN: AtomicBool = AtomicBool::new(true);

fn activation_policy(dock: bool) -> tauri::ActivationPolicy {
    if dock {
        tauri::ActivationPolicy::Regular
    } else {
        tauri::ActivationPolicy::Accessory
    }
}

fn apply_presence(app: &AppHandle) {
    let menu_bar = setting(app, "show_in_menu_bar").as_bool().unwrap_or(true);
    let dock = setting(app, "show_in_dock").as_bool().unwrap_or(true);
    if let Some(tray) = app
        .state::<AppState>()
        .tray
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
    {
        let _ = tray.set_visible(menu_bar);
    }
    if DOCK_SHOWN.swap(dock, Ordering::SeqCst) != dock {
        let _ = app.set_activation_policy(activation_policy(dock));
        let main_visible = app
            .get_webview_window("main")
            .and_then(|w| w.is_visible().ok())
            .unwrap_or(false);
        if main_visible {
            let app = app.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(150));
                show_main(&app);
            });
        }
    }
}

#[tauri::command]
fn set_presence(
    app: AppHandle,
    state: tauri::State<'_, AppState>,
    menu_bar: bool,
    dock: bool,
) -> Result<Value, String> {
    if !menu_bar && !dock {
        return Err("Cuecast has to stay in the menu bar or in the Dock.".into());
    }
    let full = set_settings(
        app.clone(),
        state,
        json!({ "show_in_menu_bar": menu_bar, "show_in_dock": dock }),
    );
    apply_presence(&app);
    Ok(full)
}

fn config_dir(app: &AppHandle) -> PathBuf {
    match selftest_dir() {
        Some(d) => d.join(".settings"),
        None => app
            .path()
            .app_config_dir()
            .unwrap_or_else(|_| std::env::temp_dir()),
    }
}

fn saved_dock_setting(app: &AppHandle) -> bool {
    let mut saved = std::fs::read_to_string(config_dir(app).join("settings.json"))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}));
    normalize_presence(&mut saved);
    saved
        .get("show_in_dock")
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

fn set_tray_paused(_app: &AppHandle, paused: bool) {
    if let Some(item) = tray_item(&TRAY_PAUSE_ITEM) {
        let _ = item.set_text(with_shortcut(
            i18n::tr(if paused {
                "Resume Recording"
            } else {
                "Pause Recording"
            }),
            shortcuts::Action::Pause,
        ));
    }
}

/// Warning from the current recording (e.g. started without the microphone).
static WARNING: Mutex<Option<String>> = Mutex::new(None);
const CANCELLED: &str = "\u{0}cancelled";

fn start_flow(app: AppHandle, args: StartArgs) -> Result<String, String> {
    let st = app.state::<AppState>();
    if QUITTING.load(Ordering::SeqCst) {
        return Err("Cuecast is quitting.".into());
    }
    if FINALIZING.load(Ordering::SeqCst) {
        return Err(
            "Cuecast is still saving the previous recording. Try again in a moment.".into(),
        );
    }
    if capture::is_recording() || st.busy.swap(true, Ordering::SeqCst) {
        return Err("Cuecast is already recording".into());
    }
    CANCEL_COUNTDOWN.store(false, Ordering::SeqCst);
    // A panic must never leave the app "busy" with its window hidden.
    let result =
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| start_inner(&app, &args)))
            .unwrap_or_else(|_| {
                Err("Something went wrong while starting the recording. Please try again.".into())
            });
    st.busy.store(false, Ordering::SeqCst);
    // Cancelled while the capture was being set up, after the countdown's last check.
    // (Quit sets the same flag, but keeps what was recorded.)
    if result.is_ok()
        && CANCEL_COUNTDOWN.load(Ordering::SeqCst)
        && !QUITTING.load(Ordering::SeqCst)
        && discard_flow(&app, false).is_ok()
    {
        return Err(CANCELLED.into());
    }
    if let Err(e) = &result {
        desktop::restore_icons();
        close_window(&app, "countdown");
        if !QUITTING.load(Ordering::SeqCst) {
            show_main(&app);
        }
        if e == CANCELLED {
            let _ = app.emit(
                "recording-state",
                json!({ "state": "idle", "cancelled": true }),
            );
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
        if updates::installing() {
            return Err(i18n::tr("Cuecast is installing an update.").into());
        }
        if !media::permissions().screen {
            media::request_permission("screen");
            return Err("Cuecast needs Screen Recording permission. Enable it in System Settings → Privacy & Security → Screen & System Audio Recording, then quit and reopen Cuecast.".into());
        }
        check_output_dir(&app)?;
        // Started with the shortcut while choosing an area: that window covers the
        // screen, so it must not stay open under the recording.
        close_window(&app, "area");
        *capture::lock(&WARNING) = None;
        *st.last_start.lock().unwrap_or_else(|p| p.into_inner()) = Some(args.clone());
        st.discard.store(false, Ordering::SeqCst);
        st.restart.store(false, Ordering::SeqCst);

        let display_id = recording_display(args);
        preview::stop();
        ownmic::meter_stop(None);
        close_window(&app, "bar");
        if let Some(main) = app.get_webview_window("main") {
            let _ = main.hide();
        }
        if args.hide_icons {
            desktop::hide_icons();
        }
        if args.camera && app.get_webview_window("camera").is_none() {
            let _ = open_camera(app.clone());
        }
        if !args.camera {
            close_window(&app, "camera");
        }
        let _ = app.emit("recording-state", json!({ "state": "countdown" }));
        let camera_ready = args.camera && wait_for_camera();
        if args.camera {
            if CANCEL_COUNTDOWN.load(Ordering::SeqCst) {
                return Err(CANCELLED.into());
            }
            if !camera_ready {
                log::warn!("the camera shows no picture; recording anyway");
                *capture::lock(&WARNING) = Some(i18n::tr("The camera didn’t start in time, so it may be missing from the start of this recording.").into());
            }
            if args.req.mode != "window" {
                bring_camera_into(&app, args, display_id);
            }
        }
        if !run_countdown(&app, args.countdown, display_id) {
            return Err(CANCELLED.into());
        }

        if args.camera && args.req.mode == "window" {
            place_camera_in_window(&app, args.req.window_id);
        }
        let camera_id = if args.camera {
            native::window_number(&app, "camera")
        } else {
            None
        };
        if CANCEL_COUNTDOWN.load(Ordering::SeqCst) {
            return Err(CANCELLED.into());
        }
        // Every recording is a project (a .cuecast package) holding its video.
        let path = project::create(&output_dir(&app), &args.req.format)?;
        let req = args.req.clone();
        BUBBLE_IN_VIDEO.store(false, Ordering::SeqCst);
        CAMERA_IN_VIDEO.store(false, Ordering::SeqCst);
        match capture::start(&req, &path, camera_id) {
            Ok(w) => {
                BUBBLE_IN_VIDEO.store(camera_id.is_some(), Ordering::SeqCst);
                if camera_id.is_some()
                    && (camera_ready || CAMERA_STATE.load(Ordering::SeqCst) == CAMERA_READY)
                {
                    CAMERA_IN_VIDEO.store(true, Ordering::SeqCst);
                }
                if let Some(w) = w {
                    *capture::lock(&WARNING) = Some(w);
                }
            }
            Err(e) => {
                ownmic::stop();
                if let Some(dir) = project::dir_of(&path) {
                    let _ = std::fs::remove_dir_all(dir);
                }
                return Err(e);
            }
        }
        log::info!(
            "recording started: mode={} res={} fps={} codec={}",
            req.mode,
            req.resolution,
            req.fps,
            req.codec
        );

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
        spawn_level_meter(app.clone(), capture::generation());
        if args.camera && req.mode == "window" {
            spawn_window_follow(app.clone(), capture::generation());
        }
        Ok(path.to_string_lossy().to_string())
    }
}

fn rotate_every() -> f64 {
    #[cfg(debug_assertions)]
    if let Some(v) = std::env::var("CUECAST_ROTATE_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
    {
        return v;
    }
    300.0
}

/// Puts the camera bubble in the bottom-left corner of the recorded window,
/// so it is inside the video.
fn place_camera_in_window(app: &AppHandle, window_id: Option<u32>) {
    let (Some(id), Some(cam)) = (window_id, app.get_webview_window("camera")) else {
        return;
    };
    let Some((x, y, _w, h)) = capture::window_frame(id) else {
        return;
    };
    let (_cw, ch) = camera_dims(app);
    let _ = cam.set_position(tauri::LogicalPosition::new(
        x + preview::BUBBLE_INSET,
        y + h - ch - preview::BUBBLE_INSET,
    ));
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
/// Sends the recording bar live audio levels (~16 per second).
fn spawn_level_meter(app: AppHandle, generation: u64) {
    std::thread::spawn(move || {
        let _ = sideaudio::take_levels();
        let (has_system, has_mic) = capture::audio_sources();
        while capture::is_recording() && capture::generation() == generation {
            std::thread::sleep(Duration::from_millis(60));
            let (system, mic) = sideaudio::take_levels();
            let _ = app.emit_to(
                "hud",
                "audio-levels",
                json!({
                    "system": system, "mic": mic, "paused": capture::is_paused(),
                    "has_system": has_system, "has_mic": has_mic || ownmic::is_running(),
                }),
            );
        }
    });
}

fn spawn_ticker(app: AppHandle, generation: u64, path: PathBuf) {
    std::thread::spawn(move || {
        let mut n = 0u32;
        while capture::is_recording() && capture::generation() == generation {
            let secs = capture::recorded_seconds();
            let _ = app.emit("recording-tick", secs);
            n += 1;
            // Start a new file every few minutes (seamlessly) so a crash or power
            // loss can only cost the last chunk.
            if n.is_multiple_of(4)
                && !capture::is_stopping()
                && capture::live_segment_seconds() > rotate_every()
            {
                match capture::rotate() {
                    Ok(()) => log::info!("continued recording in a new chunk"),
                    Err(e) => log::warn!("{e}"),
                }
            }
            if n.is_multiple_of(10) && !capture::is_stopping() {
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
        // A slow disk may still be writing the last part: wait while it grows.
        let size = || {
            capture::last_segment()
                .and_then(|p| std::fs::metadata(p).ok())
                .map(|m| m.len())
        };
        let end = std::time::Instant::now() + Duration::from_secs(60);
        let mut before = size();
        while capture::generation() == generation
            && capture::is_recording()
            && std::time::Instant::now() < end
        {
            std::thread::sleep(Duration::from_secs(2));
            let now = size();
            if now == before {
                break;
            }
            before = now;
        }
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

/// Stops and throws away the recording (and starts again for `restart`). The
/// flags are only set for a recording that is running and not already being
/// saved: set otherwise, they would throw away the next recording instead.
fn discard_flow(app: &AppHandle, restart: bool) -> Result<(), String> {
    let st = app.state::<AppState>();
    if !capture::is_recording() {
        if st.busy.load(Ordering::SeqCst) {
            // During the countdown: just cancel it.
            CANCEL_COUNTDOWN.store(true, Ordering::SeqCst);
            return Ok(());
        }
        return Err("Not recording".into());
    }
    if capture::is_stopping() {
        return Err("The recording is already being saved.".into());
    }
    st.discard.store(true, Ordering::SeqCst);
    st.restart.store(restart, Ordering::SeqCst);
    let r = stop_flow(app);
    if r.is_err() {
        st.discard.store(false, Ordering::SeqCst);
        st.restart.store(false, Ordering::SeqCst);
    }
    r
}

#[tauri::command]
async fn discard_recording(app: AppHandle) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || discard_flow(&app, false))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn restart_recording(app: AppHandle) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || discard_flow(&app, true))
        .await
        .map_err(|e| e.to_string())?
}

fn pause_flow(app: &AppHandle) -> Result<(), String> {
    capture::pause()?;
    after_pause(app);
    Ok(())
}

/// Tells the windows and the menu bar that the recording is paused.
fn after_pause(app: &AppHandle) {
    let _ = app.emit("prompter-control", "pause");
    set_tray_paused(app, true);
    let _ = app.emit(
        "recording-state",
        json!({ "state": "paused", "seconds": capture::recorded_seconds() }),
    );
}

fn resume_flow(app: &AppHandle) -> Result<(), String> {
    capture::resume()?;
    set_tray_paused(app, false);
    let auto = app
        .state::<AppState>()
        .last_start
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
        .map(|a| a.prompter_auto)
        .unwrap_or(false);
    if auto && prompter_visible(app) {
        let _ = app.emit("prompter-control", "play");
    }
    let _ = app.emit(
        "recording-state",
        json!({ "state": "recording", "seconds": capture::recorded_seconds() }),
    );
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
        if capture::is_paused() {
            "paused"
        } else {
            "recording"
        }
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
/// Mixes a segment's separately recorded audio into its movie.
fn mix_side(
    seg: &Path,
    side: &sideaudio::Side,
    pl: &mut Vec<media::Placed>,
    sys_gain: f64,
    mic_gain: f64,
) -> Result<(), String> {
    if side.mic_own && !pl.iter().any(|p| p.kind == sideaudio::Source::System) {
        // No separate system audio: the movie's own audio is exactly that.
        pl.push(media::Placed {
            kind: sideaudio::Source::System,
            path: seg.to_path_buf(),
            offset: 0.0,
        });
    }
    #[cfg(debug_assertions)]
    if std::env::var("CUECAST_DEBUG_FAIL_MIX").is_ok() {
        pl.retain(|p| p.path != seg);
        return Err("test failure".into());
    }
    let r = media::remix_audio(seg, pl, sys_gain, mic_gain);
    if r.is_ok() {
        // Done: a later crash recovery must not mix it in a second time.
        let _ = std::fs::remove_file(sideaudio::note_path(seg));
    }
    // The movie's audio now holds the mix, so it no longer stands for system audio alone.
    pl.retain(|p| p.path != seg);
    r
}

/// Plays the voice a little later in a finished camera recording, so that it
/// matches the lips: the camera picture always arrives after the sound. If that
/// fails, the recording simply stays as it is.
fn match_voice_to_camera(
    video: &Path,
    dir: &Path,
    (mic, system): (Option<String>, Option<String>),
    sys_gain: f64,
    mic_gain: f64,
) {
    let Some(mic) = mic else { return };
    let size = std::fs::metadata(video).map(|m| m.len()).unwrap_or(0);
    if free_bytes(dir).is_some_and(|f| f < size + size / 10 + MIN_FREE_BYTES / 2) {
        log::warn!("not enough free space to match the voice to the camera");
        return;
    }
    let mut placed = vec![media::Placed {
        kind: sideaudio::Source::Mic,
        path: dir.join(mic),
        offset: CAMERA_DELAY,
    }];
    placed.extend(system.map(|s| media::Placed {
        kind: sideaudio::Source::System,
        path: dir.join(s),
        offset: 0.0,
    }));
    match media::remix_audio(video, &placed, sys_gain, mic_gain) {
        Ok(()) => {
            log::info!("voice matched to the camera picture");
            project::update(video, |p| {
                p.mic_delay = CAMERA_DELAY;
                p.mic_missing_in_video = false;
            });
        }
        Err(e) => log::warn!("could not match the voice to the camera: {e}"),
    }
}

const PART_LOST: &str =
    "A part of this recording couldn’t be saved, so it is missing from the video.";
const PART_DAMAGED: &str = "A part of this recording was damaged, so it is missing from the video. The damaged file was moved to the Trash.";
const VOICE_IN_PROJECT: &str = "The microphone audio couldn’t be added to the video. It is kept in the project, so you can still export it.";
const VOICE_IN_FILE: &str = "The microphone audio couldn’t be added to the video. It was saved as a separate audio file in your recordings folder.";

/// Moves microphone recordings that are in neither the video nor its project to
/// visible files next to the recording. Returns whether any was kept.
fn keep_voice(files: &[PathBuf], video: &Path) -> bool {
    let item = project::dir_of(video).unwrap_or_else(|| video.to_path_buf());
    let title = project::title_of(&item);
    let mut kept = false;
    for f in files.iter().filter(|f| media::has_audio(f)) {
        let moved = [item.as_path(), f.as_path()].into_iter().any(|beside| {
            let mut n = 1;
            let mut dest = beside.with_file_name(format!("{title} (microphone).m4a"));
            while dest.exists() {
                n += 1;
                dest = beside.with_file_name(format!("{title} (microphone {n}).m4a"));
            }
            match std::fs::rename(f, &dest) {
                Ok(()) => media::make_visible(&dest),
                Err(e) => {
                    log::error!("microphone recording not moved: {e}");
                    return false;
                }
            }
            true
        });
        kept |= moved;
    }
    kept
}

fn finalize_session(
    app: &AppHandle,
    (path, segments, cuts): (PathBuf, Vec<PathBuf>, Vec<Option<f64>>),
) {
    let app = app.clone();
    std::thread::spawn(move || {
        // A panic must never leave "saving" stuck on: that would block new
        // recordings and quitting.
        let app2 = app.clone();
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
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
            let (sys_gain, mic_gain) = sideaudio::gains();
            let custom = (sys_gain - 1.0).abs() > 0.005 || (mic_gain - 1.0).abs() > 0.005;
            let project_dir = project::dir_of(&path);
            // Where each segment's separately recorded audio sits on its timeline.
            let mut placed: Vec<Option<Vec<media::Placed>>> = vec![None; segments.len()];
            let mut mic_missing = false;
            let mut mic_kept = false;
            let mut stray_voice: Vec<PathBuf> = Vec::new();
            let mut unmixed_voice: Vec<PathBuf> = Vec::new();
            if !discard {
                let _ = app.emit("recording-state", json!({ "state": "processing" }));
                for (i, seg) in segments.iter().enumerate() {
                    let Some(Some(side)) = sides.get(i) else {
                        continue;
                    };
                    if media::playable_seconds(seg) <= 0.0 {
                        continue;
                    }
                    #[cfg(debug_assertions)]
                    if let Ok(dir) = std::env::var("CUECAST_SELFTEST_KEEP_ORIGINAL") {
                        let _ = std::fs::copy(
                            seg,
                            std::path::Path::new(&dir).join(format!("orig{}.mp4", i + 1)),
                        );
                        for f in side.files() {
                            let _ = std::fs::copy(
                                &f,
                                std::path::Path::new(&dir).join(format!(
                                    "side{}-{}",
                                    i + 1,
                                    f.file_name()
                                        .and_then(|n| n.to_str())
                                        .unwrap_or("x")
                                        .rsplit('.')
                                        .nth(1)
                                        .unwrap_or("x")
                                )),
                            );
                        }
                    }
                    let mut pl = match media::align_side(seg, side) {
                        Ok(pl) => pl,
                        Err(e) => {
                            log::warn!("separate audio of part {}: {e}", i + 1);
                            if side.mic_own {
                                stray_voice.extend(side.mic.iter().map(|t| t.path.clone()));
                            }
                            continue;
                        }
                    };
                    // Without microphone audio in the movie (it came from Cuecast's own
                    // recorder), it must be mixed in, whatever the volumes.
                    if custom || side.mic_own {
                        match mix_side(seg, side, &mut pl, sys_gain, mic_gain) {
                            Ok(()) => log::info!(
                                "mixed audio of part {} (system {:.0}%, mic {:.0}%{})",
                                i + 1,
                                sys_gain * 100.0,
                                mic_gain * 100.0,
                                if side.mic_own { ", own mic" } else { "" }
                            ),
                            Err(e) => {
                                log::error!("audio mix: {e}");
                                mic_missing |= side.mic_own;
                                let msg = if side.mic_own {
                                    unmixed_voice.extend(side.mic.iter().map(|t| t.path.clone()));
                                    i18n::tr(VOICE_IN_PROJECT)
                                } else {
                                    "The volume settings couldn’t be applied, so the recording uses the original audio levels."
                                };
                                let _ = capture::lock(&WARNING).get_or_insert(msg.into());
                            }
                        }
                    }
                    placed[i] = Some(pl);
                }
            }
            if discard {
                for seg in &segments {
                    let _ = std::fs::remove_file(seg);
                }
                if let Some(dir) = &project_dir {
                    let _ = std::fs::remove_dir_all(dir);
                }
            } else {
                let total: u64 = segments
                    .iter()
                    .filter_map(|s| std::fs::metadata(s).ok())
                    .map(|m| m.len())
                    .sum();
                let room = path
                    .parent()
                    .and_then(free_bytes)
                    .map(|f| f > total + total / 10)
                    .unwrap_or(true);
                let result = if segments.len() > 1 && !room {
                    // Not enough space to join: keep the parts as separate, playable files.
                    media::keep_parts(&segments, &path);
                    Err("There wasn’t enough free disk space to join the paused parts, so each part was saved as a separate file.".to_string())
                } else {
                    let secs: Vec<String> = segments
                        .iter()
                        .map(|p| format!("{:.2}s", media::playable_seconds(p)))
                        .collect();
                    log::info!(
                        "finalizing {} segment(s): {}",
                        segments.len(),
                        secs.join(", ")
                    );
                    media::finalize_segments_cut(&segments, &cuts, &path)
                };
                let _ = std::fs::remove_file(capture::cuts_path(&path));
                exists = media::playable_seconds(&path) > 0.0;
                match &result {
                    Err(e) => {
                        log::error!("finalize: {e}");
                        error.get_or_insert(e.clone());
                    }
                    Ok(spans) if exists => {
                        // Keep the microphone and system audio separately in the project,
                        // lined up with the joined video, for exporting with other volumes.
                        let mut files: [Option<String>; 2] = [None, None];
                        let mut complete = true;
                        let mixable = !mic_missing || media::reads_to_end(&path);
                        if let Some(dir) = &project_dir {
                            for (k, kind) in [sideaudio::Source::Mic, sideaudio::Source::System]
                                .into_iter()
                                .enumerate()
                            {
                                let parts: Vec<(Option<(PathBuf, f64)>, f64)> = spans
                                    .iter()
                                    .map(|(i, d)| {
                                        let p = placed
                                            .get(*i)
                                            .and_then(|v| v.as_ref())
                                            .and_then(|v| v.iter().find(|p| p.kind == kind));
                                        (p.map(|p| (p.path.clone(), p.offset)), *d)
                                    })
                                    .collect();
                                let (want_sys, want_mic) = sideaudio::requested();
                                let recorded = if kind == sideaudio::Source::Mic {
                                    want_mic
                                } else {
                                    want_sys
                                };
                                if !recorded {
                                    continue;
                                }
                                if parts.iter().any(|p| p.0.is_none()) {
                                    complete = false; // a part's separate audio is missing
                                }
                                if parts.iter().all(|p| p.0.is_none()) {
                                    continue;
                                }
                                let name = if kind == sideaudio::Source::Mic {
                                    project::MIC_FILE
                                } else {
                                    project::SYSTEM_FILE
                                };
                                let file = dir.join(name);
                                let joined = media::join_stem(&parts, &file).and_then(|_| {
                                    if !mic_missing || (mixable && media::reads_to_end(&file)) {
                                        return Ok(());
                                    }
                                    let _ = std::fs::remove_file(&file);
                                    Err("it can't be mixed into the video".into())
                                });
                                match joined {
                                    Ok(()) => files[k] = Some(name.to_string()),
                                    Err(e) => {
                                        complete = false;
                                        log::warn!("separate {kind:?} audio not kept: {e}");
                                    }
                                }
                            }
                        }
                        let meta = media::video_meta(&path);
                        let [mic_file, sys_file] = files;
                        let stems = (mic_file.clone(), sys_file.clone());
                        mic_kept = mic_file.is_some();
                        project::update(&path, |p| {
                            p.state = "ready".into();
                            p.microphone = mic_file;
                            p.system_audio = sys_file;
                            p.mic_volume = mic_gain;
                            p.system_volume = sys_gain;
                            p.volumes_adjustable =
                                complete && (p.microphone.is_some() || p.system_audio.is_some());
                            p.mic_missing_in_video = mic_missing && p.microphone.is_some();
                            p.duration = meta.duration;
                            p.width = meta.width;
                            p.height = meta.height;
                        });
                        if let (Some(dir), true) = (
                            &project_dir,
                            complete && CAMERA_IN_VIDEO.load(Ordering::SeqCst),
                        ) {
                            match_voice_to_camera(&path, dir, stems, sys_gain, mic_gain);
                        }
                    }
                    Ok(_) => {}
                }
                // However it ended, a project with a video belongs in the Library.
                if path.exists() {
                    project::update(&path, |p| {
                        if p.state == "recording" {
                            p.state = "ready".into();
                        }
                    });
                }
                if !exists && path.exists() {
                    error.get_or_insert(
                        "The recording file couldn’t be completed and may not play.".into(),
                    );
                }
            }
            if !mic_kept {
                stray_voice.append(&mut unmixed_voice);
            }
            if keep_voice(&stray_voice, &path) {
                *capture::lock(&WARNING) = Some(i18n::tr(VOICE_IN_FILE).into());
            }
            for side in sides.iter().flatten() {
                for f in side.files() {
                    let _ = std::fs::remove_file(f);
                }
            }
            for seg in &segments {
                let _ = std::fs::remove_file(sideaudio::note_path(seg));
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
            // A project that ended up with no video at all is removed.
            if let Some(dir) = &project_dir {
                if !discard && !dir_has_video(dir) {
                    let _ = std::fs::remove_dir_all(dir);
                }
            }
            let warning = capture::lock(&WARNING).take();

            if restart && !QUITTING.load(Ordering::SeqCst) {
                FINALIZING.store(false, Ordering::SeqCst);
                let args = st
                    .last_start
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clone();
                if let Some(mut args) = args {
                    // Turned off during the discarded take: leave it off.
                    args.camera &= setting(&app, "camera_enabled") != false;
                    let app2 = app.clone();
                    std::thread::spawn(move || {
                        let _ = start_flow(app2, args);
                    });
                    return;
                }
            }

            // Turned off during the recording: it was only hidden until now.
            if setting(&app, "camera_enabled") == false {
                close_window(&app, "camera");
            }
            FINALIZING.store(false, Ordering::SeqCst);
            if !QUITTING.load(Ordering::SeqCst) {
                show_main(&app);
            }
            log::info!(
                "recording finished: saved={} discarded={} error={:?}",
                !discard && exists,
                discard,
                error
            );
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
        }));
        if outcome.is_err() {
            log::error!("saving the recording panicked");
            FINALIZING.store(false, Ordering::SeqCst);
            let _ = app2.emit(
                "recording-state",
                json!({ "state": "idle", "error": "Something went wrong while saving the recording. Its files are still in the recordings folder." }),
            );
        }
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
/// Whether a video is being exported.
fn exporting() -> bool {
    !capture::lock(&EXPORTS).is_empty()
}

/// Stops the running exports and waits until their unfinished files are gone.
fn cancel_exports() {
    for (_, cancel) in capture::lock(&EXPORTS).iter() {
        cancel.store(true, Ordering::SeqCst);
    }
    let end = std::time::Instant::now() + Duration::from_secs(15);
    while exporting() && std::time::Instant::now() < end {
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Quit chosen by the user: asks first when that would stop an export.
fn ask_to_quit(app: &AppHandle) {
    use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};
    static ASKING: AtomicBool = AtomicBool::new(false);
    if must_save_before_quit() || !exporting() {
        return graceful_quit(app);
    }
    if QUITTING.load(Ordering::SeqCst) || ASKING.swap(true, Ordering::SeqCst) {
        return;
    }
    let handle = app.clone();
    let answered = move |quit: bool| {
        ASKING.store(false, Ordering::SeqCst);
        if quit {
            graceful_quit(&handle);
        }
    };
    #[cfg(debug_assertions)]
    if let Ok(answer) = std::env::var("CUECAST_DEBUG_QUIT") {
        log::info!("quit question answered: {answer}");
        return answered(answer == "quit");
    }
    app.dialog()
        .message(i18n::tr(
            "A video is still being exported. If you quit now, the export is cancelled.",
        ))
        .title("Cuecast")
        .kind(MessageDialogKind::Warning)
        .buttons(MessageDialogButtons::OkCancelCustom(
            i18n::tr("Quit").into(),
            i18n::tr("Keep Exporting").into(),
        ))
        .show(answered);
}

/// Whether quitting has to wait: for a recording, or for the user's answer.
fn hold_quit() -> bool {
    must_save_before_quit() || (!EXIT_OK.load(Ordering::SeqCst) && exporting())
}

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
            // A recording that was still starting when Quit was chosen is saved too.
            if capture::is_recording() && !capture::is_stopping() {
                let _ = stop_flow(&app);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        cancel_exports();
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
        if hold_quit() {
            if let Some(app) = APP_HANDLE.get() {
                ask_to_quit(app);
                return true;
            }
        }
        false
    })
    .unwrap_or(false);
    if intercept {
        TERMINATE_CANCEL
    } else {
        TERMINATE_NOW
    }
}

fn install_quit_guard() {
    use objc2::runtime::{AnyClass, Sel};
    unsafe {
        let Some(cls) = AnyClass::get(c"TaoAppDelegateParent") else {
            log::warn!("app delegate class not found; quit guard not installed");
            return;
        };
        let sel = Sel::register(c"applicationShouldTerminate:");
        let imp: objc2::runtime::Imp =
            std::mem::transmute(should_terminate as extern "C" fn(_, _, _) -> usize);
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
    let root = output_dir(app);
    let mut dirs = vec![root.clone()];
    if let Ok(rd) = std::fs::read_dir(&root) {
        dirs.extend(
            rd.flatten()
                .map(|e| e.path())
                .filter(|p| project::is_project_dir(p)),
        );
    }
    let (mut recovered, mut lost) = (0, 0);
    for dir in dirs {
        let (r, l) = recover_in(&dir);
        recovered += r;
        lost += l;
        if project::is_project_dir(&dir) {
            if r > 0 {
                if let Some(p) = project::load_or_guess(&dir) {
                    let video = dir.join(&p.video);
                    let meta = media::video_meta(&video);
                    project::update(&video, |p| {
                        p.state = "recovered".into();
                        p.duration = meta.duration;
                        p.width = meta.width;
                        p.height = meta.height;
                    });
                }
            } else if project::load(&dir)
                .map(|p| p.state == "recording" && dir.join(&p.video).exists())
                .unwrap_or(false)
            {
                // Finished, but Cuecast was closed before noting it: show it again.
                if let Some(p) = project::load(&dir) {
                    let video = dir.join(&p.video);
                    let meta = media::video_meta(&video);
                    project::update(&video, |p| {
                        p.state = "recovered".into();
                        p.duration = meta.duration;
                        p.width = meta.width;
                        p.height = meta.height;
                    });
                }
            } else if !dir_has_video(&dir) && l == 0 {
                // A project whose recording never started (or was lost entirely).
                if project::load(&dir)
                    .map(|p| p.state == "recording")
                    .unwrap_or(false)
                {
                    let _ = std::fs::remove_dir_all(&dir);
                }
            }
        }
    }
    if recovered > 0 {
        log::info!("recovered {recovered} recording(s)");
        add_notice(format!(
            "Cuecast closed unexpectedly last time. {recovered} recording{} {} recovered and saved to your Library{}.",
            if recovered == 1 { "" } else { "s" },
            if recovered == 1 { "was" } else { "were" },
            if lost > 0 { " (the last few seconds before the crash couldn’t be saved)" } else { "" }
        ));
    } else if lost > 0 {
        add_notice("Cuecast closed unexpectedly while recording last time, and that recording couldn’t be saved. The damaged file was moved to the Trash.".into());
    }
}

/// Saves the microphone of recovered parts that couldn't be mixed as the
/// project's microphone track, silent where the video already has the voice.
/// `unmixed`: index of the part, microphone file, its offset and its volume.
fn keep_voice_in_project(
    dir: &Path,
    video: &Path,
    spans: &[(usize, f64)],
    unmixed: &[(usize, PathBuf, f64, f64)],
) -> bool {
    let is_main = project::load_or_guess(dir).is_some_and(|p| dir.join(&p.video) == video);
    if !project::is_project_dir(dir)
        || !is_main
        || unmixed
            .iter()
            .any(|(i, f, _, _)| !media::has_audio(f) || !spans.iter().any(|(n, _)| n == i))
    {
        return false;
    }
    let parts: Vec<(Option<(PathBuf, f64)>, f64)> = spans
        .iter()
        .map(|(n, length)| {
            let voice = unmixed.iter().find(|(i, ..)| i == n);
            (voice.map(|(_, f, offset, _)| (f.clone(), *offset)), *length)
        })
        .collect();
    if !media::reads_to_end(video) {
        return false;
    }
    let file = dir.join(project::MIC_FILE);
    if let Err(e) = media::join_stem(&parts, &file) {
        log::warn!("recovery: microphone not kept in the project: {e}");
        return false;
    }
    if !media::reads_to_end(&file) {
        let _ = std::fs::remove_file(&file);
        return false;
    }
    project::update(video, |p| {
        p.microphone = Some(project::MIC_FILE.into());
        p.mic_missing_in_video = true;
        p.mic_volume = unmixed[0].3;
    });
    true
}

/// Whether `name` is a temporary copy that only Cuecast makes: "….mixing.mp4" and
/// "….joining.mp4" in a project, or next to the hidden parts of a recording. In the
/// recordings folder itself, the user's own files may have such names.
fn is_temp_copy(name: &str, in_project: bool) -> bool {
    let of_part = |stem: &str| {
        stem.starts_with('.')
            && stem
                .rsplit_once(".part")
                .is_some_and(|(_, n)| n.starts_with(|c: char| c.is_ascii_digit()))
    };
    [".mixing.", ".joining."].iter().any(|mark| {
        name.rsplit_once(mark).is_some_and(|(stem, ext)| {
            ["mp4", "mov", "m4a"].contains(&ext) && (in_project || of_part(stem))
        })
    })
}

/// Recovers the recordings left in one folder; returns (recovered, lost).
fn recover_in(dir: &Path) -> (usize, usize) {
    let dir = dir.to_path_buf();
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return (0, 0);
    };
    let in_project = project::is_project_dir(&dir);
    let mut groups: std::collections::BTreeMap<String, Vec<(usize, PathBuf)>> = Default::default();
    let mut side_files: Vec<PathBuf> = Vec::new();
    for entry in rd.flatten() {
        let p = entry.path();
        let name = p
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        if name.ends_with(".cuts.json") {
            continue; // read below, with its chunks
        }
        if is_temp_copy(&name, in_project)
            || name == ".project.json.tmp"
            || name == ".cuecast-write-test"
        {
            let _ = std::fs::remove_file(&p); // incomplete temporary copies
            continue;
        }
        if name.starts_with('.')
            && [".system.m4a", ".mic.m4a", ".ownmic.m4a", ".side.json"]
                .iter()
                .any(|e| name.ends_with(e))
        {
            side_files.push(p); // removed once the parts are recovered
            continue;
        }
        // ".{stem}.part{N}.{ext}"
        let Some(rest) = name.strip_prefix('.') else {
            continue;
        };
        let Some((head, ext)) = rest.rsplit_once('.') else {
            continue;
        };
        let Some((stem, n)) = head.rsplit_once(".part") else {
            continue;
        };
        let Ok(n) = n.parse::<usize>() else { continue };
        groups
            .entry(format!("{stem}.{ext}"))
            .or_default()
            .push((n, p));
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
        let good: Vec<PathBuf> = good
            .into_iter()
            .map(|(c, p)| {
                good_cuts.push(c);
                p
            })
            .collect();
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
        // Parts whose voice is only in Cuecast's own microphone recording.
        let mut unmixed: Vec<(usize, PathBuf, f64, f64)> = Vec::new();
        for (i, seg) in good.iter().enumerate() {
            let Some((side, sys_gain, mic_gain)) = sideaudio::load_note(seg) else {
                continue;
            };
            let mut offset = None;
            let mixed = media::align_side(seg, &side).and_then(|mut pl| {
                offset = pl
                    .iter()
                    .find(|p| p.kind == sideaudio::Source::Mic)
                    .map(|p| p.offset);
                mix_side(seg, &side, &mut pl, sys_gain, mic_gain)
            });
            match mixed {
                Ok(()) => log::info!("recovery: microphone restored"),
                Err(e) => {
                    log::warn!("recovery: microphone: {e}");
                    if let Some(mic) = side.mic {
                        unmixed.push((i, mic.path, offset.unwrap_or(0.0), mic_gain));
                    }
                }
            }
        }
        let mut target = dir.join(&final_name);
        if target.exists() {
            let stem = final_name
                .rsplit_once('.')
                .map(|x| x.0)
                .unwrap_or(&final_name)
                .to_string();
            let ext = final_name
                .rsplit_once('.')
                .map(|x| x.1)
                .unwrap_or("mp4")
                .to_string();
            target = dir.join(format!("{stem} (recovered).{ext}"));
        }
        let joined = media::finalize_segments_cut(&good, &good_cuts, &target);
        if let Err(e) = &joined {
            log::warn!("recovery join: {e}");
        }
        if !unmixed.is_empty() {
            let spans = joined.unwrap_or_default();
            if keep_voice_in_project(&dir, &target, &spans, &unmixed) {
                add_notice(i18n::tr(VOICE_IN_PROJECT).into());
            } else {
                let files: Vec<PathBuf> = unmixed.into_iter().map(|u| u.1).collect();
                if keep_voice(&files, &target) {
                    add_notice(i18n::tr(VOICE_IN_FILE).into());
                }
            }
        }
        media::make_visible(&target);
        recovered += 1;
    }
    for f in side_files {
        let _ = std::fs::remove_file(f);
    }
    (recovered, lost)
}

// ---------------------------------------------------------------------------
// Library
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct RecordingFile {
    /// Display name (project title or file name).
    name: String,
    /// The video to play / show (inside the project for projects).
    path: String,
    /// "project" | "video"
    kind: &'static str,
    size: u64,
    modified: i64,
}

fn mtime_ms(m: &std::fs::Metadata) -> i64 {
    m.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn dir_size(dir: &Path) -> u64 {
    std::fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .filter_map(|e| e.metadata().ok())
                .filter(|m| m.is_file())
                .map(|m| m.len())
                .sum()
        })
        .unwrap_or(0)
}

#[tauri::command]
fn list_recordings(app: AppHandle) -> Vec<RecordingFile> {
    let dir = output_dir(&app);
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for entry in rd.flatten() {
            let p = entry.path();
            let fname = p
                .file_name()
                .map(|f| f.to_string_lossy().to_string())
                .unwrap_or_default();
            if fname.starts_with('.') {
                continue;
            }
            if project::is_project_dir(&p) {
                let Some(proj) = project::load_or_guess(&p) else {
                    continue;
                };
                if proj.state == "recording" {
                    continue; // being recorded right now (or recovered at next launch)
                }
                let video = p.join(&proj.video);
                let Ok(meta) = std::fs::metadata(&video) else {
                    continue;
                };
                out.push(RecordingFile {
                    name: proj.title,
                    path: video.to_string_lossy().to_string(),
                    kind: "project",
                    size: dir_size(&p),
                    modified: mtime_ms(&meta),
                });
                continue;
            }
            let ext = p
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_lowercase();
            if !(ext == "mp4" || ext == "mov") || is_temp_copy(&fname, false) {
                continue;
            }
            let Ok(meta) = entry.metadata() else { continue };
            out.push(RecordingFile {
                name: p
                    .file_stem()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_default(),
                path: p.to_string_lossy().to_string(),
                kind: "video",
                size: meta.len(),
                modified: mtime_ms(&meta),
            });
        }
    }
    out.sort_by_key(|b| std::cmp::Reverse(b.modified));
    out
}

// ---------------------------------------------------------------------------
// Export
// ---------------------------------------------------------------------------

/// (key, label, box width, box height, H.264 bit rate, HEVC bit rate, audio bit rate)
const EXPORT_PRESETS: [(&str, &str, f64, f64, u32, u32, u32); 3] = [
    (
        "high", "High", 1920.0, 1080.0, 8_000_000, 5_000_000, 160_000,
    ),
    (
        "medium", "Medium", 1280.0, 720.0, 4_000_000, 2_500_000, 128_000,
    ),
    ("low", "Low", 960.0, 540.0, 1_600_000, 1_000_000, 96_000),
];

/// Output size and bit rates of a preset for a `w`×`h` video (never upscaled).
fn export_settings(
    preset: &str,
    w: f64,
    h: f64,
    hevc: bool,
) -> Option<(media::VideoEncoding, u32)> {
    let (_, _, mut bw, mut bh, h264, hevc_bps, audio) =
        *EXPORT_PRESETS.iter().find(|p| p.0 == preset)?;
    if h > w {
        std::mem::swap(&mut bw, &mut bh); // portrait video: portrait box
    }
    let scale = (bw / w.max(1.0)).min(bh / h.max(1.0)).min(1.0);
    let even = |v: f64| ((v * scale).round() as usize / 2 * 2).max(2);
    let (tw, th) = (even(w), even(h));
    let share = ((tw * th) as f64 / (bw * bh)).clamp(0.35, 1.0);
    let base = if hevc { hevc_bps } else { h264 };
    Some((
        media::VideoEncoding {
            hevc,
            width: tw,
            height: th,
            bitrate: (base as f64 * share) as u32,
        },
        audio,
    ))
}

/// What the export dialog needs to know about a recording.
#[tauri::command]
async fn export_plan(app: AppHandle, path: String) -> Result<Value, String> {
    let p = recording_path(&app, &path)?;
    let (title, proj) = match project::dir_of(&p) {
        Some(dir) => {
            let proj = project::load_or_guess(&dir);
            (project::title_of(&dir), proj)
        }
        None => (
            p.file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default(),
            None,
        ),
    };
    let p2 = p.clone();
    let meta = tauri::async_runtime::spawn_blocking(move || media::video_meta(&p2))
        .await
        .map_err(|e| e.to_string())?;
    let size = std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
    let mut presets = vec![json!({
        "key": "original", "label": "Original",
        "width": meta.width, "height": meta.height,
        "bytes_h264": size, "bytes_hevc": size,
    })];
    for (key, label, ..) in EXPORT_PRESETS {
        let (a, ab) = export_settings(key, meta.width, meta.height, false).unwrap_or((
            media::VideoEncoding {
                hevc: false,
                width: 0,
                height: 0,
                bitrate: 0,
            },
            0,
        ));
        let (b, _) = export_settings(key, meta.width, meta.height, true).unwrap_or((a.clone(), ab));
        let bytes = |v: u32| ((v + ab) as f64 / 8.0 * meta.duration) as u64;
        presets.push(json!({
            "key": key, "label": label, "width": a.width, "height": a.height,
            "bytes_h264": bytes(a.bitrate), "bytes_hevc": bytes(b.bitrate),
        }));
    }
    let adjustable = proj.as_ref().map(|p| p.volumes_adjustable).unwrap_or(false);
    let exports_dir = output_dir(&app).join("Exports");
    let _ = std::fs::create_dir_all(&exports_dir);
    let exports_dir = exports_dir.to_string_lossy().to_string();
    Ok(json!({
        "title": title,
        "duration": meta.duration,
        "width": meta.width,
        "height": meta.height,
        "thumbnail": meta.thumbnail,
        "is_project": proj.is_some(),
        "volumes_adjustable": adjustable,
        "has_mic": adjustable && proj.as_ref().map(|p| p.microphone.is_some()).unwrap_or(false),
        "has_system": adjustable && proj.as_ref().map(|p| p.system_audio.is_some()).unwrap_or(false),
        "mic_volume": proj.as_ref().map(|p| p.mic_volume).unwrap_or(1.0),
        "system_volume": proj.as_ref().map(|p| p.system_volume).unwrap_or(1.0),
        "default_dir": exports_dir,
        "format": if p.extension().is_some_and(|e| e.eq_ignore_ascii_case("mov")) { "mov" } else { "mp4" },
        "presets": presets,
    }))
}

#[derive(Deserialize)]
struct ExportArgs {
    path: String,
    preset: String,
    #[serde(default)]
    hevc: bool,
    mic_volume: Option<f64>,
    system_volume: Option<f64>,
    dest: String,
}

static EXPORT_ID: AtomicU64 = AtomicU64::new(1);
static EXPORTS: Mutex<Vec<(u64, Arc<AtomicBool>)>> = Mutex::new(Vec::new());
/// Where each running export saves to.
static EXPORT_DESTS: Mutex<Vec<(u64, PathBuf)>> = Mutex::new(Vec::new());

/// Unfinished files of exports that Cuecast was killed in the middle of.
static EXPORT_LEFTOVERS: Mutex<Vec<(PathBuf, String)>> = Mutex::new(Vec::new());

/// What the names of an export's temporary files start with.
fn export_prefix(name: &str, id: u64) -> String {
    format!(".{name}.exporting-{}-{id}.", std::process::id())
}

fn export_note(app: &AppHandle) -> PathBuf {
    app.state::<AppState>()
        .settings_path
        .with_file_name("exports-running.json")
}

/// Notes on disk which temporary files the running exports use, so that exactly
/// those can be removed at the next launch if Cuecast is killed.
fn note_exports(app: &AppHandle, dests: &[(u64, PathBuf)]) {
    let mut list = capture::lock(&EXPORT_LEFTOVERS).clone();
    list.extend(dests.iter().filter_map(|(id, d)| {
        let name = d.file_name()?.to_string_lossy();
        Some((d.parent()?.to_path_buf(), export_prefix(&name, *id)))
    }));
    let note = export_note(app);
    let r = if list.is_empty() {
        std::fs::remove_file(&note)
    } else {
        google::write_private(&note, &json!(list).to_string())
    };
    if let Err(e) = r.or_else(|e| match e.kind() {
        std::io::ErrorKind::NotFound => Ok(()),
        _ => Err(e),
    }) {
        log::warn!("running exports not noted: {e}");
    }
}

fn remove_export_files(dir: &Path, prefix: &str) {
    // Never anything but the hidden files an export makes.
    if !prefix.starts_with('.') || !prefix.contains(".exporting-") {
        return;
    }
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        if e.file_name().to_string_lossy().starts_with(prefix) {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// Removes what exports left behind when Cuecast was killed. A folder that isn't
/// there (a disconnected disk) is tried again at the next launch.
fn clean_exports(app: &AppHandle) {
    let list: Vec<(PathBuf, String)> = std::fs::read_to_string(export_note(app))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default();
    let (here, gone): (Vec<_>, Vec<_>) = list.into_iter().partition(|(d, _)| d.is_dir());
    for (dir, prefix) in &here {
        remove_export_files(dir, prefix);
    }
    let dests = capture::lock(&EXPORT_DESTS);
    *capture::lock(&EXPORT_LEFTOVERS) = gone;
    note_exports(app, &dests);
}

/// Exports a recording at the chosen quality and volumes to `dest`. Runs in the
/// background; reports "export-progress" and "export-done" events. Returns its id.
#[tauri::command]
fn export_recording(app: AppHandle, args: ExportArgs) -> Result<u64, String> {
    start_export(app, args, Arc::new(AtomicBool::new(false)), None)
}

/// Receives an export's progress and result instead of the window's events.
struct ExportHook {
    progress: Box<dyn Fn(f64) + Send + Sync>,
    done: Box<dyn FnOnce(Result<(), String>) + Send>,
}

fn start_export(
    app: AppHandle,
    args: ExportArgs,
    cancel: Arc<AtomicBool>,
    hook: Option<ExportHook>,
) -> Result<u64, String> {
    if QUITTING.load(Ordering::SeqCst) {
        return Err("Cuecast is quitting.".into());
    }
    if capture::is_recording() {
        return Err("Finish the recording first — exporting uses the same video encoder.".into());
    }
    let src = recording_path(&app, &args.path)?;
    let dest = PathBuf::from(&args.dest);
    let ext = dest
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();
    if ext != "mp4" && ext != "mov" {
        return Err("Exports are saved as .mp4 or .mov files.".into());
    }
    // Compare real paths: a link or a different letter case must not reach the recording.
    let real_dest = dest
        .parent()
        .and_then(|p| std::fs::canonicalize(p).ok())
        .zip(dest.file_name())
        .map(|(p, n)| p.join(n))
        .unwrap_or_else(|| dest.clone());
    let same = |a: &Path, b: &Path| {
        a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
    };
    if project::dir_of(&dest).is_some()
        || project::dir_of(&real_dest).is_some()
        || same(&real_dest, &src)
    {
        return Err("Choose a place outside the project to save the video.".into());
    }
    let parent = dest
        .parent()
        .ok_or("Choose a folder to save the video in.")?
        .to_path_buf();
    std::fs::create_dir_all(&parent).map_err(|e| format!("Couldn’t create the folder: {e}"))?;

    let meta = media::video_meta(&src);
    // Kept as recorded, but in the other kind of file: the tracks are moved over.
    let other_kind = !src
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case(&ext));
    let encoding = if args.preset == "original" {
        None
    } else {
        Some(
            export_settings(&args.preset, meta.width, meta.height, args.hevc)
                .ok_or("Unknown quality")?,
        )
    };
    // Other volumes than recorded: mix the separately kept tracks.
    let mut stems = None;
    if let Some(dir) = project::dir_of(&src) {
        if let Some(p) = project::load_or_guess(&dir) {
            let mv = args.mic_volume.unwrap_or(p.mic_volume).clamp(0.0, 2.0);
            let sv = args
                .system_volume
                .unwrap_or(p.system_volume)
                .clamp(0.0, 2.0);
            let changed = (mv - p.mic_volume).abs() > 0.005 || (sv - p.system_volume).abs() > 0.005;
            if p.mic_missing_in_video && p.microphone.is_some() {
                // The video has no voice: always add the separate track.
                let mut v: media::Stems = Vec::new();
                if let Some(m) = &p.microphone {
                    v.push((dir.join(m), p.mic_delay, mv));
                }
                v.push((
                    p.system_audio
                        .as_ref()
                        .map(|f| dir.join(f))
                        .unwrap_or_else(|| src.clone()),
                    0.0,
                    sv,
                ));
                stems = Some(v);
            } else if p.volumes_adjustable && changed {
                let mut v: media::Stems = Vec::new();
                if let Some(m) = &p.microphone {
                    v.push((dir.join(m), p.mic_delay, mv));
                }
                if let Some(sa) = &p.system_audio {
                    v.push((dir.join(sa), 0.0, sv));
                }
                stems = Some(v);
            }
        }
    }
    let size = std::fs::metadata(&src).map(|m| m.len()).unwrap_or(0);
    // Re-encoding usually halves the size; a copy needs the full size, unless it's a
    // clone on the same disk, which takes no space.
    let need = match (&encoding, &stems) {
        (None, None) if !other_kind && same_disk(&src, &parent) => 0,
        (None, _) => size,
        _ => size / 2,
    } + MIN_FREE_BYTES / 2;
    if let Some(free) = free_bytes(&parent) {
        if free < need {
            return Err("There isn’t enough free disk space there to export this video.".into());
        }
    }

    let id = EXPORT_ID.fetch_add(1, Ordering::SeqCst);
    {
        let mut exports = capture::lock(&EXPORTS);
        if updates::installing() {
            return Err(i18n::tr("Cuecast is installing an update.").into());
        }
        let mut dests = capture::lock(&EXPORT_DESTS);
        if dests.iter().any(|(_, d)| d == &dest) {
            return Err("Another export is already saving to this file. Wait for it to finish, or choose another name.".into());
        }
        dests.push((id, dest.clone()));
        note_exports(&app, &dests);
        exports.push((id, cancel.clone()));
    }
    log::info!(
        "export {id}: {} ({}{})",
        args.preset,
        if args.hevc { "HEVC" } else { "H.264" },
        if stems.is_some() { ", new volumes" } else { "" }
    );
    std::thread::spawn(move || {
        let name = dest
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        // The temporary file, plus any helper copies AVFoundation puts next to it.
        let prefix = export_prefix(&name, id);
        let tmp = parent.join(format!("{prefix}{ext}"));
        let last = Mutex::new(std::time::Instant::now() - Duration::from_secs(1));
        let app2 = app.clone();
        let (on_progress, on_done) = hook.map(|h| (h.progress, h.done)).unzip();
        let progress = move |f: f64| {
            let mut l = capture::lock(&last);
            if l.elapsed() >= Duration::from_millis(200) || f >= 1.0 {
                *l = std::time::Instant::now();
                if let Some(p) = &on_progress {
                    p(f);
                    return;
                }
                let _ = app2.emit("export-progress", json!({ "id": id, "progress": f }));
            }
        };
        let result = match (&encoding, &stems) {
            // Nothing to change: a plain copy is exact and fast.
            (None, None) if !other_kind => copy_file(&src, &tmp, &cancel, &progress)
                .and_then(|_| std::fs::rename(&tmp, &dest).map_err(|e| e.to_string())),
            _ => media::convert(&media::Conversion {
                video: &src,
                encoding: encoding.as_ref().map(|e| e.0.clone()),
                stems: stems.clone(),
                audio_bitrate: encoding.as_ref().map(|e| e.1).unwrap_or(192_000),
                out: &dest,
                tmp: tmp.clone(),
                progress: &progress,
                cancel: &cancel,
                for_sharing: true,
            }),
        };
        remove_export_files(&parent, &prefix);
        {
            let mut dests = capture::lock(&EXPORT_DESTS);
            dests.retain(|(i, _)| *i != id);
            note_exports(&app, &dests);
        }
        capture::lock(&EXPORTS).retain(|(i, _)| *i != id);
        let cancelled = matches!(&result, Err(e) if e == "cancelled");
        match &result {
            Ok(()) => log::info!(
                "export {id} done: {} bytes",
                std::fs::metadata(&dest).map(|m| m.len()).unwrap_or(0)
            ),
            Err(e) => log::warn!("export {id}: {e}"),
        }
        if let Some(done) = on_done {
            if cancelled && QUITTING.load(Ordering::SeqCst) {
                // Not the user's choice: a course or YouTube video stays in its list,
                // where the next launch offers to try it again.
                std::mem::forget(done);
                return;
            }
            return done(result);
        }
        let _ = app.emit(
            "export-done",
            json!({
                "id": id,
                "path": dest.to_string_lossy(),
                "cancelled": cancelled,
                "error": result.err().filter(|_| !cancelled),
            }),
        );
    });
    Ok(id)
}

fn same_disk(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (std::fs::metadata(a), std::fs::metadata(b)) {
        (Ok(x), Ok(y)) => x.dev() == y.dev(),
        _ => false,
    }
}

/// Copies a file for an "Original" export: an instant clone on the same disk,
/// otherwise in pieces, so it reports progress and can be cancelled.
fn copy_file(
    src: &Path,
    dest: &Path,
    cancel: &AtomicBool,
    progress: &dyn Fn(f64),
) -> Result<(), String> {
    use std::io::{Read, Write};
    use std::os::unix::ffi::OsStrExt;
    let _ = std::fs::remove_file(dest);
    if let (Ok(s), Ok(d)) = (
        std::ffi::CString::new(src.as_os_str().as_bytes()),
        std::ffi::CString::new(dest.as_os_str().as_bytes()),
    ) {
        if unsafe { libc::clonefile(s.as_ptr(), d.as_ptr(), 0) } == 0 {
            progress(1.0);
            return Ok(());
        }
    }
    let total = std::fs::metadata(src).map(|m| m.len()).unwrap_or(0).max(1);
    let mut r = std::fs::File::open(src).map_err(|e| e.to_string())?;
    let mut w = std::fs::File::create(dest).map_err(|e| e.to_string())?;
    let mut buf = vec![0u8; 8 << 20];
    let mut done = 0u64;
    loop {
        if cancel.load(Ordering::SeqCst) {
            return Err("cancelled".into());
        }
        let n = r.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        w.write_all(&buf[..n]).map_err(|e| e.to_string())?;
        done += n as u64;
        progress(done as f64 / total as f64);
    }
    w.sync_all().map_err(|e| e.to_string())
}

/// A project opened from Finder before the window was ready.
static PENDING_OPEN: Mutex<Option<Value>> = Mutex::new(None);

#[tauri::command]
fn take_pending_open() -> Option<Value> {
    capture::lock(&PENDING_OPEN).take()
}

/// Debug builds only: lets UI checks open a page / dialog at launch.
#[tauri::command]
fn debug_ui() -> Value {
    if !cfg!(debug_assertions) {
        return Value::Null;
    }
    json!({
        "page": std::env::var("CUECAST_DEBUG_PAGE").ok(),
        "focus": std::env::var("CUECAST_DEBUG_FOCUS").ok(),
        "click": std::env::var("CUECAST_DEBUG_CLICK").ok(),
        "key": std::env::var("CUECAST_DEBUG_KEY").ok(),
        "bar": std::env::var("CUECAST_DEBUG_BAR").ok(),
        "export": std::env::var("CUECAST_DEBUG_EXPORT").ok(),
        "noanim": std::env::var("CUECAST_DEBUG_NOANIM").is_ok(),
    })
}

#[tauri::command]
fn cancel_export(id: u64) {
    if let Some((_, c)) = capture::lock(&EXPORTS).iter().find(|(i, _)| *i == id) {
        c.store(true, Ordering::SeqCst);
    }
}

/// Opens or reveals an exported video (anywhere the user saved it).
#[tauri::command]
fn open_export(path: String, reveal: bool) -> Result<(), String> {
    let p = PathBuf::from(&path);
    let ext = p
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();
    if !(ext == "mp4" || ext == "mov") || !p.is_file() {
        return Err("That video no longer exists.".into());
    }
    let mut cmd = std::process::Command::new("open");
    if reveal {
        cmd.arg("-R");
    }
    let _ = cmd.arg(&p).status();
    Ok(())
}

#[tauri::command]
async fn recording_meta(path: String) -> media::VideoMeta {
    tauri::async_runtime::spawn_blocking(move || media::video_meta(Path::new(&path)))
        .await
        .unwrap_or(media::VideoMeta {
            duration: 0.0,
            width: 0.0,
            height: 0.0,
            thumbnail: None,
        })
}

/// Only recordings inside the recordings folder may be opened / revealed / trashed.
fn recording_path(app: &AppHandle, path: &str) -> Result<PathBuf, String> {
    let p =
        std::fs::canonicalize(path).map_err(|_| "That recording no longer exists.".to_string())?;
    let dir = std::fs::canonicalize(output_dir(app)).map_err(|e| e.to_string())?;
    let ext = p
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();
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
    let target = project::dir_of(&p).unwrap_or(p);
    let _ = std::process::Command::new("open")
        .arg("-R")
        .arg(&target)
        .status();
    Ok(())
}

#[tauri::command]
fn trash_file(app: AppHandle, path: String) -> Result<(), String> {
    let p = recording_path(&app, &path)?;
    // A project is deleted as a whole (video, separate audio, project file), but
    // only one inside the recordings folder, never a folder that holds it.
    let dir = std::fs::canonicalize(output_dir(&app)).map_err(|e| e.to_string())?;
    let target = project::dir_of(&p)
        .filter(|d| d.starts_with(&dir) && *d != dir)
        .unwrap_or(p);
    native::move_to_trash(&target.to_string_lossy())
}

/// After a click on the recording bar / camera bubble, give the keyboard back
/// to the app being presented.
#[tauri::command]
fn return_focus(app: AppHandle) {
    if capture::is_recording() {
        let _ = app.run_on_main_thread(native::return_focus);
    }
}

#[tauri::command]
fn open_acknowledgements(app: AppHandle) -> Result<(), String> {
    let path = app
        .path()
        .resolve(
            "THIRD_PARTY_LICENSES.txt",
            tauri::path::BaseDirectory::Resource,
        )
        .map_err(|e| e.to_string())?;
    std::process::Command::new("open")
        .arg("-e")
        .arg(path)
        .status()
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
fn show_main_window(app: AppHandle) {
    show_main(&app);
}

#[tauri::command]
fn relaunch(app: AppHandle) {
    if must_save_before_quit() || QUITTING.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(move || {
        cancel_exports();
        EXIT_OK.store(true, Ordering::SeqCst);
        desktop::restore_icons();
        app.restart();
    });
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
    let _ = std::process::Command::new("open")
        .arg(output_dir(&app))
        .status();
}

// ---------------------------------------------------------------------------
// App
// ---------------------------------------------------------------------------

fn tray_menu(app: &AppHandle) -> tauri::Result<Menu<tauri::Wry>> {
    let recording = capture::is_recording();
    let record = MenuItem::with_id(
        app,
        "tray-record",
        with_shortcut(
            i18n::tr(if recording {
                "Stop Recording"
            } else {
                "Start Recording"
            }),
            shortcuts::Action::Record,
        ),
        true,
        None::<&str>,
    )?;
    *TRAY_RECORD_ITEM.lock().unwrap_or_else(|p| p.into_inner()) =
        Some(capture::SendBox(record.clone()));
    let pause = MenuItem::with_id(
        app,
        "tray-pause",
        with_shortcut(
            i18n::tr(if recording && capture::is_paused() {
                "Resume Recording"
            } else {
                "Pause Recording"
            }),
            shortcuts::Action::Pause,
        ),
        recording,
        None::<&str>,
    )?;
    *TRAY_PAUSE_ITEM.lock().unwrap_or_else(|p| p.into_inner()) =
        Some(capture::SendBox(pause.clone()));
    let prompter = MenuItem::with_id(
        app,
        "tray-prompter",
        i18n::tr("Show / Hide Teleprompter"),
        true,
        None::<&str>,
    )?;
    let show = MenuItem::with_id(
        app,
        "tray-show",
        i18n::tr("Open Cuecast"),
        true,
        None::<&str>,
    )?;
    let bar = MenuItem::with_id(
        app,
        "tray-bar",
        i18n::tr("Show Recorder Bar"),
        true,
        None::<&str>,
    )?;
    let folder = MenuItem::with_id(
        app,
        "tray-folder",
        i18n::tr("Open Recordings Folder"),
        true,
        None::<&str>,
    )?;
    let at_login = CheckMenuItem::with_id(
        app,
        "tray-login",
        i18n::tr("Open at Login"),
        true,
        login::state() == login::State::On,
        None::<&str>,
    )?;
    *TRAY_LOGIN_ITEM.lock().unwrap_or_else(|p| p.into_inner()) =
        Some(capture::SendBox(at_login.clone()));
    let quit = MenuItem::with_id(
        app,
        "tray-quit",
        i18n::tr("Quit Cuecast"),
        true,
        None::<&str>,
    )?;
    let menu = Menu::with_items(
        app,
        &[
            &record,
            &pause,
            &prompter,
            &PredefinedMenuItem::separator(app)?,
            &show,
            &bar,
            &folder,
            &PredefinedMenuItem::separator(app)?,
            &at_login,
            &quit,
        ],
    )?;
    if updates::enabled() {
        menu.insert(&update_item(app, "tray-update")?, 7)?;
    }
    Ok(menu)
}

/// The standard macOS menu with Cuecast's own app menu.
fn standard_menu(app: &AppHandle) -> tauri::Result<Menu<tauri::Wry>> {
    let about = PredefinedMenuItem::about(
        app,
        Some(i18n::tr("About Cuecast")),
        Some(AboutMetadata {
            name: Some("Cuecast".into()),
            version: Some(app.package_info().version.to_string()),
            copyright: app.config().bundle.copyright.clone(),
            ..Default::default()
        }),
    )?;
    let settings = MenuItem::with_id(
        app,
        "app-settings",
        i18n::tr("Settings…"),
        true,
        Some("Cmd+,"),
    )?;
    let app_menu = Submenu::with_items(
        app,
        "Cuecast",
        true,
        &[
            &about,
            &PredefinedMenuItem::separator(app)?,
            &settings,
            &PredefinedMenuItem::separator(app)?,
            &PredefinedMenuItem::services(app, Some(i18n::tr("Services")))?,
            &PredefinedMenuItem::separator(app)?,
            &PredefinedMenuItem::hide(app, Some(i18n::tr("Hide Cuecast")))?,
            &PredefinedMenuItem::hide_others(app, Some(i18n::tr("Hide Others")))?,
            &PredefinedMenuItem::show_all(app, Some(i18n::tr("Show All")))?,
            &PredefinedMenuItem::separator(app)?,
            &PredefinedMenuItem::quit(app, Some(i18n::tr("Quit Cuecast")))?,
        ],
    )?;
    if updates::enabled() {
        app_menu.insert(&update_item(app, "app-update")?, 1)?;
    }
    let menu = Menu::default(app)?;
    menu.remove_at(0)?;
    menu.prepend(&app_menu)?;
    Ok(menu)
}

fn update_item(app: &AppHandle, id: &str) -> tauri::Result<MenuItem<tauri::Wry>> {
    MenuItem::with_id(app, id, i18n::tr("Check for Updates…"), true, None::<&str>)
}

/// What the main window should do for a menu item, kept until it has loaded.
static MENU_ACTION: Mutex<Option<&'static str>> = Mutex::new(None);

fn menu_action(app: &AppHandle, action: &'static str) {
    *capture::lock(&MENU_ACTION) = Some(action);
    show_main(app);
    let _ = app.emit_to("main", "menu-action", ());
}

#[tauri::command]
fn take_menu_action() -> Option<&'static str> {
    capture::lock(&MENU_ACTION).take()
}

/// The window menu: the standard macOS menu with Profiles at the top of File.
fn app_menu(app: &AppHandle) -> tauri::Result<Menu<tauri::Wry>> {
    let menu = standard_menu(app)?;
    let state = profiles::profiles_state(app.clone());
    let active = state["active"].as_str().unwrap_or("");
    let profiles_menu = Submenu::with_id(app, "menu-profiles", i18n::tr("Profiles"), true)?;
    let list = state["profiles"].as_array().cloned().unwrap_or_default();
    for p in &list {
        let id = p["id"].as_str().unwrap_or("");
        let item = CheckMenuItem::with_id(
            app,
            format!("profile:{id}"),
            p["name"].as_str().unwrap_or(""),
            true,
            id == active,
            None::<&str>,
        )?;
        profiles_menu.append(&item)?;
    }
    if list.is_empty() {
        let none = MenuItem::with_id(
            app,
            "menu-profile-none",
            i18n::tr("No Profiles Yet"),
            false,
            None::<&str>,
        )?;
        profiles_menu.append(&none)?;
    }
    profiles_menu.append_items(&[
        &PredefinedMenuItem::separator(app)?,
        &MenuItem::with_id(
            app,
            "menu-profile-new",
            i18n::tr("New Profile…"),
            true,
            None::<&str>,
        )?,
        &MenuItem::with_id(
            app,
            "menu-profile-manage",
            i18n::tr("Manage Profiles…"),
            true,
            None::<&str>,
        )?,
    ])?;
    let file = menu.items()?.into_iter().find_map(|i| match i {
        MenuItemKind::Submenu(s) if s.text().is_ok_and(|t| t == "File") => Some(s),
        _ => None,
    });
    #[cfg(debug_assertions)]
    log::info!(
        "menu: in File: {}, profiles: {:?}, active: {active:?}",
        file.is_some(),
        list.iter().map(|p| p["name"].clone()).collect::<Vec<_>>()
    );
    match file {
        Some(file) => {
            file.prepend_items(&[&profiles_menu, &PredefinedMenuItem::separator(app)?])?;
        }
        None => {
            menu.append(&profiles_menu)?;
        }
    }
    Ok(menu)
}

/// Rebuilds the window menu (after profiles or the language changed). Always on
/// the main thread, so rebuilds from different threads land in order.
pub(crate) fn refresh_app_menu(app: &AppHandle) {
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || match app_menu(&handle) {
        Ok(menu) => {
            let _ = handle.set_menu(menu);
        }
        Err(e) => log::warn!("menu: {e}"),
    });
}

fn app_menu_clicked(app: &AppHandle, id: &str) {
    match id {
        "app-update" => menu_action(app, "update"),
        "app-settings" => menu_action(app, "settings"),
        "menu-profile-new" | "menu-profile-manage" => {
            show_main(app);
            let what = if id == "menu-profile-new" {
                "new"
            } else {
                "manage"
            };
            let _ = app.emit_to("main", "menu-profiles", what);
        }
        _ => {
            let Some(pid) = id.strip_prefix("profile:") else {
                return;
            };
            let (app, pid) = (app.clone(), pid.to_string());
            std::thread::spawn(move || {
                let result = profiles::profile_apply(app.clone(), pid.clone());
                // macOS ticks the item on click; put the ticks back as they really are.
                refresh_app_menu(&app);
                match result {
                    Ok(_) => {
                        let _ = app.emit_to("main", "profile-applied", json!({ "id": pid }));
                    }
                    // The window may be hidden (while recording), so say it here.
                    Err(e) => {
                        use tauri_plugin_dialog::{DialogExt, MessageDialogKind};
                        app.dialog()
                            .message(i18n::tr_text(&e))
                            .title("Cuecast")
                            .kind(MessageDialogKind::Warning)
                            .show(|_| {});
                    }
                }
            });
        }
    }
}

fn refresh_tray_language(app: &AppHandle) {
    let tray = capture::lock(&app.state::<AppState>().tray).clone();
    refresh_app_menu(app);
    let Some(tray) = tray else { return };
    if let Ok(menu) = tray_menu(app) {
        let _ = tray.set_menu(Some(menu));
    }
    sync_login_state(app);
    if capture::is_recording() {
        let _ = tray.set_tooltip(Some(i18n::tr("Cuecast — recording")));
    }
}

fn build_tray(app: &AppHandle) -> tauri::Result<TrayIcon> {
    let menu = tray_menu(app)?;
    let icon = tauri::image::Image::from_bytes(include_bytes!("../icons/tray.png"))?;
    TrayIconBuilder::with_id("cuecast-tray")
        .icon_templated(icon)
        .tooltip("Cuecast")
        .menu(&menu)
        .show_menu_on_left_click(true)
        .on_tray_icon_event(|tray, event| {
            if let tauri::tray::TrayIconEvent::Enter { .. } = event {
                sync_login_state(tray.app_handle());
            }
        })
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
            "tray-bar" => {
                if let Err(e) = open_bar(app.clone()) {
                    log::info!("recorder bar: {e}");
                }
            }
            "tray-folder" => open_output_dir(app.clone()),
            "tray-login" => tray_login_clicked(app),
            "tray-update" => menu_action(app, "update"),
            "tray-quit" => ask_to_quit(app),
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
    eprintln!(
        "[selftest] {} displays, {} windows",
        sources.displays.len(),
        sources.windows.len()
    );
    for w in &sources.windows {
        eprintln!(
            "[selftest] window {} '{}' / {} {}x{}",
            w.id, w.title, w.app, w.width, w.height
        );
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
            ws.notificationCenter()
                .postNotificationName_object(objc2_app_kit::NSWorkspaceWillSleepNotification, None);
        });
        std::thread::sleep(Duration::from_secs(2));
        eprintln!(
            "[selftest] after sleep notification: paused={} at {:.2}s",
            capture::is_paused(),
            capture::recorded_seconds()
        );
        eprintln!("[selftest] resume: {:?}", resume_flow(&app));
        std::thread::sleep(Duration::from_secs(2));
        eprintln!("[selftest] stop: {:?}", stop_flow(&app));
        return;
    }
    if std::env::var("CUECAST_SELFTEST_QUIT").is_ok() {
        // Same message the Quit menu item / Dock / logout send.
        std::thread::sleep(Duration::from_secs(3));
        eprintln!(
            "[selftest] sending terminate: at {:.2}s",
            capture::recorded_seconds()
        );
        let _ = app.run_on_main_thread(|| {
            if let Some(mtm) = objc2::MainThreadMarker::new() {
                objc2_app_kit::NSApplication::sharedApplication(mtm).terminate(None);
            }
        });
        std::thread::sleep(Duration::from_secs(1));
        eprintln!(
            "[selftest] still alive after terminate: recording={} finalizing={}",
            capture::is_recording(),
            FINALIZING.load(Ordering::SeqCst)
        );
        return;
    }
    if std::env::var("CUECAST_SELFTEST_PAUSE").is_ok() {
        // "quiet": nothing is played.
        let quiet = std::env::var("CUECAST_SELFTEST_PAUSE").as_deref() == Ok("quiet");
        let beep = || {
            if quiet {
                return;
            }
            let _ = std::process::Command::new("afplay")
                .arg("/System/Library/Sounds/Sosumi.aiff")
                .status();
        };
        std::thread::sleep(Duration::from_secs(2));
        eprintln!(
            "[selftest] pause: {:?} at {:.2}s",
            pause_flow(&app),
            capture::recorded_seconds()
        );
        std::thread::sleep(Duration::from_millis(500));
        beep(); // must NOT be in the video
        std::thread::sleep(Duration::from_millis(1500));
        eprintln!(
            "[selftest] paused={} at {:.2}s",
            capture::is_paused(),
            capture::recorded_seconds()
        );
        eprintln!("[selftest] resume: {:?}", resume_flow(&app));
        std::thread::sleep(Duration::from_millis(700));
        beep(); // must be in the video, ~2.7s in
        std::thread::sleep(Duration::from_millis(1000));
        if std::env::var("CUECAST_SELFTEST_PAUSE").as_deref() == Ok("end") {
            eprintln!("[selftest] pause before stop: {:?}", pause_flow(&app));
        }
    } else {
        let secs = std::env::var("CUECAST_SELFTEST_SECS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(4);
        std::thread::sleep(Duration::from_secs(secs));
    }
    eprintln!("[selftest] recorded {:.2}s", capture::recorded_seconds());
    eprintln!("[selftest] stop: {:?}", stop_flow(&app));
}

fn main() {
    // Started by Claude as its MCP server: talk MCP on stdin/stdout, no window.
    if std::env::args().nth(1).as_deref() == Some("--mcp") {
        mcp::serve_stdio();
        return;
    }
    let mut builder = tauri::Builder::default();
    // A second launch just brings the running Cuecast forward (debug test runs
    // with their own folder may run next to an installed copy).
    if selftest_dir().is_none() {
        builder = builder.plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            if !capture::is_recording() {
                show_main(app);
            }
        }));
    }
    let mut app = builder
        .activate_ignoring_other_apps(false)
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
                    match shortcuts::action_of(shortcut) {
                        Some(shortcuts::Action::Record) => toggle_recording_from_anywhere(app),
                        Some(shortcuts::Action::Pause) => {
                            let app = app.clone();
                            std::thread::spawn(move || {
                                let _ = toggle_pause_flow(&app);
                            });
                        }
                        Some(shortcuts::Action::Prompter) => {
                            let _ = app.emit("prompter-control", "toggle");
                        }
                        None => {}
                    }
                })
                .build(),
        )
        .setup(move |app| {
            let at_login = login::launched_at_login();
            let handle = app.handle().clone();
            let _ = APP_HANDLE.set(handle.clone());
            std::panic::set_hook(Box::new(|info| {
                log::error!("panic: {info}");
            }));
            log::info!("Cuecast {} starting", app.package_info().version);
            if selftest_dir().is_none() {
                desktop::recover();
            }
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
                        // Answer as soon as the part is saved: the menu bar update
                        // below needs the thread that is waiting here.
                        let r = capture::pause();
                        let paused = r.is_ok();
                        let _ = tx.send(r);
                        if paused {
                            after_pause(&h2);
                        }
                    });
                    // Hold the notification briefly so the pause finishes before the Mac sleeps.
                    let _ = rx.recv_timeout(Duration::from_secs(5));
                });
            }
            let config_dir = config_dir(&handle);
            let _ = std::fs::create_dir_all(&config_dir);
            let settings_path = config_dir.join("settings.json");
            let mut settings = default_settings();
            if let Ok(text) = std::fs::read_to_string(&settings_path) {
                match serde_json::from_str::<Value>(&text) {
                    Ok(saved) if saved.is_object() => {
                        merge_json(&mut settings, &saved);
                        normalize_presence(&mut settings);
                    }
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
            i18n::apply(settings["language"].as_str().unwrap_or("system"));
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

            refresh_app_menu(&handle);
            app.on_menu_event(|app, event| app_menu_clicked(app, event.id().as_ref()));
            if let Ok(tray) = build_tray(&handle) {
                *app.state::<AppState>().tray.lock().unwrap_or_else(|p| p.into_inner()) = Some(tray);
            }
            sync_login_state(&handle);
            apply_presence(&handle);
            if at_login {
                log::info!("opened at login; staying hidden");
            } else {
                if let Some(mtm) = objc2::MainThreadMarker::new() {
                    objc2_app_kit::NSApplication::sharedApplication(mtm).activate();
                }
                show_main(&handle);
            }
            #[cfg(debug_assertions)]
            if let Ok(mode) = std::env::var("CUECAST_SELFTEST") {
                let h = handle.clone();
                std::thread::spawn(move || selftest(h, mode));
            }
            // Debug: CUECAST_DEBUG_EXPORT_RUN="video|preset|hevc(0/1)|mic|system|dest",
            // one export per line, timed (see scripts/bench-export.py).
            #[cfg(debug_assertions)]
            if let Ok(spec) = std::env::var("CUECAST_DEBUG_EXPORT_RUN") {
                let h = handle.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_secs(1));
                    let (tx, rx) = std::sync::mpsc::channel::<String>();
                    let tx = Mutex::new(tx);
                    h.listen("export-done", move |e| { let _ = capture::lock(&tx).send(e.payload().to_string()); });
                    for line in spec.lines() {
                        let f: Vec<&str> = line.split('|').collect();
                        let num = |i: usize| f.get(i).and_then(|v| v.parse::<f64>().ok());
                        let began = std::time::Instant::now();
                        let r = export_recording(h.clone(), ExportArgs {
                            path: f[0].into(), preset: f[1].into(), hevc: f.get(2) == Some(&"1"),
                            mic_volume: num(3), system_volume: num(4), dest: f[5].into(),
                        });
                        eprintln!("[exporttest] started: {r:?}");
                        if r.is_ok() {
                            let done = rx.recv_timeout(Duration::from_secs(3600));
                            eprintln!("[exporttest] seconds: {:.4}", began.elapsed().as_secs_f64());
                            eprintln!("[exporttest] done: {done:?}");
                        }
                    }
                    h.exit(0);
                });
            }
            // Only start/stop is global all the time; pause and prompter keys are
            // claimed while recording (see shortcuts.rs).
            courses::init(&courses::settings_dir(&handle));
            youtube::init(&courses::settings_dir(&handle));
            mcp::init(&handle);
            if let Some(msg) = shortcuts::init(&handle, &json!({ "shortcuts": setting(&handle, "shortcuts") })) {
                add_notice(msg);
            }
            refresh_shortcut_labels(&handle);
            #[cfg(debug_assertions)]
            if std::env::var("CUECAST_DEBUG_YOUTUBE").is_ok() {
                youtube::debug_run(handle.clone());
            }
            #[cfg(debug_assertions)]
            if std::env::var("CUECAST_DEBUG_COURSE").is_ok() {
                courses::debug_run(handle.clone());
            }
            // Debug builds: "WxH" main window size for layout checks.
            #[cfg(debug_assertions)]
            if let (Ok(v), Some(w)) = (std::env::var("CUECAST_DEBUG_SIZE"), handle.get_webview_window("main")) {
                if let Some((x, y)) = v.split_once('x').and_then(|(x, y)| Some((x.parse::<f64>().ok()?, y.parse::<f64>().ok()?))) {
                    let _ = w.set_size(tauri::LogicalSize::new(x, y));
                }
            }
            // Debug builds: start/stop and the UI use the shortcuts at the same time.
            #[cfg(debug_assertions)]
            if std::env::var("CUECAST_DEBUG_STRESS").is_ok() {
                let (h, h2) = (handle.clone(), handle.clone());
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_secs(2));
                    std::thread::spawn(move || loop {
                        let h3 = h2.clone();
                        let _ = h2.run_on_main_thread(move || {
                            let _ = shortcuts::describe();
                            refresh_shortcut_labels(&h3);
                        });
                        std::thread::sleep(Duration::from_micros(300));
                    });
                    for i in 0..400 {
                        set_tray_recording(&h, i % 2 == 0);
                        set_tray_paused(&h, i % 3 == 0);
                    }
                    eprintln!("[stress] done");
                    h.exit(0);
                });
            }
            // Debug builds: exercise shortcut changes against the real system.
            #[cfg(debug_assertions)]
            if std::env::var("CUECAST_DEBUG_SHORTCUTS").is_ok() {
                let h = handle.clone();
                std::thread::spawn(move || {
                    let st = h.state::<AppState>();
                    for (action, accel) in [
                        ("record", Some("Alt+Cmd+KeyR")),
                        ("pause", Some("Cmd+Alt+KeyR")),
                        ("pause", Some("Shift+KeyP")),
                        ("pause", Some("Cmd+KeyQ")),
                        ("pause", Some("Cmd+Shift+Digit9")),
                        ("pause", Some("Ctrl+Alt+KeyP")),
                        ("prompter", Some("")),
                        ("prompter", Some("F7")),
                        ("prompter", None),
                    ] {
                        let r = set_shortcut(h.clone(), h.state::<AppState>(), action.into(), accel.map(String::from));
                        eprintln!("[sctest] {action} {accel:?} -> {}", match r { Ok(v) => v.as_array().unwrap().iter().map(|x| format!("{}={}", x["action"].as_str().unwrap(), x["label"].as_str().unwrap())).collect::<Vec<_>>().join(" "), Err(e) => format!("ERR {e}") });
                    }
                    eprintln!("[sctest] saved {}", st.settings.lock().unwrap()["shortcuts"]);
                    h.exit(0);
                });
            }
            {
                let h = handle.clone();
                std::thread::spawn(move || {
                    clean_exports(&h);
                    recover_orphans(&h);
                });
            }
            Ok(())
        })
        .on_window_event(|window, event| {
            if window.label() == "main" {
                match event {
                    WindowEvent::CloseRequested { api, .. } => {
                        // Keep running in the menu bar.
                        api.prevent_close();
                        let _ = window.hide();
                        preview::stop();
                    }
                    WindowEvent::Focused(true) => {
                        sync_login_state(window.app_handle());
                    }
                    _ => {}
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            get_open_at_login,
            set_open_at_login,
            open_login_items,
            set_presence,
            main_window_shown,
            preview_start,
            preview_frame,
            preview_stop,
            mic_meter_start,
            mic_meter_level,
            mic_meter_stop,
            mic_meter_stop_all,
            open_bar,
            close_bar,
            profiles::profiles_state,
            profiles::profile_save,
            profiles::profile_delete,
            profiles::profile_apply,
            ui_language,
            courses::courses_state,
            courses::course_import_client,
            courses::course_sign_in,
            courses::course_pick_folder,
            courses::course_reveal,
            courses::course_pick_cancel,
            courses::course_save,
            courses::course_delete,
            courses::course_add_tutorial,
            courses::course_retry,
            courses::course_cancel,
            courses::course_remove_tutorial,
            courses::course_open,
            courses::course_open_setup,
            courses::course_disconnect,
            mcp::mcp_started,
            mcp::mcp_info,
            mcp::mcp_ready,
            youtube::youtube_state,
            youtube::youtube_add_channel,
            youtube::youtube_remove_channel,
            youtube::youtube_publish,
            youtube::youtube_retry,
            youtube::youtube_cancel,
            youtube::youtube_dismiss,
            youtube::youtube_open,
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
            camera_status,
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
            export_plan,
            export_recording,
            cancel_export,
            debug_ui,
            take_pending_open,
            get_shortcuts,
            set_shortcut,
            suspend_shortcuts,
            open_export,
            open_file,
            reveal_file,
            trash_file,
            open_output_dir,
            show_main_window,
            relaunch,
            open_log_folder,
            take_notices,
            return_focus,
            updates::update_info,
            updates::check_update,
            updates::install_update,
            updates::cancel_update,
            take_menu_action,
            open_acknowledgements,
        ])
        .build(tauri::generate_context!())
        .expect("error while building Cuecast");

    let dock = saved_dock_setting(app.handle());
    DOCK_SHOWN.store(dock, Ordering::SeqCst);
    app.set_activation_policy(activation_policy(dock));

    app.run(|app, event| match event {
        RunEvent::Reopen { .. } => show_main(app),
        // A project double-clicked in Finder: show it, ready to export.
        RunEvent::Opened { urls } => {
            for url in urls {
                let Ok(p) = url.to_file_path() else { continue };
                if !project::is_project_dir(&p) {
                    continue;
                }
                let msg = match project::load_or_guess(&p).map(|pr| p.join(pr.video)) {
                    Some(video) if recording_path(app, &video.to_string_lossy()).is_ok() => {
                        json!({ "path": video.to_string_lossy() })
                    }
                    _ => json!({ "error": "To export this project, move it into your recordings folder (Settings → Recordings folder) first." }),
                };
                *capture::lock(&PENDING_OPEN) = Some(msg.clone());
                if !capture::is_recording() {
                    show_main(app);
                }
                let _ = app.emit("open-project", msg);
            }
        }
        RunEvent::ExitRequested { api, .. } => {
            if hold_quit() {
                // Finish writing the recording first, then quit.
                api.prevent_exit();
                ask_to_quit(app);
            }
        }
        RunEvent::Exit => desktop::restore_icons(),
        _ => {}
    });
}

#[cfg(test)]
mod camera_tests {
    use super::camera_spot;

    #[test]
    fn bubble_goes_where_it_is_recorded() {
        let size = (220.0, 220.0);
        let second = (1920.0, 0.0, 1920.0, 1080.0);
        let m = (48.0, 110.0);
        // Already on the recorded screen: stays where the user put it.
        assert_eq!(
            camera_spot(Some((2500.0, 300.0, 220.0, 220.0)), size, second, m),
            None
        );
        // On another screen, or not found: moves to the bottom-left corner.
        let corner = Some((1968.0, 750.0));
        assert_eq!(
            camera_spot(Some((48.0, 750.0, 220.0, 220.0)), size, second, m),
            corner
        );
        assert_eq!(camera_spot(None, size, second, m), corner);
        // An area hardly larger than the bubble: centred.
        let area = (100.0, 100.0, 240.0, 230.0);
        assert_eq!(
            camera_spot(None, size, area, (24.0, 24.0)),
            Some((110.0, 105.0))
        );
    }
}

#[cfg(test)]
mod recovery_tests {
    #[test]
    fn only_own_temporary_copies_are_removed() {
        use super::is_temp_copy as t;
        assert!(t(".Cuecast 2026.part2.mixing.mp4", false));
        assert!(t(".Cuecast 2026.part2.ownmic.mixing.m4a", false));
        assert!(t("Cuecast 2026.joining.mov", true));
        for mine in [
            "Song.mixing.mp4",
            "My.joining.notes.mov",
            "a.exporting.mp4",
            ".x.mixing.mp4",
            "Take.part2.mixing.mp4",
        ] {
            assert!(!t(mine, false), "{mine}");
        }
        assert!(!t("Song.mixing.txt", true));
    }

    use super::*;

    const MOVIE: &[u8] = include_bytes!("../tests/fixtures/two-audio-tracks.mp4");

    fn recover(name: &str, video: &[u8], voice: &[u8]) -> (PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!("cuecast-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let recording = project::create(&root, "mp4").unwrap();
        let dir = recording.parent().unwrap().to_path_buf();
        std::fs::write(dir.join(".recording.part1.mp4"), video).unwrap();
        std::fs::write(dir.join(".recording.part1.ownmic.m4a"), voice).unwrap();
        let note = json!({
            "video_origin": 0.0,
            "mic": { "file": ".recording.part1.ownmic.m4a", "origin": 0.0 },
        });
        std::fs::write(dir.join(".recording.part1.side.json"), note.to_string()).unwrap();
        assert_eq!(recover_in(&dir), (1, 0));
        assert!(recording.exists());
        assert!(!dir.join(".recording.part1.ownmic.m4a").exists());
        (root, dir)
    }

    #[test]
    fn recovery_mixes_the_voice_into_a_readable_video() {
        let (root, dir) = recover("recover-whole", MOVIE, MOVIE);
        let p = project::load(&dir).unwrap();
        assert!(!p.mic_missing_in_video && p.microphone.is_none());
        std::fs::remove_dir_all(root).unwrap();
    }

    fn assert_kept_as_file((root, dir): (PathBuf, PathBuf), voice: &[u8]) {
        let p = project::load(&dir).unwrap();
        assert!(!p.mic_missing_in_video && p.microphone.is_none());
        assert!(!dir.join(project::MIC_FILE).exists());
        let title = project::title_of(&dir);
        let kept = root.join(format!("{title} (microphone).m4a"));
        assert!(std::fs::read(kept).unwrap() == voice);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn recovery_keeps_the_voice_of_a_cut_video_as_a_file() {
        let cut = &MOVIE[..MOVIE.len() / 2];
        assert_kept_as_file(recover("recover-cut-video", cut, MOVIE), MOVIE);
    }

    #[test]
    fn recovery_keeps_a_damaged_voice_as_a_file() {
        let cut = &MOVIE[..MOVIE.len() / 2];
        assert_kept_as_file(recover("recover-cut-voice", MOVIE, cut), cut);

        let mut zeroed = MOVIE.to_vec();
        let end = zeroed.len();
        zeroed[end - end / 5..].fill(0);
        assert_kept_as_file(recover("recover-zeroed-voice", MOVIE, &zeroed), &zeroed);
    }

    #[test]
    fn a_readable_voice_is_kept_in_the_project() {
        let (root, dir) = recover("keep-in-project", MOVIE, MOVIE);
        let video = dir.join("recording.mp4");
        let voice = root.join("voice.m4a");
        std::fs::write(&voice, MOVIE).unwrap();
        let unmixed = [(0, voice, 0.0, 0.5)];
        assert!(keep_voice_in_project(&dir, &video, &[(0, 10.0)], &unmixed));
        let p = project::load(&dir).unwrap();
        assert!(p.mic_missing_in_video && p.mic_volume == 0.5);
        assert!(media::reads_to_end(&dir.join(p.microphone.unwrap())));
        std::fs::remove_dir_all(root).unwrap();
    }
}
