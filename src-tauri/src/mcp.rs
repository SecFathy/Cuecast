//! Lets Claude, Codex, OpenCode or any other MCP client control Cuecast.
//!
//! The client starts `cuecast --mcp`, a small MCP server on stdin and stdout. It
//! answers the protocol itself and forwards each tool call to the running app
//! over a Unix socket in the app's settings folder. The app listens on that
//! socket only while Settings → AI apps is on, accepts only the same macOS user,
//! and runs each tool the same way its own buttons do: recordings still show
//! the countdown and the recording bar.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tauri::{AppHandle, Emitter, Listener, Manager};

use crate::{capture, AppState};

/// The settings key that turns control by AI apps on.
pub const SETTING: &str = "claude_control";

/// Socket path. The app and `cuecast --mcp` work it out the same way.
pub fn socket_path() -> PathBuf {
    match crate::selftest_dir() {
        Some(d) => d.join(".settings"),
        None => dirs::config_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join("app.cuecast.recorder"),
    }
    .join("mcp.sock")
}

// ---------------------------------------------------------------------------
// The MCP server that the AI app starts
// ---------------------------------------------------------------------------

const INSTRUCTIONS: &str = "Cuecast is a macOS screen recorder with a teleprompter. \
Call get_status first. To record: list_sources, then start_recording (it shows the usual countdown), \
then stop_recording, which returns the saved recording. Recordings live in the Library: list_recordings, \
export_recording, add_tutorial for courses, youtube_publish for YouTube. Every setting, including the \
language, menu bar and Dock icons, Open at Login and the recordings folder, changes with update_settings; \
profiles (list_profiles, save_profile, apply_profile) switch many settings at once; manage_course, google \
and app cover the rest of the app. Ask the user before recording, discarding, \
deleting, moving recordings to the Trash, quitting, or publishing anything other than Private.";

const PROTOCOLS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

/// `cuecast --mcp`: MCP over stdin/stdout, tool calls forwarded to the app.
pub fn serve_stdio() {
    let mut stdin = std::io::stdin().lock();
    let mut out = std::io::stdout();
    let mut link = Link::default();
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match stdin.read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        // Text that isn't UTF-8 is a parse error, not the end of the session.
        let line = String::from_utf8_lossy(&buf);
        if line.trim().is_empty() {
            continue;
        }
        let reply = match serde_json::from_str::<Value>(&line) {
            Err(_) => Some(rpc_error(Value::Null, -32700, "Parse error")),
            Ok(Value::Array(_)) => Some(rpc_error(
                Value::Null,
                -32600,
                "Batches aren't supported: send one message at a time.",
            )),
            Ok(msg) => answer(&mut link, &msg),
        };
        if let Some(r) = reply {
            if writeln!(out, "{r}").and_then(|_| out.flush()).is_err() {
                break;
            }
        }
    }
}

fn rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

/// The reply to one message, or None for notifications and responses.
fn answer(link: &mut Link, msg: &Value) -> Option<Value> {
    let id = msg.get("id").cloned()?;
    // Without a method it's a response from the client; this server never sends requests.
    msg.get("method")?;
    let Some(method) = msg["method"].as_str() else {
        return Some(rpc_error(id, -32600, "Invalid request"));
    };
    let params = msg.get("params").cloned().unwrap_or(Value::Null);
    let result = match method {
        "initialize" => {
            let asked = params["protocolVersion"].as_str().unwrap_or("");
            let version = PROTOCOLS
                .iter()
                .find(|v| **v == asked)
                .unwrap_or(&PROTOCOLS[0]);
            json!({
                "protocolVersion": version,
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "cuecast", "title": "Cuecast", "version": env!("CARGO_PKG_VERSION") },
                "instructions": INSTRUCTIONS,
            })
        }
        "ping" => json!({}),
        "tools/list" => json!({ "tools": tools() }),
        "tools/call" => {
            let name = params["name"].as_str().unwrap_or("");
            if !tools().iter().any(|t| t["name"] == name) {
                return Some(rpc_error(id, -32602, &format!("Unknown tool: {name}")));
            }
            link.call(name, params.get("arguments").unwrap_or(&json!({})))
        }
        _ => return Some(rpc_error(id, -32601, "Method not found")),
    };
    Some(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
}

fn tool_error(text: impl Into<String>) -> Value {
    json!({ "content": [{ "type": "text", "text": text.into() }], "isError": true })
}

/// The connection to the running app, opened on the first tool call.
#[derive(Default)]
struct Link {
    conn: Option<(UnixStream, BufReader<UnixStream>)>,
    launched: bool,
}

impl Link {
    fn call(&mut self, name: &str, args: &Value) -> Value {
        if self.conn.is_none() {
            if let Err(e) = self.connect() {
                return tool_error(e);
            }
        }
        let request = json!({ "name": name, "arguments": args }).to_string();
        if writeln!(self.conn.as_mut().unwrap().0, "{request}").is_err() {
            // The app was restarted: reconnect once. Nothing was sent, so this is safe.
            self.conn = None;
            if let Err(e) = self.connect() {
                return tool_error(e);
            }
            if writeln!(self.conn.as_mut().unwrap().0, "{request}").is_err() {
                self.conn = None;
                return tool_error("Lost the connection to Cuecast.");
            }
        }
        let mut line = String::new();
        match self.conn.as_mut().unwrap().1.read_line(&mut line) {
            Ok(n) if n > 0 => serde_json::from_str(&line)
                .unwrap_or_else(|_| tool_error("Cuecast sent an unreadable answer.")),
            _ => {
                self.conn = None;
                tool_error("Lost the connection to Cuecast before it answered. Check Cuecast before trying again.")
            }
        }
    }

    fn connect(&mut self) -> Result<(), String> {
        let path = socket_path();
        let attempt = || UnixStream::connect(&path);
        let stream = match attempt() {
            Ok(s) => s,
            Err(_) => {
                if !enabled_in_settings() {
                    return Err("Control by AI apps is off. In Cuecast, open Settings and turn on \"Let AI apps control Cuecast\", then try again.".into());
                }
                if self.launched || !launch_app() {
                    return Err("Cuecast isn't running. Open Cuecast and try again.".into());
                }
                self.launched = true;
                let deadline = Instant::now() + Duration::from_secs(20);
                loop {
                    if let Ok(s) = attempt() {
                        break s;
                    }
                    if Instant::now() > deadline {
                        return Err("Cuecast didn't start in time. Open it and try again.".into());
                    }
                    std::thread::sleep(Duration::from_millis(250));
                }
            }
        };
        // Every tool answers within a minute; this only ends a hang.
        let _ = stream.set_read_timeout(Some(Duration::from_secs(120)));
        let reader = BufReader::new(stream.try_clone().map_err(|e| e.to_string())?);
        self.conn = Some((stream, reader));
        Ok(())
    }
}

fn enabled_in_settings() -> bool {
    let file = socket_path().with_file_name("settings.json");
    std::fs::read_to_string(file)
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .map(|s| s[SETTING] == true)
        .unwrap_or(false)
}

/// Opens the Cuecast.app this binary belongs to, in the background.
fn launch_app() -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let Some(bundle) = exe
        .ancestors()
        .find(|p| p.extension().is_some_and(|e| e == "app"))
    else {
        return false;
    };
    std::process::Command::new("open")
        .args(["-g", "-a"])
        .arg(bundle)
        .status()
        .is_ok_and(|s| s.success())
}

// ---------------------------------------------------------------------------
// Tool list
// ---------------------------------------------------------------------------

fn tool(
    name: &str,
    title: &str,
    description: &str,
    props: Value,
    required: &[&str],
    hints: Value,
) -> Value {
    let mut annotations = json!({ "title": title });
    if let (Some(a), Some(h)) = (annotations.as_object_mut(), hints.as_object()) {
        a.extend(h.clone());
    }
    json!({
        "name": name,
        "title": title,
        "description": description,
        "inputSchema": { "type": "object", "properties": props, "required": required, "additionalProperties": false },
        "annotations": annotations,
    })
}

fn read_only() -> Value {
    json!({ "readOnlyHint": true, "openWorldHint": false })
}
fn action() -> Value {
    json!({ "readOnlyHint": false, "destructiveHint": false, "openWorldHint": false })
}
fn destructive() -> Value {
    json!({ "readOnlyHint": false, "destructiveHint": true, "openWorldHint": false })
}
fn online() -> Value {
    json!({ "readOnlyHint": false, "destructiveHint": false, "openWorldHint": true })
}

