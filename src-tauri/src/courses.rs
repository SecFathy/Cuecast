//! Course mode: each tutorial recorded for a course is exported under its own
//! name. Google Drive is optional: when the user is signed in and the course has
//! a Drive folder, the video is uploaded there too. Nothing here runs unless the
//! user works in the Courses page.
//!
//! Cuecast asks Google only for `drive.file`: it can reach the folders the user
//! picks and the files it uploads, nothing else in the Drive.

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use base64::Engine;
use reqwest::blocking::{Client, Response};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tauri::{AppHandle, Emitter, Manager};

use crate::capture::lock;

const SCOPE: &str = "https://www.googleapis.com/auth/drive.file";
const FOLDER_TYPE: &str = "application/vnd.google-apps.folder";
const CANCELLED: &str = "cancelled";
/// Upload piece size; Google requires a multiple of 256 KB.
const CHUNK: u64 = 4 * 1024 * 1024;

// ---------------------------------------------------------------------------
// Stored data
// ---------------------------------------------------------------------------

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default)]
pub struct Folder {
    pub id: String,
    pub name: String,
    /// Google account the folder was chosen with.
    pub account: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default)]
struct Tutorial {
    id: String,
    name: String,
    created: String,
    /// The recording it was made from, and how it is exported.
    source: String,
    preset: String,
    hevc: bool,
    /// The exported video (empty until the export has finished).
    file: String,
    size: u64,
    /// "exporting" | "saved" (on this Mac only) | "waiting" | "uploading" | "done" | "failed"
    status: String,
    error: String,
    /// Google's address for continuing an interrupted upload.
    session: String,
    drive_id: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default)]
struct Course {
    id: String,
    name: String,
    /// Empty when the course isn't linked to Google Drive.
    folder: Folder,
    tutorials: Vec<Tutorial>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default)]
struct Store {
    accounts: Vec<String>,
    courses: Vec<Course>,
}

impl Store {
    /// Whether tutorials of this course are uploaded: it has a folder and its account is signed in.
    fn uploads(&self, c: &Course) -> bool {
        !c.folder.id.is_empty() && self.accounts.contains(&c.folder.account)
    }
}

static STORE: Mutex<Option<Store>> = Mutex::new(None);
/// Accounts whose sign-in Google no longer accepts.
static EXPIRED: Mutex<Vec<String>> = Mutex::new(Vec::new());
static DIR: OnceLock<PathBuf> = OnceLock::new();
/// Cancel flags of the tutorials being exported / uploaded now.
static JOBS: Mutex<Option<HashMap<String, Arc<AtomicBool>>>> = Mutex::new(None);
/// One upload at a time.
static UPLOADING: Mutex<()> = Mutex::new(());
/// The folder choice waiting in the browser.
static PICKING: Mutex<Option<Arc<AtomicBool>>> = Mutex::new(None);
/// Access tokens by account, with the time they expire.
static ACCESS: Mutex<Option<HashMap<String, (String, Instant)>>> = Mutex::new(None);

/// `dir` is the app's settings folder.
pub fn init(dir: &Path) {
    let _ = DIR.set(dir.to_path_buf());
    let path = dir.join("courses.json");
    let mut store = match std::fs::read_to_string(&path) {
        Ok(t) => serde_json::from_str::<Store>(&t).unwrap_or_else(|e| {
            // Never overwrite a list that can't be read.
            log::error!("courses.json: {e}");
            let _ = std::fs::rename(
                &path,
                dir.join(format!("courses-unreadable-{}.json", new_id())),
            );
            Store::default()
        }),
        Err(_) => Store::default(),
    };
    for t in store
        .courses
        .iter_mut()
        .flat_map(|c| c.tutorials.iter_mut())
    {
        if ["exporting", "waiting", "uploading"].contains(&t.status.as_str()) {
            t.status = "failed".into();
            t.error = "Cuecast was closed before this finished. Press Retry to continue.".into();
        }
    }
    *lock(&STORE) = Some(store);
}

fn with_store<R>(f: impl FnOnce(&mut Store) -> R) -> R {
    f(lock(&STORE).get_or_insert_with(Store::default))
}

/// Changes the stored courses, saves them and tells the window.
fn change<R>(app: &AppHandle, f: impl FnOnce(&mut Store) -> R) -> R {
    let r = {
        let mut guard = lock(&STORE);
        let store = guard.get_or_insert_with(Store::default);
        let r = f(store);
        if let (Some(dir), Ok(text)) = (DIR.get(), serde_json::to_string_pretty(store)) {
            if let Err(e) = write_private(&dir.join("courses.json"), &text) {
                log::error!("saving courses: {e}");
            }
        }
        r
    };
    let _ = app.emit_to("main", "courses-changed", courses_state());
    r
}

/// Writes a file only this user can read, replacing it in one step.
fn write_private(path: &Path, text: &str) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let tmp = path.with_extension("json.tmp");
    let _ = std::fs::remove_file(&tmp);
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    f.write_all(text.as_bytes())?;
    drop(f);
    std::fs::rename(&tmp, path)
}

fn find<'a>(s: &'a mut Store, course: &str, tutorial: &str) -> Option<&'a mut Tutorial> {
    s.courses
        .iter_mut()
        .find(|c| c.id == course)?
        .tutorials
        .iter_mut()
        .find(|t| t.id == tutorial)
}

fn random(n: usize) -> String {
    let mut b = vec![0u8; n];
    getrandom::fill(&mut b).expect("system randomness");
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b)
}

fn new_id() -> String {
    static N: AtomicU64 = AtomicU64::new(0);
    format!(
        "{}-{}",
        chrono::Local::now().timestamp_millis(),
        N.fetch_add(1, Ordering::SeqCst)
    )
}

/// A name without characters that files can't have.
fn file_name(name: &str) -> String {
    let s: String = name
        .chars()
        .map(|c| {
            if c == '/' || c == ':' || c.is_control() {
                '-'
            } else {
                c
            }
        })
        .collect();
    let s = s.trim().trim_start_matches('.').trim();
    let mut out = String::new();
    for c in s.chars() {
        if out.len() + c.len_utf8() > 200 {
            break; // file names are limited to 255 bytes
        }
        out.push(c);
    }
    if out.is_empty() {
        "Untitled".into()
    } else {
        out
    }
}

fn clean_name(name: &str, what: &str) -> Result<String, String> {
    let n = name.trim();
    if n.is_empty() {
        return Err(format!("Enter a {what} name."));
    }
    if n.chars().count() > 150 {
        return Err(format!("That {what} name is too long."));
    }
    Ok(n.to_string())
}

