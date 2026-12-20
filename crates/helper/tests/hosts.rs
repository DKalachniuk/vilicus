#![cfg(windows)]
//! The background part's side of the host channel: the registry (`Hosts`) that serves the pipe
//! and launches hosts, and its links (`HostLink`). Sessions run in in-process hosts
//! (`host::run` on a thread, as `HostLauncher::InProcess` starts them); the edge cases use fake
//! hosts built from `channel::connect`. Every test ends the sessions it started, also when an
//! assertion fails (see `TestHosts`' drop).

#[allow(dead_code)] // each test file uses only part of it
mod common;

use std::{
    fs,
    path::Path,
    sync::Arc,
    time::{Duration, Instant as StdInstant},
};

use common::{TIMEOUT, all_rows, exits_within, screen_rows};
use serde::Serialize;
use tokio::{
    io::WriteHalf,
    net::windows::named_pipe::NamedPipeClient,
    sync::{
        broadcast::{self, error::RecvError},
        mpsc, watch,
    },
    task::JoinHandle,
    time::{Instant, sleep, timeout, timeout_at},
};
use vilicus_helper::{
    channel::{self, CHANNEL_VERSION, CtlMsg, HostInfo, HostMsg, StartSpec},
    hosts::{HostLauncher, Hosts, HostsConfig},
    link::HostLink,
    session::{Attachment, StreamItem},
    shell::default_shell,
};
use vilicus_protocol::{HISTORY_LINES, SessionStatus, Uuid};
use vilicus_term::Screen;

/// A registry under test, and its `on_change` calls counted. Dropping it ends every session it
/// has (once the hosts that hold markers are back), also when an assertion failed.
struct TestHosts {
    hosts: Arc<Hosts>,
    changes: watch::Receiver<u64>,
    /// Set once the test shut it down on purpose: its sessions belong to the next registry.
    shut_down: bool,
}

impl TestHosts {
    fn start(cfg: HostsConfig) -> TestHosts {
        let (tx, changes) = watch::channel(0u64);
        let on_change = Arc::new(move || tx.send_modify(|n| *n += 1));
        TestHosts {
            hosts: Hosts::start(cfg, on_change).expect("the registry starts"),
            changes,
            shut_down: false,
        }
    }

    /// Stops serving and leaves the sessions running, for the next registry.
    fn shut_down(mut self) {
        self.hosts.shutdown();
        self.shut_down = true;
    }

    /// Whether `pred` holds for the listed sessions within `within`; checked again after every
    /// `on_change`.
    async fn until(&mut self, within: Duration, pred: impl Fn(&[Arc<HostLink>]) -> bool) -> bool {
        let deadline = Instant::now() + within;
        loop {
            // Seen before the check, so a change during it wakes the wait below.
            self.changes.borrow_and_update();
            if pred(&self.hosts.all()) {
                return true;
            }
            if !matches!(
                timeout_at(deadline, self.changes.changed()).await,
                Ok(Ok(()))
            ) {
                return false;
            }
        }
    }

    /// How many times `on_change` was called so far.
    fn changed(&self) -> u64 {
        *self.changes.borrow()
    }
}

impl Drop for TestHosts {
    fn drop(&mut self) {
        if self.shut_down {
            return;
        }
        // Hosts of an earlier registry of the test may still be on their way back.
        self.hosts.wait_for_markers(Duration::from_secs(5));
        self.hosts.close_all();
        self.hosts.shutdown();
    }
}

fn config(tag: &str) -> HostsConfig {
    HostsConfig {
        pipe: channel::scratch_pipe_name(tag),
        markers: None,
        launcher: HostLauncher::InProcess,
    }
}

fn spec(command: &str) -> StartSpec {
    StartSpec {
        shell: default_shell(),
        command: command.into(),
        cwd: None,
        cols: 100,
        rows: 30,
        env: vec![],
        project: None,
        task: None,
    }
}

/// True when a row of `screen` reads exactly `line`, so a typed command's echo doesn't count.
fn shows_line(screen: &Screen, line: &str) -> bool {
    screen_rows(screen).iter().any(|row| row == line)
}

