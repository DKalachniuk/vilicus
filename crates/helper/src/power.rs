//! Keeps Windows from throttling a session's processes.
//!
//! In its power-saving modes Windows throttles processes it takes for background work (lower
//! clock speeds, the power-saving cores). Every process of a session looks like that: none has
//! a window, and the user may sit at another computer. Opting a process out ("HighQoS") is per
//! process and not inherited, so the session host opts out itself, its console hosts and the
//! shell, and the session's job reports every later process (see `busy`).

#[cfg(windows)]
pub(crate) use windows::*;

/// Elsewhere there is nothing to opt out of.
#[cfg(not(windows))]
pub(crate) fn full_speed_self() -> std::io::Result<()> {
    Ok(())
}

#[cfg(windows)]
mod windows {
    use std::{
        io,
        os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle},
    };

    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, OpenProcess, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_STATE,
        PROCESS_SET_INFORMATION, ProcessPowerThrottling, SetProcessInformation,
    };

    /// Opts the process behind `handle` (with `PROCESS_SET_INFORMATION`) out of throttling:
    /// Windows' "HighQoS", execution speed controlled and not throttled.
    pub(crate) fn full_speed(handle: RawHandle) -> io::Result<()> {
        let state = PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
            StateMask: 0,
        };
        // SAFETY: the structure matches the information class and outlives the call.
        let ok = unsafe {
            SetProcessInformation(
                handle,
                ProcessPowerThrottling,
                (&raw const state).cast(),
                size_of_val(&state) as u32,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Opts process `pid` out of throttling.
    pub(crate) fn full_speed_pid(pid: u32) -> io::Result<()> {
        // SAFETY: a non-null result is a new handle, owned from here on.
        let raw = unsafe { OpenProcess(PROCESS_SET_INFORMATION, 0, pid) };
        if raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        let process = unsafe { OwnedHandle::from_raw_handle(raw) };
        full_speed(process.as_raw_handle())
    }

    /// Opts this process out of throttling.
    pub(crate) fn full_speed_self() -> io::Result<()> {
        // SAFETY: the pseudo handle needs no closing.
        full_speed(unsafe { GetCurrentProcess() })
    }

    /// Opts out this process's console hosts (`conhost.exe`, `OpenConsole.exe`): Windows
    /// starts one as a child of the process that creates a pseudo console. Every one is
    /// tried; the first error is returned.
    pub(crate) fn full_speed_console_hosts() -> io::Result<()> {
        let me = std::process::id();
        let mut hosts = Vec::new();
        crate::hook::visit_processes(|p| {
            if p.th32ParentProcessID == me && is_console_host(&p.szExeFile) {
                hosts.push(p.th32ProcessID);
            }
            true
        })
        .ok_or_else(io::Error::last_os_error)?;
        let mut first = Ok(());
        for host in hosts {
            let result = full_speed_pid(host);
            if first.is_ok() {
                first = result;
            }
        }
        first
    }

    /// Whether a process snapshot's exe name is a console host's.
    fn is_console_host(exe: &[u16]) -> bool {
        let end = exe.iter().position(|&c| c == 0).unwrap_or(exe.len());
        let name = String::from_utf16_lossy(&exe[..end]);
        name.eq_ignore_ascii_case("conhost.exe") || name.eq_ignore_ascii_case("OpenConsole.exe")
    }

    /// The first Windows build known to answer the throttling query (`GetProcessInformation`
    /// with `ProcessPowerThrottling`): Windows 11 22H2. Older ones, such as Windows Server 2022
    /// (build 20348, the CI runner), take the setting but refuse the query with
    /// `ERROR_INVALID_PARAMETER`.
    #[cfg(test)]
    const ANSWERS_FROM_BUILD: u32 = 22621;

    /// The process's throttling (control mask, state mask); `(0, 0)` when Windows decides;
    /// `None` when this Windows can't report it.
    #[cfg(test)]
    pub(crate) fn throttling(handle: RawHandle) -> io::Result<Option<(u32, u32)>> {
        use windows_sys::Win32::System::Threading::{
            GetProcessInformation, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            PROCESS_POWER_THROTTLING_STATE, ProcessPowerThrottling,
        };
        let mut state = PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: 0,
            StateMask: 0,
        };
        // SAFETY: the structure matches the information class and outlives the call.
        let ok = unsafe {
            GetProcessInformation(
                handle,
                ProcessPowerThrottling,
                (&raw mut state).cast(),
                size_of_val(&state) as u32,
            )
        };
        if ok == 0 {
            return unreported(io::Error::last_os_error(), windows_build());
        }
        Ok(Some((state.ControlMask, state.StateMask)))
    }

    /// A refused throttling query: nothing to report on a Windows too old to answer it, an
    /// error on any other.
    #[cfg(test)]
    pub(crate) fn unreported(error: io::Error, build: u32) -> io::Result<Option<(u32, u32)>> {
        use windows_sys::Win32::Foundation::ERROR_INVALID_PARAMETER;
        if build < ANSWERS_FROM_BUILD
            && error.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32)
        {
            Ok(None)
        } else {
            Err(error)
        }
    }

    /// This Windows' build number. `RtlGetVersion`, since `GetVersionExW` reports build 9200
    /// to an exe without a manifest, such as a test binary.
    #[cfg(test)]
    pub(crate) fn windows_build() -> u32 {
        use windows_sys::{
            Wdk::System::SystemServices::RtlGetVersion,
            Win32::System::SystemInformation::OSVERSIONINFOW,
        };
        // SAFETY: all-zero is a valid OSVERSIONINFOW.
        let mut info: OSVERSIONINFOW = unsafe { std::mem::zeroed() };
        info.dwOSVersionInfoSize = size_of_val(&info) as u32;
        // SAFETY: the structure is sized as the call requires and outlives it; the call
        // always succeeds for an OSVERSIONINFOW.
        unsafe { RtlGetVersion(&raw mut info) };
        info.dwBuildNumber
    }

    /// [`throttling`] of process `pid`.
    #[cfg(test)]
    pub(crate) fn throttling_pid(pid: u32) -> io::Result<Option<(u32, u32)>> {
        use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
        use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_INFORMATION};
        // SAFETY: a non-null result is a new handle, owned from here on.
        let raw = unsafe { OpenProcess(PROCESS_QUERY_INFORMATION, 0, pid) };
        if raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        let process = unsafe { OwnedHandle::from_raw_handle(raw) };
        throttling(process.as_raw_handle())
    }
}

