//! Cuecast's own microphone recorder.
//!
//! With system audio on, ScreenCaptureKit delivers no microphone audio from some
//! devices (the built-in MacBook microphone among them): the movie then has no
//! voice at all. So whenever system audio and a microphone are both recorded,
//! the microphone is also captured here, on the host clock like the rest. The
//! buffers go to `sideaudio`, which keeps them as a backup microphone track per
//! segment; when the screen recorder's own microphone audio is missing, the
//! backup is mixed into the movie when recording stops.
//!
//! The Record page's level meter listens here too (`meter_*`). It must not use
//! the web view's microphone: WebKit lets only one page capture at a time, so
//! that would cut off the camera bubble's picture.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{define_class, msg_send, AllocAnyThread, DefinedClass};
use objc2_av_foundation::*;
use objc2_avf_audio::{
    AVFormatIDKey, AVLinearPCMBitDepthKey, AVLinearPCMIsBigEndianKey, AVLinearPCMIsFloatKey,
    AVLinearPCMIsNonInterleaved, AVNumberOfChannelsKey, AVSampleRateKey,
};
use objc2_core_media::CMSampleBuffer;
use objc2_foundation::{NSObject, NSObjectProtocol, NSString};

use crate::capture::{lock, SendBox};
use crate::media::{num_f64, num_u32, settings_dict};

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "CuecastOwnMicDelegate"]
    #[ivars = bool]
    struct Delegate;

    unsafe impl NSObjectProtocol for Delegate {}

    unsafe impl AVCaptureAudioDataOutputSampleBufferDelegate for Delegate {
        #[unsafe(method(captureOutput:didOutputSampleBuffer:fromConnection:))]
        fn did_output(
            &self,
            _output: &AVCaptureOutput,
            buffer: &CMSampleBuffer,
            _c: &AVCaptureConnection,
        ) {
            if !unsafe { buffer.is_valid() && buffer.data_is_ready() } {
                return;
            }
            if *self.ivars() {
                let peak = unsafe { crate::capture::peak_level(buffer) };
                METER_PEAK.fetch_max(peak.max(0.0).to_bits(), Ordering::Relaxed);
            } else {
                crate::sideaudio::on_own_mic(buffer);
            }
        }
    }
);

impl Delegate {
    /// `meter`: only measures the level, for the Record page.
    fn new(meter: bool) -> Retained<Self> {
        let this = Self::alloc().set_ivars(meter);
        unsafe { msg_send![super(this), init] }
    }
}

struct Running {
    device: Retained<AVCaptureDevice>,
    session: Retained<AVCaptureSession>,
    _output: Retained<AVCaptureAudioDataOutput>,
    _delegate: Retained<Delegate>,
}

static RUNNING: Mutex<Option<SendBox<Running>>> = Mutex::new(None);

/// Starts recording microphone `mic` ("default" or a device id).
pub fn start(mic: &str) -> Result<(), String> {
    stop();
    *lock(&RUNNING) = Some(open(mic, false)?);
    Ok(())
}

fn open(mic: &str, meter: bool) -> Result<SendBox<Running>, String> {
    unsafe {
        let audio = AVMediaTypeAudio.ok_or("no audio type")?;
        let device = if mic == "default" {
            AVCaptureDevice::defaultDeviceWithMediaType(audio)
        } else {
            AVCaptureDevice::deviceWithUniqueID(&NSString::from_str(mic))
        }
        .ok_or("microphone not found")?;
        let input = AVCaptureDeviceInput::deviceInputWithDevice_error(&device)
            .map_err(|e| e.localizedDescription().to_string())?;
        let session = AVCaptureSession::new();
        if !session.canAddInput(&input) {
            return Err("cannot use this microphone".into());
        }
        session.addInput(&input);
        let output = AVCaptureAudioDataOutput::new();
        // Mono 48 kHz 16-bit: a predictable format for the level meter and the encoder.
        output.setAudioSettings(Some(&settings_dict(&[
            (AVFormatIDKey, num_u32(u32::from_be_bytes(*b"lpcm"))),
            (AVSampleRateKey, num_f64(48_000.0)),
            (AVNumberOfChannelsKey, num_u32(1)),
            (AVLinearPCMBitDepthKey, num_u32(16)),
            (AVLinearPCMIsFloatKey, num_u32(0)),
            (AVLinearPCMIsBigEndianKey, num_u32(0)),
            (AVLinearPCMIsNonInterleaved, num_u32(0)),
        ])));
        if !session.canAddOutput(&output) {
            return Err("cannot read this microphone".into());
        }
        session.addOutput(&output);
        let delegate = Delegate::new(meter);
        let queue = dispatch2::DispatchQueue::new("app.cuecast.ownmic", None);
        output.setSampleBufferDelegate_queue(
            Some(ProtocolObject::from_ref(&*delegate)),
            Some(&queue),
        );
        session.startRunning();
        if !session.isRunning() {
            return Err("the microphone didn’t start".into());
        }
        Ok(SendBox(Running {
            device,
            session,
            _output: output,
            _delegate: delegate,
        }))
    }
}

