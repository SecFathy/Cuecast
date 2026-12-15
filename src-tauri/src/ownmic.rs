//! Cuecast's own microphone recorder.
//!
//! With system audio on, ScreenCaptureKit delivers no microphone audio from some
//! devices (the built-in MacBook microphone among them): the movie then has no
//! voice at all. So whenever system audio and a microphone are both recorded,
//! the microphone is also captured here, on the host clock like the rest. The
//! buffers go to `sideaudio`, which keeps them as a backup microphone track per
//! segment; when the screen recorder's own microphone audio is missing, the
//! backup is mixed into the movie when recording stops.

use std::sync::Mutex;

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{define_class, msg_send, AllocAnyThread};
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
            if unsafe { buffer.is_valid() && buffer.data_is_ready() } {
                crate::sideaudio::on_own_mic(buffer);
            }
        }
    }
);

impl Delegate {
    fn new() -> Retained<Self> {
        let this = Self::alloc().set_ivars(());
        unsafe { msg_send![super(this), init] }
    }
}

struct Running {
    session: Retained<AVCaptureSession>,
    _output: Retained<AVCaptureAudioDataOutput>,
    _delegate: Retained<Delegate>,
}

static RUNNING: Mutex<Option<SendBox<Running>>> = Mutex::new(None);

/// Starts recording microphone `mic` ("default" or a device id).
pub fn start(mic: &str) -> Result<(), String> {
    stop();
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
        let delegate = Delegate::new();
        let queue = dispatch2::DispatchQueue::new("app.cuecast.ownmic", None);
        output.setSampleBufferDelegate_queue(
            Some(ProtocolObject::from_ref(&*delegate)),
            Some(&queue),
        );
        session.startRunning();
        if !session.isRunning() {
            return Err("the microphone didn’t start".into());
        }
        *lock(&RUNNING) = Some(SendBox(Running {
            session,
            _output: output,
            _delegate: delegate,
        }));
    }
    Ok(())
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
