#![cfg(windows)]
//! `vilicus hook` as Claude Code runs it: the exe with the event on stdin, a scratch pipe and
//! scratch spool folder from the environment.

use std::{
    io::Write,
    path::Path,
    process::{Command, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use vilicus_helper::{
    channel,
    hook::{self, HookFrame},
};
use vilicus_protocol::Uuid;

const EXE: &str = env!("CARGO_BIN_EXE_vilicus");

/// Runs `vilicus hook` with `stdin`; returns whether it exited 0 and how long it took.
fn run_hook(stdin: &str, session: Uuid, pipe: &str, spool: &Path) -> (bool, Duration) {
    let start = Instant::now();
    let mut child = Command::new(EXE)
        .arg("hook")
        .env("VILICUS_SESSION", session.to_string())
        .env("VILICUS_HOOKS", pipe)
        .env("VILICUS_SPOOL", spool)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut pipe_in = child.stdin.take().unwrap();
    pipe_in.write_all(stdin.as_bytes()).unwrap();
    drop(pipe_in);
    let status = child.wait().unwrap();
    (status.success(), start.elapsed())
}

#[test]
fn the_hook_exits_0_fast_and_delivers() {
    let name = channel::scratch_pipe_name("hook-cli");
    let frames: Arc<Mutex<Vec<HookFrame>>> = Arc::default();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let sink = frames.clone();
    runtime.spawn(hook::serve(
        name.clone(),
        Arc::new(move |f| {
            sink.lock().unwrap().push(f);
            true
        }),
    ));
    let start = Instant::now();
    while !Path::new(&name).exists() {
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "pipe never served"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let spool = tempfile::tempdir().unwrap();
    let session = Uuid::new_v4();
    let (ok, took) = run_hook(
        r#"{"hook_event_name":"SessionStart","source":"startup"}"#,
        session,
        &name,
        spool.path(),
    );
    assert!(ok);
    assert!(took < Duration::from_millis(1500), "{took:?}");
    let frames = frames.lock().unwrap();
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].session, session);
    assert_eq!(frames[0].pid, std::process::id());
    assert_eq!(
        frames[0].created,
        hook::process_created(std::process::id()).unwrap()
    );
    assert_eq!(frames[0].event["source"], "startup");
}

#[test]
fn the_hook_exits_0_without_a_background_part() {
    let spool = tempfile::tempdir().unwrap();
    let name = channel::scratch_pipe_name("hook-cli-none");
    let (ok, took) = run_hook(
        r#"{"hook_event_name":"Stop"}"#,
        Uuid::new_v4(),
        &name,
        spool.path(),
    );
    assert!(ok);
    assert!(took < Duration::from_millis(1500), "{took:?}");
    assert_eq!(hook::take_spool(spool.path()).len(), 1);
}

#[test]
fn the_hook_exits_0_on_garbage() {
    let spool = tempfile::tempdir().unwrap();
    let name = channel::scratch_pipe_name("hook-cli-garbage");
    let (ok, _) = run_hook("not json", Uuid::new_v4(), &name, spool.path());
    assert!(ok);
    assert_eq!(std::fs::read_dir(spool.path()).unwrap().count(), 0);
}
