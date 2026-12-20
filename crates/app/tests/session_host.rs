#![cfg(windows)]
//! Sessions in real `vilicus.exe session-host` processes, started the way the background part
//! starts them (`spawn-host`, which starts `session-host` and exits). Neither the window nor the
//! background part is started: only hubs of this test, on a scratch pipe, with the markers and
//! `LOCALAPPDATA`/`APPDATA` in temp folders. Every session is ended, and every process the test
//! started is stopped, also when an assertion fails (see `Cleanup` and `Started`).

use std::{
    io::{BufRead, BufReader, Read},
    os::windows::{
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, mpsc},
    thread,
    time::{Duration, Instant},
};

use tokio::{
    sync::{
        Mutex, MutexGuard,
        broadcast::{self, error::RecvError},
    },
    time::timeout_at,
};
use vilicus_helper::{
    Hub, HubConfig, channel,
    hosts::{HostLauncher, HostsConfig},
    hub::SpawnRequest,
    session::StreamItem,
    shell::default_shell,
};
use vilicus_protocol::{HISTORY_LINES, Uuid};
use vilicus_term::Screen;

const TIMEOUT: Duration = Duration::from_secs(30);
/// The exe under test: its hosts are `<this> session-host`.
const EXE: &str = env!("CARGO_BIN_EXE_vilicus");

/// A process this test started (directly or through a host), held by a handle so that its pid
/// can't be reused while the test watches it.
struct Started {
    pid: u32,
    handle: OwnedHandle,
}

impl Started {
    fn open(pid: u32) -> Started {
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
        };
        // SAFETY: plain call; a null handle is checked below.
        let raw = unsafe { OpenProcess(PROCESS_SYNCHRONIZE | PROCESS_TERMINATE, 0, pid) };
        assert!(!raw.is_null(), "process {pid} is gone already");
        Started {
            pid,
            // SAFETY: a process handle of ours, owned from here on.
            handle: unsafe { OwnedHandle::from_raw_handle(raw) },
        }
    }

    fn exits_within(&self, timeout: Duration) -> bool {
        use windows_sys::Win32::{
            Foundation::WAIT_OBJECT_0, System::Threading::WaitForSingleObject,
        };
        // SAFETY: a live process handle of ours.
        let woke =
            unsafe { WaitForSingleObject(self.handle.as_raw_handle(), timeout.as_millis() as u32) };
        woke == WAIT_OBJECT_0
    }

    fn is_running(&self) -> bool {
        !self.exits_within(Duration::ZERO)
    }

    /// The last resort, for a process the test started that is still there.
    fn terminate(&self) {
        use windows_sys::Win32::System::Threading::TerminateProcess;
        // SAFETY: a live process handle of ours.
        unsafe { TerminateProcess(self.handle.as_raw_handle(), 1) };
        self.exits_within(Duration::from_secs(5));
    }
}

/// Ends every session of the test's hosts config when dropped (through the current hub, or a new
/// one that collects the hosts first), then stops every process the test registered that still
/// runs. Runs also when an assertion fails.
struct Cleanup {
    hosts: HostsConfig,
    hub: Option<Arc<Hub>>,
    processes: Vec<Started>,
}

impl Cleanup {
    fn new(hosts: HostsConfig) -> Cleanup {
        Cleanup {
            hosts,
            hub: None,
            processes: Vec::new(),
        }
    }

    fn config(&self) -> HubConfig {
        HubConfig {
            token: "test-token-0123456789abcdef".into(),
            hostname: "test-host".into(),
            shell: default_shell(),
            hosts: self.hosts.clone(),
            ..Default::default()
        }
    }

    /// A new hub, the one the cleanup ends the sessions through.
    fn start(&mut self) -> Arc<Hub> {
        let hub = Hub::new(self.config());
        self.hub = Some(hub.clone());
        hub
    }

    /// Stops the current hub the way a background part stops: its sessions keep running.
    fn stop(&mut self) {
        let hub = self.hub.take().expect("a hub runs");
        hub.shutdown();
    }

