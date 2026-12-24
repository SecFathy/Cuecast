//! What Cuecast's Google features share: the app's client file, signing in
//! through the browser, keeping sign-ins in the Keychain and resumable uploads.
//! Used by courses.rs (Google Drive) and youtube.rs (YouTube).

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use base64::Engine;
use reqwest::blocking::{Client, Response};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tauri::AppHandle;

use crate::capture::lock;

pub const CANCELLED: &str = "cancelled";
/// Upload piece size; Google requires a multiple of 256 KB.
const CHUNK: u64 = 4 * 1024 * 1024;

/// Turns a service's refusal (status, body) into a message for the user.
pub type Explain = fn(u16, &str) -> Fail;

/// Accounts whose sign-in Google no longer accepts.
static EXPIRED: Mutex<Vec<String>> = Mutex::new(Vec::new());
pub static DIR: OnceLock<PathBuf> = OnceLock::new();
/// Cancel flags of the videos being exported / uploaded now.
static JOBS: Mutex<Option<HashMap<String, Arc<AtomicBool>>>> = Mutex::new(None);
/// One upload at a time.
static UPLOADING: Mutex<()> = Mutex::new(());
/// The sign-in or folder choice waiting in the browser.
static PICKING: Mutex<Option<Arc<AtomicBool>>> = Mutex::new(None);
/// Access tokens by account, with the time they expire.
static ACCESS: Mutex<Option<HashMap<String, (String, Instant)>>> = Mutex::new(None);
/// Writes a file only this user can read, replacing it in one step.
pub fn write_private(path: &Path, text: &str) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let tmp = path.with_extension("json.tmp");
    let _ = std::fs::remove_file(&tmp);
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    f.write_all(text.as_bytes())?;
    // On disk before it replaces the old file, so a power cut can't leave it empty.
    f.sync_all()?;
    drop(f);
    std::fs::rename(&tmp, path)
}
pub fn random(n: usize) -> String {
    let mut b = vec![0u8; n];
    getrandom::fill(&mut b).expect("system randomness");
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b)
}

pub fn new_id() -> String {
    static N: AtomicU64 = AtomicU64::new(0);
    format!(
        "{}-{}",
        chrono::Local::now().timestamp_millis(),
        N.fetch_add(1, Ordering::SeqCst)
    )
}

