//! AVFoundation helpers: capture devices, permissions, post-processing and
//! library thumbnails.
#![allow(deprecated)] // synchronous AVAsset APIs are fine on our worker threads

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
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
use objc2_core_media::{
    kCMPersistentTrackID_Invalid, kCMTimeZero, CMBlockBuffer, CMFormatDescription, CMSampleBuffer,
    CMTime, CMTimeRange,
};
use objc2_foundation::{NSArray, NSCopying, NSDictionary, NSNumber, NSString, NSURL};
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
        let session =
            AVCaptureDeviceDiscoverySession::discoverySessionWithDeviceTypes_mediaType_position(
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
        Devices {
            microphones,
            cameras,
        }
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
            let media = if kind == "camera" {
                AVMediaTypeVideo
            } else {
                AVMediaTypeAudio
            };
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

const UNREADABLE: &str = "The recording couldn’t be read to the end, so the video wasn’t saved. The file may be damaged, or its disk may have been disconnected.";

/// The start of the latest video frame read, in seconds.
#[derive(Default)]
struct Reached(std::sync::atomic::AtomicU64);

impl Reached {
    fn get(&self) -> f64 {
        f64::from_bits(self.0.load(std::sync::atomic::Ordering::Relaxed))
    }

    /// Uses the movie's own timeline, like [`last_frame_start`], and skips the
    /// empty buffers a reader adds at the end.
    fn note(&self, buf: &CMSampleBuffer) {
        if unsafe { buf.num_samples() } == 0 {
            return;
        }
        let at = unsafe { buf.output_presentation_time_stamp().seconds() };
        self.0.store(
            self.get().max(at).to_bits(),
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    /// Whether the frames stopped before the last one of `track`. A cut movie
    /// can run out of frames without its reader reporting a failure. The last
    /// frame can stay on screen for long, so its start is what counts.
    fn short_of(&self, track: &AVAssetTrack) -> bool {
        let Some(last) = (unsafe { last_frame_start(track) }) else {
            return false;
        };
        let short = last - self.get() > 0.25;
        if short {
            log::error!("video stopped at {:.2} s of {last:.2} s", self.get());
        }
        short
    }
}

/// When the last frame of `track` starts, from the movie's index.
unsafe fn last_frame_start(track: &AVAssetTrack) -> Option<f64> {
    if !track.canProvideSampleCursors() {
        return None;
    }
    let range = track.timeRange();
    let end = range.start.seconds() + range.duration.seconds();
    let at = CMTime::new(((end - 0.001) * SR) as i64, SR as i32);
    let indexed = track.samplePresentationTimeForTrackTime(at);
    let frame = track.makeSampleCursorWithPresentationTimeStamp(indexed)?;
    let shown_for = indexed.seconds() - frame.presentationTimeStamp().seconds();
    Some(end - shown_for).filter(|t| t.is_finite())
}

/// A reader that fails partway returns no more samples, exactly as it does at
/// the end of the movie; its status tells the two apart.
fn stopped_early(reader: &AVAssetReader) -> bool {
    let failed = unsafe { reader.status() } == AVAssetReaderStatus::Failed;
    if failed {
        let error = unsafe { reader.error() };
        log::error!(
            "reading stopped early: {}",
            error
                .map(|e| e.localizedDescription().to_string())
                .unwrap_or_else(|| "unknown".into())
        );
    }
    failed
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
        let video_track = video_tracks
            .firstObject()
            .ok_or("Recording has no video track")?;

        let tmp = path.with_extension(format!(
            "mixing.{}",
            path.extension().and_then(|e| e.to_str()).unwrap_or("mp4")
        ));
        let _ = std::fs::remove_file(&tmp);

        let reader = AVAssetReader::assetReaderWithAsset_error(&asset)
            .map_err(|e| e.localizedDescription().to_string())?;
        let video_out = AVAssetReaderTrackOutput::assetReaderTrackOutputWithTrack_outputSettings(
            &video_track,
            None,
        );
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
        let audio_out =
            AVAssetReaderAudioMixOutput::assetReaderAudioMixOutputWithAudioTracks_audioSettings(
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
        let video_in =
            AVAssetWriterInput::assetWriterInputWithMediaType_outputSettings_sourceFormatHint(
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
        let audio_in = AVAssetWriterInput::assetWriterInputWithMediaType_outputSettings(
            audio_type,
            Some(&aac),
        );
        audio_in.setExpectsMediaDataInRealTime(false);
        writer.addInput(&audio_in);

        if !reader.startReading() {
            return Err("Could not read recording for audio mixing".into());
        }
        if !writer.startWriting() {
            return Err("Could not write mixed recording".into());
        }
        writer.startSessionAtSourceTime(kCMTimeZero);

        let reached = std::sync::Arc::new(Reached::default());
        // Ends the reading threads. A reader may only be cancelled when no
        // thread is reading from it: doing both at once crashes or hangs.
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let pump = |out: Retained<AVAssetReaderOutput>,
                    input: Retained<AVAssetWriterInput>,
                    reached: Option<std::sync::Arc<Reached>>| {
            let out = SendBox(out);
            let input = SendBox(input);
            let writer = SendBox(writer.clone());
            let reader = SendBox(reader.clone());
            let stop = stop.clone();
            std::thread::spawn(move || {
                let (out, input, writer, reader) = (out, input, writer, reader);
                let alive = || {
                    writer.0.status() == AVAssetWriterStatus::Writing
                        && reader.0.status() == AVAssetReaderStatus::Reading
                };
                'samples: while !stop.load(Ordering::SeqCst) {
                    let Some(buf) = out.0.copyNextSampleBuffer() else {
                        break;
                    };
                    if let Some(r) = &reached {
                        r.note(&buf);
                    }
                    // Never spin forever: bail out if the writer or reader failed.
                    while !input.0.isReadyForMoreMediaData() {
                        if stop.load(Ordering::SeqCst) || !alive() {
                            break 'samples;
                        }
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    if !input.0.appendSampleBuffer(&buf) {
                        stop.store(true, Ordering::SeqCst);
                        break;
                    }
                }
                input.0.markAsFinished();
            })
        };
        let t1 = pump(
            Retained::into_super(video_out),
            video_in,
            Some(reached.clone()),
        );
        let t2 = pump(Retained::into_super(audio_out), audio_in, None);
        let _ = t1.join();
        let _ = t2.join();
        if stop.load(Ordering::SeqCst) {
            reader.cancelReading();
        }
        let writing = writer.status() == AVAssetWriterStatus::Writing;
        if writing && (stopped_early(&reader) || reached.short_of(&video_track)) {
            writer.cancelWriting();
            let _ = std::fs::remove_file(&tmp);
            return Err(crate::i18n::tr(UNREADABLE).into());
        }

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
        if xx <= 0.0 || yy <= 0.0 {
            0.0
        } else {
            xy / (xx * yy).sqrt()
        }
    };
    let last = a.len() - len;
    let coarse: Vec<(usize, f32)> = (0..=last).step_by(4).map(|p| (p, ncc(p, 4))).collect();
    let mut best = coarse
        .iter()
        .cloned()
        .fold((0usize, -1f32), |b, c| if c.1 > b.1 { c } else { b });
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
    if x.is_empty() {
        0.0
    } else {
        x.iter().map(|v| v * v).sum::<f32>() / x.len() as f32
    }
}

/// A separately recorded audio file placed on a movie's timeline: the file's
/// t = 0 plays at movie time `offset`.
#[derive(Clone, Debug)]
pub struct Placed {
    pub kind: crate::sideaudio::Source,
    pub path: PathBuf,
    pub offset: f64,
}

/// Works out exactly where the separately recorded system audio / microphone of
/// a segment sit on the segment movie's timeline.
pub fn align_side(video: &Path, side: &crate::sideaudio::Side) -> Result<Vec<Placed>, String> {
    use crate::sideaudio::Source;
    let origin = side.video_origin.ok_or("no start time")?;
    // Where each side file's t=0 lands on the movie's timeline (clock estimate).
    let mut placed: Vec<Placed> = Vec::new();
    if let Some(t) = &side.system {
        placed.push(Placed {
            kind: Source::System,
            path: t.path.clone(),
            offset: t.origin - origin,
        });
    }
    if let Some(t) = &side.mic {
        placed.push(Placed {
            kind: Source::Mic,
            path: t.path.clone(),
            offset: t.origin - origin,
        });
    }
    if placed.is_empty() {
        return Err("no side audio".into());
    }
    let vdur = playable_seconds(video);
    if vdur <= 0.0 {
        return Err("empty movie".into());
    }
    unsafe {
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
            let Some((_, movie)) = read_pcm(video, 0.0, t0 + 1.5) else {
                break;
            };
            let v = &movie[at(t0).min(movie.len())..];
            if energy(v) < 1e-7 || v.len() < at(0.5) {
                continue;
            }
            let mut best: Option<(f64, f32, f32)> = None; // (correction, score, energy)
            for pl in &placed {
                let off = pl.offset;
                let lo = t0 - off - 0.3;
                if pl.kind == Source::Mic && side.mic_own {
                    continue; // not in the movie, so it can't be matched against it
                }
                let Some((_, src)) = read_pcm(&pl.path, 0.0, (t0 - off + 1.8).max(0.0)) else {
                    continue;
                };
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
                    log::info!(
                        "side audio aligned at {t0:.1}s: {:+.1} ms (match {score:.2})",
                        corr * 1000.0
                    );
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
                for pl in placed.iter_mut() {
                    pl.offset += corr; // all share the host clock
                }
            }
            None => log::info!("side audio: no clear sound to align on; using the recording clock"),
        }
    }
    Ok(placed)
}

/// Inserts `range` (source seconds) of the first audio track of `path` into
/// `track`, so that source time x plays at composition time `base + offset + x`,
/// clipped to the composition span [base, base + span).
unsafe fn place_audio(
    track: &AVMutableCompositionTrack,
    path: &Path,
    offset: f64,
    base: f64,
    span: f64,
) -> Result<(), String> {
    let audio_type = AVMediaTypeAudio.ok_or("no audio type")?;
    let a = AVURLAsset::URLAssetWithURL_options(&file_url(path), None);
    let Some(src) = a.tracksWithMediaType(audio_type).firstObject() else {
        return Ok(());
    };
    let tr = src.timeRange();
    let (s0, s1) = (
        tr.start.seconds(),
        tr.start.seconds() + tr.duration.seconds(),
    );
    let from = s0.max(-offset);
    let to = s1.min(span - offset);
    if to - from < 0.02 {
        return Ok(());
    }
    let range = CMTimeRange {
        start: CMTime::new((from * SR).round() as i64, SR as i32),
        duration: CMTime::new(((to - from) * SR).round() as i64, SR as i32),
    };
    let at = CMTime::new(
        ((base + from + offset).max(0.0) * SR).round() as i64,
        SR as i32,
    );
    track
        .insertTimeRange_ofTrack_atTime_error(range, &src, at)
        .map_err(|e| e.localizedDescription().to_string())
}

/// Audio for a conversion: separate tracks mixed at their volumes, each
/// (file, offset on the movie timeline, volume 0…2).
pub type Stems = Vec<(PathBuf, f64, f64)>;

/// How to encode the video of a conversion (None = copy it unchanged).
#[derive(Clone, Debug)]
pub struct VideoEncoding {
    pub hevc: bool,
    pub width: usize,
    pub height: usize,
    pub bitrate: u32,
}

pub struct Conversion<'a> {
    pub video: &'a Path,
    pub encoding: Option<VideoEncoding>,
    /// None: keep the movie's own audio.
    pub stems: Option<Stems>,
    pub audio_bitrate: u32,
    pub out: &'a Path,
    /// Temporary file written first, then renamed to `out`.
    pub tmp: PathBuf,
    pub progress: &'a (dyn Fn(f64) + Sync),
    pub cancel: &'a std::sync::atomic::AtomicBool,
    pub for_sharing: bool,
}

/// Copies or re-encodes a movie, optionally replacing its audio with a mix of
/// separate tracks at chosen volumes.
pub fn convert(job: &Conversion) -> Result<(), String> {
    let err = |e: Retained<objc2_foundation::NSError>| e.localizedDescription().to_string();
    unsafe {
        let asset = AVURLAsset::URLAssetWithURL_options(&file_url(job.video), None);
        let audio_type = AVMediaTypeAudio.ok_or("no audio type")?;
        let video_type = AVMediaTypeVideo.ok_or("no video type")?;
        let video_track = asset
            .tracksWithMediaType(video_type)
            .firstObject()
            .ok_or("The recording has no video")?;
        let vdur = asset.duration().seconds().max(0.001);
        let _ = std::fs::remove_file(&job.tmp);

        let ftype = if job.out.extension().and_then(|e| e.to_str()) == Some("mov") {
            AVFileTypeQuickTimeMovie
        } else {
            AVFileTypeMPEG4
        }
        .ok_or("file type")?;
        let writer = AVAssetWriter::assetWriterWithURL_fileType_error(&file_url(&job.tmp), ftype)
            .map_err(err)?;
        if job.for_sharing {
            writer.setShouldOptimizeForNetworkUse(true);
        }

        // ---- video
        let vreader = AVAssetReader::assetReaderWithAsset_error(&asset).map_err(err)?;
        let (video_out, video_in) = match &job.encoding {
            None => {
                let out = AVAssetReaderTrackOutput::assetReaderTrackOutputWithTrack_outputSettings(
                    &video_track,
                    None,
                );
                let fmt_list = video_track.formatDescriptions();
                let hint: Option<&CMFormatDescription> = fmt_list
                    .firstObject()
                    .map(|o| &*(Retained::as_ptr(&o) as *const CMFormatDescription));
                let input = AVAssetWriterInput::assetWriterInputWithMediaType_outputSettings_sourceFormatHint(video_type, None, hint);
                (out, input)
            }
            Some(enc) => {
                let decode = settings_dict(&[(
                    Some(objc2_foundation::ns_string!("PixelFormatType")),
                    num_u32(u32::from_be_bytes(*b"420v")),
                )]);
                let out = AVAssetReaderTrackOutput::assetReaderTrackOutputWithTrack_outputSettings(
                    &video_track,
                    Some(&decode),
                );
                let fps = video_track.nominalFrameRate().max(1.0) as f64;
                let mut props = vec![
                    (AVVideoAverageBitRateKey, num_u32(enc.bitrate)),
                    (AVVideoMaxKeyFrameIntervalDurationKey, num_f64(2.0)),
                    (
                        Some(objc2_foundation::ns_string!("ExpectedFrameRate")),
                        num_f64(fps.min(60.0)),
                    ),
                ];
                if !enc.hevc {
                    if let Some(level) = AVVideoProfileLevelH264HighAutoLevel {
                        props.push((
                            AVVideoProfileLevelKey,
                            Retained::into_super(Retained::into_super(level.copy())),
                        ));
                    }
                }
                let props = settings_dict(&props);
                let codec = if enc.hevc {
                    AVVideoCodecTypeHEVC
                } else {
                    AVVideoCodecTypeH264
                }
                .ok_or("codec")?;
                let settings = settings_dict(&[
                    (
                        AVVideoCodecKey,
                        Retained::into_super(Retained::into_super(codec.copy())),
                    ),
                    (AVVideoWidthKey, num_u32(enc.width as u32)),
                    (AVVideoHeightKey, num_u32(enc.height as u32)),
                    (
                        AVVideoScalingModeKey,
                        Retained::into_super(Retained::into_super(
                            AVVideoScalingModeResizeAspect.ok_or("scaling")?.copy(),
                        )),
                    ),
                    (
                        AVVideoCompressionPropertiesKey,
                        Retained::into_super(Retained::into_super(props)),
                    ),
                ]);
                let input = AVAssetWriterInput::assetWriterInputWithMediaType_outputSettings(
                    video_type,
                    Some(&settings),
                );
                (out, input)
            }
        };
        video_out.setAlwaysCopiesSampleData(false);
        vreader.addOutput(&video_out);
        video_in.setTransform(video_track.preferredTransform());
        video_in.setExpectsMediaDataInRealTime(false);
        if !writer.canAddInput(&video_in) {
            return Err("These video settings aren’t supported".into());
        }
        writer.addInput(&video_in);

        // ---- audio
        let mut master_gain = 1.0f64;
        let audio_asset: Retained<AVAsset>;
        let mut mix_params = Vec::new();
        match &job.stems {
            Some(stems) => {
                let comp = AVMutableComposition::composition();
                master_gain = stems.iter().map(|s| s.2).fold(1.0f64, f64::max);
                for (path, offset, gain) in stems {
                    if *gain <= 0.0 {
                        continue;
                    }
                    let ct = comp
                        .addMutableTrackWithMediaType_preferredTrackID(
                            audio_type,
                            kCMPersistentTrackID_Invalid,
                        )
                        .ok_or("Could not create audio track")?;
                    place_audio(&ct, path, *offset, 0.0, vdur)?;
                    // AVAudioMix volume is 0…1; louder than 100 % is applied as a master gain.
                    let p = AVMutableAudioMixInputParameters::audioMixInputParametersWithTrack(
                        Some(&ct),
                    );
                    p.setVolume_atTime((gain / master_gain) as f32, kCMTimeZero);
                    mix_params.push(Retained::into_super(p));
                }
                audio_asset = Retained::into_super(Retained::into_super(comp));
            }
            None => audio_asset = Retained::into_super(asset.clone()),
        }
        let audio_tracks = audio_asset.tracksWithMediaType(audio_type);
        let areader = AVAssetReader::assetReaderWithAsset_error(&audio_asset).map_err(err)?;
        let mut audio = None;
        if audio_tracks.count() > 0 {
            let pcm = settings_dict(&[
                (AVFormatIDKey, num_u32(u32::from_be_bytes(*b"lpcm"))),
                (AVSampleRateKey, num_f64(SR)),
                (AVNumberOfChannelsKey, num_u32(2)),
                (AVLinearPCMBitDepthKey, num_u32(16)),
                (AVLinearPCMIsFloatKey, num_bool(false)),
                (AVLinearPCMIsBigEndianKey, num_bool(false)),
                (AVLinearPCMIsNonInterleaved, num_bool(false)),
            ]);
            let out =
                AVAssetReaderAudioMixOutput::assetReaderAudioMixOutputWithAudioTracks_audioSettings(
                    &audio_tracks,
                    Some(&pcm),
                );
            if !mix_params.is_empty() {
                let mix = AVMutableAudioMix::audioMix();
                mix.setInputParameters(&NSArray::from_retained_slice(&mix_params));
                out.setAudioMix(Some(&mix));
            }
            areader.addOutput(&out);
            let aac = settings_dict(&[
                (AVFormatIDKey, num_u32(u32::from_be_bytes(*b"aac "))),
                (AVSampleRateKey, num_f64(SR)),
                (AVNumberOfChannelsKey, num_u32(2)),
                (AVEncoderBitRateKey, num_u32(job.audio_bitrate)),
            ]);
            let audio_in = AVAssetWriterInput::assetWriterInputWithMediaType_outputSettings(
                audio_type,
                Some(&aac),
            );
            audio_in.setExpectsMediaDataInRealTime(false);
            writer.addInput(&audio_in);
            audio = Some((out, audio_in));
        }

        if !vreader.startReading() || (audio.is_some() && !areader.startReading()) {
            return Err("Could not read the recording".into());
        }
        if !writer.startWriting() {
            return Err(writer
                .error()
                .map(|e| e.localizedDescription().to_string())
                .unwrap_or("Could not write the video".into()));
        }
        writer.startSessionAtSourceTime(kCMTimeZero);

        let reached = std::sync::Arc::new(Reached::default());
        // Ends the reading threads. A reader may only be cancelled when no
        // thread is reading from it: doing both at once crashes or hangs.
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let pump = |out: Retained<AVAssetReaderOutput>,
                    input: Retained<AVAssetWriterInput>,
                    reader: Retained<AVAssetReader>,
                    gain: f32,
                    reached: Option<std::sync::Arc<Reached>>| {
            let (out, input, writer, reader) = (
                SendBox(out),
                SendBox(input),
                SendBox(writer.clone()),
                SendBox(reader),
            );
            let stop = stop.clone();
            std::thread::spawn(move || {
                let (out, input, writer, reader) = (out, input, writer, reader);
                let alive = || {
                    writer.0.status() == AVAssetWriterStatus::Writing
                        && reader.0.status() == AVAssetReaderStatus::Reading
                };
                'samples: while !stop.load(Ordering::SeqCst) {
                    let Some(buf) = out.0.copyNextSampleBuffer() else {
                        break;
                    };
                    if gain != 1.0 {
                        amplify(&buf, gain);
                    }
                    if let Some(r) = &reached {
                        r.note(&buf);
                    }
                    while !input.0.isReadyForMoreMediaData() {
                        if stop.load(Ordering::SeqCst) || !alive() {
                            break 'samples;
                        }
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    if !input.0.appendSampleBuffer(&buf) {
                        stop.store(true, Ordering::SeqCst);
                        break;
                    }
                }
                input.0.markAsFinished();
            })
        };
        let t1 = pump(
            video_out.into_super(),
            video_in,
            vreader.clone(),
            1.0,
            Some(reached.clone()),
        );
        let t2 = audio.map(|(out, input)| {
            pump(
                Retained::into_super(out),
                input,
                areader.clone(),
                master_gain as f32,
                None,
            )
        });
        let mut cancelled = false;
        while !t1.is_finished() || t2.as_ref().map(|t| !t.is_finished()).unwrap_or(false) {
            if job.cancel.load(Ordering::SeqCst) && !cancelled {
                cancelled = true;
                stop.store(true, Ordering::SeqCst);
            }
            (job.progress)((reached.get() / vdur).clamp(0.0, 0.99));
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = t1.join();
        if let Some(t2) = t2 {
            let _ = t2.join();
        }
        if stop.load(Ordering::SeqCst) {
            vreader.cancelReading();
            areader.cancelReading();
        }
        if cancelled {
            writer.cancelWriting();
            let _ = std::fs::remove_file(&job.tmp);
            return Err("cancelled".into());
        }
        let writing = writer.status() == AVAssetWriterStatus::Writing;
        if writing
            && (stopped_early(&vreader)
                || stopped_early(&areader)
                || reached.short_of(&video_track))
        {
            writer.cancelWriting();
            let _ = std::fs::remove_file(&job.tmp);
            return Err(crate::i18n::tr(UNREADABLE).into());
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
            let _ = std::fs::remove_file(&job.tmp);
            let msg = writer
                .error()
                .map(|e| e.localizedDescription().to_string())
                .unwrap_or_else(|| "unknown".into());
            return Err(format!("Saving the video failed: {msg}"));
        }
        (job.progress)(1.0);
        std::fs::rename(&job.tmp, job.out).map_err(|e| e.to_string())
    }
}

/// Replaces the audio of the movie `video` with its separately recorded system
/// audio and microphone, mixed at `system_gain` / `mic_gain` (1.0 = 100 %).
/// The video is copied untouched.
pub fn remix_audio(
    video: &Path,
    placed: &[Placed],
    system_gain: f64,
    mic_gain: f64,
) -> Result<(), String> {
    use crate::sideaudio::Source;
    let stems: Stems = placed
        .iter()
        .map(|p| {
            (
                p.path.clone(),
                p.offset,
                if p.kind == Source::System {
                    system_gain
                } else {
                    mic_gain
                },
            )
        })
        .collect();
    let tmp = video.with_extension(format!(
        "mixing.{}",
        video.extension().and_then(|e| e.to_str()).unwrap_or("mp4")
    ));
    let cancel = std::sync::atomic::AtomicBool::new(false);
    convert(&Conversion {
        video,
        encoding: None,
        stems: Some(stems),
        audio_bitrate: 192_000,
        out: video,
        tmp,
        progress: &|_| {},
        cancel: &cancel,
        for_sharing: false,
    })
}

/// Joins the separately recorded track of each segment into one audio file that
/// lines up with the joined movie. `parts`: per joined segment, its audio file
/// and offset (if it has one) and the length it takes in the movie.
pub fn join_stem(parts: &[(Option<(PathBuf, f64)>, f64)], out: &Path) -> Result<(), String> {
    if parts.iter().all(|(p, _)| p.is_none()) {
        return Err("no audio".into());
    }
    unsafe {
        let audio_type = AVMediaTypeAudio.ok_or("no audio type")?;
        let comp = AVMutableComposition::composition();
        let track = comp
            .addMutableTrackWithMediaType_preferredTrackID(audio_type, kCMPersistentTrackID_Invalid)
            .ok_or("Could not create audio track")?;
        let mut base = 0.0;
        for (part, span) in parts {
            if let Some((path, offset)) = part {
                place_audio(&track, path, *offset, base, *span)?;
            }
            base += span;
        }
        // Silence up to the very end, so the track is exactly as long as the movie.
        let total = CMTime::new((base * SR).round() as i64, SR as i32);
        let tmp = out.with_extension("joining.m4a");
        let _ = std::fs::remove_file(&tmp);
        let export = AVAssetExportSession::exportSessionWithAsset_presetName(
            &comp,
            AVAssetExportPresetAppleM4A,
        )
        .ok_or("Could not create export session")?;
        export.setOutputURL(Some(&file_url(&tmp)));
        export.setOutputFileType(AVFileTypeAppleM4A);
        export.setTimeRange(CMTimeRange {
            start: kCMTimeZero,
            duration: total,
        });
        let (tx, rx) = mpsc::channel::<()>();
        let tx = Mutex::new(Some(tx));
        let block = RcBlock::new(move || {
            if let Some(tx) = tx.lock().unwrap_or_else(|p| p.into_inner()).take() {
                let _ = tx.send(());
            }
        });
        export.exportAsynchronouslyWithCompletionHandler(&block);
        if rx.recv_timeout(Duration::from_secs(1800)).is_err() {
            export.cancelExport();
            std::thread::sleep(Duration::from_millis(500));
        }
        if export.status() != AVAssetExportSessionStatus::Completed {
            let _ = std::fs::remove_file(&tmp);
            let msg = export
                .error()
                .map(|e| e.localizedDescription().to_string())
                .unwrap_or_else(|| "unknown".into());
            return Err(format!("Saving the separate audio failed: {msg}"));
        }
        std::fs::rename(&tmp, out).map_err(|e| e.to_string())
    }
}

/// Multiplies 16-bit PCM samples in place, with a soft limiter instead of hard clipping.
unsafe fn amplify(buf: &CMSampleBuffer, gain: f32) {
    let Some(block) = buf.data_buffer() else {
        return;
    };
    let len = block.data_length();
    let mut bytes = vec![0u8; len];
    let Some(ptr) = std::ptr::NonNull::new(bytes.as_mut_ptr().cast()) else {
        return;
    };
    if block.copy_data_bytes(0, len, ptr) != 0 {
        return;
    }
    for s in bytes.as_chunks_mut::<2>().0 {
        let x = i16::from_le_bytes(*s) as f32 / 32768.0 * gain;
        // Linear up to 0.8, then eases smoothly toward full scale.
        let y = if x.abs() <= 0.8 {
            x
        } else {
            x.signum() * (0.8 + 0.2 * ((x.abs() - 0.8) / 0.2).tanh())
        };
        s.copy_from_slice(&((y * 32767.0) as i16).to_le_bytes());
    }
    let _ = CMBlockBuffer::replace_data_bytes(ptr, &block, 0, len);
}

/// Seconds of playable video in `path` (0 if missing, empty or unreadable,
/// e.g. a movie whose index was never written because the app was killed).
pub fn playable_seconds(path: &Path) -> f64 {
    if !std::fs::metadata(path)
        .map(|m| m.len() > 0)
        .unwrap_or(false)
    {
        return 0.0;
    }
    unsafe {
        let asset = AVURLAsset::URLAssetWithURL_options(&file_url(path), None);
        let has_video = AVMediaTypeVideo
            .map(|vt| asset.tracksWithMediaType(vt).count() > 0)
            .unwrap_or(false);
        let d = asset.duration().seconds();
        if has_video && d.is_finite() && d > 0.0 {
            d
        } else {
            0.0
        }
    }
}

/// Whether an export could copy the video and mix the audio of `path` in full.
pub fn reads_to_end(path: &Path) -> bool {
    unsafe {
        let asset = AVURLAsset::URLAssetWithURL_options(&file_url(path), None);
        let (Some(video_type), Some(audio_type)) = (AVMediaTypeVideo, AVMediaTypeAudio) else {
            return false;
        };
        let drain = |out: &AVAssetReaderOutput, reached: &Reached| {
            let Ok(reader) = AVAssetReader::assetReaderWithAsset_error(&asset) else {
                return false;
            };
            reader.addOutput(out);
            if !reader.startReading() {
                return false;
            }
            while let Some(buf) = out.copyNextSampleBuffer() {
                reached.note(&buf);
            }
            !stopped_early(&reader)
        };
        let video = asset.tracksWithMediaType(video_type).firstObject();
        let audio = asset.tracksWithMediaType(audio_type);
        if video.is_none() && audio.count() == 0 {
            return false;
        }
        if let Some(track) = video {
            let out = AVAssetReaderTrackOutput::assetReaderTrackOutputWithTrack_outputSettings(
                &track, None,
            );
            out.setAlwaysCopiesSampleData(false);
            let reached = Reached::default();
            if !drain(&out, &reached) || reached.short_of(&track) {
                return false;
            }
        }
        if audio.count() == 0 {
            return true;
        }
        let pcm = settings_dict(&[(AVFormatIDKey, num_u32(u32::from_be_bytes(*b"lpcm")))]);
        let out =
            AVAssetReaderAudioMixOutput::assetReaderAudioMixOutputWithAudioTracks_audioSettings(
                &audio,
                Some(&pcm),
            );
        drain(&out, &Reached::default())
    }
}

pub fn has_audio(path: &Path) -> bool {
    unsafe {
        let asset = AVURLAsset::URLAssetWithURL_options(&file_url(path), None);
        AVMediaTypeAudio.is_some_and(|t| asset.tracksWithMediaType(t).count() > 0)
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
pub(crate) unsafe fn read_pcm(path: &Path, start: f64, dur: f64) -> Option<(f64, Vec<f32>)> {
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
    let out = AVAssetReaderAudioMixOutput::assetReaderAudioMixOutputWithAudioTracks_audioSettings(
        &tracks,
        Some(&pcm),
    );
    reader.addOutput(&out);
    if !reader.startReading() {
        log::info!(
            "seam: reader failed: {:?}",
            reader.error().map(|e| e.localizedDescription().to_string())
        );
        return None;
    }
    let mut first: Option<f64> = None;
    let mut samples = Vec::new();
    while let Some(buf) = out.copyNextSampleBuffer() {
        if first.is_none() {
            first = Some(buf.presentation_time_stamp().seconds());
        }
        let Some(block) = buf.data_buffer() else {
            continue;
        };
        let len = block.data_length();
        let mut bytes = vec![0u8; len];
        if block.copy_data_bytes(0, len, std::ptr::NonNull::new(bytes.as_mut_ptr().cast())?) != 0 {
            continue;
        }
        for frame in bytes.as_chunks::<4>().0 {
            let l = i16::from_le_bytes([frame[0], frame[1]]) as f32;
            let r = i16::from_le_bytes([frame[2], frame[3]]) as f32;
            samples.push((l + r) / 65536.0);
        }
    }
    log::debug!(
        "seam: read {} samples from {:.3}",
        samples.len(),
        first.unwrap_or(-1.0)
    );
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
            if xx <= 0.0 || yy <= 0.0 {
                0.0
            } else {
                xy / (xx * yy).sqrt()
            }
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
/// Joins the segments into `out`. Returns, for each segment used (by index),
/// how long it lasts in the joined movie.
pub fn finalize_segments_cut(
    segments: &[PathBuf],
    cuts: &[Option<f64>],
    out: &Path,
) -> Result<Vec<(usize, f64)>, String> {
    let indexed: Vec<usize> = (0..segments.len())
        .filter(|&i| usable(&segments[i]))
        .collect();
    let pairs: Vec<(&PathBuf, Option<f64>)> = indexed
        .iter()
        .map(|&i| (&segments[i], cuts.get(i).copied().flatten()))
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
        for (i, p) in segments.iter().enumerate() {
            if indexed.contains(&i) {
                let _ = std::fs::remove_file(p);
            } else {
                drop_damaged(p, out);
            }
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
            return Ok(vec![(indexed[0], unsafe {
                AVURLAsset::URLAssetWithURL_options(&file_url(out), None)
                    .duration()
                    .seconds()
            })]);
        }
        _ => {}
    }
    match unsafe { concat(&pairs, out) } {
        Ok(spans) => {
            cleanup();
            Ok(spans.into_iter().map(|(k, d)| (indexed[k], d)).collect())
        }
        Err(e) => {
            // Never lose footage: keep every part as a visible file next to the main one.
            let owned: Vec<PathBuf> = parts.iter().map(|p| (*p).clone()).collect();
            keep_parts(&owned, out);
            Err(format!("{e}. Each part was saved as a separate file."))
        }
    }
}

/// Removes a part that can't be played. One with something in it goes to the Trash
/// under a readable name, and the user is told: a repair tool may still save it.
fn drop_damaged(part: &Path, out: &Path) {
    if std::fs::metadata(part).map(|m| m.len()).unwrap_or(0) < 100_000 {
        let _ = std::fs::remove_file(part);
        return;
    }
    log::error!("damaged part moved to the Trash: {}", part.display());
    let ext = part.extension().and_then(|e| e.to_str()).unwrap_or("mp4");
    let item = crate::project::dir_of(out).unwrap_or_else(|| out.to_path_buf());
    let named = part.with_file_name(format!(
        "{} (damaged part).{ext}",
        crate::project::title_of(&item)
    ));
    let file = match std::fs::rename(part, &named) {
        Ok(()) => named,
        Err(_) => part.to_path_buf(),
    };
    let _ = crate::native::move_to_trash(&file.to_string_lossy());
    let _ = crate::capture::lock(&crate::WARNING).get_or_insert(crate::PART_DAMAGED.into());
}

/// Saves each playable segment as its own visible file: `out`, `out (part 2)`, …
/// Unplayable segments are removed (to the Trash when there is something in them).
pub fn keep_parts(segments: &[PathBuf], out: &Path) {
    let stem = out
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Cuecast")
        .to_string();
    let ext = out
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("mp4")
        .to_string();
    let mut n = 0;
    for p in segments {
        if !usable(p) {
            drop_damaged(p, out);
            continue;
        }
        n += 1;
        let dest = if n == 1 {
            out.to_path_buf()
        } else {
            // Inside a project only its main video shows in the Library, so the
            // other parts go next to the project, where the user can find them.
            match crate::project::dir_of(out).filter(|d| out.parent() == Some(d.as_path())) {
                Some(dir) => {
                    let title = dir
                        .file_stem()
                        .map(|s| s.to_string_lossy().to_string())
                        .unwrap_or_else(|| stem.clone());
                    let base = dir.parent().unwrap_or(&dir);
                    let mut d = base.join(format!("{title} (part {n}).{ext}"));
                    let mut k = 2;
                    while d.exists() {
                        d = base.join(format!("{title} (part {n}) {k}.{ext}"));
                        k += 1;
                    }
                    d
                }
                None => out.with_file_name(format!("{stem} (part {n}).{ext}")),
            }
        };
        if std::fs::rename(p, &dest).is_ok() {
            make_visible(&dest);
        }
    }
}

/// Returns (index in `parts`, seconds it lasts in the joined movie).
unsafe fn concat(
    parts: &[(&PathBuf, Option<f64>)],
    out: &Path,
) -> Result<Vec<(usize, f64)>, String> {
    let mut spans = Vec::new();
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
            Some(CMTimeRange {
                start: tr.start,
                duration: limit.subtract(tr.start),
            })
        } else {
            None
        }
    };
    for (k, (part, cut)) in parts.iter().enumerate() {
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
                let c = if snapped > 0.0 && snapped < dur.seconds() {
                    snapped
                } else {
                    *c
                };
                dur = CMTime::new((c * 48_000.0).round() as i64, 48_000);
            }
        }
        spans.push((k, dur.seconds()));
        if let Some(vt) = asset.tracksWithMediaType(video_type).firstObject() {
            let Some(tr) = clip(vt.timeRange(), dur) else {
                cursor = cursor.add(dur);
                continue;
            };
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
                let last = CMTimeRange {
                    start: end.subtract(frame),
                    duration: frame,
                };
                let at = cursor.add(end);
                if vtrack
                    .insertTimeRange_ofTrack_atTime_error(last, &vt, at)
                    .is_ok()
                {
                    vtrack.scaleTimeRange_toDuration(
                        CMTimeRange {
                            start: at,
                            duration: frame,
                        },
                        gap,
                    );
                }
            }
        }
        for (i, at) in asset.tracksWithMediaType(audio_type).iter().enumerate() {
            if atracks.len() <= i {
                let t = comp
                    .addMutableTrackWithMediaType_preferredTrackID(
                        audio_type,
                        kCMPersistentTrackID_Invalid,
                    )
                    .ok_or("Could not create audio track")?;
                atracks.push(t);
            }
            let Some(tr) = clip(at.timeRange(), dur) else {
                continue;
            };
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
    let export = AVAssetExportSession::exportSessionWithAsset_presetName(
        &comp,
        AVAssetExportPresetPassthrough,
    )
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
        let msg = export
            .error()
            .map(|e| e.localizedDescription().to_string())
            .unwrap_or_else(|| "unknown".into());
        return Err(format!("Joining segments failed: {msg}"));
    }
    std::fs::rename(&tmp, out).map_err(|e| e.to_string())?;
    Ok(spans)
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
        let at = if duration > 1.5 {
            CMTime::new(1, 1)
        } else {
            kCMTimeZero
        };
        let thumbnail = gen
            .copyCGImageAtTime_actualTime_error(at, std::ptr::null_mut())
            .ok()
            .and_then(|img| {
                let rep = NSBitmapImageRep::initWithCGImage(NSBitmapImageRep::alloc(), &img);
                rep.representationUsingType_properties(
                    NSBitmapImageFileType::JPEG,
                    &NSDictionary::new(),
                )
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

#[cfg(test)]
mod export_tests {
    use super::*;
    /// CUECAST_TEST_PROJECT=<.cuecast dir> CUECAST_TEST_OUT=<dir> cargo test export_smoke -- --nocapture
    #[test]
    fn export_smoke() {
        let (Ok(proj), Ok(out)) = (
            std::env::var("CUECAST_TEST_PROJECT"),
            std::env::var("CUECAST_TEST_OUT"),
        ) else {
            return;
        };
        let proj = PathBuf::from(proj);
        let video = proj.join("recording.mp4");
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let cases: Vec<(&str, Option<VideoEncoding>, Option<Stems>)> = vec![
            (
                "high_h264",
                Some(VideoEncoding {
                    hevc: false,
                    width: 1920,
                    height: 1080,
                    bitrate: 8_000_000,
                }),
                None,
            ),
            (
                "low_hevc",
                Some(VideoEncoding {
                    hevc: true,
                    width: 960,
                    height: 540,
                    bitrate: 1_000_000,
                }),
                None,
            ),
            (
                "medium_mic50",
                Some(VideoEncoding {
                    hevc: false,
                    width: 1280,
                    height: 720,
                    bitrate: 4_000_000,
                }),
                Some(vec![(proj.join("microphone.m4a"), 0.0, 0.5)]),
            ),
            (
                "original_mic200",
                None,
                Some(vec![(proj.join("microphone.m4a"), 0.0, 2.0)]),
            ),
        ];
        for (name, enc, stems) in cases {
            let dest = PathBuf::from(&out).join(format!("{name}.mp4"));
            let t = std::time::Instant::now();
            let r = convert(&Conversion {
                video: &video,
                encoding: enc,
                stems,
                audio_bitrate: 128_000,
                out: &dest,
                tmp: PathBuf::from(&out).join(format!(".{name}.exporting.mp4")),
                progress: &|_| {},
                cancel: &cancel,
                for_sharing: true,
            });
            println!("{name}: {:?} in {:.2}s", r, t.elapsed().as_secs_f64());
        }
    }
}

#[cfg(test)]
mod read_failure_tests {
    use super::*;

    const MOVIE: &[u8] = include_bytes!("../tests/fixtures/two-audio-tracks.mp4");

    /// Ten seconds whose last frame starts at 4 s.
    const STILL_ENDING: &[u8] = include_bytes!("../tests/fixtures/still-ending.mp4");

    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("cuecast-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Folder(dir)
        }

        fn movie(&self, bytes: &[u8]) -> PathBuf {
            let path = self.0.join("recording.mp4");
            std::fs::write(&path, bytes).unwrap();
            path
        }

        fn files(&self) -> Vec<String> {
            let mut names: Vec<String> = std::fs::read_dir(&self.0)
                .unwrap()
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| !n.contains(".mp4.sb-"))
                .collect();
            names.sort();
            names
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn export(
        folder: &Folder,
        video: &Path,
        encoding: Option<VideoEncoding>,
        stems: Option<Stems>,
    ) -> Result<(), String> {
        convert(&Conversion {
            video,
            encoding,
            stems,
            audio_bitrate: 128_000,
            out: &folder.0.join("exported.mp4"),
            tmp: folder.0.join(".exported.mp4.exporting-1.mp4"),
            progress: &|_| {},
            cancel: &std::sync::atomic::AtomicBool::new(false),
            for_sharing: true,
        })
    }

    fn encodings() -> [Option<VideoEncoding>; 2] {
        let encode = VideoEncoding {
            hevc: false,
            width: 160,
            height: 120,
            bitrate: 200_000,
        };
        [None, Some(encode)]
    }

    #[test]
    fn a_readable_movie_is_exported_whole() {
        for (movie, encoding) in [MOVIE, STILL_ENDING]
            .into_iter()
            .flat_map(|m| encodings().map(|e| (m, e)))
        {
            let folder = Folder::new("export-whole");
            let video = folder.movie(movie);
            export(&folder, &video, encoding, None).unwrap();
            let secs = playable_seconds(&folder.0.join("exported.mp4"));
            assert!((secs - 10.0).abs() < 0.2, "{secs}");
        }
    }

    #[test]
    fn a_movie_that_stops_being_readable_is_not_exported() {
        for encoding in encodings() {
            let folder = Folder::new("export-cut");
            let video = folder.movie(&MOVIE[..MOVIE.len() / 2]);
            std::fs::write(folder.0.join("exported.mp4"), b"earlier export").unwrap();
            let result = export(&folder, &video, encoding, None);
            assert!(result.is_err());
            assert_eq!(
                std::fs::read(folder.0.join("exported.mp4")).unwrap(),
                b"earlier export"
            );
            assert_eq!(folder.files(), ["exported.mp4", "recording.mp4"]);
        }
    }

    #[test]
    fn a_cut_video_is_not_exported_with_whole_separate_audio() {
        for encoding in encodings() {
            let folder = Folder::new("export-stems");
            let video = folder.movie(&MOVIE[..MOVIE.len() / 2]);
            let voice = folder.0.join("voice.mp4");
            std::fs::write(&voice, MOVIE).unwrap();
            for gain in [0.0, 0.5] {
                let stems = Some(vec![(voice.clone(), 0.0, gain)]);
                assert!(export(&folder, &video, encoding.clone(), stems).is_err());
                assert_eq!(folder.files(), ["recording.mp4", "voice.mp4"]);
            }
        }
    }

    #[test]
    fn audio_tracks_are_merged_only_when_all_of_the_movie_is_readable() {
        let folder = Folder::new("merge");
        let video = folder.movie(MOVIE);
        assert_eq!(merge_audio_tracks(&video), Ok(true));
        assert!((playable_seconds(&video) - 10.0).abs() < 0.2);

        let cut = &MOVIE[..MOVIE.len() / 2];
        let video = folder.movie(cut);
        assert!(merge_audio_tracks(&video).is_err());
        assert_eq!(std::fs::read(&video).unwrap(), cut);
        assert_eq!(folder.files(), ["recording.mp4"]);
    }

    /// Cancelling while samples were being read could crash the app or hang.
    #[test]
    fn a_cancelled_export_stops_cleanly() {
        let folder = Folder::new("export-cancel");
        let video = folder.movie(MOVIE);
        for round in 0..40 {
            let result = convert(&Conversion {
                video: &video,
                encoding: encodings()[round % 2].clone(),
                stems: None,
                audio_bitrate: 128_000,
                out: &folder.0.join("exported.mp4"),
                tmp: folder.0.join(".exported.mp4.exporting-1.mp4"),
                progress: &|_| {},
                cancel: &std::sync::atomic::AtomicBool::new(true),
                for_sharing: true,
            });
            assert_eq!(result, Err("cancelled".into()));
            assert_eq!(folder.files(), ["recording.mp4"]);
        }
    }

    #[test]
    fn a_recording_is_kept_when_its_new_audio_is_unreadable() {
        let folder = Folder::new("remix");
        let video = folder.movie(MOVIE);
        let voice = folder.0.join("voice.mp4");
        std::fs::write(&voice, &MOVIE[..MOVIE.len() / 2]).unwrap();
        let placed = [Placed {
            kind: crate::sideaudio::Source::Mic,
            path: voice,
            offset: 0.0,
        }];
        assert!(remix_audio(&video, &placed, 1.0, 1.0).is_err());
        assert_eq!(std::fs::read(&video).unwrap(), MOVIE);
        assert_eq!(folder.files(), ["recording.mp4", "voice.mp4"]);
    }
}
