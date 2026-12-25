# Changelog

Notable changes to Cuecast, newest first. From 1.0.0 on, entries are grouped by version; earlier ones by date.

## Unreleased

## 1.0.3 (2026-12-25)

### Added
- Recorder bar: a small floating bar to choose the screen, window or area, the camera, the microphone (with its live level) and system audio, and start recording without the main window. Open it with **Recorder bar** on the Record page or **Show Recorder Bar** in the menu bar.

### Changed
- A new app icon, and a matching menu bar icon.
- A new dark look: charcoal background, softly outlined cards, white main buttons and a red record dot, in every window.

### Fixed
- Cancelling an export, or quitting during one, could crash Cuecast or leave the export stuck on cancelling. It now always stops cleanly.
- When macOS drops its connection to Cuecast just as a recording starts, Cuecast tries again at once instead of waiting 15 seconds and showing an error.

## 1.0.2 (2026-12-25)

### Added
- The preview on the Record page is live, for screens, windows and areas. It shows what a recording would show: the camera bubble is included and Cuecast's own window isn't.
- Screens, windows and their small pictures refresh by themselves while the Record page is open.

### Fixed
- The camera no longer turns black or freezes in recordings. The microphone level on the Record page cut the camera off each time Cuecast's window became active; the two now work side by side, and the camera bubble reconnects by itself if it is ever cut off.
- Your voice now matches your lips in recordings with the camera. The camera picture always arrives a little after the sound (about 0.13 s with a built-in camera), so the voice is moved to match it, in exports with other volumes too.
- Recording waits for the camera's first picture, so a recording without a countdown no longer opens with a "Starting camera…" card.
- The camera bubble moves into the recorded screen or area if it was outside, where it was missing from the video without any warning.
- Losing the camera while recording no longer switches to a different camera or shows a message in the video, and it returns when the camera does. Turning the camera off and on again while recording works.
- When two cameras have similar names, the one you chose is used.
- Separately kept microphone and system audio stay in time when some audio is missing, for example after a device hiccup. Everything after the gap used to play too early.
- An export no longer reports success with a shortened video when the recording can't be read to the end, for example because its disk was disconnected. Cuecast now shows an error and keeps any earlier export. Mixing the audio while saving a recording has the same check, so it can't replace the recording with a shortened copy. (Abdelrahman Mohamed)
- When the microphone audio can't be added to the video, while saving or after a crash, it is kept in the project or as a separate audio file in the recordings folder instead of being deleted. (Abdelrahman Mohamed)
- Files of your own in the recordings folder with names such as "Song.mixing.wav" are no longer deleted when Cuecast opens. Only Cuecast's own unfinished files are.
- Quitting while a video is being exported asks first, and leaves no hidden unfinished files behind. If Cuecast is force-quit, they are removed the next time it opens.
- If a part of a recording can't be saved, Cuecast says so, and a damaged part goes to the Trash instead of being deleted. A slow disk gets more time to finish the last part.
- Cancelling at the very end of the countdown always cancels, and starting with the shortcut closes the area selector instead of recording under it.
- A camera that starts late is kept in time with the voice too, and a camera turned off stays available when the recorded window moves to another screen.
- The separate audio, and your voice in recordings with the camera, no longer fall slowly behind the video when the microphone's clock runs slightly fast.
- Tiny silences are no longer added to the separate audio when the microphone's clock runs slightly slow.
- "Original" exports of MOV recordings are saved as MOV, or properly converted when you choose MP4.
- Cancelling an upload no longer waits for a connection that has stopped answering, and changing a course's folder can't send an upload to the old one.
- Cancelling an upload while Google confirms its last piece says that the video may already be there, instead of only "Cancelled". Retry checks with Google first and doesn't upload it twice.
- AI apps can no longer pick the wrong YouTube channel when two have the same name.
- Errors and notices from recording, exporting, Google Drive and YouTube are shown in Arabic when Cuecast is in Arabic.
- Microphones and cameras plugged in or out while recording show up in the lists afterwards.
- The teleprompter's Play button starts right away when the teleprompter was hidden, and a second click no longer stops it.
- Opening a video that was moved or deleted shows a message, a camera that can't be turned on switches back off, closing the course form no longer stops another Google sign-in, and Cuecast says so when settings can't be saved.
- The install script no longer waits for the helper that AI apps use.
- Cuecast no longer says Screen Recording is denied when macOS refuses for a moment although it is allowed.
- An AI app can no longer change the recordings folder by itself: Cuecast shows you the folder and asks first. Nothing is created before you allow it, and the folder never changes during a recording.
- Updates must be signed for the exact version they claim to be.