fn tools() -> Vec<Value> {
    let path =
        json!({ "type": "string", "description": "A recording's path, from list_recordings" });
    let quality = json!({ "type": "string", "enum": ["original", "high", "medium", "low"], "description": "original: same as recorded; high: up to 1080p; medium: up to 720p; low: up to 540p. Default high." });
    let hevc = json!({ "type": "boolean", "description": "HEVC instead of H.264: smaller files. Default false." });
    let volume = |what: &str| json!({ "type": "number", "minimum": 0, "maximum": 200, "description": format!("{what} volume in percent. Default: as recorded.") });
    vec![
        tool("get_status", "Get status",
            "What Cuecast is doing now (idle, countdown, recording, paused, processing), the recording setup, permissions and exports started from here.",
            json!({}), &[], read_only()),
        tool("list_sources", "List screens and windows",
            "Displays and windows that can be recorded, with their ids.",
            json!({}), &[], read_only()),
        tool("preview_source", "Preview a screen or window",
            "A small screenshot of a display or window, to check it's the right one. It shows what a recording would show, without Cuecast's own windows.",
            json!({
                "kind": { "type": "string", "enum": ["display", "window"] },
                "id": { "type": "integer", "description": "From list_sources" },
                "width": { "type": "integer", "minimum": 160, "maximum": 1600, "description": "Default 800" },
            }), &["kind", "id"], read_only()),
        tool("list_devices", "List microphones and cameras", "Microphones and cameras, with their ids.",
            json!({}), &[], read_only()),
        tool("request_permission", "Ask for a permission",
            "Asks macOS for screen, microphone or camera access. macOS shows the question to the user.",
            json!({ "kind": { "type": "string", "enum": ["screen", "microphone", "camera"] } }), &["kind"], action()),
        tool("start_recording", "Start recording",
            "Starts recording with the current setup, changed by any options given (they are saved). Shows the countdown and the recording bar, and returns once recording has started. Ask the user first.",
            json!({
                "mode": { "type": "string", "enum": ["display", "window", "area"] },
                "display_id": { "type": "integer" },
                "window_id": { "type": "integer" },
                "area": { "type": "object", "description": "In points from the display's top-left corner", "properties": {
                    "x": { "type": "number" }, "y": { "type": "number" }, "width": { "type": "number" }, "height": { "type": "number" } },
                    "required": ["x", "y", "width", "height"] },
                "microphone": { "type": "string", "description": "A microphone id, \"default\", or \"off\"" },
                "system_audio": { "type": "boolean" },
                "camera": { "type": "boolean", "description": "Show the camera bubble" },
                "countdown": { "type": "integer", "enum": [0, 3, 5] },
            }), &[], action()),
        tool("stop_recording", "Stop recording",
            "Stops and saves the recording, then returns its path once it's ready.",
            json!({}), &[], action()),
        tool("pause_recording", "Pause recording", "Pauses the recording. Paused time is left out of the video.",
            json!({}), &[], action()),
        tool("resume_recording", "Resume recording", "Continues a paused recording.", json!({}), &[], action()),
        tool("restart_recording", "Restart recording",
            "Throws away the current recording and starts again. Ask the user first.", json!({}), &[], destructive()),
        tool("discard_recording", "Discard recording",
            "Stops and throws away the current recording. Ask the user first.", json!({}), &[], destructive()),
        tool("select_area", "Let the user select an area",
            "Shows the area selector so the user can drag the part of the screen to record.",
            json!({ "display_id": { "type": "integer" } }), &[], action()),
        tool("teleprompter", "Control the teleprompter",
            "Opens, closes, plays, pauses or restarts the teleprompter. It is never captured in the recording.",
            json!({ "action": { "type": "string", "enum": ["open", "close", "play", "pause", "toggle", "restart"] } }), &["action"], action()),
        tool("set_script", "Set the teleprompter script",
            "Replaces the teleprompter script, or adds to its end. Surround words with ** to highlight them.",
            json!({
                "text": { "type": "string" },
                "append": { "type": "boolean", "description": "Add to the end instead of replacing. Default false." },
            }), &["text"], action()),
        tool("get_settings", "Get settings", "All settings, including the teleprompter script.",
            json!({}), &[], read_only()),
        tool("update_settings", "Change settings",
            "Changes settings. Give only what changes. Keys: format (mp4|mov), quality (maximum|high|balanced|small), resolution (native|2160|1440|1080|720), codec (h264|hevc), fps (30|60), show_cursor, show_clicks, countdown (0|3|5), hide_icons, system_audio, system_volume and mic_volume (0-200), mic_id, camera_enabled, camera_id, camera_shape (circle|rounded|wide), camera_size (140-420), camera_mirror, mode, display_id, window_id, area, export_preset (original|high|medium|low) and export_codec (h264|hevc) for the next export, prompter {font_size 18-72, speed 5-100, line_height 1.1-2.2, opacity 0.3-1, align left|center, mirror, auto_start, guide, width, height}, language (system|en|ar), show_in_menu_bar, show_in_dock (one must stay on), open_at_login, output_dir (the recordings folder: an absolute path, created if missing; Cuecast asks the user to allow it), claude_control (false only: turns off control by AI apps and ends this connection; ask the user first). The script changes with set_script, shortcuts with set_shortcut.",
            json!({ "settings": { "type": "object" } }), &["settings"], action()),
        tool("get_shortcuts", "Get keyboard shortcuts", "The global keyboard shortcuts.", json!({}), &[], read_only()),
        tool("set_shortcut", "Change a keyboard shortcut",
            "Changes a global shortcut. keys like \"Cmd+Shift+Digit9\", \"\" to turn it off, or leave out to restore the default.",
            json!({ "action": { "type": "string", "description": "From get_shortcuts" }, "keys": { "type": "string" } }), &["action"], action()),
        tool("show_cuecast", "Show Cuecast", "Brings the Cuecast window forward, optionally on a page.",
            json!({ "page": { "type": "string", "enum": ["record", "prompter", "library", "courses", "settings"] } }), &[], action()),
        tool("list_recordings", "List recordings", "Recordings in the Library, newest first.",
            json!({ "limit": { "type": "integer", "minimum": 1, "maximum": 500, "description": "Default 50" } }), &[], read_only()),
        tool("get_recording", "Get a recording's details",
            "Title, length, size, export qualities and recorded volumes of one recording.",
            json!({ "path": path }), &["path"], read_only()),
        tool("open_recording", "Open a recording",
            "Plays a recording or an export, or shows it in Finder.",
            json!({ "path": { "type": "string", "description": "A recording from list_recordings, or a file from export_status" },
                    "finder": { "type": "boolean", "description": "Show in Finder instead of playing" } }), &["path"], action()),
        tool("trash_recording", "Move a recording to the Trash",
            "Moves a recording to the Trash, where the user can still restore it. Ask the user first.",
            json!({ "path": path }), &["path"], destructive()),
        tool("export_recording", "Export a recording",
            "Exports a recording to the Exports folder in the recordings folder. Runs in the background: check it with export_status.",
            json!({ "path": path, "quality": quality, "hevc": hevc, "mic_volume": volume("Microphone"), "system_volume": volume("System audio"),
                    "file_name": { "type": "string", "description": "Without extension. Default: the recording's title" } }), &["path"], action()),
        tool("export_status", "Check exports", "Progress and results of exports started from here.",
            json!({ "id": { "type": "integer" } }), &[], read_only()),
        tool("cancel_export", "Cancel an export", "Stops an export.", json!({ "id": { "type": "integer" } }), &["id"], action()),
        tool("list_courses", "List courses", "Courses, their tutorials and upload status.", json!({}), &[], read_only()),
        tool("create_course", "Create a course",
            "Creates a course saved on this Mac. To upload a course to Google Drive, the user chooses the folder in Cuecast.",
            json!({ "name": { "type": "string" } }), &["name"], action()),
        tool("add_tutorial", "Add a tutorial to a course",
            "Exports a recording into a course under a name, and uploads it if the course uses Google Drive.",
            json!({ "course": { "type": "string", "description": "Course id or name" }, "path": path,
                    "name": { "type": "string", "description": "Tutorial name, e.g. \"01 - Introduction\"" },
                    "quality": quality, "hevc": hevc }), &["course", "path", "name"], online()),
        tool("manage_tutorial", "Retry, cancel or remove a tutorial",
            "retry: try a failed upload again; cancel: stop an upload; remove: take it off the course's list (files on the Mac and in Drive stay).",
            json!({ "course": { "type": "string", "description": "Course id or name" }, "tutorial": { "type": "string", "description": "Tutorial id or name" },
                    "action": { "type": "string", "enum": ["retry", "cancel", "remove"] } }), &["course", "tutorial", "action"], action()),
        tool("list_youtube", "List YouTube channels and uploads", "Signed-in channels and uploads with their status.",
            json!({}), &[], read_only()),
        tool("youtube_add_channel", "Add a YouTube channel",
            "Opens Google sign-in in the browser so the user can choose a channel. Returns at once: list_youtube shows the result.",
            json!({}), &[], online()),
        tool("youtube_publish", "Upload to YouTube",
            "Exports a recording and uploads it to a channel. Ask the user before using unlisted or public.",
            json!({ "path": path, "channel": { "type": "string", "description": "Channel id or name, from list_youtube" },
                    "title": { "type": "string", "maxLength": 100 }, "description": { "type": "string", "maxLength": 5000 },
                    "privacy": { "type": "string", "enum": ["private", "unlisted", "public"] },
                    "made_for_kids": { "type": "boolean", "description": "Required by YouTube; ask the user" },
                    "quality": quality, "hevc": hevc, "mic_volume": volume("Microphone"), "system_volume": volume("System audio") }),
            &["path", "channel", "title", "privacy", "made_for_kids"], online()),
        tool("manage_youtube_upload", "Manage a YouTube upload",
            "retry or cancel an upload, remove it from the list (the video stays on YouTube), or open it to watch or edit in YouTube Studio.",
            json!({ "id": { "type": "string", "description": "Upload id, from list_youtube" },
                    "action": { "type": "string", "enum": ["retry", "cancel", "remove", "watch", "edit"] } }),
            &["id", "action"], online()),
        tool("youtube_remove_channel", "Remove a YouTube channel",
            "Signs a channel out of Cuecast and stops its uploads. Videos already on YouTube stay. Ask the user first.",
            json!({ "channel": { "type": "string", "description": "Channel id or name, from list_youtube" } }), &["channel"], destructive()),
        tool("manage_course", "Rename, delete or connect a course",
            "rename: give it a new name. delete: remove it from Cuecast (videos on this Mac and in Drive stay; ask the user first). connect_drive: opens Google's folder picker in the browser so the user chooses the course's Drive folder; returns at once, list_courses shows the result. disconnect_drive: stop uploading; tutorials are saved on this Mac only. open_in_drive: open its Drive folder in the browser.",
            json!({ "course": { "type": "string", "description": "Course id or name" },
                    "action": { "type": "string", "enum": ["rename", "delete", "connect_drive", "disconnect_drive", "open_in_drive"] },
                    "name": { "type": "string", "description": "The new name, for rename" },
                    "account": { "type": "string", "description": "For connect_drive: a signed-in Google account to suggest. Default: Google asks." } }),
            &["course", "action"], online()),
        tool("google", "Google sign-in and setup",
            "Google Drive accounts and the one-time Google setup. sign_in: opens Google sign-in in the browser for Drive; returns at once, list_courses shows the result. sign_out: signs a Drive account out and stops its uploads. cancel: closes a sign-in or folder picker that is waiting. import_client_file: uses a Google client JSON file the user downloaded (needed once before signing in to Drive or YouTube). open_setup_page: opens a Google Cloud page used in the setup.",
            json!({ "action": { "type": "string", "enum": ["sign_in", "sign_out", "cancel", "import_client_file", "open_setup_page"] },
                    "account": { "type": "string", "description": "For sign_in (a suggestion) and sign_out (required): the Google account's email, from list_courses" },
                    "path": { "type": "string", "description": "For import_client_file: the client JSON file's path" },
                    "page": { "type": "string", "enum": ["youtube", "drive", "picker", "consent", "client"], "description": "For open_setup_page" } }),
            &["action"], online()),
        tool("list_profiles", "List profiles",
            "Profiles: named sets of settings, such as a YouTube channel's or a high-quality recording setup. Shows each profile's parts and values, which one was applied last, and whether the settings changed since.",
            json!({}), &[], read_only()),
        tool("save_profile", "Create or change a profile",
            "Creates a profile from the current settings, or changes one. parts: which settings it holds: quality (format, codec, resolution, fps), sound (microphone, system audio, volumes), camera, options (cursor, clicks, countdown, hidden desktop icons), source (screen, window or area), teleprompter (how it looks, not the script), export (export quality and codec), youtube (channel, who can watch, made for kids, description template). New parts take the current settings; update: true saves the current settings into every part. To set up a profile's settings, change them with update_settings first (export_preset and export_codec included), then save with update: true. The youtube part is never read from the settings: set it with the youtube argument; fields you leave out keep their value.",
            json!({ "profile": { "type": "string", "description": "Id or name of the profile to change. Leave out to create one." },
                    "name": { "type": "string", "description": "The profile's name (required to create; for an existing profile, a new name)" },
                    "parts": { "type": "array", "items": { "type": "string", "enum": ["quality", "sound", "camera", "options", "source", "teleprompter", "export", "youtube"] }, "description": "Default: the profile's current parts, or quality, sound, camera and options for a new one" },
                    "update": { "type": "boolean", "description": "Save the current settings into all its parts. Default false." },
                    "youtube": { "type": "object", "description": "The youtube part, typed in: channel (id from list_youtube, or \"\"), privacy (private|unlisted|public; ask before unlisted or public), made_for_kids (true, false or null to ask each time), description (template, up to 5000 bytes)",
                        "properties": { "channel": { "type": "string" }, "privacy": { "type": "string", "enum": ["private", "unlisted", "public"] },
                                        "made_for_kids": { "type": ["boolean", "null"] }, "description": { "type": "string" } } } }),
            &[], action()),
        tool("apply_profile", "Apply a profile",
            "Changes the settings the profile holds. Other settings stay as they are. Not while recording.",
            json!({ "profile": { "type": "string", "description": "Id or name, from list_profiles" } }), &["profile"], action()),
        tool("delete_profile", "Delete a profile",
            "Deletes a profile. Settings stay as they are. Ask the user first.",
            json!({ "profile": { "type": "string", "description": "Id or name, from list_profiles" } }), &["profile"], destructive()),
        tool("app", "Cuecast app actions",
            "open_recordings_folder, open_logs and open_licenses show them in Finder. check_for_updates says whether a newer version exists; install_update installs it and restarts Cuecast. relaunch restarts Cuecast. quit quits it, saving any recording first. Ask the user before install_update, relaunch or quit: this connection ends.",
            json!({ "action": { "type": "string", "enum": ["open_recordings_folder", "open_logs", "open_licenses", "check_for_updates", "install_update", "relaunch", "quit"] } }),
            &["action"], action()),
    ]
}

