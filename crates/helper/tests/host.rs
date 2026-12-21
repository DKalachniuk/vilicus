#![cfg(windows)]
//! The session host's logic (`host::run`, on a thread of its own as in a host process) against
//! a fake background part: the server end of a scratch pipe. Every test ends its host and its
//! shell, also when an assertion fails (see `Test`'s drop).

#[allow(dead_code)] // each test file uses only part of it
mod common;

use std::{fs, io, path::Path, time::Duration};

use common::{TIMEOUT, all_rows, exits_within};
use serde::Serialize;
use tokio::{
    io::WriteHalf,
    net::windows::named_pipe::NamedPipeServer,
    sync::{
        mpsc,
        oneshot::{self, error::TryRecvError},
    },
    task::JoinHandle,
    time::{Instant, sleep, timeout, timeout_at},
};
use vilicus_helper::{
    channel::{self, CHANNEL_VERSION, CtlMsg, HostInfo, HostMsg, StartSpec},
    host::{self, HostArgs},
    shell::default_shell,
};
use vilicus_protocol::{HISTORY_LINES, SessionStatus, Uuid};
use vilicus_term::Screen;

/// The fake background part's end of one connection. A reader task owns the read half and
/// only ever runs `read_frame` to completion: frames are not cancel-safe.
struct Link {
    write: WriteHalf<NamedPipeServer>,
    rx: mpsc::UnboundedReceiver<HostMsg>,
    reader: JoinHandle<()>,
}

impl Link {
    /// Waits for a host to connect to `server`.
    async fn connected(server: NamedPipeServer) -> io::Result<Link> {
        server.connect().await?;
        let (mut read, write) = tokio::io::split(server);
        let (tx, rx) = mpsc::unbounded_channel();
        let reader = tokio::spawn(async move {
            while let Ok(Some(msg)) = channel::read_frame::<_, HostMsg>(&mut read).await {
                if tx.send(msg).is_err() {
                    break;
                }
            }
        });
        Ok(Link { write, rx, reader })
    }

    async fn try_send(&mut self, msg: &impl Serialize) -> io::Result<()> {
        channel::write_frame(&mut self.write, msg).await
    }

    async fn send(&mut self, msg: &impl Serialize) {
        self.try_send(msg).await.expect("the host reads");
    }

    /// The next message; `None` once the connection ended, or after `TIMEOUT`.
    async fn next(&mut self) -> Option<HostMsg> {
        timeout(TIMEOUT, self.rx.recv()).await.ok().flatten()
    }

    /// The first message matching `pred`, skipping others; panics on a timeout or the end.
    async fn until(&mut self, mut pred: impl FnMut(&HostMsg) -> bool) -> HostMsg {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            match timeout_at(deadline, self.rx.recv()).await {
                Ok(Some(msg)) if pred(&msg) => return msg,
                Ok(Some(_)) => {}
                other => panic!("no matching message: {other:?}"),
            }
        }
    }

    /// Replays output and resizes into `screen` until one of its rows satisfies `pred`.
    async fn replay_until(&mut self, screen: &mut Screen, mut pred: impl FnMut(&str) -> bool) {
        let deadline = Instant::now() + TIMEOUT;
        while !screen.vt().contents().lines().any(|row| pred(row.trim())) {
            match timeout_at(deadline, self.rx.recv()).await {
                Ok(Some(msg)) => apply(screen, &msg),
                other => panic!("{other:?}; screen: {}", screen.vt().contents()),
            }
        }
    }

    /// Ends the connection: the reader has stopped before both halves are gone.
    async fn close(mut self) {
        self.reader.abort();
        let _ = (&mut self.reader).await;
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        // The read half lives in the reader: the pipe closes only once it is gone too.
        self.reader.abort();
    }
}

/// One test's host and the pipe it connects to. Dropping it ends a host the test left
/// running (a failed assertion), and with it the host's shell.
struct Test {
    id: Uuid,
    pipe: String,
    /// The first pipe instance, made before the host starts so it connects at once.
    first: Option<NamedPipeServer>,
    done: oneshot::Receiver<Result<(), String>>,
    result: Option<Result<(), String>>,
}

impl Test {
    fn start(tag: &str) -> Test {
        Test::start_with(tag, |_| {})
    }

