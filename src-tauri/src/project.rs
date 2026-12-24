//! Cuecast projects. Every recording is saved as a project: a `<Title>.cuecast`
//! package (one item in Finder) holding the recorded video, the microphone and
//! system audio as separate tracks, and `project.json`. A project can be
//! exported later, as often as needed, at any quality and with any volumes.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub const EXT: &str = "cuecast";
const META: &str = "project.json";
pub const MIC_FILE: &str = "microphone.m4a";
pub const SYSTEM_FILE: &str = "system-audio.m4a";

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default)]
pub struct Project {
    pub version: u32,
    pub title: String,
    /// RFC 3339 time the recording started.
    pub created: String,
    /// "recording" | "ready" | "recovered"
    pub state: String,
    /// The recorded video, relative to the project folder.
    pub video: String,
    /// Separately recorded microphone / system audio (relative), lined up with the video.
    pub microphone: Option<String>,
    pub system_audio: Option<String>,
    /// Volumes the video's own audio was mixed at (1.0 = 100 %).
    pub mic_volume: f64,
    pub system_volume: f64,
    /// True when every recorded audio source is kept separately in full, so
    /// exports can use other volumes.
    pub volumes_adjustable: bool,
    /// The microphone could not be mixed into the video (it is only in
    /// `microphone`), so every export has to add it.
    pub mic_missing_in_video: bool,
    /// Seconds the voice is played later than `microphone` holds it, so it matches
    /// the camera picture. The video's own audio already includes this.
    pub mic_delay: f64,
    pub duration: f64,
    pub width: f64,
    pub height: f64,
}

/// Creates a new, empty project in `dir` and returns the path its video will be recorded to.
pub fn create(dir: &Path, format: &str) -> Result<PathBuf, String> {
    let ext = if format == "mov" { "mov" } else { "mp4" };
    let stamp = chrono::Local::now().format("%Y-%m-%d at %H.%M.%S");
    let mut title = format!("Cuecast {stamp}");
    let mut i = 2;
    while dir.join(format!("{title}.{EXT}")).exists() || dir.join(format!("{title}.mp4")).exists() {
        title = format!("Cuecast {stamp} ({i})");
        i += 1;
    }
    let pdir = dir.join(format!("{title}.{EXT}"));
    std::fs::create_dir_all(&pdir).map_err(|e| format!("Couldn’t create the project: {e}"))?;
    let video = format!("recording.{ext}");
    save(
        &pdir,
        &Project {
            version: 1,
            title,
            created: chrono::Local::now().to_rfc3339(),
            state: "recording".into(),
            video: video.clone(),
            mic_volume: 1.0,
            system_volume: 1.0,
            ..Default::default()
        },
    )?;
    Ok(pdir.join(video))
}

/// The project a file belongs to (its `.cuecast` folder), if any.
pub fn dir_of(path: &Path) -> Option<PathBuf> {
    path.ancestors()
        .find(|p| is_project_dir(p))
        .map(Path::to_path_buf)
}

pub fn is_project_dir(p: &Path) -> bool {
    // The disk ignores letter case, so ".Cuecast" is a project too.
    p.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case(EXT))
        && p.is_dir()
}

pub fn load(dir: &Path) -> Option<Project> {
    let text = std::fs::read_to_string(dir.join(META)).ok()?;
    let mut p: Project = serde_json::from_str(&text).ok()?;
    if p.title.is_empty() {
        p.title = title_of(dir);
    }
    if p.video.is_empty() {
        p.video = find_video(dir)?;
    }
    Some(p)
}

/// Like [`load`], but also works for a project whose `project.json` is missing.
pub fn load_or_guess(dir: &Path) -> Option<Project> {
    load(dir).or_else(|| {
        Some(Project {
            version: 1,
            title: title_of(dir),
            state: "ready".into(),
            video: find_video(dir)?,
            mic_volume: 1.0,
            system_volume: 1.0,
            ..Default::default()
        })
    })
}

pub fn title_of(dir: &Path) -> String {
    dir.file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default()
}

fn find_video(dir: &Path) -> Option<String> {
    ["recording.mp4", "recording.mov"]
        .into_iter()
        .find(|n| dir.join(n).exists())
        .map(String::from)
}

/// Writes `project.json` (atomically).
pub fn save(dir: &Path, p: &Project) -> Result<(), String> {
    let text = serde_json::to_string_pretty(p).map_err(|e| e.to_string())?;
    let tmp = dir.join(".project.json.tmp");
    std::fs::write(&tmp, text).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, dir.join(META)).map_err(|e| e.to_string())
}

/// Updates `project.json` of the project `video` belongs to.
pub fn update(video: &Path, f: impl FnOnce(&mut Project)) {
    let Some(dir) = dir_of(video) else { return };
    let Some(mut p) = load_or_guess(&dir) else {
        return;
    };
    f(&mut p);
    if let Err(e) = save(&dir, &p) {
        log::warn!("could not update the project: {e}");
    }
}