// ---------------------------------------------------------------------------
// The app side
// ---------------------------------------------------------------------------

static ENABLED: AtomicBool = AtomicBool::new(false);
/// Bumped whenever listening starts or stops, so an old listener ends.
static GENERATION: AtomicU64 = AtomicU64::new(0);
/// The last "idle" recording-state event, with a count of them.
static LAST_IDLE: Mutex<(u64, Value)> = Mutex::new((0, Value::Null));
static STARTS: Mutex<Vec<(u64, Sender<Option<String>>)>> = Mutex::new(Vec::new());
/// The last YouTube sign-in started from here: "waiting", "added channel …" or "failed: …".
static SIGN_IN: Mutex<String> = Mutex::new(String::new());
/// The last Google Drive sign-in or folder choice started from here, like SIGN_IN.
static DRIVE_TASK: Mutex<String> = Mutex::new(String::new());
static SCRIPT: Mutex<()> = Mutex::new(());
/// Set once the main window can take requests to start recording.
static UI_READY: AtomicBool = AtomicBool::new(false);
static NEXT: AtomicU64 = AtomicU64::new(1);

struct Job {
    id: u64,
    file: String,
    progress: f64,
    status: &'static str,
    error: Option<String>,
}
static JOBS: Mutex<Vec<Job>> = Mutex::new(Vec::new());

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

pub fn init(app: &AppHandle) {
    app.listen_any("recording-state", |e| {
        if let Ok(v) = serde_json::from_str::<Value>(e.payload()) {
            if v["state"] == "idle" {
                let mut last = lock(&LAST_IDLE);
                *last = (last.0 + 1, v);
            }
        }
    });
    apply(app, crate::setting(app, SETTING) == true);
}

/// Starts or stops listening to match the setting.
pub fn apply(app: &AppHandle, on: bool) {
    if ENABLED.swap(on, Ordering::SeqCst) == on {
        return;
    }
    let generation = GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
    let path = socket_path();
    if !on {
        // Wake the listener so it sees it should stop, then remove the socket.
        let _ = UnixStream::connect(&path);
        let _ = std::fs::remove_file(&path);
        log::info!("AI app control turned off");
        return;
    }
    if UnixStream::connect(&path).is_ok() {
        log::warn!("another Cuecast is already listening for AI apps");
        ENABLED.store(false, Ordering::SeqCst);
        return;
    }
    let _ = std::fs::remove_file(&path);
    let listener = match UnixListener::bind(&path) {
        Ok(l) => l,
        Err(e) => {
            log::error!("AI app control: can't listen: {e}");
            // So turning the switch off and on again tries once more.
            ENABLED.store(false, Ordering::SeqCst);
            return;
        }
    };
    let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    log::info!("AI app control turned on");
    let app = app.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            if GENERATION.load(Ordering::SeqCst) != generation {
                break;
            }
            let Ok(stream) = stream else { continue };
            if !same_user(&stream) {
                log::warn!("AI app control: refused a connection from another user");
                continue;
            }
            let app = app.clone();
            std::thread::spawn(move || serve_client(app, stream));
        }
    });
}

fn same_user(stream: &UnixStream) -> bool {
    let (mut uid, mut gid) = (0, 0);
    unsafe {
        libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) == 0 && uid == libc::getuid()
    }
}

fn serve_client(app: AppHandle, stream: UnixStream) {
    let Ok(mut writer) = stream.try_clone() else {
        return;
    };
    for line in BufReader::new(stream).lines() {
        let Ok(line) = line else { break };
        let reply = match serde_json::from_str::<Value>(&line) {
            _ if !ENABLED.load(Ordering::SeqCst) => {
                tool_error("Control by AI apps was turned off in Cuecast's Settings.")
            }
            Ok(req) => {
                let name = req["name"].as_str().unwrap_or("");
                log::info!("AI app: {name}");
                match run(&app, name, &req["arguments"]) {
                    Ok(content) => json!({ "content": content, "isError": false }),
                    Err(e) => tool_error(e),
                }
            }
            Err(_) => tool_error("Unreadable request."),
        };
        if writeln!(writer, "{reply}").is_err() {
            break;
        }
    }
}

// ---------------------------------------------------------------------------
// Tools
// ---------------------------------------------------------------------------

type Out = Result<Value, String>;

fn text(v: impl Into<String>) -> Out {
    Ok(json!([{ "type": "text", "text": v.into() }]))
}
fn data(v: &Value) -> Out {
    text(serde_json::to_string_pretty(v).unwrap_or_default())
}

fn str_arg<'a>(a: &'a Value, key: &str) -> Result<&'a str, String> {
    a[key]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| format!("\"{key}\" is required."))
}

fn block<F: std::future::Future>(f: F) -> F::Output {
    tauri::async_runtime::block_on(f)
}

/// A 0-200 percent volume as the 0-2 fraction export uses.
fn volume(a: &Value, key: &str) -> Result<Option<f64>, String> {
    match &a[key] {
        Value::Null => Ok(None),
        v => v
            .as_f64()
            .filter(|v| (0.0..=200.0).contains(v))
            .map(|v| Some(v / 100.0))
            .ok_or_else(|| format!("\"{key}\" must be 0 to 200.")),
    }
}

