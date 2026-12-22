#![cfg(windows)]
//! The client against an in-process helper on a random port.

#[allow(dead_code)] // each test file uses only part of it
mod common;

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use common::{
    Helper, Path, Proxy, TIMEOUT, TOKEN, TestClient, Wakes, connected, free_addr, machine, offline,
    rows, wait_for,
};
use vilicus_client::{
    Client, ConnState, DesktopState, MachineState, Outcome, ProjectInfo, SessionInfo, Uuid,
};

fn session(s: &MachineState, id: Uuid) -> Option<&SessionInfo> {
    s.sessions.iter().find(|i| i.id == id)
}

/// Whole rows are matched so that the echo of a typed command doesn't count as its output.
fn has_row(s: &MachineState, id: Uuid, pred: impl Fn(&str) -> bool) -> bool {
    rows(s, id).iter().any(|row| pred(row))
}

fn is_prompt(row: &str) -> bool {
    row.starts_with("PS ")
}

/// Spawns `command` at 100x30 and returns its id once the helper has answered.
fn spawn(c: &TestClient, command: &str) -> Uuid {
    c.client.spawn(0, command, None, 100, 30);
    wait_for(c, 0, |s| s.spawned.is_some(), TIMEOUT);
    c.client.lock(0).spawned.unwrap()
}

/// Spawns a plain shell, attaches at 100x30 and waits for its prompt.
fn shell_attached(c: &TestClient) -> Uuid {
    let id = spawn(c, "");
    c.client.attach(0, id, 100, 30);
    wait_for(c, 0, |s| has_row(s, id, is_prompt), TIMEOUT);
    id
}

#[test]
fn connects_and_lists() {
    let helper = Helper::start();
    let c = TestClient::new("Laptop", helper.addr, TOKEN);
    assert_eq!(c.client.machine_count(), 1);
    wait_for(&c, 0, connected, TIMEOUT);
    let s = c.client.lock(0);
    assert_eq!(
        s.conn,
        ConnState::Connected {
            hostname: "test-host".into(),
            desktop: DesktopState::Unknown,
        }
    );
    assert!(s.sessions.is_empty());
    assert_eq!(s.config.name, "Laptop");
    assert_eq!(s.last_error, None);
}

#[test]
fn wrong_token_goes_offline_with_reason() {
    let helper = Helper::start();
    let c = TestClient::new("Laptop", helper.addr, "wrong-token");
    wait_for(
        &c,
        0,
        |s| matches!(&s.conn, ConnState::Offline { reason } if reason.contains("invalid token")),
        TIMEOUT,
    );
}

#[test]
fn spawn_attach_shows_output() {
    let helper = Helper::start();
    let c = TestClient::new("Laptop", helper.addr, TOKEN);
    wait_for(&c, 0, connected, TIMEOUT);
    let id = spawn(&c, "Write-Output vilicus-hello");
    {
        let s = c.client.lock(0);
        let info = session(&s, id).expect("the new session is listed");
        assert_eq!(info.command, "Write-Output vilicus-hello");
        assert_eq!((info.cols, info.rows), (100, 30));
    }
    c.client.attach(0, id, 100, 30);
    wait_for(&c, 0, |s| has_row(s, id, |r| r == "vilicus-hello"), TIMEOUT);
}

#[test]
fn input_with_new_pane_size_resizes_first() {
    let helper = Helper::start();
    let c = TestClient::new("Laptop", helper.addr, TOKEN);
    wait_for(&c, 0, connected, TIMEOUT);
    let id = shell_attached(&c);
    c.client.input(0, id, b"echo x\r".to_vec(), (90, 28));
    wait_for(
        &c,
        0,
        |s| {
            s.screens.get(&id).map(|screen| screen.size()) == Some((90, 28))
                && session(s, id).map(|i| (i.cols, i.rows)) == Some((90, 28))
                && has_row(s, id, |r| r == "x")
        },
        TIMEOUT,
    );
}

#[test]
fn offline_then_online() {
    let addr = free_addr();
    let c = TestClient::new("Laptop", addr, TOKEN);
    wait_for(&c, 0, offline, TIMEOUT);
    let _helper = Helper::start_at(addr);
    wait_for(&c, 0, connected, Duration::from_secs(15));
}

#[test]
fn a_panic_in_the_network_task_reconnects() {
    let helper = Helper::start();
    let wakes = Arc::new(Wakes::default());
    let panic_next = Arc::new(AtomicBool::new(false));
    let wake = {
        let (wakes, panic_next) = (wakes.clone(), panic_next.clone());
        Arc::new(move || {
            *wakes.count.lock().unwrap() += 1;
            wakes.changed.notify_all();
            // Runs in the machine's task: stands in for a bug anywhere in it.
            assert!(!panic_next.swap(false, Ordering::SeqCst), "a test panic");
        })
    };
    let client = Client::new(vec![machine("Laptop", helper.addr, TOKEN)], wake);
    let c = TestClient { client, wakes };
    wait_for(&c, 0, connected, TIMEOUT);
    let id = shell_attached(&c);

    panic_next.store(true, Ordering::SeqCst);
    c.client.input(0, id, b"echo one\r".to_vec(), (100, 30));
    wait_for(&c, 0, offline, TIMEOUT);
    // Connected again, with the session attached: it shows its screen and takes input.
    let shown = |s: &MachineState| connected(s) && has_row(s, id, is_prompt);
    wait_for(&c, 0, shown, TIMEOUT);
    c.client.input(0, id, b"echo two\r".to_vec(), (100, 30));
    wait_for(&c, 0, |s| has_row(s, id, |r| r == "two"), TIMEOUT);
}

