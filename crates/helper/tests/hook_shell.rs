//! A Codex hook whose own shell is gone. Codex runs its hooks through PowerShell, which doesn't
//! wait for a windowed program such as `vilicus.exe`: it exits at once, and the hook can't walk
//! up from its parent to Codex any more. A binary of its own: the test process stands in for the
//! session's shell, which has one Codex.
#![cfg(windows)]

use std::{
    io::Write,
    os::windows::process::CommandExt,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use vilicus_helper::hook::{process_created, take_spool};
use vilicus_protocol::Uuid;

const FAKE: &str = env!("CARGO_BIN_EXE_fake_claude");

/// Ends the process with the test, also when it fails.
struct Ends(Child);

impl Drop for Ends {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn a_codex_hook_whose_shell_is_gone_still_reports() {
    let dir = tempfile::tempdir().unwrap();
    let spool = dir.path().join("spool");
    let codex = dir.path().join("codex.exe");
    let cmd = std::env::var("ComSpec").unwrap();
    std::fs::copy(cmd, &codex).unwrap();
    // Waits for a line that never comes, as the CLI does for its user.
    let codex = Ends(
        Command::new(codex)
            .args(["/d", "/c", "set /p line="])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );

    // `start /b` leaves the hook running with cmd's stdin and exits.
    let mut shell = Command::new("cmd.exe")
        .raw_arg(format!("/d /c start \"\" /b \"{FAKE}\" hook codex"))
        .env("VILICUS_PROVIDER", "codex")
        .env("VILICUS_CODEX_SHELL", std::process::id().to_string())
        .env("VILICUS_SESSION", Uuid::new_v4().to_string())
        .env("VILICUS_SPOOL", &spool)
        .env_remove("VILICUS_HOOKS")
        .env_remove("VILICUS_DIAGNOSTICS")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = shell.stdin.take().unwrap();
    assert!(shell.wait().unwrap().success());
    // The hook reads its event before it looks for Codex, so its parent is gone by then.
    stdin
        .write_all(br#"{"hook_event_name":"UserPromptSubmit","session_id":"s","prompt":"go"}"#)
        .unwrap();
    drop(stdin);

    let until = Instant::now() + Duration::from_secs(5);
    let frame = loop {
        if let Some(frame) = take_spool(&spool).pop() {
            break frame;
        }
        assert!(Instant::now() < until, "the hook dropped its event");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(frame.event["hook_event_name"], "UserPromptSubmit");
    let pid = codex.0.id();
    assert_eq!(
        (frame.pid, Some(frame.created)),
        (pid, process_created(pid))
    );
}
