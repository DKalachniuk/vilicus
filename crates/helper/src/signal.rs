//! Pokes between the window and the background part of Vilicus: named auto-reset events in the
//! user's session. A raise wakes one waiter and is consumed by it; with no waiter open, the
//! event does not exist and a raise is lost, which is fine for "focus the window" style nudges.
//! [`raise_held`] keeps a raise for a while, for a waiter that is about to start.

use std::io;
use std::time::Duration;

#[cfg(windows)]
use windows_sys::Win32::Foundation::HANDLE;

/// Production name prefix. The `*_named` functions take one, so tests use their own.
pub const PREFIX: &str = r"Local\Vilicus";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Signal {
    /// Focus the open window.
    ShowWindow,
    /// The window closed: the background part shows a notification.
    WindowClosed,
    /// The tray's Quit: the window closes.
    Quit,
    /// The new background part is up (its sessions are back): the update watcher waits for it.
    Up,
    /// A "needs you" notification was clicked: the window shows the feed. Only the window waits
    /// for it.
    ShowFeed,
    /// Ask the existing Windows release worker to check now.
    CheckUpdates,
}

/// The one place a signal is mapped to its event name.
fn name(prefix: &str, s: Signal) -> String {
    let suffix = match s {
        Signal::ShowWindow => "ShowWindow",
        Signal::WindowClosed => "WindowClosed",
        Signal::Quit => "Quit",
        Signal::Up => "Up",
        Signal::ShowFeed => "ShowFeed",
        Signal::CheckUpdates => "CheckUpdates",
    };
    format!("{prefix}{suffix}")
}

/// Sets the signal.
pub fn raise(s: Signal) -> io::Result<()> {
    raise_named(PREFIX, s)
}

/// Sets the signal and keeps it for `hold`, so that a waiter that starts meanwhile (a window
/// that is only being opened) still gets it; a raise nobody took by then is cleared. Returns at
/// once: the hold runs on a thread of its own, which only holds the event and never waits on
/// it (there is still one waiter).
pub fn raise_held(s: Signal, hold: Duration) -> io::Result<()> {
    raise_held_named(PREFIX, s, hold)
}

/// Clears a pending signal, e.g. a stale one from before the waiter started caring.
pub fn reset(s: Signal) -> io::Result<()> {
    reset_named(PREFIX, s)
}

/// Waits for any of a set of signals.
pub struct Waiter {
    signals: Vec<Signal>,
    #[cfg(windows)]
    handles: Vec<HANDLE>,
    #[cfg(unix)]
    receivers: Vec<Receiver>,
}

impl Waiter {
    pub fn new(signals: &[Signal]) -> io::Result<Waiter> {
        Waiter::new_named(PREFIX, signals)
    }

    /// Blocks until a signal fires (consuming it) or the timeout passes. No timeout waits forever.
    pub fn wait(&self, timeout: Option<Duration>) -> Option<Signal> {
        self.wait_impl(timeout)
    }

    /// Raw event handles, in the order of the signals given, for waiting together with a
    /// message loop (`MsgWaitForMultipleObjects`).
    #[cfg(windows)]
    pub fn handles(&self) -> &[HANDLE] {
        &self.handles
    }
}

#[cfg(windows)]
mod imp {
    use super::*;
    use windows_sys::Win32::{
        Foundation::{CloseHandle, WAIT_OBJECT_0},
        System::Threading::{CreateEventW, INFINITE, ResetEvent, SetEvent, WaitForMultipleObjects},
    };

