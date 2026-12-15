# Cuecast

A modern macOS screen recorder built in **Rust** (Tauri 2 + ScreenCaptureKit), made for teachers and creators.

## Features

- **Record anything**: a full display, a single window, or a custom area (drag, resize, aspect presets 16:9 / 4:3 / 1:1 / 9:16).
- **Camera bubble**: floating circle, rounded or wide shape, resizable, mirrored. Drag it anywhere. It is part of the video.
- **Microphone**: pick any input device, with a live level meter. You can also turn the mic off.
- **System audio**: on or off. When both are on, mic and system audio are mixed into a single AAC track.
- **Hide desktop icons** while recording (off by default; it briefly restarts Finder). They are restored afterwards, including after a crash. To restore them by hand: `defaults delete com.apple.finder CreateDesktop; killall Finder`.
- **Teleprompter** for teachers. It is **never captured** in the recording, in every mode.
  - Smooth auto-scroll, a reading-guide line, adjustable speed, size, spacing, opacity and alignment, and mirror mode
  - `**highlight**` words, Space to play/pause, ↑/↓ for speed, trackpad scroll, Home to restart
  - Can start scrolling automatically when recording begins
- Countdown (3 or 5 s), a floating recording HUD (timer, stop, restart, discard, prompter controls), and a menu-bar icon.
- **Pause / resume** while recording (HUD button, menu bar, or **⌘⇧8**). Paused time is cut out of the final video, without re-encoding.
- Global shortcuts: **⌘⇧9** start/stop (press again during the countdown to cancel) · **⌘⇧8** pause/resume · **⌘⇧0** play/pause the teleprompter. ⌘⇧8 and ⌘⇧0 are only claimed while recording.
- **Quality presets** (Maximum, High, Balanced, Small, Custom) with a resolution cap (Native, 4K, 1440p, 1080p, 720p).
- **Safe by design**:
  - quitting (⌘Q, Dock, logout) during a recording saves it first
  - long recordings are written in seamless 5-minute chunks, so a crash or power loss costs at most the last chunk; leftovers are recovered and joined on the next launch
  - the Mac going to sleep, switching user or locking the screen pauses the recording
  - recording stops safely when the disk is nearly full
- **Every recording is a project** (`<Title>.cuecast`, one item in Finder): the video plus the microphone and system audio kept as separate tracks. Export it any time from the Library as **Original**, **High** (1080p), **Medium** (720p) or **Low** (540p), in H.264 (plays everywhere) or HEVC (smaller), with new mic / system-audio volumes. Double-click a project in Finder to export it.
- **Live audio levels**: a waveform of your microphone on the Record page (with a "sounds good / too quiet / too loud" check) and in the recording bar, which warns if the mic goes silent.
- **Separate volumes** for the microphone and system audio (0–200 %, or muted), in Record → Microphone.
- **Window + camera** recordings follow the window when you move it (the bubble moves with it).
- Only one copy of Cuecast runs at a time; the recording bar hands keyboard focus back to the app you're presenting.
- Library with thumbnails, durations, play, reveal in Finder, and delete.
- Output as MP4 or MOV, H.264 or HEVC, at 30 or 60 fps, at native Retina resolution, with an option to highlight clicks.

## Requirements

macOS 15 Sequoia or later (it uses `SCRecordingOutput` and ScreenCaptureKit microphone capture). Apple Silicon or Intel (universal build).

## Build & run

```bash
cd src-tauri
cargo tauri dev          # run in development
cargo tauri build --target universal-apple-darwin
# → target/universal-apple-darwin/release/bundle/{macos/Cuecast.app, dmg/Cuecast_1.0.0_universal.dmg}
```

### Releasing to other Macs

The default build is ad-hoc signed (hardened runtime + camera/microphone entitlements from
`src-tauri/Cuecast.entitlements`). That is fine on your own Mac, but other Macs will block it, and
macOS asks for permissions again after every update. For distribution, sign and notarize with an
Apple Developer ID: in `tauri.conf.json` set `bundle.macOS.signingIdentity` to
`"Developer ID Application: Your Name (TEAMID)"`, then build with `APPLE_ID`, `APPLE_PASSWORD`
(app-specific password) and `APPLE_TEAM_ID` set. Tauri notarizes and staples the app. Check with
`spctl -a -vv Cuecast.app`. Bump `bundle.macOS.bundleVersion` for every release.

