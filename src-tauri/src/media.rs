//! AVFoundation helpers: capture devices, permissions, post-processing and
//! library thumbnails.
#![allow(deprecated)] // synchronous AVAsset APIs are fine on our worker threads

use std::path::{Path, PathBuf};
use std::sync::{mpsc, Mutex};
use std::time::Duration;

use base64::Engine;
use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::AllocAnyThread;
use objc2_app_kit::{NSBitmapImageFileType, NSBitmapImageRep};
use objc2_av_foundation::*;
use objc2_avf_audio::{
    AVEncoderBitRateKey, AVFormatIDKey, AVLinearPCMBitDepthKey, AVLinearPCMIsBigEndianKey,
    AVLinearPCMIsFloatKey, AVLinearPCMIsNonInterleaved, AVNumberOfChannelsKey, AVSampleRateKey,
};
use objc2_core_foundation::CGSize;
use objc2_core_graphics::{CGPreflightScreenCaptureAccess, CGRequestScreenCaptureAccess};
use objc2_core_media::{kCMPersistentTrackID_Invalid, kCMTimeZero, CMBlockBuffer, CMFormatDescription, CMSampleBuffer, CMTime, CMTimeRange};
use objc2_foundation::{NSArray, NSDictionary, NSNumber, NSString, NSURL};
use serde::Serialize;

use crate::capture::SendBox;

#[derive(Serialize, Clone, Debug)]
pub struct Device {
    pub id: String,
    pub name: String,
    /// Bluetooth devices (e.g. AirPods) drop to call-quality audio while recording.
    pub bluetooth: bool,
}

#[derive(Serialize, Clone, Debug)]
pub struct Devices {
    pub microphones: Vec<Device>,
    pub cameras: Vec<Device>,
}

fn discover(types: &[&AVCaptureDeviceType], media: Option<&AVMediaType>) -> Vec<Device> {
    unsafe {
        let types = NSArray::from_slice(types);
        let session = AVCaptureDeviceDiscoverySession::discoverySessionWithDeviceTypes_mediaType_position(
            &types,
            media,
            AVCaptureDevicePosition::Unspecified,
        );
        session
            .devices()
            .iter()
            .map(|d| Device {
                id: d.uniqueID().to_string(),
                name: d.localizedName().to_string(),
                bluetooth: matches!(&d.transportType().to_be_bytes(), b"blue" | b"blea"),
            })
            .collect()
    }
}

pub fn list_devices() -> Devices {
    unsafe {
        let microphones = discover(
            &[AVCaptureDeviceTypeMicrophone, AVCaptureDeviceTypeExternal],
            AVMediaTypeAudio,
        );
        let cameras = discover(
            &[
                AVCaptureDeviceTypeBuiltInWideAngleCamera,
                AVCaptureDeviceTypeContinuityCamera,
                AVCaptureDeviceTypeExternal,
            ],
            AVMediaTypeVideo,
        );
        Devices { microphones, cameras }
    }
}

#[derive(Serialize, Clone, Debug)]
pub struct Permissions {
    pub screen: bool,
    pub microphone: String,
    pub camera: String,
}

fn status_text(s: AVAuthorizationStatus) -> String {
    match s {
        AVAuthorizationStatus::Authorized => "granted",
        AVAuthorizationStatus::Denied => "denied",
        AVAuthorizationStatus::Restricted => "restricted",
        _ => "prompt",
    }
    .to_string()
}

pub fn permissions() -> Permissions {
    unsafe {
        Permissions {
            screen: CGPreflightScreenCaptureAccess(),
            microphone: AVMediaTypeAudio
                .map(|m| status_text(AVCaptureDevice::authorizationStatusForMediaType(m)))
                .unwrap_or_default(),
            camera: AVMediaTypeVideo
                .map(|m| status_text(AVCaptureDevice::authorizationStatusForMediaType(m)))
                .unwrap_or_default(),
        }
    }
}

pub fn request_permission(kind: &str) -> bool {
    match kind {
        "screen" => CGRequestScreenCaptureAccess(),
        "microphone" | "camera" => unsafe {
            let media = if kind == "camera" { AVMediaTypeVideo } else { AVMediaTypeAudio };
            let Some(media) = media else { return false };
            let (tx, rx) = mpsc::channel::<bool>();
            let tx = Mutex::new(Some(tx));
            let block = RcBlock::new(move |granted: objc2::runtime::Bool| {
                if let Some(tx) = tx.lock().unwrap_or_else(|p| p.into_inner()).take() {
                    let _ = tx.send(granted.as_bool());
                }
            });
            AVCaptureDevice::requestAccessForMediaType_completionHandler(media, &block);
            rx.recv_timeout(Duration::from_secs(120)).unwrap_or(false)
        },
        _ => false,
    }
}

pub(crate) fn file_url(path: &Path) -> Retained<NSURL> {
    NSURL::fileURLWithPath(&NSString::from_str(&path.to_string_lossy()))
}

pub(crate) fn num_u32(v: u32) -> Retained<AnyObject> {
    Retained::<AnyObject>::from(Retained::into_super(NSNumber::new_u32(v)))
}
pub(crate) fn num_f64(v: f64) -> Retained<AnyObject> {
    Retained::<AnyObject>::from(Retained::into_super(NSNumber::new_f64(v)))
}
fn num_bool(v: bool) -> Retained<AnyObject> {
    Retained::<AnyObject>::from(Retained::into_super(NSNumber::new_bool(v)))
}

