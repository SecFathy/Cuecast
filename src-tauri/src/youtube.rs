//! Publishing a recording straight to YouTube: it is exported to a private
//! working file, uploaded to the chosen channel with its title and description,
//! and the working file is removed.
//!
//! Google signs in one channel at a time (its sign-in page asks which one), so
//! every channel the user adds is its own sign-in.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tauri::{AppHandle, Emitter};

use crate::capture::lock;
use crate::google::*;

const SCOPES: [&str; 2] = [
    "https://www.googleapis.com/auth/youtube.upload",
    "https://www.googleapis.com/auth/youtube.readonly",
];
const SIGN_IN_AGAIN: &str =
    "YouTube’s sign-in for this channel has expired. Sign in again, then press Retry.";
const PRIVACY: [&str; 3] = ["private", "unlisted", "public"];

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default)]
struct Channel {
    id: String,
    title: String,
    handle: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default)]
struct Video {
    id: String,
    /// The recording and how it is exported.
    source: String,
    preset: String,
    hevc: bool,
    mic_volume: Option<f64>,
    system_volume: Option<f64>,
    channel: String,
    title: String,
    description: String,
    /// "private" | "unlisted" | "public". Once uploaded, what YouTube made of it.
    privacy: String,
    made_for_kids: bool,
    /// The working file is complete.
    exported: bool,
    size: u64,
    /// "exporting" | "waiting" | "uploading" | "done" | "failed"
    status: String,
    error: String,
    session: String,
    youtube_id: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default)]
struct Store {
    channels: Vec<Channel>,
    videos: Vec<Video>,
}

static STORE: Mutex<Option<Store>> = Mutex::new(None);

/// Name a channel's sign-in is kept under.
fn key(channel: &str) -> String {
    format!("youtube:{channel}")
}

/// Working files, kept only until the upload is finished.
fn work_dir() -> Option<PathBuf> {
    DIR.get().map(|d| d.join("youtube"))
}
fn work_file(id: &str) -> Option<PathBuf> {
    work_dir().map(|d| d.join(format!("{id}.mp4")))
}
fn remove_work(id: &str) {
    if let Some(f) = work_file(id) {
        let _ = std::fs::remove_file(f);
    }
}

pub fn init(dir: &Path) {
    let _ = DIR.set(dir.to_path_buf());
    let path = dir.join("youtube.json");
    let mut readable = true;
    let mut store = match std::fs::read_to_string(&path) {
        Ok(t) => serde_json::from_str::<Store>(&t).unwrap_or_else(|e| {
            log::error!("youtube.json: {e}");
            let _ = std::fs::rename(
                &path,
                dir.join(format!("youtube-unreadable-{}.json", new_id())),
            );
            readable = false;
            Store::default()
        }),
        Err(_) => Store::default(),
    };
    for v in &mut store.videos {
        if ["exporting", "waiting", "uploading"].contains(&v.status.as_str()) {
            v.status = "failed".into();
            v.error = "Cuecast was closed before this finished. Press Retry to continue.".into();
        }
    }
    // Working files nothing needs any more.
    if let Some(rd) = work_dir()
        .filter(|_| readable)
        .and_then(|d| std::fs::read_dir(d).ok())
    {
        for e in rd.flatten() {
            let p = e.path();
            if !store
                .videos
                .iter()
                .any(|v| v.exported && v.status != "done" && work_file(&v.id).as_ref() == Some(&p))
            {
                let _ = std::fs::remove_file(p);
            }
        }
    }
    *lock(&STORE) = Some(store);
}

/// Whether a video is being prepared or uploaded right now.
pub fn uploading() -> bool {
    with_store(|s| {
        s.videos
            .iter()
            .any(|v| ["exporting", "waiting", "uploading"].contains(&v.status.as_str()))
    })
}

fn with_store<R>(f: impl FnOnce(&mut Store) -> R) -> R {
    f(lock(&STORE).get_or_insert_with(Store::default))
}

/// The Keychain names of the YouTube sign-ins.
pub fn sign_ins() -> Vec<String> {
    with_store(|s| s.channels.iter().map(|c| key(&c.id)).collect())
}

/// Tells the window to show channels and uploads again.
pub fn changed(app: &AppHandle) {
    let _ = app.emit_to("main", "youtube-changed", youtube_state());
}

fn change<R>(app: &AppHandle, f: impl FnOnce(&mut Store) -> R) -> R {
    let r = {
        let mut guard = lock(&STORE);
        let store = guard.get_or_insert_with(Store::default);
        let r = f(store);
        if let (Some(dir), Ok(text)) = (DIR.get(), serde_json::to_string_pretty(store)) {
            if let Err(e) = write_private(&dir.join("youtube.json"), &text) {
                log::error!("saving YouTube uploads: {e}");
            }
        }
        r
    };
    changed(app);
    r
}