// ---------------------------------------------------------------------------
// Google app credentials and sign-in storage
// ---------------------------------------------------------------------------

struct ClientInfo {
    id: String,
    secret: String,
}

fn built_in_client() -> Option<ClientInfo> {
    let id = option_env!("CUECAST_GOOGLE_CLIENT_ID").filter(|s| !s.is_empty())?;
    Some(ClientInfo {
        id: id.into(),
        secret: option_env!("CUECAST_GOOGLE_CLIENT_SECRET")
            .unwrap_or("")
            .into(),
    })
}

fn parse_client(text: &str) -> Result<ClientInfo, String> {
    let bad = || {
        "That isn’t a Google client file. Download the JSON of your “Desktop app” client and choose it here.".to_string()
    };
    let v: Value = serde_json::from_str(text).map_err(|_| bad())?;
    if v.get("web").is_some() {
        return Err(
            "This file is for a “Web application” client. Create a “Desktop app” client instead."
                .into(),
        );
    }
    let i = v.get("installed").ok_or_else(bad)?;
    let get = |k: &str| i.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
    let c = ClientInfo {
        id: get("client_id"),
        secret: get("client_secret"),
    };
    if !c.id.ends_with(".apps.googleusercontent.com") {
        return Err(bad());
    }
    Ok(c)
}

fn client() -> Result<ClientInfo, String> {
    if let Some(c) = built_in_client() {
        return Ok(c);
    }
    let text = DIR
        .get()
        .and_then(|d| std::fs::read_to_string(d.join("google-client.json")).ok())
        .ok_or("Set up Google Drive first.")?;
    parse_client(&text)
}

/// Test runs keep sign-ins in a file, away from the real Keychain.
#[cfg(debug_assertions)]
fn test_secret_file(account: &str) -> Option<PathBuf> {
    std::env::var("CUECAST_SELFTEST_DIR").ok()?;
    Some(
        DIR.get()?
            .join(format!("test-token-{}", file_name(account))),
    )
}

const KEYCHAIN: &str = "Cuecast Google Drive";

fn save_secret(account: &str, token: &str) -> Result<(), String> {
    #[cfg(debug_assertions)]
    if let Some(f) = test_secret_file(account) {
        return std::fs::write(f, token).map_err(|e| e.to_string());
    }
    security_framework::passwords::set_generic_password(KEYCHAIN, account, token.as_bytes())
        .map_err(|e| format!("Couldn’t save the sign-in in your Keychain: {e}"))
}

fn load_secret(account: &str) -> Option<String> {
    #[cfg(debug_assertions)]
    if let Some(f) = test_secret_file(account) {
        return std::fs::read_to_string(f).ok();
    }
    security_framework::passwords::get_generic_password(KEYCHAIN, account)
        .ok()
        .and_then(|b| String::from_utf8(b).ok())
}

fn delete_secret(account: &str) {
    #[cfg(debug_assertions)]
    if let Some(f) = test_secret_file(account) {
        let _ = std::fs::remove_file(f);
        return;
    }
    let _ = security_framework::passwords::delete_generic_password(KEYCHAIN, account);
}

// ---------------------------------------------------------------------------
// Talking to Google
// ---------------------------------------------------------------------------

/// Debug builds can talk to a stand-in server.
fn base(real: &str) -> String {
    #[cfg(debug_assertions)]
    if let Ok(b) = std::env::var("CUECAST_DEBUG_GOOGLE") {
        return b;
    }
    real.to_string()
}
fn auth_url() -> String {
    base("https://accounts.google.com") + "/o/oauth2/v2/auth"
}
fn token_url() -> String {
    base("https://oauth2.googleapis.com") + "/token"
}
fn revoke_url() -> String {
    base("https://oauth2.googleapis.com") + "/revoke"
}
fn api() -> String {
    base("https://www.googleapis.com")
}

fn http() -> Result<&'static Client, String> {
    static HTTP: OnceLock<Result<Client, String>> = OnceLock::new();
    HTTP.get_or_init(|| {
        // Fails harmlessly when a provider is already installed.
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        Client::builder()
            .user_agent("Cuecast")
            .connect_timeout(Duration::from_secs(20))
            .timeout(Duration::from_secs(600))
            .redirect(reqwest::redirect::Policy::none()) // 308 means "continue" here
            .build()
            .map_err(|e| format!("Couldn’t start a network connection: {e}"))
    })
    .as_ref()
    .map_err(|e| e.clone())
}

fn form(fields: &[(&str, &str)]) -> String {
    url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(fields)
        .finish()
}

fn post_form(url: &str, fields: &[(&str, &str)]) -> Result<Response, String> {
    http()?
        .post(url)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .timeout(Duration::from_secs(60))
        .body(form(fields))
        .send()
        .map_err(|_| OFFLINE.to_string())
}

const OFFLINE: &str = "Couldn’t reach Google. Check your internet connection and try again.";
const SIGN_IN_AGAIN: &str =
    "Your Google sign-in has expired. Sign in again in Courses, then press Retry.";

fn remember_access(account: &str, v: &Value) -> Option<String> {
    let t = v["access_token"].as_str()?.to_string();
    let secs = v["expires_in"].as_u64().unwrap_or(3600).saturating_sub(120);
    lock(&ACCESS).get_or_insert_with(HashMap::new).insert(
        account.into(),
        (t.clone(), Instant::now() + Duration::from_secs(secs)),
    );
    Some(t)
}

fn mark_expired(account: &str) {
    let mut e = lock(&EXPIRED);
    if !e.iter().any(|a| a == account) {
        e.push(account.into());
    }
}

enum Fail {
    /// Worth trying again (network, server busy).
    Temporary(String),
    Final(String),
}