pub fn is_running() -> bool {
    lock(&RUNNING)
        .as_ref()
        .map(|r| unsafe { r.0.session.isRunning() })
        .unwrap_or(false)
}

/// Stops it (no-op if it isn't running).
pub fn stop() {
    if let Some(r) = lock(&RUNNING).take() {
        unsafe { r.0.session.stopRunning() };
    }
}

// ---------------------------------------------------------------------------
// Level meter
// ---------------------------------------------------------------------------

/// The running meter and its number.
static METER: Mutex<Option<(u32, SendBox<Running>)>> = Mutex::new(None);
static METER_ID: AtomicU32 = AtomicU32::new(0);
/// Highest peak since it was last read (f32 bits).
static METER_PEAK: AtomicU32 = AtomicU32::new(0);
/// How often the level was read.
static METER_READS: AtomicU32 = AtomicU32::new(0);
/// A meter nobody reads for this long is stopped, so a window that closed while
/// its meter was starting can't leave the microphone on.
const METER_UNREAD: std::time::Duration = std::time::Duration::from_secs(5);

/// Starts measuring microphone `mic`, instead of any earlier one. Returns the
/// meter's number.
pub fn meter_start(mic: &str) -> Result<u32, String> {
    let mut meter = lock(&METER);
    if let Some((_, r)) = meter.take() {
        unsafe { r.0.session.stopRunning() };
    }
    METER_PEAK.store(0, Ordering::Relaxed);
    let r = open(mic, true)?;
    let id = METER_ID.fetch_add(1, Ordering::Relaxed) + 1;
    *meter = Some((id, r));
    drop(meter);
    std::thread::spawn(move || {
        let mut reads = METER_READS.load(Ordering::Relaxed);
        loop {
            std::thread::sleep(METER_UNREAD);
            if lock(&METER).as_ref().is_none_or(|(now, _)| *now != id) {
                return;
            }
            let now = METER_READS.load(Ordering::Relaxed);
            if now == reads {
                log::info!("microphone meter stopped: nothing reads it");
                return meter_stop(Some(id));
            }
            reads = now;
        }
    });
    Ok(id)
}

/// The peak (0 to 1) since the last call. None once meter `id` has ended, for
/// example because the microphone was unplugged.
pub fn meter_level(id: u32) -> Option<f32> {
    let meter = lock(&METER);
    let (now, r) = meter.as_ref()?;
    let alive = unsafe { r.0.session.isRunning() && r.0.device.isConnected() };
    if *now == id {
        METER_READS.fetch_add(1, Ordering::Relaxed);
    }
    (*now == id && alive).then(|| f32::from_bits(METER_PEAK.swap(0, Ordering::Relaxed)))
}

/// Stops meter `id`, or whichever runs (None).
pub fn meter_stop(id: Option<u32>) {
    let mut meter = lock(&METER);
    if meter
        .as_ref()
        .is_some_and(|(now, _)| id.is_none_or(|id| id == *now))
    {
        if let Some((_, r)) = meter.take() {
            unsafe { r.0.session.stopRunning() };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Opens the real microphone: `cargo test meter_nobody_reads -- --ignored`
    #[test]
    #[ignore]
    fn a_meter_nobody_reads_stops() {
        let id = meter_start("default").unwrap();
        for _ in 0..70 {
            assert!(meter_level(id).is_some(), "stopped while being read");
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        std::thread::sleep(METER_UNREAD * 2 + std::time::Duration::from_millis(500));
        assert!(lock(&METER).is_none(), "still on");
    }
}