#[cfg(all(test, windows))]
mod tests {
    use std::{
        os::windows::io::AsRawHandle,
        process::{Child, Command, Stdio},
        sync::Mutex,
    };

    use windows_sys::Win32::System::Threading::PROCESS_POWER_THROTTLING_EXECUTION_SPEED;

    use super::*;

    /// What an opted-out process reports.
    const FULL_SPEED: (u32, u32) = (PROCESS_POWER_THROTTLING_EXECUTION_SPEED, 0);

    /// These tests check states that the others change.
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

    /// A child process that runs until dropped.
    struct Running(Child);

    impl Drop for Running {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn running() -> Running {
        Running(
            Command::new("ping")
                .args(["-n", "30", "127.0.0.1"])
                .stdout(Stdio::null())
                .spawn()
                .expect("ping starts"),
        )
    }

    fn lock() -> std::sync::MutexGuard<'static, ()> {
        ONE_AT_A_TIME
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    #[test]
    fn only_a_windows_too_old_to_answer_may_refuse_the_query() {
        let refused = || std::io::Error::from_raw_os_error(87);
        let other = || std::io::Error::from_raw_os_error(5);
        // Windows Server 2022, the CI runner: the query is refused, the setting still made.
        assert!(matches!(unreported(refused(), 20348), Ok(None)));
        // From Windows 11 22H2 on, Windows answers: a refusal is a bug.
        assert!(unreported(refused(), 22621).is_err());
        assert!(unreported(refused(), 26300).is_err());
        // Any other error is an error on every Windows.
        assert!(unreported(other(), 20348).is_err());
    }

    #[test]
    fn the_windows_build_is_the_real_one() {
        // Windows 10's first build; a wrong 0 or 9200 would skip every read-back above.
        assert!(windows_build() >= 10240, "build {}", windows_build());
    }

    // A read-back of `None` is a Windows that can't report the setting (see
    // `ANSWERS_FROM_BUILD`): there the tests only check that the setting was taken.

    #[test]
    fn a_new_process_has_no_setting_of_its_own() {
        let _one = lock();
        let child = running();
        if let Some(state) = throttling(child.0.as_raw_handle()).unwrap() {
            assert_eq!(state, (0, 0));
        }
    }

    #[test]
    fn full_speed_opts_a_process_out() {
        let _one = lock();
        let child = running();
        full_speed(child.0.as_raw_handle()).unwrap();
        if let Some(state) = throttling(child.0.as_raw_handle()).unwrap() {
            assert_eq!(state, FULL_SPEED);
        }
    }

    #[test]
    fn full_speed_pid_opts_a_process_out() {
        let _one = lock();
        let child = running();
        full_speed_pid(child.0.id()).unwrap();
        if let Some(state) = throttling_pid(child.0.id()).unwrap() {
            assert_eq!(state, FULL_SPEED);
        }
    }

    #[test]
    fn full_speed_self_opts_this_process_out() {
        let _one = lock();
        full_speed_self().unwrap();
        if let Some(state) = throttling_pid(std::process::id()).unwrap() {
            assert_eq!(state, FULL_SPEED);
        }
    }

    /// The pids of this process's console hosts.
    fn console_hosts() -> Vec<u32> {
        let me = std::process::id();
        let mut found = Vec::new();
        crate::hook::visit_processes(|p| {
            let name = String::from_utf16_lossy(&p.szExeFile);
            let name = name.trim_end_matches('\0');
            if p.th32ParentProcessID == me
                && (name.eq_ignore_ascii_case("conhost.exe")
                    || name.eq_ignore_ascii_case("OpenConsole.exe"))
            {
                found.push(p.th32ProcessID);
            }
            true
        })
        .unwrap();
        found
    }

    #[test]
    fn full_speed_console_hosts_opts_out_the_pseudo_consoles_host() {
        let _one = lock();
        let pty = portable_pty::native_pty_system()
            .openpty(portable_pty::PtySize::default())
            .unwrap();
        let hosts = console_hosts();
        assert!(!hosts.is_empty(), "no console host for the pseudo console");
        full_speed_console_hosts().unwrap();
        for pid in hosts {
            match throttling_pid(pid) {
                Ok(Some(state)) => assert_eq!(state, FULL_SPEED, "console host {pid}"),
                // A Windows that can't report it.
                Ok(None) => {}
                // Another test's console host that ended meanwhile.
                Err(_) => {}
            }
        }
        drop(pty);
    }
}
