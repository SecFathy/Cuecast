//! Open at Login, through the macOS login items service (System Settings → General → Login Items).

use objc2_foundation::{NSAppleEventManager, NSError};
use objc2_service_management::{SMAppService, SMAppServiceStatus};

const K_CORE_EVENT_CLASS: u32 = u32::from_be_bytes(*b"aevt");
const K_AE_OPEN_APPLICATION: u32 = u32::from_be_bytes(*b"oapp");
const KEY_AE_PROP_DATA: u32 = u32::from_be_bytes(*b"prdt");
const KEY_AE_LAUNCHED_AS_LOGIN_ITEM: u32 = u32::from_be_bytes(*b"lgit");

const K_SM_ERROR_INVALID_SIGNATURE: isize = 3;
const K_SM_ERROR_JOB_NOT_FOUND: isize = 6;
const K_SM_ERROR_LAUNCH_DENIED_BY_USER: isize = 11;
const K_SM_ERROR_ALREADY_REGISTERED: isize = 12;

/// What macOS will do with Cuecast at login.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum State {
    On,
    NeedsApproval,
    Off,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            State::On => "on",
            State::NeedsApproval => "approval",
            State::Off => "off",
        }
    }
}

fn service_status() -> SMAppServiceStatus {
    unsafe { SMAppService::mainAppService().status() }
}

pub fn state() -> State {
    match service_status() {
        SMAppServiceStatus::Enabled => State::On,
        SMAppServiceStatus::RequiresApproval => State::NeedsApproval,
        _ => State::Off,
    }
}

pub fn open_login_items() {
    unsafe { SMAppService::openSystemSettingsLoginItems() };
}

fn readable(e: &NSError) -> String {
    match e.code() {
        K_SM_ERROR_LAUNCH_DENIED_BY_USER => {
            "macOS is blocking Cuecast from opening at login. Allow it in System Settings → General → Login Items.".into()
        }
        K_SM_ERROR_INVALID_SIGNATURE => {
            "macOS won’t accept this copy of Cuecast as a login item. Move Cuecast to the Applications folder, open it from there and try again.".into()
        }
        _ => format!(
            "macOS couldn’t change the login item ({}).",
            e.localizedDescription()
        ),
    }
}

/// Turns Open at Login on or off and returns the resulting state.
pub fn set_enabled(on: bool) -> Result<State, String> {
    let current = service_status();
    if on && current == SMAppServiceStatus::Enabled {
        return Ok(State::On);
    }
    if !on && current == SMAppServiceStatus::NotRegistered {
        return Ok(State::Off);
    }
    let service = unsafe { SMAppService::mainAppService() };
    let result = unsafe {
        if on {
            service.registerAndReturnError()
        } else {
            service.unregisterAndReturnError()
        }
    };
    let after = state();
    match result {
        Ok(()) => {
            if after == State::NeedsApproval {
                open_login_items();
            }
            Ok(after)
        }
        Err(e) if on && e.code() == K_SM_ERROR_ALREADY_REGISTERED && after == State::On => {
            Ok(after)
        }
        Err(e)
            if !on
                && e.code() == K_SM_ERROR_JOB_NOT_FOUND
                && service_status() == SMAppServiceStatus::NotRegistered =>
        {
            Ok(State::Off)
        }
        Err(e) => {
            log::warn!(
                "login item {}: {} (code {}, status {:?})",
                if on { "register" } else { "unregister" },
                e.localizedDescription(),
                e.code(),
                service_status()
            );
            if on && after == State::NeedsApproval {
                open_login_items();
                return Ok(after);
            }
            Err(readable(&e))
        }
    }
}

/// True when macOS opened Cuecast as a login item. Valid only while the launch event is handled.
pub fn launched_at_login() -> bool {
    let manager = NSAppleEventManager::sharedAppleEventManager();
    let Some(event) = manager.currentAppleEvent() else {
        log::info!("launch: no Apple event; not a login launch");
        return false;
    };
    let class = event.eventClass();
    let id = event.eventID();
    let prop = event
        .paramDescriptorForKeyword(KEY_AE_PROP_DATA)
        .map(|d| d.enumCodeValue());
    let at_login = class == K_CORE_EVENT_CLASS
        && id == K_AE_OPEN_APPLICATION
        && prop == Some(KEY_AE_LAUNCHED_AS_LOGIN_ITEM);
    log::info!(
        "launch: event {}/{} prdt {} -> at login: {at_login}",
        fourcc(class),
        fourcc(id),
        prop.map(fourcc).unwrap_or_else(|| "none".into())
    );
    at_login
}

fn fourcc(v: u32) -> String {
    String::from_utf8_lossy(&v.to_be_bytes()).into_owned()
}
