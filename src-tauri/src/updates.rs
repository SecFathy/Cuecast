//! Checking for, downloading and installing new versions of Cuecast.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use serde_json::{json, Value};
use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_updater::{Error, Update, Updater, UpdaterExt};

use crate::{capture, desktop};

const RELEASES_FEED: &str =
    "https://github.com/SecFathy/Cuecast/releases/latest/download/latest.json";

/// Update feed: `CUECAST_UPDATE_URL` when set at build time, otherwise GitHub
/// Releases. Debug builds have none unless it is set.
const FEED: Option<&str> = feed(option_env!("CUECAST_UPDATE_URL"), cfg!(debug_assertions));

const fn feed(custom: Option<&'static str>, debug: bool) -> Option<&'static str> {
    match custom {
        Some(url) if !url.is_empty() => Some(url),
        _ if debug => None,
        _ => Some(RELEASES_FEED),
    }
}

const OFFLINE: &str =
    "Couldn’t reach the update server. Check your internet connection and try again.";
const NO_FEED: &str = "No update information is available yet. Try again later.";
const BAD_FEED: &str = "The update information couldn’t be read. Try again later.";
const BAD_SIGNATURE: &str =
    "The update’s signature couldn’t be verified, so it wasn’t installed. Try again later.";
const NOT_FOR_THIS_MAC: &str = "The new version isn’t available for this Mac.";
const DOWNLOAD_FAILED: &str =
    "The update couldn’t be downloaded. Check your internet connection and try again.";
const INSTALL_FAILED: &str =
    "The update couldn’t be installed. Download the latest version from GitHub instead.";
const CHECK_FAILED: &str = "Couldn’t check for updates. Try again later.";
const RECORDING: &str = "Finish the recording before updating.";
const EXPORTING: &str = "Wait for the current export to finish.";
const UPLOADING: &str = "Wait for the uploads to Google Drive and YouTube to finish.";
const OTHER_VERSION: &str =
    "A different version was found since you looked. Check for updates again.";
const UP_TO_DATE: &str = "Cuecast is already up to date.";
const ALREADY_UPDATING: &str = "Cuecast is already being updated.";
const CANCELLED: &str = "cancelled";

/// The latest check that finished, by its number, and the update it found.
static FOUND: Mutex<(u64, Option<Update>)> = Mutex::new((0, None));
static CHECKS: AtomicU64 = AtomicU64::new(0);
static CANCEL_DOWNLOAD: Mutex<Option<Box<dyn Fn() + Send>>> = Mutex::new(None);
static CANCEL_REQUESTED: AtomicBool = AtomicBool::new(false);
static UPDATING: AtomicBool = AtomicBool::new(false);
static INSTALLING: AtomicBool = AtomicBool::new(false);

pub fn enabled() -> bool {
    FEED.is_some()
}

/// True while the app is being replaced: nothing may start recording or exporting.
pub fn installing() -> bool {
    INSTALLING.load(Ordering::SeqCst)
}

/// Why Cuecast can't be updated right now, if it can't.
pub fn blocker(app: &AppHandle) -> Option<&'static str> {
    // `busy` first: it is on from before a recording starts until the recording
    // is live, so checking it before "recording" leaves no gap for a start to slip
    // through. A start that hasn't set `busy` yet sees `installing()` and stops.
    let starting = app.state::<crate::AppState>().busy.load(Ordering::SeqCst);
    if starting || crate::must_save_before_quit() {
        Some(RECORDING)
    } else if !capture::lock(&crate::EXPORTS).is_empty() {
        Some(EXPORTING)
    } else if crate::youtube::uploading() || crate::courses::uploading() {
        Some(UPLOADING)
    } else {
        None
    }
}

/// Why the last update attempt failed, until the next attempt.
static LAST_FAILURE: Mutex<Option<String>> = Mutex::new(None);

pub fn last_failure() -> Option<String> {
    capture::lock(&LAST_FAILURE).clone()
}

