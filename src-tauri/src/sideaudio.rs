//! Separate system-audio and microphone recordings, so their volumes can be set
//! independently. ScreenCaptureKit's `SCRecordingOutput` always writes one mixed
//! audio track; the same stream also hands us system audio and microphone as
//! separate sample buffers, which are saved here (one pair of files per segment).
//! When recording stops they are lined up with the movie and remixed at the
//! chosen volumes (see `media::remix_audio`). A backup microphone recording
//! (see `ownmic`) stands in when the screen recorder delivers no microphone. The movie's own mix stays as the
//! fallback, so a problem here can never cost the recording.

use std::path::{Path, PathBuf};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Mutex};
use std::time::Duration;

use block2::RcBlock;
use objc2::rc::Retained;
use objc2_av_foundation::*;
use objc2_avf_audio::{AVEncoderBitRateKey, AVFormatIDKey, AVNumberOfChannelsKey, AVSampleRateKey};
use objc2_core_foundation::CFRetained;
use objc2_core_media::{
    kCMBlockBufferAssureMemoryNowFlag, CMAudioFormatDescriptionGetStreamBasicDescription,
    CMAudioSampleBufferCreateReadyWithPacketDescriptions, CMBlockBuffer, CMFormatDescription,
    CMSampleBuffer, CMTime,
};

use crate::capture::{lock, SendBox};
use crate::media::{file_url, num_f64, num_u32, settings_dict};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Source {
    System,
    Mic,
}

/// A finished side recording: file + host-clock time (s) of its first sample.
#[derive(Clone, Debug)]
pub struct Track {
    pub path: PathBuf,
    pub origin: f64,
}

/// Side recordings belonging to one movie segment.
#[derive(Clone, Debug, Default)]
pub struct Side {
    pub system: Option<Track>,
    pub mic: Option<Track>,
    /// Host-clock time (s) at which the segment's movie started (estimate).
    pub video_origin: Option<f64>,
    /// `mic` came from Cuecast's own microphone recorder: the movie itself has
    /// no microphone audio, so it must be mixed in.
    pub mic_own: bool,
}

impl Side {
    pub fn files(&self) -> Vec<PathBuf> {
        [&self.system, &self.mic]
            .iter()
            .filter_map(|t| t.as_ref().map(|t| t.path.clone()))
            .collect()
    }
}

struct Writer {
    writer: Retained<AVAssetWriter>,
    input: Retained<AVAssetWriterInput>,
    path: PathBuf,
    origin: f64,
    rate: f64,
    /// Host-clock time (s) up to which audio has been written.
    next: f64,
    /// Time (s) lost bit by bit because the device's clock runs a little slow;
    /// below zero when it runs fast and what was written is too long.
    slip: f64,
}

struct Entry {
    /// Stream (address) whose buffers belong to this segment.
    stream: usize,
    /// Recording output (address) of this segment's movie.
    output: usize,
    open: bool,
    /// Its files are being (or have been) finished.
    closing: bool,
    base: PathBuf,
    system: Option<Writer>,
    mic: Option<Writer>,
    /// Backup microphone from Cuecast's own recorder (see `ownmic`).
    own: Option<Writer>,
    own_failed: bool,
    /// The screen recorder delivered microphone audio (so the movie has it).
    mic_seen: bool,
    failed: bool,
    video_origin: Option<f64>,
    /// Timestamps (host clock) of the first video frames of this segment's stream.
    frames: Vec<f64>,
}

static ENABLED: AtomicBool = AtomicBool::new(false);
/// Highest peak (f32 bits) since the meter last read it, per source.
static PEAK_SYSTEM: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static PEAK_MIC: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Records an audio buffer's peak level for the live meter.
pub fn note_level(src: Source, peak: f32) {
    let cell = if src == Source::System {
        &PEAK_SYSTEM
    } else {
        &PEAK_MIC
    };
    if peak > 0.0 {
        cell.fetch_max(peak.to_bits(), Ordering::Relaxed);
    }
}

/// (system, microphone) peaks since the last call, at the chosen volumes.
pub fn take_levels() -> (f32, f32) {
    let (gs, gm) = gains();
    let s = f32::from_bits(PEAK_SYSTEM.swap(0, Ordering::Relaxed)) * gs as f32;
    let m = f32::from_bits(PEAK_MIC.swap(0, Ordering::Relaxed)) * gm as f32;
    (s.min(1.0), m.min(1.0))
}

