#![cfg(windows)]
//! Claude sessions in the hub. `claude` is the fake Claude (`fake_claude.exe`, which is also its
//! own hook with `--fake-hook`), or an overridden command whose events come from
//! `Hub::test_hook_event`. Records, spool and hooks file live in temp folders, pipes are scratch
//! pipes, and every session ends when its test's hub is dropped (see `TestHub`).

#[allow(dead_code)] // each test file uses only part of it
mod common;

use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use common::*;
use tokio::sync::broadcast::error::TryRecvError;
use vilicus_helper::{
    Hub, HubConfig, channel,
    claude::ClaudeConfig,
    hook::{self, HOOK_VERSION, HookFrame},
    hosts::{HostLauncher, HostsConfig},
    hub::SpawnRequest,
    session::StreamItem,
    shell::default_shell,
};
use vilicus_protocol::{
    ClaudeInfo, ClaudeRole, ClaudeSpawn, ClaudeState, HISTORY_LINES, MessageFrom, ProjectInfo,
    SessionStatus, Uuid,
};
use vilicus_term::Screen;

const FAKE: &str = env!("CARGO_BIN_EXE_fake_claude");

#[test]
fn codex_hooks_route_first_prompt_approval_reply_and_abrupt_exit() {
    use vilicus_protocol::AgentProvider;
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("codex user's bin");
    std::fs::create_dir(&folder).unwrap();
    let cli = folder.join("codex.exe");
    std::fs::copy(FAKE, &cli).unwrap();
    let mut config = hub_config(dir.path());
    let runtime = config.claude.as_mut().unwrap();
    runtime.codex_exe = cli.display().to_string();
    runtime.hook_exe = cli;
    let hub = TestHub::new(config);
    hub.set_project(
        ProjectInfo {
            description: String::new(),
            name: "Acme".into(),
            folder: dir.path().display().to_string(),
            color: "#7C6CF2".into(),
            direnv: false,
        },
        None,
    )
    .unwrap();
    let id = hub
        .spawn(SpawnRequest {
            project: Some("Acme".into()),
            task: Some("Codex worker".into()),
            provider: AgentProvider::Codex,
            cols: 100,
            rows: 30,
            claude: Some(ClaudeSpawn {
                skip_permissions: false,
                prompt: Some("hello Codex".into()),
                args: format!(
                    "--fake-ask --fake-die-after 1 --fake-log \"{}\"",
                    dir.path().join("argv.log").display()
                ),
                from: None,
            }),
            ..Default::default()
        })
        .unwrap()
        .id;
    let wait = |wanted| {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let session = hub.list().into_iter().find(|s| s.id == id).unwrap();
            assert!(session.claude.is_none());
            if let Some(info) = session.codex.as_ref()
                && info.state == wanted
            {
                return info.clone();
            }
            if Instant::now() >= deadline {
                let snapshot = hub.attach(id, 100, 30).map(|(_, a)| {
                    Screen::from_snapshot(a.cols, a.rows, HISTORY_LINES, &a.snapshot)
                        .vt()
                        .contents()
                });
                let log = std::fs::read_to_string(dir.path().join("argv.log"));
                panic!("never {wanted:?}: {:?} {snapshot:?} {log:?}", session.codex);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    let waiting = wait(ClaudeState::Waiting);
    assert!(waiting.waiting.unwrap().contains("Bash"));
    let queued = hub
        .queue_message(
            id,
            MessageFrom::Controller {
                project: "Acme".into(),
            },
            "later".into(),
            true,
        )
        .unwrap();
    assert_eq!(wait(ClaudeState::Waiting).queued[0].id, queued);
    assert!(hub.write(id, b"y\r".to_vec()));
    let ended = wait(ClaudeState::Ended);
    assert_eq!(ended.turns, 1);
    assert_eq!(
        ended.last_reply.as_deref(),
        Some("fake reply to: hello Codex")
    );
    assert!(ended.queued.is_empty());
    assert!(
        dir.path()
            .join(format!("claude/codex-sessions/{id}.json"))
            .exists()
    );
    assert!(
        !dir.path()
            .join(format!("claude/sessions/{id}.json"))
            .exists()
    );
}

/// Claude sessions run the fake in `<dir>\claude`, stuck after 1 s without a SessionStart.
fn claude_config(dir: &Path) -> ClaudeConfig {
    ClaudeConfig {
        claude_exe: FAKE.into(),
        hook_args: vec!["--fake-hook".into()],
        stuck_after: Duration::from_secs(1),
        ..ClaudeConfig::new(
            dir.join("claude"),
            channel::scratch_pipe_name("hooks"),
            PathBuf::from(FAKE),
        )
    }
}

fn hub_config(dir: &Path) -> HubConfig {
    HubConfig {
        token: TOKEN.into(),
        hostname: "test-host".into(),
        shell: default_shell(),
        claude: Some(claude_config(dir)),
        ..Default::default()
    }
}

/// A Claude session, permissions skipped, with `args` for `claude` (the fake's flags).
fn claude(args: &str) -> SpawnRequest {
    SpawnRequest {
        cols: 100,
        rows: 30,
        claude: Some(ClaudeSpawn {
            skip_permissions: true,
            prompt: None,
            args: args.into(),
            from: None,
        }),
        ..Default::default()
    }
}

/// The fake's flag to log its arguments and prompts to `file`.
fn log_to(file: &Path) -> String {
    format!("--fake-log '{}'", file.display())
}

/// Session `id`'s Claude info, once it satisfies `pred`; panics after `limit`.
fn claude_until(
    hub: &Hub,
    id: Uuid,
    limit: Duration,
    what: &str,
    pred: impl Fn(&ClaudeInfo) -> bool,
) -> ClaudeInfo {
    let deadline = Instant::now() + limit;
    loop {
        let info = hub.list().into_iter().find(|s| s.id == id);
        if let Some(claude) = info.as_ref().and_then(|s| s.claude.as_ref())
            && pred(claude)
        {
            return claude.clone();
        }
        assert!(Instant::now() < deadline, "never {what}: {info:?}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn idle(hub: &Hub, id: Uuid) -> ClaudeInfo {
    claude_until(hub, id, TIMEOUT, "idle", |c| c.state == ClaudeState::Idle)
}

/// Waits until session `id`'s screen shows `text` (so typed input reaches the program that
/// shows it, not the shell before it).
fn screen_shows(hub: &Hub, id: Uuid, text: &str) {
    let (_, attachment) = hub.attach(id, 100, 30).expect("a snapshot");
    let mut screen = Screen::from_snapshot(
        attachment.cols,
        attachment.rows,
        HISTORY_LINES,
        &attachment.snapshot,
    );
    let mut rx = attachment.rx;
    let deadline = Instant::now() + TIMEOUT;
    while !screen.vt().contents().contains(text) {
        match rx.try_recv() {
            Ok(StreamItem::Output(data)) => {
                screen.process(&data);
            }
            Ok(StreamItem::Resized { cols, rows }) => screen.resize(cols, rows),
            Err(TryRecvError::Empty) => {
                assert!(
                    Instant::now() < deadline,
                    "the screen never showed {text:?}: {}",
                    screen.vt().contents()
                );
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => panic!("the stream ended ({e}): {}", screen.vt().contents()),
        }
    }
}

#[test]
fn a_claude_session_starts_then_idles() {
    let dir = tempfile::tempdir().unwrap();
    let hub = TestHub::new(hub_config(dir.path()));
    let log = dir.path().join("fake.log");
    let started = hub.spawn(claude(&log_to(&log))).unwrap();
    let claude = started
        .claude
        .clone()
        .expect("a Claude session has Claude info");
    assert_eq!(
        (claude.state, claude.role),
        (ClaudeState::Starting, ClaudeRole::Worker)
    );
    let listed = hub.list().into_iter().find(|s| s.id == started.id).unwrap();
    assert_eq!(listed.claude.map(|c| c.state), Some(ClaudeState::Starting));

    idle(&hub, started.id);
    let spool = dir.path().join("claude").join("spool");
    assert!(
        !spool.exists(),
        "the hook went over the pipe, not the spool"
    );
    let log = std::fs::read_to_string(&log).unwrap();
    let hooks = dir.path().join("claude").join("hooks.json");
    for arg in [
        "--dangerously-skip-permissions".to_owned(),
        "--settings".to_owned(),
        hooks.display().to_string(),
    ] {
        assert!(log.lines().any(|l| l == format!("arg: {arg}")), "{log}");
    }
}

#[test]
fn a_session_that_never_starts_is_stuck_until_answered() {
    let dir = tempfile::tempdir().unwrap();
    let hub = TestHub::new(hub_config(dir.path()));
    let id = hub.spawn(claude("--fake-trust")).unwrap().id;
    let stuck = claude_until(&hub, id, TIMEOUT, "stuck", |c| c.stuck);
    assert_eq!(stuck.state, ClaudeState::Starting);

    screen_shows(&hub, id, "Trust this folder? 1 = yes");
    assert!(hub.write(id, b"1\r".to_vec()));
    let started = idle(&hub, id);
    assert!(!started.stuck, "{started:?}");
}

#[test]
fn claude_dying_without_session_end_ends_it() {
    let dir = tempfile::tempdir().unwrap();
    let hub = TestHub::new(hub_config(dir.path()));
    let id = hub.spawn(claude("--fake-die-after 1")).unwrap().id;
    idle(&hub, id);
    assert!(hub.write(id, b"go\r".to_vec()));
    let ended = claude_until(&hub, id, Duration::from_secs(5), "ended", |c| {
        c.state == ClaudeState::Ended
    });
    assert_eq!(ended.turns, 1, "the turn before the end counts: {ended:?}");
    let session = hub.list().into_iter().find(|s| s.id == id).unwrap();
    assert_eq!(session.status, SessionStatus::Running, "the shell stays");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plain_sessions_have_no_claude_info_but_know_their_id() {
    let dir = tempfile::tempdir().unwrap();
    let (addr, hub) = start_with(hub_config(dir.path())).await;
    let mut ws = connect(addr, TOKEN).await;
    let session = spawn(&mut ws, r#"Write-Output "s:<$env:VILICUS_SESSION>""#).await;
    assert_eq!(session.claude, None);
    let expected = format!("s:<{}>", session.id);
    attach_until(&mut ws, session.id, 100, 30, |row| row == expected).await;
    assert!(hub.list().iter().all(|s| s.claude.is_none()));
}

#[test]
fn turns_are_read_back_also_after_close() {
    let dir = tempfile::tempdir().unwrap();
    let hub = TestHub::new(hub_config(dir.path()));
    let id = hub.spawn(claude("")).unwrap().id;
    idle(&hub, id);
    let asked = unix_ms();
    assert!(hub.write(id, b"hello\r".to_vec()));
    claude_until(&hub, id, TIMEOUT, "answered", |c| c.turns == 1);
    assert!(hub.close(id));
    assert!(hub.list().iter().all(|s| s.id != id));

    let sessions = hub.turns(None, Some(id), None);
    assert_eq!(sessions.len(), 1, "{sessions:?}");
    assert_eq!(sessions[0].id, id);
    let turns = &sessions[0].turns;
    assert_eq!(turns.len(), 1, "{turns:?}");
    assert_eq!(turns[0].prompt, "hello");
    assert_eq!(turns[0].reply.as_deref(), Some("fake reply to: hello"));
    assert_eq!(turns[0].from, MessageFrom::You { about: None });
    assert!(turns[0].asked_at >= asked && turns[0].answered_at >= Some(turns[0].asked_at));
    // Only turns asked at or after `since`.
    assert!(
        hub.turns(None, Some(id), Some(turns[0].asked_at + 1))[0]
            .turns
            .is_empty()
    );
    assert_eq!(hub.turns(None, Some(Uuid::new_v4()), None), vec![]);
}

#[test]
fn a_turns_answer_keeps_a_sessions_newest_50() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = hub_config(dir.path());
    cfg.claude.as_mut().unwrap().command_override = Some("Start-Sleep 600".into());
    let hub = TestHub::new(cfg);
    let id = hub.spawn(claude("")).unwrap().id;
    let event = |json: serde_json::Value| hub.test_hook_event(id, json);
    event(serde_json::json!({"hook_event_name": "SessionStart", "session_id": "s"}));
    for n in 0..55 {
        let prompt = format!("turn {n}");
        event(serde_json::json!({"hook_event_name": "UserPromptSubmit", "prompt": prompt}));
        event(serde_json::json!({"hook_event_name": "Stop", "last_assistant_message": "ok"}));
    }
    let sessions = hub.turns(None, Some(id), None);
    let prompts: Vec<&str> = sessions[0]
        .turns
        .iter()
        .map(|t| t.prompt.as_str())
        .collect();
    assert_eq!(prompts.len(), 50);
    assert_eq!((prompts[0], prompts[49]), ("turn 5", "turn 54"));
}

/// Unix milliseconds now.
fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restarted_hub_reads_the_spool_and_keeps_its_records() {
    let temp = tempfile::tempdir().unwrap();
    let hosts = HostsConfig {
        pipe: channel::scratch_pipe_name("claude-restart"),
        markers: Some(temp.path().join("hosts")),
        launcher: HostLauncher::InProcess,
    };
    let claude_cfg = ClaudeConfig {
        command_override: Some("Start-Sleep 600".into()),
        ..claude_config(temp.path())
    };
    let config = || HubConfig {
        hosts: hosts.clone(),
        claude: Some(claude_cfg.clone()),
        ..hub_config(temp.path())
    };

    let first = TestHub::new(config());
    // S1 works on a prompt; S2 never started, its first prompt still queued.
    let s1 = first.spawn(claude("")).unwrap().id;
    let applied = first.test_hook_event(
        s1,
        serde_json::json!({"hook_event_name": "UserPromptSubmit", "prompt": "build it"}),
    );
    let s2 = first
        .spawn(SpawnRequest {
            claude: Some(ClaudeSpawn {
                skip_permissions: true,
                prompt: Some("first prompt".into()),
                args: String::new(),
                from: None,
            }),
            ..claude("")
        })
        .unwrap()
        .id;
    claude_until(&first, s1, TIMEOUT, "working", |c| {
        c.state == ClaudeState::Working
    });

    // The sessions keep running in their hosts.
    first.shutdown();
    // Hooks that fired meanwhile went to the spool: S1's Stop, and a frame applied already.
    let spool = temp.path().join("claude").join("spool");
    let frame = |frame: Uuid, event: serde_json::Value| HookFrame {
        version: HOOK_VERSION,
        frame,
        session: s1,
        pid: 0,
        created: 0,
        event,
    };
    hook::spool(
        &spool,
        &frame(
            Uuid::new_v4(),
            serde_json::json!({"hook_event_name": "Stop", "last_assistant_message": "built"}),
        ),
    )
    .unwrap();
    hook::spool(
        &spool,
        &frame(
            applied,
            serde_json::json!({"hook_event_name": "UserPromptSubmit", "prompt": "build it"}),
        ),
    )
    .unwrap();
    // The next background part, on the same pipe, markers and folder. Made before any
    // assertion, so its drop ends the sessions whatever fails.
    let second = TestHub::new(config());
    assert_eq!(second.wait_for_hosts(Duration::from_secs(5)), (2, 2));

    let sessions = second.turns(None, Some(s1), None);
    assert_eq!(sessions.len(), 1, "{sessions:?}");
    let turns = &sessions[0].turns;
    assert_eq!(
        turns.len(),
        1,
        "the frame applied before counts once: {turns:?}"
    );
    assert_eq!(
        (turns[0].prompt.as_str(), turns[0].reply.as_deref()),
        ("build it", Some("built"))
    );
    let listed = second.list();
    let claude_of = |id: Uuid| {
        listed
            .iter()
            .find(|s| s.id == id)
            .and_then(|s| s.claude.clone())
            .unwrap_or_else(|| panic!("{id} has no Claude info: {listed:?}"))
    };
    let one = claude_of(s1);
    assert_eq!((one.state, one.turns), (ClaudeState::Idle, 1));
    let two = claude_of(s2);
    assert_eq!(two.state, ClaudeState::Starting);
    assert_eq!(two.queued.len(), 1, "{two:?}");
    assert_eq!(two.queued[0].preview, "first prompt");
    assert_eq!(two.queued[0].from, MessageFrom::You { about: None });
    assert!(
        std::fs::read_dir(&spool).unwrap().next().is_none(),
        "the spool is emptied"
    );
}

/// The state saved in session `id`'s record (what the next background part reads).
fn saved_state(dir: &Path, id: Uuid) -> String {
    let file = dir
        .join("claude")
        .join("sessions")
        .join(format!("{id}.json"));
    let record: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    record["state"].as_str().unwrap().to_owned()
}

#[test]
fn records_of_sessions_that_never_came_back_end_after_the_start_up_wait() {
    let temp = tempfile::tempdir().unwrap();
    let earlier = HostsConfig {
        pipe: channel::scratch_pipe_name("claude-gone"),
        markers: Some(temp.path().join("hosts")),
        launcher: HostLauncher::InProcess,
    };
    let claude_cfg = ClaudeConfig {
        command_override: Some("Start-Sleep 600".into()),
        ..claude_config(temp.path())
    };
    let first = TestHub::new(HubConfig {
        hosts: earlier.clone(),
        claude: Some(claude_cfg.clone()),
        ..hub_config(temp.path())
    });
    let starting = first.spawn(claude("")).unwrap().id;
    let known = first.spawn(claude("")).unwrap().id;
    first.shutdown();
    // Their hosts look for the earlier pipe, so they never come back to the next background
    // part (on another pipe, no markers): as after a reboot. A hub without Claude sessions on
    // the earlier pipe takes them, and ends them when dropped.
    let _keeper = TestHub::new(HubConfig {
        hosts: earlier,
        claude: None,
        ..hub_config(temp.path())
    });
    // `known` has a `claude` process that still runs (this test's own).
    let me = std::process::id();
    let start = HookFrame {
        version: HOOK_VERSION,
        frame: Uuid::new_v4(),
        session: known,
        pid: me,
        created: hook::process_created(me).unwrap(),
        event: serde_json::json!({"hook_event_name": "SessionStart", "session_id": "s"}),
    };
    hook::spool(&temp.path().join("claude").join("spool"), &start).unwrap();

    let second = TestHub::new(HubConfig {
        claude: Some(claude_cfg),
        ..hub_config(temp.path())
    });
    // Loading ends neither.
    assert_eq!(saved_state(temp.path(), starting), "starting");
    assert_eq!(saved_state(temp.path(), known), "idle");
    assert_eq!(second.wait_for_hosts(Duration::from_secs(5)), (0, 0));
    assert_eq!(saved_state(temp.path(), starting), "ended");
    assert_eq!(saved_state(temp.path(), known), "ended");
}

#[test]
fn reserved_task_names_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let hub = TestHub::new(hub_config(dir.path()));
    hub.set_project(
        ProjectInfo {
            description: String::new(),
            name: "Acme".into(),
            color: "#7C6CF2".into(),
            folder: dir.path().to_string_lossy().into_owned(),
            direnv: false,
        },
        None,
    )
    .unwrap();
    let in_acme = |task: &str| SpawnRequest {
        cols: 100,
        rows: 30,
        project: Some("Acme".into()),
        task: Some(task.into()),
        ..Default::default()
    };
    let e = hub.spawn(in_acme("controller ")).unwrap_err();
    assert_eq!(e.to_string(), "Controller is a reserved task name");

    let id = hub.spawn(in_acme("Login bug")).unwrap().id;
    assert_eq!(
        hub.set_task(id, "Root controller"),
        Err("Root controller is a reserved task name".into())
    );
    assert_eq!(
        hub.list()[0].task.as_deref(),
        Some("Login bug"),
        "the task stays"
    );

    // Vilicus's own controller spawns may use them.
    hub.spawn(SpawnRequest {
        role: ClaudeRole::Controller,
        ..in_acme("Controller")
    })
    .unwrap();
}
