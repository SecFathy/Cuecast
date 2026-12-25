//! Live preview for the Record page: a small screen capture that shows what a
//! recording would show, camera bubble included. The window asks for one frame
//! at a time (`frame`), so frames can never pile up, and nothing is encoded
//! while the screen stands still.

use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use objc2::rc::{autoreleasepool, Retained};
use objc2::runtime::{NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{define_class, msg_send, AllocAnyThread, DefinedClass};
use objc2_core_foundation::{CFRetained, CGAffineTransform, CGPoint, CGRect, CGSize};
use objc2_core_graphics::{kCGColorSpaceSRGB, CGColorSpace};
use objc2_core_image::{CIContext, CIImage};
use objc2_core_media::{CMSampleBuffer, CMTime};
use objc2_core_video::CVImageBuffer;
use objc2_foundation::{NSDictionary, NSError};
use objc2_screen_capture_kit::*;

use crate::capture::{abandon_stream, lock, shareable_content, start_stream, SendBox};

/// Largest preview picture (pixels).
const MAX: (f64, f64) = (1280.0, 800.0);
const FPS: i32 = 30;
/// Where a window recording puts the camera bubble: from the bottom-left corner.
pub const BUBBLE_INSET: f64 = 24.0;

type Frame = SendBox<CFRetained<CVImageBuffer>>;

struct State {
    /// Which preview the rest belongs to; 0 = none running.
    id: u32,
    last_id: u32,
    seq: u32,
    main: Option<Frame>,
    /// Window previews: the camera bubble, drawn over the window.
    bubble: Option<Frame>,
    /// Each stream with its delegate, which the stream itself doesn't keep alive.
    streams: Vec<SendBox<(Retained<SCStream>, Retained<Delegate>)>>,
}

static STATE: Mutex<State> = Mutex::new(State {
    id: 0,
    last_id: 0,
    seq: 0,
    main: None,
    bubble: None,
    streams: Vec::new(),
});
static CHANGED: Condvar = Condvar::new();
/// One start at a time.
static STARTING: Mutex<()> = Mutex::new(());

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "CuecastPreviewDelegate"]
    #[ivars = (u32, bool)]
    struct Delegate;

    unsafe impl NSObjectProtocol for Delegate {}

    unsafe impl SCStreamDelegate for Delegate {
        #[unsafe(method(stream:didStopWithError:))]
        fn did_stop(&self, _stream: &SCStream, error: &NSError) {
            log::info!("preview ended: {}", error.localizedDescription());
            stop_if(self.ivars().0);
        }
    }

    unsafe impl SCStreamOutput for Delegate {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn did_output(&self, _stream: &SCStream, buffer: &CMSampleBuffer, _t: SCStreamOutputType) {
            // Without a picture nothing changed on screen.
            let Some(image) = (unsafe { buffer.image_buffer() }) else {
                return;
            };
            let (id, is_bubble) = *self.ivars();
            let mut s = lock(&STATE);
            if s.id != id {
                return;
            }
            if is_bubble {
                s.bubble = Some(SendBox(image));
            } else {
                s.main = Some(SendBox(image));
            }
            s.seq = s.seq.wrapping_add(1);
            CHANGED.notify_all();
        }
    }
);

impl Delegate {
    fn new(id: u32, is_bubble: bool) -> Retained<Self> {
        let this = Self::alloc().set_ivars((id, is_bubble));
        unsafe { msg_send![super(this), init] }
    }
}

/// Size of a `w`×`h` point source in the preview, in pixels.
fn fit(w: f64, h: f64, scale: f64) -> (f64, f64) {
    let k = (MAX.0 / w).min(MAX.1 / h).min(scale.max(1.0));
    ((w * k).round().max(2.0), (h * k).round().max(2.0))
}

/// Starts showing a display or window and returns the preview's id. The camera
/// bubble (`camera` = its window) is part of it, as in a recording.
pub fn start(kind: &str, source: u32, camera: Option<u32>, cursor: bool) -> Result<u32, String> {
    let _one = lock(&STARTING);
    stop();
    if crate::capture::is_recording() {
        return Err("recording".into());
    }
    let mut content = shareable_content()?;
    // A bubble that was only just opened takes a moment to be listed.
    let until = Instant::now() + Duration::from_millis(1500);
    let find = |c: &SCShareableContent, id: u32| unsafe {
        c.windows().iter().find(|w| w.windowID() == id)
    };
    while camera.is_some_and(|c| find(&content, c).is_none()) && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(150));
        content = shareable_content()?;
    }
    let bubble = camera.and_then(|c| find(&content, c));

    let id = {
        let mut s = lock(&STATE);
        s.last_id = s.last_id.wrapping_add(1).max(1);
        s.id = s.last_id;
        s.seq = 0;
        s.id
    };
    let r = unsafe {
        if kind == "window" {
            find(&content, source)
                .ok_or_else(|| "Window not found".to_string())
                .and_then(|w| {
                    let f = w.frame().size;
                    let filter = SCContentFilter::initWithDesktopIndependentWindow(
                        SCContentFilter::alloc(),
                        &w,
                    );
                    let size = fit(f.width, f.height, filter.pointPixelScale() as f64);
                    run(id, &filter, size, cursor, false)?;
                    if let Some(b) = &bubble {
                        let bf = b.frame().size;
                        let k = size.0 / f.width;
                        let filter = SCContentFilter::initWithDesktopIndependentWindow(
                            SCContentFilter::alloc(),
                            b,
                        );
                        *lock(&BUBBLE_SCALE) = k;
                        let size = ((bf.width * k).round(), (bf.height * k).round());
                        if let Err(e) = run(id, &filter, size, false, true) {
                            log::warn!("camera in the preview: {e}");
                        }
                    }
                    Ok(())
                })
        } else {
            content
                .displays()
                .iter()
                .find(|d| d.displayID() == source)
                .ok_or_else(|| "Display not found".to_string())
                .and_then(|d| {
                    let f = d.frame().size;
                    let filter = crate::capture::display_filter(&content, &d, bubble.as_deref());
                    let size = fit(f.width, f.height, filter.pointPixelScale() as f64);
                    run(id, &filter, size, cursor, false)
                })
        }
    };
    if let Err(e) = r {
        stop_if(id);
        return Err(e);
    }
    Ok(id)
}

