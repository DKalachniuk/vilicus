#![cfg(windows)]

#[allow(dead_code)] // each test file uses only part of it
mod common;

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Duration,
};

use common::all_rows;
use tokio::{
    sync::broadcast::{
        self,
        error::{RecvError, TryRecvError},
    },
    time::{Instant, sleep, timeout_at},
};
use vilicus_helper::{
    session::{Attachment, Session, SpawnSpec, StreamItem, TapItem},
    shell::{default_shell, shell_args},
};
use vilicus_protocol::{HISTORY_LINES, SessionStatus};
use vilicus_term::Screen;

const TIMEOUT: Duration = Duration::from_secs(30);

/// Starts `command` in the default shell at 100x30.
fn spawn(command: &str) -> Arc<Session> {
    spawn_with_change(default_shell(), command, Arc::new(|| {}))
}

fn spawn_with_change(
    shell: String,
    command: &str,
    change: Arc<dyn Fn() + Send + Sync>,
) -> Arc<Session> {
    let spec = SpawnSpec {
        shell,
        command: command.into(),
        cols: 100,
        rows: 30,
        ..SpawnSpec::default()
    };
    Session::spawn(spec, change).expect("session starts")
}

#[tokio::test]
async fn a_program_in_the_shell_is_busy_until_it_ends() {
    use std::sync::atomic::AtomicUsize;
    let changes = Arc::new(AtomicUsize::new(0));
    let count = changes.clone();
    let s = spawn_with_change(
        common::windows_powershell(),
        "ping -n 5 127.0.0.1",
        Arc::new(move || {
            count.fetch_add(1, Ordering::SeqCst);
        }),
    );
    assert_eq!(s.info().busy, Some(false));
    for expected in [true, false] {
        let deadline = Instant::now() + TIMEOUT;
        while s.info().busy != Some(expected) {
            assert!(Instant::now() < deadline, "waiting for busy={expected}");
            sleep(Duration::from_millis(100)).await;
        }
    }
    assert!(changes.load(Ordering::SeqCst) >= 2);
}

#[tokio::test]
async fn a_process_left_behind_by_a_finished_command_does_not_count() {
    let s = spawn_with_change(
        common::windows_powershell(),
        "cmd /c start /b ping -n 8 127.0.0.1; Write-Output child-finished",
        Arc::new(|| {}),
    );
    // The launcher has exited and its ping still runs.
    let mut viewer = Viewer::new(s.attach(100, 30));
    assert!(viewer.until("child-finished", TIMEOUT).await);
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        assert_eq!(s.info().busy, Some(false));
        sleep(Duration::from_millis(100)).await;
    }
}

/// True when a screen row reads exactly `line` (ignoring surrounding blanks). Matching whole
/// rows keeps the echo of a typed command (`PS C:\> echo x`) from counting as its output.
fn shows_line(screen: &Screen, line: &str) -> bool {
    let text = screen.vt().contents();
    text.lines().any(|row| row.trim() == line)
}

/// A viewer's replay of an attachment: its snapshot, then its stream.
struct Viewer {
    screen: Screen,
    rx: broadcast::Receiver<StreamItem>,
}

