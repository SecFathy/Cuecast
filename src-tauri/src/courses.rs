//! Course mode: each tutorial recorded for a course is exported under its own
//! name. Google Drive is optional: when the user is signed in and the course has
//! a Drive folder, the video is uploaded there too. Nothing here runs unless the
//! user works in the Courses page.
//!
//! Cuecast asks Google only for `drive.file`: it can reach the folders the user
//! picks and the files it uploads, nothing else in the Drive.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
#[cfg(debug_assertions)]
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tauri::{AppHandle, Emitter, Manager};

use crate::capture::lock;
use crate::google::*;

const SCOPE: &str = "https://www.googleapis.com/auth/drive.file";
const FOLDER_TYPE: &str = "application/vnd.google-apps.folder";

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

/// Whether a tutorial is being prepared or uploaded to Drive right now.
pub fn uploading() -> bool {
    with_store(|s| {
        s.courses.iter().any(|c| {
            c.tutorials
                .iter()
                .any(|t| ["exporting", "waiting", "uploading"].contains(&t.status.as_str()))
        })
    })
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
    changed(app);
    r
}

fn find<'a>(s: &'a mut Store, course: &str, tutorial: &str) -> Option<&'a mut Tutorial> {
    s.courses
        .iter_mut()
        .find(|c| c.id == course)?
        .tutorials
        .iter_mut()
        .find(|t| t.id == tutorial)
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

/// What a failed Drive request means.
fn drive_error(status: u16, body: &str) -> Fail {
    let v: Value = serde_json::from_str(body).unwrap_or_default();
    let reason = v["error"]["errors"][0]["reason"]
        .as_str()
        .unwrap_or("")
        .to_string();
    log::warn!("google drive: {status} {reason}");
    match (status, reason.as_str()) {
        (403, "rateLimitExceeded" | "userRateLimitExceeded" | "sharingRateLimitExceeded")
        | (408 | 429, _)
        | (500.., _) => Fail::Temporary("Google Drive is busy. Try again in a moment.".into()),
        (403, "dailyLimitExceeded" | "quotaExceeded") => Fail::Final(
            "Google Drive’s upload limit for today has been reached. Press Retry tomorrow.".into(),
        ),
        (403, "domainPolicy") => Fail::Final(
            "Your organization’s Google settings don’t allow this app to upload to Drive.".into(),
        ),
        (403, "storageQuotaExceeded" | "teamDriveFileLimitExceeded") => Fail::Final("There isn’t enough space left in this Google Drive.".into()),
        (403, "accessNotConfigured") => Fail::Final("The Google Drive API isn’t turned on for your Google client. Enable it in Google Cloud, then retry.".into()),
        (403, _) => Fail::Final("You don’t have permission to add files to this folder.".into()),
        (404, _) => Fail::Final("The course folder can’t be opened. It may have been deleted, or Cuecast needs permission again. Edit the course, choose the folder again, then retry.".into()),
        _ => Fail::Final(format!("Google Drive refused the upload (error {status}).")),
    }
}

// ---------------------------------------------------------------------------
// Signing in, and choosing a folder (which signs in at the same time)
// ---------------------------------------------------------------------------

const SIGN_IN_AGAIN: &str =
    "Your Google sign-in has expired. Sign in again in Courses, then press Retry.";