fn run(app: &AppHandle, name: &str, a: &Value) -> Out {
    let state = || app.state::<AppState>();
    match name {
        "get_status" => {
            let s = crate::setting_all(app);
            let jobs = jobs_json(None);
            data(&json!({
                "recording": crate::recording_status(app.clone()),
                "setup": {
                    "mode": s["mode"], "display_id": s["display_id"], "window_id": s["window_id"], "area": s["area"],
                    "microphone": if s["mic_id"].as_str().unwrap_or("").is_empty() { json!("off") } else { s["mic_id"].clone() },
                    "system_audio": s["system_audio"], "camera": s["camera_enabled"], "countdown": s["countdown"],
                    "quality": s["quality"], "resolution": s["resolution"], "fps": s["fps"], "codec": s["codec"], "format": s["format"],
                },
                "permissions": crate::get_permissions(),
                "recordings_folder": crate::output_dir(app),
                "exports": jobs,
            }))
        }
        "list_sources" => data(&json!(block(crate::list_sources())?)),
        "preview_source" => {
            let kind = str_arg(a, "kind")?;
            if kind != "display" && kind != "window" {
                return Err("\"kind\" must be display or window.".into());
            }
            let id = a["id"].as_u64().ok_or("\"id\" is required.")? as u32;
            let width = a["width"].as_f64().unwrap_or(800.0).clamp(160.0, 1600.0);
            let url = capture::thumbnail(kind, id, width, crate::camera_window(app))?;
            let b64 = url
                .split_once("base64,")
                .map(|x| x.1)
                .ok_or("No preview.")?;
            Ok(json!([{ "type": "image", "data": b64, "mimeType": "image/jpeg" }]))
        }
        "list_devices" => data(&json!(block(crate::list_devices()))),
        "request_permission" => {
            let kind = str_arg(a, "kind")?;
            if !["screen", "microphone", "camera"].contains(&kind) {
                return Err("Unknown permission.".into());
            }
            let ok = block(crate::request_permission(kind.into()));
            text(if ok {
                format!("{kind} access is allowed.")
            } else if kind == "screen" {
                "Screen recording isn't allowed yet. The user can allow it in System Settings → Privacy & Security, then reopen Cuecast.".into()
            } else {
                format!("{kind} access isn't allowed. The user can change it in System Settings → Privacy & Security.")
            })
        }
        "start_recording" => start(app, a),
        "stop_recording" => {
            let before = lock(&LAST_IDLE).0;
            block(crate::stop_recording(app.clone()))?;
            // Stay under clients' tool time limits (Codex: 60 s); a long save reports "still saving".
            wait_idle(before, Duration::from_secs(45))
        }
        "pause_recording" => {
            block(crate::pause_recording(app.clone()))?;
            text("Paused.")
        }
        "resume_recording" => {
            block(crate::resume_recording(app.clone()))?;
            text("Recording again.")
        }
        "restart_recording" => {
            block(crate::restart_recording(app.clone()))?;
            text("Restarting: the recording was thrown away and a new one starts after the countdown.")
        }
        "discard_recording" => {
            let before = lock(&LAST_IDLE).0;
            block(crate::discard_recording(app.clone()))?;
            wait_idle(before, Duration::from_secs(30))
        }
        "select_area" => {
            crate::select_area(app.clone(), a["display_id"].as_u64().map(|d| d as u32))?;
            text("The area selector is on screen. Once the user has dragged an area, it's saved; get_status shows it.")
        }
        "teleprompter" => {
            let act = str_arg(a, "action")?;
            match act {
                "open" => crate::open_prompter(app.clone())?,
                "close" => crate::close_prompter(app.clone()),
                "play" | "pause" | "toggle" | "restart" => {
                    if !crate::prompter_visible(app) {
                        if act == "pause" {
                            return text("The teleprompter isn't open.");
                        }
                        crate::open_prompter(app.clone())?;
                        std::thread::sleep(Duration::from_millis(600));
                    }
                    crate::prompter_control(app.clone(), act.into());
                }
                _ => return Err("Unknown action.".into()),
            }
            text(format!("Teleprompter: {act}."))
        }
        "set_script" => {
            let new = a["text"].as_str().ok_or("\"text\" is required.")?;
            let _one_at_a_time = lock(&SCRIPT);
            let script = if a["append"] == true {
                let old = crate::setting(app, "prompter")["text"]
                    .as_str()
                    .unwrap_or("")
                    .to_string();
                if old.is_empty() {
                    new.to_string()
                } else {
                    format!("{}\n\n{new}", old.trim_end())
                }
            } else {
                new.to_string()
            };
            if script.chars().count() > 200_000 {
                return Err("The script is too long (over 200,000 characters).".into());
            }
            crate::set_settings(
                app.clone(),
                state(),
                json!({ "prompter": { "text": script } }),
            );
            refresh(app);
            let words = script.split_whitespace().count();
            text(format!(
                "Script saved: {words} words, about {} min to read.",
                (words as f64 / 140.0).ceil()
            ))
        }
        "get_settings" => {
            let mut s = crate::setting_all(app);
            s["open_at_login"] = json!(crate::get_open_at_login(app.clone()));
            s["language_in_use"] = json!(crate::i18n::code());
            data(&s)
        }
        "update_settings" => {
            let settings = a.get("settings").unwrap_or(&Value::Null);
            if !settings["output_dir"].is_null() && recording_now(app) {
                return Err(FOLDER_IN_USE.into());
            }
            let mut patch = check_settings(settings)?;
            let o = patch.as_object_mut().ok_or("Nothing to change.")?;
            let display = o.get("display_id").and_then(Value::as_u64);
            attach_area(app, o, display)?;
            let login = o.remove("open_at_login").and_then(|v| v.as_bool());
            let turn_off = o.remove(SETTING).is_some();
            let shown = |k: &str| match o.get(k) {
                Some(v) => v.as_bool().unwrap_or(true),
                None => crate::setting(app, k).as_bool().unwrap_or(true),
            };
            if !shown("show_in_menu_bar") && !shown("show_in_dock") {
                return Err("Cuecast has to stay in the menu bar or in the Dock.".into());
            }
            // It decides which videos AI apps can reach, so only the user can allow it.
            if let Some(dir) = o.get("output_dir").and_then(Value::as_str) {
                let now = crate::output_dir(app);
                if std::fs::canonicalize(&now).unwrap_or(now) != Path::new(dir) {
                    ask_for_folder(app, dir)?;
                }
                let dir = make_folder(Path::new(dir))?;
                // The user may have started a recording while the question was open.
                if recording_now(app) {
                    return Err(FOLDER_IN_USE.into());
                }
                o.insert("output_dir".into(), json!(dir));
            }
            let presence = o.contains_key("show_in_menu_bar") || o.contains_key("show_in_dock");
            let mut changed = patch.clone();
            if patch.as_object().is_some_and(|o| !o.is_empty()) {
                save(app, patch);
                if presence {
                    crate::apply_presence(app);
                }
            }
            if let Some(on) = login {
                let st = crate::set_open_at_login(app.clone(), on)?;
                changed["open_at_login"] = json!(st);
                if st == "approval" {
                    changed["note"] = json!("macOS needs the user's approval: System Settings → General → Login Items is open.");
                }
            }
            if turn_off {
                // Answer first: turning it off closes this connection.
                later(app, |app| {
                    crate::set_settings(
                        app.clone(),
                        app.state::<AppState>(),
                        json!({ SETTING: false }),
                    );
                    refresh(&app);
                });
                changed[SETTING] = json!(false);
                changed["note"] = json!("Control by AI apps is turning off. Only the user can turn it on again, in Settings → AI apps.");
            }
            data(&json!({ "changed": changed }))
        }
        "get_shortcuts" => data(&crate::shortcuts::describe()),
        "set_shortcut" => {
            let action = str_arg(a, "action")?.to_string();
            let keys = a["keys"].as_str().map(str::to_string);
            data(&crate::set_shortcut(app.clone(), state(), action, keys)?)
        }
        "show_cuecast" => {
            crate::show_main_window(app.clone());
            if let Some(p) = a["page"].as_str() {
                if !["record", "prompter", "library", "courses", "settings"].contains(&p) {
                    return Err("Unknown page.".into());
                }
                let _ = app.emit_to("main", "mcp-go", p);
            }
            text("Cuecast is in front.")
        }
        "list_recordings" => {
            let limit = a["limit"].as_u64().unwrap_or(50).clamp(1, 500) as usize;
            let all = crate::list_recordings(app.clone());
            let total = all.len();
            let list: Vec<Value> = all
                .into_iter()
                .take(limit)
                .map(|r| {
                    let mut v = json!(r);
                    v["modified"] = json!(chrono::DateTime::from_timestamp_millis(
                        v["modified"].as_i64().unwrap_or(0)
                    )
                    .map(|d| d
                        .with_timezone(&chrono::Local)
                        .format("%Y-%m-%d %H:%M")
                        .to_string()));
                    v
                })
                .collect();
            data(&json!({ "total": total, "recordings": list }))
        }
        "get_recording" => {
            let path = str_arg(a, "path")?.to_string();
            let mut plan = block(crate::export_plan(app.clone(), path))?;
            // The preview picture would only fill the AI app's context.
            if let Some(o) = plan.as_object_mut() {
                o.remove("thumbnail");
            }
            data(&plan)
        }
        "open_recording" => {
            let path = str_arg(a, "path")?.to_string();
            let finder = a["finder"] == true;
            let own = crate::recording_path(app, &path).is_ok();
            if own {
                if finder {
                    crate::reveal_file(app.clone(), path)?
                } else {
                    crate::open_file(app.clone(), path)?
                }
            } else if lock(&JOBS)
                .iter()
                .any(|j| j.file == path && j.status == "done")
            {
                crate::open_export(path, finder)?
            } else {
                return Err("Only recordings from list_recordings or files exported from here can be opened.".into());
            }
            text(if finder {
                "Shown in Finder."
            } else {
                "Playing."
            })
        }
        "trash_recording" => {
            let path = str_arg(a, "path")?.to_string();
            crate::trash_file(app.clone(), path)?;
            text("Moved to the Trash. The user can restore it from there.")
        }
        "export_recording" => export(app, a),
        "export_status" => {
            let id = a["id"].as_u64();
            let list = jobs_json(id);
            if id.is_some() && list.as_array().is_some_and(|l| l.is_empty()) {
                return Err("No export with that id was started from here.".into());
            }
            data(&list)
        }
        "cancel_export" => {
            let id = a["id"].as_u64().ok_or("\"id\" is required.")?;
            if !lock(&JOBS)
                .iter()
                .any(|j| j.id == id && j.status == "exporting")
            {
                return Err("No running export with that id was started from here.".into());
            }
            crate::cancel_export(id);
            text("Cancelling.")
        }
        "list_courses" => {
            let mut v = crate::courses::courses_state();
            let t = lock(&DRIVE_TASK).clone();
            if !t.is_empty() {
                v["sign_in"] = json!(t);
            }
            data(&v)
        }
        "create_course" => {
            let id =
                crate::courses::course_save(app.clone(), None, str_arg(a, "name")?.into(), None)?;
            data(&json!({ "id": id }))
        }
        "add_tutorial" => {
            let course = find_course(a)?.0;
            let args = json!({
                "course": course, "name": str_arg(a, "name")?, "path": str_arg(a, "path")?,
                "preset": quality_arg(a)?, "hevc": a["hevc"] == true,
            });
            crate::courses::course_add_tutorial(
                app.clone(),
                serde_json::from_value(args).map_err(|e| e.to_string())?,
            )?;
            text("Exporting the tutorial. list_courses shows its progress.")
        }
        "manage_tutorial" => {
            let (course, c) = find_course(a)?;
            let want = str_arg(a, "tutorial")?;
            let t = c["tutorials"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|t| {
                    t["id"] == want
                        || t["name"]
                            .as_str()
                            .is_some_and(|n| n.eq_ignore_ascii_case(want))
                })
                .ok_or("That tutorial isn't in this course.")?;
            let tid = t["id"].as_str().unwrap_or_default().to_string();
            match str_arg(a, "action")? {
                "retry" => crate::courses::course_retry(app.clone(), course, tid)?,
                "cancel" => crate::courses::course_cancel(tid),
                "remove" => crate::courses::course_remove_tutorial(app.clone(), course, tid),
                _ => return Err("Unknown action.".into()),
            }
            text("Done.")
        }
        "list_youtube" => {
            let mut v = crate::youtube::youtube_state();
            let s = lock(&SIGN_IN).clone();
            if !s.is_empty() {
                v["sign_in"] = json!(s);
            }
            data(&v)
        }
        "youtube_add_channel" => {
            // Signing in can take minutes, longer than clients wait for a tool.
            {
                let mut s = lock(&SIGN_IN);
                if *s == "waiting" || lock(&DRIVE_TASK).starts_with("waiting") {
                    return text("A Google sign-in is already open in the browser.");
                }
                *s = "waiting".into();
            }
            let app = app.clone();
            std::thread::spawn(move || {
                let r = block(crate::youtube::youtube_add_channel(app));
                *lock(&SIGN_IN) = match r {
                    Ok(id) => format!("added channel {id}"),
                    Err(e) => format!("failed: {e}"),
                };
            });
            text("Google sign-in is open in the browser. Once the user has chosen a channel, list_youtube shows it.")
        }
        "youtube_publish" => {
            let privacy = str_arg(a, "privacy")?;
            if !["private", "unlisted", "public"].contains(&privacy) {
                return Err("\"privacy\" must be private, unlisted or public.".into());
            }
            let kids = a["made_for_kids"].as_bool().ok_or(
                "\"made_for_kids\" is required: ask the user whether the video is made for kids.",
            )?;
            let channel = channel_id(&crate::youtube::youtube_state(), str_arg(a, "channel")?)?;
            let args = json!({
                "path": str_arg(a, "path")?, "preset": quality_arg(a)?, "hevc": a["hevc"] == true,
                "mic_volume": volume(a, "mic_volume")?, "system_volume": volume(a, "system_volume")?,
                "channel": channel, "title": str_arg(a, "title")?,
                "description": a["description"].as_str().unwrap_or(""),
                "privacy": privacy, "made_for_kids": kids,
            });
            crate::youtube::youtube_publish(
                app.clone(),
                serde_json::from_value(args).map_err(|e| e.to_string())?,
            )?;
            text(format!(
                "Exporting, then uploading as {privacy}. list_youtube shows its progress."
            ))
        }
        "manage_youtube_upload" => {
            let id = str_arg(a, "id")?.to_string();
            let yt = crate::youtube::youtube_state();
            if !yt["videos"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|v| v["id"] == id.as_str())
            {
                return Err("No upload with that id. Use list_youtube.".into());
            }
            match str_arg(a, "action")? {
                "retry" => crate::youtube::youtube_retry(app.clone(), id)?,
                "cancel" => crate::youtube::youtube_cancel(id),
                "remove" => crate::youtube::youtube_dismiss(app.clone(), id),
                "watch" => crate::youtube::youtube_open(id, false)?,
                "edit" => crate::youtube::youtube_open(id, true)?,
                _ => return Err("Unknown action.".into()),
            }
            text("Done.")
        }
        "list_profiles" => data(&crate::profiles::profiles_state(app.clone())),
        "save_profile" => {
            let old = match a["profile"].as_str() {
                Some(w) => Some(
                    crate::profiles::find(app, w)
                        .ok_or("That profile doesn't exist. Use list_profiles.")?,
                ),
                None => None,
            };
            let name = match (a["name"].as_str(), &old) {
                (Some(n), _) => n.to_string(),
                (None, Some(o)) => o.name.clone(),
                (None, None) => return Err("\"name\" is required to create a profile.".into()),
            };
            let parts: Vec<String> = match a.get("parts").filter(|v| !v.is_null()) {
                Some(v) => serde_json::from_value(v.clone())
                    .map_err(|_| "\"parts\" must be a list of part names.")?,
                None => match &old {
                    Some(o) => o.parts.clone(),
                    None => ["quality", "sound", "camera", "options"]
                        .map(String::from)
                        .to_vec(),
                },
            };
            let mut parts = parts;
            let youtube = a.get("youtube").filter(|v| v.is_object()).cloned();
            if youtube.is_some() && !parts.iter().any(|p| p == "youtube") {
                parts.push("youtube".into());
            }
            if let Some(y) = &youtube {
                if let Some(c) = y["channel"].as_str().filter(|c| !c.is_empty()) {
                    let known = crate::youtube::youtube_state()["channels"]
                        .as_array()
                        .is_some_and(|l| l.iter().any(|x| x["id"] == c));
                    if !known {
                        return Err(
                            "That YouTube channel isn't signed in. Use list_youtube.".into()
                        );
                    }
                }
            }
            let id = crate::profiles::profile_save(
                app.clone(),
                crate::profiles::SaveArgs {
                    id: old.map(|o| o.id),
                    name,
                    parts,
                    update: a["update"] == true,
                    youtube,
                },
            )?;
            data(&json!({ "id": id, "profile": crate::profiles::find(app, &id) }))
        }
        "apply_profile" => {
            let p = crate::profiles::find(app, str_arg(a, "profile")?)
                .ok_or("That profile doesn't exist. Use list_profiles.")?;
            crate::profiles::profile_apply(app.clone(), p.id)?;
            refresh(app);
            text(format!(
                "Applied \"{}\": {} changed.",
                p.name,
                p.parts.join(", ")
            ))
        }
        "delete_profile" => {
            let p = crate::profiles::find(app, str_arg(a, "profile")?)
                .ok_or("That profile doesn't exist. Use list_profiles.")?;
            crate::profiles::profile_delete(app.clone(), p.id)?;
            text(format!(
                "Deleted \"{}\". Settings stay as they are.",
                p.name
            ))
        }
        "youtube_remove_channel" => {
            let want = str_arg(a, "channel")?;
            let id = channel_id(&crate::youtube::youtube_state(), want)?;
            block(crate::youtube::youtube_remove_channel(app.clone(), id))?;
            text("The channel was removed from Cuecast. Its videos stay on YouTube.")
        }
        "manage_course" => {
            let (id, c) = find_course(a)?;
            let name = c["name"].as_str().unwrap_or_default().to_string();
            let folder: Option<crate::courses::Folder> =
                serde_json::from_value(c["folder"].clone()).ok();
            match str_arg(a, "action")? {
                "rename" => {
                    crate::courses::course_save(
                        app.clone(),
                        Some(id),
                        str_arg(a, "name")?.into(),
                        folder,
                    )?;
                    text("Renamed.")
                }
                "delete" => {
                    crate::courses::course_delete(app.clone(), id);
                    text("The course was removed from Cuecast. Its videos on this Mac and in Google Drive stay.")
                }
                "disconnect_drive" => {
                    crate::courses::course_save(app.clone(), Some(id), name, None)?;
                    text("The course no longer uploads; its tutorials are saved on this Mac.")
                }
                "open_in_drive" => {
                    if folder.is_none() {
                        return Err("This course isn't connected to Google Drive.".into());
                    }
                    crate::courses::course_open(id, None)?;
                    text("Opened in the browser.")
                }
                "connect_drive" => {
                    let account = a["account"].as_str().map(str::to_string);
                    background(
                        app,
                        &format!("choosing the Drive folder for \"{name}\""),
                        move |app| {
                            let f =
                                block(crate::courses::course_pick_folder(app.clone(), account))?;
                            let label = f.name.clone();
                            crate::courses::course_save(app, Some(id), name, Some(f))?;
                            Ok(format!("connected to the Drive folder \"{label}\""))
                        },
                    )?;
                    text("Google's folder picker is open in the browser. Once the user has chosen a folder, list_courses shows it.")
                }
                _ => Err("Unknown action.".into()),
            }
        }
        "google" => match str_arg(a, "action")? {
            "sign_in" => {
                let account = a["account"].as_str().map(str::to_string);
                background(app, "signing in to Google Drive", move |app| {
                    block(crate::courses::course_sign_in(app, account))
                        .map(|acc| format!("signed in as {acc}"))
                })?;
                text("Google sign-in is open in the browser. Once the user has signed in, list_courses shows the account.")
            }
            "sign_out" => {
                let account = str_arg(a, "account")?.to_string();
                let known = crate::courses::courses_state()["accounts"]
                    .as_array()
                    .is_some_and(|l| l.iter().any(|x| x == account.as_str()));
                if !known {
                    return Err("That account isn't signed in. Use list_courses.".into());
                }
                block(crate::courses::course_disconnect(app.clone(), account))?;
                text("Signed out. Courses that used it are saved on this Mac until another account is chosen.")
            }
            "cancel" => {
                crate::courses::course_pick_cancel();
                text("Cancelled.")
            }
            "import_client_file" => {
                crate::courses::course_import_client(app.clone(), str_arg(a, "path")?.into())?;
                text("Google is set up. Sign-in now works for Drive and YouTube.")
            }
            "open_setup_page" => {
                crate::courses::course_open_setup(str_arg(a, "page")?.into())?;
                text("Opened in the browser.")
            }
            _ => Err("Unknown action.".into()),
        },
        "app" => match str_arg(a, "action")? {
            "open_recordings_folder" => {
                crate::open_output_dir(app.clone());
                text("Shown in Finder.")
            }
            "open_logs" => {
                crate::open_log_folder(app.clone());
                text("Shown in Finder.")
            }
            "open_licenses" => {
                crate::open_acknowledgements(app.clone())?;
                text("Opened.")
            }
            "check_for_updates" => {
                if !crate::updates::enabled() {
                    return text("This build doesn't check for updates. New versions are on GitHub: https://github.com/SecFathy/Cuecast/releases");
                }
                let failed = crate::updates::last_failure()
                    .map(|e| format!(" The last update attempt failed: {e}"))
                    .unwrap_or_default();
                match block(crate::updates::check_update(app.clone()))? {
                    Some(u) => text(format!(
                        "Cuecast {} is available. install_update installs it.{failed}",
                        u["version"].as_str().unwrap_or_default()
                    )),
                    None => text(format!("Cuecast is up to date.{failed}")),
                }
            }
            "install_update" => {
                if !crate::updates::enabled() {
                    return Err(
                        "This build doesn't install updates. New versions are on GitHub.".into(),
                    );
                }
                if let Some(reason) = crate::updates::blocker(app) {
                    return Err(reason.into());
                }
                // Find out first which version it is, then wait a while for the
                // outcome, so a failure reaches the AI app instead of only the log.
                // All within 50 s: clients give up on a tool after 60.
                let began = Instant::now();
                let Some(found) = block(crate::updates::check_update(app.clone()))? else {
                    return text("Cuecast is up to date.");
                };
                let version = found["version"].as_str().unwrap_or_default().to_string();
                let (tx, rx) = channel();
                let app = app.clone();
                let v = version.clone();
                std::thread::spawn(move || {
                    let r = block(crate::updates::install_update(app, Some(v)));
                    if let Err(e) = &r {
                        log::warn!("update from an AI app: {e}");
                    }
                    let _ = tx.send(r);
                });
                match rx.recv_timeout(Duration::from_secs(50).saturating_sub(began.elapsed())) {
                    Ok(Err(e)) => Err(format!("Cuecast {version} wasn't installed: {e}")),
                    // Ok(Ok) never comes back: the app restarts first.
                    _ => text(format!("Installing Cuecast {version}. Cuecast restarts when it's done, which ends this connection. If it doesn't, check_for_updates says why.")),
                }
            }
            "relaunch" => {
                if crate::must_save_before_quit() {
                    return Err(
                        "A recording is still being saved or recorded. Stop it first.".into(),
                    );
                }
                if crate::exporting() {
                    return Err(
                        "A video is being exported. Wait for it, or cancel it first.".into(),
                    );
                }
                later(app, crate::relaunch);
                text("Restarting Cuecast. This connection ends; the next tool call reconnects.")
            }
            "quit" => {
                later(app, |app| crate::graceful_quit(&app));
                text("Quitting Cuecast, after saving any recording. A running export is cancelled. This connection ends.")
            }
            _ => Err("Unknown action.".into()),
        },
        _ => Err(format!("Unknown tool: {name}")),
    }
}