pub(crate) fn settings_dict(
    pairs: &[(Option<&'static NSString>, Retained<AnyObject>)],
) -> Retained<NSDictionary<NSString, AnyObject>> {
    let mut keys: Vec<&NSString> = Vec::new();
    let mut vals: Vec<Retained<AnyObject>> = Vec::new();
    for (k, v) in pairs {
        if let Some(k) = k {
            keys.push(k);
            vals.push(v.clone());
        }
    }
    NSDictionary::from_retained_objects(&keys, &vals)
}

/// If the movie has more than one audio track (system audio + microphone),
/// mix them into a single AAC track so every player hears both. Video is
/// passed through untouched, so this is fast and lossless.
pub fn merge_audio_tracks(path: &Path) -> Result<bool, String> {
    unsafe {
        let asset = AVURLAsset::URLAssetWithURL_options(&file_url(path), None);
        let audio_type = AVMediaTypeAudio.ok_or("no audio type")?;
        let video_type = AVMediaTypeVideo.ok_or("no video type")?;
        let audio_tracks = asset.tracksWithMediaType(audio_type);
        if audio_tracks.count() < 2 {
            return Ok(false);
        }
        let video_tracks = asset.tracksWithMediaType(video_type);
        let video_track = video_tracks.firstObject().ok_or("Recording has no video track")?;

        let tmp = path.with_extension(format!(
            "mixing.{}",
            path.extension().and_then(|e| e.to_str()).unwrap_or("mp4")
        ));
        let _ = std::fs::remove_file(&tmp);

        let reader = AVAssetReader::assetReaderWithAsset_error(&asset).map_err(|e| e.localizedDescription().to_string())?;
        let video_out = AVAssetReaderTrackOutput::assetReaderTrackOutputWithTrack_outputSettings(&video_track, None);
        video_out.setAlwaysCopiesSampleData(false);
        reader.addOutput(&video_out);

        let pcm = settings_dict(&[
            (AVFormatIDKey, num_u32(u32::from_be_bytes(*b"lpcm"))),
            (AVSampleRateKey, num_f64(48_000.0)),
            (AVNumberOfChannelsKey, num_u32(2)),
            (AVLinearPCMBitDepthKey, num_u32(16)),
            (AVLinearPCMIsFloatKey, num_bool(false)),
            (AVLinearPCMIsBigEndianKey, num_bool(false)),
            (AVLinearPCMIsNonInterleaved, num_bool(false)),
        ]);
        let audio_out = AVAssetReaderAudioMixOutput::assetReaderAudioMixOutputWithAudioTracks_audioSettings(
            &audio_tracks,
            Some(&pcm),
        );
        reader.addOutput(&audio_out);

        let ftype = if path.extension().and_then(|e| e.to_str()) == Some("mov") {
            AVFileTypeQuickTimeMovie
        } else {
            AVFileTypeMPEG4
        }
        .ok_or("file type")?;
        let writer = AVAssetWriter::assetWriterWithURL_fileType_error(&file_url(&tmp), ftype)
            .map_err(|e| e.localizedDescription().to_string())?;

        let fmt_list = video_track.formatDescriptions();
        let hint: Option<&CMFormatDescription> = fmt_list
            .firstObject()
            .map(|o| &*(Retained::as_ptr(&o) as *const CMFormatDescription));
        let video_in = AVAssetWriterInput::assetWriterInputWithMediaType_outputSettings_sourceFormatHint(
            video_type, None, hint,
        );
        video_in.setTransform(video_track.preferredTransform());
        video_in.setExpectsMediaDataInRealTime(false);
        writer.addInput(&video_in);

        let aac = settings_dict(&[
            (AVFormatIDKey, num_u32(u32::from_be_bytes(*b"aac "))),
            (AVSampleRateKey, num_f64(48_000.0)),
            (AVNumberOfChannelsKey, num_u32(2)),
            (AVEncoderBitRateKey, num_u32(192_000)),
        ]);
        let audio_in = AVAssetWriterInput::assetWriterInputWithMediaType_outputSettings(audio_type, Some(&aac));
        audio_in.setExpectsMediaDataInRealTime(false);
        writer.addInput(&audio_in);

        if !reader.startReading() {
            return Err("Could not read recording for audio mixing".into());
        }
        if !writer.startWriting() {
            return Err("Could not write mixed recording".into());
        }
        writer.startSessionAtSourceTime(kCMTimeZero);

        let pump = |out: Retained<AVAssetReaderOutput>, input: Retained<AVAssetWriterInput>| {
            let out = SendBox(out);
            let input = SendBox(input);
            let writer = SendBox(writer.clone());
            let reader = SendBox(reader.clone());
            std::thread::spawn(move || {
                let (out, input, writer, reader) = (out, input, writer, reader);
                let alive = || {
                    writer.0.status() == AVAssetWriterStatus::Writing
                        && reader.0.status() == AVAssetReaderStatus::Reading
                };
                'samples: while let Some(buf) = out.0.copyNextSampleBuffer() {
                    // Never spin forever: bail out if the writer or reader failed.
                    while !input.0.isReadyForMoreMediaData() {
                        if !alive() {
                            break 'samples;
                        }
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    if !input.0.appendSampleBuffer(&buf) {
                        reader.0.cancelReading();
                        break;
                    }
                }
                input.0.markAsFinished();
            })
        };
        let t1 = pump(Retained::into_super(video_out), video_in);
        let t2 = pump(Retained::into_super(audio_out), audio_in);
        let _ = t1.join();
        let _ = t2.join();

        let (tx, rx) = mpsc::channel::<()>();
        let tx = Mutex::new(Some(tx));
        let block = RcBlock::new(move || {
            if let Some(tx) = tx.lock().unwrap_or_else(|p| p.into_inner()).take() {
                let _ = tx.send(());
            }
        });
        writer.finishWritingWithCompletionHandler(&block);
        if rx.recv_timeout(Duration::from_secs(600)).is_err() {
            writer.cancelWriting(); // stop writing before the temp file is removed
        }

        if writer.status() != AVAssetWriterStatus::Completed {
            let _ = std::fs::remove_file(&tmp);
            let msg = writer
                .error()
                .map(|e| e.localizedDescription().to_string())
                .unwrap_or_else(|| "unknown".into());
            return Err(format!("Audio mixing failed: {msg}"));
        }
        std::fs::rename(&tmp, path).map_err(|e| e.to_string())?;
        Ok(true)
    }
}

/// Best normalized cross-correlation of `tpl` inside `a`: (offset, score,
/// best score more than 3 ms away from it). A runner-up almost as good means
/// the match is ambiguous (e.g. a steady tone).
fn best_match(a: &[f32], tpl: &[f32]) -> (usize, f32, f32) {
    let len = tpl.len();
    if a.len() < len || len == 0 {
        return (0, -1.0, -1.0);
    }
    let ncc = |p: usize, step: usize| -> f32 {
        let (mut xy, mut xx, mut yy) = (0f32, 0f32, 0f32);
        let mut i = 0;
        while i < len {
            xy += a[p + i] * tpl[i];
            xx += a[p + i] * a[p + i];
            yy += tpl[i] * tpl[i];
            i += step;
        }
        if xx <= 0.0 || yy <= 0.0 { 0.0 } else { xy / (xx * yy).sqrt() }
    };
    let last = a.len() - len;
    let coarse: Vec<(usize, f32)> = (0..=last).step_by(4).map(|p| (p, ncc(p, 4))).collect();
    let mut best = coarse.iter().cloned().fold((0usize, -1f32), |b, c| if c.1 > b.1 { c } else { b });
    let (lo, hi) = (best.0.saturating_sub(8), (best.0 + 8).min(last));
    for p in lo..=hi {
        let c = ncc(p, 1);
        if c > best.1 {
            best = (p, c);
        }
    }
    let far = (0.003 * SR) as usize;
    let runner = coarse
        .iter()
        .filter(|(p, _)| p.abs_diff(best.0) > far)
        .map(|c| c.1)
        .fold(-1f32, f32::max);
    (best.0, best.1, runner)
}

fn energy(x: &[f32]) -> f32 {
    if x.is_empty() { 0.0 } else { x.iter().map(|v| v * v).sum::<f32>() / x.len() as f32 }
}

/// Replaces the audio of the movie `video` with its separately recorded system
/// audio and microphone, mixed at `system_gain` / `mic_gain` (1.0 = 100 %).
/// The video is copied untouched.
pub fn remix_audio(video: &Path, side: &crate::sideaudio::Side, system_gain: f64, mic_gain: f64) -> Result<(), String> {
    unsafe {
        let asset = AVURLAsset::URLAssetWithURL_options(&file_url(video), None);
        let audio_type = AVMediaTypeAudio.ok_or("no audio type")?;
        let video_type = AVMediaTypeVideo.ok_or("no video type")?;
        let video_track = asset.tracksWithMediaType(video_type).firstObject().ok_or("no video track")?;
        let vdur = asset.duration().seconds();
        let origin = side.video_origin.ok_or("no start time")?;

        // Where each side file's t=0 lands on the movie's timeline (estimate).
        let mut sources: Vec<(&crate::sideaudio::Track, f64, f64)> = Vec::new(); // (track, offset, gain)
        if let Some(t) = &side.system { sources.push((t, t.origin - origin, system_gain)); }
        if let Some(t) = &side.mic { sources.push((t, t.origin - origin, mic_gain)); }
        if sources.is_empty() {
            return Err("no side audio".into());
        }

        // Refine with the movie's own (mixed) audio: the louder source must match
        // it. Both are read from their beginning and positions counted in samples
        // (timestamps reported mid-file are only packet-accurate). Several spots
        // are tried, in case the first one is silent.
        let at = |x: f64| (x * SR).round().max(0.0) as usize;
        let mut spots = vec![(vdur * 0.3).min(1.0)];
        for f in [0.25, 0.5, 0.75] {
            let t = vdur * f;
            if t > spots[0] + 1.5 && t + 1.6 < vdur {
                spots.push(t);
            }
        }
        let mut refined = None;
        'spots: for t0 in spots {
            let Some((_, movie)) = read_pcm(video, 0.0, t0 + 1.5) else { break };
            let v = &movie[at(t0).min(movie.len())..];
            if energy(v) < 1e-7 || v.len() < at(0.5) {
                continue;
            }
            let mut best: Option<(f64, f32, f32)> = None; // (correction, score, energy)
            for (track, off, _) in &sources {
                let lo = t0 - off - 0.3;
                let Some((_, src)) = read_pcm(&track.path, 0.0, (t0 - off + 1.8).max(0.0)) else { continue };
                let a = &src[at(lo).min(src.len())..];
                let e = energy(a);
                let (p, score, runner) = best_match(a, v);
                if runner > score - 0.05 {
                    continue; // ambiguous (e.g. a steady tone)
                }
                if score > 0.6 && best.map(|b| e > b.2).unwrap_or(true) {
                    // movie t0 == source time (lo + p)  →  offset = t0 - that
                    let src_t = at(lo) as f64 / SR + p as f64 / SR;
                    best = Some((t0 - src_t - off, score, e));
                }
            }
            if let Some((corr, score, _)) = best {
                if corr.abs() < 0.3 {
                    log::info!("side audio aligned at {t0:.1}s: {:+.1} ms (match {score:.2})", corr * 1000.0);
                    refined = Some(corr);
                    break 'spots;
                }
            }
        }
        #[cfg(debug_assertions)]
        if std::env::var("CUECAST_DEBUG_NO_REFINE").is_ok() {
            refined = None;
        }
        match refined {
            Some(corr) => {
                for s in sources.iter_mut() {
                    s.1 += corr; // both share the host clock
                }
            }
            None => log::info!("side audio: no clear sound to align on; using the recording clock"),
        }

        // Compose the side tracks on the movie's timeline.
        let comp = AVMutableComposition::composition();
        let mix = AVMutableAudioMix::audioMix();
        let mut params = Vec::new();
        // AVAudioMix volume is 0…1; louder than 100 % is applied afterwards as a master gain.
        let master = sources.iter().map(|s| s.2).fold(1.0f64, f64::max);
        for (track, off, gain) in &sources {
            if *gain <= 0.0 {
                continue;
            }
            let a = AVURLAsset::URLAssetWithURL_options(&file_url(&track.path), None);
            let Some(src) = a.tracksWithMediaType(audio_type).firstObject() else { continue };
            let tr = src.timeRange();
            let (s0, s1) = (tr.start.seconds(), tr.start.seconds() + tr.duration.seconds());
            let from = s0.max(-off);
            let to = s1.min(vdur - off);
            if to - from < 0.05 {
                continue;
            }
            let ct = comp
                .addMutableTrackWithMediaType_preferredTrackID(audio_type, kCMPersistentTrackID_Invalid)
                .ok_or("Could not create audio track")?;
            let range = CMTimeRange {
                start: CMTime::new((from * SR).round() as i64, SR as i32),
                duration: CMTime::new(((to - from) * SR).round() as i64, SR as i32),
            };
            let at = CMTime::new(((from + off).max(0.0) * SR).round() as i64, SR as i32);
            ct.insertTimeRange_ofTrack_atTime_error(range, &src, at)
                .map_err(|e| e.localizedDescription().to_string())?;
            let p = AVMutableAudioMixInputParameters::audioMixInputParametersWithTrack(Some(&ct));
            p.setVolume_atTime((gain / master) as f32, kCMTimeZero);
            params.push(Retained::into_super(p));
        }
        mix.setInputParameters(&NSArray::from_retained_slice(&params));

        let tmp = video.with_extension(format!(
            "mixing.{}",
            video.extension().and_then(|e| e.to_str()).unwrap_or("mp4")
        ));
        let _ = std::fs::remove_file(&tmp);
        let ftype = if video.extension().and_then(|e| e.to_str()) == Some("mov") {
            AVFileTypeQuickTimeMovie
        } else {
            AVFileTypeMPEG4
        }
        .ok_or("file type")?;
        let writer = AVAssetWriter::assetWriterWithURL_fileType_error(&file_url(&tmp), ftype)
            .map_err(|e| e.localizedDescription().to_string())?;

        let vreader = AVAssetReader::assetReaderWithAsset_error(&asset).map_err(|e| e.localizedDescription().to_string())?;
        let video_out = AVAssetReaderTrackOutput::assetReaderTrackOutputWithTrack_outputSettings(&video_track, None);
        video_out.setAlwaysCopiesSampleData(false);
        vreader.addOutput(&video_out);
        let fmt_list = video_track.formatDescriptions();
        let hint: Option<&CMFormatDescription> = fmt_list
            .firstObject()
            .map(|o| &*(Retained::as_ptr(&o) as *const CMFormatDescription));
        let video_in = AVAssetWriterInput::assetWriterInputWithMediaType_outputSettings_sourceFormatHint(video_type, None, hint);
        video_in.setTransform(video_track.preferredTransform());
        video_in.setExpectsMediaDataInRealTime(false);
        writer.addInput(&video_in);

        let comp_tracks: Vec<Retained<AVAssetTrack>> = comp
            .tracksWithMediaType(audio_type)
            .iter()
            .map(|t| Retained::into_super(Retained::into_super(t)))
            .collect();
        let comp_tracks = NSArray::from_retained_slice(&comp_tracks);
        let areader = AVAssetReader::assetReaderWithAsset_error(&comp).map_err(|e| e.localizedDescription().to_string())?;
        let mut audio = None;
        if comp_tracks.count() > 0 {
            let pcm = settings_dict(&[
                (AVFormatIDKey, num_u32(u32::from_be_bytes(*b"lpcm"))),
                (AVSampleRateKey, num_f64(SR)),
                (AVNumberOfChannelsKey, num_u32(2)),
                (AVLinearPCMBitDepthKey, num_u32(16)),
                (AVLinearPCMIsFloatKey, num_bool(false)),
                (AVLinearPCMIsBigEndianKey, num_bool(false)),
                (AVLinearPCMIsNonInterleaved, num_bool(false)),
            ]);
            let out = AVAssetReaderAudioMixOutput::assetReaderAudioMixOutputWithAudioTracks_audioSettings(&comp_tracks, Some(&pcm));
            out.setAudioMix(Some(&mix));
            areader.addOutput(&out);
            let aac = settings_dict(&[
                (AVFormatIDKey, num_u32(u32::from_be_bytes(*b"aac "))),
                (AVSampleRateKey, num_f64(SR)),
                (AVNumberOfChannelsKey, num_u32(2)),
                (AVEncoderBitRateKey, num_u32(192_000)),
            ]);
            let audio_in = AVAssetWriterInput::assetWriterInputWithMediaType_outputSettings(audio_type, Some(&aac));
            audio_in.setExpectsMediaDataInRealTime(false);
            writer.addInput(&audio_in);
            audio = Some((out, audio_in));
        }

        if !vreader.startReading() || (audio.is_some() && !areader.startReading()) {
            return Err("Could not read the recording to set volumes".into());
        }
        if !writer.startWriting() {
            return Err("Could not write the recording to set volumes".into());
        }
        writer.startSessionAtSourceTime(kCMTimeZero);

        let pump = |out: Retained<AVAssetReaderOutput>,
                    input: Retained<AVAssetWriterInput>,
                    reader: Retained<AVAssetReader>,
                    gain: f32| {
            let (out, input, writer, reader) = (SendBox(out), SendBox(input), SendBox(writer.clone()), SendBox(reader));
            std::thread::spawn(move || {
                let (out, input, writer, reader) = (out, input, writer, reader);
                let alive = || {
                    writer.0.status() == AVAssetWriterStatus::Writing && reader.0.status() == AVAssetReaderStatus::Reading
                };
                'samples: while let Some(buf) = out.0.copyNextSampleBuffer() {
                    if gain != 1.0 {
                        amplify(&buf, gain);
                    }
                    while !input.0.isReadyForMoreMediaData() {
                        if !alive() {
                            break 'samples;
                        }
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    if !input.0.appendSampleBuffer(&buf) {
                        reader.0.cancelReading();
                        break;
                    }
                }
                input.0.markAsFinished();
            })
        };
        let t1 = pump(Retained::into_super(video_out), video_in, vreader.clone(), 1.0);
        let t2 = audio.map(|(out, input)| pump(Retained::into_super(out), input, areader.clone(), master as f32));
        let _ = t1.join();
        if let Some(t2) = t2 {
            let _ = t2.join();
        }

        let (tx, rx) = mpsc::channel::<()>();
        let tx = Mutex::new(Some(tx));
        let block = RcBlock::new(move || {
            if let Some(tx) = tx.lock().unwrap_or_else(|p| p.into_inner()).take() {
                let _ = tx.send(());
            }
        });
        writer.finishWritingWithCompletionHandler(&block);
        if rx.recv_timeout(Duration::from_secs(1800)).is_err() {
            writer.cancelWriting();
        }
        if writer.status() != AVAssetWriterStatus::Completed {
            let _ = std::fs::remove_file(&tmp);
            let msg = writer.error().map(|e| e.localizedDescription().to_string()).unwrap_or_else(|| "unknown".into());
            return Err(format!("Setting the audio volumes failed: {msg}"));
        }
        std::fs::rename(&tmp, video).map_err(|e| e.to_string())
    }
}

/// Multiplies 16-bit PCM samples in place, with a soft limiter instead of hard clipping.
unsafe fn amplify(buf: &CMSampleBuffer, gain: f32) {
    let Some(block) = buf.data_buffer() else { return };
    let len = block.data_length();
    let mut bytes = vec![0u8; len];
    let Some(ptr) = std::ptr::NonNull::new(bytes.as_mut_ptr().cast()) else { return };
    if block.copy_data_bytes(0, len, ptr) != 0 {
        return;
    }
    for s in bytes.chunks_exact_mut(2) {
        let x = i16::from_le_bytes([s[0], s[1]]) as f32 / 32768.0 * gain;
        // Linear up to 0.8, then eases smoothly toward full scale.
        let y = if x.abs() <= 0.8 { x } else { x.signum() * (0.8 + 0.2 * ((x.abs() - 0.8) / 0.2).tanh()) };
        s.copy_from_slice(&((y * 32767.0) as i16).to_le_bytes());
    }
    let _ = CMBlockBuffer::replace_data_bytes(ptr, &block, 0, len);
}

/// Seconds of playable video in `path` (0 if missing, empty or unreadable,
/// e.g. a movie whose index was never written because the app was killed).
pub fn playable_seconds(path: &Path) -> f64 {
    if !std::fs::metadata(path).map(|m| m.len() > 0).unwrap_or(false) {
        return 0.0;
    }
    unsafe {
        let asset = AVURLAsset::URLAssetWithURL_options(&file_url(path), None);
        let has_video = AVMediaTypeVideo
            .map(|vt| asset.tracksWithMediaType(vt).count() > 0)
            .unwrap_or(false);
        let d = asset.duration().seconds();
        if has_video && d.is_finite() && d > 0.0 { d } else { 0.0 }
    }
}

fn usable(path: &Path) -> bool {
    playable_seconds(path) > 0.0
}

/// Makes a finished recording readable like any other document.
pub fn make_visible(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644));
    }
}