/// A viewer's replay of an attachment: its snapshot, then its stream.
struct Viewer {
    screen: Screen,
    rx: broadcast::Receiver<StreamItem>,
}

impl Viewer {
    fn new(a: Option<Attachment>) -> Viewer {
        let a = a.expect("the host answers with a snapshot");
        Viewer {
            screen: Screen::from_snapshot(a.cols, a.rows, HISTORY_LINES, &a.snapshot),
            rx: a.rx,
        }
    }

    fn apply(&mut self, item: StreamItem) {
        match item {
            StreamItem::Output(data) => {
                self.screen.process(&data);
            }
            StreamItem::Resized { cols, rows } => self.screen.resize(cols, rows),
        }
    }

    /// Replays the stream until `pred` holds for the screen; false on a timeout or the end of
    /// the stream.
    async fn until(&mut self, pred: impl Fn(&Screen) -> bool) -> bool {
        let deadline = Instant::now() + TIMEOUT;
        while !pred(&self.screen) {
            match timeout_at(deadline, self.rx.recv()).await {
                Err(_) | Ok(Err(RecvError::Closed)) => return false,
                Ok(Ok(item)) => self.apply(item),
                Ok(Err(RecvError::Lagged(n))) => panic!("viewer lagged by {n} items"),
            }
        }
        true
    }

    async fn until_line(&mut self, line: &str) -> bool {
        self.until(|screen| shows_line(screen, line)).await
    }

    /// Whether the stream ends within `TIMEOUT` (what is left in it is replayed first).
    async fn ends(&mut self) -> bool {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            match timeout_at(deadline, self.rx.recv()).await {
                Ok(Err(RecvError::Closed)) => return true,
                Ok(Ok(item)) => self.apply(item),
                Ok(Err(RecvError::Lagged(_))) => {}
                Err(_) => return false,
            }
        }
    }

    /// The number a row `<prefix><n>` shows, once the stream shows one.
    async fn number_after(&mut self, prefix: &str) -> u32 {
        let found = |screen: &Screen| {
            screen_rows(screen)
                .iter()
                .find_map(|row| row.strip_prefix(prefix)?.parse().ok())
        };
        assert!(
            self.until(|screen| found(screen).is_some()).await,
            "no {prefix}<n>: {:?}",
            screen_rows(&self.screen)
        );
        found(&self.screen).unwrap()
    }
}

/// A fake session host: the client end of the pipe. A reader task owns the read half and only
/// ever runs `read_frame` to completion: frames are not cancel-safe.
struct FakeHost {
    write: WriteHalf<NamedPipeClient>,
    rx: mpsc::UnboundedReceiver<CtlMsg>,
    reader: JoinHandle<()>,
}

impl FakeHost {
    /// Connects to `pipe` once it is served and says hello as host `id`.
    async fn hello(pipe: &str, id: Uuid, session: Option<HostInfo>) -> FakeHost {
        let deadline = Instant::now() + TIMEOUT;
        let client = loop {
            match channel::connect(pipe).await {
                Ok(client) => break client,
                // Not served yet: the registry makes its first instance on its own thread.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound && Instant::now() < deadline => {
                    sleep(Duration::from_millis(20)).await
                }
                Err(e) => panic!("can't connect to {pipe}: {e}"),
            }
        };
        let (mut read, write) = tokio::io::split(client);
        let (tx, rx) = mpsc::unbounded_channel();
        let reader = tokio::spawn(async move {
            while let Ok(Some(msg)) = channel::read_frame::<_, CtlMsg>(&mut read).await {
                if tx.send(msg).is_err() {
                    break;
                }
            }
        });
        let mut host = FakeHost { write, rx, reader };
        host.send(&HostMsg::Hello {
            version: CHANNEL_VERSION,
            features: vec![],
            id,
            pid: std::process::id(),
            session,
        })
        .await;
        host
    }

    async fn send(&mut self, msg: &impl Serialize) {
        channel::write_frame(&mut self.write, msg)
            .await
            .expect("the registry reads");
    }

    /// The next message; `None` once the connection ended, or after `TIMEOUT`.
    async fn next(&mut self) -> Option<CtlMsg> {
        timeout(TIMEOUT, self.rx.recv()).await.ok().flatten()
    }
}