fn update(app: &AppHandle, id: &str, f: impl FnOnce(&mut Video)) {
    change(app, |s| {
        if let Some(v) = s.videos.iter_mut().find(|v| v.id == id) {
            f(v);
        }
    });
}

/// What a failed YouTube request means.
fn explain(status: u16, body: &str) -> Fail {
    let v: Value = serde_json::from_str(body).unwrap_or_default();
    let reason = v["error"]["errors"][0]["reason"]
        .as_str()
        .unwrap_or("")
        .to_string();
    log::warn!("youtube: {status} {reason}");
    let m = match (status, reason.as_str()) {
        (_, "rateLimitExceeded" | "userRateLimitExceeded") | (408 | 429, _) | (500.., _) => {
            return Fail::Temporary("YouTube is busy. Try again in a moment.".into());
        }
        (_, "uploadLimitExceeded") => "This channel has reached YouTube’s upload limit for now. Try again tomorrow.",
        (_, "quotaExceeded" | "dailyLimitExceeded") => {
            "Your Google client has reached YouTube’s daily limit. It resets at midnight Pacific Time."
        }
        (_, "accessNotConfigured") => {
            "The YouTube Data API isn’t turned on for your Google client. Enable it in Google Cloud, then retry."
        }
        (_, "youtubeSignupRequired") => NO_CHANNEL,
        (_, "invalidTitle") => "YouTube didn’t accept the title.",
        (_, "invalidDescription") => "YouTube didn’t accept the description.",
        (401, _) => return Fail::SignIn,
        (403, _) => "YouTube doesn’t allow this channel to upload. Check the channel in YouTube Studio.",
        _ => return Fail::Final(format!("YouTube refused the request (error {status}).")),
    };
    Fail::Final(m.into())
}

const NO_CHANNEL: &str =
    "This Google account has no YouTube channel. Create one on YouTube, then try again.";

/// Signs in to one channel; Google's page asks which.
fn add_channel(app: &AppHandle, cancel: &AtomicBool) -> Result<String, String> {
    let others: Vec<String> = sign_ins()
        .into_iter()
        .chain(crate::courses::sign_ins())
        .collect();
    let signed = sign_in(
        app,
        &SCOPES,
        "",
        &[("prompt", "select_account consent")],
        &others,
        cancel,
    )?;
    let list = get_json(
        &format!("{}/youtube/v3/channels?part=snippet&mine=true", api()),
        &signed.token,
        explain,
    )?;
    let c = &list["items"][0];
    let Some(id) = c["id"].as_str().filter(|i| valid_id(i)).map(String::from) else {
        // Not kept: give the permission back unless another sign-in needs it.
        discard(signed.answer(), &others);
        return Err(NO_CHANNEL.into());
    };
    let text = |k: &str| c["snippet"][k].as_str().unwrap_or("").to_string();
    let channel = Channel {
        id: id.clone(),
        title: text("title"),
        handle: text("customUrl"),
    };
    remember(&key(&id), &signed)?;
    change(app, |s| match s.channels.iter_mut().find(|c| c.id == id) {
        Some(c) => *c = channel,
        None => s.channels.push(channel),
    });
    Ok(id)
}

/// YouTube's own limits, checked before a long export.
fn check_details(title: &str, description: &str) -> Result<(), String> {
    if title.is_empty() {
        return Err("Enter a title.".into());
    }
    if title.chars().count() > 100 {
        return Err("The title is too long. YouTube allows 100 characters.".into());
    }
    // YouTube counts the description in bytes: Arabic letters take two, emoji four.
    if description.len() > 5000 {
        return Err("The description is too long for YouTube. Make it shorter (letters other than English count double).".into());
    }
    if title.contains(['<', '>']) || description.contains(['<', '>']) {
        return Err("YouTube doesn’t allow < or > in the title or description.".into());
    }
    Ok(())
}

fn fail(app: &AppHandle, id: &str, e: &str) {
    end_job(id);
    if e != CANCELLED {
        log::warn!("youtube {id}: {e}");
    }
    update(app, id, |v| {
        v.status = "failed".into();
        v.error = if e == CANCELLED {
            "Cancelled.".into()
        } else {
            e.into()
        };
    });
    // Removed from the list while it was running.
    if with_store(|s| !s.videos.iter().any(|v| v.id == id)) {
        remove_work(id);
    }
}