unsafe fn run(
    id: u32,
    filter: &SCContentFilter,
    (w, h): (f64, f64),
    cursor: bool,
    is_bubble: bool,
) -> Result<(), String> {
    let config = SCStreamConfiguration::new();
    config.setWidth(w.max(2.0) as usize);
    config.setHeight(h.max(2.0) as usize);
    config.setScalesToFit(true);
    config.setShowsCursor(cursor);
    config.setIgnoreShadowsSingleWindow(true);
    config.setMinimumFrameInterval(CMTime::new(1, FPS));
    config.setPixelFormat(u32::from_be_bytes(*b"BGRA"));
    config.setQueueDepth(5);
    let delegate = Delegate::new(id, is_bubble);
    let stream = SCStream::initWithFilter_configuration_delegate(
        SCStream::alloc(),
        filter,
        &config,
        Some(ProtocolObject::from_ref(&*delegate)),
    );
    let queue = dispatch2::DispatchQueue::new("app.cuecast.preview", None);
    stream
        .addStreamOutput_type_sampleHandlerQueue_error(
            ProtocolObject::from_ref(&*delegate),
            SCStreamOutputType::Screen,
            Some(&queue),
        )
        .map_err(|e| e.localizedDescription().to_string())?;
    if let Err((_, e)) = start_stream(&stream, || None) {
        abandon_stream(stream);
        return Err(e);
    }
    let mut s = lock(&STATE);
    if s.id != id {
        // Stopped while it was starting.
        drop(s);
        abandon_stream(stream);
        return Err("stopped".into());
    }
    s.streams.push(SendBox((stream, delegate)));
    Ok(())
}

pub fn stop() {
    let id = lock(&STATE).id;
    if id != 0 {
        stop_if(id);
    }
}

/// Stops preview `id` (no-op if another one runs by now).
fn stop_if(id: u32) {
    let streams = {
        let mut s = lock(&STATE);
        if s.id != id {
            return;
        }
        s.id = 0;
        s.main = None;
        s.bubble = None;
        CHANGED.notify_all();
        std::mem::take(&mut s.streams)
    };
    for s in streams {
        abandon_stream(s.0 .0);
    }
}

/// The next picture of preview `id` after number `after`: its number (4 bytes,
/// little-endian) and a JPEG. Only the number if nothing changed for a second;
/// empty when the preview has ended.
pub fn frame(id: u32, after: u32) -> Vec<u8> {
    let (main, bubble, seq) = {
        let s = lock(&STATE);
        let (s, _) = CHANGED
            .wait_timeout_while(s, Duration::from_secs(1), |s| {
                s.id == id && (s.seq == after || s.main.is_none())
            })
            .unwrap_or_else(|p| p.into_inner());
        if s.id != id {
            return Vec::new();
        }
        if s.seq == after {
            return after.to_le_bytes().to_vec();
        }
        let copy = |f: &Option<Frame>| f.as_ref().map(|f| f.0.clone());
        (copy(&s.main), copy(&s.bubble), s.seq)
    };
    let mut out = seq.to_le_bytes().to_vec();
    if let Some(main) = main {
        autoreleasepool(|_| unsafe {
            if let Some(jpeg) = encode(&main, bubble.as_deref()) {
                out.extend(jpeg);
            }
        });
    }
    out
}

static CONTEXT: std::sync::OnceLock<SendBox<Retained<CIContext>>> = std::sync::OnceLock::new();

unsafe fn encode(main: &CVImageBuffer, bubble: Option<&CVImageBuffer>) -> Option<Vec<u8>> {
    let mut image = CIImage::imageWithCVImageBuffer(main);
    if let Some(b) = bubble {
        let area = image.extent();
        let b = CIImage::imageWithCVImageBuffer(b);
        // The bubble's stream has the window's scale: 24 points in pixels.
        let inset = BUBBLE_INSET * lock(&BUBBLE_SCALE).max(0.01);
        let b = b.imageByApplyingTransform(CGAffineTransform {
            a: 1.0,
            b: 0.0,
            c: 0.0,
            d: 1.0,
            tx: inset,
            ty: inset,
        });
        image = b
            .imageByCompositingOverImage(&image)
            .imageByCroppingToRect(CGRect::new(
                CGPoint::new(0.0, 0.0),
                CGSize::new(area.size.width, area.size.height),
            ));
    }
    let context = CONTEXT.get_or_init(|| SendBox(CIContext::context()));
    let space = CGColorSpace::with_name(Some(kCGColorSpaceSRGB))?;
    context
        .0
        .JPEGRepresentationOfImage_colorSpace_options(&image, &space, &NSDictionary::new())
        .map(|d| d.to_vec())
}

/// Preview pixels per point of the window being shown.
static BUBBLE_SCALE: Mutex<f64> = Mutex::new(1.0);

#[cfg(test)]
mod tests {
    use super::fit;

    #[test]
    fn preview_size() {
        assert_eq!(fit(1920.0, 1080.0, 1.0), (1280.0, 720.0));
        assert_eq!(fit(400.0, 300.0, 2.0), (800.0, 600.0)); // never blown up beyond its pixels
        assert_eq!(fit(1000.0, 2000.0, 2.0), (400.0, 800.0));
    }
}