    fn start_with(tag: &str, edit: impl FnOnce(&mut HostArgs)) -> Test {
        let mut args = HostArgs {
            id: Uuid::new_v4(),
            pipe: channel::scratch_pipe_name(tag),
            markers: None,
            start_timeout: TIMEOUT,
        };
        edit(&mut args);
        let first = channel::create_server(&args.pipe, true).unwrap();
        let (id, pipe) = (args.id, args.pipe.clone());
        let (tx, done) = oneshot::channel();
        std::thread::spawn(move || {
            let _ = tx.send(host::run(args).map_err(|e| format!("{e:#}")));
        });
        Test {
            id,
            pipe,
            first: Some(first),
            done,
            result: None,
        }
    }

    /// The host's next connection: on the first instance, or on a new one (`first`, as a
    /// starting background part makes it) once that is used.
    async fn try_link(&mut self, first: bool) -> io::Result<Link> {
        let server = match self.first.take() {
            Some(server) => server,
            None => channel::create_server(&self.pipe, first)?,
        };
        Link::connected(server).await
    }

    async fn link(&mut self) -> Link {
        timeout(TIMEOUT, self.try_link(true))
            .await
            .expect("the host connects")
            .unwrap()
    }

    /// The host's next connection, its hello checked and welcomed; and the hello's session.
    async fn welcome(&mut self) -> (Link, Option<HostInfo>) {
        let mut link = self.link().await;
        let session = match link.next().await {
            Some(HostMsg::Hello {
                version,
                features,
                id,
                pid,
                session,
            }) => {
                assert_eq!(version, CHANNEL_VERSION);
                assert!(features.is_empty(), "{features:?}");
                assert_eq!(id, self.id);
                assert_eq!(pid, std::process::id());
                session
            }
            other => panic!("expected a hello, got {other:?}"),
        };
        link.send(&welcome()).await;
        (link, session)
    }

    fn has_ended(&mut self) -> bool {
        if self.result.is_none() {
            match self.done.try_recv() {
                Ok(result) => self.result = Some(result),
                Err(TryRecvError::Closed) => self.result = Some(Err("the host panicked".into())),
                Err(TryRecvError::Empty) => {}
            }
        }
        self.result.is_some()
    }

    /// What `host::run` returned; panics if it still runs after `within`.
    async fn ends_within(&mut self, within: Duration) -> Result<(), String> {
        if !self.has_ended() {
            let result = timeout(within, &mut self.done)
                .await
                .unwrap_or_else(|_| panic!("the host still runs after {within:?}"));
            self.result = Some(result.unwrap_or_else(|_| Err("the host panicked".into())));
        }
        self.result.clone().unwrap()
    }

    /// Ends the host through a new connection: the test's own links are gone by now (they
    /// were made after `self`), so the host comes back. Never panics: it runs in `drop`.
    async fn end_host(&mut self) {
        if self.has_ended() {
            return;
        }
        let Ok(Ok(mut link)) = timeout(Duration::from_secs(10), self.try_link(false)).await else {
            return;
        };
        // A welcome first, for a host that waits for one; a welcomed host ignores it.
        let _ = link.try_send(&welcome()).await;
        let _ = link.try_send(&CtlMsg::Close).await;
        let _ = timeout(Duration::from_secs(10), &mut self.done).await;
    }
}

impl Drop for Test {
    fn drop(&mut self) {
        if !self.has_ended() {
            // Tests run on the multi-threaded runtime, where this may block.
            tokio::task::block_in_place(|| {
                tokio::runtime::Handle::current().block_on(self.end_host())
            });
        }
    }
}

