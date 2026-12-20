//! Run a second helper against a copy of the durable state with no surviving hosts.
#[allow(dead_code)]
mod common;

use common::*;
use std::{fs, path::Path, time::Duration};
use vilicus_helper::{HubConfig, hosts::HostsConfig, hub::SpawnRequest, shell::default_shell};
use vilicus_protocol::{
    ClientMsg, FEATURE_WORKSPACE_RESTORE, ProjectInfo, RestoreOffer, ServerMsg,
};

fn config(root: &Path, markers: &Path) -> HubConfig {
    HubConfig {
        token: TOKEN.into(),
        shell: default_shell(),
        projects_file: Some(root.join("projects.toml")),
        hosts: HostsConfig {
            markers: Some(markers.into()),
            ..Default::default()
        },
        ..Default::default()
    }
}

async fn get_offer(ws: &mut Ws) -> RestoreOffer {
    let Some(ServerMsg::WorkspaceRestore { offer: Some(offer) }) = recv_until(
        ws,
        |m| matches!(m, ServerMsg::WorkspaceRestore { offer: Some(_) }),
        TIMEOUT,
    )
    .await
    else {
        panic!("missing restore prompt")
    };
    offer
}

async fn decide(ws: &mut Ws, offer: &RestoreOffer, restore: bool, request: u64) -> ServerMsg {
    send(
        ws,
        ClientMsg::DecideRestore {
            offer: offer.id,
            restore,
            request,
        },
    )
    .await;
    recv_until(
        ws,
        |m| {
            matches!(m, ServerMsg::Ok { request: r } if *r == request)
                || matches!(m, ServerMsg::Error { request: Some(r), .. } if *r == request)
        },
        TIMEOUT,
    )
    .await
    .unwrap()
}