static REQUESTED: Mutex<(bool, bool)> = Mutex::new((false, false));

/// The microphone couldn't be started; the recording goes on without it.
pub fn mic_dropped() {
    lock(&REQUESTED).1 = false;
}

/// (system audio, microphone) the user asked to record.
pub fn requested() -> (bool, bool) {
    *lock(&REQUESTED)
}

static GAINS: Mutex<(f64, f64)> = Mutex::new((1.0, 1.0));

/// (system, microphone) volume of the current recording.
pub fn gains() -> (f64, f64) {
    *lock(&GAINS)
}

static ENTRIES: Mutex<Vec<SendBox<Entry>>> = Mutex::new(Vec::new());

/// Starts a new session. Side recording only runs when a custom volume is set.
pub fn reset(enabled: bool, system_gain: f64, mic_gain: f64, wants_system: bool, wants_mic: bool) {
    ENABLED.store(enabled, Ordering::SeqCst);
    *lock(&REQUESTED) = (wants_system, wants_mic);
    *lock(&GAINS) = (system_gain.clamp(0.0, 2.0), mic_gain.clamp(0.0, 2.0));
    lock(&ENTRIES).clear();
}

pub fn enabled() -> bool {
    ENABLED.load(Ordering::SeqCst)
}

/// Side file path for segment file `seg` (hidden, next to it).
fn side_path(seg: &Path, src: Source) -> PathBuf {
    side_named(
        seg,
        if src == Source::System {
            "system"
        } else {
            "mic"
        },
    )
}

fn side_named(seg: &Path, kind: &str) -> PathBuf {
    let name = seg
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(".Cuecast");
    seg.with_file_name(format!("{name}.{kind}.m4a"))
}

/// A buffer from Cuecast's own microphone recorder: kept as a backup
/// microphone track of every segment being recorded.
pub fn on_own_mic(buf: &CMSampleBuffer) {
    note_level(Source::Mic, unsafe { crate::capture::peak_level(buf) });
    if !enabled() {
        return;
    }
    let mut entries = lock(&ENTRIES);
    for e in entries.iter_mut().filter(|e| e.0.open && !e.0.own_failed) {
        let e = &mut e.0;
        unsafe {
            if e.own.is_none() {
                match create_writer(&side_named(&e.base, "ownmic"), buf) {
                    Ok(w) => e.own = Some(w),
                    Err(err) => {
                        log::warn!("backup microphone unavailable: {err}");
                        e.own_failed = true;
                        continue;
                    }
                }
            }
            let Some(w) = e.own.as_mut() else { continue };
            if !append(w, buf) {
                e.own_failed = true;
            }
        }
    }
}

/// A new segment `index` (file `seg`) starts recording on `stream` via `output`.
pub fn begin(index: usize, stream: usize, output: usize, seg: &Path) {
    if !enabled() {
        return;
    }
    let mut entries = lock(&ENTRIES);
    while entries.len() < index {
        entries.push(SendBox(Entry {
            stream: 0,
            output: 0,
            open: false,
            closing: false,
            base: PathBuf::new(),
            system: None,
            mic: None,
            own: None,
            own_failed: true,
            mic_seen: false,
            failed: true,
            video_origin: None,
            frames: Vec::new(),
        }));
    }
    let e = Entry {
        stream,
        output,
        open: true,
        closing: false,
        base: seg.to_path_buf(),
        system: None,
        mic: None,
        own: None,
        own_failed: false,
        mic_seen: false,
        failed: false,
        video_origin: None,
        frames: Vec::new(),
    };
    if entries.len() == index {
        entries.push(SendBox(e));
    } else {
        entries[index] = SendBox(e);
    }
}

/// Called when a recording output reports that it started writing.
pub fn output_started(output: usize) {
    if !enabled() {
        return;
    }
    let now = host_now();
    for e in lock(&ENTRIES).iter_mut() {
        if e.0.output == output && e.0.video_origin.is_none() {
            e.0.video_origin = Some(now);
        }
    }
}

pub fn host_now() -> f64 {
    unsafe {
        objc2_core_media::CMClock::host_time_clock()
            .time()
            .seconds()
    }
}