Run `scripts/release.sh` for all of this in one step (sign, notarize the app and the DMG, verify,
and produce the auto-update feed). Settings → Support shows "Check for Updates" when the build was
made with `CUECAST_UPDATE_URL` set. The updater key is `~/.tauri/cuecast-updater.key`: back it up,
never share it. Without it you can't ship updates to existing installs.

`scripts/gen-licenses.py` regenerates `THIRD_PARTY_LICENSES.txt` (bundled, shown in Settings → Support).

### Logs

`~/Library/Logs/app.cuecast.recorder/Cuecast.log` (Settings → Support → Show Logs).

The first time you record, macOS asks for **Screen & System Audio Recording**, **Microphone** and **Camera** permission.
After you grant Screen Recording, quit and reopen Cuecast.

Diagnostics (debug builds only; compiled out of release builds): `CUECAST_SELFTEST=display|window|area target/debug/cuecast` records 4 seconds headlessly and prints the result. Options: `CUECAST_SELFTEST_PAUSE=1` (pause/resume), `CUECAST_SELFTEST_QUIT=1` (quit while recording), `CUECAST_SELFTEST_RES=720` (quality cap), `CUECAST_SELFTEST_NOPROMPTER=1`.

## How it works

| Piece | Implementation |
|---|---|
| Capture | `SCStream` + `SCRecordingOutput` writes directly to the movie file (hardware encoding) |
| Excluding the teleprompter | `SCContentFilter(display:excludingApplications:[Cuecast] exceptingWindows:[camera])`, plus `NSWindowSharingNone` |
| Area | `SCStreamConfiguration.sourceRect` at the display's native pixel scale |
| Window + camera | the display is filtered to *only* the target window and the camera bubble, then cropped to the window |
| Pause / resume | pausing removes the `SCRecordingOutput` (finalizing a segment) while the stream keeps running; resuming attaches a new one. On stop, segments are joined with `AVMutableComposition` + passthrough export |
| Audio mix | `AVAssetReaderAudioMixOutput` → AAC, video passthrough (lossless, fast), only if a file contains more than one audio track |
| Crash safety | every 5 min a second `SCStream` starts the next chunk while the first still records (~0.6 s overlap); the seam is found by cross-correlating the shared audio and snapped to the AAC packet grid (±10 ms) |
| Volumes | `SCRecordingOutput` always writes one pre-mixed audio track, so when a volume isn't 100 % the same stream's separate system-audio and microphone buffers are also saved (hidden `.m4a` files). On save they're lined up with the movie by matching against its audio (sample-exact), mixed at the chosen volumes (soft limiter above 100 %) and the audio track is replaced; video is copied untouched. If anything fails the original mix is kept. No audio driver needed. |
| Microphone backup | With system audio on, ScreenCaptureKit delivers no microphone audio from some devices (e.g. the built-in MacBook mic). Whenever system audio and a mic are both recorded, Cuecast also records the mic itself (`AVCaptureSession`, host clock) and, if the screen recorder's mic is missing, mixes that recording into the video, timed from the first video frame. It also rescues the mic when the screen recorder can't start it. |
| Projects | `project.json` + `recording.mp4` + `microphone.m4a` / `system-audio.m4a`, each separate track joined across pauses and chunks so it lines up with the video (±2 ms). Export re-encodes with `AVAssetWriter` (size cap by orientation, never upscaled, bit rate scaled to the size), mixing the separate tracks when volumes change; "Original" with unchanged volumes is a plain copy. |
| Window follow | when the window stops moving, the next chunk is aimed at its new frame (ScreenCaptureKit ends a recording output if a live stream is reconfigured) |
| Desktop icons | Finder's `CreateDesktop` preference, restored on stop, on quit and on the next launch after a crash |

```
src-tauri/src/
  main.rs      app, windows, commands, tray, shortcuts, recording flow
  capture.rs   ScreenCaptureKit engine (sources, thumbnails, recording)
  media.rs     AVFoundation: devices, permissions, audio mix, video thumbnails
  native.rs    AppKit window helpers (overlay levels, capture exclusion)
  desktop.rs   hide/restore desktop icons
ui/            index.html (studio), camera, prompter, hud, area, countdown, frame
```
