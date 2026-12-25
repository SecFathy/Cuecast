<div align="center">

<img src="docs/cover.jpg" alt="Cuecast: screen recording and teleprompter app" width="100%">

<br><br>

<img src="docs/icon.png" alt="" width="96">

# Cuecast

**Record your screen. Read your script. Nobody sees the script.**

A native macOS screen recorder for teachers and creators, with a teleprompter that never shows up in the video.

![macOS 15+](https://img.shields.io/badge/macOS-15%2B-6d3ae8?style=for-the-badge&logo=apple&logoColor=white)
![Rust](https://img.shields.io/badge/Rust-2021-1c1a24?style=for-the-badge&logo=rust&logoColor=white)
![Tauri 2](https://img.shields.io/badge/Tauri-2-24c8db?style=for-the-badge&logo=tauri&logoColor=white)
![Universal](https://img.shields.io/badge/Apple_Silicon_%2B_Intel-universal-9b5cf6?style=for-the-badge)
![MIT license](https://img.shields.io/badge/License-MIT-22b455?style=for-the-badge)

[Features](#features) · [Install](#install) · [Course mode](#course-mode) · [AI apps](#control-it-from-claude-codex-or-opencode) · [Export speed](#export-speed) · [Shortcuts](#shortcuts) · [How it works](#how-it-works) · [Build & release](#build--release) · [Contributing](#contributing) · [Contributors](#contributors)

</div>

---

## Why Cuecast

| | |
|---|---|
| **A hidden teleprompter** | Your script scrolls on screen while you talk. It is left out of the recording in every mode. |
| **Sound you can fix later** | The microphone and system audio are kept as separate tracks. Change either volume when you export, without recording again. |
| **Hard to lose a recording** | Long recordings are written in 5-minute chunks. After a crash or power loss, Cuecast recovers what was saved, so you lose at most the last chunk. |
| **Built for courses** | Record a lesson, name it, and it's exported into its course, and uploaded to Google Drive if you want. |
| **Works with your AI app** | Claude, Codex or OpenCode can record, write the script, export and publish for you. |
| **In English or Arabic** | The whole app, including the recording bar, teleprompter and menu bar, with a right-to-left layout in Arabic. |

## Features

### Record

- **A display, a window or an area**, with 16:9, 4:3, 1:1 and 9:16 presets for areas. Window recordings with the camera on follow the window when you move it.
- **Camera bubble**: circle, rounded or wide, resizable and mirrored. Drag it anywhere; it's part of the video.
- **Pause and resume** without re-encoding. Paused time is cut out of the final video.
- **Recorder bar**: choose what to record, the camera, the microphone and system audio, and start, all from a small bar that floats over your other apps.
- **Recording bar** with timer, pause, stop, restart, discard and teleprompter controls, plus a menu bar icon and an optional 3 or 5 second countdown.
- **Extras**: highlight clicks, show or hide the cursor, and hide desktop icons while you record.
- **Stays out of the way**: open at login, hidden, and keep Cuecast in the menu bar, the Dock or both.
- **English or Arabic**, with a full right-to-left layout. It follows your Mac's language, or pick one in Settings.
- **Profiles**: save your setup as a named profile, like “YouTube channel” or “High quality”, and switch to it in one click from the Record page or **File › Profiles**. A profile sets only the parts you choose (quality, sound, camera, recording options, what to record, teleprompter look, export, YouTube channel and privacy), and Settings shows when you've changed something since.

### Teleprompter

<img src="docs/teleprompter.png" alt="The Teleprompter page, with a script editor and settings for text size, speed and spacing" width="100%">

- Smooth automatic scrolling that can start with the recording, and a reading guide for the current line
- Adjustable speed, size, spacing, opacity and alignment, plus mirrored text for glass rigs
- `**highlight**` important words, and see the estimated speaking time as you write

### Sound

- **Microphone and system audio**, together or separately, each from 0 to 200 %
- **Live levels** with a "sounds good / too quiet / too loud" check, and a warning if the microphone goes silent while recording
- **Microphone backup** for devices, including the built-in MacBook microphone, that macOS can drop when system audio is on

### Projects and export

Every recording is a `.cuecast` project: one item in Finder that holds the video and its separate audio tracks. Export it as often as you like.

| Export quality | Size |
|---|---|
| **Original** | Same as the recording |
| **High** | Up to 1080p |
| **Medium** | Up to 720p |
| **Low** | Up to 540p |

Choose H.264 to play anywhere, or HEVC for smaller files. Record at 30 or 60 fps, up to your display's native resolution.

### Publish to YouTube

In the export window, press **YouTube…**, choose the channel, write the title and description, and choose who can watch. Cuecast exports the recording, uploads it and shows the progress in the Library.

- Add as many channels as you like. Google signs in one at a time and asks which one to use.
- New uploads start as **Private** unless you change it.
- Interrupted uploads continue where they stopped, even after quitting.

It needs the one-time [Google setup](#google-setup).

### Control it from Claude, Codex or OpenCode

Ask your AI app to record, write the teleprompter script, export, add a tutorial to a course or upload to YouTube, and it does it in Cuecast. Recordings still show the countdown and the recording bar.

1. In Cuecast, open **Settings → AI apps** and turn on **Let AI apps control Cuecast**.
2. Press **Copy Command** next to your app and run it in Terminal, or **Copy Config** for Claude Desktop. Then start a new session.

| App | Command |
|---|---|
| Claude Code | `claude mcp add --scope user cuecast -- /Applications/Cuecast.app/Contents/MacOS/cuecast --mcp` |
| Codex | `codex mcp add cuecast -- /Applications/Cuecast.app/Contents/MacOS/cuecast --mcp` |
| OpenCode | `opencode mcp add --global cuecast -- /Applications/Cuecast.app/Contents/MacOS/cuecast --mcp` |

For Claude Desktop, add this inside `"mcpServers"` in its config file, then restart it:

```json
"cuecast": { "command": "/Applications/Cuecast.app/Contents/MacOS/cuecast", "args": ["--mcp"] }
```

Things to ask:

- *"Write a teleprompter script about Git branches, then start recording my main screen."*
- *"Stop the recording and export it in high quality."*
- *"Upload my last recording to YouTube as unlisted, titled Lesson 3."*
- *"Switch Cuecast to Arabic and hide its Dock icon."*

Cuecast includes an [MCP](https://modelcontextprotocol.io) server with 42 tools that cover the whole app: recording, the teleprompter, profiles, every setting (including the language, menu bar and Dock icons, Open at Login and the recordings folder), exports, courses, Google sign-in, YouTube and app actions such as quitting. Any app that supports local MCP servers can use it. Only apps running under your macOS account can connect, and only while the switch is on. An AI app can turn the switch off, but only you can turn it on. Every tool answers within 60 seconds.

### Export speed

How long a **60-second, 60 fps recording** takes to export on an Apple M5 Max:

| Export | From 1080p | From 4K |
|---|---|---|
| **Original** | instant | instant |
| **Original, new volumes** | 0.5 s (111×) | 0.8 s (71×) |
| **High** (1080p) | 8.0 s (8×) | 7.9 s (8×) |
| **High, new volumes** | 8.0 s (8×) | 8.0 s (8×) |
| **Medium** (720p) | 4.1 s (15×) | 5.1 s (12×) |
| **Low** (540p) | 4.0 s (15×) | 5.0 s (12×) |

8× means eight times faster than playing the video. HEVC takes as long as H.264 at High. Changing volumes adds almost nothing, because the sound is mixed without touching the picture.

<details>
<summary><b>How it was measured, and how to run it on your Mac</b></summary>

<br>

```bash
brew install ffmpeg
scripts/bench-export.py --seconds 60 --runs 5
```

The script makes synthetic recordings (1080p60 H.264 and 4K60 HEVC, with microphone and system audio), exports them with the app's own export code, checks that each video is complete, and prints this table. It uses a temporary folder, so your recordings aren't touched.

Results are the median of 5 runs on an M5 Max with 48 GB, macOS 27.2.1, on AC power. Other Macs will differ: High, Medium and Low depend mostly on the chip's video encoder. "Original" is instant when you export to the same disk.

</details>

### Safe by design

- Quitting or logging out saves the recording first
- Sleep, screen lock or switching user pauses it
- Recording stops safely when the disk is nearly full
- Unfinished recordings are recovered and joined the next time you open Cuecast
- Interrupted uploads continue where they stopped, and never upload a second copy
- AI apps can't turn their own access on, and can only pick a recordings folder of its own, never your home or system folders

## Course mode

<img src="docs/courses.png" alt="The Courses page, with one course uploaded to Google Drive and one saved on this Mac" width="100%">

A separate space for tutorials. Recordings you make outside it work as usual.

```mermaid
flowchart LR
    A[Create a course] --> B[Record a tutorial]
    B --> C[Name it]
    C --> D[Export]
    D --> E[Saved on this Mac]
    D -. signed in .-> F[Uploaded to the course's Drive folder]
```

**Google Drive is optional.** Without it, tutorials are saved on your Mac. With it, they also upload to the folder you choose, and interrupted uploads continue where they stopped. Cuecast can only use the folders you pick and the files it uploads, and your sign-in is kept in the macOS Keychain.

### Google setup

<details>
<summary><b>One-time setup for Google Drive and YouTube</b></summary>

<br>

Google requires each app to have its own client file. Cuecast links to each step when you first sign in.

1. In Google Cloud, create a project and enable the **YouTube Data API v3** for YouTube, and the **Google Drive API** and **Google Picker API** for courses.
2. Set up the sign-in screen and publish it to production. While it's in testing, Google signs you out every 7 days.
3. Create a client of type **Desktop app**, download its JSON file, and choose it in Cuecast.

Until Google has verified your project, its sign-in page shows a warning for YouTube. YouTube allows 100 uploads a day per project.

To build the client in instead, set `CUECAST_GOOGLE_CLIENT_ID` and `CUECAST_GOOGLE_CLIENT_SECRET` when you build. Never commit the client file.

</details>

## Get started

### Install

**Download:** when a release is published, open the [latest release](https://github.com/SecFathy/Cuecast/releases/latest), download the `.dmg`, open it and drag Cuecast into Applications. Until then, use the install script below. Cuecast needs macOS 15 Sequoia or later. Release builds aren't notarized yet, so macOS blocks Cuecast the first time: try to open it once, then open System Settings → Privacy & Security and click **Open Anyway** next to Cuecast.

**Or build and install it in one step** (macOS 15 Sequoia or later). The script installs the Rust toolchain and the Tauri CLI if they're missing, updates Rust if it's too old, builds Cuecast and puts it in /Applications (or in ~/Applications if /Applications isn't writable):

```bash
curl -fsSL https://raw.githubusercontent.com/SecFathy/Cuecast/main/scripts/install.sh | bash
```

Run the same command again to update. From a clone, run `git pull` and then `scripts/install.sh`: the script builds the clone as it is.

Either way, open Cuecast from Spotlight or the Applications folder.

### Run from source

**You need** macOS 15 Sequoia or later, the [Rust toolchain](https://rustup.rs), Xcode Command Line Tools and the Tauri CLI.

```bash
xcode-select --install                        # if you don't have the tools yet
cargo install tauri-cli --version "^2" --locked

git clone https://github.com/SecFathy/Cuecast.git
cd Cuecast/src-tauri
cargo tauri dev
```

### After installing

- **Open at login:** turn it on in **Settings → General**, or from the menu bar icon. Cuecast then opens hidden in the menu bar each time you log in.
- **Menu bar or Dock:** choose where Cuecast's icon appears in **Settings → General**. One of them always stays on.
- **Language:** **Settings → Language** follows your Mac, or picks English or العربية. It changes right away, without restarting.

### First recording

The first time you record, macOS asks for **Screen & System Audio Recording**, **Microphone** and **Camera** access. After you allow screen recording, quit and reopen Cuecast. Builds that aren't signed with a Developer ID, including the release DMG and the install script, ask again after each update.

## Shortcuts

| Action | Default |
|---|---|
| Start or stop recording | <kbd>⇧</kbd> <kbd>⌘</kbd> <kbd>9</kbd> |
| Pause or resume | <kbd>⇧</kbd> <kbd>⌘</kbd> <kbd>8</kbd> |
| Play or pause the teleprompter | <kbd>⇧</kbd> <kbd>⌘</kbd> <kbd>0</kbd> |

Change or turn off any of them in **Settings → Keyboard shortcuts**. The pause and teleprompter shortcuts are only active while you record.

In the teleprompter, <kbd>Space</kbd> plays or pauses, <kbd>↑</kbd> <kbd>↓</kbd> change the speed, and <kbd>Home</kbd> starts over.

## How it works

Cuecast is Rust talking directly to Apple's frameworks, with a small HTML, CSS and JavaScript interface and no web framework.

```mermaid
flowchart LR
    S[Display, window or area] --> K[ScreenCaptureKit]
    C[Camera bubble] --> K
    A[Mic + system audio] --> K
    T[Teleprompter] -. excluded .-x K
    K --> H[5-minute chunks]
    H --> P[.cuecast project]
    P --> X[MP4 or MOV export]
```

<details>
<summary><b>Technical details</b></summary>

<br>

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
| AI apps (MCP) | `cuecast --mcp` speaks MCP over stdin/stdout and forwards tool calls to the running app through a Unix socket (mode 0600, peer uid checked) that exists only while the setting is on. Recording starts through the main window, so the usual checks, countdown and recording bar apply |
| Open at login | `SMAppService.mainApp`, so Cuecast is listed in System Settings → General → Login Items. A login launch is recognised from the launch Apple event (`keyAELaunchedAsLogInItem`): the window stays hidden and the camera, mic meter and thumbnails wait until it's first shown |
| Menu bar and Dock | the tray icon's visibility and the app's activation policy (`Regular` or `Accessory`), applied at launch and when the setting changes |
| Languages | `ui/i18n.js` translates the windows from an English-to-Arabic dictionary and sets `dir="rtl"`; CSS uses logical properties so one stylesheet serves both directions. Menu bar items come from `i18n.rs`. "System" uses the first supported language in `NSLocale.preferredLanguages` |
| Google Drive and YouTube | OAuth in the browser with PKCE and a loopback redirect; Drive is limited to `drive.file`, YouTube to `youtube.upload` and `youtube.readonly`; the `openid` scope only identifies the Google account, so signing out withdraws Google's permission once no other sign-in uses that account; resumable uploads, one at a time, sent only to Google's own upload hosts; refresh tokens are stored in the Keychain |

</details>

<details>
<summary><b>Project layout</b></summary>

<br>

```
src-tauri/src/
  main.rs       app, windows, commands, menu bar, recording and export flow
  capture.rs    ScreenCaptureKit engine: sources, thumbnails, recording
  media.rs      AVFoundation: devices, permissions, audio mix, export
  sideaudio.rs  separate microphone and system audio tracks
  ownmic.rs     backup microphone recording
  project.rs    .cuecast projects
  courses.rs    course mode and Google Drive
  youtube.rs    publishing to YouTube
  google.rs     shared Google sign-in and resumable uploads
  mcp.rs        MCP server for Claude, Codex and OpenCode
  login.rs      Open at Login (SMAppService) and login-launch detection
  i18n.rs       language choice and menu bar translations
  shortcuts.rs  global keyboard shortcuts
  native.rs     AppKit window helpers: overlay levels, capture exclusion
  desktop.rs    hide and restore desktop icons
ui/             main window, camera, teleprompter, recording bar, area, countdown
  i18n.js       translations and right-to-left layout
scripts/        install, release, license and benchmark tools
.github/        CI checks, and the release workflow that builds the DMG
```

</details>

## Build & release

```bash
cd src-tauri
rustup target add aarch64-apple-darwin x86_64-apple-darwin
cargo tauri build --target universal-apple-darwin
cargo test
```

The app and DMG are written to `target/universal-apple-darwin/release/bundle/`.

**GitHub releases:** push a tag that matches the version in `src-tauri/tauri.conf.json`, such as `v1.0.0`. The release workflow builds a universal DMG and attaches it to the release; tags with a `-`, such as `v1.1.0-beta.1`, become pre-releases. It can also be run by hand for an existing tag. These builds are ad-hoc signed; signed and notarized builds still come from `scripts/release.sh`.

### Updates

**Check for Updates…** reads `latest.json` from the [latest GitHub release](https://github.com/SecFathy/Cuecast/releases/latest). Set `CUECAST_UPDATE_URL` when you build to use another address. Debug builds only check when it's set.

Updates must be signed with the key that matches `plugins.updater.pubkey` in `src-tauri/tauri.conf.json`:

1. If you don't have the private key for the current `pubkey`, make a new pair with `cargo tauri signer generate -w ~/.tauri/cuecast-updater.key` and put the public key in `tauri.conf.json`. Copies built with the old key can't install updates signed with the new one.
2. Add the contents of the private key file as the repository secret `TAURI_SIGNING_PRIVATE_KEY`, and its password, if it has one, as `TAURI_SIGNING_PRIVATE_KEY_PASSWORD`.
3. Back the key up and never share it. Without it you can't ship updates to existing installs.

The release workflow then adds `Cuecast.app.tar.gz`, its `.sig` and `latest.json` to each release. Without the secret it skips them, and Cuecast says that no update information is available. Pre-releases aren't offered as updates.

To make the same files on your Mac, run `scripts/release.sh` with `CUECAST_UPDATE_URL=https://github.com/SecFathy/Cuecast/releases/latest/download/latest.json` and `CUECAST_DOWNLOAD_BASE=https://github.com/SecFathy/Cuecast/releases/download/<tag>/`, then attach all three to the release.

Builds without a Developer ID make macOS [ask for permissions again](#first-recording) after each update.

<details>
<summary><b>Releasing to other Macs</b></summary>

<br>

The default build is ad-hoc signed (hardened runtime + camera/microphone entitlements from
`src-tauri/Cuecast.entitlements`). That is fine on your own Mac, but other Macs will block it, and
macOS asks for permissions again after every update. For distribution, sign and notarize with an
Apple Developer ID: in `tauri.conf.json` set `bundle.macOS.signingIdentity` to
`"Developer ID Application: Your Name (TEAMID)"`, then build with `APPLE_ID`, `APPLE_PASSWORD`
(app-specific password) and `APPLE_TEAM_ID` set. Tauri notarizes and staples the app. Check with
`spctl -a -vv Cuecast.app`. Bump `bundle.macOS.bundleVersion` for every release.

Run `scripts/release.sh` for all of this in one step (sign, notarize the app and the DMG, verify,
and, with `CUECAST_UPDATE_URL` set, produce the [update files](#updates)).

`scripts/gen-licenses.py` regenerates `THIRD_PARTY_LICENSES.txt` (bundled, shown in Settings → Support).

</details>

<details>
<summary><b>Headless test recordings (debug builds only)</b></summary>

<br>

`CUECAST_SELFTEST=display|window|area target/debug/cuecast` records for 4 seconds and prints the result. These options are compiled out of release builds.

| Option | Effect |
|---|---|
| `CUECAST_SELFTEST_DIR=<folder>` | Keep test recordings and settings in their own folder |
| `CUECAST_SELFTEST_PAUSE=1` | Pause and resume |
| `CUECAST_SELFTEST_QUIT=1` | Quit while recording |
| `CUECAST_SELFTEST_RES=720` | Limit the resolution |
| `CUECAST_SELFTEST_NOPROMPTER=1` | Don't show the teleprompter |

</details>

## Troubleshooting

| Problem | Fix |
|---|---|
| Screen recording is allowed but doesn't start | Quit and reopen Cuecast after allowing it |
| Permissions are asked for again after an update | Expected with the default signing. A Developer ID build avoids it |
| Desktop icons are still hidden | Reopen Cuecast, or run `defaults delete com.apple.finder CreateDesktop; killall Finder` |
| Cuecast doesn't open at login | **Settings → General** may say it needs approval: press **Open Login Items** and allow Cuecast. It must run from the Applications folder |
| Cuecast's icon is gone | It may be hidden from the menu bar or the Dock in **Settings → General**. Open Cuecast from Spotlight to change it |
| An AI app can't see Cuecast | Turn on **Settings → AI apps**, then start a new session in the AI app. Cuecast opens itself if it isn't running |
| Anything else | **Settings → Support → Show Logs**, or open `~/Library/Logs/app.cuecast.recorder/Cuecast.log` |

## Contributing

Issues and pull requests are welcome. Before opening a pull request, run the same checks as CI:

```bash
cd src-tauri
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

New interface text needs an Arabic entry in `ui/i18n.js`; text built in JavaScript goes through `tr()`. Record what changed under **Unreleased** in [CHANGELOG.md](CHANGELOG.md).

## Contributors

Thanks to everyone who helped build Cuecast.

<a href="https://github.com/SecFathy/Cuecast/graphs/contributors">
  <img src="https://contrib.rocks/image?repo=SecFathy/Cuecast" alt="Cuecast contributors">
</a>

## License

Cuecast is open source under the [MIT License](LICENSE).

## Acknowledgements

Built with [Tauri](https://tauri.app) and [objc2](https://github.com/madsmtm/objc2). Licenses for the open-source software Cuecast uses are in [THIRD_PARTY_LICENSES.txt](THIRD_PARTY_LICENSES.txt).

<div align="center">
<br>
<sub>Made for people who teach.</sub>
</div>
