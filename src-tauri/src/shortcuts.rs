//! Global keyboard shortcuts, which the user can change in Settings.
//!
//! Start/stop is claimed all the time. Pause and teleprompter are only claimed
//! while recording, so they don't steal those keys from other apps (e.g. Google
//! Docs) the rest of the time. Shortcuts are stored as accelerator strings such
//! as "Cmd+Shift+Digit9" (key names are the browser's `KeyboardEvent.code`).

use std::str::FromStr;
use std::sync::Mutex;

use serde_json::{json, Value};
use tauri::AppHandle;
use tauri_plugin_global_shortcut::{Code, GlobalShortcutExt, Modifiers, Shortcut};

use crate::capture::lock;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Action {
    Record,
    Pause,
    Prompter,
}

pub const ACTIONS: [Action; 3] = [Action::Record, Action::Pause, Action::Prompter];

impl Action {
    pub fn key(self) -> &'static str {
        match self {
            Action::Record => "record",
            Action::Pause => "pause",
            Action::Prompter => "prompter",
        }
    }
    pub fn from_key(k: &str) -> Option<Action> {
        ACTIONS.into_iter().find(|a| a.key() == k)
    }
    pub fn default_accel(self) -> &'static str {
        match self {
            Action::Record => "Shift+Cmd+Digit9",
            Action::Pause => "Shift+Cmd+Digit8",
            Action::Prompter => "Shift+Cmd+Digit0",
        }
    }
    fn name(self) -> &'static str {
        match self {
            Action::Record => "Start / stop recording",
            Action::Pause => "Pause / resume recording",
            Action::Prompter => "Play / pause teleprompter",
        }
    }
    fn index(self) -> usize {
        self as usize
    }
}

struct State {
    /// Accelerator per action (None = turned off).
    accels: [Option<String>; 3],
    /// Shortcuts currently registered with the system.
    registered: Vec<Shortcut>,
    recording: bool,
    /// Paused while the user types a new shortcut in Settings.
    suspended: bool,
}

static STATE: Mutex<State> = Mutex::new(State {
    accels: [None, None, None],
    registered: Vec::new(),
    recording: false,
    suspended: false,
});

fn parse(accel: &str) -> Option<Shortcut> {
    Shortcut::from_str(accel).ok()
}

/// Loads the saved shortcuts (`settings.shortcuts`) and registers them.
/// Returns a notice for the user if start/stop couldn't be claimed.
pub fn init(app: &AppHandle, settings: &Value) -> Option<String> {
    {
        let mut st = lock(&STATE);
        for a in ACTIONS {
            st.accels[a.index()] = match settings.get("shortcuts").and_then(|s| s.get(a.key())) {
                Some(Value::String(s)) if s.is_empty() => None,
                Some(Value::String(s)) if parse(s).is_some() => Some(s.clone()),
                Some(Value::Null) => None,
                _ => Some(a.default_accel().to_string()),
            };
        }
    }
    apply(app);
    let st = lock(&STATE);
    let accel = st.accels[Action::Record.index()].clone()?;
    let ok = parse(&accel)
        .map(|s| st.registered.contains(&s))
        .unwrap_or(false);
    (!ok).then(|| {
        format!(
            "The {} shortcut is used by another app, so it won’t start recordings. Choose another one in Settings → Keyboard shortcuts, or use the Record button or the menu bar icon.",
            label(&accel)
        )
    })
}

/// Which action a pressed shortcut belongs to.
pub fn action_of(sc: &Shortcut) -> Option<Action> {
    let st = lock(&STATE);
    ACTIONS
        .into_iter()
        .find(|a| st.accels[a.index()].as_deref().and_then(parse).as_ref() == Some(sc))
}

/// Registers exactly the shortcuts that should be active now.
///
/// Always runs on the main thread (at once when already there): the plugin
/// waits for the main thread, so doing this elsewhere while holding a lock the
/// main thread needs would freeze the app.
fn apply(app: &AppHandle) {
    let handle = app.clone();
    if let Err(e) = app.run_on_main_thread(move || apply_on_main(&handle)) {
        log::warn!("could not update the shortcuts: {e}");
    }
}