/// A video frame with timestamp `pts` (host clock) arrived from `stream`.
pub fn on_frame(stream: usize, pts: f64) {
    if !enabled() {
        return;
    }
    let mut entries = lock(&ENTRIES);
    if let Some(e) = entries
        .iter_mut()
        .rev()
        .find(|e| e.0.open && e.0.stream == stream)
    {
        if e.0.frames.len() < 64 {
            e.0.frames.push(pts);
        }
    }
}

/// When the segment's movie starts on the host clock: the first frame written
/// after the recording output reported starting (more exact than that report,
/// which arrives with some delay); the report's time when no frame fits.
fn movie_origin(started: Option<f64>, frames: &[f64]) -> Option<f64> {
    let Some(t) = started else {
        return frames.first().copied();
    };
    Some(
        frames
            .iter()
            .copied()
            .filter(|p| *p >= t - 0.005 && *p <= t + 0.1)
            .fold(f64::INFINITY, f64::min),
    )
    .map(|f| if f.is_finite() { f } else { t })
}

/// A sample buffer of `src` audio arrived from `stream`.
pub fn on_buffer(stream: usize, src: Source, buf: &CMSampleBuffer) {
    if !enabled() {
        return;
    }
    let mut entries = lock(&ENTRIES);
    // The newest open segment fed by this stream (during a chunk switch two
    // streams run at once, each feeding its own segment).
    let Some(e) = entries
        .iter_mut()
        .rev()
        .find(|e| e.0.open && e.0.stream == stream)
    else {
        return;
    };
    let e = &mut e.0;
    if src == Source::Mic {
        e.mic_seen = true;
    }
    #[cfg(debug_assertions)]
    if src == Source::System
        && e.system.is_some()
        && std::env::var("CUECAST_DEBUG_FAIL_SYSTEM").is_ok()
    {
        e.failed = true;
    }
    if e.failed {
        return;
    }
    let slot = if src == Source::System {
        &mut e.system
    } else {
        &mut e.mic
    };
    unsafe {
        if slot.is_none() {
            match create_writer(&side_path(&e.base, src), buf) {
                Ok(w) => *slot = Some(w),
                Err(err) => {
                    log::warn!("side audio ({src:?}) unavailable: {err}");
                    e.failed = true;
                    return;
                }
            }
        }
        let Some(w) = slot.as_mut() else { return };
        if !append(w, buf) {
            log::warn!("side audio ({src:?}) append failed");
            e.failed = true;
        }
    }
}

/// Shortest hole (s) that is filled with silence: just under the smallest
/// buffer a microphone delivers.
const HOLE: f64 = 0.010;
/// A device clock that runs slow adds up to this much (s) before it is made up
/// for. Below it, a silence would be easier to hear than the difference.
const SLIP: f64 = 0.040;
/// What is cut at once (s) when a fast clock has made the sound too long.
const TRIM: f64 = 0.010;
/// Below this level (about -45 dB) a cut can't be heard.
const QUIET: f32 = 0.005;

/// Writes `buf` at its own time. The writer simply joins the buffers it gets, so
/// a missing one (busy encoder, device hiccup) would make everything after it
/// play too early: holes are filled with silence. False if writing failed.
unsafe fn append(w: &mut Writer, buf: &CMSampleBuffer) -> bool {
    if w.writer.status() != AVAssetWriterStatus::Writing {
        return false;
    }
    let at = buf.presentation_time_stamp().seconds();
    let mut hole = at - w.next;
    if hole <= HOLE {
        // Not a missing buffer, only the clocks drifting apart.
        w.slip += hole;
        w.next = at;
        hole = 0.0;
        if w.slip > SLIP {
            hole = std::mem::take(&mut w.slip);
            w.next -= hole;
        }
    }
    if hole > 0.0 {
        let mut missing = (hole * w.rate).round() as usize;
        log::info!("side audio: {:.0} ms missing, kept in time", hole * 1000.0);
        while missing > 0 {
            if !w.input.isReadyForMoreMediaData() {
                return true; // still busy: the next buffer fills the rest
            }
            let n = missing.min(w.rate as usize);
            let Some(quiet) = silence(buf, n, w.next, w.rate) else {
                return false;
            };
            if !w.input.appendSampleBuffer(&quiet) {
                return false;
            }
            w.next += n as f64 / w.rate;
            missing -= n;
        }
    }
    if !w.input.isReadyForMoreMediaData() {
        return true; // real-time input: dropped; the next buffer fills the hole
    }
    // Too long by now: leave a little out, in a quiet moment if one comes in time.
    if w.slip <= -TRIM {
        let frames = buf.num_samples() as usize;
        let cut = ((TRIM * w.rate).round() as usize).min(frames);
        if let Some((rest, level)) = without_start(buf, cut, at, w.rate) {
            if level < QUIET || w.slip < -SLIP {
                let gone = cut as f64 / w.rate;
                w.slip += gone;
                w.next += gone;
                let Some(rest) = rest else { return true };
                if !w.input.appendSampleBuffer(&rest) {
                    return false;
                }
                w.next += (frames - cut) as f64 / w.rate;
                return true;
            }
        }
    }
    if !w.input.appendSampleBuffer(buf) {
        return false;
    }
    w.next += buf.num_samples() as f64 / w.rate;
    true
}