#[test]
fn reattaches_after_disconnect() {
    let helper = Helper::start();
    let c = TestClient::new("Laptop", helper.addr, TOKEN);
    wait_for(&c, 0, connected, TIMEOUT);
    let id = shell_attached(&c);
    // Another size than the attach asked for: re-attaching must not change it back.
    c.client.fit(0, id, 90, 28);
    wait_for(
        &c,
        0,
        |s| session(s, id).map(|i| (i.cols, i.rows)) == Some((90, 28)),
        TIMEOUT,
    );
    // Only a fresh snapshot replaces this.
    c.client
        .lock(0)
        .screens
        .get_mut(&id)
        .unwrap()
        .process(b"\x1b[2J\x1b[Hlocal-marker");

    helper.hub.disconnect_all();
    wait_for(&c, 0, offline, TIMEOUT);
    {
        let s = c.client.lock(0);
        assert!(
            has_row(&s, id, |r| r == "local-marker"),
            "screen kept while offline"
        );
    }
    wait_for(
        &c,
        0,
        |s| connected(s) && has_row(s, id, is_prompt) && !has_row(s, id, |r| r == "local-marker"),
        TIMEOUT,
    );
    {
        let s = c.client.lock(0);
        assert_eq!(s.screens[&id].size(), (90, 28));
        assert_eq!(session(&s, id).map(|i| (i.cols, i.rows)), Some((90, 28)));
    }
    c.client
        .input(0, id, b"echo vilicus-after\r".to_vec(), (90, 28));
    wait_for(&c, 0, |s| has_row(s, id, |r| r == "vilicus-after"), TIMEOUT);
}

#[test]
fn spawn_while_offline_reports_error() {
    let c = TestClient::new("Studio", free_addr(), TOKEN);
    wait_for(&c, 0, offline, TIMEOUT);
    c.client.spawn(0, "claude", None, 100, 30);
    wait_for(&c, 0, |s| s.last_error.is_some(), TIMEOUT);
    assert_eq!(
        c.client.lock(0).last_error.as_deref(),
        Some("Studio is offline")
    );
}

#[test]
fn input_while_offline_is_dropped() {
    let helper = Helper::start();
    let proxy = Proxy::start(&helper.rt, helper.addr);
    let c = TestClient::new("Laptop", proxy.addr, TOKEN);
    wait_for(&c, 0, connected, TIMEOUT);
    let id = shell_attached(&c);

    proxy.set(Path::Down);
    wait_for(&c, 0, offline, TIMEOUT);
    c.client
        .input(0, id, b"echo vilicus-queued\r".to_vec(), (100, 30));
    c.client.fit(0, id, 80, 24);
    // Give the client time to see these while it is still offline.
    std::thread::sleep(Duration::from_millis(500));
    proxy.set(Path::Up);

    wait_for(&c, 0, connected, TIMEOUT);
    c.client
        .input(0, id, b"echo vilicus-after\r".to_vec(), (100, 30));
    wait_for(&c, 0, |s| has_row(s, id, |r| r == "vilicus-after"), TIMEOUT);
    let s = c.client.lock(0);
    let text = s.screens[&id].vt().contents();
    assert!(
        !text.contains("vilicus-queued"),
        "offline input was delivered:\n{text}"
    );
    assert_eq!(session(&s, id).map(|i| (i.cols, i.rows)), Some((100, 30)));
}

#[test]
fn close_removes_session_and_screen() {
    let helper = Helper::start();
    let c = TestClient::new("Laptop", helper.addr, TOKEN);
    wait_for(&c, 0, connected, TIMEOUT);
    let id = shell_attached(&c);
    c.client.close(0, id);
    wait_for(
        &c,
        0,
        |s| session(s, id).is_none() && !s.screens.contains_key(&id) && s.spawned.is_none(),
        TIMEOUT,
    );
    assert!(helper.hub.list().is_empty());
}

#[test]
fn the_client_announces_projects_and_learns_the_helpers_features() {
    let helper = Helper::start();
    let c = TestClient::new("Laptop", helper.addr, TOKEN);
    wait_for(&c, 0, |s| connected(s) && s.supports_projects(), TIMEOUT);
    assert!(c.client.lock(0).projects.is_empty());
    let project = ProjectInfo {
        description: String::new(),
        name: "Alpha".into(),
        color: "#336699".into(),
        folder: std::env::temp_dir().to_string_lossy().into_owned(),
        direnv: false,
    };
    let request = c.client.set_project(0, project.clone(), None, false);
    assert_eq!(request, 1);
    wait_for(
        &c,
        0,
        |s| s.outcomes.contains_key(&request) && s.projects == [project.clone()],
        TIMEOUT,
    );
    assert_eq!(c.client.take_outcome(0, request), Some(Outcome::Done));
    assert_eq!(c.client.take_outcome(0, request), None);
}
