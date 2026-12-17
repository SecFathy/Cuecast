//! Profiles: named sets of settings, like "YouTube channel" or "High quality".
//!
//! A profile holds only the parts it was made with (quality, sound, camera…).
//! Applying it changes those parts of the current settings and leaves the rest
//! alone. Profiles are kept in `profiles.json` next to the settings.

use std::path::PathBuf;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use tauri::{AppHandle, Emitter, Manager};

use crate::AppState;

/// The parts a profile can hold, and the settings in each.
pub const PARTS: &[(&str, &[&str])] = &[
    (
        "quality",
        &["format", "codec", "resolution", "fps", "quality"],
    ),
    (
        "sound",
        &["mic_id", "mic_volume", "system_audio", "system_volume"],
    ),
    (
        "camera",
        &[
            "camera_enabled",
            "camera_id",
            "camera_name",
            "camera_shape",
            "camera_size",
            "camera_mirror",
        ],
    ),
    (
        "options",
        &["show_cursor", "show_clicks", "countdown", "hide_icons"],
    ),
    // Not window_id: a window's id changes each time its app restarts.
    ("source", &["mode", "display_id", "area"]),
    ("teleprompter", &["prompter"]),
    ("export", &["export_preset", "export_codec"]),
    (
        "youtube",
        &[
            "youtube_channel",
            "youtube_privacy",
            "youtube_kids",
            "youtube_description",
        ],
    ),
];
const MAX_PROFILES: usize = 50;

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default)]
pub struct Profile {
    pub id: String,
    pub name: String,
    pub parts: Vec<String>,
    pub values: Map<String, Value>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default)]
struct Store {
    profiles: Vec<Profile>,
    /// The profile applied last.
    active: Option<String>,
}

static STORE: Mutex<Option<Store>> = Mutex::new(None);

fn path(app: &AppHandle) -> PathBuf {
    app.state::<AppState>()
        .settings_path
        .with_file_name("profiles.json")
}

/// Reads profiles.json. One that can't be read is moved aside, so the next save
/// doesn't overwrite profiles the user might still get back.
fn load(app: &AppHandle) -> Store {
    let p = path(app);
    let Ok(text) = std::fs::read_to_string(&p) else {
        return Store::default();
    };
    match serde_json::from_str(&text) {
        Ok(s) => s,
        Err(e) => {
            log::warn!("profiles.json can't be read ({e}); keeping it as profiles.damaged.json");
            let _ = std::fs::rename(&p, p.with_file_name("profiles.damaged.json"));
            Store::default()
        }
    }
}

fn with_store<R>(app: &AppHandle, f: impl FnOnce(&mut Store) -> R) -> R {
    let mut guard = crate::capture::lock(&STORE);
    f(guard.get_or_insert_with(|| load(app)))
}

/// Changes the profiles, saves them and tells every window.
fn change<R>(app: &AppHandle, f: impl FnOnce(&mut Store) -> R) -> R {
    let r = with_store(app, |s| {
        let r = f(s);
        // Written while the lock is held, so two saves can never mix their files.
        if let Ok(text) = serde_json::to_string_pretty(s) {
            let p = path(app);
            let tmp = p.with_extension("json.tmp");
            let written = std::fs::File::create(&tmp).and_then(|mut f| {
                use std::io::Write;
                f.write_all(text.as_bytes())?;
                f.sync_all()
            });
            match written {
                Ok(()) => {
                    let _ = std::fs::rename(&tmp, &p);
                }
                Err(e) => log::warn!("profiles: can't save: {e}"),
            }
        }
        r
    });
    let _ = app.emit("profiles-changed", profiles_state(app.clone()));
    crate::refresh_app_menu(app);
    r
}

fn keys(part: &str) -> &'static [&'static str] {
    PARTS
        .iter()
        .find(|(p, _)| *p == part)
        .map(|(_, k)| *k)
        .unwrap_or(&[])
}

