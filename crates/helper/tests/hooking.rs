#![cfg(windows)]
//! `hook::run_hook` against a scratch pipe served by `hook::serve`; scratch spool folders only.

use std::{
    io::Cursor,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use vilicus_helper::{
    channel,
    hook::{self, HookEnv, HookFrame},
};
use vilicus_protocol::Uuid;

/// A served scratch pipe on a runtime of its own; the frames it received.
struct Server {
    name: String,
    frames: Arc<Mutex<Vec<HookFrame>>>,
    _runtime: tokio::runtime::Runtime,
}

fn serve() -> Server {
    serve_taking(true)
}

/// A served scratch pipe whose background part answers `taken` for every frame.
fn serve_taking(taken: bool) -> Server {
    let name = channel::scratch_pipe_name("hooking");
    let frames = Arc::new(Mutex::new(Vec::new()));
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let sink = frames.clone();
    runtime.spawn(hook::serve(
        name.clone(),
        Arc::new(move |frame| {
            sink.lock().unwrap().push(frame);
            taken
        }),
    ));
    let start = Instant::now();
    while !std::path::Path::new(&name).exists() {
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "pipe never served"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    Server {
        name,
        frames,
        _runtime: runtime,
    }
}

fn env(session: Option<Uuid>, pipe: &str, spool: PathBuf) -> HookEnv {
    HookEnv {
        session: session.map(|s| s.to_string()),
        pipe: Some(pipe.to_owned()),
        diagnostics: None,
        spool: Some(spool),
    }
}

fn spooled(dir: &std::path::Path) -> usize {
    std::fs::read_dir(dir).map_or(0, |d| d.count())
}

#[test]
fn run_hook_delivers_one_frame() {
    let server = serve();
    let spool = tempfile::tempdir().unwrap();
    let session = Uuid::new_v4();
    let event = serde_json::json!({"hook_event_name": "SessionStart", "source": "startup"});
    hook::run_hook(
        Cursor::new(event.to_string().into_bytes()),
        env(Some(session), &server.name, spool.path().to_owned()),
        Duration::from_secs(1),
    );
    let frames = server.frames.lock().unwrap();
    assert_eq!(frames.len(), 1);
    let frame = &frames[0];
    assert_eq!(frame.version, hook::HOOK_VERSION);
    assert_eq!(frame.session, session);
    assert_eq!(frame.event, event);
    // In-process, the parent is the test runner's parent; the exact pid is checked by the
    // app's `hook_cli` test, where `vilicus hook` is a child of the test.
    assert_ne!(frame.pid, 0);
    assert_eq!(frame.created, hook::process_created(frame.pid).unwrap());
    assert_eq!(spooled(spool.path()), 0, "delivered frames are not spooled");
}

#[test]
fn a_frame_the_background_part_cannot_take_is_spooled() {
    // As while it stops: the frame reaches it, but it answers not ok.
    let server = serve_taking(false);
    let spool = tempfile::tempdir().unwrap();
    let session = Uuid::new_v4();
    let diagnostics = tempfile::tempdir().unwrap();
    let mut launch = env(Some(session), &server.name, spool.path().to_owned());
    launch.diagnostics = Some(diagnostics.path().to_owned());
    hook::run_hook(
        Cursor::new(
            br#"{"hook_event_name":"Stop","last_assistant_message":"private reply"}"#.to_vec(),
        ),
        launch,
        Duration::from_secs(1),
    );
    assert_eq!(
        server.frames.lock().unwrap().len(),
        1,
        "the frame was offered"
    );
    let frames = hook::take_spool(spool.path());
    let trace =
        std::fs::read_to_string(diagnostics.path().join(format!("{session}.jsonl"))).unwrap();
    assert!(trace.contains("hook_spooled") && trace.contains(&frames[0].frame.to_string()));
    assert!(!trace.contains("private reply"));
    assert_eq!(frames.len(), 1, "and spooled, not lost");
    assert_eq!(frames[0].session, session);
}

#[test]
fn run_hook_spools_when_nobody_listens() {
    let spool = tempfile::tempdir().unwrap();
    let name = channel::scratch_pipe_name("unserved");
    let session = Uuid::new_v4();
    let start = Instant::now();
    hook::run_hook(
        Cursor::new(br#"{"hook_event_name":"Stop"}"#.to_vec()),
        env(Some(session), &name, spool.path().to_owned()),
        Duration::from_secs(1),
    );
    assert!(start.elapsed() < Duration::from_millis(1200));
    let frames = hook::take_spool(spool.path());
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].session, session);
    assert_eq!(frames[0].event["hook_event_name"], "Stop");
}

#[test]
fn run_hook_does_nothing_without_a_session_or_with_garbage() {
    let server = serve();
    let spool = tempfile::tempdir().unwrap();
    let json = || Cursor::new(br#"{"hook_event_name":"Stop"}"#.to_vec());
    hook::run_hook(
        json(),
        env(None, &server.name, spool.path().to_owned()),
        Duration::from_secs(1),
    );
    hook::run_hook(
        Cursor::new(b"not json".to_vec()),
        env(Some(Uuid::new_v4()), &server.name, spool.path().to_owned()),
        Duration::from_secs(1),
    );
    let not_a_uuid = HookEnv {
        session: Some("nope".into()),
        pipe: Some(server.name.clone()),
        diagnostics: None,
        spool: Some(spool.path().to_owned()),
    };
    hook::run_hook(json(), not_a_uuid, Duration::from_secs(1));
    assert!(server.frames.lock().unwrap().is_empty());
    assert_eq!(spooled(spool.path()), 0);
}

#[test]
fn the_pipe_is_served_once_another_instance_lets_go() {
    // As during a restart: the earlier background part still holds the name for a moment.
    let name = channel::scratch_pipe_name("squatted");
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let squatter = {
        let _inside = runtime.enter();
        channel::create_server(&name, true).unwrap()
    };
    let frames = Arc::new(Mutex::new(Vec::new()));
    let sink = frames.clone();
    runtime.spawn(hook::serve(
        name.clone(),
        Arc::new(move |frame| {
            sink.lock().unwrap().push(frame);
            true
        }),
    ));
    // The first try fails while the squatter holds the name.
    std::thread::sleep(Duration::from_millis(300));
    drop(squatter);
    let spool = tempfile::tempdir().unwrap();
    let start = Instant::now();
    while frames.lock().unwrap().is_empty() {
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "the pipe was never served again"
        );
        hook::run_hook(
            Cursor::new(br#"{"hook_event_name":"Stop"}"#.to_vec()),
            env(Some(Uuid::new_v4()), &name, spool.path().to_owned()),
            Duration::from_millis(500),
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}