fn progress(app: &AppHandle, id: &str, f: f64) {
    let _ = app.emit_to(
        "main",
        "youtube-progress",
        json!({ "id": id, "progress": f }),
    );
}

/// Exports the video (unless that's done already), then uploads it.
fn run(app: &AppHandle, id: &str) -> Result<(), String> {
    let v = with_store(|s| s.videos.iter().find(|v| v.id == id).cloned())
        .ok_or("That video is no longer listed.")?;
    let file = work_file(id).ok_or("not ready")?;
    let cancel = start_job(id).ok_or("This video is already being uploaded.")?;
    let (a, i) = (app.clone(), id.to_string());
    if v.exported && file.is_file() {
        spawn_upload(a, i, cancel);
        return Ok(());
    }
    let _ = std::fs::remove_file(&file);
    update(app, id, |v| {
        v.status = "exporting".into();
        v.error.clear();
        v.session.clear();
        v.exported = false;
    });
    let args = crate::ExportArgs {
        path: v.source,
        preset: v.preset,
        hevc: v.hevc,
        mic_volume: v.mic_volume,
        system_volume: v.system_volume,
        dest: file.to_string_lossy().to_string(),
    };
    let (pa, pi, done_cancel) = (app.clone(), i.clone(), cancel.clone());
    let hook = crate::ExportHook {
        progress: Box::new(move |f| progress(&pa, &pi, f)),
        done: Box::new(move |r| match r {
            Ok(()) => {
                let size = std::fs::metadata(&file).map(|m| m.len()).unwrap_or(0);
                update(&a, &i, |v| {
                    v.exported = true;
                    v.size = size;
                });
                spawn_upload(a, i, done_cancel);
            }
            Err(e) => fail(&a, &i, &e),
        }),
    };
    // An expired sign-in is found before the export, not after it. Only a sign-in
    // problem stops it here: offline, the upload retries later as usual.
    let (app2, id2, account) = (app.clone(), id.to_string(), key(&v.channel));
    std::thread::spawn(move || {
        if let Err(Fail::SignIn) = access_token(&account, false) {
            mark_expired(&account);
            return fail(&app2, &id2, SIGN_IN_AGAIN);
        }
        if let Err(e) = crate::start_export(app2.clone(), args, cancel, Some(hook)) {
            fail(&app2, &id2, &e);
        }
    });
    Ok(())
}

fn spawn_upload(app: AppHandle, id: String, cancel: Arc<AtomicBool>) {
    update(&app, &id, |v| {
        v.status = "waiting".into();
        v.error.clear();
    });
    std::thread::spawn(move || {
        let Some(_turn) = upload_turn(&cancel) else {
            return fail(&app, &id, CANCELLED);
        };
        update(&app, &id, |v| v.status = "uploading".into());
        let video = match upload_video(&app, &id, &cancel) {
            Ok(v) => v,
            Err(e) => return fail(&app, &id, &e),
        };
        end_job(&id);
        remove_work(&id);
        log::info!("youtube {id}: uploaded");
        let (mut title, mut asked, mut got) = (String::new(), String::new(), String::new());
        update(&app, &id, |v| {
            v.status = "done".into();
            v.error.clear();
            v.session.clear();
            v.exported = false;
            v.youtube_id = video["id"].as_str().unwrap_or_default().into();
            asked = v.privacy.clone();
            if let Some(p) = video["status"]["privacyStatus"]
                .as_str()
                .filter(|p| PRIVACY.contains(p))
            {
                v.privacy = p.into();
            }
            got = v.privacy.clone();
            title = v.title.clone();
        });
        let _ = app.emit_to(
            "main",
            "youtube-uploaded",
            json!({ "title": title, "asked": asked, "privacy": got }),
        );
    });
}

fn upload_video(app: &AppHandle, id: &str, cancel: &AtomicBool) -> Result<Value, String> {
    let v = with_store(|s| s.videos.iter().find(|v| v.id == id).cloned()).ok_or(CANCELLED)?;
    let file = work_file(id).ok_or("not ready")?;
    let size = std::fs::metadata(&file).map(|m| m.len()).unwrap_or(0);
    upload(
        Upload {
            file: &file,
            account: &key(&v.channel),
            url: &format!(
                "{}/upload/youtube/v3/videos?uploadType=resumable&part=snippet,status",
                api()
            ),
            // Privacy is always sent: YouTube would publish the video otherwise.
            meta: &json!({
                "snippet": { "title": v.title, "description": v.description },
                "status": { "privacyStatus": v.privacy, "selfDeclaredMadeForKids": v.made_for_kids },
            }),
            session: if v.size == size {
                v.session.clone()
            } else {
                String::new()
            },
            remember: &|session| {
                update(app, id, |v| {
                    v.session = session.into();
                    v.size = size;
                })
            },
            progress: &|f| progress(app, id, f),
            explain,
            sign_in_again: SIGN_IN_AGAIN,
        },
        cancel,
    )
}

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