/// What a setting is when it was never set.
fn fallback(key: &str) -> Value {
    match key {
        "youtube_privacy" => json!("private"),
        "youtube_kids" => Value::Null,
        "youtube_channel" | "youtube_description" | "export_preset" | "export_codec" => json!(""),
        _ => Value::Null,
    }
}

/// The current settings of one part.
fn snapshot(app: &AppHandle, part: &str) -> Map<String, Value> {
    let all = crate::setting_all(app);
    let mut out = Map::new();
    for k in keys(part) {
        let mut v = all.get(*k).cloned().unwrap_or_else(|| fallback(k));
        if *k == "prompter" {
            // The script is not part of a profile, only how it looks.
            if let Some(o) = v.as_object_mut() {
                o.remove("text");
            }
        }
        out.insert(k.to_string(), v);
    }
    out
}

fn matches(current: &Value, saved: &Value) -> bool {
    match (current, saved) {
        (Value::Object(c), Value::Object(s)) => s
            .iter()
            .all(|(k, v)| matches(c.get(k).unwrap_or(&Value::Null), v)),
        (Value::Number(a), Value::Number(b)) => a.as_f64() == b.as_f64(),
        _ => current == saved,
    }
}

/// Whether the current settings differ from what the profile holds.
fn modified(app: &AppHandle, p: &Profile) -> bool {
    let all = crate::setting_all(app);
    p.values.iter().any(|(k, v)| {
        let cur = all.get(k).cloned().unwrap_or_else(|| fallback(k));
        !matches(&cur, v)
    })
}

#[tauri::command]
pub fn profiles_state(app: AppHandle) -> Value {
    let store = with_store(&app, |s| s.clone());
    let active = store
        .active
        .as_ref()
        .and_then(|id| store.profiles.iter().find(|p| &p.id == id));
    json!({
        "profiles": store.profiles,
        "parts": PARTS.iter().map(|(p, _)| *p).collect::<Vec<_>>(),
        "active": active.map(|p| p.id.clone()),
        "modified": active.is_some_and(|p| modified(&app, p)),
    })
}

fn clean_name(name: &str) -> Result<String, String> {
    let name: String = name.split_whitespace().collect::<Vec<_>>().join(" ");
    match name.chars().count() {
        0 => Err("Give the profile a name.".into()),
        n if n > 60 => Err("The name is too long (60 characters at most).".into()),
        _ => Ok(name),
    }
}