    /// Creates the event, or opens it if someone else was first. The caller closes it.
    fn open(prefix: &str, s: Signal) -> io::Result<HANDLE> {
        let wide: Vec<u16> = name(prefix, s).encode_utf16().chain(Some(0)).collect();
        // SAFETY: `wide` is a NUL-terminated string that outlives the call.
        let handle = unsafe { CreateEventW(std::ptr::null(), 0, 0, wide.as_ptr()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(handle)
    }

    fn with_event(
        prefix: &str,
        s: Signal,
        f: unsafe extern "system" fn(HANDLE) -> i32,
    ) -> io::Result<()> {
        let handle = open(prefix, s)?;
        // SAFETY: the handle is a valid event of ours.
        let ok = unsafe { f(handle) };
        let err = io::Error::last_os_error();
        // SAFETY: the handle is ours and not used again.
        unsafe { CloseHandle(handle) };
        if ok == 0 { Err(err) } else { Ok(()) }
    }

    /// [`raise`](super::raise) under `prefix`.
    pub fn raise_named(prefix: &str, s: Signal) -> io::Result<()> {
        with_event(prefix, s, SetEvent)
    }

    /// Unlike a focus nudge, a request to an older or stopped helper must report failure.
    pub fn request_check(prefix: &str) -> io::Result<()> {
        use windows_sys::Win32::System::Threading::{EVENT_MODIFY_STATE, OpenEventW};
        let wide: Vec<_> = name(prefix, Signal::CheckUpdates)
            .encode_utf16()
            .chain(Some(0))
            .collect();
        // SAFETY: the name is NUL-terminated. Held owns the returned event handle.
        let handle = unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, wide.as_ptr()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        let event = Held(handle);
        // SAFETY: event is open with modify access until the end of this scope.
        if unsafe { SetEvent(event.0) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Whether someone waits for `s` (its event exists only while a handle on it is open).
    pub fn is_waited_for_named(prefix: &str, s: Signal) -> bool {
        use windows_sys::Win32::System::Threading::{OpenEventW, SYNCHRONIZATION_SYNCHRONIZE};
        let wide: Vec<u16> = name(prefix, s).encode_utf16().chain(Some(0)).collect();
        // SAFETY: `wide` is a NUL-terminated string that outlives the call.
        let handle = unsafe { OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, 0, wide.as_ptr()) };
        if handle.is_null() {
            return false;
        }
        // SAFETY: the handle is ours and not used again.
        unsafe { CloseHandle(handle) };
        true
    }

    /// [`reset`](super::reset) under `prefix`.
    pub fn reset_named(prefix: &str, s: Signal) -> io::Result<()> {
        with_event(prefix, s, ResetEvent)
    }

    /// An event handle that moves to the thread holding it.
    struct Held(HANDLE);

    // SAFETY: event handles may be used from any thread.
    unsafe impl Send for Held {}

    impl Drop for Held {
        fn drop(&mut self) {
            // SAFETY: the handle is ours and not used again.
            unsafe { CloseHandle(self.0) };
        }
    }

    /// [`raise_held`](super::raise_held) under `prefix`.
    pub fn raise_held_named(prefix: &str, s: Signal, hold: Duration) -> io::Result<()> {
        let held = Held(open(prefix, s)?);
        // SAFETY: the handle is a valid event of ours.
        if unsafe { SetEvent(held.0) } == 0 {
            return Err(io::Error::last_os_error());
        }
        std::thread::Builder::new()
            .name("vilicus-signal".into())
            .spawn(move || {
                std::thread::sleep(hold);
                // Nobody took it: it would surprise a waiter that starts much later.
                // SAFETY: the handle is a valid event of ours.
                unsafe { ResetEvent(held.0) };
                drop(held);
            })?;
        Ok(())
    }

    impl Waiter {
        /// [`Waiter::new`] under `prefix`.
        pub fn new_named(prefix: &str, signals: &[Signal]) -> io::Result<Waiter> {
            // Built one by one so a failure closes the handles opened so far (via Drop).
            let mut waiter = Waiter {
                signals: Vec::new(),
                handles: Vec::new(),
            };
            for &s in signals {
                waiter.handles.push(open(prefix, s)?);
                waiter.signals.push(s);
            }
            Ok(waiter)
        }

        pub(super) fn wait_impl(&self, timeout: Option<Duration>) -> Option<Signal> {
            if self.handles.is_empty() {
                return None;
            }
            // Clamp below INFINITE (u32::MAX) so a huge timeout is not "forever".
            let ms = timeout.map_or(INFINITE, |t| t.as_millis().min(u32::MAX as u128 - 1) as u32);
            // SAFETY: `handles` are valid events owned by `self`.
            let r = unsafe {
                WaitForMultipleObjects(self.handles.len() as u32, self.handles.as_ptr(), 0, ms)
            };
            let i = r.wrapping_sub(WAIT_OBJECT_0) as usize;
            self.signals.get(i).copied()
        }
    }

    impl Drop for Waiter {
        fn drop(&mut self) {
            for &h in &self.handles {
                // SAFETY: the handle is ours and not used again.
                unsafe { CloseHandle(h) };
            }
        }
    }

    // SAFETY: event handles may be used from any thread.
    unsafe impl Send for Waiter {}
}

#[cfg(windows)]
pub use imp::{is_waited_for_named, raise_held_named, raise_named, request_check, reset_named};

#[cfg(unix)]
fn socket_path(prefix: &str, signal: Signal) -> io::Result<std::path::PathBuf> {
    Ok(crate::unix::runtime_dir()?.join(format!("{}.sock", name(prefix, signal))))
}

#[cfg(unix)]
pub fn raise_named(prefix: &str, signal: Signal) -> io::Result<()> {
    use std::os::unix::net::UnixDatagram;
    let socket = UnixDatagram::unbound()?;
    match socket.send_to(&[1], socket_path(prefix, signal)?) {
        Ok(_) => Ok(()),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            Ok(())
        }
        Err(e) => Err(e),
    }
}

#[cfg(unix)]
pub fn raise_held_named(prefix: &str, signal: Signal, _hold: Duration) -> io::Result<()> {
    raise_named(prefix, signal)
}

#[cfg(unix)]
pub fn reset_named(_prefix: &str, _signal: Signal) -> io::Result<()> {
    Ok(())
}

#[cfg(unix)]
struct Receiver {
    path: std::path::PathBuf,
    socket: std::os::unix::net::UnixDatagram,
    _lock: std::fs::File,
}

#[cfg(unix)]
impl Drop for Receiver {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(unix)]
impl Waiter {
    pub fn new_named(prefix: &str, signals: &[Signal]) -> io::Result<Waiter> {
        use std::{fs, os::unix::net::UnixDatagram};

        let receivers = signals
            .iter()
            .map(|&signal| {
                let path = socket_path(prefix, signal)?;
                let lock = fs::OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(false)
                    .open(path.with_extension("lock"))?;
                lock.try_lock().map_err(io::Error::from)?;
                match fs::remove_file(&path) {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e),
                }
                let socket = UnixDatagram::bind(&path)?;
                Ok(Receiver {
                    socket,
                    path,
                    _lock: lock,
                })
            })
            .collect::<io::Result<_>>()?;
        Ok(Waiter {
            signals: signals.to_vec(),
            receivers,
        })
    }

    fn wait_impl(&self, timeout: Option<Duration>) -> Option<Signal> {
        use std::os::fd::AsRawFd;

        let mut fds: Vec<_> = self
            .receivers
            .iter()
            .map(|receiver| libc::pollfd {
                fd: receiver.socket.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            })
            .collect();
        let wait = timeout.map_or(-1, |duration| {
            i32::try_from(duration.as_millis()).unwrap_or(i32::MAX)
        });
        loop {
            // SAFETY: the fds belong to this waiter and poll receives the full array length.
            let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, wait) };
            if ready >= 0 {
                break;
            }
            if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                return None;
            }
        }
        let index = fds.iter().position(|fd| fd.revents & libc::POLLIN != 0)?;
        self.receivers[index].socket.recv(&mut [0]).ok()?;
        Some(self.signals[index])
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn manual_check_needs_a_listener_and_coalesces_pending_requests() {
        let p = prefix();
        assert!(request_check(&p).is_err());
        assert!(!is_waited_for_named(&p, Signal::CheckUpdates));
        let worker = Waiter::new_named(&p, &[Signal::CheckUpdates]).unwrap();
        assert!(is_waited_for_named(&p, Signal::CheckUpdates));
        request_check(&p).unwrap();
        request_check(&p).unwrap();
        assert_eq!(
            worker.wait(Some(Duration::ZERO)),
            Some(Signal::CheckUpdates)
        );
        assert_eq!(worker.wait(Some(Duration::ZERO)), None);
    }

    fn prefix() -> String {
        format!(r"Local\VilicusTest{}", std::process::id())
    }

    #[test]
    fn raised_signal_wakes_the_waiter() {
        let p = prefix();
        let waiter = Waiter::new_named(&p, &[Signal::ShowWindow, Signal::Quit]).unwrap();
        raise_named(&p, Signal::Quit).unwrap();
        assert_eq!(
            waiter.wait(Some(Duration::from_secs(5))),
            Some(Signal::Quit)
        );
        assert_eq!(waiter.wait(Some(Duration::from_millis(50))), None);
        assert_eq!(waiter.handles().len(), 2);
    }

    #[test]
    fn up_has_its_own_event_name() {
        assert_eq!(name(PREFIX, Signal::Up), r"Local\VilicusUp");
        let p = format!("{}Up", prefix());
        let waiter = Waiter::new_named(&p, &[Signal::Up]).unwrap();
        raise_named(&p, Signal::Up).unwrap();
        assert_eq!(waiter.wait(Some(Duration::from_secs(5))), Some(Signal::Up));
    }

    #[test]
    fn show_feed_has_its_own_name() {
        assert_eq!(name(PREFIX, Signal::ShowFeed), r"Local\VilicusShowFeed");
        let others = [
            Signal::ShowWindow,
            Signal::WindowClosed,
            Signal::Quit,
            Signal::Up,
        ];
        for other in others {
            assert_ne!(name(PREFIX, other), name(PREFIX, Signal::ShowFeed));
        }
        let p = format!("{}Feed", prefix());
        let waiter = Waiter::new_named(&p, &[Signal::ShowWindow, Signal::ShowFeed]).unwrap();
        raise_named(&p, Signal::ShowFeed).unwrap();
        assert_eq!(
            waiter.wait(Some(Duration::from_secs(5))),
            Some(Signal::ShowFeed)
        );
    }

    #[test]
    fn a_held_raise_reaches_a_waiter_that_starts_later() {
        // Raised before anyone waits (a window just being opened): it is there for the waiter.
        let p = format!("{}Held", prefix());
        raise_held_named(&p, Signal::ShowFeed, Duration::from_secs(10)).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        let waiter = Waiter::new_named(&p, &[Signal::ShowFeed]).unwrap();
        assert_eq!(
            waiter.wait(Some(Duration::from_secs(5))),
            Some(Signal::ShowFeed)
        );
        // Taken once.
        assert_eq!(waiter.wait(Some(Duration::from_millis(50))), None);
        drop(waiter);
        // One nobody takes in time is gone afterwards, also while another handle (here one that
        // isn't waiting yet) keeps the event alive.
        let p = format!("{}Lapsed", prefix());
        let late = Waiter::new_named(&p, &[Signal::ShowFeed]).unwrap();
        raise_held_named(&p, Signal::ShowFeed, Duration::from_millis(100)).unwrap();
        std::thread::sleep(Duration::from_millis(600));
        assert_eq!(late.wait(Some(Duration::from_millis(50))), None);
    }

    #[test]
    fn reset_clears_a_pending_signal() {
        let p = format!("{}Reset", prefix());
        let waiter = Waiter::new_named(&p, &[Signal::WindowClosed]).unwrap();
        raise_named(&p, Signal::WindowClosed).unwrap();
        reset_named(&p, Signal::WindowClosed).unwrap();
        assert_eq!(waiter.wait(Some(Duration::from_millis(50))), None);
    }
}