#[tauri::command]
pub fn youtube_state() -> Value {
    let store = with_store(|s| s.clone());
    let name = |id: &str| {
        store
            .channels
            .iter()
            .find(|c| c.id == id)
            .map(|c| c.title.clone())
            .unwrap_or_default()
    };
    json!({
        "configured": client().is_ok(),
        "channels": store.channels.iter().map(|c| json!({
            "id": c.id, "title": c.title, "handle": c.handle, "expired": is_expired(&key(&c.id)),
        })).collect::<Vec<_>>(),
        // Upload addresses and local paths stay in the backend.
        "videos": store.videos.iter().map(|v| json!({
            "id": v.id, "title": v.title, "channel": name(&v.channel), "privacy": v.privacy,
            "size": v.size, "status": v.status, "error": v.error,
        })).collect::<Vec<_>>(),
    })
}

/// Signs in to a channel in the browser. Returns the channel's id.
#[tauri::command]
pub async fn youtube_add_channel(app: AppHandle) -> Result<String, String> {
    let cancel = start_picking();
    tauri::async_runtime::spawn_blocking(move || add_channel(&app, &cancel))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn youtube_remove_channel(app: AppHandle, id: String) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        for v in with_store(|s| {
            s.videos
                .iter()
                .filter(|v| v.channel == id)
                .map(|v| v.id.clone())
                .collect::<Vec<_>>()
        }) {
            cancel_job(&v);
        }
        let others: Vec<String> = sign_ins()
            .into_iter()
            .filter(|k| *k != key(&id))
            .chain(crate::courses::sign_ins())
            .collect();
        forget(&key(&id), &others);
        change(&app, |s| s.channels.retain(|c| c.id != id));
    })
    .await
    .map_err(|e| e.to_string())
}

#[derive(Deserialize)]
pub struct NewVideo {
    path: String,
    preset: String,
    #[serde(default)]
    hevc: bool,
    mic_volume: Option<f64>,
    system_volume: Option<f64>,
    channel: String,
    title: String,
    description: String,
    privacy: String,
    made_for_kids: bool,
}

/// Exports a recording and uploads it to a channel.
#[tauri::command]
pub fn youtube_publish(app: AppHandle, args: NewVideo) -> Result<(), String> {
    let (title, description) = (
        args.title.trim().to_string(),
        args.description.trim().to_string(),
    );
    check_details(&title, &description)?;
    if !PRIVACY.contains(&args.privacy.as_str()) {
        return Err("Choose who can watch the video.".into());
    }
    if !with_store(|s| s.channels.iter().any(|c| c.id == args.channel)) {
        return Err("Choose a YouTube channel.".into());
    }
    let source = crate::recording_path(&app, &args.path)?;
    let id = new_id();
    change(&app, |s| {
        s.videos.insert(
            0,
            Video {
                id: id.clone(),
                source: source.to_string_lossy().to_string(),
                preset: args.preset,
                hevc: args.hevc,
                mic_volume: args.mic_volume,
                system_volume: args.system_volume,
                channel: args.channel,
                title,
                description,
                privacy: args.privacy,
                made_for_kids: args.made_for_kids,
                status: "exporting".into(),
                ..Default::default()
            },
        )
    });
    run(&app, &id).inspect_err(|_| change(&app, |s| s.videos.retain(|v| v.id != id)))
}

#[tauri::command]
pub fn youtube_retry(app: AppHandle, id: String) -> Result<(), String> {
    let v = with_store(|s| {
        s.videos
            .iter()
            .find(|v| v.id == id)
            .map(|v| (v.status.clone(), v.channel.clone()))
    });
    match v {
        Some((status, channel)) if status == "failed" => {
            if !with_store(|s| s.channels.iter().any(|c| c.id == channel)) {
                return Err(
                    "This video’s channel was removed from Cuecast. Add it again, then retry."
                        .into(),
                );
            }
            run(&app, &id)
        }
        _ => Ok(()),
    }
}

#[tauri::command]
pub fn youtube_cancel(id: String) {
    cancel_job(&id);
}

/// Removes a video from the list; nothing changes on YouTube.
#[tauri::command]
pub fn youtube_dismiss(app: AppHandle, id: String) {
    let running = cancel_job(&id);
    change(&app, |s| s.videos.retain(|v| v.id != id));
    if !running {
        remove_work(&id);
    }
}