/// Checks the YouTube part a user typed in. Fields left out keep their value in
/// `base` (the profile's, or the defaults).
fn youtube_values(v: &Value, base: &Map<String, Value>) -> Result<Map<String, Value>, String> {
    let mut out = Map::new();
    for k in keys("youtube") {
        out.insert(
            k.to_string(),
            base.get(*k).cloned().unwrap_or_else(|| fallback(k)),
        );
    }
    if let Some(c) = v.get("channel") {
        let c = c.as_str().ok_or("The channel must be a channel id.")?;
        out.insert("youtube_channel".into(), json!(c));
    }
    if let Some(p) = v.get("privacy") {
        let p = p.as_str().unwrap_or("");
        if !["private", "unlisted", "public"].contains(&p) {
            return Err("Who can watch must be private, unlisted or public.".into());
        }
        out.insert("youtube_privacy".into(), json!(p));
    }
    if let Some(kids) = v.get("made_for_kids") {
        if !kids.is_null() && !kids.is_boolean() {
            return Err("Made for kids must be yes, no or left to ask.".into());
        }
        out.insert("youtube_kids".into(), kids.clone());
    }
    if let Some(d) = v.get("description") {
        let d = d.as_str().ok_or("The description must be text.")?;
        if d.len() > 5000 {
            return Err("The description is longer than YouTube allows (5,000 bytes).".into());
        }
        out.insert("youtube_description".into(), json!(d));
    }
    Ok(out)
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct SaveArgs {
    /// The profile to change; none makes a new one.
    pub id: Option<String>,
    pub name: String,
    pub parts: Vec<String>,
    /// Save the current settings into every part, not only new ones.
    pub update: bool,
    /// The YouTube part, when it's typed in rather than taken from the settings.
    pub youtube: Option<Value>,
}

/// Creates a profile from the current settings, or changes one. Returns its id.
#[tauri::command]
pub fn profile_save(app: AppHandle, args: SaveArgs) -> Result<String, String> {
    let name = clean_name(&args.name)?;
    let mut parts: Vec<String> = Vec::new();
    for p in &args.parts {
        if keys(p).is_empty() {
            return Err(format!("Unknown part \"{p}\"."));
        }
        if !parts.contains(p) {
            parts.push(p.clone());
        }
    }
    if parts.is_empty() {
        return Err("Choose at least one thing for the profile to set.".into());
    }
    let old = args
        .id
        .as_ref()
        .map(|id| {
            with_store(&app, |s| s.profiles.iter().find(|p| &p.id == id).cloned())
                .ok_or("That profile no longer exists.")
        })
        .transpose()?;
    // The YouTube part is typed in, never taken from the current settings once
    // a profile has one: "update" leaves it alone.
    let old_youtube = old
        .as_ref()
        .filter(|o| o.parts.iter().any(|p| p == "youtube"))
        .map(|o| {
            keys("youtube")
                .iter()
                .filter_map(|k| o.values.get(*k).map(|v| (k.to_string(), v.clone())))
                .collect::<Map<_, _>>()
        });
    let youtube = match &args.youtube {
        Some(v) if parts.iter().any(|p| p == "youtube") => Some(youtube_values(
            v,
            &old_youtube
                .clone()
                .unwrap_or_else(|| snapshot(&app, "youtube")),
        )?),
        _ if parts.iter().any(|p| p == "youtube") => old_youtube,
        _ => None,
    };
    // Read the settings outside the store's lock.
    let mut values = Map::new();
    for part in &parts {
        let kept = old
            .as_ref()
            .filter(|o| !args.update && o.parts.contains(part))
            .map(|o| {
                keys(part)
                    .iter()
                    .filter_map(|k| o.values.get(*k).map(|v| (k.to_string(), v.clone())))
                    .collect::<Map<_, _>>()
            });
        values.extend(match kept {
            Some(k) if !k.is_empty() => k,
            _ => snapshot(&app, part),
        });
    }
    if let Some(y) = youtube {
        values.extend(y);
    }
    change(&app, |s| {
        let lower = name.to_lowercase();
        if s.profiles
            .iter()
            .any(|p| Some(&p.id) != args.id.as_ref() && p.name.to_lowercase() == lower)
        {
            return Err("You already have a profile with this name.".to_string());
        }
        match &args.id {
            Some(id) => {
                let p = s
                    .profiles
                    .iter_mut()
                    .find(|p| &p.id == id)
                    .ok_or("That profile no longer exists.")?;
                p.name = name;
                p.parts = parts;
                p.values = values;
                Ok(id.clone())
            }
            None => {
                if s.profiles.len() >= MAX_PROFILES {
                    return Err(format!("You can have up to {MAX_PROFILES} profiles."));
                }
                let id = format!(
                    "p{:x}",
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_micros())
                        .unwrap_or(0)
                );
                s.profiles.push(Profile {
                    id: id.clone(),
                    name,
                    parts,
                    values,
                });
                Ok(id)
            }
        }
    })
}

#[tauri::command]
pub fn profile_delete(app: AppHandle, id: String) -> Result<(), String> {
    change(&app, |s| {
        let before = s.profiles.len();
        s.profiles.retain(|p| p.id != id);
        if s.profiles.len() == before {
            return Err("That profile no longer exists.".to_string());
        }
        if s.active.as_ref() == Some(&id) {
            s.active = None;
        }
        Ok(())
    })
}

static APPLYING: Mutex<()> = Mutex::new(());