fn welcome() -> CtlMsg {
    CtlMsg::Welcome {
        version: CHANNEL_VERSION,
        features: vec![],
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

fn input(text: &str) -> CtlMsg {
    CtlMsg::Input {
        data: text.as_bytes().to_vec(),
    }
}

/// Sends `start` and returns the started session's info; panics if the start fails.
async fn start(link: &mut Link, spec: StartSpec) -> HostInfo {
    link.send(&CtlMsg::Start { spec }).await;
    match link
        .until(|m| matches!(m, HostMsg::Started { .. } | HostMsg::StartFailed { .. }))
        .await
    {
        HostMsg::Started { info } => info,
        other => panic!("the start failed: {other:?}"),
    }
}

/// Applies output and resizes to `screen`.
fn apply(screen: &mut Screen, msg: &HostMsg) {
    match msg {
        HostMsg::Output { data } => {
            screen.process(data);
        }
        HostMsg::Resized { cols, rows } => screen.resize(*cols, *rows),
        _ => {}
    }
}

/// True when a row of `screen` reads exactly `line`, so a typed command's echo doesn't count.
fn shows_line(screen: &Screen, line: &str) -> bool {
    screen.vt().contents().lines().any(|row| row.trim() == line)
}

/// Asks for snapshot `request` and rebuilds the screen from it.
async fn snapshot(link: &mut Link, request: u64) -> Screen {
    link.send(&CtlMsg::Snapshot { request }).await;
    match link
        .until(|m| matches!(m, HostMsg::Snapshot { request: r, .. } if *r == request))
        .await
    {
        HostMsg::Snapshot {
            cols, rows, data, ..
        } => Screen::from_snapshot(cols, rows, HISTORY_LINES, &data),
        _ => unreachable!(),
    }
}

/// Waits until `path` exists.
async fn appears(path: &Path) {
    let deadline = Instant::now() + TIMEOUT;
    while !path.exists() {
        assert!(
            Instant::now() < deadline,
            "{} never appeared",
            path.display()
        );
        sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_host_says_hello_then_starts_its_session_on_request() {
    let mut t = Test::start("hello");
    let (mut link, session) = t.welcome().await;
    assert_eq!(session, None, "a new host has no session yet");
    let info = start(
        &mut link,
        StartSpec {
            project: Some("P".into()),
            task: Some("T".into()),
            ..spec("Write-Output hello-host")
        },
    )
    .await;
    assert_eq!(info.project.as_deref(), Some("P"));
    assert_eq!(info.task.as_deref(), Some("T"));
    assert_eq!(info.command, "Write-Output hello-host");
    assert_eq!(info.status, SessionStatus::Running);
    assert_eq!((info.cols, info.rows), (100, 30));
    let mut screen = Screen::new(info.cols, info.rows, HISTORY_LINES);
    link.replay_until(&mut screen, |row| row == "hello-host")
        .await;
    link.send(&CtlMsg::Close).await;
    assert_eq!(t.ends_within(TIMEOUT).await, Ok(()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn busy_is_reported_and_comes_back_in_the_next_hello() {
    let mut t = Test::start("busy-reconnect");
    let (mut link, _) = t.welcome().await;
    let started = start(
        &mut link,
        StartSpec {
            shell: common::windows_powershell(),
            ..spec("ping -n 30 127.0.0.1")
        },
    )
    .await;
    assert_eq!(started.busy, Some(false));
    link.until(|m| matches!(m, HostMsg::Busy { busy: true }))
        .await;
    link.close().await;
    let (mut back, info) = t.welcome().await;
    assert_eq!(info.unwrap().busy, Some(true));
    back.send(&CtlMsg::Close).await;
    assert_eq!(t.ends_within(TIMEOUT).await, Ok(()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn managed_codex_composer_state_survives_a_helper_reconnect() {
    let mut t = Test::start("codex-composer");
    let (mut link, _) = t.welcome().await;
    let cmd = r#"$esc=[char]27; [Console]::Write("$esc]7501;state=working:app=codex$esc\"); [Console]::Write("$esc]7501;state=idle:app=codex$esc\")"#;
    start(
        &mut link,
        StartSpec {
            env: vec![("VILICUS_PROVIDER".into(), Some("codex".into()))],
            ..spec(cmd)
        },
    )
    .await;
    let ready = |msg: &HostMsg| matches!(msg, HostMsg::CodexComposer { idle: true, shell_pid, shell_created } if *shell_pid != 0 && *shell_created != 0);
    let expected = link.until(ready).await;
    link.close().await;
    let (mut back, _) = t.welcome().await;
    assert_eq!(back.until(ready).await, expected);
    back.send(&CtlMsg::Close).await;
    assert_eq!(t.ends_within(TIMEOUT).await, Ok(()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_that_fails_is_reported_and_the_host_ends() {
    let temp = tempfile::tempdir().unwrap();
    let mut t = Test::start("start-fails");
    let (mut link, _) = t.welcome().await;
    let missing = temp.path().join("missing");
    link.send(&CtlMsg::Start {
        spec: StartSpec {
            cwd: Some(missing.to_string_lossy().into_owned()),
            ..spec("Write-Output never")
        },
    })
    .await;
    let mut logged = false;
    let error = loop {
        match link.next().await {
            Some(HostMsg::Log { line }) => logged |= line.contains("folder not found"),
            Some(HostMsg::StartFailed { error }) => break error,
            other => panic!("expected start_failed, got {other:?}"),
        }
    };
    assert!(error.contains("folder not found"), "{error}");
    assert!(logged, "the failure is logged too");
    assert_eq!(t.ends_within(Duration::from_secs(5)).await, Ok(()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_host_that_gets_no_start_ends() {
    let mut t = Test::start_with("no-start", |args| {
        args.start_timeout = Duration::from_secs(1)
    });
    let (mut link, _) = t.welcome().await;
    assert_eq!(t.ends_within(Duration::from_secs(5)).await, Ok(()));
    assert_eq!(link.next().await, None, "the connection ends with the host");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_new_host_ends() {
    let mut t = Test::start("refused");
    let mut link = t.link().await;
    assert!(matches!(link.next().await, Some(HostMsg::Hello { .. })));
    link.send(&CtlMsg::Refused {
        reason: "nobody asked for this session".into(),
    })
    .await;
    assert_eq!(t.ends_within(Duration::from_secs(5)).await, Ok(()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_host_reconnects_and_brings_its_session_back() {
    let mut t = Test::start("reconnects");
    let (mut link, _) = t.welcome().await;
    let started = start(
        &mut link,
        StartSpec {
            project: Some("P".into()),
            ..spec("Write-Output before-restart")
        },
    )
    .await;
    let mut screen = Screen::new(started.cols, started.rows, HISTORY_LINES);
    link.replay_until(&mut screen, |row| row == "before-restart")
        .await;

    // The background part goes away, and a new one starts on the same name.
    link.close().await;
    let (mut link, session) = timeout(Duration::from_secs(2), t.welcome())
        .await
        .expect("the host is back within 2 s");
    let info = session.expect("the hello carries the session");
    assert_eq!(info.command, started.command);
    assert_eq!(info.cwd, started.cwd);
    assert_eq!(info.started_at, started.started_at);
    assert_eq!(info.project.as_deref(), Some("P"));
    assert_eq!(info.status, SessionStatus::Running);
    let screen = snapshot(&mut link, 1).await;
    assert!(
        shows_line(&screen, "before-restart"),
        "{}",
        screen.vt().contents()
    );
    link.send(&CtlMsg::Close).await;
    assert_eq!(t.ends_within(TIMEOUT).await, Ok(()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn output_while_disconnected_reaches_the_screen() {
    let temp = tempfile::tempdir().unwrap();
    let printed = temp.path().join("printed");
    let mut t = Test::start("gap");
    let (mut link, _) = t.welcome().await;
    // The file tells the test that the output has been printed, while nobody listens.
    let command = format!(
        "Start-Sleep 2; Write-Output after-gap; New-Item -ItemType File -Path '{}' | Out-Null",
        printed.display()
    );
    start(&mut link, spec(&command)).await;
    link.close().await;
    appears(&printed).await;

    let (mut link, session) = t.welcome().await;
    assert!(session.is_some());
    let mut screen = snapshot(&mut link, 1).await;
    // In the snapshot already, but the console may still be drawing it.
    link.replay_until(&mut screen, |row| row == "after-gap")
        .await;
    link.send(&CtlMsg::Close).await;
    assert_eq!(t.ends_within(TIMEOUT).await, Ok(()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_host_still_takes_close_when_the_helper_stops_reading_output() {
    let mut t = Test::start("slow-reader");
    let (mut link, _) = t.welcome().await;
    start(
        &mut link,
        spec("$row = 'x' * 1024; for ($i=0; $i -lt 16384; $i++) { [Console]::WriteLine($row) }"),
    )
    .await;
    link.until(
        |msg| matches!(msg, HostMsg::Output { data } if data.windows(8).any(|s| s == b"xxxxxxxx")),
    )
    .await;
    // Keep the pipe open but stop consuming bytes. The host's writer stalls,
    // then the PTY fills up. The opposite direction must still work.
    link.reader.abort();
    let _ = (&mut link.reader).await;
    sleep(Duration::from_millis(500)).await;
    timeout(Duration::from_secs(5), link.send(&CtlMsg::Close))
        .await
        .expect("host takes close");
    assert_eq!(t.ends_within(Duration::from_secs(10)).await, Ok(()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_snapshot_arrives_in_order_with_the_output() {
    const LAST: &str = "line 20000";
    const FIRST_REQUEST: u64 = 9;
    const REQUESTS: u64 = 40;
    let mut t = Test::start("order");
    let (mut link, _) = t.welcome().await;
    let info = start(&mut link, spec("1..20000 | % { \"line $_\" }")).await;
    // `all` sees every output; `items` keeps everything that came after the start.
    let mut all = Screen::new(info.cols, info.rows, HISTORY_LINES);
    let mut items = Vec::new();
    let flows = |m: &HostMsg| matches!(m, HostMsg::Output { data } if String::from_utf8_lossy(data).contains("line "));
    while !items.iter().any(flows) {
        let msg = link.next().await.expect("output");
        apply(&mut all, &msg);
        items.push(msg);
    }

    // Snapshots are asked for while the output flows, until it is over.
    let mut tick = tokio::time::interval(Duration::from_millis(2));
    let mut request = FIRST_REQUEST;
    // An idle timeout: a slow machine may take long in total while the output flows.
    while !shows_line(&all, LAST) {
        tokio::select! {
            msg = timeout(TIMEOUT, link.rx.recv()) => {
                let msg = msg.expect("the output keeps coming").expect("the host stays");
                apply(&mut all, &msg);
                items.push(msg);
            }
            _ = tick.tick(), if request < FIRST_REQUEST + REQUESTS => {
                link.send(&CtlMsg::Snapshot { request }).await;
                request += 1;
            }
        }
    }
    let is_snapshot = |m: &&HostMsg| matches!(m, HostMsg::Snapshot { .. });
    // The answers to the last requests may still be on their way.
    while (items.iter().filter(is_snapshot).count() as u64) < request - FIRST_REQUEST {
        let msg = link.next().await.expect("every snapshot is answered");
        apply(&mut all, &msg);
        items.push(msg);
    }
    let answered: Vec<u64> = items
        .iter()
        .filter_map(|m| match m {
            HostMsg::Snapshot { request, .. } => Some(*request),
            _ => None,
        })
        .collect();
    assert_eq!(answered, (FIRST_REQUEST..request).collect::<Vec<_>>());

    // Each snapshot, followed by what came after it, is the screen that saw everything.
    let expected = all_rows(&all);
    let mut mid_output = 0;
    for (k, item) in items.iter().enumerate() {
        let HostMsg::Snapshot {
            cols, rows, data, ..
        } = item
        else {
            continue;
        };
        let mut screen = Screen::from_snapshot(*cols, *rows, HISTORY_LINES, data);
        let shown = all_rows(&screen);
        if shown.iter().any(|r| r.trim().starts_with("line "))
            && !shown.iter().any(|r| r.trim() == LAST)
        {
            mid_output += 1;
        }
        for later in &items[k + 1..] {
            apply(&mut screen, later);
        }
        assert_eq!(all_rows(&screen), expected, "snapshot at item {k}");
    }
    assert!(mid_output >= 1, "no snapshot was taken inside the output");
    eprintln!(
        "{mid_output} of {} snapshots were taken inside the output",
        answered.len()
    );
    link.send(&CtlMsg::Close).await;
    assert_eq!(t.ends_within(TIMEOUT).await, Ok(()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn labels_sent_to_the_host_come_back_in_its_next_hello() {
    let mut t = Test::start("labels");
    let (mut link, _) = t.welcome().await;
    let info = start(
        &mut link,
        StartSpec {
            project: Some("P".into()),
            task: Some("T".into()),
            ..spec("Write-Output labelled")
        },
    )
    .await;
    let mut screen = Screen::new(info.cols, info.rows, HISTORY_LINES);
    link.replay_until(&mut screen, |row| row == "labelled")
        .await;
    link.send(&CtlMsg::Labels {
        project: Some("P2".into()),
        task: Some("T2".into()),
    })
    .await;
    // Answered in order, so the labels are set once the snapshot is back.
    snapshot(&mut link, 1).await;

    link.close().await;
    let (mut link, session) = t.welcome().await;
    let info = session.expect("the hello carries the session");
    assert_eq!(info.project.as_deref(), Some("P2"));
    assert_eq!(info.task.as_deref(), Some("T2"));
    link.send(&CtlMsg::Close).await;
    assert_eq!(t.ends_within(TIMEOUT).await, Ok(()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn close_kills_the_shell_and_ends_the_host() {
    let mut t = Test::start("close");
    let (mut link, _) = t.welcome().await;
    let info = start(&mut link, spec("Write-Output \"shell-pid=$PID\"")).await;
    let mut screen = Screen::new(info.cols, info.rows, HISTORY_LINES);
    link.replay_until(&mut screen, |row| row.starts_with("shell-pid="))
        .await;
    let pid: u32 = screen
        .vt()
        .contents()
        .lines()
        .find_map(|row| row.trim().strip_prefix("shell-pid=")?.parse().ok())
        .expect("the shell printed its process id");
    assert!(!exits_within(pid, Duration::ZERO), "the shell runs");

    link.send(&CtlMsg::Close).await;
    assert_eq!(t.ends_within(TIMEOUT).await, Ok(()));
    assert!(exits_within(pid, TIMEOUT), "the shell {pid} still runs");
    assert_eq!(link.next().await, None, "the connection ends with the host");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_marker_is_held_while_the_host_runs_and_removed_after() {
    let temp = tempfile::tempdir().unwrap();
    // Not there yet: the host makes the folder.
    let markers = temp.path().join("hosts");
    let mut t = Test::start_with("marker", |args| args.markers = Some(markers.clone()));
    let (mut link, _) = t.welcome().await;
    let marker = markers.join(t.id.to_string());
    assert!(marker.is_file(), "{} is there", marker.display());
    assert!(fs::read(&marker).is_ok(), "others may read the marker");
    assert!(
        fs::OpenOptions::new().write(true).open(&marker).is_err(),
        "nobody else may write the marker"
    );
    assert!(
        fs::remove_file(&marker).is_err(),
        "a running host's marker can't be deleted"
    );

    link.send(&CtlMsg::Close).await;
    assert_eq!(t.ends_within(Duration::from_secs(5)).await, Ok(()));
    assert!(!marker.exists(), "the marker is removed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn messages_of_unknown_type_are_ignored() {
    let mut t = Test::start("unknown");
    let (mut link, _) = t.welcome().await;
    let info = start(&mut link, spec("")).await;
    let mut screen = Screen::new(info.cols, info.rows, HISTORY_LINES);
    link.replay_until(&mut screen, |row| row.starts_with("PS "))
        .await;
    link.send(&serde_json::json!({ "type": "from_the_future", "x": 1 }))
        .await;
    // Built by the shell, so only its output (not the echo of the typed line) matches.
    link.send(&input("echo ('still-'+'here')\r")).await;
    link.replay_until(&mut screen, |row| row == "still-here")
        .await;
    link.send(&CtlMsg::Close).await;
    assert_eq!(t.ends_within(TIMEOUT).await, Ok(()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn title_and_exit_are_reported_and_the_host_stays_until_closed() {
    let mut t = Test::start("exit");
    let (mut link, _) = t.welcome().await;
    let info = start(&mut link, spec("")).await;
    let mut screen = Screen::new(info.cols, info.rows, HISTORY_LINES);
    link.replay_until(&mut screen, |row| row.starts_with("PS "))
        .await;
    link.send(&input("$Host.UI.RawUI.WindowTitle = 'host-title'\r"))
        .await;
    link.until(|m| matches!(m, HostMsg::Title { title } if title == "host-title"))
        .await;
    link.send(&input("exit 3\r")).await;
    link.until(|m| matches!(m, HostMsg::Exited { code: 3 }))
        .await;

    // The shell is gone; the host and its screen stay until the session is closed.
    let screen = snapshot(&mut link, 1).await;
    assert!(
        screen.vt().contents().contains("exit 3"),
        "{}",
        screen.vt().contents()
    );
    assert!(!t.has_ended());
    link.send(&CtlMsg::Close).await;
    assert_eq!(t.ends_within(TIMEOUT).await, Ok(()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refusal_after_the_start_is_logged_and_the_host_comes_back() {
    let mut t = Test::start("refused-later");
    let (mut link, _) = t.welcome().await;
    let started = start(&mut link, spec("Write-Output refused-later")).await;
    let mut screen = Screen::new(started.cols, started.rows, HISTORY_LINES);
    link.replay_until(&mut screen, |row| row == "refused-later")
        .await;
    // The next instance is ready before the refusal, as in a background part's accept loop.
    let next = channel::create_server(&t.pipe, false).unwrap();
    link.send(&CtlMsg::Refused {
        reason: "a test says no".into(),
    })
    .await;
    assert_eq!(
        link.next().await,
        None,
        "the host leaves the refusing connection"
    );

    let mut link = timeout(TIMEOUT, Link::connected(next))
        .await
        .expect("the host tries again")
        .unwrap();
    match link.next().await {
        Some(HostMsg::Hello {
            session: Some(info),
            ..
        }) => assert_eq!(info.started_at, started.started_at),
        other => panic!("expected a hello with the session, got {other:?}"),
    }
    link.send(&welcome()).await;
    link.until(|m| matches!(m, HostMsg::Log { line } if line.contains("a test says no")))
        .await;
    link.send(&CtlMsg::Close).await;
    assert_eq!(t.ends_within(TIMEOUT).await, Ok(()));
}
