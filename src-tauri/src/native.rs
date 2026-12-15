//! Small AppKit helpers that operate on Tauri windows (must run on the main thread).

use std::sync::mpsc;

use objc2_app_kit::{NSWindow, NSWindowCollectionBehavior, NSWindowSharingType};
use tauri::{AppHandle, Manager, Runtime, WebviewWindow};

/// Runs `f` on the main thread and waits for its result.
pub fn on_main<R: Runtime, T: Send + 'static>(
    app: &AppHandle<R>,
    f: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let (tx, rx) = mpsc::channel();
    app.run_on_main_thread(move || {
        let _ = tx.send(f());
    })
    .ok()?;
    rx.recv_timeout(std::time::Duration::from_secs(5)).ok()
}

fn with_ns_window<R: Runtime>(win: &WebviewWindow<R>, f: impl FnOnce(&NSWindow)) {
    if let Ok(ptr) = win.ns_window() {
        if !ptr.is_null() {
            let w: &NSWindow = unsafe { &*(ptr as *const NSWindow) };
            f(w);
        }
    }
}

/// Native window number (== CGWindowID / SCWindow.windowID).
pub fn window_number<R: Runtime>(app: &AppHandle<R>, label: &str) -> Option<u32> {
    let win = app.get_webview_window(label)?;
    on_main(app, move || {
        let mut n = None;
        with_ns_window(&win, |w| n = Some(w.windowNumber() as u32));
        n
    })
    .flatten()
}

pub struct OverlayOptions {
    /// Hide from screenshots / screen sharing (teleprompter, HUD, area picker…).
    pub exclude_from_capture: bool,
    /// AppKit window level (25 = status, 1000 = screen saver).
    pub level: isize,
    pub click_through: bool,
}

/// Turns a borderless Tauri window into a floating overlay that follows the
/// user across Spaces and full-screen apps.
pub fn make_overlay<R: Runtime>(app: &AppHandle<R>, label: &str, opts: OverlayOptions) {
    let Some(win) = app.get_webview_window(label) else { return };
    let _ = on_main(app, move || {
        with_ns_window(&win, |w| {
            if opts.exclude_from_capture {
                // Debug builds can show them in screenshots (for UI checks).
                if !(cfg!(debug_assertions) && std::env::var("CUECAST_DEBUG_CAPTURABLE").is_ok()) {
                    w.setSharingType(NSWindowSharingType::None);
                }
            }
            w.setLevel(opts.level);
            w.setCollectionBehavior(
                NSWindowCollectionBehavior::CanJoinAllSpaces
                    | NSWindowCollectionBehavior::FullScreenAuxiliary
                    | NSWindowCollectionBehavior::IgnoresCycle,
            );
            w.setHasShadow(false);
            if opts.click_through {
                w.setIgnoresMouseEvents(true);
            }
        });
    });
}

pub fn move_to_trash(path: &str) -> Result<(), String> {
    use objc2_foundation::{NSFileManager, NSString, NSURL};
    let url = NSURL::fileURLWithPath(&NSString::from_str(path));
    NSFileManager::defaultManager()
        .trashItemAtURL_resultingItemURL_error(&url, None)
        .map_err(|e| e.localizedDescription().to_string())
}

/// Display bounds in global points (top-left origin), as used by Tauri's logical coordinates.
pub fn display_bounds(id: Option<u32>) -> (f64, f64, f64, f64) {
    let id = id.unwrap_or_else(|| objc2_core_graphics::CGMainDisplayID());
    let b = objc2_core_graphics::CGDisplayBounds(id);
    if b.size.width < 1.0 {
        let b = objc2_core_graphics::CGDisplayBounds(objc2_core_graphics::CGMainDisplayID());
        return (b.origin.x, b.origin.y, b.size.width, b.size.height);
    }
    (b.origin.x, b.origin.y, b.size.width, b.size.height)
}

// ---------------------------------------------------------------------------
// System events
// ---------------------------------------------------------------------------

use std::sync::atomic::{AtomicI32, Ordering};

/// The last app other than Cuecast that was frontmost (to give focus back to it).
static LAST_OTHER_APP: AtomicI32 = AtomicI32::new(0);

/// Watches for sleep, fast user switching and screen lock (calls `on_away`),
/// and remembers which other app was frontmost. Call once, on the main thread.
pub fn observe_system(on_away: impl Fn(&'static str) + Send + Sync + 'static) {
    use block2::RcBlock;
    use objc2_app_kit::{
        NSWorkspace, NSWorkspaceDidActivateApplicationNotification,
        NSWorkspaceSessionDidResignActiveNotification, NSWorkspaceWillSleepNotification,
    };
    use objc2_foundation::{NSDistributedNotificationCenter, NSNotification, NSString};
    use std::ptr::NonNull;
    use std::sync::Arc;

    let own_pid = std::process::id() as i32;
    let on_away = Arc::new(on_away);
    unsafe {
        let ws = NSWorkspace::sharedWorkspace();
        let center = ws.notificationCenter();

        let track = RcBlock::new(move |_n: NonNull<NSNotification>| {
            if let Some(app) = NSWorkspace::sharedWorkspace().frontmostApplication() {
                let pid = app.processIdentifier();
                if pid != own_pid {
                    LAST_OTHER_APP.store(pid, Ordering::SeqCst);
                }
            }
        });
        std::mem::forget(center.addObserverForName_object_queue_usingBlock(
            Some(NSWorkspaceDidActivateApplicationNotification),
            None,
            None,
            &track,
        ));

        let away = |reason: &'static str| {
            let cb = on_away.clone();
            RcBlock::new(move |_n: NonNull<NSNotification>| cb(reason))
        };
        let sleep = away("sleep");
        std::mem::forget(center.addObserverForName_object_queue_usingBlock(
            Some(NSWorkspaceWillSleepNotification),
            None,
            None,
            &sleep,
        ));
        let switch = away("switch");
        std::mem::forget(center.addObserverForName_object_queue_usingBlock(
            Some(NSWorkspaceSessionDidResignActiveNotification),
            None,
            None,
            &switch,
        ));
        let lock = away("lock");
        let name = NSString::from_str("com.apple.screenIsLocked");
        std::mem::forget(NSDistributedNotificationCenter::defaultCenter().addObserverForName_object_queue_usingBlock(
            Some(&name),
            None,
            None,
            &lock,
        ));
    }
}

/// Gives keyboard focus back to the app the user was presenting (e.g. Keynote)
/// after a click on one of our floating windows.
pub fn return_focus() {
    use objc2_app_kit::{NSApplicationActivationOptions, NSRunningApplication};
    let pid = LAST_OTHER_APP.load(Ordering::SeqCst);
    if pid <= 0 {
        return;
    }
    if let Some(app) = NSRunningApplication::runningApplicationWithProcessIdentifier(pid) {
        app.activateWithOptions(NSApplicationActivationOptions::empty());
    }
}