impl Viewer {
    fn new(a: Attachment) -> Viewer {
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

    /// Replays the stream until a row reads `line`; false on timeout.
    async fn until(&mut self, line: &str, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while !shows_line(&self.screen, line) {
            match timeout_at(deadline, self.rx.recv()).await {
                Err(_) => return false,
                Ok(Ok(item)) => self.apply(item),
                Ok(Err(RecvError::Lagged(n))) => panic!("viewer lagged by {n} items"),
                Ok(Err(RecvError::Closed)) => return false,
            }
        }
        true
    }

    /// Replays everything already in the stream.
    fn drain(&mut self) {
        loop {
            match self.rx.try_recv() {
                Ok(item) => self.apply(item),
                Err(TryRecvError::Empty) => return,
                Err(e) => panic!("stream failed: {e}"),
            }
        }
    }

    /// Every row: the scrollback history, oldest first, then the visible screen.
    fn all_rows(&self) -> Vec<String> {
        all_rows(&self.screen)
    }
}

/// Starts `command` with a tap on its stream.
fn spawn_tapped(command: &str) -> (Arc<Session>, mpsc::Receiver<TapItem>) {
    let spec = SpawnSpec {
        shell: default_shell(),
        command: command.into(),
        cols: 100,
        rows: 30,
        ..SpawnSpec::default()
    };
    Session::spawn_tapped(spec, Arc::new(|| {})).expect("session starts")
}

/// Applies a tap item to `screen` (a snapshot item changes nothing).
fn apply_tap(screen: &mut Screen, item: &TapItem) {
    match item {
        TapItem::Output(data) => {
            screen.process(data);
        }
        TapItem::Resized { cols, rows } => screen.resize(*cols, *rows),
        TapItem::Snapshot { .. } => {}
    }
}

/// Moves what the tap holds into `items` and into `screen`, until a row of `screen` reads
/// `line`; false once nothing arrives for `TIMEOUT` (an idle timeout: a slow machine may take
/// long in total while the output flows).
async fn tap_until(
    rx: &mpsc::Receiver<TapItem>,
    items: &mut Vec<TapItem>,
    screen: &mut Screen,
    line: &str,
) -> bool {
    let mut deadline = Instant::now() + TIMEOUT;
    while !shows_line(screen, line) {
        match rx.try_recv() {
            Ok(item) => {
                apply_tap(screen, &item);
                items.push(item);
                deadline = Instant::now() + TIMEOUT;
            }
            Err(mpsc::TryRecvError::Empty) if Instant::now() < deadline => {
                sleep(Duration::from_millis(20)).await
            }
            Err(_) => return false,
        }
    }
    true
}

/// Replays the attachment's snapshot and then its stream into a screen until a row reads
/// `line`; false on timeout.
async fn read_until(a: Attachment, line: &str, timeout: Duration) -> bool {
    Viewer::new(a).until(line, timeout).await
}

#[test]
fn shell_args_with_and_without_command() {
    assert_eq!(
        shell_args("pwsh.exe", "claude"),
        ["-NoLogo", "-NoExit", "-Command", "claude"]
    );
    assert_eq!(shell_args("pwsh.exe", "  "), ["-NoLogo"]);
}

#[tokio::test]
async fn output_reaches_a_viewer() {
    let s = spawn("Write-Output vilicus-hello");
    let a = s.attach(100, 30);
    assert!(read_until(a, "vilicus-hello", TIMEOUT).await);
}

#[tokio::test]
async fn input_round_trip() {
    let s = spawn("");
    let a = s.attach(100, 30);
    s.write(b"echo round-trip-42\r".to_vec());
    // Also proves the ESC[6n reply unblocks the shell: it never reads input otherwise.
    assert!(read_until(a, "round-trip-42", TIMEOUT).await);
}

#[tokio::test]
async fn late_viewer_gets_snapshot() {
    let s = spawn("Write-Output vilicus-hello");
    assert!(read_until(s.attach(100, 30), "vilicus-hello", TIMEOUT).await);
    let late = s.attach(100, 30);
    let screen = Screen::from_snapshot(late.cols, late.rows, HISTORY_LINES, &late.snapshot);
    assert!(shows_line(&screen, "vilicus-hello"));
}

#[tokio::test]
async fn viewer_attached_mid_output_matches_one_attached_before() {
    let s = spawn("");
    let mut first = Viewer::new(s.attach(100, 30));
    // Output in steps, so that the second viewer attaches while it is still coming.
    s.write(
        b"1..3000 | % { $_; if ($_ % 300 -eq 0) { Start-Sleep -Milliseconds 50 } }; 'mid-done'\r"
            .to_vec(),
    );
    assert!(first.until("300", TIMEOUT).await);
    let mut second = Viewer::new(s.attach(100, 30));
    let (a, b) = tokio::join!(
        first.until("mid-done", TIMEOUT),
        second.until("mid-done", TIMEOUT)
    );
    assert!(a && b);
    // Let the prompt arrive, then compare everything both have seen.
    sleep(Duration::from_millis(500)).await;
    first.drain();
    second.drain();
    assert!(first.all_rows().len() > 3000, "history was kept");
    assert_eq!(second.all_rows(), first.all_rows());
}

#[tokio::test]
async fn attach_resizes_only_first_viewer() {
    let s = spawn("");
    let a = s.attach(100, 30);
    let b = s.attach(80, 24);
    assert_eq!((s.info().cols, s.info().rows), (100, 30));
    assert_eq!((b.cols, b.rows), (100, 30));
    // With every viewer gone, the next one sets the size again.
    drop((a, b));
    let c = s.attach(80, 24);
    assert_eq!((s.info().cols, s.info().rows), (80, 24));
    assert_eq!((c.cols, c.rows), (80, 24));
    // The shell still works at the new size. Waiting for it also keeps this test from ending
    // while conhost is still starting: a process that exits before conhost's startup cursor
    // query is answered leaves conhost and the shell behind.
    s.write(b"echo resized-ok\r".to_vec());
    assert!(read_until(c, "resized-ok", TIMEOUT).await);
}

#[tokio::test]
async fn oversized_sizes_are_clamped() {
    let s = spawn("");
    let a = s.attach(65535, 65535);
    assert_eq!((s.info().cols, s.info().rows), (1000, 500));
    assert_eq!((a.cols, a.rows), (1000, 500));
    s.resize(80, 24);
    s.resize(65535, 65535);
    assert_eq!((s.info().cols, s.info().rows), (1000, 500));
    s.write(b"echo still-works\r".to_vec());
    assert!(read_until(a, "still-works", TIMEOUT).await);
}

#[tokio::test]
async fn kill_marks_exited() {
    let s = spawn("Start-Sleep 60");
    assert_eq!(s.info().status, SessionStatus::Running);
    s.kill();
    let deadline = Instant::now() + Duration::from_secs(10);
    while s.info().status == SessionStatus::Running {
        assert!(
            Instant::now() < deadline,
            "session still running 10 s after kill"
        );
        sleep(Duration::from_millis(100)).await;
    }
    assert!(matches!(s.info().status, SessionStatus::Exited { .. }));
}

/// Index of the first tap output holding `text`.
fn first_output_with(items: &[TapItem], text: &str) -> Option<usize> {
    items.iter().position(|i| match i {
        TapItem::Output(d) => String::from_utf8_lossy(d).contains(text),
        _ => false,
    })
}

#[tokio::test]
async fn the_tap_sees_output_and_resizes_in_order() {
    let (s, rx) = spawn_tapped("");
    let (mut screen, mut items) = (Screen::new(100, 30, HISTORY_LINES), Vec::new());
    // The markers are built by the shell, so only its output (never the echo of the typed
    // command) holds them.
    s.write(b"echo ('tap-'+'one')\r".to_vec());
    wait_for_output(&rx, &mut items, &mut screen, "tap-one").await;
    s.resize(90, 25);
    s.write(b"echo ('tap-'+'two')\r".to_vec());
    wait_for_output(&rx, &mut items, &mut screen, "tap-two").await;
    assert_eq!(screen.size(), (90, 25));
    // tap-one was shown before the resize was asked for, tap-two only after it: their output
    // must sit on either side of the resize in the tap.
    let resized = items
        .iter()
        .position(|i| matches!(i, TapItem::Resized { cols: 90, rows: 25 }))
        .expect("the resize is in the tap");
    let one_at = first_output_with(&items, "tap-one").unwrap();
    let two_at = first_output_with(&items, "tap-two").unwrap();
    assert!(one_at < resized, "tap-one output before the resize");
    assert!(resized < two_at, "tap-two output after the resize");
}

/// Moves what the tap holds into `items` and `screen` until an output holds `text`.
async fn wait_for_output(
    rx: &mpsc::Receiver<TapItem>,
    items: &mut Vec<TapItem>,
    screen: &mut Screen,
    text: &str,
) {
    let deadline = Instant::now() + TIMEOUT;
    while first_output_with(items, text).is_none() {
        match rx.try_recv() {
            Ok(item) => {
                apply_tap(screen, &item);
                items.push(item);
            }
            Err(mpsc::TryRecvError::Empty) if Instant::now() < deadline => {
                sleep(Duration::from_millis(20)).await
            }
            Err(e) => panic!("no output with {text:?}: {e}"),
        }
    }
}

#[tokio::test]
async fn a_snapshot_in_the_tap_continues_exactly_where_it_was_taken() {
    const LAST: &str = "line 20000";
    const MAX_REQUESTS: u64 = 60;
    let (s, rx) = spawn_tapped("1..20000 | % { \"line $_\" }");
    let (mut a, mut items) = (Screen::new(100, 30, HISTORY_LINES), Vec::new());
    // Snapshots are requested only once the flood has started, and until it is over.
    wait_for_output(&rx, &mut items, &mut a, "line 1").await;
    let stop = Arc::new(AtomicBool::new(false));
    let asker = {
        let (s, stop) = (s.clone(), stop.clone());
        std::thread::spawn(move || {
            let mut request = 0;
            while !stop.load(Ordering::Relaxed) && request < MAX_REQUESTS {
                request += 1;
                s.request_snapshot(request);
                std::thread::sleep(Duration::from_millis(2));
            }
            request
        })
    };
    assert!(tap_until(&rx, &mut items, &mut a, LAST).await);
    stop.store(true, Ordering::Relaxed);
    let requested = asker.join().unwrap();
    // Anything queued after the last output is still in the tap.
    while let Ok(item) = rx.try_recv() {
        apply_tap(&mut a, &item);
        items.push(item);
    }

    let at: Vec<usize> = (0..items.len())
        .filter(|&k| matches!(items[k], TapItem::Snapshot { .. }))
        .collect();
    assert_eq!(at.len() as u64, requested, "every request is answered");
    let expected = all_rows(&a);
    let mut mid_flood = 0;
    for &k in &at {
        let TapItem::Snapshot { frozen, .. } = &items[k] else {
            unreachable!()
        };
        let (cols, rows) = frozen.size();
        let mut b = Screen::from_snapshot(cols, rows, HISTORY_LINES, &frozen.snapshot());
        // Provably inside the flood: it shows some `line N`, but not the last one yet.
        let rows_now = all_rows(&b);
        let shows = |p: &dyn Fn(&str) -> bool| rows_now.iter().any(|r| p(r.trim()));
        if shows(&|r| r.starts_with("line ")) && !shows(&|r| r == LAST) {
            mid_flood += 1;
        }
        for i in &items[k + 1..] {
            apply_tap(&mut b, i);
        }
        assert_eq!(all_rows(&b), expected, "snapshot at tap item {k}");
    }
    assert!(
        mid_flood >= 1,
        "none of {requested} snapshots was taken inside the output"
    );
    eprintln!("{mid_flood} of {requested} snapshots were taken inside the output");
}

#[tokio::test]
async fn the_tap_keeps_everything_while_nobody_reads_it() {
    let (_s, rx) = spawn_tapped("1..3000 | % { \"row $_\" }");
    sleep(Duration::from_secs(3)).await;
    let (mut screen, mut items) = (Screen::new(100, 30, HISTORY_LINES), Vec::new());
    assert!(tap_until(&rx, &mut items, &mut screen, "row 3000").await);
    assert!(all_rows(&screen).iter().any(|r| r.trim() == "row 1"));
}