/// Joins the paused/resumed segments into `out` without re-encoding, then
/// removes the segment files. A single segment is simply renamed.
const SR: f64 = 48_000.0;

/// Reads mono PCM (48 kHz) from all audio tracks of `path` in [start, start+dur).
/// Returns the timestamp of the first sample and the samples.
unsafe fn read_pcm(path: &Path, start: f64, dur: f64) -> Option<(f64, Vec<f32>)> {
    let asset = AVURLAsset::URLAssetWithURL_options(&file_url(path), None);
    let tracks = asset.tracksWithMediaType(AVMediaTypeAudio?);
    if tracks.count() == 0 {
        return None;
    }
    let reader = AVAssetReader::assetReaderWithAsset_error(&asset).ok()?;
    reader.setTimeRange(CMTimeRange {
        start: CMTime::new((start * SR) as i64, SR as i32),
        duration: CMTime::new((dur * SR) as i64, SR as i32),
    });
    let pcm = settings_dict(&[
        (AVFormatIDKey, num_u32(u32::from_be_bytes(*b"lpcm"))),
        (AVSampleRateKey, num_f64(SR)),
        (AVNumberOfChannelsKey, num_u32(2)),
        (AVLinearPCMBitDepthKey, num_u32(16)),
        (AVLinearPCMIsFloatKey, num_bool(false)),
        (AVLinearPCMIsBigEndianKey, num_bool(false)),
        (AVLinearPCMIsNonInterleaved, num_bool(false)),
    ]);
    let out = AVAssetReaderAudioMixOutput::assetReaderAudioMixOutputWithAudioTracks_audioSettings(&tracks, Some(&pcm));
    reader.addOutput(&out);
    if !reader.startReading() {
        log::info!("seam: reader failed: {:?}", reader.error().map(|e| e.localizedDescription().to_string()));
        return None;
    }
    let mut first: Option<f64> = None;
    let mut samples = Vec::new();
    while let Some(buf) = out.copyNextSampleBuffer() {
        if first.is_none() {
            first = Some(buf.presentation_time_stamp().seconds());
        }
        let Some(block) = buf.data_buffer() else { continue };
        let len = block.data_length();
        let mut bytes = vec![0u8; len];
        if block.copy_data_bytes(0, len, std::ptr::NonNull::new(bytes.as_mut_ptr().cast())?) != 0 {
            continue;
        }
        for frame in bytes.chunks_exact(4) {
            let l = i16::from_le_bytes([frame[0], frame[1]]) as f32;
            let r = i16::from_le_bytes([frame[2], frame[3]]) as f32;
            samples.push((l + r) / 65536.0);
        }
    }
    log::debug!("seam: read {} samples from {:.3}", samples.len(), first.unwrap_or(-1.0));
    Some((first?, samples))
}

