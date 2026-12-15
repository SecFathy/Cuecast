//! Hide / restore desktop icons while recording.
//!
//! macOS has no public API for this, so we use Finder's `CreateDesktop`
//! preference (the same technique used by most presentation tools) and always
//! restore the user's original value afterwards — also on quit.

use std::path::PathBuf;
use std::process::Command;
use std::sync::Mutex;

/// Marker written while icons are hidden, so a crash / force-quit can be
/// repaired on the next launch. Contents: the original preference value.
fn marker() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("app.cuecast.recorder")
        .join("desktop-icons-hidden")
}

/// Call once at startup: restores icons if a previous session died while they were hidden.
pub fn recover() {
    let path = marker();
    let Ok(text) = std::fs::read_to_string(&path) else {
        return;
    };
    let original = if text.trim().is_empty() {
        None
    } else {
        Some(text.trim().to_string())
    };
    *ORIGINAL.lock().unwrap_or_else(|p| p.into_inner()) = Some(original);
    restore_icons();
}

/// `Some(original)` while icons are hidden by us. `original` is the value of the
/// preference before we touched it (`None` = key was not set).
static ORIGINAL: Mutex<Option<Option<String>>> = Mutex::new(None);

fn read_pref() -> Option<String> {
    let out = Command::new("defaults")
        .args(["read", "com.apple.finder", "CreateDesktop"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim().to_lowercase())
}

fn restart_finder() {
    let _ = Command::new("killall").arg("Finder").status();
}

/// Hides desktop icons. Returns `true` if anything changed.
pub fn hide_icons() -> bool {
    let mut guard = ORIGINAL.lock().unwrap_or_else(|p| p.into_inner());
    if guard.is_some() {
        return false;
    }
    let original = read_pref();
    if matches!(original.as_deref(), Some("0") | Some("false") | Some("no")) {
        return false; // already hidden by the user
    }
    let ok = Command::new("defaults")
        .args([
            "write",
            "com.apple.finder",
            "CreateDesktop",
            "-bool",
            "false",
        ])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if ok {
        // Without the marker a crash would leave the icons hidden for good, so
        // don't hide them at all if it can't be written.
        let m = marker();
        let written = m
            .parent()
            .map(|d| std::fs::create_dir_all(d).is_ok())
            .unwrap_or(false)
            && std::fs::write(&m, original.clone().unwrap_or_default()).is_ok();
        if !written {
            write_pref(original.as_deref());
            return false;
        }
        *guard = Some(original);
        restart_finder();
        // Give Finder a moment to come back without icons.
        std::thread::sleep(std::time::Duration::from_millis(900));
    }
    ok
}

/// Restores desktop icons if we hid them.
pub fn restore_icons() {
    let mut guard = ORIGINAL.lock().unwrap_or_else(|p| p.into_inner());
    let Some(original) = guard.take() else { return };
    let _ = std::fs::remove_file(marker());
    write_pref(original.as_deref());
    restart_finder();
}

/// Puts the preference back to `original` (`None` = the key was not set).
fn write_pref(original: Option<&str>) {
    match original {
        None => {
            let _ = Command::new("defaults")
                .args(["delete", "com.apple.finder", "CreateDesktop"])
                .status();
        }
        Some(_) => {
            let _ = Command::new("defaults")
                .args([
                    "write",
                    "com.apple.finder",
                    "CreateDesktop",
                    "-bool",
                    "true",
                ])
                .status();
        }
    }
}
