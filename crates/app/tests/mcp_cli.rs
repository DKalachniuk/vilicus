#![cfg(windows)]
//! `vilicus mcp` as Claude Code runs it: the exe with its stdin and stdout piped, one JSON-RPC
//! line each way. `APPDATA` and `LOCALAPPDATA` point at a fresh temp folder, so the real
//! profile is never read or written: with no `helper.toml` it reaches no background part
//! (without a token it tries none); with one written by the test, it reaches the test's own
//! in-process background part on a scratch loopback port.

use std::{
    io::{BufRead, BufReader, Write},
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::{Arc, mpsc},
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use vilicus_helper::{
    Hub, HubConfig, channel, claude::ClaudeConfig, hub::SpawnRequest, shell::default_shell,
};
use vilicus_protocol::{ClaudeRole, ClaudeSpawn, ProjectInfo, Uuid};

const WAIT: Duration = Duration::from_secs(30);

/// Ends the process if the test fails before it exits.
struct Killed(Child);

impl Drop for Killed {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn the_exe_answers_over_stdio_and_writes_no_helper_toml() {
    let dir = tempfile::tempdir().unwrap();
    let roaming = dir.path().join("Roaming");
    let local = dir.path().join("Local");
    let mut process = Killed(
        Command::new(env!("CARGO_BIN_EXE_vilicus"))
            .args(["mcp", "--project", "Acme"])
            .env("APPDATA", &roaming)
            .env("LOCALAPPDATA", &local)
            .env_remove("VILICUS_SESSION")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("vilicus mcp starts"),
    );
    let mut stdin = process.0.stdin.take().unwrap();
    let stdout = process.0.stdout.take().unwrap();
    let (lines, out) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            if lines.send(line).is_err() {
                return;
            }
        }
    });

    let initialize = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "tests", "version": "1"}
        }
    });
    let initialized = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
    let list = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"});
    for msg in [initialize, initialized, list] {
        writeln!(stdin, "{msg}").unwrap();
    }
    stdin.flush().unwrap();

    // Every line out is a JSON-RPC object; the two answers come.
    let mut answers: Vec<Value> = Vec::new();
    let deadline = Instant::now() + WAIT;
    while answers.len() < 2 {
        let left = deadline.saturating_duration_since(Instant::now());
        let line = out
            .recv_timeout(left)
            .expect("both answers in time")
            .unwrap();
        let msg: Value =
            serde_json::from_str(&line).unwrap_or_else(|e| panic!("not JSON ({e}): {line}"));
        assert!(msg.is_object(), "{line}");
        assert_eq!(msg["jsonrpc"], "2.0", "{line}");
        answers.push(msg);
    }
    assert_eq!(answers[0]["id"], 1);
    assert_eq!(answers[0]["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(answers[0]["result"]["serverInfo"]["name"], "vilicus");
    assert_eq!(answers[1]["id"], 2);
    let names: Vec<&str> = (answers[1]["result"]["tools"].as_array())
        .expect("tools")
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "list_sessions",
            "read_session",
            "start_session",
            "send",
            "set_task_repeat",
            "end_session",
            "post",
            "read_feed",
            "post_summary",
            "tell_root",
            "get_project",
            "read_diagnostics",
            "read_automation_context",
            "record_automation_analysis",
            "list_schedules",
            "create_schedule",
            "update_schedule",
            "delete_schedule",
            "run_schedule",
        ]
    );

    // Its input closed, it exits; nothing more was written but JSON-RPC.
    drop(stdin);
    let deadline = Instant::now() + WAIT;
    let status = loop {
        if let Some(status) = process.0.try_wait().unwrap() {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "it didn't exit after its input closed"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(status.success(), "{status}");
    for line in out.try_iter() {
        let line = line.unwrap();
        let msg: Value =
            serde_json::from_str(&line).unwrap_or_else(|e| panic!("not JSON ({e}): {line}"));
        assert_eq!(msg["jsonrpc"], "2.0", "{line}");
    }
    assert!(
        !roaming.join("vilicus").join("helper.toml").exists(),
        "it wrote a helper.toml"
    );
    assert!(
        !roaming.join("vilicus").exists(),
        "it made %APPDATA%\\vilicus"
    );
}

/// Ends every session of the hub when the test ends, failed or not.
struct Ends(Arc<Hub>);

impl Drop for Ends {
    fn drop(&mut self) {
        self.0.end_all();
    }
}

/// A Claude worker of `task` in Acme on `hub`.
fn worker(hub: &Hub, task: &str) -> Uuid {
    let spawn = ClaudeSpawn {
        skip_permissions: true,
        prompt: None,
        args: String::new(),
        from: None,
    };
    let request = SpawnRequest {
        cols: 100,
        rows: 30,
        project: Some("Acme".into()),
        task: Some(task.into()),
        claude: Some(spawn),
        role: ClaudeRole::Worker,
        ..Default::default()
    };
    hub.spawn(request).unwrap().id
}

/// The lines of `from`, as they come, on a channel.
fn lines_of(from: impl std::io::Read + Send + 'static) -> mpsc::Receiver<String> {
    let (lines, out) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(from).lines() {
            let Ok(line) = line else { return };
            if lines.send(line).is_err() {
                return;
            }
        }
    });
    out
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_managed_worker_can_use_only_its_own_role_and_credential() {
    const TOKEN: &str = "test-token-0123456789abcdef";
    let dir = tempfile::tempdir().unwrap();
    let roaming = dir.path().join("Roaming");
    let local = dir.path().join("Local");
    // This computer's background part, as `helper.toml` names it, with Claude sessions running
    // `Start-Sleep 600` (never `claude`) on a scratch hook pipe.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let claude = ClaudeConfig {
        // Capture this scratch worker's launch credential for its stdio client.
        command_override: Some(r#"[IO.File]::WriteAllText((Join-Path (Get-Location) ($env:VILICUS_SESSION + '.test-key')), $env:VILICUS_MCP_KEY); Start-Sleep 600"#.into()),
        claude_exe: "vilicus-test-no-such-claude".into(),
        ..ClaudeConfig::new(
            dir.path().join("claude"),
            channel::scratch_pipe_name("mcp-cli-hooks"),
            PathBuf::from("not-run.exe"),
        )
    };
    let hub = Hub::new(HubConfig {
        token: TOKEN.into(),
        hostname: "rog".into(),
        shell: default_shell(),
        claude: Some(claude),
        ..Default::default()
    });
    let _ends = Ends(hub.clone());
    let folder = dir.path().join("Acme");
    std::fs::create_dir_all(&folder).unwrap();
    let acme = ProjectInfo {
        description: String::new(),
        name: "Acme".into(),
        color: "#7C6CF2".into(),
        folder: folder.to_string_lossy().into_owned(),
        direnv: false,
    };
    hub.set_project(acme, None).unwrap();
    let served = hub.clone();
    let server = tokio::spawn(async move {
        let _ = vilicus_helper::serve(listener, served).await;
    });
    std::fs::create_dir_all(roaming.join("vilicus")).unwrap();
    let toml = format!("token = \"{TOKEN}\"\nlisten = \"{addr}\"\n");
    std::fs::write(roaming.join("vilicus").join("helper.toml"), toml).unwrap();

    let own = worker(&hub, "Mine");
    let key_file = folder.join(format!("{own}.test-key"));
    let deadline = Instant::now() + WAIT;
    let key = loop {
        if let Ok(key) = std::fs::read_to_string(&key_file)
            && !key.is_empty()
        {
            break key;
        }
        assert!(
            Instant::now() < deadline,
            "worker did not receive its credential"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let launch = |role: &[&str], key: &str| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_vilicus"));
        cmd.arg("mcp")
            .args(role)
            .env("APPDATA", &roaming)
            .env("LOCALAPPDATA", &local)
            .env("VILICUS_SESSION", own.to_string())
            .env("VILICUS_MCP_KEY", key)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd
    };
    let wrong = launch(&["--root"], &Uuid::new_v4().to_string())
        .output()
        .unwrap();
    assert!(!wrong.status.success());
    assert!(wrong.stdout.is_empty());
    assert!(String::from_utf8_lossy(&wrong.stderr).contains("invalid session credential"));

    for (role, tool, denied, isolated) in [
        (vec!["--worker"], "get_project", false, false),
        (vec!["--worker"], "get_project", false, true),
        (vec!["--project", "Acme"], "list_sessions", true, false),
        (vec!["--root"], "list_projects", true, false),
    ] {
        let mut cmd = launch(&role, &key);
        if isolated {
            cmd.env("APPDATA", dir.path().join("unconfigured"))
                .arg("--test-config")
                .arg(roaming.join("vilicus/helper.toml"));
        }
        let mut process = Killed(cmd.spawn().unwrap());
        let mut stdin = process.0.stdin.take().unwrap();
        let out = lines_of(process.0.stdout.take().unwrap());

        let mut written: Vec<String> = Vec::new();
        let mut ask = |id: u64, method: &str, params: Value| -> Value {
            let msg = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
            writeln!(stdin, "{msg}").unwrap();
            stdin.flush().unwrap();
            let deadline = Instant::now() + WAIT;
            loop {
                let left = deadline.saturating_duration_since(Instant::now());
                let line = out.recv_timeout(left).expect("an answer in time");
                written.push(line.clone());
                let msg: Value = serde_json::from_str(&line).unwrap();
                if msg["id"] == id {
                    return msg;
                }
            }
        };
        let init = json!({"protocolVersion": "2025-06-18", "capabilities": {}});
        ask(1, "initialize", init);

        let call = json!({"name": tool, "arguments": {}});
        let answer = ask(2, "tools/call", call);
        assert_eq!(answer["result"]["isError"], denied, "{answer}");
        let result = answer["result"]["content"][0]["text"].as_str().unwrap();
        if denied {
            assert!(result.contains("role"), "{result}");
        } else {
            let project: Value = serde_json::from_str(result).unwrap();
            assert_eq!(project["name"], "Acme");
        }

        // Stdout carried nothing but JSON-RPC.
        drop(ask);
        drop(stdin);
        let deadline = Instant::now() + WAIT;
        while process.0.try_wait().unwrap().is_none() {
            assert!(Instant::now() < deadline, "it didn't exit");
            std::thread::sleep(Duration::from_millis(50));
        }
        written.extend(out.try_iter());
        for line in written {
            let msg: Value =
                serde_json::from_str(&line).unwrap_or_else(|e| panic!("not JSON ({e}): {line}"));
            assert_eq!(msg["jsonrpc"], "2.0", "{line}");
        }
    }
    server.abort();
}
