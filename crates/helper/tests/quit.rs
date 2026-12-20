#![cfg(windows)]
//! The tray's Quit and End all sessions against a real session: Quit only tells a window to
//! close and leaves sessions running; End all sessions stops every one, process and all.
//! Scratch signal names only. `TestHub` ends whatever is left when the test ends.

#[allow(dead_code)] // each test file uses only part of it
mod common;

use std::time::Duration;

use common::*;
use vilicus_helper::{
    signal::{Signal, Waiter},
    tray,
};

/// Starts a session printing its shell's process id; returns that id.
async fn start_shell(ws: &mut Ws) -> (vilicus_protocol::Uuid, u32) {
    let id = spawn(ws, "Write-Output \"shell-pid=$PID\"").await.id;
    let view = attach_until(ws, id, 100, 30, |row| row.starts_with("shell-pid=")).await;
    let pid: u32 = view
        .rows()
        .iter()
        .find_map(|row| row.strip_prefix("shell-pid=")?.parse().ok())
        .expect("the shell printed its process id");
    assert!(!exits_within(pid, Duration::ZERO), "the shell runs");
    (id, pid)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quit_closes_the_window_and_leaves_sessions_running() {
    let (addr, hub) = start(TOKEN).await;
    let mut ws = connect(addr, TOKEN).await;
    let (id, pid) = start_shell(&mut ws).await;

    let prefix = format!(r"Local\VilicusTestQuit{}", std::process::id());
    // Stands in for the window's signal thread.
    let window = Waiter::new_named(&prefix, &[Signal::Quit]).unwrap();
    tray::close_window(&prefix);

    assert_eq!(
        window.wait(Some(Duration::from_secs(5))),
        Some(Signal::Quit)
    );
    assert!(
        !exits_within(pid, Duration::from_secs(2)),
        "the shell {pid} must keep running"
    );
    let list = hub.list();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].id, id);
    // `hub` (a `TestHub`) ends the session when it drops, also if an assert above failed.
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn end_all_stops_every_session() {
    let (addr, hub) = start(TOKEN).await;
    let mut ws = connect(addr, TOKEN).await;
    let (_, pid) = start_shell(&mut ws).await;

    let ended = {
        let hub = hub.clone();
        tokio::task::spawn_blocking(move || hub.end_all())
            .await
            .unwrap()
    };

    assert_eq!(ended, 1);
    assert!(exits_within(pid, TIMEOUT), "the shell {pid} still runs");
    let sessions = sessions_until(&mut ws, |s| s.is_empty(), TIMEOUT).await;
    assert_eq!(sessions, Some(vec![]));
}
