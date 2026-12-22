//! One of each per user: named mutexes held for as long as a background part (or the former
//! helper's `run`) or a window lives.

use std::io;

const NAME: &str = r"Local\VilicusHelper";
const BACKGROUND: &str = r"Local\VilicusBackground";
const WINDOW: &str = r"Local\VilicusWindow";

/// Holds the single-instance lock until dropped.
pub struct Guard(
    #[cfg(windows)] windows_sys::Win32::Foundation::HANDLE,
    #[cfg(unix)] std::fs::File,
);

/// Takes the lock; `None` if another helper of this user already holds it.
pub fn acquire() -> io::Result<Option<Guard>> {
    acquire_named(NAME)
}

/// Whether a helper of this user (a background part, old or new) is running now. Only looks:
/// it never creates the mutex, so it can't make a background part that is starting at this
/// moment believe another one holds it.
pub fn is_running() -> io::Result<bool> {
    exists(NAME)
}

/// Takes the background-process lock; `None` if this user's background process already runs.
pub fn acquire_background() -> io::Result<Option<Guard>> {
    acquire_named(BACKGROUND)
}

/// Whether this user's background process is running now. Only looks, as [`is_running`].
pub fn background_running() -> io::Result<bool> {
    exists(BACKGROUND)
}

/// Takes the window lock; `None` if this user already has a Vilicus window open.
pub fn acquire_window() -> io::Result<Option<Guard>> {
    acquire_named(WINDOW)
}

#[cfg(windows)]
pub(crate) fn acquire_named(name: &str) -> io::Result<Option<Guard>> {
    use windows_sys::Win32::{
        Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError},
        System::Threading::CreateMutexW,
    };
    let wide: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
    // SAFETY: `wide` is a NUL-terminated string that outlives the call.
    let (handle, err) = unsafe {
        let handle = CreateMutexW(std::ptr::null(), 0, wide.as_ptr());
        (handle, GetLastError())
    };
    if handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    if err == ERROR_ALREADY_EXISTS {
        // SAFETY: the handle is ours and not used again.
        unsafe { CloseHandle(handle) };
        return Ok(None);
    }
    Ok(Some(Guard(handle)))
}

#[cfg(unix)]
fn acquire_named(name: &str) -> io::Result<Option<Guard>> {
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(crate::unix::runtime_dir()?.join(format!("{name}.lock")))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(Guard(file))),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

#[cfg(unix)]
impl Drop for Guard {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// Whether someone holds the mutex `name` (it exists only while a handle to it is open).
#[cfg(windows)]
pub(crate) fn exists(name: &str) -> io::Result<bool> {
    use windows_sys::Win32::{
        Foundation::{CloseHandle, ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND},
        System::Threading::{OpenMutexW, SYNCHRONIZATION_SYNCHRONIZE},
    };
    let wide: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
    // SAFETY: `wide` is a NUL-terminated string that outlives the call.
    let handle = unsafe { OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, 0, wide.as_ptr()) };
    if !handle.is_null() {
        // SAFETY: the handle is ours and not used again.
        unsafe { CloseHandle(handle) };
        return Ok(true);
    }
    let e = io::Error::last_os_error();
    match e.raw_os_error().map(|code| code as u32) {
        Some(ERROR_FILE_NOT_FOUND) => Ok(false),
        // There, but not ours to open (e.g. made by an elevated copy): still running.
        Some(ERROR_ACCESS_DENIED) => Ok(true),
        _ => Err(e),
    }
}

#[cfg(not(windows))]
fn exists(name: &str) -> io::Result<bool> {
    Ok(acquire_named(name)?.is_none())
}

#[cfg(windows)]
impl Drop for Guard {
    fn drop(&mut self) {
        // SAFETY: the handle is ours and not used again.
        unsafe { windows_sys::Win32::Foundation::CloseHandle(self.0) };
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn second_acquire_reports_already_running() {
        let name = format!(r"Local\VilicusHelperTest{}", std::process::id());
        let first = acquire_named(&name).unwrap();
        assert!(first.is_some());
        assert!(acquire_named(&name).unwrap().is_none());
        drop(first);
        assert!(acquire_named(&name).unwrap().is_some());
    }

    #[test]
    fn probes_only_look() {
        let name = format!(r"Local\VilicusTestProbe{}", std::process::id());
        assert!(!exists(&name).unwrap());
        // The probe created nothing: the first to take the lock still gets it.
        let guard = acquire_named(&name).unwrap();
        assert!(guard.is_some());
        assert!(exists(&name).unwrap());
        // ... and probing while it is held doesn't disturb it.
        assert!(acquire_named(&name).unwrap().is_none());
        drop(guard);
        assert!(!exists(&name).unwrap());
    }

    #[test]
    fn window_and_background_locks_are_single() {
        let pid = std::process::id();
        for kind in ["Background", "Window"] {
            let name = format!(r"Local\VilicusTest{kind}{pid}");
            let first = acquire_named(&name).unwrap();
            assert!(first.is_some());
            assert!(acquire_named(&name).unwrap().is_none());
            drop(first);
            assert!(acquire_named(&name).unwrap().is_some());
        }
    }
}