/// Changes the settings a profile holds. Everything else stays as it is.
#[tauri::command]
pub fn profile_apply(app: AppHandle, id: String) -> Result<Value, String> {
    // One at a time, so two quick clicks can't mix two profiles. Never waits:
    // the camera window is made on the main thread, which may be the caller.
    let _one = match APPLYING.try_lock() {
        Ok(g) => g,
        Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => {
            return Err("Another profile is being applied. Try again in a moment.".into())
        }
    };
    let st = crate::recording_status(app.clone());
    if st["state"] != "idle" {
        return Err("Finish the recording before changing profiles.".into());
    }
    let p = with_store(&app, |s| s.profiles.iter().find(|p| p.id == id).cloned())
        .ok_or("That profile no longer exists.")?;
    // Only the settings its parts hold, whatever the file says.
    let allowed: Vec<&str> = p
        .parts
        .iter()
        .flat_map(|part| keys(part).iter().copied())
        .collect();
    let mut patch = Map::new();
    for (k, v) in &p.values {
        if !allowed.contains(&k.as_str()) {
            continue;
        }
        let mut v = v.clone();
        if k == "prompter" {
            if let Some(o) = v.as_object_mut() {
                o.remove("text");
            }
        }
        patch.insert(k.clone(), v);
    }
    let camera = patch.get("camera_enabled").and_then(Value::as_bool);
    let full = crate::set_settings(app.clone(), app.state::<AppState>(), Value::Object(patch));
    match camera {
        Some(true) => {
            if let Err(e) = crate::open_camera(app.clone()) {
                log::warn!("camera: {e}");
            }
        }
        Some(false) => crate::close_camera(app.clone()),
        None => {}
    }
    change(&app, |s| s.active = Some(id));
    Ok(full)
}

/// Finds a profile by id or name (for AI apps).
pub fn find(app: &AppHandle, want: &str) -> Option<Profile> {
    with_store(app, |s| {
        s.profiles
            .iter()
            .find(|p| p.id == want || p.name.eq_ignore_ascii_case(want))
            .cloned()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_youtube_checks() {
        assert_eq!(clean_name("  High   quality ").unwrap(), "High quality");
        assert!(clean_name("   ").is_err());
        assert!(clean_name(&"x".repeat(61)).is_err());
        let none = Map::new();
        let y = youtube_values(
            &json!({"channel": "UC1", "privacy": "unlisted", "made_for_kids": false, "description": "Hi"}),
            &none,
        )
        .unwrap();
        assert_eq!(y["youtube_privacy"], "unlisted");
        assert_eq!(y["youtube_kids"], false);
        assert!(youtube_values(&json!({"privacy": "secret"}), &none).is_err());
        assert!(youtube_values(&json!({"made_for_kids": "maybe"}), &none).is_err());
        assert!(youtube_values(&json!({"description": "ع".repeat(2600)}), &none).is_err());
        let d = youtube_values(&json!({}), &none).unwrap();
        assert!(d["youtube_kids"].is_null());
        assert_eq!(d["youtube_privacy"], "private");
        // Only the fields given change.
        let y2 = youtube_values(&json!({"privacy": "public"}), &y).unwrap();
        assert_eq!(y2["youtube_channel"], "UC1");
        assert_eq!(y2["youtube_privacy"], "public");
        assert_eq!(y2["youtube_description"], "Hi");
        assert_eq!(y2["youtube_kids"], false);
        let y3 = youtube_values(&json!({"made_for_kids": null}), &y).unwrap();
        assert!(y3["youtube_kids"].is_null());
    }

    #[test]
    fn modified_compares_numbers_and_nested_parts() {
        assert!(matches(&json!(60.0), &json!(60)));
        assert!(matches(
            &json!({"font_size": 30, "text": "script"}),
            &json!({"font_size": 30})
        ));
        assert!(!matches(
            &json!({"font_size": 31}),
            &json!({"font_size": 30})
        ));
        assert!(!matches(&json!("hevc"), &json!("h264")));
    }

    #[test]
    fn every_part_has_settings() {
        for (p, k) in PARTS {
            assert!(!k.is_empty(), "{p}");
        }
    }
}
