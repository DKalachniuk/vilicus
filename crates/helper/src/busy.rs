//! Activity of external programs running in a session's shell.

use std::time::{Duration, Instant};

pub const HOLD: Duration = Duration::from_secs(1);
pub const RECHECK: Duration = Duration::from_secs(3);

pub fn busy_from(shell: u32, members: &[(u32, u32)]) -> bool {
    members.iter().any(|&(_, parent)| parent == shell)
}

#[derive(Default)]
pub struct Debounce {
    reported: bool,
    deadline: Option<Instant>,
}

impl Debounce {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn see(&mut self, busy: bool, now: Instant) -> Option<bool> {
        if busy == self.reported {
            self.deadline = None;
        } else if now >= *self.deadline.get_or_insert(now + HOLD) {
            self.reported = busy;
            self.deadline = None;
            return Some(busy);
        }
        None
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.deadline
    }

    pub fn reported(&self) -> bool {
        self.reported
    }
}

#[cfg(windows)]
pub(crate) use windows::Watch;

#[cfg(windows)]
mod windows {
    use super::*;
    use std::{
        io,
        mem::{offset_of, size_of_val},
        os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle},
        ptr::{null, null_mut},
        sync::Arc,
        thread,
    };
    use windows_sys::Win32::{
        Foundation::{ERROR_MORE_DATA, INVALID_HANDLE_VALUE, WAIT_TIMEOUT},
        System::{
            IO::{CreateIoCompletionPort, GetQueuedCompletionStatus, PostQueuedCompletionStatus},
            JobObjects::*,
            Threading::INFINITE,
        },
    };

    const QUIT: usize = 1;
    /// A process joined the job; its id comes as the packet's overlapped pointer. Defined
    /// here: in `windows-sys` it lives in `SystemServices`, a large feature for one number.
    const JOB_OBJECT_MSG_NEW_PROCESS: u32 = 6;

    /// One packet from the port: its completion key (0 for the job's notifications), and for
    /// those the message and the process id.
    struct Packet {
        key: usize,
        message: u32,
        pid: u32,
    }

    pub(crate) struct Watch {
        port: Arc<OwnedHandle>,
        thread: Option<thread::JoinHandle<()>>,
    }

    impl Watch {
        pub(crate) fn start(
            shell: RawHandle,
            pid: u32,
            on_report: Box<dyn Fn(bool) + Send>,
        ) -> io::Result<Self> {
            // Both creation calls return a new, non-inheritable handle or NULL.
            let job = owned(unsafe { CreateJobObjectW(null(), null()) })?;
            let port = Arc::new(owned(unsafe {
                CreateIoCompletionPort(INVALID_HANDLE_VALUE, null_mut(), 0, 1)
            })?);
            let association = JOBOBJECT_ASSOCIATE_COMPLETION_PORT {
                CompletionKey: null_mut(),
                CompletionPort: port.as_raw_handle(),
            };
            let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_BREAKAWAY_OK;
            // SAFETY: the structures match their information classes, and the caller owns
            // the shell handle throughout assignment. Closing this job never kills its members.
            unsafe {
                check(SetInformationJobObject(
                    job.as_raw_handle(),
                    JobObjectAssociateCompletionPortInformation,
                    (&raw const association).cast(),
                    size_of_val(&association) as u32,
                ))?;
                check(SetInformationJobObject(
                    job.as_raw_handle(),
                    JobObjectExtendedLimitInformation,
                    (&raw const limits).cast(),
                    size_of_val(&limits) as u32,
                ))?;
                check(AssignProcessToJobObject(job.as_raw_handle(), shell))?;
            }
            let reader = port.clone();
            let thread = thread::Builder::new()
                .name("session activity".into())
                .spawn(move || {
                    watch(&job, &reader, pid, on_report);
                })?;
            Ok(Self {
                port,
                thread: Some(thread),
            })
        }
    }

    impl Drop for Watch {
        fn drop(&mut self) {
            // The port stays open until both this owner and the reader are done.
            unsafe { PostQueuedCompletionStatus(self.port.as_raw_handle(), 0, QUIT, null()) };
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    fn owned(raw: RawHandle) -> io::Result<OwnedHandle> {
        if raw.is_null() {
            Err(io::Error::last_os_error())
        } else {
            Ok(unsafe { OwnedHandle::from_raw_handle(raw) })
        }
    }

    fn check(result: i32) -> io::Result<()> {
        if result == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    /// None means timeout. Job notifications use key zero.
    fn packet(port: &OwnedHandle, millis: u32) -> io::Result<Option<Packet>> {
        let (mut bytes, mut key, mut data) = (0, 0, null_mut());
        let ok = unsafe {
            GetQueuedCompletionStatus(
                port.as_raw_handle(),
                &mut bytes,
                &mut key,
                &mut data,
                millis,
            )
        };
        match check(ok) {
            Ok(()) => Ok(Some(Packet {
                key,
                message: bytes,
                pid: data as usize as u32,
            })),
            Err(e) if e.raw_os_error() == Some(WAIT_TIMEOUT as i32) => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn watch(job: &OwnedHandle, port: &OwnedHandle, pid: u32, on_report: Box<dyn Fn(bool) + Send>) {
        let mut state = Debounce::new();
        loop {
            let millis = match activity(job, pid) {
                Ok(None) => return, // the shell has left the job
                Ok(Some(busy)) => {
                    let now = Instant::now();
                    if let Some(value) = state.see(busy, now) {
                        on_report(value);
                    }
                    match state.deadline() {
                        Some(end) => {
                            end.saturating_duration_since(now).min(RECHECK).as_millis() as u32
                        }
                        None if state.reported() => RECHECK.as_millis() as u32,
                        None => INFINITE,
                    }
                }
                // Retry a failed snapshot, including when the last known state was idle.
                Err(_) => RECHECK.as_millis() as u32,
            };
            let mut wait = millis;
            loop {
                match packet(port, wait) {
                    Ok(Some(Packet { key: QUIT, .. })) | Err(_) => return,
                    Ok(None) => break,
                    Ok(Some(p)) => {
                        // Every program of the session: Windows would throttle it, having no
                        // window (see `power`). One that is gone already stays as it was.
                        if p.key == 0 && p.message == JOB_OBJECT_MSG_NEW_PROCESS {
                            let _ = crate::power::full_speed_pid(p.pid);
                        }
                        wait = 0; // coalesce notifications already queued
                    }
                }
            }
        }
    }

    fn activity(job: &OwnedHandle, shell: u32) -> io::Result<Option<bool>> {
        // The variable-length PID array follows two DWORDs. usize storage aligns the
        // header and every ULONG_PTR on both 32- and 64-bit Windows.
        let mut words = vec![0usize; 16];
        let ids = loop {
            let ptr = words.as_mut_ptr().cast::<JOBOBJECT_BASIC_PROCESS_ID_LIST>();
            let ok = unsafe {
                QueryInformationJobObject(
                    job.as_raw_handle(),
                    JobObjectBasicProcessIdList,
                    ptr.cast(),
                    size_of_val(&words[..]) as u32,
                    null_mut(),
                )
            };
            if let Err(e) = check(ok) {
                if e.raw_os_error() == Some(ERROR_MORE_DATA as i32) {
                    words.resize(words.len() * 2, 0);
                    continue;
                }
                return Err(e);
            }
            // Windows can return a partial list. A missing direct child in that list
            // would otherwise look like a command finishing.
            let (count, assigned) = unsafe {
                (
                    (*ptr).NumberOfProcessIdsInList as usize,
                    (*ptr).NumberOfAssignedProcesses as usize,
                )
            };
            let offset =
                offset_of!(JOBOBJECT_BASIC_PROCESS_ID_LIST, ProcessIdList) / size_of::<usize>();
            if count < assigned && offset + assigned > words.len() {
                words.resize(offset + assigned, 0);
                continue;
            }
            break &words[offset..offset + count];
        };
        if !ids.contains(&(shell as usize)) {
            return Ok(None);
        }
        if ids.len() == 1 {
            return Ok(Some(false));
        }
        let mut members = Vec::new();
        crate::hook::visit_processes(|p| {
            if ids.contains(&(p.th32ProcessID as usize)) {
                members.push((p.th32ProcessID, p.th32ParentProcessID));
            }
            true
        })
        .ok_or_else(io::Error::last_os_error)?;
        Ok(Some(busy_from(shell, &members)))
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use std::{
        os::windows::io::AsRawHandle,
        process::{Command, Stdio},
        thread::sleep,
        time::{Duration, Instant},
    };

    use windows_sys::Win32::System::Threading::PROCESS_POWER_THROTTLING_EXECUTION_SPEED;

    use super::*;

    /// The pids of `parent`'s `ping.exe` children.
    fn pings_of(parent: u32) -> Vec<u32> {
        let mut found = Vec::new();
        crate::hook::visit_processes(|p| {
            let name = String::from_utf16_lossy(&p.szExeFile);
            if p.th32ParentProcessID == parent
                && name.trim_end_matches('\0').eq_ignore_ascii_case("ping.exe")
            {
                found.push(p.th32ProcessID);
            }
            true
        })
        .unwrap();
        found
    }

    #[test]
    fn a_program_started_in_the_job_runs_at_full_speed() {
        // A Windows that can't report a process's throttling can't show the opt-out.
        if matches!(crate::power::throttling_pid(std::process::id()), Ok(None)) {
            return;
        }
        // The second ping starts about a second in, well after the watch has begun.
        let mut shell = Command::new("cmd")
            .args(["/c", "ping -n 2 127.0.0.1 >nul & ping -n 30 127.0.0.1 >nul"])
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let shell_pid = shell.id();
        let watch = Watch::start(shell.as_raw_handle(), shell_pid, Box::new(|_| {})).unwrap();
        let full_speed = (PROCESS_POWER_THROTTLING_EXECUTION_SPEED, 0);
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut seen = false;
        while !seen && Instant::now() < deadline {
            sleep(Duration::from_millis(100));
            seen = pings_of(shell_pid).into_iter().any(|ping| {
                matches!(crate::power::throttling_pid(ping), Ok(Some(state)) if state == full_speed)
            });
        }
        let _ = Command::new("taskkill")
            .args(["/T", "/F", "/PID", &shell_pid.to_string()])
            .output();
        let _ = shell.wait();
        drop(watch);
        assert!(seen, "no ping started in the job ran at full speed");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_direct_children_of_the_shell_count() {
        assert!(!busy_from(10, &[]));
        assert!(!busy_from(10, &[(10, 1)]), "the shell alone");
        assert!(busy_from(10, &[(10, 1), (11, 10)]));
        assert!(
            !busy_from(10, &[(10, 1), (12, 11)]),
            "a grandchild whose parent is gone"
        );
    }

    #[test]
    fn a_change_is_reported_once_it_has_held_for_the_hold() {
        let t0 = Instant::now();
        let mut d = Debounce::new();
        assert_eq!(d.see(true, t0), None);
        assert_eq!(d.deadline(), Some(t0 + HOLD));
        assert_eq!(d.see(true, t0 + Duration::from_millis(500)), None);
        assert_eq!(d.see(true, t0 + HOLD), Some(true));
        assert!(d.reported());
        assert_eq!(d.deadline(), None);
    }

    #[test]
    fn a_blip_shorter_than_the_hold_is_never_reported() {
        let t0 = Instant::now();
        let mut d = Debounce::new();
        assert_eq!(d.see(true, t0), None);
        assert_eq!(d.see(false, t0 + Duration::from_millis(300)), None);
        assert_eq!(d.deadline(), None);
        assert_eq!(d.see(false, t0 + Duration::from_secs(2)), None);
        assert!(!d.reported());
    }

    #[test]
    fn going_back_restarts_the_hold() {
        let t0 = Instant::now();
        let ms = Duration::from_millis;
        let mut d = Debounce::new();
        d.see(true, t0);
        assert_eq!(d.see(true, t0 + HOLD), Some(true));
        assert_eq!(d.see(false, t0 + ms(1100)), None);
        assert_eq!(d.see(true, t0 + ms(1500)), None, "back: nothing pending");
        assert_eq!(d.see(false, t0 + ms(1800)), None);
        assert_eq!(d.see(false, t0 + ms(2700)), None, "held 0.9 s");
        assert_eq!(d.see(false, t0 + ms(2800)), Some(false));
    }
}