/// Finds exactly where the next chunk's audio starts inside `old`, by matching
/// the overlapping audio (both files contain it). `estimate` comes from the
/// recording clocks (accurate to ~10 ms); the result is sample-accurate when
/// there is sound, otherwise `None` and the estimate is used.
pub fn refine_cut(old: &Path, new: &Path, estimate: f64) -> Option<f64> {
    unsafe {
        let Some((t_new, b)) = read_pcm(new, 0.0, 0.5) else {
            log::info!("seam: could not read new chunk audio");
            return None;
        };
        let skip = (0.04 * SR) as usize;
        let len = (0.4 * SR) as usize;
        if b.len() < skip + len {
            return None;
        }
        let tpl = &b[skip..skip + len];
        let energy: f32 = tpl.iter().map(|x| x * x).sum::<f32>() / len as f32;
        if energy < 1e-7 {
            log::info!("seam: too quiet to align");
            return None; // silence: nothing to align on
        }
        let win_start = (estimate - 0.05).max(0.0);
        let Some((t_old, a)) = read_pcm(old, win_start + 0.04, 0.5) else {
            log::info!("seam: could not read previous chunk audio");
            return None;
        };
        if a.len() < len {
            return None;
        }
        // Normalized cross-correlation; coarse (every 4th sample) then fine.
        let ncc = |p: usize, step: usize| -> f32 {
            let (mut xy, mut xx, mut yy) = (0f32, 0f32, 0f32);
            let mut i = 0;
            while i < len {
                let x = a[p + i];
                let y = tpl[i];
                xy += x * y;
                xx += x * x;
                yy += y * y;
                i += step;
            }
            if xx <= 0.0 || yy <= 0.0 { 0.0 } else { xy / (xx * yy).sqrt() }
        };
        let last = a.len() - len;
        let mut best = (0usize, -1f32);
        let mut p = 0;
        while p <= last {
            let c = ncc(p, 4);
            if c > best.1 {
                best = (p, c);
            }
            p += 4;
        }
        let (lo, hi) = (best.0.saturating_sub(8), (best.0 + 8).min(last));
        for p in lo..=hi {
            let c = ncc(p, 1);
            if c > best.1 {
                best = (p, c);
            }
        }
        if best.1 < 0.8 {
            log::info!("seam: no confident audio match ({:.2})", best.1);
            return None;
        }
        let cut = (t_old + best.0 as f64 / SR) - (t_new + skip as f64 / SR);
        if (cut - estimate).abs() > 0.05 {
            log::info!("seam: match too far from estimate ({cut:.3} vs {estimate:.3})");
            return None;
        }
        Some(cut)
    }
}