## 1.0.1 (2026-12-17)

### Added
- Profiles: save your setup as a named profile, such as a YouTube channel's or a high-quality one, and switch to it in one click from the Record page or File › Profiles. Create, edit, update, rename and delete them in Settings → Profiles. A profile sets only the parts you choose, and AI apps can manage and apply profiles too.
- AI apps can now control everything in Cuecast: the language, menu bar and Dock icons, Open at Login and the recordings folder through `update_settings`, plus new tools to rename, delete and connect courses to Drive (`manage_course`), sign in to Google and import the client file (`google`), remove YouTube channels (`youtube_remove_channel`), and open folders, check for updates, relaunch or quit (`app`). They can turn their own access off, but only you can turn it on.
- **Check for Updates…** in the app menu, the menu bar icon and Settings → Support. It shows the release notes, then downloads, installs and reopens Cuecast. Cuecast also checks quietly, at most once a day, when its window first opens, and only shows a dot on Settings. Updating waits until recordings, exports and uploads to Google Drive and YouTube are finished. (Abdelrahman Mohamed)
- Settings… (⌘,) in the app menu. (Abdelrahman Mohamed)
- The release workflow publishes signed update files when the signing key is set. (Abdelrahman Mohamed)

### Fixed
- Recording an area from an AI app now works. The area was dropped before recording because it didn't say which display it was on; it now takes the display given, the current one or the main one, and must fit on it.

## 1.0.0 (2026-12-17)

### Added
- Arabic, with a right-to-left layout. Settings → Language follows the Mac or picks English or Arabic, and switches live. (Abdelrahman Mohamed)
- Open at Login, and the choice of showing Cuecast in the menu bar, the Dock or both. At login it opens hidden. (Abdelrahman Mohamed)
- A one-step install script, and a workflow that attaches a universal DMG to each GitHub release. (Abdelrahman Mohamed)
- **Control Cuecast from Claude, Codex or OpenCode**: a built-in MCP server lets AI apps record, pause, stop, write the teleprompter script, change settings and shortcuts, export, manage courses and upload to YouTube. It's off until you turn it on in Settings → AI apps, which has a copy button for each app.
- **Publish to YouTube** from the export window: choose the channel, title, description, who can watch and whether it's made for kids. Uploads start as Private unless you change it.
- Several YouTube channels, each with its own sign-in.
- A "YouTube uploads" list in the Library with progress, Cancel, Retry, Watch and Edit in Studio. Interrupted uploads continue where they stopped.
- This changelog.

### Changed
- Google Drive and YouTube share the same sign-in and upload code, and one Google setup guide.
- Google sign-in also asks for "openid", which only tells Cuecast which Google account each sign-in belongs to.

### Fixed
- Lint errors on current stable Rust that failed every CI run. (Abdelrahman Mohamed)
- Discarding or restarting during the countdown no longer throws away the next recording; it cancels the countdown.
- Choosing Quit while a recording was still starting could leave it unsaved.
- Two exports to the same file name no longer break each other.
- Settings saved at the same moment can no longer corrupt the settings file.
- When the disk is too full to join a long recording's parts, the extra parts are saved next to the project, where the Library shows them.
- Deleting a recording can no longer move a folder above the recordings folder to the Trash.
- YouTube descriptions are checked in bytes, as YouTube counts them, so long Arabic descriptions are caught before uploading.
- Uploads that keep failing now stop after about two minutes instead of retrying forever.
- Upload lists are written to disk safely, so a power cut can't empty them.
- Cancelling the countdown no longer shows a garbled error.
- Opening another export while one runs no longer loses track of the first.
- "Original" exports to another disk can be cancelled and show progress, and the free-space check counts the full size.
- Cuecast no longer freezes for a few seconds when the Mac sleeps during a recording.
- A recording that ends while it switches to a new chunk no longer leaves screen capture running.
- Changing a course's Drive folder stops its running uploads, so Retry sends them to the new folder.
- If the last piece of an upload went out but Google's answer was lost, Cuecast says so instead of uploading a second copy.
- Removing a Google sign-in withdraws its permission whenever no other sign-in uses the same Google account, and sign-ins Cuecast can't use are given back.
- Drive's daily limit and organization policies get their own messages.
- An expired YouTube sign-in is found before the export starts, not after.
- A deleted YouTube channel is reported as such, not as an expired sign-in.
- Uploads only go to Google's own upload addresses.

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