fn access_token(account: &str, fresh: bool) -> Result<String, Fail> {
    if !fresh {
        if let Some((t, until)) = lock(&ACCESS).as_ref().and_then(|m| m.get(account)) {
            if Instant::now() < *until {
                return Ok(t.clone());
            }
        }
    }
    let c = client().map_err(Fail::Final)?;
    let refresh = load_secret(account).ok_or_else(|| Fail::Final(SIGN_IN_AGAIN.into()))?;
    let mut f = vec![
        ("client_id", c.id.as_str()),
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh.as_str()),
    ];
    if !c.secret.is_empty() {
        f.push(("client_secret", c.secret.as_str()));
    }
    let r = post_form(&token_url(), &f).map_err(Fail::Temporary)?;
    let status = r.status();
    let v: Value = r.json().unwrap_or_default();
    if status.is_success() {
        return remember_access(account, &v)
            .ok_or_else(|| Fail::Temporary("Google’s answer couldn’t be read.".into()));
    }
    log::warn!(
        "google sign-in refresh: {status} {}",
        v["error"].as_str().unwrap_or("")
    );
    if status.is_server_error() || status.as_u16() == 429 {
        return Err(Fail::Temporary(
            "Google is busy. Try again in a moment.".into(),
        ));
    }
    Err(Fail::Final(if v["error"] == "invalid_grant" {
        mark_expired(account);
        SIGN_IN_AGAIN.into()
    } else {
        "Google refused the sign-in. Check the Google client file in Courses.".into()
    }))
}

/// What a failed Drive request means.
fn drive_error(status: u16, body: &str) -> Fail {
    let v: Value = serde_json::from_str(body).unwrap_or_default();
    let reason = v["error"]["errors"][0]["reason"]
        .as_str()
        .unwrap_or("")
        .to_string();
    log::warn!("google drive: {status} {reason}");
    match (status, reason.as_str()) {
        (403, "rateLimitExceeded" | "userRateLimitExceeded") | (408 | 429, _) | (500.., _) => {
            Fail::Temporary("Google Drive is busy. Try again in a moment.".into())
        }
        (403, "storageQuotaExceeded" | "teamDriveFileLimitExceeded") => Fail::Final("There isn’t enough space left in this Google Drive.".into()),
        (403, "accessNotConfigured") => Fail::Final("The Google Drive API isn’t turned on for your Google client. Enable it in Google Cloud, then retry.".into()),
        (403, _) => Fail::Final("You don’t have permission to add files to this folder.".into()),
        (404, _) => Fail::Final("The course folder can’t be opened. It may have been deleted, or Cuecast needs permission again. Edit the course, choose the folder again, then retry.".into()),
        _ => Fail::Final(format!("Google Drive refused the upload (error {status}).")),
    }
}

fn plain(f: Fail) -> String {
    match f {
        Fail::Temporary(m) | Fail::Final(m) => m,
    }
}

fn get_json(url: &str, token: &str) -> Result<Value, String> {
    let r = http()?
        .get(url)
        .bearer_auth(token)
        .timeout(Duration::from_secs(60))
        .send()
        .map_err(|_| OFFLINE.to_string())?;
    let status = r.status().as_u16();
    let body = r.text().map_err(|_| OFFLINE.to_string())?;
    if status != 200 {
        return Err(plain(drive_error(status, &body)));
    }
    serde_json::from_str(&body).map_err(|_| "Google’s answer couldn’t be read.".into())
}

/// Google ids are used in addresses: accept only their usual characters.
fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() < 200
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

// ---------------------------------------------------------------------------
// Signing in, and choosing a folder (which signs in at the same time)
// ---------------------------------------------------------------------------

fn open_browser(url: &str) -> Result<(), String> {
    #[cfg(debug_assertions)]
    if std::env::var("CUECAST_DEBUG_GOOGLE").is_ok() {
        let u = url.to_string();
        std::thread::spawn(move || {
            let _ = std::process::Command::new("curl")
                .args(["-sL", "-o", "/dev/null", &u])
                .status();
        });
        return Ok(());
    }
    match std::process::Command::new("open").arg(url).status() {
        Ok(s) if s.success() => Ok(()),
        _ => Err("Couldn’t open your web browser.".into()),
    }
}

/// Waits for the browser to come back with Google's answer.
fn wait_for_redirect(
    listener: &TcpListener,
    state: &str,
    cancel: &AtomicBool,
) -> Result<HashMap<String, String>, String> {
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    let deadline = Instant::now() + Duration::from_secs(600);
    loop {
        if cancel.load(Ordering::SeqCst) {
            return Err(CANCELLED.into());
        }
        if Instant::now() > deadline {
            return Err("Google took too long to answer. Please try again.".into());
        }
        let Ok((mut s, _)) = listener.accept() else {
            std::thread::sleep(Duration::from_millis(100));
            continue;
        };
        let _ = s.set_nonblocking(false);
        let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
        let _ = s.set_write_timeout(Some(Duration::from_secs(2)));
        let mut buf = Vec::new();
        let mut part = [0u8; 2048];
        while buf.len() < 32 * 1024 && !buf.windows(4).any(|w| w == b"\r\n\r\n") {
            match s.read(&mut part) {
                Ok(n) if n > 0 => buf.extend_from_slice(&part[..n]),
                _ => break,
            }
        }
        let text = String::from_utf8_lossy(&buf);
        let target = text
            .lines()
            .next()
            .and_then(|l| l.strip_prefix("GET "))
            .and_then(|l| l.split(' ').next())
            .unwrap_or("");
        let params: HashMap<String, String> = url::Url::parse(&format!("http://127.0.0.1{target}"))
            .map(|u| u.query_pairs().into_owned().collect())
            .unwrap_or_default();
        // Anything that isn't the answer to this very request is ignored.
        let ours = params.get("state").map(|s| s == state).unwrap_or(false)
            && (params.contains_key("code") || params.contains_key("error"));
        let (status, msg) = if !ours {
            ("404 Not Found", "Not found")
        } else if params.contains_key("error") {
            (
                "200 OK",
                "Nothing was changed. You can close this page and return to Cuecast.",
            )
        } else {
            (
                "200 OK",
                "Done. You can close this page and return to Cuecast.",
            )
        };
        let html = format!("<!doctype html><meta charset=utf-8><title>Cuecast</title><body style=\"font:17px -apple-system,sans-serif;display:grid;place-items:center;height:90vh;color:#1c1a24\"><p>{msg}</p>");
        let _ = write!(s, "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nReferrer-Policy: no-referrer\r\nConnection: close\r\n\r\n{html}", html.len());
        if ours {
            return Ok(params);
        }
    }
}

struct SignIn {
    account: String,
    token: String,
    /// The folder selected in the browser, when one was asked for.
    picked: Option<String>,
}