    /// Checks `pid` at the end of the test, and stops it if it still runs then.
    fn watch(&mut self, pid: u32) {
        self.processes.push(Started::open(pid));
    }
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        let hub = self.hub.take().unwrap_or_else(|| Hub::new(self.config()));
        // A host of a stopped hub may still be on its way back.
        hub.wait_for_hosts(Duration::from_secs(5));
        hub.end_all();
        hub.shutdown();
        for process in &self.processes {
            if !process.exits_within(Duration::from_secs(5)) {
                eprintln!("process {} was still running; terminating it", process.pid);
                process.terminate();
            }
        }
    }
}

/// `f` on the blocking pool (hub calls wait on hosts).
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    tokio::task::spawn_blocking(f).await.unwrap()
}

/// A viewer's replay of an attachment: its snapshot, then its stream.
struct Viewer {
    screen: Screen,
    rx: broadcast::Receiver<StreamItem>,
}

impl Viewer {
    async fn attach(hub: &Arc<Hub>, id: Uuid) -> Viewer {
        let hub = hub.clone();
        let (_, a) = blocking(move || hub.attach(id, 100, 30))
            .await
            .expect("the host answers with a snapshot");
        Viewer {
            screen: Screen::from_snapshot(a.cols, a.rows, HISTORY_LINES, &a.snapshot),
            rx: a.rx,
        }
    }

    fn rows(&self) -> Vec<String> {
        (self.screen.vt().contents().lines())
            .map(|row| row.trim().to_owned())
            .collect()
    }

    /// Replays the stream until a row satisfies `pred`; that row, or `None` on a timeout or
    /// the end of the stream.
    async fn row(&mut self, pred: impl Fn(&str) -> bool) -> Option<String> {
        let deadline = tokio::time::Instant::now() + TIMEOUT;
        loop {
            if let Some(row) = self.rows().into_iter().find(|row| pred(row)) {
                return Some(row);
            }
            match timeout_at(deadline, self.rx.recv()).await {
                Err(_) | Ok(Err(RecvError::Closed)) => return None,
                Ok(Ok(StreamItem::Output(data))) => {
                    self.screen.process(&data);
                }
                Ok(Ok(StreamItem::Resized { cols, rows })) => self.screen.resize(cols, rows),
                Ok(Err(RecvError::Lagged(n))) => panic!("viewer lagged by {n} items"),
            }
        }
    }
}

/// Every process: (pid, parent pid, exe file name).
fn processes() -> Vec<(u32, u32, String)> {
    use windows_sys::Win32::{
        Foundation::{CloseHandle, INVALID_HANDLE_VALUE},
        System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
            TH32CS_SNAPPROCESS,
        },
    };
    let mut all = Vec::new();
    // SAFETY: a snapshot handle of ours, walked with a correctly sized entry, then closed.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        assert_ne!(snapshot, INVALID_HANDLE_VALUE, "no process snapshot");
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut more = Process32FirstW(snapshot, &mut entry) != 0;
        while more {
            let len = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(0);
            let exe = String::from_utf16_lossy(&entry.szExeFile[..len]);
            all.push((entry.th32ProcessID, entry.th32ParentProcessID, exe));
            more = Process32NextW(snapshot, &mut entry) != 0;
        }
        CloseHandle(snapshot);
    }
    all
}

/// The `vilicus.exe` among the nearest ancestors of process `pid`: the session host its shell
/// runs in.
fn host_of(pid: u32) -> Option<u32> {
    let all = processes();
    let entry = |pid: u32| all.iter().find(|p| p.0 == pid);
    let mut pid = pid;
    for _ in 0..3 {
        let parent = entry(pid)?.1;
        if entry(parent)?.2.eq_ignore_ascii_case("vilicus.exe") {
            return Some(parent);
        }
        pid = parent;
    }
    None
}

/// The files in `dir` (none when it doesn't exist).
fn files_in(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir).map_or_else(
        |_| Vec::new(),
        |entries| entries.flatten().map(|e| e.path()).collect(),
    )
}