/// Signs in to Drive; with `pick`, the user also selects a folder in the browser.
fn drive_sign_in(
    app: &AppHandle,
    account_hint: &str,
    pick: bool,
    cancel: &AtomicBool,
) -> Result<(String, SignIn), String> {
    let mut extra = vec![(
        "prompt",
        if pick || !account_hint.is_empty() {
            "consent"
        } else {
            "select_account consent"
        },
    )];
    if pick {
        extra.extend([
            ("trigger_onepick", "true"),
            ("allow_folder_selection", "true"),
            ("mimetypes", FOLDER_TYPE),
        ]);
    }
    let others: Vec<String> = sign_ins()
        .into_iter()
        .chain(crate::youtube::sign_ins())
        .collect();
    let signed = sign_in(app, &[SCOPE], account_hint, &extra, &others, cancel)?;
    let about = get_json(
        &format!("{}/drive/v3/about?fields=user(emailAddress)", api()),
        &signed.token,
        drive_error,
    )?;
    let account = about["user"]["emailAddress"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or("Google didn’t say which account was used.")?
        .to_string();
    remember(&account, &signed)?;
    change(app, |s| {
        if !s.accounts.contains(&account) {
            s.accounts.push(account.clone());
        }
    });
    Ok((account, signed))
}

fn pick_folder(app: &AppHandle, account_hint: &str, cancel: &AtomicBool) -> Result<Folder, String> {
    let (account, signed) = drive_sign_in(app, account_hint, true, cancel)?;
    let id = signed.picked.ok_or(
        "No folder was chosen. Select a folder in the Google Drive window, then press Select.",
    )?;
    let meta = get_json(&format!("{}/drive/v3/files/{id}?fields=id,name,mimeType,capabilities(canAddChildren)&supportsAllDrives=true", api()), &signed.token, drive_error)?;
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
        let Some(_turn) = upload_turn(&cancel) else {
            return fail(&app, &course, &tutorial, CANCELLED);
        };
        change(&app, |s| {
            if let Some(t) = find(s, &course, &tutorial) {
                t.status = "uploading".into();
            }
        });
        match upload_tutorial(&app, &course, &tutorial, &cancel) {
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

/// Uploads the exported video to the course folder. Returns its Drive id.
fn upload_tutorial(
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
    let size = std::fs::metadata(&t.file).map(|m| m.len()).unwrap_or(0);
    let video = upload(
        Upload {
            file: Path::new(&t.file),
            account: &folder.account,
            url: &format!(
                "{}/upload/drive/v3/files?uploadType=resumable&supportsAllDrives=true&fields=id",
                api()
            ),
            meta: &json!({ "name": format!("{}.mp4", t.name), "parents": [folder.id], "mimeType": "video/mp4" }),
            // A different file can't continue an earlier upload.
            session: if t.size == size {
                t.session.clone()
            } else {
                String::new()
            },
            remember: &|session| {
                change(app, |s| {
                    // The course folder was changed meanwhile: this upload belongs to
                    // the old one, and must not be continued in its place.
                    let same = s.courses.iter().any(|c| {
                        c.id == course
                            && c.folder.id == folder.id
                            && c.folder.account == folder.account
                    });
                    if let Some(t) = find(s, course, tutorial).filter(|_| same) {
                        t.session = session.into();
                        t.size = size;
                    }
                })
            },
            progress: &|f| progress(app, tutorial, f),
            explain: drive_error,
            sign_in_again: SIGN_IN_AGAIN,
        },
        cancel,
    )?;
    Ok(video["id"].as_str().unwrap_or_default().to_string())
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
        "expired": store.accounts.iter().filter(|a| is_expired(a)).collect::<Vec<_>>(),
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
    import_client(&path)?;
    changed(&app);
    crate::youtube::changed(&app);
    Ok(())
}

/// Tells the window to show the courses again.
pub fn changed(app: &AppHandle) {
    let _ = app.emit_to("main", "courses-changed", courses_state());
}

/// The Keychain names of the Drive sign-ins.
pub fn sign_ins() -> Vec<String> {
    with_store(|s| s.accounts.clone())
}

/// Signs in with Google in the browser. Returns the account.
#[tauri::command]
pub async fn course_sign_in(app: AppHandle, account: Option<String>) -> Result<String, String> {
    let cancel = start_picking();
    tauri::async_runtime::spawn_blocking(move || {
        drive_sign_in(&app, account.as_deref().unwrap_or(""), false, &cancel).map(|s| s.0)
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
    stop_picking();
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
    let mut moved = Vec::new();
    let result = change(&app, |s| {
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
                    // Unfinished uploads start over in the new folder; one that is
                    // running is stopped, or it would finish in the old one.
                    c.tutorials.iter_mut().for_each(|t| t.session.clear());
                    moved.extend(c.tutorials.iter().map(|t| t.id.clone()));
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
    });
    for t in &moved {
        cancel_job(t);
    }
    result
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
        "youtube" => "https://console.cloud.google.com/apis/library/youtube.googleapis.com",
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
        let others: Vec<String> = sign_ins()
            .into_iter()
            .filter(|a| *a != account)
            .chain(crate::youtube::sign_ins())
            .collect();
        forget(&account, &others);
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
                    drive_sign_in(&app, "", false, &AtomicBool::new(false))?.0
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
        while busy() {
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
    }
}