/// A name without characters that files can't have.
pub fn file_name(name: &str) -> String {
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

// ---------------------------------------------------------------------------
// Google app credentials and sign-in storage
// ---------------------------------------------------------------------------

pub struct ClientInfo {
    id: String,
    secret: String,
}

pub fn built_in_client() -> Option<ClientInfo> {
    let id = option_env!("CUECAST_GOOGLE_CLIENT_ID").filter(|s| !s.is_empty())?;
    Some(ClientInfo {
        id: id.into(),
        secret: option_env!("CUECAST_GOOGLE_CLIENT_SECRET")
            .unwrap_or("")
            .into(),
    })
}

pub fn parse_client(text: &str) -> Result<ClientInfo, String> {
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

pub fn client() -> Result<ClientInfo, String> {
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
pub fn test_secret_file(account: &str) -> Option<PathBuf> {
    std::env::var("CUECAST_SELFTEST_DIR").ok()?;
    Some(
        DIR.get()?
            .join(format!("test-token-{}", file_name(account))),
    )
}

pub const KEYCHAIN: &str = "Cuecast Google Drive";

pub fn save_secret(account: &str, token: &str) -> Result<(), String> {
    #[cfg(debug_assertions)]
    if let Some(f) = test_secret_file(account) {
        return std::fs::write(f, token).map_err(|e| e.to_string());
    }
    security_framework::passwords::set_generic_password(KEYCHAIN, account, token.as_bytes())
        .map_err(|e| format!("Couldn’t save the sign-in in your Keychain: {e}"))
}

pub fn load_secret(account: &str) -> Option<String> {
    #[cfg(debug_assertions)]
    if let Some(f) = test_secret_file(account) {
        return std::fs::read_to_string(f).ok();
    }
    security_framework::passwords::get_generic_password(KEYCHAIN, account)
        .ok()
        .and_then(|b| String::from_utf8(b).ok())
}

pub fn delete_secret(account: &str) {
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
pub fn base(real: &str) -> String {
    #[cfg(debug_assertions)]
    if let Ok(b) = std::env::var("CUECAST_DEBUG_GOOGLE") {
        return b;
    }
    real.to_string()
}
pub fn auth_url() -> String {
    base("https://accounts.google.com") + "/o/oauth2/v2/auth"
}
pub fn token_url() -> String {
    base("https://oauth2.googleapis.com") + "/token"
}
pub fn revoke_url() -> String {
    base("https://oauth2.googleapis.com") + "/revoke"
}
pub fn api() -> String {
    base("https://www.googleapis.com")
}

pub fn http() -> Result<&'static Client, String> {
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

pub fn form(fields: &[(&str, &str)]) -> String {
    url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(fields)
        .finish()
}

pub fn post_form(url: &str, fields: &[(&str, &str)]) -> Result<Response, String> {
    http()?
        .post(url)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .timeout(Duration::from_secs(60))
        .body(form(fields))
        .send()
        .map_err(|_| OFFLINE.to_string())
}

pub const OFFLINE: &str = "Couldn’t reach Google. Check your internet connection and try again.";
pub const SIGN_IN_AGAIN: &str = "Your Google sign-in has expired. Sign in again.";

pub fn remember_access(account: &str, v: &Value) -> Option<String> {
    let t = v["access_token"].as_str()?.to_string();
    let secs = v["expires_in"].as_u64().unwrap_or(3600).saturating_sub(120);
    lock(&ACCESS).get_or_insert_with(HashMap::new).insert(
        account.into(),
        (t.clone(), Instant::now() + Duration::from_secs(secs)),
    );
    Some(t)
}

pub fn mark_expired(account: &str) {
    let mut e = lock(&EXPIRED);
    if !e.iter().any(|a| a == account) {
        e.push(account.into());
    }
}

pub enum Fail {
    /// Worth trying again (network, server busy).
    Temporary(String),
    /// The user has to sign in again.
    SignIn,
    Final(String),
}

pub fn access_token(account: &str, fresh: bool) -> Result<String, Fail> {
    if !fresh {
        if let Some((t, until)) = lock(&ACCESS).as_ref().and_then(|m| m.get(account)) {
            if Instant::now() < *until {
                return Ok(t.clone());
            }
        }
    }
    let c = client().map_err(Fail::Final)?;
    let refresh = load_secret(account).ok_or_else(|| {
        mark_expired(account);
        Fail::SignIn
    })?;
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
    if v["error"] == "invalid_grant" {
        mark_expired(account);
        return Err(Fail::SignIn);
    }
    Err(Fail::Final(
        "Google refused the sign-in. Check the Google client file.".into(),
    ))
}

pub fn plain(f: Fail) -> String {
    match f {
        Fail::Temporary(m) | Fail::Final(m) => m,
        Fail::SignIn => SIGN_IN_AGAIN.into(),
    }
}

pub fn get_json(url: &str, token: &str, explain: Explain) -> Result<Value, String> {
    let r = http()?
        .get(url)
        .bearer_auth(token)
        .timeout(Duration::from_secs(60))
        .send()
        .map_err(|_| OFFLINE.to_string())?;
    let status = r.status().as_u16();
    let body = r.text().map_err(|_| OFFLINE.to_string())?;
    if status != 200 {
        return Err(plain(explain(status, &body)));
    }
    serde_json::from_str(&body).map_err(|_| "Google’s answer couldn’t be read.".into())
}

/// Google ids are used in addresses: accept only their usual characters.
pub fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() < 200
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

pub fn open_browser(url: &str) -> Result<(), String> {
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
pub fn wait_for_redirect(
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
pub fn start_job(id: &str) -> Option<Arc<AtomicBool>> {
    let mut g = lock(&JOBS);
    let jobs = g.get_or_insert_with(HashMap::new);
    if jobs.contains_key(id) {
        return None;
    }
    let c = Arc::new(AtomicBool::new(false));
    jobs.insert(id.into(), c.clone());
    Some(c)
}

pub fn end_job(id: &str) {
    if let Some(j) = lock(&JOBS).as_mut() {
        j.remove(id);
    }
}

pub fn cancel_job(id: &str) -> bool {
    lock(&JOBS)
        .as_ref()
        .and_then(|j| j.get(id))
        .map(|c| c.store(true, Ordering::SeqCst))
        .is_some()
}

/// Answer to a piece of an upload.
pub enum Step {
    Done(Value),
    /// Google has this many bytes.
    At(u64),
    /// The upload address is no longer valid.
    Gone,
    SignIn,
    Fail(Fail),
}

/// A piece of the video that stops being sent when the upload is cancelled.
struct Piece {
    data: std::io::Cursor<Vec<u8>>,
    stop: Arc<AtomicBool>,
    /// Set once all of it was handed over, so Google may have received it.
    whole: Arc<AtomicBool>,
}

impl Read for Piece {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.stop.load(Ordering::SeqCst) {
            return Err(std::io::Error::other(CANCELLED));
        }
        let n = self.data.read(buf)?;
        if self.data.position() >= self.data.get_ref().len() as u64 {
            self.whole.store(true, Ordering::SeqCst);
        }
        Ok(n)
    }
}

/// Sends `body` (a piece, or nothing to ask how far the upload got). Cancelling
/// doesn't wait for a connection that no longer answers. Also returns whether
/// Google may have received all of `body`.
fn put(
    session: &str,
    token: &str,
    range: String,
    body: Vec<u8>,
    explain: Explain,
    cancel: &AtomicBool,
) -> (Step, bool) {
    let (tx, rx) = std::sync::mpsc::channel();
    let stop = Arc::new(AtomicBool::new(false));
    let whole = Arc::new(AtomicBool::new(false));
    let (session, token) = (session.to_string(), token.to_string());
    let piece = Piece {
        data: std::io::Cursor::new(body),
        stop: stop.clone(),
        whole: whole.clone(),
    };
    std::thread::spawn(move || {
        let _ = tx.send(put_now(&session, &token, range, piece, explain));
    });
    let step = wait_for_answer(&rx, &stop, cancel);
    (step, whole.load(Ordering::SeqCst))
}

fn wait_for_answer(
    rx: &std::sync::mpsc::Receiver<Step>,
    stop: &AtomicBool,
    cancel: &AtomicBool,
) -> Step {
    let mut cancelled: Option<Instant> = None;
    loop {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(step) => return step,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                return Step::Fail(Fail::Temporary(OFFLINE.into()))
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
        }
        if cancel.load(Ordering::SeqCst) {
            stop.store(true, Ordering::SeqCst);
            // A moment for an answer that is already on its way.
            if cancelled.get_or_insert_with(Instant::now).elapsed() > Duration::from_secs(3) {
                return Step::Fail(Fail::Final(CANCELLED.into()));
            }
        }
    }
}

fn put_now(session: &str, token: &str, range: String, piece: Piece, explain: Explain) -> Step {
    let client = match http() {
        Ok(c) => c,
        Err(e) => return Step::Fail(Fail::Final(e)),
    };
    let length = piece.data.get_ref().len() as u64;
    let sent = client
        .put(session)
        .bearer_auth(token)
        .header("Content-Range", range)
        .body(reqwest::blocking::Body::sized(piece, length))
        .send();
    let Ok(r) = sent else {
        return Step::Fail(Fail::Temporary(OFFLINE.into()));
    };
    match r.status().as_u16() {
        200 | 201 => match r
            .json::<Value>()
            .ok()
            .filter(|v| v["id"].as_str().is_some_and(valid_id))
        {
            Some(v) => Step::Done(v),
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
        s => Step::Fail(explain(s, &r.text().unwrap_or_default())),
    }
}

/// Waits before another attempt; false when cancelled.
pub fn pause(attempt: u32, cancel: &AtomicBool) -> bool {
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

/// Only one browser request waits at a time.
pub fn start_picking() -> Arc<AtomicBool> {
    let cancel = Arc::new(AtomicBool::new(false));
    if let Some(old) = lock(&PICKING).replace(cancel.clone()) {
        old.store(true, Ordering::SeqCst);
    }
    cancel
}

/// Whether any video is being exported or uploaded.
#[cfg(debug_assertions)]
pub fn busy() -> bool {
    lock(&JOBS).as_ref().is_some_and(|j| !j.is_empty())
}

/// Waits until no other video is being uploaded; None when cancelled.
pub fn upload_turn(cancel: &AtomicBool) -> Option<MutexGuard<'static, ()>> {
    loop {
        if cancel.load(Ordering::SeqCst) {
            return None;
        }
        match UPLOADING.try_lock() {
            Ok(g) => return Some(g),
            Err(std::sync::TryLockError::Poisoned(p)) => return Some(p.into_inner()),
            Err(_) => std::thread::sleep(Duration::from_millis(250)),
        }
    }
}

pub fn stop_picking() {
    if let Some(c) = lock(&PICKING).take() {
        c.store(true, Ordering::SeqCst);
    }
}

pub fn is_expired(account: &str) -> bool {
    lock(&EXPIRED).iter().any(|a| a == account)
}

/// Checks a Google client file and keeps a copy of it.
pub fn import_client(path: &str) -> Result<(), String> {
    let meta = std::fs::metadata(path).map_err(|_| "That file can’t be opened.")?;
    if meta.len() > 100_000 {
        return Err("That isn’t a Google client file.".into());
    }
    let text = std::fs::read_to_string(path).map_err(|_| "That file can’t be opened.")?;
    parse_client(&text)?;
    write_private(
        &DIR.get().ok_or("not ready")?.join("google-client.json"),
        &text,
    )
    .map_err(|e| e.to_string())?;
    *lock(&ACCESS) = None;
    Ok(())
}

/// What Google answered to a sign-in.
pub struct SignIn {
    pub token: String,
    /// The folder selected in the browser, when one was asked for.
    pub picked: Option<String>,
    answer: Value,
}

/// Signs in through the browser. `extra` adds parameters to the request.
pub fn sign_in(
    app: &AppHandle,
    scopes: &[&str],
    account_hint: &str,
    extra: &[(&str, &str)],
    others: &[String],
    cancel: &AtomicBool,
) -> Result<SignIn, String> {
    let c = client()?;
    // "openid" only adds Google's id for the account, to know which sign-ins share one.
    let scopes: Vec<&str> = scopes.iter().copied().chain(["openid"]).collect();
    let listener = TcpListener::bind("127.0.0.1:0")
        .map_err(|e| format!("Couldn’t wait for the browser: {e}"))?;
    let redirect = format!(
        "http://127.0.0.1:{}",
        listener.local_addr().map_err(|e| e.to_string())?.port()
    );
    let (state, verifier) = (random(24), random(48));
    let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(Sha256::digest(verifier.as_bytes()));
    let scope = scopes.join(" ");
    let mut q = vec![
        ("client_id", c.id.as_str()),
        ("redirect_uri", redirect.as_str()),
        ("response_type", "code"),
        ("scope", scope.as_str()),
        ("access_type", "offline"),
        ("state", state.as_str()),
        ("code_challenge", challenge.as_str()),
        ("code_challenge_method", "S256"),
    ];
    q.extend_from_slice(extra);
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
        return Err(
            "Google didn’t accept the sign-in. Check the Google client file, then try again."
                .into(),
        );
    }
    if v["scope"].as_str().is_some_and(|got| {
        scopes
            .iter()
            .filter(|want| **want != "openid")
            .any(|want| !got.split(' ').any(|x| x == *want))
    }) {
        // Not kept, so give the permission back unless another sign-in needs it.
        discard(&v, others);
        return Err("Some permissions weren’t allowed. Sign in again and allow everything Cuecast asks for.".into());
    }
    let picked = answer
        .get("picked_file_ids")
        .and_then(|s| s.split(',').next())
        .map(|s| s.trim().to_string())
        .filter(|s| valid_id(s));
    Ok(SignIn {
        token,
        picked,
        answer: v,
    })
}

/// Keeps a sign-in, under the name `account`.
pub fn remember(account: &str, s: &SignIn) -> Result<(), String> {
    if let Some(refresh) = s.answer["refresh_token"].as_str() {
        save_secret(account, refresh)?;
    } else if load_secret(account).is_none() {
        return Err("Google didn’t allow Cuecast to stay signed in. Please try again.".into());
    }
    remember_access(account, &s.answer);
    lock(&EXPIRED).retain(|a| a != account);
    if let Some(sub) = google_id(&s.answer) {
        let mut ids = load_ids();
        ids.insert(account.to_string(), sub);
        save_ids(&ids);
    }
    Ok(())
}

/// Google's id for the account a sign-in belongs to, from its id_token.
fn google_id(answer: &Value) -> Option<String> {
    let payload = answer["id_token"].as_str()?.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload.trim_end_matches('='))
        .ok()?;
    let v: Value = serde_json::from_slice(&bytes).ok()?;
    v["sub"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(String::from)
}

/// Which Google account each kept sign-in belongs to (sign-ins from before this
/// was recorded aren't listed).
fn ids_path() -> Option<PathBuf> {
    DIR.get().map(|d| d.join("google-accounts.json"))
}
fn load_ids() -> HashMap<String, String> {
    ids_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}
fn save_ids(ids: &HashMap<String, String>) {
    if let (Some(p), Ok(text)) = (ids_path(), serde_json::to_string(ids)) {
        let _ = write_private(&p, &text);
    }
}

/// Whether withdrawing the permission of Google account `id` could end one of
/// the `others` sign-ins: it ends everything that account allowed Cuecast.
fn shared(id: Option<&str>, others: &[String]) -> bool {
    if others.is_empty() {
        return false;
    }
    let Some(id) = id else {
        return true;
    };
    let ids = load_ids();
    // A sign-in whose account isn't known might be the same one.
    others.iter().any(|o| ids.get(o).is_none_or(|x| x == id))
}

/// Gives back the permission of a sign-in that isn't kept, unless another sign-in needs it.
pub fn discard(answer: &Value, others: &[String]) {
    if let Some(t) = answer["refresh_token"].as_str() {
        if !shared(google_id(answer).as_deref(), others) {
            if let Err(e) = post_form(&revoke_url(), &[("token", t)]) {
                log::warn!("google: couldn't give back an unused sign-in: {e}");
            }
        }
    }
}

/// The token answer of a sign-in, for `discard`.
impl SignIn {
    pub fn answer(&self) -> &Value {
        &self.answer
    }
}

/// Forgets a sign-in. Google withdraws the permission too, unless one of the
/// `others` sign-ins may belong to the same Google account: withdrawing ends
/// everything that account allowed Cuecast, Drive and YouTube alike.
pub fn forget(account: &str, others: &[String]) {
    let mut ids = load_ids();
    let id = ids.remove(account);
    let revoke = !shared(id.as_deref(), others);
    if let Some(t) = load_secret(account).filter(|_| revoke) {
        if let Err(e) = post_form(&revoke_url(), &[("token", &t)]) {
            log::warn!("google sign-out: {e}");
        }
    }
    save_ids(&ids);
    delete_secret(account);
    if let Some(m) = lock(&ACCESS).as_mut() {
        m.remove(account);
    }
    lock(&EXPIRED).retain(|a| a != account);
}

/// Upload addresses must be Google's before the sign-in is sent to them.
fn trusted_session(url: &str) -> bool {
    if cfg!(debug_assertions) {
        return true; // test runs use a stand-in server
    }
    url::Url::parse(url).is_ok_and(|u| {
        u.scheme() == "https"
            && u.host_str()
                .is_some_and(|h| h == "googleapis.com" || h.ends_with(".googleapis.com"))
    })
}

/// Starts an upload: gives the address the video is sent to.
pub fn new_session(
    url: &str,
    token: &str,
    meta: &Value,
    total: u64,
    explain: Explain,
) -> Result<String, Step> {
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
        200 => match r
            .headers()
            .get("Location")
            .and_then(|h| h.to_str().ok())
            .map(String::from)
        {
            Some(u) if trusted_session(&u) => Ok(u),
            Some(_) => Err(Step::Fail(Fail::Final(
                "Google sent an unexpected upload address, so Cuecast stopped.".into(),
            ))),
            None => Err(Step::Fail(Fail::Temporary(
                "Google’s answer couldn’t be read.".into(),
            ))),
        },
        401 => {
            // A deleted channel answers 401 too; that's not an expired sign-in.
            let body = r.text().unwrap_or_default();
            if body.contains("youtubeSignupRequired") {
                Err(Step::Fail(explain(401, &body)))
            } else {
                Err(Step::SignIn)
            }
        }
        s => Err(Step::Fail(explain(s, &r.text().unwrap_or_default()))),
    }
}

/// One video to upload.
pub struct Upload<'a> {
    pub file: &'a Path,
    pub account: &'a str,
    /// Address for starting the upload, and the video's details.
    pub url: &'a str,
    pub meta: &'a Value,
    /// An earlier, interrupted upload of the same file (or empty).
    pub session: String,
    /// Keeps the address of the upload, so it can continue later.
    pub remember: &'a dyn Fn(&str),
    pub progress: &'a dyn Fn(f64),
    pub explain: Explain,
    pub sign_in_again: &'a str,
}

/// Cancelled after the last piece went out: the video may be there all the same.
/// Retry asks Google first, so it doesn't make a second copy.
const MAYBE_UPLOADED: &str = "Cancelled, but Google may already have the whole video. Press Retry to check, or look in YouTube Studio or the Drive folder.";

fn cancelled(sent_final: bool) -> String {
    if sent_final {
        MAYBE_UPLOADED
    } else {
        CANCELLED
    }
    .into()
}

/// Uploads a video; continues where an earlier try stopped. Returns Google's description of it.
pub fn upload(u: Upload, cancel: &AtomicBool) -> Result<Value, String> {
    let mut file = std::fs::File::open(u.file)
        .map_err(|_| "The exported video no longer exists. Press Retry to export it again.")?;
    let total = file.metadata().map_err(|e| e.to_string())?.len();
    if total == 0 {
        return Err("The exported video is empty.".into());
    }
    // " final" marks a session whose last piece was sent without a clear answer.
    let (mut session, mut sent_final) = match u.session.strip_suffix(" final") {
        Some(s) => (s.to_string(), true),
        None => (u.session, false),
    };
    if !session.is_empty() && !trusted_session(&session) {
        session.clear();
    }
    let mut token: Option<String> = None;
    let mut offset: Option<u64> = None; // unknown until Google says
                                        // The most Google has confirmed: only going past it counts as progress, so
                                        // failures that keep asking "how much arrived?" still run out of attempts.
    let mut best: u64 = 0;
    let (mut attempt, mut renewed, mut restarts) = (0u32, false, 0u32);
    loop {
        // Whether this step sends the last piece: Google's own answer to it is clear.
        let mut last_piece = false;
        if cancel.load(Ordering::SeqCst) {
            return Err(cancelled(sent_final));
        }
        let step = match token.clone() {
            None => match access_token(u.account, renewed) {
                Ok(t) => {
                    token = Some(t);
                    continue;
                }
                Err(f) => Step::Fail(f),
            },
            Some(tok) if session.is_empty() => {
                match new_session(u.url, &tok, u.meta, total, u.explain) {
                    Ok(s) => {
                        (u.remember)(&s);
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
                    last_piece = at + len == total;
                    if last_piece && !sent_final {
                        sent_final = true;
                        (u.remember)(&format!("{session} final"));
                    }
                    let mut buf = vec![0u8; len as usize];
                    file.seek(SeekFrom::Start(at))
                        .and_then(|_| file.read_exact(&mut buf))
                        .map_err(|e| format!("Couldn’t read the exported video: {e}"))?;
                    let (step, whole) = put(
                        &session,
                        &tok,
                        format!("bytes {at}-{}/{total}", at + len - 1),
                        buf,
                        u.explain,
                        cancel,
                    );
                    if last_piece && !whole {
                        // Not all of it left this Mac, so Google can't have the video.
                        sent_final = false;
                        (u.remember)(&session);
                    }
                    step
                }
                _ => {
                    put(
                        &session,
                        &tok,
                        format!("bytes */{total}"),
                        Vec::new(),
                        u.explain,
                        cancel,
                    )
                    .0
                }
            },
        };
        match step {
            Step::Done(id) => return Ok(id),
            Step::At(n) => {
                if sent_final && n < total {
                    // Google says the last piece didn't arrive.
                    sent_final = false;
                    (u.remember)(&session);
                }
                let moved = n > best;
                best = best.max(n);
                offset = Some(n);
                renewed = false;
                (u.progress)(n as f64 / total as f64);
                if moved {
                    attempt = 0;
                } else {
                    attempt += 1;
                    if attempt > 7 {
                        return Err("The upload isn’t moving forward. Try again later.".into());
                    }
                    if !pause(attempt, cancel) {
                        return Err(cancelled(sent_final));
                    }
                }
            }
            Step::SignIn => {
                if renewed {
                    mark_expired(u.account);
                    return Err(u.sign_in_again.into());
                }
                renewed = true;
                token = None;
            }
            Step::Gone => {
                if sent_final && !last_piece {
                    // The last piece went out and no answer came back, so Google may
                    // have the whole video; starting over could make a second copy.
                    return Err("Google may already have this video, but Cuecast couldn’t confirm it. Check YouTube Studio or the Drive folder. If it isn’t there, remove it from the list and upload it again.".into());
                }
                restarts += 1;
                if restarts > 2 {
                    return Err("Google stopped the upload. Try again later.".into());
                }
                session.clear();
                offset = None;
                best = 0;
                sent_final = false;
                (u.remember)("");
            }
            Step::Fail(Fail::SignIn) => return Err(u.sign_in_again.into()),
            Step::Fail(Fail::Final(m)) if m == CANCELLED => return Err(cancelled(sent_final)),
            Step::Fail(Fail::Final(m)) => return Err(m),
            Step::Fail(Fail::Temporary(m)) => {
                attempt += 1;
                if attempt > 7 {
                    return Err(m); // about two minutes without success
                }
                if !pause(attempt, cancel) {
                    return Err(cancelled(sent_final));
                }
                offset = None; // ask how much arrived
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn google_ids() {
        use base64::Engine;
        use serde_json::json;
        let b64 = |v: Value| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(v.to_string());
        let tok = format!(
            "{}.{}.sig",
            b64(json!({"alg": "RS256"})),
            b64(json!({"sub": "1234"}))
        );
        assert_eq!(
            google_id(&json!({ "id_token": tok })).as_deref(),
            Some("1234")
        );
        assert_eq!(google_id(&json!({})), None);
        assert_eq!(google_id(&json!({ "id_token": "garbage" })), None);
        // With nobody else signed in, nothing is shared; an unknown account might be anyone.
        assert!(!shared(Some("1234"), &[]));
        assert!(!shared(None, &[]));
        assert!(shared(None, &["someone".to_string()]));
    }

    /// Cancels an upload to a server that takes `take` bytes of the only piece and
    /// then stays silent. Returns the error and what was remembered last.
    fn cancel_upload(name: &str, size: usize, take: usize) -> (String, String) {
        use serde_json::json;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let session = format!("http://{}/s", listener.local_addr().unwrap());
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel2 = cancel.clone();
        let (done, wait) = std::sync::mpsc::channel::<()>();
        let server = std::thread::spawn(move || {
            let mut streams = Vec::new();
            // First "how much arrived?" (nothing), then the piece.
            for ask in [true, false] {
                let (mut c, _) = listener.accept().unwrap();
                let (mut got, mut b) = (Vec::new(), [0u8; 4096]);
                let body = loop {
                    let n = c.read(&mut b).unwrap();
                    got.extend_from_slice(&b[..n]);
                    if let Some(h) = got.windows(4).position(|w| w == b"\r\n\r\n") {
                        break got.len() - h - 4;
                    }
                };
                if ask {
                    c.write_all(
                        b"HTTP/1.1 308 x\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .unwrap();
                    continue;
                }
                let mut left = take.saturating_sub(body);
                while left > 0 {
                    left = left.saturating_sub(c.read(&mut b).unwrap());
                }
                cancel2.store(true, Ordering::SeqCst);
                streams.push(c);
            }
            let _ = wait.recv();
        });
        let file = std::env::temp_dir().join(format!("cuecast-{name}-{}", std::process::id()));
        std::fs::write(&file, vec![7u8; size]).unwrap();
        remember_access(name, &json!({ "access_token": "T" }));
        let kept = Mutex::new(session.clone());
        let r = upload(
            Upload {
                file: &file,
                account: name,
                url: "",
                meta: &json!({}),
                session,
                remember: &|s| *lock(&kept) = s.into(),
                progress: &|_| {},
                explain: |_, _| Fail::Final("refused".into()),
                sign_in_again: "",
            },
            &cancel,
        );
        drop(done);
        server.join().unwrap();
        let _ = std::fs::remove_file(&file);
        let kept = lock(&kept).clone();
        (r.unwrap_err(), kept)
    }

    #[test]
    fn cancelling_after_the_last_piece_says_it_may_have_arrived() {
        let (error, kept) = cancel_upload("cancel-whole", 100_000, 100_000);
        assert_eq!(error, MAYBE_UPLOADED);
        assert!(kept.ends_with(" final"), "{kept}");
    }

    #[test]
    fn cancelling_during_the_last_piece_is_a_plain_cancel() {
        let (error, kept) = cancel_upload("cancel-part", CHUNK as usize, 4096);
        assert_eq!(error, CANCELLED);
        assert!(kept.ends_with("/s"), "{kept}");
    }

    #[test]
    fn ids() {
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