fn apply_on_main(app: &AppHandle) {
    let gs = app.global_shortcut();
    // STATE is never held while calling the plugin.
    let (old, wanted) = {
        let mut st = lock(&STATE);
        let mut wanted: Vec<Shortcut> = Vec::new();
        if !st.suspended {
            for a in ACTIONS {
                if a != Action::Record && !st.recording {
                    continue;
                }
                if let Some(sc) = st.accels[a.index()].as_deref().and_then(parse) {
                    if !wanted.contains(&sc) {
                        wanted.push(sc);
                    }
                }
            }
        }
        (std::mem::take(&mut st.registered), wanted)
    };
    for sc in old {
        let _ = gs.unregister(sc);
    }
    let mut registered = Vec::new();
    for sc in wanted {
        match gs.register(sc) {
            Ok(()) => registered.push(sc),
            Err(e) => log::warn!("could not register the shortcut {sc:?}: {e}"),
        }
    }
    lock(&STATE).registered = registered;
}

/// Recording started or stopped: pause / teleprompter keys follow it.
pub fn set_recording(app: &AppHandle, recording: bool) {
    let changed = {
        let mut st = lock(&STATE);
        // A recording never runs with the shortcuts released.
        let was_suspended = std::mem::replace(&mut st.suspended, false);
        std::mem::replace(&mut st.recording, recording) != recording || was_suspended
    };
    if changed {
        apply(app);
    }
}

/// Releases every shortcut while the user types a new one (so pressing the
/// current keys doesn't start a recording), and claims them again afterwards.
pub fn suspend(app: &AppHandle, on: bool) {
    lock(&STATE).suspended = on;
    apply(app);
}

/// Combinations macOS or every app relies on.
const RESERVED: &[&str] = &[
    "Cmd+KeyQ",
    "Cmd+KeyW",
    "Cmd+KeyH",
    "Cmd+KeyM",
    "Cmd+Tab",
    "Cmd+Space",
    "Ctrl+Space",
    "Cmd+KeyC",
    "Cmd+KeyV",
    "Cmd+KeyX",
    "Cmd+KeyZ",
    "Cmd+KeyA",
    "Cmd+KeyS",
    "Cmd+KeyN",
    "Cmd+KeyO",
    "Cmd+KeyP",
    "Cmd+KeyF",
    "Cmd+KeyT",
    "Cmd+Comma",
    "Cmd+Shift+KeyZ",
    "Cmd+Shift+Digit3",
    "Cmd+Shift+Digit4",
    "Cmd+Shift+Digit5",
    "Cmd+Shift+Digit6",
    "Cmd+Alt+Escape",
    "Cmd+Ctrl+KeyQ",
    "Cmd+Ctrl+KeyF",
    "Cmd+Ctrl+Space",
];

/// Sets (or with None turns off) the shortcut of `action`. On success returns
/// the accelerator to save.
pub fn set(app: &AppHandle, action: Action, accel: Option<&str>) -> Result<Option<String>, String> {
    let Some(accel) = accel.map(str::trim).filter(|s| !s.is_empty()) else {
        lock(&STATE).accels[action.index()] = None;
        apply(app);
        return Ok(None);
    };
    let sc = parse(accel).ok_or("That key can’t be used for a shortcut.")?;
    let canon = canonical(&sc);
    let is_fkey = matches!(
        sc.key,
        Code::F1
            | Code::F2
            | Code::F3
            | Code::F4
            | Code::F5
            | Code::F6
            | Code::F7
            | Code::F8
            | Code::F9
            | Code::F10
            | Code::F11
            | Code::F12
            | Code::F13
            | Code::F14
            | Code::F15
            | Code::F16
            | Code::F17
            | Code::F18
            | Code::F19
            | Code::F20
    );
    if !is_fkey
        && !sc
            .mods
            .intersects(Modifiers::SUPER | Modifiers::CONTROL | Modifiers::ALT)
    {
        return Err("Include ⌘, ⌃ or ⌥ (or use a function key), so the shortcut doesn’t get in the way of typing.".into());
    }
    if RESERVED.iter().any(|r| parse(r).as_ref() == Some(&sc)) {
        return Err(format!(
            "{} is used by macOS. Choose another shortcut.",
            label(&canon)
        ));
    }
    {
        let st = lock(&STATE);
        for other in ACTIONS.into_iter().filter(|a| *a != action) {
            if st.accels[other.index()].as_deref().and_then(parse).as_ref() == Some(&sc) {
                return Err(format!(
                    "{} is already used for “{}”.",
                    label(&canon),
                    other.name()
                ));
            }
        }
    }
    // Check that no other app has claimed it.
    let gs = app.global_shortcut();
    let ours = lock(&STATE).registered.contains(&sc);
    if !ours {
        if gs.register(sc).is_err() {
            return Err(format!(
                "{} is already used by another app. Choose another shortcut.",
                label(&canon)
            ));
        }
        let _ = gs.unregister(sc);
    }
    lock(&STATE).accels[action.index()] = Some(canon.clone());
    apply(app);
    Ok(Some(canon))
}

