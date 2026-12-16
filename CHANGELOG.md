# Changelog

Notable changes to Cuecast, newest first. The app version is still 1.0.0 and no version has been released yet, so entries are grouped by date.

## Unreleased

### Added
- **Publish to YouTube** from the export window: choose the channel, title, description, who can watch and whether it's made for kids. Uploads start as Private unless you change it.
- Several YouTube channels, each with its own sign-in.
- A "YouTube uploads" list in the Library with progress, Cancel, Retry, Watch and Edit in Studio. Interrupted uploads continue where they stopped.
- This changelog.

### Changed
- Google Drive and YouTube share the same sign-in and upload code, and one Google setup guide.

## 2026-12-15

### Added
- **Course mode**: record tutorials into courses, with optional Google Drive upload to a folder you choose.
- **Custom keyboard shortcuts**: change or turn off any of them in Settings.
- **Projects**: every recording keeps its video and separate microphone and system audio tracks, and can be exported again at Original, High, Medium or Low quality, in H.264 or HEVC, with new volumes.
- Live microphone level, and a warning when the microphone is silent.
- Export benchmark script, with results in the README.
- MIT license, automatic checks on GitHub, and a new README with cover and screenshots.

### Changed
- Light theme and new app icon.

### Fixed
- Missing microphone sound when system audio was on, including with the built-in MacBook microphone.
- Separate audio tracks were 10–35 ms out of step with the video.
- A freeze while registering shortcuts and updating the menu bar.
- Several problems in crash recovery and audio mixing.

## 2026-12-14

### Added
- First version: display, window and area recording, camera bubble, hidden teleprompter, microphone and system audio with separate volumes, pause and resume, quality presets, crash-safe recording in 5-minute chunks, and update checks for builds that have an update address.