/// The signed-in YouTube channel meant by `want`: its id, its handle, or its name
/// when only one channel has that name.
fn channel_id(yt: &Value, want: &str) -> Result<String, String> {
    let all: Vec<&Value> = yt["channels"].as_array().into_iter().flatten().collect();
    let by = |key: &str| {
        all.iter()
            .filter(|c| {
                c[key]
                    .as_str()
                    .is_some_and(|v| v == want || (key != "id" && v.eq_ignore_ascii_case(want)))
            })
            .filter_map(|c| c["id"].as_str())
            .collect::<Vec<_>>()
    };
    for key in ["id", "handle", "title"] {
        match by(key).as_slice() {
            [] => {}
            [one] => return Ok(one.to_string()),
            many => {
                return Err(format!(
                    "{} channels are called “{want}”. Use the channel's id: {}.",
                    many.len(),
                    many.join(", ")
                ))
            }
        }
    }
    Err("That channel isn't signed in. Use list_youtube, or youtube_add_channel to add it.".into())
}

/// Runs `f` after this answer is sent: for actions that end the connection.
fn later(app: &AppHandle, f: impl FnOnce(AppHandle) + Send + 'static) {
    let app = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(400));
        f(app);
    });
}

/// Starts a Google sign-in or folder choice that waits for the user in the
/// browser, longer than clients wait for a tool. DRIVE_TASK reports how it went.
fn background(
    app: &AppHandle,
    what: &str,
    f: impl FnOnce(AppHandle) -> Result<String, String> + Send + 'static,
) -> Result<(), String> {
    if *lock(&SIGN_IN) == "waiting" || lock(&DRIVE_TASK).starts_with("waiting") {
        return Err("A Google sign-in is already open in the browser. Finish it, or use google with action cancel.".into());
    }
    *lock(&DRIVE_TASK) = format!("waiting: {what}");
    let app = app.clone();
    std::thread::spawn(move || {
        *lock(&DRIVE_TASK) = match f(app) {
            Ok(done) => done,
            Err(e) => format!("failed: {e}"),
        };
    });
    Ok(())
}