/// Held by each test that changes this process's environment.
static PROFILE: Mutex<()> = Mutex::const_new(());

/// A temp folder that `LOCALAPPDATA` and `APPDATA` of this process (and every process it
/// starts) point at while the guard is held, so a process that wrongly wrote `helper.log` would
/// write it there.
async fn redirect_profile() -> (MutexGuard<'static, ()>, tempfile::TempDir) {
    let guard = PROFILE.lock().await;
    let dir = tempfile::tempdir().unwrap();
    // SAFETY: Windows' environment block is synchronised; only the holder of `PROFILE` writes
    // these variables.
    unsafe {
        std::env::set_var("LOCALAPPDATA", dir.path());
        std::env::set_var("APPDATA", dir.path());
    }
    (guard, dir)
}

fn shell_pid_request() -> SpawnRequest {
    SpawnRequest {
        command: r#"Write-Output "shell-pid=$PID""#.into(),
        cols: 100,
        rows: 30,
        ..Default::default()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_in_a_real_host_process_survives_its_hub_and_ends_with_end_all() {
    let (_serial, profile) = redirect_profile().await;
    let markers = profile.path().join("markers");
    let mut cleanup = Cleanup::new(HostsConfig {
        pipe: channel::scratch_pipe_name("session-host"),
        markers: Some(markers.clone()),
        launcher: HostLauncher::Process {
            exe: PathBuf::from(EXE),
        },
    });

    let hub = cleanup.start();
    let started = {
        let hub = hub.clone();
        blocking(move || hub.spawn(shell_pid_request()))
            .await
            .expect("the session starts in a host process")
    };
    let mut viewer = Viewer::attach(&hub, started.id).await;
    let line = (viewer.row(|row| row.starts_with("shell-pid=")).await)
        .unwrap_or_else(|| panic!("no shell-pid line: {:?}", viewer.rows()));
    let shell_pid: u32 = line["shell-pid=".len()..].parse().unwrap();
    cleanup.watch(shell_pid);
    let host_pid = host_of(shell_pid).expect("the shell runs in a vilicus.exe process");
    cleanup.watch(host_pid);
    // Started by a `spawn-host` that is gone: no child of the hub's process.
    let parent = processes()
        .into_iter()
        .find(|p| p.0 == host_pid)
        .map(|p| p.1);
    assert_ne!(
        parent,
        Some(std::process::id()),
        "the host is the hub's child"
    );
    assert_eq!(
        files_in(&markers),
        vec![markers.join(started.id.to_string())],
        "the host holds its marker"
    );

    // The background part stops; the session stays with its host.
    cleanup.stop();
    drop(viewer);
    drop(hub);
    let hub = cleanup.start();
    let waited = {
        let hub = hub.clone();
        blocking(move || hub.wait_for_hosts(Duration::from_secs(5))).await
    };
    assert_eq!(waited, (1, 1), "the host comes back to the next hub");
    let listed = hub.list();
    assert_eq!(listed.len(), 1, "{listed:?}");
    assert_eq!(listed[0].id, started.id);
    assert_eq!(listed[0].command, started.command);
    assert_eq!(listed[0].started_at, started.started_at);
    let mut viewer = Viewer::attach(&hub, started.id).await;
    assert_eq!(
        viewer.row(|row| row == line).await.as_deref(),
        Some(line.as_str()),
        "the screen came back with its host: {:?}",
        viewer.rows()
    );

    let ended = {
        let hub = hub.clone();
        blocking(move || hub.end_all()).await
    };
    assert_eq!(ended, 1);
    for process in &cleanup.processes {
        assert!(
            process.exits_within(TIMEOUT),
            "process {} still runs after end_all",
            process.pid
        );
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while !files_in(&markers).is_empty() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(files_in(&markers), Vec::<PathBuf>::new(), "markers left");
    assert!(
        !profile.path().join("vilicus").join("helper.log").exists(),
        "a host or spawn-host wrote helper.log"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_host_that_ends_before_its_hello_fails_the_spawn_at_once() {
    let (_serial, profile) = redirect_profile().await;
    // A file where the markers folder should be: the host can't hold its marker and ends.
    let markers = profile.path().join("not-a-folder");
    std::fs::write(&markers, "").unwrap();
    let mut cleanup = Cleanup::new(HostsConfig {
        pipe: channel::scratch_pipe_name("early-exit"),
        markers: Some(markers),
        launcher: HostLauncher::Process {
            exe: PathBuf::from(EXE),
        },
    });
    let hub = cleanup.start();
    let asked = Instant::now();
    let e = blocking(move || hub.spawn(shell_pid_request()))
        .await
        .expect_err("the spawn fails");
    // Well before the spawn timeout (20 s) would say the host didn't answer.
    assert!(
        asked.elapsed() < Duration::from_secs(10),
        "{:?}",
        asked.elapsed()
    );
    assert!(
        format!("{e:#}").contains("the session host ended before it connected"),
        "{e:#}"
    );
}

#[test]
fn spawn_host_prints_the_host_pid_holds_the_host_until_released_and_keeps_no_pipe_open() {
    use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
    let profile = tempfile::tempdir().unwrap();
    let id = Uuid::new_v4().to_string();
    let pipe = channel::scratch_pipe_name("spawn-host");
    // Ends `spawn-host` (through its own handle) also when an assertion fails.
    struct Reap(std::process::Child);
    impl Drop for Reap {
        fn drop(&mut self) {
            if matches!(self.0.try_wait(), Ok(None)) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
    }
    // No background part serves `pipe`: the host keeps trying to connect until it is stopped.
    let mut spawner = Reap(
        Command::new(EXE)
            .args(["spawn-host", "--id", &id, "--pipe", &pipe])
            .env("LOCALAPPDATA", profile.path())
            .env("APPDATA", profile.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .unwrap(),
    );
    let release = spawner.0.stdin.take().unwrap();
    let mut out = BufReader::new(spawner.0.stdout.take().unwrap());
    let (lines, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut line = String::new();
        let _ = out.read_line(&mut line);
        let _ = lines.send(Some(line));
        // The rest, until the pipe closes.
        let _ = out.read_to_end(&mut Vec::new());
        let _ = lines.send(None);
    });

    let line = rx.recv_timeout(TIMEOUT).expect("spawn-host prints a line");
    let line = line.unwrap_or_default();
    let host_pid: u32 = (line.trim().strip_prefix("pid "))
        .and_then(|pid| pid.parse().ok())
        .unwrap_or_else(|| panic!("expected `pid <n>`, got {line:?}"));
    // Until its input closes, `spawn-host` keeps its handle to the host: the pid can't pass to
    // another process meanwhile.
    thread::sleep(Duration::from_millis(200));
    assert!(
        matches!(spawner.0.try_wait(), Ok(None)),
        "spawn-host let go of the host before its input closed"
    );
    // So this is the host `spawn-host` started, and the test may stop it from here on.
    let entry = processes().into_iter().find(|p| p.0 == host_pid);
    assert_eq!(
        entry.map(|(_, parent, exe)| (parent, exe)),
        Some((spawner.0.id(), "vilicus.exe".to_string())),
        "the host is this exe, started by spawn-host"
    );
    let host = Started::open(host_pid);
    struct Stop<'a>(&'a Started);
    impl Drop for Stop<'_> {
        fn drop(&mut self) {
            if self.0.is_running() {
                self.0.terminate();
            }
        }
    }
    let _stop = Stop(&host);

    drop(release);
    let closed = rx.recv_timeout(Duration::from_secs(10));
    assert!(
        matches!(closed, Ok(None)),
        "spawn-host's output must close when it exits, not stay open in the host"
    );
    assert!(spawner.0.wait().unwrap().success());
    assert!(host.is_running(), "the host runs on after spawn-host");
    host.terminate();
    assert!(!host.is_running());
    assert!(
        !profile.path().join("vilicus").join("helper.log").exists(),
        "spawn-host or its host wrote helper.log"
    );
}