/// The accelerator in a fixed form ("Ctrl+Alt+Shift+Cmd+Key").
fn canonical(sc: &Shortcut) -> String {
    let mut parts: Vec<String> = Vec::new();
    for (m, n) in [
        (Modifiers::CONTROL, "Ctrl"),
        (Modifiers::ALT, "Alt"),
        (Modifiers::SHIFT, "Shift"),
        (Modifiers::SUPER, "Cmd"),
    ] {
        if sc.mods.contains(m) {
            parts.push(n.into());
        }
    }
    parts.push(format!("{:?}", sc.key));
    parts.join("+")
}

/// Mac-style label, e.g. "⌘⇧9" ("" when off).
pub fn label(accel: &str) -> String {
    let Some(sc) = parse(accel) else {
        return String::new();
    };
    let mut s = String::new();
    for (m, n) in [
        (Modifiers::CONTROL, "⌃"),
        (Modifiers::ALT, "⌥"),
        (Modifiers::SHIFT, "⇧"),
        (Modifiers::SUPER, "⌘"),
    ] {
        if sc.mods.contains(m) {
            s.push_str(n);
        }
    }
    s.push_str(&key_label(&format!("{:?}", sc.key)));
    s
}

fn key_label(code: &str) -> String {
    if let Some(d) = code.strip_prefix("Digit") {
        return d.into();
    }
    if let Some(k) = code.strip_prefix("Key") {
        return k.into();
    }
    if let Some(n) = code.strip_prefix("Numpad") {
        return format!("Num {n}");
    }
    match code {
        "Space" => "Space",
        "Enter" => "↩",
        "Tab" => "⇥",
        "Backspace" => "⌫",
        "Delete" => "⌦",
        "Escape" => "⎋",
        "ArrowUp" => "↑",
        "ArrowDown" => "↓",
        "ArrowLeft" => "←",
        "ArrowRight" => "→",
        "Home" => "↖",
        "End" => "↘",
        "PageUp" => "⇞",
        "PageDown" => "⇟",
        "Minus" => "-",
        "Equal" => "=",
        "BracketLeft" => "[",
        "BracketRight" => "]",
        "Backslash" => "\\",
        "Semicolon" => ";",
        "Quote" => "'",
        "Comma" => ",",
        "Period" => ".",
        "Slash" => "/",
        "Backquote" => "`",
        other => other,
    }
    .into()
}

/// Label of an action's current shortcut ("" when off).
pub fn label_of(action: Action) -> String {
    lock(&STATE).accels[action.index()]
        .as_deref()
        .map(label)
        .unwrap_or_default()
}

/// Every action with its shortcut, for the UI.
pub fn describe() -> Value {
    let st = lock(&STATE);
    let list: Vec<Value> = ACTIONS
        .into_iter()
        .map(|a| {
            let accel = st.accels[a.index()].clone();
            json!({
                "action": a.key(),
                "accel": accel,
                "label": accel.as_deref().map(label).unwrap_or_default(),
                "default_label": label(a.default_accel()),
                "is_default": accel.as_deref().and_then(parse) == parse(a.default_accel()),
            })
        })
        .collect();
    Value::Array(list)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_and_canonical_form() {
        assert_eq!(label("Cmd+Shift+Digit9"), "⇧⌘9");
        assert_eq!(label("Shift+Cmd+KeyR"), "⇧⌘R");
        assert_eq!(label("Ctrl+Alt+F5"), "⌃⌥F5");
        assert_eq!(label("Alt+Cmd+ArrowUp"), "⌥⌘↑");
        assert_eq!(label("Cmd+BracketLeft"), "⌘[");
        assert_eq!(label("nonsense+Foo"), "");
        assert_eq!(
            canonical(&parse("Shift+Cmd+KeyR").unwrap()),
            "Shift+Cmd+KeyR"
        );
        assert_eq!(
            canonical(&parse("Cmd+Ctrl+Alt+Shift+Digit1").unwrap()),
            "Ctrl+Alt+Shift+Cmd+Digit1"
        );
        for a in ACTIONS {
            assert!(parse(a.default_accel()).is_some());
        }
        for r in RESERVED {
            assert!(parse(r).is_some(), "{r}");
        }
    }
}