fn quality_arg(a: &Value) -> Result<&str, String> {
    let q = a["quality"].as_str().unwrap_or("high");
    if ["original", "high", "medium", "low"].contains(&q) {
        Ok(q)
    } else {
        Err("\"quality\" must be original, high, medium or low.".into())
    }
}

fn find_course(a: &Value) -> Result<(String, Value), String> {
    let want = str_arg(a, "course")?;
    let state = crate::courses::courses_state();
    state["courses"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|c| {
            c["id"] == want
                || c["name"]
                    .as_str()
                    .is_some_and(|n| n.eq_ignore_ascii_case(want))
        })
        .map(|c| (c["id"].as_str().unwrap_or_default().to_string(), c.clone()))
        .ok_or_else(|| "That course doesn't exist. Use list_courses.".into())
}

/// Saves settings and makes every window show them.
fn save(app: &AppHandle, patch: Value) {
    let camera = patch.get("camera_enabled").and_then(Value::as_bool);
    crate::set_settings(app.clone(), app.state::<AppState>(), patch);
    match camera {
        Some(true) => {
            if let Err(e) = crate::open_camera(app.clone()) {
                log::warn!("camera: {e}");
            }
        }
        Some(false) => crate::close_camera(app.clone()),
        None => {}
    }
    refresh(app);
}

fn refresh(app: &AppHandle) {
    let _ = app.emit_to("main", "mcp-refresh", ());
}

const FOLDER_IN_USE: &str =
    "The recordings folder can't change while recording. Nothing was changed.";

/// Whether a recording is starting, running or being saved.
fn recording_now(app: &AppHandle) -> bool {
    // `busy` first: it stays on until the recording is live, so there is no gap.
    app.state::<AppState>().busy.load(Ordering::SeqCst) || crate::must_save_before_quit()
}

/// Asks the user whether AI apps may move the recordings folder to `dir`. An answer
/// that comes after the tool call has to end still counts: Allow then changes it,
/// once no recording is using the old folder.
fn ask_for_folder(app: &AppHandle, dir: &str) -> Result<(), String> {
    static ASKING: AtomicBool = AtomicBool::new(false);
    const DENIED: &str =
        "The user didn't allow changing the recordings folder. Nothing was changed.";
    // "late": Allow, but only after the AI app stopped waiting.
    let late =
        cfg!(debug_assertions) && std::env::var("CUECAST_DEBUG_ASK").is_ok_and(|a| a == "late");
    #[cfg(debug_assertions)]
    if let (Ok(answer), false) = (std::env::var("CUECAST_DEBUG_ASK"), late) {
        return if answer == "allow" {
            Ok(())
        } else {
            Err(DENIED.into())
        };
    }
    if ASKING.swap(true, Ordering::SeqCst) {
        return Err("Cuecast is already asking the user about the recordings folder.".into());
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let (handle, folder) = (app.clone(), dir.to_string());
    let allow = crate::i18n::tr("Allow");
    let message = format!(
        "{}\n\n{}",
        crate::i18n::tr("An AI app wants to use this folder for recordings. AI apps will be able to open, export, upload and delete the videos in it."),
        crate::i18n::ltr(dir)
    );
    // rfd itself, not Tauri's dialog plugin: the plugin reports a dialog that was
    // closed without an answer (Cuecast quitting) as its second button, Allow.
    let shown = app.run_on_main_thread(move || {
        let question = rfd::AsyncMessageDialog::new()
            .set_title("Cuecast")
            .set_description(message)
            .set_level(rfd::MessageLevel::Warning)
            // The first is the default: a stray Enter while typing must not allow it.
            .set_buttons(rfd::MessageButtons::OkCancelCustom(
                crate::i18n::tr("Don’t Allow").into(),
                allow.into(),
            ));
        let answer = (!late).then(|| question.show());
        std::thread::spawn(move || {
            let yes = match answer {
                Some(answer) => {
                    matches!(block(answer), rfd::MessageDialogResult::Custom(b) if b == allow)
                }
                None => {
                    std::thread::sleep(Duration::from_secs(49));
                    true
                }
            };
            log::info!("recordings folder change allowed: {yes}");
            ASKING.store(false, Ordering::SeqCst);
            if tx.send(yes).is_err() && yes {
                while recording_now(&handle) {
                    std::thread::sleep(Duration::from_millis(500));
                }
                match make_folder(Path::new(&folder)) {
                    Ok(dir) => save(&handle, json!({ "output_dir": dir })),
                    Err(e) => log::warn!("recordings folder not changed: {e}"),
                }
            }
        });
    });
    if let Err(e) = shown {
        ASKING.store(false, Ordering::SeqCst);
        return Err(e.to_string());
    }
    // Every tool has to answer within a minute.
    let answer = rx
        .recv_timeout(Duration::from_secs(45))
        .or_else(|_| rx.try_recv());
    match answer {
        Ok(true) => Ok(()),
        Ok(false) => Err(DENIED.into()),
        Err(_) => Err("Cuecast is asking the user to allow this folder, and they haven't answered yet. Nothing was changed. If they allow it later, the folder changes then (after any recording): check with get_settings.".into()),
    }
}

/// The real path of a recordings folder an AI app asked for. Creates nothing: the
/// user hasn't allowed it yet. The home folder itself and system folders are refused.
fn recordings_folder(v: &Value) -> Result<String, String> {
    let raw = v
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or("\"output_dir\" must be a folder path.")?;
    let home = dirs::home_dir().ok_or("No home folder.")?;
    let path = match raw.strip_prefix("~/") {
        Some(rest) => home.join(rest),
        None if raw == "~" => home.clone(),
        None => PathBuf::from(raw),
    };
    if !path.is_absolute() {
        return Err("\"output_dir\" must be an absolute path, like ~/Movies/Lessons.".into());
    }
    if refused_folder(&path) {
        return Err(FOLDER_REFUSED.into());
    }
    // Links are followed in the part that exists; the rest is only names.
    let mut there = path.as_path();
    let mut missing = Vec::new();
    let real = loop {
        match std::fs::canonicalize(there) {
            Ok(p) => break p,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let (Some(name), Some(up)) = (there.file_name(), there.parent()) else {
                    return Err("Couldn't use that folder: the path isn't valid.".into());
                };
                missing.push(name);
                there = up;
            }
            Err(e) => return Err(format!("Couldn't use that folder: {e}")),
        }
    };
    if !real.is_dir() {
        return Err("\"output_dir\" must be a folder, not a file.".into());
    }
    let path = missing.iter().rev().fold(real, |p, name| p.join(name));
    if refused_folder(&path) {
        return Err(FOLDER_REFUSED.into());
    }
    Ok(path.to_string_lossy().into_owned())
}

const FOLDER_REFUSED: &str = "Choose a folder of its own for recordings, like ~/Movies/Lessons. The home folder and system folders can't be used.";

fn refused_folder(p: &Path) -> bool {
    let home = dirs::home_dir().unwrap_or_default();
    let home = std::fs::canonicalize(&home).unwrap_or(home);
    let system = [
        "/System",
        "/Library",
        "/Applications",
        "/bin",
        "/sbin",
        "/usr",
        "/etc",
        "/private",
        "/var",
        "/opt",
        "/cores",
        "/dev",
        "/Volumes/Recovery",
    ];
    p == home
        || p.parent().is_none()
        || p.starts_with(home.join("Library"))
        || system.iter().any(|d| p.starts_with(d))
}

/// Creates the allowed folder if it's missing and checks that it can be used.
/// Returns its real path, which must still be the one the user was shown.
fn make_folder(allowed: &Path) -> Result<String, String> {
    std::fs::create_dir_all(allowed).map_err(|e| format!("Couldn't use that folder: {e}"))?;
    let path =
        std::fs::canonicalize(allowed).map_err(|e| format!("Couldn't use that folder: {e}"))?;
    if path != allowed {
        return Err(
            "That folder was replaced by a link to another one. Nothing was changed.".into(),
        );
    }
    let probe = path.join(format!(".cuecast-write-test-{}", std::process::id()));
    std::fs::write(&probe, b"").map_err(|_| "Cuecast can't save in that folder.".to_string())?;
    let _ = std::fs::remove_file(probe);
    Ok(path.to_string_lossy().into_owned())
}