/// Boot from two saved agent recipes and one unavailable directory. The working agents
/// receive the native resume arguments, and only the failed entry is offered again.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resumes_the_exact_conversations_and_can_discard_only_the_failed_remainder() {
    use vilicus_helper::{channel, claude::ClaudeConfig};
    use vilicus_protocol::{AgentProvider, ClaudeSpawn};

    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let markers = dir.join("cold");
    let original = dir.join("original");
    let saved = original.with_added_extension("workspace");
    let cold_files = markers.with_added_extension("workspace");
    fs::create_dir(&cold_files).unwrap();
    let fake = env!("CARGO_BIN_EXE_fake_claude");
    let codex = dir.join("codex.exe");
    fs::copy(fake, &codex).unwrap();
    let settings = |hosts: &Path| {
        let mut cfg = config(dir, hosts);
        cfg.claude = Some(ClaudeConfig {
            claude_exe: fake.into(),
            codex_exe: codex.display().to_string(),
            hook_args: vec!["--fake-hook".into()],
            ..ClaudeConfig::new(
                dir.join("agents"),
                channel::scratch_pipe_name("restore-hooks"),
                codex.clone(),
            )
        });
        cfg
    };

    let first = TestHub::new(settings(&original));
    let mut logs = Vec::new();
    for (provider, name) in [
        (AgentProvider::Claude, "claude"),
        (AgentProvider::Codex, "codex"),
    ] {
        let log = dir.join(format!("{name}.log"));
        let session = first
            .spawn(SpawnRequest {
                provider,
                cols: 100,
                rows: 25,
                cwd: Some(dir.display().to_string()),
                claude: Some(ClaudeSpawn {
                    skip_permissions: true,
                    prompt: Some("original prompt".into()),
                    from: None,
                    args: format!(r#"--model example --fake-log "{}""#, log.display()),
                }),
                ..Default::default()
            })
            .unwrap();
        let resume = tokio::time::timeout(TIMEOUT, async {
            loop {
                let snapshot: serde_json::Value =
                    serde_json::from_slice(&fs::read(saved.join("workspace.json")).unwrap())
                        .unwrap();
                if let Some(resume) = snapshot[session.id.to_string()]["agent"]["resume"].as_str() {
                    break resume.to_owned();
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("saved the provider's conversation from its hook");
        logs.push((name, log, resume));
    }

    let missing = dir.join("missing");
    fs::create_dir(&missing).unwrap();
    first
        .spawn(SpawnRequest {
            cwd: Some(missing.display().to_string()),
            cols: 80,
            rows: 24,
            ..Default::default()
        })
        .unwrap();
    fs::copy(
        saved.join("workspace.json"),
        cold_files.join("workspace.json"),
    )
    .unwrap();
    first.end_all();
    first.shutdown();
    fs::remove_dir(&missing).unwrap();
    for (_, file, _) in &logs {
        fs::remove_file(file).unwrap();
    }
    let hub = TestHub::new(settings(&markers));
    hub.wait_for_hosts(Duration::ZERO);
    let (addr, _server) = serve_on_any_port(&hub).await;
    let (mut ws, _) = connect_with_features(addr, TOKEN, &[FEATURE_WORKSPACE_RESTORE]).await;
    let offer = get_offer(&mut ws).await;
    assert_eq!(offer.sessions.len(), 3);
    assert!(
        matches!(decide(&mut ws, &offer, true, 1).await, ServerMsg::Error { message, .. } if message.contains("missing"))
    );
    for (provider, file, resume) in logs {
        let output = tokio::time::timeout(TIMEOUT, async {
            loop {
                if let Ok(text) = fs::read_to_string(&file)
                    && text.contains(&resume)
                {
                    break text;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("fake provider logged the conversation id");
        let args: Vec<_> = output
            .lines()
            .filter_map(|s| s.strip_prefix("arg: "))
            .collect();
        let (flag, verb) = if provider == "codex" {
            ("--dangerously-bypass-approvals-and-sandbox", "resume")
        } else {
            ("--dangerously-skip-permissions", "--resume")
        };
        assert!(args.contains(&flag));
        assert!(!output.contains("prompt: original prompt"));
        assert!(args.windows(2).any(|w| w == ["--model", "example"]));
        assert!(args.windows(2).any(|w| w == [verb, resume.as_str()]));
    }
    let (mut second, _) = connect_with_features(addr, TOKEN, &[FEATURE_WORKSPACE_RESTORE]).await;
    let remainder = get_offer(&mut second).await;
    assert_eq!(remainder.sessions.len(), 1);
    assert!(
        remainder
            .error
            .as_deref()
            .is_some_and(|e| e.contains("missing"))
    );
    assert!(matches!(
        decide(&mut second, &remainder, false, 2).await,
        ServerMsg::Ok { .. }
    ));
    hub.end_all();
    assert_eq!(
        fs::read_to_string(cold_files.join("workspace.json")).unwrap(),
        "{}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cold_start_asks_before_reopening_a_renamed_task_in_the_last_shell_directory() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let first_dir = root.join("first");
    let cold_dir = root.join("cold");
    let nested = root.join("shell folder's files");
    fs::create_dir(&nested).unwrap();
    let saved = first_dir.with_added_extension("workspace");
    let cold_files = cold_dir.with_added_extension("workspace");
    fs::create_dir(&cold_files).unwrap();
    let first = TestHub::new(config(root, &first_dir));
    first
        .set_project(
            ProjectInfo {
                name: "Work".into(),
                description: String::new(),
                direnv: false,
                folder: root.display().to_string(),
                color: "#AABBCC".into(),
            },
            None,
        )
        .unwrap();
    let shell = first
        .spawn(SpawnRequest {
            project: Some("Work".into()),
            task: Some("Original".into()),
            cols: 80,
            rows: 24,
            ..Default::default()
        })
        .unwrap();
    first.set_task(shell.id, "Renamed").unwrap();
    // A shell that changes directory by typing into it, rather than a launch-time cwd.
    #[cfg(windows)]
    let input = "Set-Location -LiteralPath \"shell folder's files\"\r";
    #[cfg(unix)]
    let input = "cd \"shell folder's files\"\n";
    first.write(shell.id, input.as_bytes().into());
    let cwd_file = format!("{}.cwd", shell.id);
    // PowerShell expands Windows short paths, including the runner's temp directory.
    let expected = fs::canonicalize(&nested).unwrap();
    let saved_cwd = saved.join(&cwd_file);
    tokio::time::timeout(TIMEOUT, async {
        loop {
            let actual = fs::read_to_string(&saved_cwd).and_then(fs::canonicalize);
            if actual.as_deref().ok() == Some(expected.as_path()) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "expected {nested:?}, last saved cwd: {:?}",
            fs::read_to_string(&saved_cwd)
        )
    });
    for name in ["workspace.json", &cwd_file] {
        fs::copy(saved.join(name), cold_files.join(name)).unwrap();
    }
    first.end_all();

    let cold = TestHub::new(config(root, &cold_dir));
    assert_eq!(cold.wait_for_hosts(Duration::ZERO), (0, 0));
    let (addr, _server) = serve_on_any_port(&cold).await;
    let (mut ws, features) = connect_with_features(addr, TOKEN, &[FEATURE_WORKSPACE_RESTORE]).await;
    assert!(features.iter().any(|f| f == FEATURE_WORKSPACE_RESTORE));
    let offer = get_offer(&mut ws).await;
    assert_eq!(offer.sessions, ["Work / Renamed / Shell"]);
    assert!(cold.list().is_empty());
    assert_eq!(cold.projects()[0].name, "Work");
    assert!(matches!(
        decide(&mut ws, &offer, true, 1).await,
        ServerMsg::Ok { .. }
    ));
    // A second window can act on its old prompt without duplicating any work.
    assert!(matches!(
        decide(&mut ws, &offer, true, 2).await,
        ServerMsg::Ok { .. }
    ));
    let restored = cold.list();
    assert_eq!(restored.len(), 1);
    assert_eq!(fs::canonicalize(&restored[0].cwd).unwrap(), expected);
    assert_eq!(restored[0].task.as_deref(), Some("Renamed"));
    assert!(restored[0].command.is_empty());

    assert!(cold.close(restored[0].id));
    assert_eq!(
        fs::read_to_string(cold_files.join("workspace.json")).unwrap(),
        "{}"
    );
}