/// `buf` without its first `cut` frames (None if nothing is left), and how loud
/// those frames are. None for a kind of audio that can't be cut.
#[allow(clippy::type_complexity)]
unsafe fn without_start(
    buf: &CMSampleBuffer,
    cut: usize,
    at: f64,
    rate: f64,
) -> Option<(Option<CFRetained<CMSampleBuffer>>, f32)> {
    let fmt = buf.format_description()?;
    let (frame, planes) = pcm_layout(&fmt)?;
    let asbd = CMAudioFormatDescriptionGetStreamBasicDescription(&fmt);
    let float = (*asbd).mFormatFlags & 1 != 0;
    let bits = (*asbd).mBitsPerChannel;
    let frames = buf.num_samples() as usize;
    let block = buf.data_buffer()?;
    let mut bytes = vec![0u8; block.data_length()];
    if cut > frames || bytes.len() != frames * frame * planes {
        return None;
    }
    let ptr = NonNull::new(bytes.as_mut_ptr().cast())?;
    if block.copy_data_bytes(0, bytes.len(), ptr) != 0 {
        return None;
    }
    let mut level = 0f32;
    let mut rest = Vec::with_capacity((frames - cut) * frame * planes);
    for plane in bytes.chunks_exact(frames * frame) {
        let (start, end) = plane.split_at(cut * frame);
        level = match (float, bits) {
            (true, 32) => start
                .as_chunks::<4>()
                .0
                .iter()
                .fold(level, |l, s| l.max(f32::from_ne_bytes(*s).abs())),
            (false, 16) => start.as_chunks::<2>().0.iter().fold(level, |l, s| {
                l.max((i16::from_ne_bytes(*s) as f32 / 32768.0).abs())
            }),
            _ => 1.0, // unknown: taken as loud
        };
        rest.extend_from_slice(end);
    }
    if cut == frames {
        return Some((None, level));
    }
    let rest = pcm_buffer(&fmt, &rest, frames - cut, at + cut as f64 / rate, rate)?;
    Some((Some(rest), level))
}

/// Bytes per frame, and the number of separate blocks: with separate channels
/// (kAudioFormatFlagIsNonInterleaved) each has its own, and sizes are per channel.
unsafe fn pcm_layout(fmt: &CMFormatDescription) -> Option<(usize, usize)> {
    let asbd = CMAudioFormatDescriptionGetStreamBasicDescription(fmt);
    if asbd.is_null() || (*asbd).mFormatID != u32::from_be_bytes(*b"lpcm") {
        return None;
    }
    let planes = if (*asbd).mFormatFlags & (1 << 5) != 0 {
        (*asbd).mChannelsPerFrame as usize
    } else {
        1
    };
    let frame = (*asbd).mBytesPerFrame as usize;
    (frame > 0 && planes > 0).then_some((frame, planes))
}

/// `frames` of silence at time `at`, in the same format as `like`.
unsafe fn silence(
    like: &CMSampleBuffer,
    frames: usize,
    at: f64,
    rate: f64,
) -> Option<CFRetained<CMSampleBuffer>> {
    let fmt = like.format_description()?;
    let (frame, planes) = pcm_layout(&fmt)?;
    let bytes = vec![0u8; frames * frame * planes];
    pcm_buffer(&fmt, &bytes, frames, at, rate)
}