/// Opens an uploaded video, in YouTube Studio when `edit`.
#[tauri::command]
pub fn youtube_open(id: String, edit: bool) -> Result<(), String> {
    let v = with_store(|s| {
        s.videos
            .iter()
            .find(|v| v.id == id)
            .map(|v| v.youtube_id.clone())
    })
    .filter(|i| valid_id(i))
    .ok_or("That video isn’t on YouTube yet.")?;
    open_browser(&if edit {
        format!("https://studio.youtube.com/video/{v}/edit")
    } else {
        format!("https://www.youtube.com/watch?v={v}")
    })
}

/// Debug builds: "add;CHANNELS" adds channels, "remove;N" removes the first N, "TITLE;PRIVACY[;cancel]" publishes
/// the first recording to the first channel, "retry" retries, against a stand-in server.
#[cfg(debug_assertions)]
pub fn debug_run(app: AppHandle) {
    use std::time::Duration;
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(2));
        let spec = std::env::var("CUECAST_DEBUG_YOUTUBE").unwrap_or_default();
        let part: Vec<&str> = spec.split(';').collect();
        let r = (|| -> Result<(), String> {
            match part[0] {
                "add" => {
                    for _ in 0..part[1].parse().unwrap_or(1) {
                        eprintln!(
                            "[youtube] added {}",
                            add_channel(&app, &AtomicBool::new(false))?
                        );
                    }
                }
                "remove" => {
                    let ids =
                        with_store(|s| s.channels.iter().map(|c| c.id.clone()).collect::<Vec<_>>());
                    for id in ids
                        .into_iter()
                        .take(part.get(1).and_then(|n| n.parse().ok()).unwrap_or(1))
                    {
                        tauri::async_runtime::block_on(youtube_remove_channel(
                            app.clone(),
                            id.clone(),
                        ))?;
                        eprintln!("[youtube] removed {id}");
                    }
                }
                "retry" => {
                    for id in
                        with_store(|s| s.videos.iter().map(|v| v.id.clone()).collect::<Vec<_>>())
                    {
                        youtube_retry(app.clone(), id)?;
                    }
                }
                title => {
                    let path = crate::list_recordings(app.clone())
                        .first()
                        .ok_or("no recording")?
                        .path
                        .clone();
                    youtube_publish(
                        app.clone(),
                        NewVideo {
                            path,
                            preset: "high".into(),
                            hevc: false,
                            mic_volume: None,
                            system_volume: None,
                            channel: with_store(|s| s.channels.first().map(|c| c.id.clone()))
                                .unwrap_or_default(),
                            title: title.into(),
                            description: "Line 1\nسطر ٢".into(),
                            privacy: part[1].into(),
                            made_for_kids: false,
                        },
                    )?;
                    if part.get(2) == Some(&"cancel") {
                        std::thread::sleep(Duration::from_secs(2));
                        with_store(|s| s.videos.first().map(|v| cancel_job(&v.id)));
                    }
                }
            }
            Ok(())
        })();
        if let Err(e) = r {
            eprintln!("[youtube] error: {e}");
        }
        while with_store(|s| {
            s.videos
                .iter()
                .any(|v| !["done", "failed"].contains(&v.status.as_str()))
        }) {
            std::thread::sleep(Duration::from_millis(100));
        }
        std::thread::sleep(Duration::from_millis(300));
        with_store(|s| {
            for v in &s.videos {
                eprintln!(
                    "[youtube] {} | {} | {} | {} | {}",
                    v.title, v.status, v.privacy, v.error, v.youtube_id
                );
            }
        });
        let left = work_dir()
            .and_then(|d| std::fs::read_dir(d).ok())
            .map(|r| r.count())
            .unwrap_or(0);
        eprintln!("[youtube] working files left: {left}");
        app.exit(0);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn details() {
        assert!(check_details("درس ١", "").is_ok());
        assert!(check_details(&"م".repeat(100), &"a".repeat(5000)).is_ok());
        assert!(check_details("", "").is_err());
        assert!(check_details(&"a".repeat(101), "").is_err());
        assert!(check_details("a", &"a".repeat(5001)).is_err());
        // 3,000 Arabic letters are 6,000 bytes: too long for YouTube.
        assert!(check_details("a", &"م".repeat(3000)).is_err());
        assert!(check_details("a", &"م".repeat(2500)).is_ok());
        assert!(check_details("a<b", "").is_err() && check_details("a", "b>").is_err());
    }
}