impl Drop for FakeHost {
    fn drop(&mut self) {
        // The read half lives in the reader: the pipe closes only once it is gone too.
        self.reader.abort();
    }
}

fn host_info(title: &str) -> HostInfo {
    HostInfo {
        busy: None,
        command: "fake".into(),
        cwd: r"C:\".into(),
        started_at: 1,
        title: title.into(),
        cols: 80,
        rows: 24,
        status: SessionStatus::Running,
        project: None,
        task: None,
    }
}

fn is_welcome(msg: &Option<CtlMsg>) -> bool {
    matches!(msg, Some(CtlMsg::Welcome { version, .. }) if *version == CHANNEL_VERSION)
}

/// Waits until `dir` has no files left.
async fn empties(dir: &Path) {
    let deadline = Instant::now() + TIMEOUT;
    while fs::read_dir(dir).is_ok_and(|mut entries| entries.next().is_some()) {
        assert!(
            Instant::now() < deadline,
            "{} still has files",
            dir.display()
        );
        sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_spawned_session_reports_its_info_and_streams_output() {
    let t = TestHosts::start(config("streams"));
    let command = "Write-Output ('spawned-'+'ok')";
    let link = t
        .hosts
        .spawn(Uuid::new_v4(), spec(command))
        .expect("the session starts");
    let info = link.info();
    assert_eq!(info.id, link.id());
    assert_eq!(info.command, command);
    assert!(!info.cwd.is_empty(), "the user's home");
    assert_eq!(info.status, SessionStatus::Running);
    assert_eq!(link.status(), SessionStatus::Running);
    assert_eq!((info.cols, info.rows), (100, 30));
    assert!(Arc::ptr_eq(&t.hosts.get(link.id()).unwrap(), &link));
    assert_eq!(t.hosts.all().len(), 1);

    let mut viewer = Viewer::new(link.attach(100, 30));
    assert!(viewer.until_line("spawned-ok").await);
    link.write(b"echo linked\r".to_vec());
    assert!(viewer.until_line("linked").await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attach_resizes_only_when_nobody_watches() {
    let t = TestHosts::start(config("resizes"));
    let s = t
        .hosts
        .spawn(Uuid::new_v4(), spec(""))
        .expect("the session starts");
    let a = s.attach(100, 30).expect("a snapshot");
    let b = s.attach(80, 24).expect("a snapshot");
    assert_eq!((s.info().cols, s.info().rows), (100, 30));
    assert_eq!((b.cols, b.rows), (100, 30));
    // With every viewer gone, the next one sets the size again.
    drop((a, b));
    let c = s.attach(80, 24);
    assert_eq!((s.info().cols, s.info().rows), (80, 24));
    let mut c = Viewer::new(c);
    assert_eq!(c.screen.size(), (80, 24));
    // The shell still works at the new size.
    s.write(b"echo resized-ok\r".to_vec());
    assert!(c.until_line("resized-ok").await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_viewer_attached_mid_output_matches_one_attached_before() {
    let t = TestHosts::start(config("mid-output"));
    let s = t
        .hosts
        .spawn(Uuid::new_v4(), spec(""))
        .expect("the session starts");
    let mut first = Viewer::new(s.attach(100, 30));
    // Output in steps, so that the second viewer attaches while it is still coming.
    s.write(
        b"1..3000 | % { $_; if ($_ % 300 -eq 0) { Start-Sleep -Milliseconds 50 } }; 'mid-done'\r"
            .to_vec(),
    );
    assert!(first.until_line("300").await);
    let mut second = Viewer::new(s.attach(100, 30));
    // Both stop at the first item that shows the prompt after `mid-done`: the same item for
    // both, if the second's snapshot continues exactly where its stream starts.
    let finished = |screen: &Screen| {
        let rows = screen_rows(screen);
        rows.iter()
            .position(|row| row == "mid-done")
            .is_some_and(|at| rows[at + 1..].iter().any(|row| row.starts_with("PS ")))
    };
    let (a, b) = tokio::join!(first.until(finished), second.until(finished));
    assert!(a && b);
    assert!(all_rows(&first.screen).len() > 3000, "history was kept");
    assert_eq!(all_rows(&second.screen), all_rows(&first.screen));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_start_is_an_error_with_the_reason() {
    let temp = tempfile::tempdir().unwrap();
    let t = TestHosts::start(config("start-fails"));
    let missing = temp.path().join("missing");
    let e = t
        .hosts
        .spawn(
            Uuid::new_v4(),
            StartSpec {
                cwd: Some(missing.to_string_lossy().into_owned()),
                ..spec("Write-Output never")
            },
        )
        .err()
        .expect("the start fails");
    assert!(e.to_string().contains("folder not found"), "{e}");
    assert!(t.hosts.all().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_host_that_cannot_run_fails_its_spawn_at_once() {
    let temp = tempfile::tempdir().unwrap();
    // A file where the markers' folder should be: the host can't hold its marker.
    let markers = temp.path().join("not-a-folder");
    fs::write(&markers, b"").unwrap();
    let t = TestHosts::start(HostsConfig {
        markers: Some(markers),
        ..config("cannot-run")
    });
    let begun = StdInstant::now();
    let e = t
        .hosts
        .spawn(Uuid::new_v4(), spec("Write-Output never"))
        .err()
        .expect("the spawn fails");
    assert!(e.to_string().contains("not-a-folder"), "{e}");
    assert!(
        begun.elapsed() < Duration::from_secs(10),
        "took {:?}",
        begun.elapsed()
    );
    assert!(t.hosts.all().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_survives_its_registry_and_keeps_labels_and_screen() {
    let temp = tempfile::tempdir().unwrap();
    let cfg = HostsConfig {
        markers: Some(temp.path().join("hosts")),
        ..config("survives")
    };
    let first = TestHosts::start(cfg.clone());
    let link = first
        .hosts
        .spawn(
            Uuid::new_v4(),
            StartSpec {
                project: Some("P".into()),
                task: Some("T".into()),
                ..spec("Write-Output kept")
            },
        )
        .expect("the session starts");
    let started = link.info();
    assert_eq!(link.labels(), (Some("P".into()), Some("T".into())));
    let mut viewer = Viewer::new(link.attach(100, 30));
    assert!(viewer.until_line("kept").await);
    link.set_labels(Some("P2".into()), Some("T2".into()));
    assert_eq!(link.labels(), (Some("P2".into()), Some("T2".into())));
    drop(link);
    first.shut_down();
    // The next background part, on the same pipe and markers. Started before any assertion,
    // so its drop ends the session whatever fails.
    let second = TestHosts::start(cfg);
    assert!(
        viewer.ends().await,
        "the viewer's stream ends with the registry"
    );
    assert_eq!(
        second.hosts.wait_for_markers(Duration::from_secs(5)),
        (1, 1)
    );
    let link = second.hosts.get(started.id).expect("the session is back");
    let info = link.info();
    assert_eq!(info.command, started.command);
    assert_eq!(info.cwd, started.cwd);
    assert_eq!(info.started_at, started.started_at);
    assert_eq!(info.status, SessionStatus::Running);
    assert_eq!(
        (info.project.as_deref(), info.task.as_deref()),
        (Some("P2"), Some("T2"))
    );
    let viewer = Viewer::new(link.attach(100, 30));
    assert!(
        shows_line(&viewer.screen, "kept"),
        "{:?}",
        screen_rows(&viewer.screen)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_frees_the_pipe_name_at_once() {
    let cfg = config("frees-name");
    let pipe = cfg.pipe.clone();
    let t = TestHosts::start(cfg);
    // A connection with its read in flight, and the next instance waiting for a host.
    let mut host = FakeHost::hello(&pipe, Uuid::new_v4(), Some(host_info("t"))).await;
    assert!(is_welcome(&host.next().await));
    t.shut_down();
    // Before the host even noticed: its end of the connection is still open.
    let _next = channel::create_server(&pipe, true).expect("nothing serves the name any more");
    assert_eq!(host.next().await, None, "the connection is closed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_host_that_goes_away_takes_its_session_out_of_the_list() {
    let cfg = config("goes-away");
    let pipe = cfg.pipe.clone();
    let mut t = TestHosts::start(cfg);
    let id = Uuid::new_v4();
    let mut host = FakeHost::hello(&pipe, id, Some(host_info("t"))).await;
    assert!(is_welcome(&host.next().await));
    assert!(
        t.until(TIMEOUT, |all| all.iter().any(|l| l.id() == id))
            .await
    );
    let link = t.hosts.get(id).unwrap();
    assert_eq!(link.info().command, "fake");

    // A viewer, answered by the fake host.
    let viewer = {
        let link = link.clone();
        tokio::task::spawn_blocking(move || link.attach(80, 24))
    };
    // A resize may come first: nobody else watches.
    let request = loop {
        match host.next().await {
            Some(CtlMsg::Snapshot { request }) => break request,
            Some(CtlMsg::Resize { .. }) => {}
            other => panic!("expected a snapshot request, got {other:?}"),
        }
    };
    host.send(&HostMsg::Snapshot {
        request,
        cols: 80,
        rows: 24,
        data: b"before".to_vec(),
    })
    .await;
    let mut viewer = Viewer::new(viewer.await.unwrap());
    assert!(viewer.until_line("before").await);

    let changed = t.changed();
    drop(host);
    assert!(
        t.until(Duration::from_secs(2), |all| all.is_empty()).await,
        "the session is still listed"
    );
    assert!(t.changed() > changed, "on_change is called");
    assert!(viewer.ends().await, "the viewer's stream ends");
    assert!(link.attach(80, 24).is_none(), "nothing to attach to");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_host_with_the_same_id_is_refused() {
    let cfg = config("same-id");
    let pipe = cfg.pipe.clone();
    let mut t = TestHosts::start(cfg);
    let id = Uuid::new_v4();
    let mut first = FakeHost::hello(&pipe, id, Some(host_info("first"))).await;
    assert!(is_welcome(&first.next().await));
    let mut second = FakeHost::hello(&pipe, id, Some(host_info("second"))).await;
    assert!(matches!(second.next().await, Some(CtlMsg::Refused { .. })));
    assert_eq!(second.next().await, None, "the refused host is dropped");
    assert!(t.until(TIMEOUT, |all| all.len() == 1).await);
    assert_eq!(t.hosts.get(id).unwrap().info().title, "first");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unannounced_new_host_is_refused() {
    let cfg = config("unannounced");
    let pipe = cfg.pipe.clone();
    let t = TestHosts::start(cfg);
    let mut host = FakeHost::hello(&pipe, Uuid::new_v4(), None).await;
    assert!(matches!(host.next().await, Some(CtlMsg::Refused { .. })));
    assert_eq!(host.next().await, None, "the refused host is dropped");
    assert!(t.hosts.all().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn busy_from_the_host_reaches_the_session() {
    let cfg = config("busy");
    let pipe = cfg.pipe.clone();
    let mut t = TestHosts::start(cfg);
    let id = Uuid::new_v4();
    let mut info = host_info("before");
    info.busy = Some(true);
    let mut host = FakeHost::hello(&pipe, id, Some(info)).await;
    assert!(is_welcome(&host.next().await));
    for busy in [true, false] {
        if !busy {
            host.send(&HostMsg::Busy { busy }).await;
        }
        assert!(
            t.until(TIMEOUT, |all| all
                .iter()
                .any(|l| l.id() == id && l.info().busy == Some(busy)))
                .await
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn messages_of_unknown_type_are_ignored() {
    let cfg = config("unknown");
    let pipe = cfg.pipe.clone();
    let mut t = TestHosts::start(cfg);
    let id = Uuid::new_v4();
    let mut host = FakeHost::hello(&pipe, id, Some(host_info("before"))).await;
    assert!(is_welcome(&host.next().await));
    host.send(&serde_json::json!({ "type": "from_the_future", "x": 1 }))
        .await;
    host.send(&HostMsg::Title { title: "t".into() }).await;
    assert!(
        t.until(TIMEOUT, |all| all
            .iter()
            .any(|l| l.id() == id && l.info().title == "t"))
            .await
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn close_all_ends_every_session_and_its_host() {
    let temp = tempfile::tempdir().unwrap();
    let markers = temp.path().join("hosts");
    let t = TestHosts::start(HostsConfig {
        markers: Some(markers.clone()),
        ..config("close-all")
    });
    let mut pids = Vec::new();
    for _ in 0..2 {
        let link = t
            .hosts
            .spawn(Uuid::new_v4(), spec("Write-Output \"shell-pid=$PID\""))
            .expect("the session starts");
        pids.push(
            Viewer::new(link.attach(100, 30))
                .number_after("shell-pid=")
                .await,
        );
    }
    assert_eq!(
        fs::read_dir(&markers).unwrap().count(),
        2,
        "a marker per host"
    );
    assert_eq!(t.hosts.close_all(), 2);
    assert!(t.hosts.all().is_empty());
    for pid in pids {
        assert!(exits_within(pid, TIMEOUT), "the shell {pid} still runs");
    }
    // A host removes its marker as it ends.
    empties(&markers).await;
    assert_eq!(t.hosts.close_all(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_exited_session_stays_listed_until_closed() {
    let mut t = TestHosts::start(config("exited"));
    let link = t
        .hosts
        .spawn(Uuid::new_v4(), spec("exit 3"))
        .expect("the session starts");
    let id = link.id();
    assert!(
        t.until(Duration::from_secs(10), |all| all.iter().any(|l| l.id()
            == id
            && l.status() == SessionStatus::Exited { code: 3 }))
            .await
    );
    assert_eq!(link.info().status, SessionStatus::Exited { code: 3 });
    assert_eq!(t.hosts.all().len(), 1);
    assert!(t.hosts.close(id));
    assert!(t.hosts.all().is_empty());
    assert!(t.hosts.get(id).is_none());
    assert!(!t.hosts.close(id), "closed already");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wait_for_markers_is_immediate_without_live_markers() {
    let temp = tempfile::tempdir().unwrap();
    let markers = temp.path().join("hosts");
    fs::create_dir(&markers).unwrap();
    let stale = markers.join(Uuid::new_v4().to_string());
    fs::write(&stale, b"").unwrap();
    let t = TestHosts::start(HostsConfig {
        markers: Some(markers),
        ..config("no-markers")
    });
    let begun = StdInstant::now();
    assert_eq!(t.hosts.wait_for_markers(TIMEOUT), (0, 0));
    assert!(
        begun.elapsed() < Duration::from_secs(5),
        "waited {:?}",
        begun.elapsed()
    );
    assert!(
        !stale.exists(),
        "the marker of a host that is gone is removed"
    );

    let without = TestHosts::start(config("no-markers-at-all"));
    assert_eq!(without.hosts.wait_for_markers(TIMEOUT), (0, 0));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_a_way_to_start_hosts_every_spawn_fails_with_the_reason() {
    let t = TestHosts::start(HostsConfig {
        launcher: HostLauncher::Unavailable("can't find this executable (gone)".into()),
        ..config("unavailable")
    });
    let Err(e) = t.hosts.spawn(Uuid::new_v4(), spec("Write-Output never")) else {
        panic!("the spawn succeeded");
    };
    assert_eq!(
        format!("{e:#}"),
        "can't start a session host: can't find this executable (gone)"
    );
    assert!(t.hosts.all().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_host_process_that_fails_to_start_fails_the_spawn_at_once() {
    // `whoami spawn-host …` exits with an error, as a `spawn-host` that can't start its host
    // would.
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    let t = TestHosts::start(HostsConfig {
        launcher: HostLauncher::Process {
            exe: Path::new(&root).join(r"System32\whoami.exe"),
        },
        ..config("spawn-host-fails")
    });
    let begun = StdInstant::now();
    let Err(e) = t.hosts.spawn(Uuid::new_v4(), spec("Write-Output never")) else {
        panic!("the spawn succeeded");
    };
    assert!(
        format!("{e:#}").starts_with("starting the session host: spawn-host failed"),
        "{e:#}"
    );
    assert!(
        begun.elapsed() < Duration::from_secs(10),
        "{:?}",
        begun.elapsed()
    );
    assert!(t.hosts.all().is_empty());
}