unsafe fn pcm_buffer(
    fmt: &CMFormatDescription,
    bytes: &[u8],
    frames: usize,
    at: f64,
    rate: f64,
) -> Option<CFRetained<CMSampleBuffer>> {
    let mut block: *mut CMBlockBuffer = std::ptr::null_mut();
    if CMBlockBuffer::create_with_memory_block(
        None,
        std::ptr::null_mut(),
        bytes.len(),
        None,
        std::ptr::null(),
        0,
        bytes.len(),
        kCMBlockBufferAssureMemoryNowFlag,
        NonNull::from(&mut block),
    ) != 0
    {
        return None;
    }
    // Both objects are created for us (+1), so they are released with these.
    let block = CFRetained::from_raw(NonNull::new(block)?);
    let src = NonNull::new(bytes.as_ptr() as *mut std::ffi::c_void)?;
    if CMBlockBuffer::replace_data_bytes(src, &block, 0, bytes.len()) != 0 {
        return None;
    }
    let mut out: *mut CMSampleBuffer = std::ptr::null_mut();
    if CMAudioSampleBufferCreateReadyWithPacketDescriptions(
        None,
        &block,
        fmt,
        frames as isize,
        CMTime::new((at * rate).round() as i64, rate as i32),
        std::ptr::null(),
        NonNull::from(&mut out),
    ) != 0
    {
        return None;
    }
    Some(CFRetained::from_raw(NonNull::new(out)?))
}

unsafe fn create_writer(path: &Path, buf: &CMSampleBuffer) -> Result<Writer, String> {
    let _ = std::fs::remove_file(path);
    let fmt = buf.format_description().ok_or("no audio format")?;
    let asbd = CMAudioFormatDescriptionGetStreamBasicDescription(&fmt);
    if asbd.is_null() {
        return Err("not an audio buffer".into());
    }
    let channels = (*asbd).mChannelsPerFrame.clamp(1, 2);
    let rate = if (*asbd).mSampleRate > 0.0 {
        (*asbd).mSampleRate
    } else {
        48_000.0
    };
    let ftype = AVFileTypeAppleM4A.ok_or("m4a type")?;
    let writer = AVAssetWriter::assetWriterWithURL_fileType_error(&file_url(path), ftype)
        .map_err(|e| e.localizedDescription().to_string())?;
    let settings = settings_dict(&[
        (AVFormatIDKey, num_u32(u32::from_be_bytes(*b"aac "))),
        (AVSampleRateKey, num_f64(rate)),
        (AVNumberOfChannelsKey, num_u32(channels)),
        (
            AVEncoderBitRateKey,
            num_u32(if channels == 1 { 128_000 } else { 192_000 }),
        ),
    ]);
    let audio_type = AVMediaTypeAudio.ok_or("audio type")?;
    let input = AVAssetWriterInput::assetWriterInputWithMediaType_outputSettings_sourceFormatHint(
        audio_type,
        Some(&settings),
        Some(&fmt),
    );
    input.setExpectsMediaDataInRealTime(true);
    if !writer.canAddInput(&input) {
        return Err("cannot add audio input".into());
    }
    writer.addInput(&input);
    if !writer.startWriting() {
        return Err(writer
            .error()
            .map(|e| e.localizedDescription().to_string())
            .unwrap_or_default());
    }
    let pts = buf.presentation_time_stamp();
    writer.startSessionAtSourceTime(pts);
    Ok(Writer {
        writer,
        input,
        path: path.to_path_buf(),
        origin: pts.seconds(),
        rate,
        next: pts.seconds(),
        slip: 0.0,
    })
}

/// Stops feeding segment `index` and finishes its files.
pub fn end(index: usize) {
    let (system, mic, own) = {
        let mut entries = lock(&ENTRIES);
        let Some(e) = entries.get_mut(index) else {
            return;
        };
        e.0.open = false;
        if std::mem::replace(&mut e.0.closing, true) {
            return; // already finishing elsewhere
        }
        let pair = |w: &Option<Writer>| w.as_ref().map(|w| (w.writer.clone(), w.input.clone()));
        (pair(&e.0.system), pair(&e.0.mic), pair(&e.0.own))
    };
    for (writer, input) in [system, mic, own].into_iter().flatten() {
        unsafe { finish(&writer, &input) };
    }
    // The only copy of the voice: note how it fits, so that it can still be
    // mixed in if Cuecast is killed before the recording is finished.
    let note = {
        let entries = lock(&ENTRIES);
        entries.get(index).and_then(|e| {
            side_of(&e.0)
                .filter(|s| s.mic_own)
                .map(|s| (note_path(&e.0.base), s))
        })
    };
    if let Some((path, side)) = note {
        save_note(&path, &side);
    }
}