/// What to tell the user about an updater error; the log keeps the details.
fn explain(error: &Error, otherwise: &'static str) -> &'static str {
    match error {
        Error::ReleaseNotFound => NO_FEED,
        Error::Reqwest(_) if otherwise == DOWNLOAD_FAILED => DOWNLOAD_FAILED,
        Error::Reqwest(e) if e.is_decode() => BAD_FEED,
        Error::Reqwest(_) => OFFLINE,
        Error::Serialization(_) => BAD_FEED,
        Error::TargetNotFound(_) | Error::TargetsNotFound(_) => NOT_FOR_THIS_MAC,
        Error::Network(_) => DOWNLOAD_FAILED,
        Error::Minisign(_)
        | Error::Base64(_)
        | Error::SignatureUtf8(_)
        | Error::SignedVersionMismatch { .. }
        | Error::MissingSignedVersion => BAD_SIGNATURE,
        _ => otherwise,
    }
}

fn failed(step: &str, error: Error, otherwise: &'static str) -> String {
    log::error!("update {step}: {error}");
    explain(&error, otherwise).into()
}

fn updater(app: &AppHandle) -> Result<Updater, String> {
    let url = FEED
        .and_then(|u| u.parse().ok())
        .ok_or("Updates aren’t set up in this build.")?;
    app.updater_builder()
        .configure_client(|c| {
            c.connect_timeout(Duration::from_secs(15))
                .read_timeout(Duration::from_secs(30))
        })
        .endpoints(vec![url])
        .and_then(|b| b.build())
        .map_err(|e| failed("setup", e, CHECK_FAILED))
}

#[tauri::command]
pub fn update_info(app: AppHandle) -> Value {
    json!({ "enabled": enabled(), "version": app.package_info().version.to_string() })
}

/// Returns the new version and its release notes if one is available.
#[tauri::command]
pub async fn check_update(app: AppHandle) -> Result<Option<Value>, String> {
    let number = CHECKS.fetch_add(1, Ordering::SeqCst) + 1;
    let found = updater(&app)?
        .check()
        .await
        .map_err(|e| failed("check", e, CHECK_FAILED))?;
    let info = found
        .as_ref()
        .map(|u| json!({ "version": u.version, "notes": u.body }));
    record(&mut capture::lock(&FOUND), number, found);
    Ok(info)
}

/// Keeps a check's result unless a later check has already finished.
fn record<T>(latest: &mut (u64, Option<T>), number: u64, found: Option<T>) {
    if number > latest.0 {
        *latest = (number, found);
    }
}

/// Downloads and installs the update found by `check_update` (or looks for one
/// if none was found yet), then relaunches. `version` is the one the user saw:
/// if a later check found another, nothing is installed without asking again.
/// Reports "update-progress" events while it runs.
#[tauri::command]
pub async fn install_update(app: AppHandle, version: Option<String>) -> Result<(), String> {
    start_update(app, version).await
}

async fn start_update(app: AppHandle, version: Option<String>) -> Result<(), String> {
    if UPDATING.swap(true, Ordering::SeqCst) {
        return Err(ALREADY_UPDATING.into());
    }
    CANCEL_REQUESTED.store(false, Ordering::SeqCst);
    *capture::lock(&LAST_FAILURE) = None;
    CANCEL_REQUESTED.store(false, Ordering::SeqCst);
    let result = run_update(app, version).await;
    UPDATING.store(false, Ordering::SeqCst);
    if let Err(e) = &result {
        if e != CANCELLED {
            *capture::lock(&LAST_FAILURE) = Some(e.clone());
        }
    }
    result
}

async fn run_update(app: AppHandle, version: Option<String>) -> Result<(), String> {
    if let Some(reason) = blocker(&app) {
        return Err(reason.into());
    }
    let (update, bytes) = fetch(&app, version).await?;

    begin_install()?;
    let result = match blocker(&app) {
        Some(reason) => Err(reason.to_string()),
        None => {
            let _ = app.emit_to("main", "update-progress", json!({ "installing": true }));
            log::info!("installing update {}", update.version);
            match tauri::async_runtime::spawn_blocking(move || update.install(bytes)).await {
                Ok(r) => r.map_err(|e| failed("install", e, INSTALL_FAILED)),
                Err(e) => {
                    log::error!("update install: {e}");
                    Err(INSTALL_FAILED.into())
                }
            }
        }
    };
    if let Err(e) = result {
        INSTALLING.store(false, Ordering::SeqCst);
        return Err(e);
    }
    desktop::restore_icons();
    app.restart();
}

/// The point of no return: a cancel either arrives before this and stops the
/// update, or is too late.
fn begin_install() -> Result<(), String> {
    let _cancel = capture::lock(&CANCEL_DOWNLOAD);
    if CANCEL_REQUESTED.load(Ordering::SeqCst) {
        log::info!("update cancelled");
        return Err(CANCELLED.into());
    }
    INSTALLING.store(true, Ordering::SeqCst);
    Ok(())
}

/// Finds the update and downloads it, in a task that `cancel_update` can stop.
async fn fetch(app: &AppHandle, version: Option<String>) -> Result<(Update, Vec<u8>), String> {
    let app = app.clone();
    let task = tauri::async_runtime::spawn(async move {
        if capture::lock(&FOUND).1.is_none() {
            check_update(app.clone()).await?;
        }
        let update = capture::lock(&FOUND).1.clone().ok_or(UP_TO_DATE)?;
        // The version the user saw: if a later check found another, ask again.
        if version.is_some_and(|v| v != update.version) {
            return Err(OTHER_VERSION.to_string());
        }
        log::info!("downloading update {}", update.version);
        let bytes = download(&app, &update).await?;
        Ok::<_, String>((update, bytes))
    });
    let abort = task.inner().abort_handle();
    {
        let mut cancel = capture::lock(&CANCEL_DOWNLOAD);
        if CANCEL_REQUESTED.load(Ordering::SeqCst) {
            abort.abort();
        }
        *cancel = Some(Box::new(move || abort.abort()));
    }
    let result = task.await;
    *capture::lock(&CANCEL_DOWNLOAD) = None;
    if CANCEL_REQUESTED.load(Ordering::SeqCst) {
        log::info!("update cancelled");
        return Err(CANCELLED.into());
    }
    result.unwrap_or_else(|e| {
        log::error!("update download: {e}");
        Err(DOWNLOAD_FAILED.into())
    })
}

async fn download(app: &AppHandle, update: &Update) -> Result<Vec<u8>, String> {
    let mut done = 0u64;
    let mut shown = None;
    let on_chunk = |len: usize, total: Option<u64>| {
        done += len as u64;
        let step = match total {
            Some(t) if t > 0 => done * 100 / t,
            _ => done / 1_000_000,
        };
        if shown.replace(step) != Some(step) {
            let _ = app.emit_to(
                "main",
                "update-progress",
                json!({ "done": done, "total": total }),
            );
        }
    };
    update
        .download(on_chunk, || {})
        .await
        .map_err(|e| failed("download", e, DOWNLOAD_FAILED))
}

#[tauri::command]
pub fn cancel_update() {
    let cancel = capture::lock(&CANCEL_DOWNLOAD);
    CANCEL_REQUESTED.store(true, Ordering::SeqCst);
    if let Some(cancel) = cancel.as_ref() {
        cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_builds_use_github_unless_another_feed_is_set() {
        assert_eq!(feed(None, false), Some(RELEASES_FEED));
        assert_eq!(feed(Some(""), false), Some(RELEASES_FEED));
        assert_eq!(
            feed(Some("https://a.b/c.json"), false),
            Some("https://a.b/c.json")
        );
    }

    #[test]
    fn debug_builds_only_update_from_an_explicit_feed() {
        assert_eq!(feed(None, true), None);
        assert_eq!(feed(Some(""), true), None);
        assert_eq!(
            feed(Some("http://localhost/x"), true),
            Some("http://localhost/x")
        );
    }

    #[test]
    fn an_older_check_never_replaces_a_newer_one() {
        let mut latest = (0, None);
        record(&mut latest, 2, Some("1.0.1"));
        record(&mut latest, 1, None);
        assert_eq!(latest, (2, Some("1.0.1")));
        record(&mut latest, 3, None);
        assert_eq!(latest, (3, None));
    }

    #[test]
    fn a_cancel_before_the_install_stops_it() {
        CANCEL_REQUESTED.store(false, Ordering::SeqCst);
        cancel_update();
        assert_eq!(begin_install(), Err(CANCELLED.to_string()));
        assert!(!installing());

        CANCEL_REQUESTED.store(false, Ordering::SeqCst);
        assert_eq!(begin_install(), Ok(()));
        assert!(installing());
        INSTALLING.store(false, Ordering::SeqCst);
    }

    #[test]
    fn feed_is_secure() {
        let url: url::Url = RELEASES_FEED.parse().unwrap();
        assert_eq!(url.scheme(), "https");
    }

    #[test]
    fn errors_are_explained_in_plain_words() {
        let mismatch = Error::SignedVersionMismatch {
            signed: "1.0.0".into(),
            announced: "2.0.0".into(),
        };
        assert_eq!(explain(&Error::ReleaseNotFound, CHECK_FAILED), NO_FEED);
        assert_eq!(explain(&mismatch, CHECK_FAILED), BAD_SIGNATURE);
        assert_eq!(
            explain(&Error::TargetsNotFound(vec![]), CHECK_FAILED),
            NOT_FOR_THIS_MAC
        );
        assert_eq!(
            explain(&Error::Network("500".into()), CHECK_FAILED),
            DOWNLOAD_FAILED
        );
        assert_eq!(
            explain(&Error::TempDirNotFound, INSTALL_FAILED),
            INSTALL_FAILED
        );
    }
}
