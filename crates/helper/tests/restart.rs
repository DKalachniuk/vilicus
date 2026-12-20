#![cfg(windows)]
//! A restart of the background part: sessions run in their session hosts, which keep them
//! while one hub shuts down and bring them back to the next. In-process hosts on a scratch
//! pipe, markers in a temp folder; the sessions are ended also when an assertion fails (see
//! `TestHub`'s drop).

#[allow(dead_code)] // each test file uses only part of it
mod common;

use std::time::Duration;

use common::*;
use vilicus_helper::{
    HubConfig, channel,
    hosts::{HostLauncher, HostsConfig},
    shell::default_shell,
};
use vilicus_protocol::{ClientMsg, FEATURE_WORKSPACE_RESTORE, ServerMsg, SessionStatus};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sessions_survive_a_restart_of_the_background_part() {
    let temp = tempfile::tempdir().unwrap();
    let hosts = HostsConfig {
        pipe: channel::scratch_pipe_name("restart"),
        markers: Some(temp.path().join("hosts")),
        launcher: HostLauncher::InProcess,
    };
    let config = || HubConfig {
        token: TOKEN.into(),
        hostname: "test-host".into(),
        shell: default_shell(),
        hosts: hosts.clone(),
        ..Default::default()
    };

    let first = TestHub::new(config());
    let (addr, server) = serve_on_any_port(&first).await;
    let mut ws = connect(addr, TOKEN).await;
    let started = spawn(&mut ws, "Write-Output survivor").await;
    // The shell is up before the restart.
    attach_until(&mut ws, started.id, 100, 30, |row| row == "survivor").await;

    first.shutdown();
    server.abort();
    // The next background part, on the same pipe and markers. Made before any assertion, so
    // its drop ends the session whatever fails.
    let second = TestHub::new(config());
    let (addr, _server) = serve_on_any_port(&second).await;
    assert!(
        ends_within(&mut ws, TIMEOUT).await,
        "the first hub's clients are disconnected"
    );
    assert_eq!(second.wait_for_hosts(Duration::from_secs(5)), (1, 1));

    let (mut ws, _) = connect_with_features(addr, TOKEN, &[FEATURE_WORKSPACE_RESTORE]).await;
    let listed = sessions_until(&mut ws, |s| s.iter().any(|s| s.id == started.id), TIMEOUT)
        .await
        .expect("the session is listed again");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].command, started.command);
    assert_eq!(listed[0].started_at, started.started_at);
    assert_eq!(listed[0].status, SessionStatus::Running);
    assert!(
        recv_until(
            &mut ws,
            |m| matches!(m, ServerMsg::WorkspaceRestore { offer: Some(_) }),
            Duration::from_millis(200),
        )
        .await
        .is_none(),
        "a surviving host does not need a restore decision"
    );

    let mut view = attach_until(&mut ws, started.id, 100, 30, |row| row == "survivor").await;
    send(
        &mut ws,
        ClientMsg::Input {
            id: started.id,
            data: b"echo after\r".to_vec(),
        },
    )
    .await;
    assert!(
        watch_until(
            &mut ws,
            &mut view,
            started.id,
            |row| row == "after",
            TIMEOUT
        )
        .await,
        "the session takes input after the restart; rows: {:?}",
        view.rows()
    );
    assert_eq!(second.end_all(), 1);
}