fn completed(w: &Option<Writer>) -> Option<Track> {
    w.as_ref().and_then(|w| unsafe {
        (w.writer.status() == AVAssetWriterStatus::Completed).then(|| Track {
            path: w.path.clone(),
            origin: w.origin,
        })
    })
}

/// The usable side recordings of a finished segment.
fn side_of(e: &Entry) -> Option<Side> {
    // Partial side audio can't be trusted: the movie's own mix is used instead.
    let (system, mic) = if e.failed {
        (None, None)
    } else {
        (completed(&e.system), completed(&e.mic))
    };
    let mut side = Side {
        system,
        mic,
        video_origin: movie_origin(e.video_origin, &e.frames),
        mic_own: false,
    };
    #[cfg(debug_assertions)]
    let prefer = std::env::var("CUECAST_DEBUG_PREFER_OWN_MIC").is_ok();
    #[cfg(not(debug_assertions))]
    let prefer = false;
    // Without microphone audio from the screen recorder, the backup is the only
    // voice: it is used even when the system audio track failed.
    if !e.mic_seen || prefer {
        if let Some(own) = completed(&e.own) {
            side.video_origin = side.video_origin.or(Some(own.origin));
            side.mic = Some(own);
            side.mic_own = true;
        }
    }
    (side.system.is_some() || side.mic.is_some()).then_some(side)
}

/// Hidden note next to segment file `seg` describing its backup microphone.
pub fn note_path(seg: &Path) -> PathBuf {
    let name = seg
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(".Cuecast");
    seg.with_file_name(format!("{name}.side.json"))
}

fn save_note(path: &Path, side: &Side) {
    let track = |t: &Option<Track>| {
        t.as_ref().map(|t| {
            let file = t.path.file_name().map(|n| n.to_string_lossy().to_string());
            serde_json::json!({ "file": file, "origin": t.origin })
        })
    };
    let (sg, mg) = gains();
    let note = serde_json::json!({
        "video_origin": side.video_origin, "system": track(&side.system), "mic": track(&side.mic),
        "system_gain": sg, "mic_gain": mg,
    });
    if let Err(e) = std::fs::write(path, note.to_string()) {
        log::warn!("backup microphone note: {e}");
    }
}

/// Reads the note of segment `seg`: its side audio, system gain, microphone gain.
pub fn load_note(seg: &Path) -> Option<(Side, f64, f64)> {
    let v: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(note_path(seg)).ok()?).ok()?;
    let track = |k: &str| {
        let t = v.get(k)?;
        // Only a plain file name next to the segment.
        let file = Path::new(t.get("file")?.as_str()?).file_name()?;
        let path = seg.with_file_name(file);
        path.exists().then_some(Track {
            path,
            origin: t.get("origin")?.as_f64()?,
        })
    };
    let side = Side {
        system: track("system"),
        mic: Some(track("mic")?),
        video_origin: v.get("video_origin")?.as_f64(),
        mic_own: true,
    };
    let gain = |k: &str| {
        v.get(k)
            .and_then(|g| g.as_f64())
            .unwrap_or(1.0)
            .clamp(0.0, 2.0)
    };
    Some((side, gain("system_gain"), gain("mic_gain")))
}

/// Stops feeding segment `index` now and finishes its files in the background.
pub fn end_later(index: usize) {
    if let Some(e) = lock(&ENTRIES).get_mut(index) {
        e.0.open = false;
    }
    std::thread::spawn(move || end(index));
}

/// Drops segment `index` (it was never recorded).
pub fn discard(index: usize) {
    let mut entries = lock(&ENTRIES);
    if let Some(e) = entries.get_mut(index) {
        e.0.open = false;
        e.0.failed = true;
        for w in [e.0.system.take(), e.0.mic.take(), e.0.own.take()]
            .into_iter()
            .flatten()
        {
            unsafe { w.writer.cancelWriting() };
            let _ = std::fs::remove_file(&w.path);
        }
    }
    if entries.len() == index + 1 {
        entries.pop();
    }
}

/// Finishes every open segment (recording stopped).
pub fn end_all() {
    crate::ownmic::stop();
    let n = lock(&ENTRIES).len();
    for i in 0..n {
        end(i);
    }
}