/// Joins the paused/rotated segments into `out` without re-encoding, then
/// removes the segment files. `cuts[i]` (seconds) ends segment `i` early where
/// the next segment overlaps it.
pub fn finalize_segments_cut(segments: &[PathBuf], cuts: &[Option<f64>], out: &Path) -> Result<(), String> {
    let pairs: Vec<(&PathBuf, Option<f64>)> = segments
        .iter()
        .enumerate()
        .filter(|(_, p)| usable(p))
        .map(|(i, p)| (p, cuts.get(i).copied().flatten()))
        .collect();
    // Make overlap cuts sample-accurate using the audio both chunks share.
    let mut pairs = pairs;
    for i in 0..pairs.len().saturating_sub(1) {
        if let Some(est) = pairs[i].1 {
            if let Some(exact) = refine_cut(pairs[i].0, pairs[i + 1].0, est) {
                log::info!("chunk seam aligned: {est:.3}s → {exact:.3}s");
                pairs[i].1 = Some(exact);
            }
        }
    }
    let parts: Vec<&PathBuf> = pairs.iter().map(|(p, _)| *p).collect();
    let cleanup = || {
        for p in segments {
            let _ = std::fs::remove_file(p);
        }
    };
    match parts.len() {
        0 => {
            cleanup();
            return Err("Nothing was recorded (the recording is empty).".into());
        }
        1 => {
            std::fs::rename(parts[0], out).map_err(|e| e.to_string())?;
            cleanup();
            return Ok(());
        }
        _ => {}
    }
    match unsafe { concat(&pairs, out) } {
        Ok(()) => {
            cleanup();
            Ok(())
        }
        Err(e) => {
            // Never lose footage: keep every part as a visible file next to the main one.
            let owned: Vec<PathBuf> = parts.iter().map(|p| (*p).clone()).collect();
            keep_parts(&owned, out);
            Err(format!("{e}. Each part was saved as a separate file."))
        }
    }
}

