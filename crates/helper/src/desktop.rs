//! Whether this Windows session's desktop is usable: a locked or disconnected session gives
//! black screenshots and input that goes nowhere, so the helper reports it to its clients.

use std::{
    sync::{Arc, Weak},
    thread,
    time::Duration,
};

use vilicus_protocol::DesktopState;

use crate::hub::Hub;

/// How often the session is queried.
const POLL_INTERVAL: Duration = Duration::from_secs(3);

// `WTS_CONNECTSTATE_CLASS` and `WTS_SESSIONSTATE_*` values, spelled out so this compiles
// (and is testable) everywhere.
const WTS_ACTIVE: i32 = 0;
const WTS_DISCONNECTED: i32 = 4;
const SESSIONSTATE_LOCK: i32 = 0;
const SESSIONSTATE_UNLOCK: i32 = 1;

/// Maps a session's connect state and session flags to a desktop state.
pub fn classify(connect_state: i32, session_flags: i32) -> DesktopState {
    match (connect_state, session_flags) {
        (WTS_DISCONNECTED, _) => DesktopState::Disconnected,
        (WTS_ACTIVE, SESSIONSTATE_UNLOCK) => DesktopState::Active,
        (WTS_ACTIVE, SESSIONSTATE_LOCK) => DesktopState::Locked,
        _ => DesktopState::Unknown,
    }
}

/// The state of the session this process runs in; `Unknown` if it can't be determined.
#[cfg(windows)]
pub fn current() -> DesktopState {
    use std::{ffi::c_void, ptr};

    use windows_sys::Win32::System::RemoteDesktop::{
        WTS_CURRENT_SERVER_HANDLE, WTS_CURRENT_SESSION, WTSFreeMemory, WTSINFOEXW,
        WTSQuerySessionInformationW, WTSSessionInfoEx,
    };

    let mut buffer: *mut u16 = ptr::null_mut();
    let mut len = 0u32;
    // SAFETY: the out-pointers are valid for the call; on success `buffer` is a system
    // allocation of `len` bytes that is freed below.
    let ok = unsafe {
        WTSQuerySessionInformationW(
            WTS_CURRENT_SERVER_HANDLE,
            WTS_CURRENT_SESSION,
            WTSSessionInfoEx,
            &mut buffer,
            &mut len,
        )
    };
    if ok == 0 || buffer.is_null() {
        return DesktopState::Unknown;
    }
    let state = if len as usize >= size_of::<WTSINFOEXW>() {
        // SAFETY: the buffer holds a WTSINFOEXW (checked by length); it may be unaligned for
        // the type, hence `read_unaligned`. Level 1 is the only level defined.
        let info = unsafe { ptr::read_unaligned(buffer.cast::<WTSINFOEXW>()) };
        if info.Level == 1 {
            // SAFETY: `Level` 1 means the union holds the level 1 variant.
            let level1 = unsafe { info.Data.WTSInfoExLevel1 };
            classify(level1.SessionState, level1.SessionFlags)
        } else {
            DesktopState::Unknown
        }
    } else {
        DesktopState::Unknown
    };
    // SAFETY: allocated by the successful call above, freed once.
    unsafe { WTSFreeMemory(buffer.cast::<c_void>()) };
    state
}

#[cfg(not(windows))]
pub fn current() -> DesktopState {
    DesktopState::Unknown
}

/// Polls `current()` every 3 s on its own thread and publishes changes to the hub. Ends
/// within one interval of the hub being dropped.
pub fn spawn_monitor(hub: Arc<Hub>) {
    let hub: Weak<Hub> = Arc::downgrade(&hub);
    thread::spawn(move || {
        loop {
            let Some(hub) = hub.upgrade() else {
                return;
            };
            hub.set_desktop(current());
            // Not held while asleep, so the hub can be dropped meanwhile.
            drop(hub);
            thread::sleep(POLL_INTERVAL);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_states() {
        assert_eq!(classify(0, 1), DesktopState::Active);
        assert_eq!(classify(0, 0), DesktopState::Locked);
        assert_eq!(classify(4, 1), DesktopState::Disconnected);
        assert_eq!(classify(4, 0), DesktopState::Disconnected);
        assert_eq!(classify(0, -1), DesktopState::Unknown);
    }

    // Needs a logged-on interactive desktop session.
    #[cfg(windows)]
    #[test]
    fn current_is_known_in_an_interactive_session() {
        assert_ne!(current(), DesktopState::Unknown);
    }

    #[cfg(windows)]
    #[test]
    fn monitor_publishes_the_current_state() {
        use crate::hub::{Hub, HubConfig};
        let hub = Hub::new(HubConfig {
            token: "t".into(),
            hostname: "h".into(),
            shell: "pwsh".into(),
            ..Default::default()
        });
        spawn_monitor(hub.clone());
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while hub.desktop() == DesktopState::Unknown && std::time::Instant::now() < deadline {
            thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(hub.desktop(), current());
    }
}