unsafe fn finish(writer: &AVAssetWriter, input: &AVAssetWriterInput) {
    if writer.status() != AVAssetWriterStatus::Writing {
        return;
    }
    input.markAsFinished();
    let (tx, rx) = mpsc::channel::<()>();
    let tx = Mutex::new(Some(tx));
    let block = RcBlock::new(move || {
        if let Some(tx) = lock(&tx).take() {
            let _ = tx.send(());
        }
    });
    writer.finishWritingWithCompletionHandler(&block);
    if rx.recv_timeout(Duration::from_secs(20)).is_err() {
        writer.cancelWriting();
    }
}

/// The side recordings of every segment (index = segment index). Call after [`end_all`].
pub fn take() -> Vec<Option<Side>> {
    // Wait for files still being finished in the background (pause / chunk switch).
    let deadline = std::time::Instant::now() + Duration::from_secs(25);
    loop {
        let busy = lock(&ENTRIES).iter().any(|e| {
            [&e.0.system, &e.0.mic, &e.0.own].iter().any(|w| {
                w.as_ref()
                    .map(|w| unsafe { w.writer.status() == AVAssetWriterStatus::Writing })
                    .unwrap_or(false)
            })
        });
        if !busy || std::time::Instant::now() > deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let mut entries = lock(&ENTRIES);
    let out = entries
        .iter()
        .map(|e| {
            let e = &e.0;
            let side = side_of(e);
            if side.as_ref().map(|s| s.mic_own).unwrap_or(false) {
                log::info!("microphone: using Cuecast's own recording (the screen recorder delivered none)");
            }
            // Files that aren't needed.
            let used = side.as_ref().map(Side::files).unwrap_or_default();
            for w in [&e.system, &e.mic, &e.own].into_iter().flatten() {
                if !used.contains(&w.path) {
                    let _ = std::fs::remove_file(&w.path);
                }
            }
            side
        })
        .collect();
    entries.clear();
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use objc2_core_media::CMAudioFormatDescriptionCreate;

    /// A second of audio with 200 ms missing (as after dropped buffers) must keep
    /// what follows in its place. Two channels, separate or interleaved.
    #[test]
    fn missing_audio_keeps_its_place() {
        for separate in [false, true] {
            unsafe { check(separate) };
        }
    }

    /// A device clock 0.1% off, either way, must not move what comes later: a loud
    /// burst after 60 s of silence, or of a steady tone where every cut is audible.
    #[test]
    fn a_drifting_clock_keeps_its_place() {
        for separate in [false, true] {
            for tone in [0.0f32, 0.1] {
                for step in [0.01001, 0.01, 0.00999] {
                    unsafe { drift(separate, tone, step) };
                }
            }
        }
    }

    unsafe fn drift(separate: bool, tone: f32, step: f64) {
        const N: usize = 480;
        let fmt = format(separate);
        let buffer = |k: usize| {
            let volume = if k >= 6000 { 0.7 } else { tone };
            let bytes: Vec<u8> = (0..2 * N)
                .flat_map(|i| {
                    let n = if separate { i % N } else { i / 2 };
                    let x = std::f32::consts::TAU * 1500.0 * n as f32 / 48_000.0;
                    (x.sin() * volume).to_ne_bytes()
                })
                .collect();
            pcm_buffer(&fmt, &bytes, N, 50.0 + k as f64 * step, 48_000.0).unwrap()
        };
        let path = std::env::temp_dir().join(format!(
            "cuecast-drift-{}-{separate}-{tone}-{step}.m4a",
            std::process::id()
        ));
        let mut w = create_writer(&path, &buffer(0)).unwrap();
        for k in 0..6050 {
            while !w.input.isReadyForMoreMediaData() {
                std::thread::sleep(Duration::from_millis(1));
            }
            assert!(append(&mut w, &buffer(k)));
        }
        finish(&w.writer, &w.input);
        let (first, samples) = crate::media::read_pcm(&path, 0.0, 100.0).unwrap();
        let _ = std::fs::remove_file(&path);
        let at = samples.iter().position(|s| s.abs() > 0.3).unwrap() as f64 / 48_000.0 + first;
        let off = at - 6000.0 * step;
        // Up to SLIP plus one cut may still be waiting.
        assert!(off.abs() < 0.052, "{off} s off ({separate} {tone} {step})");
        if tone == 0.0 && step < 0.01 {
            assert!(off < 0.015, "quiet moments weren't used: {off} s off");
        }
    }

    unsafe fn format(separate: bool) -> CFRetained<CMFormatDescription> {
        let bytes_per_frame = if separate { 4 } else { 8 };
        let mut asbd: objc2_core_audio_types::AudioStreamBasicDescription = std::mem::zeroed();
        asbd.mSampleRate = 48_000.0;
        asbd.mFormatID = u32::from_be_bytes(*b"lpcm");
        asbd.mFormatFlags = 1 | 8 | if separate { 32 } else { 0 }; // float, packed
        asbd.mBytesPerPacket = bytes_per_frame;
        asbd.mFramesPerPacket = 1;
        asbd.mBytesPerFrame = bytes_per_frame;
        asbd.mChannelsPerFrame = 2;
        asbd.mBitsPerChannel = 32;
        let mut fmt: *const CMFormatDescription = std::ptr::null();
        let r = CMAudioFormatDescriptionCreate(
            None,
            NonNull::from(&mut asbd),
            0,
            std::ptr::null(),
            0,
            std::ptr::null(),
            None,
            NonNull::from(&mut fmt),
        );
        assert_eq!(r, 0);
        CFRetained::from_raw(NonNull::new(fmt as *mut CMFormatDescription).unwrap())
    }

    unsafe fn check(separate: bool) {
        const N: usize = 480;
        let fmt = format(separate);
        // A loud 1500 Hz burst at 1.0 s; nothing arrives from 0.5 to 0.7 s.
        let buffer = |k: usize| {
            let loud = (100..104).contains(&k);
            let bytes: Vec<u8> = (0..2 * N)
                .flat_map(|i| {
                    let n = if separate { i % N } else { i / 2 };
                    let x = std::f32::consts::TAU * 1500.0 * n as f32 / 48_000.0;
                    (if loud { x.sin() * 0.7 } else { 0.0f32 }).to_ne_bytes()
                })
                .collect();
            pcm_buffer(&fmt, &bytes, N, 50.0 + k as f64 * 0.01, 48_000.0).unwrap()
        };
        let drifting = |k: usize| {
            let bytes: Vec<u8> = (0..2 * N)
                .flat_map(|i| {
                    let n = if separate { i % N } else { i / 2 };
                    let x = std::f32::consts::TAU * 1500.0 * n as f32 / 48_000.0;
                    (x.sin() * 0.7).to_ne_bytes()
                })
                .collect();
            pcm_buffer(&fmt, &bytes, N, 50.0 + k as f64 * 0.01001, 48_000.0).unwrap()
        };
        let path = std::env::temp_dir().join(format!(
            "cuecast-hole-{}-{separate}.m4a",
            std::process::id()
        ));
        let mut w = create_writer(&path, &buffer(0)).unwrap();
        for k in (0..150).filter(|k| !(50..70).contains(k)) {
            while !w.input.isReadyForMoreMediaData() {
                std::thread::sleep(Duration::from_millis(1));
            }
            assert!(append(&mut w, &buffer(k)));
        }
        finish(&w.writer, &w.input);
        let (first, samples) = crate::media::read_pcm(&path, 0.0, 5.0).unwrap();
        // A clock 0.1% slow: 15 ms over 1.5 s must not put silence into the sound.
        let mut w = create_writer(&path, &drifting(0)).unwrap();
        for k in 0..150 {
            while !w.input.isReadyForMoreMediaData() {
                std::thread::sleep(Duration::from_millis(1));
            }
            assert!(append(&mut w, &drifting(k)));
        }
        finish(&w.writer, &w.input);
        let (_, steady) = crate::media::read_pcm(&path, 0.0, 5.0).unwrap();
        let quiet = steady[4800..67_200]
            .chunks(240)
            .filter(|c| c.iter().all(|s| s.abs() < 0.05))
            .count();
        assert_eq!(quiet, 0, "silence was put into the sound");
        let _ = std::fs::remove_file(&path);
        let at = samples.iter().position(|s| s.abs() > 0.2).unwrap() as f64 / 48_000.0 + first;
        assert!((at - 1.0).abs() < 0.003, "burst at {at}");
        assert!((samples.len() as f64 / 48_000.0 - 1.5).abs() < 0.05);
    }
}