/// Checks a settings change against what the app understands.
fn check_settings(patch: &Value) -> Result<Value, String> {
    let Some(p) = patch.as_object().filter(|p| !p.is_empty()) else {
        return Err("\"settings\" must be an object with the settings to change.".into());
    };
    let defaults = crate::default_settings();
    let one_of = |key: &str, v: &Value, list: &[Value]| {
        if list.contains(v) {
            Ok(())
        } else {
            Err(format!(
                "\"{key}\" must be one of {}.",
                Value::from(list.to_vec())
            ))
        }
    };
    let range = |key: &str, v: &Value, lo: f64, hi: f64| match v.as_f64() {
        Some(n) if (lo..=hi).contains(&n) => Ok(()),
        _ => Err(format!("\"{key}\" must be a number from {lo} to {hi}.")),
    };
    let mut out = serde_json::Map::new();
    for (k, v) in p {
        match k.as_str() {
            "format" => one_of(k, v, &[json!("mp4"), json!("mov")])?,
            "codec" => one_of(k, v, &[json!("h264"), json!("hevc")])?,
            "resolution" => one_of(
                k,
                v,
                &["native", "2160", "1440", "1080", "720"].map(Value::from),
            )?,
            "fps" => one_of(k, v, &[json!(30), json!(60)])?,
            "export_preset" => one_of(
                k,
                v,
                &["original", "high", "medium", "low"].map(Value::from),
            )?,
            "export_codec" => one_of(k, v, &["h264", "hevc"].map(Value::from))?,
            "countdown" => one_of(k, v, &[json!(0), json!(3), json!(5)])?,
            "mode" => one_of(k, v, &["display", "window", "area"].map(Value::from))?,
            "camera_shape" => one_of(k, v, &["circle", "rounded", "wide"].map(Value::from))?,
            "camera_size" => range(k, v, 140.0, 420.0)?,
            "system_volume" | "mic_volume" => range(k, v, 0.0, 200.0)?,
            "quality" => {
                if ["resolution", "fps", "codec"]
                    .iter()
                    .any(|k| p.contains_key(*k))
                {
                    return Err(
                        "Give either \"quality\" or resolution, fps and codec, not both.".into(),
                    );
                }
                let preset = match v.as_str() {
                    Some("maximum") => {
                        json!({ "resolution": "native", "fps": 60, "codec": "hevc" })
                    }
                    Some("high") => json!({ "resolution": "1080", "fps": 60, "codec": "h264" }),
                    Some("balanced") => json!({ "resolution": "1080", "fps": 30, "codec": "hevc" }),
                    Some("small") => json!({ "resolution": "720", "fps": 30, "codec": "hevc" }),
                    _ => return Err("\"quality\" must be maximum, high, balanced or small.".into()),
                };
                if let Some(o) = preset.as_object() {
                    out.extend(o.clone());
                }
            }
            "show_cursor" | "show_clicks" | "hide_icons" | "system_audio" | "camera_enabled"
            | "camera_mirror" => {
                if !v.is_boolean() {
                    return Err(format!("\"{k}\" must be true or false."));
                }
            }
            "mic_id" | "camera_id" => {
                if !v.is_string() {
                    return Err(format!("\"{k}\" must be a device id (\"\" for none)."));
                }
            }
            "display_id" | "window_id" => {
                if !v.is_null() && !v.is_u64() {
                    return Err(format!("\"{k}\" must be an id from list_sources."));
                }
            }
            "area" if !v.is_null() => {
                if !["x", "y", "width", "height"]
                    .iter()
                    .all(|f| v[f].is_number())
                {
                    return Err("\"area\" needs x, y, width and height.".into());
                }
                if v["width"].as_f64().unwrap_or(0.0) < 50.0
                    || v["height"].as_f64().unwrap_or(0.0) < 50.0
                {
                    return Err("The area must be at least 50 × 50.".into());
                }
            }
            "area" => {}
            "output_dir" => {
                out.insert(k.clone(), json!(recordings_folder(v)?));
                continue;
            }
            "language" => one_of(k, v, &["system", "en", "ar"].map(Value::from))?,
            "show_in_menu_bar" | "show_in_dock" | "open_at_login" => {
                if !v.is_boolean() {
                    return Err(format!("\"{k}\" must be true or false."));
                }
            }
            "prompter" => {
                let Some(pp) = v.as_object() else {
                    return Err("\"prompter\" must be an object.".into());
                };
                for (pk, pv) in pp {
                    let key = format!("prompter.{pk}");
                    match pk.as_str() {
                        "text" => return Err("Use set_script to change the script.".into()),
                        "font_size" => range(&key, pv, 18.0, 72.0)?,
                        "speed" => range(&key, pv, 5.0, 100.0)?,
                        "line_height" => range(&key, pv, 1.1, 2.2)?,
                        "opacity" => range(&key, pv, 0.3, 1.0)?,
                        "width" => range(&key, pv, 300.0, 3000.0)?,
                        "height" => range(&key, pv, 120.0, 2000.0)?,
                        "align" => one_of(&key, pv, &[json!("left"), json!("center")])?,
                        "mirror" | "auto_start" | "guide" => {
                            if !pv.is_boolean() {
                                return Err(format!("\"{key}\" must be true or false."));
                            }
                        }
                        _ => return Err(format!("Unknown setting \"{key}\".")),
                    }
                }
            }
            SETTING => {
                if *v != json!(false) {
                    return Err("Only the user can turn on control by AI apps. It can only be turned off from here.".into());
                }
            }
            "shortcuts" => return Err("Use set_shortcut to change shortcuts.".into()),
            _ if defaults.get(k).is_none() => return Err(format!("Unknown setting \"{k}\".")),
            _ => return Err(format!("\"{k}\" can't be changed here.")),
        }
        if k != "quality" {
            out.insert(k.clone(), v.clone());
        }
    }
    // Keep the quality label in step with what was chosen.
    if let Some(q) = p.get("quality") {
        out.insert("quality".into(), q.clone());
    } else if ["resolution", "fps", "codec"]
        .iter()
        .any(|k| out.contains_key(*k))
    {
        out.insert("quality".into(), json!("custom"));
    }
    Ok(Value::Object(out))
}

/// An area belongs to a display, and the window drops one that names none: fill
/// in the display (the one given, the current one or the main one) and check it fits.
fn attach_area(
    app: &AppHandle,
    patch: &mut serde_json::Map<String, Value>,
    display: Option<u64>,
) -> Result<(), String> {
    let Some(area) = patch.get("area").cloned().filter(|v| !v.is_null()) else {
        return Ok(());
    };
    let sources = block(crate::list_sources())?;
    let want = display
        .or_else(|| area["display_id"].as_u64())
        .or_else(|| crate::setting(app, "display_id").as_u64());
    let d = sources
        .displays
        .iter()
        .find(|d| Some(d.id as u64) == want)
        .or_else(|| sources.displays.iter().find(|d| d.is_main))
        .or(sources.displays.first())
        .ok_or("No screen is available to record. The Mac may be locked or its displays asleep.")?;
    let n = |k: &str| area[k].as_f64().unwrap_or(-1.0);
    let (x, y, w, h) = (n("x"), n("y"), n("width"), n("height"));
    if x < 0.0 || y < 0.0 || w < 64.0 || h < 64.0 || x + w > d.width + 1.0 || y + h > d.height + 1.0
    {
        return Err(format!(
            "The area must be at least 64 × 64 points and fit on the display ({} × {} points).",
            d.width, d.height
        ));
    }
    patch.insert(
        "area".into(),
        json!({ "x": x, "y": y, "width": w, "height": h, "display_id": d.id }),
    );
    patch.insert("display_id".into(), json!(d.id));
    Ok(())
}