/// Saves each playable segment as its own visible file: `out`, `out (part 2)`, …
/// Unplayable segments are removed.
pub fn keep_parts(segments: &[PathBuf], out: &Path) {
    let stem = out.file_stem().and_then(|s| s.to_str()).unwrap_or("Cuecast").to_string();
    let ext = out.extension().and_then(|s| s.to_str()).unwrap_or("mp4").to_string();
    let mut n = 0;
    for p in segments {
        if !usable(p) {
            let _ = std::fs::remove_file(p);
            continue;
        }
        n += 1;
        let dest = if n == 1 { out.to_path_buf() } else { out.with_file_name(format!("{stem} (part {n}).{ext}")) };
        if std::fs::rename(p, &dest).is_ok() {
            make_visible(&dest);
        }
    }
}

unsafe fn concat(parts: &[(&PathBuf, Option<f64>)], out: &Path) -> Result<(), String> {
    let video_type = AVMediaTypeVideo.ok_or("no video type")?;
    let audio_type = AVMediaTypeAudio.ok_or("no audio type")?;
    let comp = AVMutableComposition::composition();
    let vtrack = comp
        .addMutableTrackWithMediaType_preferredTrackID(video_type, kCMPersistentTrackID_Invalid)
        .ok_or("Could not create video track")?;
    let mut atracks: Vec<Retained<AVMutableCompositionTrack>> = Vec::new();
    let mut cursor = kCMTimeZero;
    let err = |e: Retained<objc2_foundation::NSError>| e.localizedDescription().to_string();

    // Clips a track range so it ends at `limit`.
    let clip = |tr: CMTimeRange, limit: CMTime| -> Option<CMTimeRange> {
        let end = tr.start.add(tr.duration);
        if end.seconds() <= limit.seconds() {
            Some(tr)
        } else if tr.start.seconds() < limit.seconds() {
            Some(CMTimeRange { start: tr.start, duration: limit.subtract(tr.start) })
        } else {
            None
        }
    };
    for (part, cut) in parts {
        let asset = AVURLAsset::URLAssetWithURL_options(&file_url(part), None);
        let mut dur = asset.duration();
        if dur.seconds() <= 0.0 {
            continue;
        }
        if let Some(c) = cut {
            if *c > 0.0 && *c < dur.seconds() {
                // Passthrough export can only cut AAC audio on packet boundaries
                // (1024 samples), so snap the cut to the nearest one: the seam is
                // then exact to within ±10 ms instead of losing a partial packet.
                const PACKET: f64 = 1024.0 / 48_000.0;
                let origin = asset
                    .tracksWithMediaType(audio_type)
                    .firstObject()
                    .map(|t| t.timeRange().start.seconds())
                    .unwrap_or(0.0);
                // The next chunk's first AAC packet (encoder priming) is dropped by the
                // passthrough export, so this chunk keeps one packet more to cover it.
                let snapped = origin + ((c - origin) / PACKET).round() * PACKET + PACKET;
                let c = if snapped > 0.0 && snapped < dur.seconds() { snapped } else { *c };
                dur = CMTime::new((c * 48_000.0).round() as i64, 48_000);
            }
        }
        if let Some(vt) = asset.tracksWithMediaType(video_type).firstObject() {
            let Some(tr) = clip(vt.timeRange(), dur) else { cursor = cursor.add(dur); continue };
            vtrack
                .insertTimeRange_ofTrack_atTime_error(tr, &vt, cursor.add(tr.start))
                .map_err(err)?;
            // ScreenCaptureKit only emits frames when the screen changes, so the
            // video track can end before the audio. Hold the last frame so the
            // next segment doesn't start early or show black.
            let end = tr.start.add(tr.duration);
            let gap = dur.subtract(end);
            let frame = CMTime::new(1, 60);
            if gap.seconds() > 0.03 && tr.duration.seconds() > frame.seconds() {
                let last = CMTimeRange { start: end.subtract(frame), duration: frame };
                let at = cursor.add(end);
                if vtrack.insertTimeRange_ofTrack_atTime_error(last, &vt, at).is_ok() {
                    vtrack.scaleTimeRange_toDuration(CMTimeRange { start: at, duration: frame }, gap);
                }
            }
        }
        for (i, at) in asset.tracksWithMediaType(audio_type).iter().enumerate() {
            if atracks.len() <= i {
                let t = comp
                    .addMutableTrackWithMediaType_preferredTrackID(audio_type, kCMPersistentTrackID_Invalid)
                    .ok_or("Could not create audio track")?;
                atracks.push(t);
            }
            let Some(tr) = clip(at.timeRange(), dur) else { continue };
            atracks[i]
                .insertTimeRange_ofTrack_atTime_error(tr, &at, cursor.add(tr.start))
                .map_err(err)?;
        }
        cursor = cursor.add(dur);
    }

    let tmp = out.with_extension(format!(
        "joining.{}",
        out.extension().and_then(|e| e.to_str()).unwrap_or("mp4")
    ));
    let _ = std::fs::remove_file(&tmp);
    let export = AVAssetExportSession::exportSessionWithAsset_presetName(&comp, AVAssetExportPresetPassthrough)
        .ok_or("Could not create export session")?;
    export.setOutputURL(Some(&file_url(&tmp)));
    let ftype = if out.extension().and_then(|e| e.to_str()) == Some("mov") {
        AVFileTypeQuickTimeMovie
    } else {
        AVFileTypeMPEG4
    };
    export.setOutputFileType(ftype);

    let (tx, rx) = mpsc::channel::<()>();
    let tx = Mutex::new(Some(tx));
    let block = RcBlock::new(move || {
        if let Some(tx) = tx.lock().unwrap_or_else(|p| p.into_inner()).take() {
            let _ = tx.send(());
        }
    });
    export.exportAsynchronouslyWithCompletionHandler(&block);
    if rx.recv_timeout(Duration::from_secs(3600)).is_err() {
        export.cancelExport(); // stop writing before the temp file is removed
        std::thread::sleep(Duration::from_millis(500));
    }
    if export.status() != AVAssetExportSessionStatus::Completed {
        let _ = std::fs::remove_file(&tmp);
        let msg = export.error().map(|e| e.localizedDescription().to_string()).unwrap_or_else(|| "unknown".into());
        return Err(format!("Joining segments failed: {msg}"));
    }
    std::fs::rename(&tmp, out).map_err(|e| e.to_string())
}