/// Signs in through the browser; with `pick`, the user also selects a folder there.
fn sign_in(
    app: &AppHandle,
    account_hint: &str,
    pick: bool,
    cancel: &AtomicBool,
) -> Result<SignIn, String> {
    let c = client()?;
    let listener = TcpListener::bind("127.0.0.1:0")
        .map_err(|e| format!("Couldn’t wait for the browser: {e}"))?;
    let redirect = format!(
        "http://127.0.0.1:{}",
        listener.local_addr().map_err(|e| e.to_string())?.port()
    );
    let (state, verifier) = (random(24), random(48));
    let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(Sha256::digest(verifier.as_bytes()));
    let mut q = vec![
        ("client_id", c.id.as_str()),
        ("redirect_uri", redirect.as_str()),
        ("response_type", "code"),
        ("scope", SCOPE),
        ("access_type", "offline"),
        (
            "prompt",
            if pick || !account_hint.is_empty() {
                "consent"
            } else {
                "select_account consent"
            },
        ),
        ("state", state.as_str()),
        ("code_challenge", challenge.as_str()),
        ("code_challenge_method", "S256"),
    ];
    if pick {
        q.extend([
            ("trigger_onepick", "true"),
            ("allow_folder_selection", "true"),
            ("mimetypes", FOLDER_TYPE),
        ]);
    }
    if !account_hint.is_empty() {
        q.push(("login_hint", account_hint));
    }
    open_browser(&format!("{}?{}", auth_url(), form(&q)))?;
    let answer = wait_for_redirect(&listener, &state, cancel)?;
    crate::show_main_window(app.clone());
    if let Some(e) = answer.get("error") {
        log::info!("google sign-in: {e}");
        return Err(if e == "access_denied" {
            CANCELLED.into()
        } else {
            format!("Google couldn’t complete the sign-in ({e}).")
        });
    }
    let code = answer.get("code").cloned().unwrap_or_default();
    let mut f = vec![
        ("client_id", c.id.as_str()),
        ("code", code.as_str()),
        ("code_verifier", verifier.as_str()),
        ("grant_type", "authorization_code"),
        ("redirect_uri", redirect.as_str()),
    ];
    if !c.secret.is_empty() {
        f.push(("client_secret", c.secret.as_str()));
    }
    let r = post_form(&token_url(), &f)?;
    let status = r.status();
    let v: Value = r.json().unwrap_or_default();
    let token = v["access_token"].as_str().unwrap_or("").to_string();
    if !status.is_success() || token.is_empty() {
        log::warn!(
            "google sign-in: {status} {}",
            v["error"].as_str().unwrap_or("")
        );
        return Err("Google didn’t accept the sign-in. Check the Google client file in Courses, then try again.".into());
    }
    if v["scope"]
        .as_str()
        .is_some_and(|s| !s.split(' ').any(|x| x == SCOPE))
    {
        return Err(
            "Google Drive access wasn’t allowed. Sign in again and allow it to upload tutorials."
                .into(),
        );
    }
    let about = get_json(
        &format!("{}/drive/v3/about?fields=user(emailAddress)", api()),
        &token,
    )?;
    let account = about["user"]["emailAddress"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or("Google didn’t say which account was used.")?
        .to_string();
    if let Some(refresh) = v["refresh_token"].as_str() {
        save_secret(&account, refresh)?;
    } else if load_secret(&account).is_none() {
        return Err("Google didn’t allow Cuecast to stay signed in. Please try again.".into());
    }
    remember_access(&account, &v);
    lock(&EXPIRED).retain(|a| *a != account);
    change(app, |s| {
        if !s.accounts.contains(&account) {
            s.accounts.push(account.clone());
        }
    });
    let picked = answer
        .get("picked_file_ids")
        .and_then(|s| s.split(',').next())
        .map(|s| s.trim().to_string())
        .filter(|s| valid_id(s));
    Ok(SignIn {
        account,
        token,
        picked,
    })
}

fn pick_folder(app: &AppHandle, account_hint: &str, cancel: &AtomicBool) -> Result<Folder, String> {
    let SignIn {
        account,
        token,
        picked,
    } = sign_in(app, account_hint, true, cancel)?;
    let id = picked.ok_or(
        "No folder was chosen. Select a folder in the Google Drive window, then press Select.",
    )?;
    let meta = get_json(&format!("{}/drive/v3/files/{id}?fields=id,name,mimeType,capabilities(canAddChildren)&supportsAllDrives=true", api()), &token)?;
    if meta["mimeType"] != FOLDER_TYPE {
        return Err("That’s a file. Choose a folder instead.".into());
    }
    if meta["capabilities"]["canAddChildren"] == false {
        return Err(
            "You can view that folder but not add files to it. Choose another folder.".into(),
        );
    }
    Ok(Folder {
        id,
        name: meta["name"].as_str().unwrap_or("Folder").into(),
        account,
    })
}

// ---------------------------------------------------------------------------
// Export and upload
// ---------------------------------------------------------------------------

fn start_job(id: &str) -> Option<Arc<AtomicBool>> {
    let mut g = lock(&JOBS);
    let jobs = g.get_or_insert_with(HashMap::new);
    if jobs.contains_key(id) {
        return None;
    }
    let c = Arc::new(AtomicBool::new(false));
    jobs.insert(id.into(), c.clone());
    Some(c)
}

fn end_job(id: &str) {
    if let Some(j) = lock(&JOBS).as_mut() {
        j.remove(id);
    }
}

fn cancel_job(id: &str) -> bool {
    lock(&JOBS)
        .as_ref()
        .and_then(|j| j.get(id))
        .map(|c| c.store(true, Ordering::SeqCst))
        .is_some()
}

fn fail(app: &AppHandle, course: &str, tutorial: &str, e: &str) {
    end_job(tutorial);
    let msg = if e == CANCELLED { "Cancelled." } else { e };
    if e != CANCELLED {
        log::warn!("tutorial {tutorial}: {e}");
    }
    change(app, |s| {
        if let Some(t) = find(s, course, tutorial) {
            t.status = "failed".into();
            t.error = msg.into();
        }
    });
}

fn progress(app: &AppHandle, tutorial: &str, f: f64) {
    let _ = app.emit_to(
        "main",
        "course-progress",
        json!({ "tutorial": tutorial, "progress": f }),
    );
}

/// Exports a tutorial (unless that's done already), then uploads it if the course uses Google Drive.
fn run(app: &AppHandle, course: &str, tutorial: &str) -> Result<(), String> {
    let cancel = start_job(tutorial).ok_or("This tutorial is already being uploaded.")?;
    let r = prepare(app, course, tutorial, cancel);
    if r.is_err() {
        end_job(tutorial);
    }
    r
}

fn prepare(
    app: &AppHandle,
    course: &str,
    tutorial: &str,
    cancel: Arc<AtomicBool>,
) -> Result<(), String> {
    let (t, course_name) = with_store(|s| {
        let name = s
            .courses
            .iter()
            .find(|c| c.id == course)
            .map(|c| c.name.clone());
        find(s, course, tutorial).cloned().zip(name)
    })
    .ok_or("That tutorial no longer exists.")?;
    let (a, c, id) = (app.clone(), course.to_string(), tutorial.to_string());
    if !t.file.is_empty() && Path::new(&t.file).is_file() {
        deliver(a, c, id, cancel);
        return Ok(());
    }
    // Exports/<Course>/<Tutorial>.mp4, never replacing another video.
    let dir = crate::output_dir(app)
        .join("Exports")
        .join(file_name(&course_name));
    let stem = file_name(&t.name);
    let mut dest = dir.join(format!("{stem}.mp4"));
    let mut n = 2;
    while dest.exists() {
        dest = dir.join(format!("{stem} ({n}).mp4"));
        n += 1;
    }
    let (pa, pid) = (app.clone(), id.clone());
    let (done_cancel, done_dest) = (cancel.clone(), dest.clone());
    let args = crate::ExportArgs {
        path: t.source.clone(),
        preset: t.preset.clone(),
        hevc: t.hevc,
        mic_volume: None,
        system_volume: None,
        dest: dest.to_string_lossy().to_string(),
    };
    change(app, |s| {
        if let Some(t) = find(s, course, tutorial) {
            t.status = "exporting".into();
            t.error.clear();
            t.session.clear();
            t.file.clear();
        }
    });
    let hook = crate::ExportHook {
        progress: Box::new(move |f| progress(&pa, &pid, f)),
        done: Box::new(move |r| match r {
            Ok(()) => {
                change(&a, |s| {
                    if let Some(t) = find(s, &c, &id) {
                        t.file = done_dest.to_string_lossy().to_string();
                        t.size = std::fs::metadata(&done_dest).map(|m| m.len()).unwrap_or(0);
                    }
                });
                deliver(a, c, id, done_cancel);
            }
            Err(e) => fail(&a, &c, &id, &e),
        }),
    };
    if let Err(e) = crate::start_export(app.clone(), args, cancel, Some(hook)) {
        fail(app, course, tutorial, &e);
        return Err(e);
    }
    Ok(())
}

/// The video is exported: upload it, or leave it on this Mac.
fn deliver(app: AppHandle, course: String, tutorial: String, cancel: Arc<AtomicBool>) {
    if with_store(|s| s.courses.iter().any(|c| c.id == course && s.uploads(c))) {
        return spawn_upload(app, course, tutorial, cancel);
    }
    end_job(&tutorial);
    let name = change(&app, |s| {
        find(s, &course, &tutorial).map(|t| {
            t.status = "saved".into();
            t.error.clear();
            t.name.clone()
        })
    });
    if let Some(name) = name {
        let _ = app.emit_to("main", "course-saved", json!({ "name": name }));
    }
}

fn spawn_upload(app: AppHandle, course: String, tutorial: String, cancel: Arc<AtomicBool>) {
    let set = |app: &AppHandle, status: &str| {
        change(app, |s| {
            if let Some(t) = find(s, &course, &tutorial) {
                t.status = status.into();
                t.error.clear();
            }
        })
    };
    set(&app, "waiting");
    let (course, tutorial) = (course.clone(), tutorial.clone());
    std::thread::spawn(move || {
        // Uploads run one after another.
        let _turn = loop {
            if cancel.load(Ordering::SeqCst) {
                return fail(&app, &course, &tutorial, CANCELLED);
            }
            match UPLOADING.try_lock() {
                Ok(g) => break g,
                Err(std::sync::TryLockError::Poisoned(p)) => break p.into_inner(),
                Err(_) => std::thread::sleep(Duration::from_millis(250)),
            }
        };
        change(&app, |s| {
            if let Some(t) = find(s, &course, &tutorial) {
                t.status = "uploading".into();
            }
        });
        match upload(&app, &course, &tutorial, &cancel) {
            Ok(drive_id) => {
                end_job(&tutorial);
                log::info!("tutorial {tutorial}: uploaded");
                let name = change(&app, |s| {
                    find(s, &course, &tutorial).map(|t| {
                        t.status = "done".into();
                        t.error.clear();
                        t.session.clear();
                        t.drive_id = drive_id;
                        t.name.clone()
                    })
                });
                let _ = app.emit_to("main", "course-uploaded", json!({ "name": name }));
            }
            Err(e) => fail(&app, &course, &tutorial, &e),
        }
    });
}

/// Answer to a piece of an upload.
enum Step {
    Done(String),
    /// Google has this many bytes.
    At(u64),
    /// The upload address is no longer valid.
    Gone,
    SignIn,
    Fail(Fail),
}

/// Sends `body` (a piece, or nothing to ask how far the upload got).
fn put(session: &str, token: &str, range: String, body: Vec<u8>) -> Step {
    let client = match http() {
        Ok(c) => c,
        Err(e) => return Step::Fail(Fail::Final(e)),
    };
    let sent = client
        .put(session)
        .bearer_auth(token)
        .header("Content-Range", range)
        .header("Content-Length", body.len())
        .body(body)
        .send();
    let Ok(r) = sent else {
        return Step::Fail(Fail::Temporary(OFFLINE.into()));
    };
    match r.status().as_u16() {
        200 | 201 => match r
            .json::<Value>()
            .ok()
            .and_then(|v| v["id"].as_str().map(String::from))
            .filter(|i| valid_id(i))
        {
            Some(id) => Step::Done(id),
            None => Step::Fail(Fail::Temporary("Google’s answer couldn’t be read.".into())),
        },
        308 => {
            let end = r
                .headers()
                .get("Range")
                .and_then(|h| h.to_str().ok())
                .and_then(|h| h.rsplit('-').next()?.parse::<u64>().ok());
            Step::At(end.map(|e| e + 1).unwrap_or(0))
        }
        401 => Step::SignIn,
        404 | 410 => Step::Gone,
        s => Step::Fail(drive_error(s, &r.text().unwrap_or_default())),
    }
}

fn new_session(token: &str, folder: &str, name: &str, total: u64) -> Result<String, Step> {
    let url = format!(
        "{}/upload/drive/v3/files?uploadType=resumable&supportsAllDrives=true&fields=id",
        api()
    );
    let meta =
        json!({ "name": format!("{name}.mp4"), "parents": [folder], "mimeType": "video/mp4" });
    let r = http()
        .map_err(|e| Step::Fail(Fail::Final(e)))?
        .post(url)
        .bearer_auth(token)
        .timeout(Duration::from_secs(60))
        .header("Content-Type", "application/json; charset=UTF-8")
        .header("X-Upload-Content-Type", "video/mp4")
        .header("X-Upload-Content-Length", total)
        .body(meta.to_string())
        .send()
        .map_err(|_| Step::Fail(Fail::Temporary(OFFLINE.into())))?;
    match r.status().as_u16() {
        200 => r
            .headers()
            .get("Location")
            .and_then(|h| h.to_str().ok())
            .map(String::from)
            .ok_or(Step::Fail(Fail::Temporary(
                "Google’s answer couldn’t be read.".into(),
            ))),
        401 => Err(Step::SignIn),
        s => Err(Step::Fail(drive_error(s, &r.text().unwrap_or_default()))),
    }
}

/// Waits before another attempt; false when cancelled.
fn pause(attempt: u32, cancel: &AtomicBool) -> bool {
    let secs = 1u64 << attempt.min(5);
    let end = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < end {
        if cancel.load(Ordering::SeqCst) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    true
}

/// Uploads the exported video; continues where an earlier try stopped.
fn upload(
    app: &AppHandle,
    course: &str,
    tutorial: &str,
    cancel: &AtomicBool,
) -> Result<String, String> {
    let (t, folder) = with_store(|s| {
        let folder = s
            .courses
            .iter()
            .find(|c| c.id == course)
            .map(|c| c.folder.clone());
        find(s, course, tutorial).cloned().zip(folder)
    })
    .ok_or(CANCELLED)?;
    let mut file = std::fs::File::open(&t.file)
        .map_err(|_| "The exported video no longer exists. Press Retry to export it again.")?;
    let total = file.metadata().map_err(|e| e.to_string())?.len();
    if total == 0 {
        return Err("The exported video is empty.".into());
    }
    // A different file can't continue an earlier upload.
    let mut session = if t.size == total {
        t.session.clone()
    } else {
        String::new()
    };
    let remember = |session: &str| {
        change(app, |s| {
            if let Some(t) = find(s, course, tutorial) {
                t.session = session.into();
                t.size = total;
            }
        })
    };
    let mut token: Option<String> = None;
    let mut offset: Option<u64> = None; // unknown until Google says
    let (mut attempt, mut renewed, mut restarts) = (0u32, false, 0u32);
    loop {
        if cancel.load(Ordering::SeqCst) {
            return Err(CANCELLED.into());
        }
        let step = match token.clone() {
            None => match access_token(&folder.account, renewed) {
                Ok(t) => {
                    token = Some(t);
                    continue;
                }
                Err(f) => Step::Fail(f),
            },
            Some(tok) if session.is_empty() => {
                match new_session(&tok, &folder.id, &t.name, total) {
                    Ok(s) => {
                        remember(&s);
                        session = s;
                        offset = Some(0);
                        continue;
                    }
                    Err(step) => step,
                }
            }
            Some(tok) => match offset {
                Some(at) if at < total => {
                    let len = CHUNK.min(total - at);
                    let mut buf = vec![0u8; len as usize];
                    file.seek(SeekFrom::Start(at))
                        .and_then(|_| file.read_exact(&mut buf))
                        .map_err(|e| format!("Couldn’t read the exported video: {e}"))?;
                    put(
                        &session,
                        &tok,
                        format!("bytes {at}-{}/{total}", at + len - 1),
                        buf,
                    )
                }
                _ => put(&session, &tok, format!("bytes */{total}"), Vec::new()),
            },
        };
        match step {
            Step::Done(id) => return Ok(id),
            Step::At(n) => {
                let moved = n > offset.unwrap_or(0) || offset.is_none();
                offset = Some(n);
                renewed = false;
                progress(app, tutorial, n as f64 / total as f64);
                if moved {
                    attempt = 0;
                } else {
                    attempt += 1;
                    if attempt > 7 {
                        return Err("The upload isn’t moving forward. Try again later.".into());
                    }
                    if !pause(attempt, cancel) {
                        return Err(CANCELLED.into());
                    }
                }
            }
            Step::SignIn => {
                if renewed {
                    mark_expired(&folder.account);
                    return Err(SIGN_IN_AGAIN.into());
                }
                renewed = true;
                token = None;
            }
            Step::Gone => {
                restarts += 1;
                if restarts > 2 {
                    return Err("Google Drive stopped the upload. Try again later.".into());
                }
                session.clear();
                offset = None;
                remember("");
            }
            Step::Fail(Fail::Final(m)) => return Err(m),
            Step::Fail(Fail::Temporary(m)) => {
                attempt += 1;
                if attempt > 7 {
                    return Err(m); // about two minutes without success
                }
                if !pause(attempt, cancel) {
                    return Err(CANCELLED.into());
                }
                offset = None; // ask how much arrived
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

#[tauri::command]
pub fn courses_state() -> Value {
    let store = with_store(|s| s.clone());
    json!({
        "configured": client().is_ok(),
        "built_in": built_in_client().is_some(),
        "accounts": store.accounts,
        "expired": lock(&EXPIRED).clone(),
        // Upload addresses and local paths stay in the backend.
        "courses": store.courses.iter().map(|c| json!({
            "id": c.id, "name": c.name,
            "folder": (!c.folder.id.is_empty()).then_some(&c.folder),
            "uploads": store.uploads(c),
            "tutorials": c.tutorials.iter().map(|t| json!({
                "id": t.id, "name": t.name, "created": t.created, "size": t.size,
                "status": t.status, "error": t.error,
            })).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
    })
}

#[tauri::command]
pub fn course_import_client(app: AppHandle, path: String) -> Result<(), String> {
    let meta = std::fs::metadata(&path).map_err(|_| "That file can’t be opened.")?;
    if meta.len() > 100_000 {
        return Err("That isn’t a Google client file.".into());
    }
    let text = std::fs::read_to_string(&path).map_err(|_| "That file can’t be opened.")?;
    parse_client(&text)?;
    write_private(
        &DIR.get().ok_or("not ready")?.join("google-client.json"),
        &text,
    )
    .map_err(|e| e.to_string())?;
    *lock(&ACCESS) = None;
    change(&app, |_| ());
    Ok(())
}

/// Only one browser request waits at a time.
fn start_picking() -> Arc<AtomicBool> {
    let cancel = Arc::new(AtomicBool::new(false));
    if let Some(old) = lock(&PICKING).replace(cancel.clone()) {
        old.store(true, Ordering::SeqCst);
    }
    cancel
}

/// Signs in with Google in the browser. Returns the account.
#[tauri::command]
pub async fn course_sign_in(app: AppHandle, account: Option<String>) -> Result<String, String> {
    let cancel = start_picking();
    tauri::async_runtime::spawn_blocking(move || {
        sign_in(&app, account.as_deref().unwrap_or(""), false, &cancel).map(|s| s.account)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Opens Google's folder chooser in the browser and waits for the choice.
#[tauri::command]
pub async fn course_pick_folder(app: AppHandle, account: Option<String>) -> Result<Folder, String> {
    let cancel = start_picking();
    tauri::async_runtime::spawn_blocking(move || {
        pick_folder(&app, account.as_deref().unwrap_or(""), &cancel)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub fn course_pick_cancel() {
    if let Some(c) = lock(&PICKING).take() {
        c.store(true, Ordering::SeqCst);
    }
}

/// Creates a course, or changes the one with `id`. Returns its id. Without a
/// folder, its tutorials stay on this Mac.
#[tauri::command]
pub fn course_save(
    app: AppHandle,
    id: Option<String>,
    name: String,
    folder: Option<Folder>,
) -> Result<String, String> {
    let name = clean_name(&name, "course")?;
    let folder = folder.unwrap_or_default();
    if !folder.id.is_empty() && (!valid_id(&folder.id) || folder.account.is_empty()) {
        return Err("That Google Drive folder can’t be used. Choose it again.".into());
    }
    change(&app, |s| {
        if s.courses
            .iter()
            .any(|c| Some(&c.id) != id.as_ref() && c.name.to_lowercase() == name.to_lowercase())
        {
            return Err("You already have a course with this name.".to_string());
        }
        match &id {
            Some(id) => {
                let c = s
                    .courses
                    .iter_mut()
                    .find(|c| &c.id == id)
                    .ok_or("That course no longer exists.")?;
                if c.folder.id != folder.id || c.folder.account != folder.account {
                    // Unfinished uploads start over in the new folder.
                    c.tutorials.iter_mut().for_each(|t| t.session.clear());
                }
                c.name = name;
                c.folder = folder;
                Ok(id.clone())
            }
            None => {
                let id = new_id();
                s.courses.insert(
                    0,
                    Course {
                        id: id.clone(),
                        name,
                        folder,
                        tutorials: Vec::new(),
                    },
                );
                Ok(id)
            }
        }
    })
}

/// Removes a course from Cuecast. Videos in Google Drive and on this Mac stay.
#[tauri::command]
pub fn course_delete(app: AppHandle, id: String) {
    let ids = with_store(|s| {
        s.courses
            .iter()
            .filter(|c| c.id == id)
            .flat_map(|c| c.tutorials.iter().map(|t| t.id.clone()))
            .collect::<Vec<_>>()
    });
    for t in &ids {
        cancel_job(t);
    }
    change(&app, |s| s.courses.retain(|c| c.id != id));
}

#[derive(Deserialize)]
pub struct NewTutorial {
    course: String,
    name: String,
    path: String,
    preset: String,
    #[serde(default)]
    hevc: bool,
}

/// Exports a recording under the tutorial's name, and uploads it if the course uses Google Drive.
#[tauri::command]
pub fn course_add_tutorial(app: AppHandle, args: NewTutorial) -> Result<(), String> {
    let name = clean_name(&args.name, "tutorial")?;
    let source = crate::recording_path(&app, &args.path)?;
    let id = new_id();
    change(&app, |s| {
        let c = s
            .courses
            .iter_mut()
            .find(|c| c.id == args.course)
            .ok_or("That course no longer exists.")?;
        if c.tutorials
            .iter()
            .any(|t| t.name.to_lowercase() == name.to_lowercase())
        {
            return Err(format!(
                "“{}” already has a tutorial called “{name}”. Choose another name.",
                c.name
            ));
        }
        c.tutorials.push(Tutorial {
            id: id.clone(),
            name,
            created: chrono::Local::now().to_rfc3339(),
            source: source.to_string_lossy().to_string(),
            preset: args.preset,
            hevc: args.hevc,
            status: "exporting".into(),
            ..Default::default()
        });
        Ok(())
    })?;
    if let Err(e) = run(&app, &args.course, &id) {
        change(&app, |s| {
            s.courses
                .iter_mut()
                .for_each(|c| c.tutorials.retain(|t| t.id != id))
        });
        return Err(e);
    }
    Ok(())
}

/// Tries a failed tutorial again, or uploads one that was only saved on this Mac.
#[tauri::command]
pub fn course_retry(app: AppHandle, course: String, tutorial: String) -> Result<(), String> {
    let status =
        with_store(|s| find(s, &course, &tutorial).map(|t| t.status.clone())).unwrap_or_default();
    match status.as_str() {
        "failed" => {}
        "saved" if with_store(|s| s.courses.iter().any(|c| c.id == course && s.uploads(c))) => {}
        "saved" => {
            return Err(
                "Sign in with Google and choose a Drive folder for this course first.".into(),
            )
        }
        _ => return Ok(()),
    }
    run(&app, &course, &tutorial)
}

#[tauri::command]
pub fn course_cancel(tutorial: String) {
    cancel_job(&tutorial);
}

/// Removes a tutorial from the list only.
#[tauri::command]
pub fn course_remove_tutorial(app: AppHandle, course: String, tutorial: String) {
    cancel_job(&tutorial);
    change(&app, |s| {
        if let Some(c) = s.courses.iter_mut().find(|c| c.id == course) {
            c.tutorials.retain(|t| t.id != tutorial);
        }
    });
}

/// Opens the course folder, or one uploaded tutorial, in the browser.
#[tauri::command]
pub fn course_open(course: String, tutorial: Option<String>) -> Result<(), String> {
    let url = with_store(|s| match &tutorial {
        Some(t) => find(s, &course, t)
            .map(|t| t.drive_id.clone())
            .filter(|i| valid_id(i))
            .map(|i| format!("https://drive.google.com/file/d/{i}/view")),
        None => s
            .courses
            .iter()
            .find(|c| c.id == course)
            .map(|c| c.folder.id.clone())
            .filter(|i| valid_id(i))
            .map(|i| format!("https://drive.google.com/drive/folders/{i}")),
    })
    .ok_or("That isn’t in Google Drive yet.")?;
    open_browser(&url)
}

/// Shows a tutorial's exported video in Finder.
#[tauri::command]
pub fn course_reveal(course: String, tutorial: String) -> Result<(), String> {
    let file =
        with_store(|s| find(s, &course, &tutorial).map(|t| t.file.clone())).unwrap_or_default();
    if file.is_empty() || !Path::new(&file).is_file() {
        return Err("The exported video is no longer on this Mac.".into());
    }
    std::process::Command::new("open")
        .arg("-R")
        .arg(&file)
        .status()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// Opens one of the setup pages.
#[tauri::command]
pub fn course_open_setup(page: String) -> Result<(), String> {
    open_browser(match page.as_str() {
        "drive" => "https://console.cloud.google.com/apis/library/drive.googleapis.com",
        "picker" => "https://console.cloud.google.com/apis/library/picker.googleapis.com",
        "consent" => "https://console.cloud.google.com/auth/overview",
        "client" => "https://console.cloud.google.com/auth/clients",
        _ => return Err("unknown page".into()),
    })
}

/// Signs an account out: Google forgets the permission and so does this Mac.
#[tauri::command]
pub async fn course_disconnect(app: AppHandle, account: String) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let busy = with_store(|s| {
            s.courses
                .iter()
                .filter(|c| c.folder.account == account)
                .flat_map(|c| c.tutorials.iter().map(|t| t.id.clone()))
                .collect::<Vec<_>>()
        });
        for t in busy {
            cancel_job(&t);
        }
        if let Some(t) = load_secret(&account) {
            if let Err(e) = post_form(&revoke_url(), &[("token", &t)]) {
                log::warn!("google sign-out: {e}");
            }
        }
        delete_secret(&account);
        if let Some(m) = lock(&ACCESS).as_mut() {
            m.remove(&account);
        }
        lock(&EXPIRED).retain(|a| *a != account);
        change(&app, |s| s.accounts.retain(|a| *a != account));
    })
    .await
    .map_err(|e| e.to_string())
}

/// Folder that holds the app's settings.
pub fn settings_dir(app: &AppHandle) -> PathBuf {
    app.state::<crate::AppState>()
        .settings_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default()
}

/// Debug builds: "pick;NAME;PRESET[;cancel]", "local;NAME;PRESET", "signin", "attach" or "retry" against a stand-in server.
#[cfg(debug_assertions)]
pub fn debug_run(app: AppHandle) {
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(2));
        let spec = std::env::var("CUECAST_DEBUG_COURSE").unwrap_or_default();
        let part: Vec<&str> = spec.split(';').collect();
        let r = (|| -> Result<(), String> {
            if part[0] == "signin" {
                eprintln!(
                    "[course] signed in: {}",
                    sign_in(&app, "", false, &AtomicBool::new(false))?.account
                );
                return Ok(());
            }
            if part[0] == "attach" {
                let (id, name) =
                    with_store(|s| s.courses.first().map(|c| (c.id.clone(), c.name.clone())))
                        .ok_or("no course")?;
                let folder = pick_folder(&app, "", &AtomicBool::new(false))?;
                course_save(app.clone(), Some(id), name, Some(folder))?;
            }
            if part[0] == "retry" || part[0] == "attach" {
                let all = with_store(|s| {
                    s.courses
                        .iter()
                        .flat_map(|c| {
                            c.tutorials
                                .iter()
                                .map(|t| (c.id.clone(), t.id.clone()))
                                .collect::<Vec<_>>()
                        })
                        .collect::<Vec<_>>()
                });
                for (c, t) in all {
                    course_retry(app.clone(), c, t)?;
                }
                return Ok(());
            }
            let existing = with_store(|s| s.courses.first().map(|c| c.id.clone()));
            let course = match existing {
                Some(c) => c,
                None if part[0] == "local" => course_save(app.clone(), None, "Local".into(), None)?,
                None => {
                    let folder = pick_folder(&app, "", &AtomicBool::new(false))?;
                    eprintln!("[course] folder {:?}", folder.name);
                    course_save(app.clone(), None, "Rust: 1/2".into(), Some(folder))?
                }
            };
            let path = crate::list_recordings(app.clone())
                .first()
                .ok_or("no recording")?
                .path
                .clone();
            for name in part[1].split(',') {
                course_add_tutorial(
                    app.clone(),
                    NewTutorial {
                        course: course.clone(),
                        name: name.into(),
                        path: path.clone(),
                        preset: part[2].into(),
                        hevc: false,
                    },
                )?;
            }
            if part.get(3) == Some(&"cancel") {
                std::thread::sleep(Duration::from_secs(3));
                with_store(|s| s.courses[0].tutorials.last().map(|t| cancel_job(&t.id)));
            }
            Ok(())
        })();
        if let Err(e) = r {
            eprintln!("[course] error: {e}");
        }
        while lock(&JOBS).as_ref().map(|j| !j.is_empty()).unwrap_or(false) {
            std::thread::sleep(Duration::from_millis(100));
        }
        with_store(|s| {
            s.courses
                .iter()
                .flat_map(|c| c.tutorials.iter())
                .for_each(|t| {
                    eprintln!(
                        "[course] {} | {} | {} | {}",
                        t.name,
                        t.status,
                        t.error,
                        t.file.rsplit("Exports/").next().unwrap_or("")
                    )
                })
        });
        app.exit(0);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert_eq!(file_name("1/2: Intro"), "1-2- Intro");
        assert_eq!(file_name("..hidden"), "hidden");
        assert_eq!(file_name("درس ١"), "درس ١");
        assert_eq!(file_name("  "), "Untitled");
        assert!(file_name(&"م".repeat(150)).len() <= 200);
        assert!(clean_name("  ", "tutorial").is_err());
        assert!(valid_id("1aB-_9") && !valid_id("a/b") && !valid_id(""));
    }

    /// Uses the real Keychain: cargo test keychain -- --ignored
    #[test]
    #[ignore]
    fn keychain() {
        save_secret("cuecast-test", "a").unwrap();
        save_secret("cuecast-test", "b").unwrap();
        assert_eq!(load_secret("cuecast-test").as_deref(), Some("b"));
        delete_secret("cuecast-test");
        assert!(load_secret("cuecast-test").is_none());
    }

    #[test]
    fn client_files() {
        assert!(parse_client(
            r#"{"installed":{"client_id":"x.apps.googleusercontent.com","client_secret":"s"}}"#
        )
        .is_ok());
        assert!(parse_client(r#"{"web":{"client_id":"x.apps.googleusercontent.com"}}"#).is_err());
        assert!(parse_client("{}").is_err() && parse_client("no").is_err());
    }
}