fn start(app: &AppHandle, a: &Value) -> Out {
    let status = crate::recording_status(app.clone());
    if status["state"] != "idle" {
        return Err(format!(
            "Cuecast is busy ({}).",
            status["state"].as_str().unwrap_or("")
        ));
    }
    let mut patch = serde_json::Map::new();
    for (from, to) in [
        ("mode", "mode"),
        ("display_id", "display_id"),
        ("window_id", "window_id"),
        ("area", "area"),
        ("system_audio", "system_audio"),
        ("camera", "camera_enabled"),
        ("countdown", "countdown"),
    ] {
        if let Some(v) = a.get(from).filter(|v| !v.is_null()) {
            patch.insert(to.into(), v.clone());
        }
    }
    if a.get("area").is_some_and(|v| !v.is_null()) && !patch.contains_key("mode") {
        patch.insert("mode".into(), json!("area"));
    }
    if let Some(m) = a["microphone"].as_str() {
        patch.insert("mic_id".into(), json!(if m == "off" { "" } else { m }));
    }
    if let Some(id) = a["window_id"].as_u64() {
        let sources = block(crate::list_sources())?;
        if !sources.windows.iter().any(|w| w.id as u64 == id) {
            return Err("That window isn't open. Use list_sources.".into());
        }
    }
    if let Some(id) = a["display_id"].as_u64() {
        let sources = block(crate::list_sources())?;
        if !sources.displays.iter().any(|d| d.id as u64 == id) {
            return Err("That display isn't connected. Use list_sources.".into());
        }
    }
    attach_area(app, &mut patch, a["display_id"].as_u64())?;
    if !patch.is_empty() {
        let checked = check_settings(&Value::Object(patch))?;
        save(app, checked);
        // Let the window take in the new setup before it starts.
        std::thread::sleep(Duration::from_millis(400));
    }
    // Recording would stop at a macOS question the user may not see: ask first.
    let s = crate::setting_all(app);
    let perms = json!(crate::get_permissions());
    if perms["screen"] != true {
        return Err("Cuecast isn't allowed to record the screen. Use request_permission with kind \"screen\"; the user must allow it in System Settings and reopen Cuecast.".into());
    }
    if !s["mic_id"].as_str().unwrap_or("").is_empty() && perms["microphone"] == "prompt" {
        return Err("macOS hasn't asked for microphone access yet. Use request_permission with kind \"microphone\" first, or start with microphone \"off\".".into());
    }
    if s["camera_enabled"] == true && perms["camera"] == "prompt" {
        return Err("macOS hasn't asked for camera access yet. Use request_permission with kind \"camera\" first, or start with camera false.".into());
    }
    // No screen chosen yet (or it was unplugged): record the main one.
    if s["mode"] == "display" {
        let sources = block(crate::list_sources())?;
        let chosen = s["display_id"].as_u64();
        if !sources.displays.iter().any(|d| Some(d.id as u64) == chosen) {
            let main = sources
                .displays
                .iter()
                .find(|d| d.is_main)
                .or(sources.displays.first())
                .ok_or("No screen is available to record. The Mac may be locked or its displays asleep.")?;
            save(app, json!({ "display_id": main.id }));
            std::thread::sleep(Duration::from_millis(300));
        }
    }
    // Right after Cuecast opens, wait for its window.
    let ready_by = Instant::now() + Duration::from_secs(15);
    while !UI_READY.load(Ordering::SeqCst) {
        if Instant::now() > ready_by {
            return Err("Cuecast's window isn't ready yet. Try again in a moment.".into());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let countdown = crate::setting(app, "countdown").as_u64().unwrap_or(3);
    let id = NEXT.fetch_add(1, Ordering::SeqCst);
    let (tx, rx) = channel();
    lock(&STARTS).push((id, tx));
    let _ = app.emit_to("main", "mcp-start", id);
    let result = rx.recv_timeout(Duration::from_secs(countdown + 45));
    lock(&STARTS).retain(|(i, _)| *i != id);
    match result {
        Ok(Some(e)) => Err(e),
        Ok(None) => {
            let st = crate::recording_status(app.clone());
            if st["state"] == "recording" || st["state"] == "paused" {
                text(format!(
                    "Recording to {}. Use stop_recording to finish.",
                    st["path"].as_str().unwrap_or("the recordings folder")
                ))
            } else {
                Err(
                    "The recording didn't start; it may have been cancelled during the countdown."
                        .into(),
                )
            }
        }
        Err(_) => Err("Cuecast didn't answer. Check its window.".into()),
    }
}

/// The main window's answer to "mcp-start": None when recording started.
#[tauri::command]
pub fn mcp_started(id: u64, error: Option<String>) {
    // The countdown's internal "cancelled" marker starts with a NUL character.
    let error = error.map(|e| {
        if e.starts_with('\u{0}') {
            "The countdown was cancelled, so nothing was recorded.".to_string()
        } else {
            e
        }
    });
    if let Some((_, tx)) = lock(&STARTS).iter().find(|(i, _)| *i == id) {
        let _ = tx.send(error);
    }
}

/// The main window can take start requests.
#[tauri::command]
pub fn mcp_ready() {
    UI_READY.store(true, Ordering::SeqCst);
}

/// For the Settings page: whether AI apps may control Cuecast, and how to connect.
#[tauri::command]
pub fn mcp_info() -> Value {
    let exe = std::env::current_exe()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();
    json!({ "enabled": ENABLED.load(Ordering::SeqCst), "command": exe, "args": ["--mcp"] })
}

fn wait_idle(before: u64, timeout: Duration) -> Out {
    let deadline = Instant::now() + timeout;
    loop {
        {
            let last = lock(&LAST_IDLE);
            if last.0 > before {
                let v = &last.1;
                if let Some(e) = v["error"].as_str() {
                    if v["finished"] != true {
                        return Err(e.to_string());
                    }
                }
                let mut out = json!({});
                for k in [
                    "finished",
                    "path",
                    "discarded",
                    "cancelled",
                    "warning",
                    "error",
                ] {
                    if !v[k].is_null() {
                        out[k] = v[k].clone();
                    }
                }
                return data(&out);
            }
        }
        if Instant::now() > deadline {
            return text("Still saving. get_status shows when it's done.");
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn export(app: &AppHandle, a: &Value) -> Out {
    let path = str_arg(a, "path")?.to_string();
    let src = crate::recording_path(app, &path)?;
    let preset = quality_arg(a)?.to_string();
    let title = match a["file_name"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(t) => t.to_string(),
        None => block(crate::export_plan(app.clone(), path.clone()))?["title"]
            .as_str()
            .unwrap_or("Recording")
            .to_string(),
    };
    let clean: String = title
        .chars()
        .map(|c| {
            if matches!(c, '/' | ':' | '\\') || c.is_control() {
                '-'
            } else {
                c
            }
        })
        .collect::<String>()
        .trim_start_matches('.')
        .chars()
        .take(120)
        .collect();
    let mut clean = if clean.trim().is_empty() {
        "Recording".to_string()
    } else {
        clean
    };
    // File names are limited to 255 bytes; leave room for " 2.mp4" and the temporary name.
    while clean.len() > 200 {
        clean.pop();
    }
    let ext = src
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("mp4")
        .to_lowercase();
    let dir = crate::output_dir(app).join("Exports");
    // Held until the export is registered, so two exports never pick the same name.
    let mut jobs = lock(&JOBS);
    let taken = |d: &PathBuf, jobs: &Vec<Job>| {
        d.exists()
            || jobs
                .iter()
                .any(|j| j.status == "exporting" && Path::new(&j.file) == d)
    };
    let mut dest = dir.join(format!("{clean}.{ext}"));
    let mut n = 2;
    while taken(&dest, &jobs) {
        dest = dir.join(format!("{clean} {n}.{ext}"));
        n += 1;
    }
    let file = dest.to_string_lossy().to_string();
    let args = crate::ExportArgs {
        path,
        preset,
        hevc: a["hevc"] == true,
        mic_volume: volume(a, "mic_volume")?,
        system_volume: volume(a, "system_volume")?,
        dest: file.clone(),
    };
    let id_cell = Arc::new(AtomicU64::new(0));
    let (c1, c2) = (id_cell.clone(), id_cell.clone());
    let hook = crate::ExportHook {
        progress: Box::new(move |p| {
            let id = c1.load(Ordering::SeqCst);
            if let Some(j) = lock(&JOBS).iter_mut().find(|j| j.id == id) {
                j.progress = p;
            }
        }),
        done: Box::new(move |r| {
            let id = c2.load(Ordering::SeqCst);
            if let Some(j) = lock(&JOBS).iter_mut().find(|j| j.id == id) {
                match r {
                    Ok(()) => {
                        j.status = "done";
                        j.progress = 1.0;
                    }
                    Err(e) => {
                        j.status = if e.to_lowercase().contains("cancel") {
                            "cancelled"
                        } else {
                            "failed"
                        };
                        j.error = Some(e);
                    }
                }
            }
        }),
    };
    // Registered before the export can report back.
    let id = crate::start_export(
        app.clone(),
        args,
        Arc::new(AtomicBool::new(false)),
        Some(hook),
    )?;
    id_cell.store(id, Ordering::SeqCst);
    jobs.retain(|j| j.status == "exporting" || j.id + 50 > id);
    jobs.push(Job {
        id,
        file: file.clone(),
        progress: 0.0,
        status: "exporting",
        error: None,
    });
    drop(jobs);
    data(&json!({ "id": id, "file": file, "note": "Use export_status to follow it." }))
}

fn jobs_json(id: Option<u64>) -> Value {
    json!(lock(&JOBS)
        .iter()
        .filter(|j| id.is_none_or(|i| i == j.id))
        .map(|j| json!({
            "id": j.id, "file": j.file, "status": j.status,
            "progress": format!("{:.0}%", j.progress * 100.0), "error": j.error,
        }))
        .collect::<Vec<_>>())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protocol() {
        let mut link = Link::default();
        let init = answer(&mut link, &json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}})).unwrap();
        assert_eq!(init["result"]["protocolVersion"], "2025-06-18");
        let old = answer(&mut link, &json!({"jsonrpc":"2.0","id":2,"method":"initialize","params":{"protocolVersion":"1999-01-01"}})).unwrap();
        assert!(PROTOCOLS.contains(&old["result"]["protocolVersion"].as_str().unwrap()));
        assert!(answer(
            &mut link,
            &json!({"jsonrpc":"2.0","method":"notifications/initialized"})
        )
        .is_none());
        let list = answer(
            &mut link,
            &json!({"jsonrpc":"2.0","id":3,"method":"tools/list"}),
        )
        .unwrap();
        let tools = list["result"]["tools"].as_array().unwrap();
        let mut names: Vec<_> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        let n = names.len();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), n, "tool names must be unique");
        for t in tools {
            let props = t["inputSchema"]["properties"].as_object().unwrap();
            for r in t["inputSchema"]["required"].as_array().unwrap() {
                assert!(props.contains_key(r.as_str().unwrap()), "{}", t["name"]);
            }
        }
        let bad = answer(&mut link, &json!({"jsonrpc":"2.0","id":4,"method":"nope"})).unwrap();
        assert_eq!(bad["error"]["code"], -32601);
        let unknown = answer(
            &mut link,
            &json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"rm_rf"}}),
        )
        .unwrap();
        assert_eq!(unknown["error"]["code"], -32602);
    }

    #[test]
    fn settings_checks() {
        assert!(check_settings(&json!({"fps": 60, "prompter": {"speed": 40}})).is_ok());
        let q = check_settings(&json!({"quality": "small"})).unwrap();
        assert_eq!(q["resolution"], "720");
        assert_eq!(q["quality"], "small");
        assert_eq!(
            check_settings(&json!({"fps": 30})).unwrap()["quality"],
            "custom"
        );
        assert!(check_settings(&json!({"area": null})).is_ok());
        // Everything the user can change in Settings, except turning AI control on.
        for ok in [
            json!({"language": "ar"}),
            json!({"language": "system"}),
            json!({"show_in_dock": false}),
            json!({"open_at_login": true}),
            json!({"claude_control": false}),
        ] {
            assert!(check_settings(&ok).is_ok(), "{ok}");
        }
        let home = dirs::home_dir().unwrap();
        for bad in [
            json!({"claude_control": true}),
            json!({"language": "fr"}),
            json!({"show_in_dock": "no"}),
            json!({"output_dir": "relative/path"}),
            json!({"output_dir": "~"}),
            json!({"output_dir": home.to_string_lossy()}),
            json!({"output_dir": "~/Library/Lessons"}),
            json!({"output_dir": "/System/Lessons"}),
            json!({"output_dir": "/usr/local/lessons"}),
            json!({"output_dir": ""}),
            json!({"fps": 24}),
            json!({"shortcuts": {}}),
            json!({"nonsense": 1}),
            json!({"mic_volume": 500}),
            json!({"prompter": {"font_size": 2}}),
            json!({"prompter": {"evil": 1}}),
            json!({"output_dir": "/"}),
            json!({"prompter": {"text": "x"}}),
            json!({"quality": "small", "fps": 60}),
            json!({"area": {"x": 0, "y": 0}}),
            json!({}),
            json!("fps"),
        ] {
            assert!(check_settings(&bad).is_err(), "{bad}");
        }
    }
}

#[cfg(test)]
mod folder_tests {
    use super::*;

    /// In target/: the system's temporary folder is refused for recordings.
    fn root(name: &str) -> PathBuf {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(format!("target/cuecast-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::canonicalize(dir).unwrap()
    }

    #[test]
    fn nothing_is_created_before_the_user_allows_it() {
        let root = root("folder");
        let want = root.join("a/b");
        let checked = check_settings(&json!({ "output_dir": want })).unwrap();
        assert_eq!(checked["output_dir"], json!(want));
        assert!(!root.join("a").exists());
        assert_eq!(make_folder(&want).unwrap(), want.to_string_lossy());
        assert!(std::fs::read_dir(&want).unwrap().next().is_none());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn links_are_followed_before_asking() {
        let root = root("folder-link");
        let home = dirs::home_dir().unwrap();
        std::os::unix::fs::symlink(home.join("Library"), root.join("lib")).unwrap();
        std::fs::write(root.join("file"), b"").unwrap();
        for bad in ["lib/Lessons", "file", "file/x", "none/../../x"] {
            let v = json!(root.join(bad));
            assert!(recordings_folder(&v).is_err(), "{bad}");
        }
        // Swapped for a link after the question was shown.
        std::fs::create_dir(root.join("other")).unwrap();
        std::os::unix::fs::symlink(root.join("other"), root.join("swapped")).unwrap();
        assert!(make_folder(&root.join("swapped")).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod channel_tests {
    use super::*;

    #[test]
    fn a_shared_name_is_never_guessed() {
        let yt = json!({ "channels": [
            { "id": "UC1", "title": "Lessons", "handle": "@one" },
            { "id": "UC2", "title": "lessons", "handle": "@two" },
            { "id": "UC3", "title": "UC1", "handle": "" },
        ]});
        assert_eq!(channel_id(&yt, "UC1").unwrap(), "UC1");
        assert_eq!(channel_id(&yt, "@TWO").unwrap(), "UC2");
        assert!(channel_id(&yt, "Lessons").unwrap_err().contains("UC2"));
        assert!(channel_id(&yt, "other").is_err());
    }
}