#[derive(Serialize, Clone, Debug)]
pub struct VideoMeta {
    pub duration: f64,
    pub width: f64,
    pub height: f64,
    pub thumbnail: Option<String>,
}

pub fn video_meta(path: &Path) -> VideoMeta {
    unsafe {
        let asset = AVURLAsset::URLAssetWithURL_options(&file_url(path), None);
        let duration = asset.duration().seconds();
        let (mut width, mut height) = (0.0, 0.0);
        if let Some(vt) = AVMediaTypeVideo {
            if let Some(track) = asset.tracksWithMediaType(vt).firstObject() {
                let s = track.naturalSize();
                width = s.width;
                height = s.height;
            }
        }
        let gen = AVAssetImageGenerator::assetImageGeneratorWithAsset(&asset);
        gen.setAppliesPreferredTrackTransform(true);
        gen.setMaximumSize(CGSize::new(480.0, 300.0));
        let at = if duration > 1.5 { CMTime::new(1, 1) } else { kCMTimeZero };
        let thumbnail = gen
            .copyCGImageAtTime_actualTime_error(at, std::ptr::null_mut())
            .ok()
            .and_then(|img| {
                let rep = NSBitmapImageRep::initWithCGImage(NSBitmapImageRep::alloc(), &img);
                rep.representationUsingType_properties(NSBitmapImageFileType::JPEG, &NSDictionary::new())
            })
            .map(|data| {
                format!(
                    "data:image/jpeg;base64,{}",
                    base64::engine::general_purpose::STANDARD.encode(data.to_vec())
                )
            });
        VideoMeta {
            duration: if duration.is_finite() { duration } else { 0.0 },
            width,
            height,
            thumbnail,
        }
    }
}
