#![cfg(windows)]
//! `vilicus mcp` driven over an in-memory pipe (`tokio::io::duplex`), one JSON-RPC line at a
//! time, against in-process background parts on scratch loopback ports. Their Claude sessions
//! run `Start-Sleep 600` instead of `claude` (`ClaudeConfig.command_override`; one test starts a
//! `claude` that doesn't exist instead, to see its command line), and their Claude states come
//! from `Hub::test_hook_event`. Records, hooks files, project folders, allowances and membership
//! files live in temp folders, pipes are scratch pipes, and every session ends when its test's
//! `Node` is dropped. A small harness of its own: the helper's `tests/common` can't be imported
//! from another crate, and this one needs only a little of it.

use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, Lines, ReadHalf, WriteHalf},
    net::TcpListener,
    task::JoinHandle,
    time::{Instant, sleep, timeout},
};
use tokio_tungstenite::{accept_async, tungstenite::Message};
use vilicus_client::MachineConfig;
use vilicus_helper::{
    Hub, HubConfig, channel,
    claude::ClaudeConfig,
    hub::SpawnRequest,
    links,
    network::{NetworkConfig, NetworkState, load_or_create, save},
    shell::default_shell,
};
use vilicus_mcp::{Options, Role, serve_with_trace};
use vilicus_protocol::{
    ClaudeInfo, ClaudeRole, ClaudeSpawn, ClaudeState, ControllerSettings, DesktopState,
    FEATURE_CONTROLLERS, FEATURE_PROJECTS, FeedAuthor, FeedKind, MemberInfo, MessageFrom, NewEntry,
    PROTOCOL_VERSION, ProjectInfo, ServerMsg, SessionInfo, Uuid,
};

const TOKEN: &str = "test-token-0123456789abcdef";
/// For waits the brief gives no time for: generous, so a busy machine doesn't fail them.
const WAIT: Duration = Duration::from_secs(20);
/// What the Claude sessions run instead of `claude`.
const SLEEP: &str = "Start-Sleep 600";
const PAUSED: &str = "Controllers are paused; wait until the user resumes them";
/// The helper's own sentence for a message of the wrong size.
const SIZE: &str = "A message must be 1 byte to 16 KiB";
const PROJECT_TOOLS: [&str; 19] = [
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
];
const ROOT_TOOLS: [&str; 15] = [
    "list_projects",
    "create_project",
    "controllers",
    "tell_controller",
    "list_sessions",
    "read_session",
    "read_feed",
    "post",
    "read_diagnostics",
    "read_machine_logs",
    "list_schedules",
    "create_schedule",
    "update_schedule",
    "delete_schedule",
    "run_schedule",
];
/// How soon a report reaches the controller's queue after the change.
const REPORT_WITHIN: Duration = Duration::from_secs(4);

/// One background part under test. Its sessions run in their hosts and outlive the hub, so
/// dropping this ends every session it has, also when the test fails; the controllers that are
/// on are turned off first, so none is started again meanwhile.
struct Node {
    hub: Arc<Hub>,
    addr: SocketAddr,
    server: JoinHandle<()>,
}

impl Drop for Node {
    fn drop(&mut self) {
        self.server.abort();
        for c in self.hub.controllers() {
            if c.settings.on {
                let off = ControllerSettings {
                    on: false,
                    ..c.settings
                };
                let _ = self.hub.set_controller(off);
            }
        }
        self.hub.end_all();
    }
}

/// Claude sessions in `<dir>\claude` on a scratch hook pipe, running `command_override`;
/// without one, a `claude` that no program is.
fn claude_config(dir: &Path, command_override: Option<&str>) -> ClaudeConfig {
    ClaudeConfig {
        command_override: command_override.map(str::to_owned),
        claude_exe: "vilicus-test-no-such-claude".into(),
        // A real path for the helper's executable check. The test binary immediately
        // exits on Codex's CLI arguments, so these tests can inspect the saved command.
        codex_exe: std::env::current_exe()
            .unwrap()
            .to_string_lossy()
            .into_owned(),
        ..ClaudeConfig::new(
            dir.join("claude"),
            channel::scratch_pipe_name("mcp-hooks"),
            PathBuf::from("not-run.exe"),
        )
    }
}

/// A background part named `name` serving on `listener`, with its files in `<dir>\<name>`, the
/// projects Acme and Beta (each in a folder of its own there), Claude sessions running
/// `command_override`, and the network of membership file `network`, if any (nothing links by
/// itself).
async fn start_node(
    dir: &Path,
    name: &str,
    listener: TcpListener,
    network: Option<PathBuf>,
    command_override: Option<&str>,
) -> Node {
    let addr = listener.local_addr().unwrap();
    let own = dir.join(name);
    let hub = Hub::new(HubConfig {
        token: TOKEN.into(),
        hostname: name.into(),
        shell: default_shell(),
        claude: Some(claude_config(&own, command_override)),
        network: network.map(|file| NetworkConfig {
            discovery: None,
            addresses: Some(vec![addr.to_string()]),
            ..NetworkConfig::new(file, addr.port())
        }),
        ..Default::default()
    });
    for (project, color) in [("Acme", "#7C6CF2"), ("Beta", "#3366CC")] {
        let folder = own.join(project);
        std::fs::create_dir_all(&folder).unwrap();
        let info = ProjectInfo {
            description: String::new(),
            name: project.into(),
            color: color.into(),
            folder: folder.to_string_lossy().into_owned(),
            direnv: false,
        };
        hub.set_project(info, None).unwrap();
    }
    let served = hub.clone();
    let server = tokio::spawn(async move {
        let _ = vilicus_helper::serve(listener, served).await;
    });
    Node { hub, addr, server }
}

/// A background part without a network.
async fn node(dir: &Path, command_override: Option<&str>) -> Node {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    start_node(dir, "rog", listener, None, command_override).await
}

/// Membership files in `dir` for `names`, all of one network (the first's id and key), each
/// listing the others at `addrs`. The files and the machine ids, in order.
fn network(dir: &Path, names: &[&str], addrs: &[String]) -> Vec<(PathBuf, Uuid)> {
    let arch = vilicus_build::Arch::current().as_str();
    let mut states: Vec<(PathBuf, NetworkState)> = Vec::new();
    for name in names {
        let file = dir.join(format!("{name}-network.toml"));
        let mut state = load_or_create(&file, name, arch).unwrap();
        if let Some((_, first)) = states.first() {
            state.network_id = first.network_id;
            state.key = first.key.clone();
        }
        states.push((file, state));
    }
    let records: Vec<MemberInfo> = (states.iter().zip(names).zip(addrs))
        .map(|(((_, state), name), addr)| MemberInfo {
            id: state.machine_id,
            name: (*name).to_owned(),
            arch: None,
            addresses: vec![addr.clone()],
            rev: 1,
        })
        .collect();
    for (file, state) in &mut states {
        let others: Vec<MemberInfo> = (records.iter())
            .filter(|m| m.id != state.machine_id)
            .cloned()
            .collect();
        state.merge_at(&others, 1);
        save(file, state).unwrap();
    }
    (states.into_iter())
        .map(|(file, state)| (file, state.machine_id))
        .collect()
}

/// This computer's machine, named `ROG`, for the background part at `addr`.
fn local(addr: SocketAddr) -> MachineConfig {
    vilicus_client::machines::local_machine(Some(&addr.to_string()), TOKEN.into(), "ROG".into())
}

/// A loopback address nothing listens on.
fn dead() -> SocketAddr {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap()
}

fn claude_spawn() -> ClaudeSpawn {
    ClaudeSpawn {
        skip_permissions: true,
        prompt: None,
        args: String::new(),
        from: None,
    }
}

/// A Claude session of `task` in `project` with `role`, started directly on the hub.
fn claude_session(hub: &Hub, project: Option<&str>, task: &str, role: ClaudeRole) -> Uuid {
    hub.spawn(SpawnRequest {
        cols: 100,
        rows: 30,
        project: project.map(str::to_owned),
        task: Some(task.into()),
        claude: Some(claude_spawn()),
        role,
        ..Default::default()
    })
    .unwrap()
    .id
}

/// A Claude worker of `task` in `project`.
fn worker(hub: &Hub, project: &str, task: &str) -> Uuid {
    claude_session(hub, Some(project), task, ClaudeRole::Worker)
}

/// A plain session of `task` in `project` running `command`.
fn plain(hub: &Hub, project: &str, task: &str, command: &str) -> Uuid {
    hub.spawn(SpawnRequest {
        command: command.into(),
        cols: 100,
        rows: 30,
        project: Some(project.into()),
        task: Some(task.into()),
        ..Default::default()
    })
    .unwrap()
    .id
}

fn session(hub: &Hub, id: Uuid) -> Option<SessionInfo> {
    hub.list().into_iter().find(|s| s.id == id)
}

fn claude_of(hub: &Hub, id: Uuid) -> ClaudeInfo {
    session(hub, id)
        .and_then(|s| s.claude)
        .unwrap_or_else(|| panic!("no Claude session {id}"))
}

/// Session `id` is ready, then answers `prompt` with `reply`: one turn.
fn one_turn(hub: &Hub, id: Uuid, prompt: &str, reply: &str) {
    hub.test_hook_event(
        id,
        json!({"hook_event_name": "SessionStart", "session_id": "s"}),
    );
    hub.test_hook_event(
        id,
        json!({"hook_event_name": "UserPromptSubmit", "prompt": prompt}),
    );
    hub.test_hook_event(
        id,
        json!({"hook_event_name": "Stop", "last_assistant_message": reply}),
    );
}

fn acme() -> MessageFrom {
    MessageFrom::Controller {
        project: "Acme".into(),
    }
}

/// A root controller on `hub`, ready; as if the user had typed there, nothing is typed into it
/// for a while, so what is queued for it stays in its queue for the test to see.
fn held_root(hub: &Hub) -> Uuid {
    let root = claude_session(hub, None, "Root controller", ClaudeRole::Root);
    hub.test_hook_event(
        root,
        json!({"hook_event_name": "SessionStart", "session_id": "r"}),
    );
    assert_eq!(claude_of(hub, root).state, ClaudeState::Idle);
    assert!(hub.write(root, Vec::new()));
    root
}

/// A background part that lets this computer in as one with controllers, then never tells the
/// controllers' state (the last of its greeting). Its address.
async fn greets_without_the_pause() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            tokio::spawn(async move {
                let Ok(mut ws) = accept_async(tcp).await else {
                    return;
                };
                // The `auth`.
                if !matches!(ws.next().await, Some(Ok(_))) {
                    return;
                }
                let ok = ServerMsg::AuthOk {
                    hostname: "rog".into(),
                    helper_version: "0".into(),
                    protocol: PROTOCOL_VERSION,
                    desktop: DesktopState::Active,
                    features: vec![FEATURE_PROJECTS.into(), FEATURE_CONTROLLERS.into()],
                    build: None,
                    published: false,
                    arch: None,
                    exe: None,
                    failed_update: None,
                    machine_id: None,
                };
                if ws.send(Message::text(ok.to_json())).await.is_err() {
                    return;
                }
                // Reads on (so pings are answered) until the client goes.
                while let Some(Ok(_)) = ws.next().await {}
            });
        }
    });
    addr
}

/// Acme's controller on `hub`: never ready, so nothing is typed into it and what is queued for
/// it stays in its queue for the test to see.
fn acme_controller(hub: &Hub) -> Uuid {
    claude_session(hub, Some("Acme"), "Controller", ClaudeRole::Controller)
}

/// A Claude worker of `task` in Acme, ready (idle).
fn idle_worker(hub: &Hub, task: &str) -> Uuid {
    let id = worker(hub, "Acme", task);
    hub.test_hook_event(
        id,
        json!({"hook_event_name": "SessionStart", "session_id": "s"}),
    );
    id
}

/// Ready session `id` takes `prompt` and answers `reply`.
fn finish(hub: &Hub, id: Uuid, prompt: &str, reply: &str) {
    hub.test_hook_event(
        id,
        json!({"hook_event_name": "UserPromptSubmit", "prompt": prompt}),
    );
    hub.test_hook_event(
        id,
        json!({"hook_event_name": "Stop", "last_assistant_message": reply}),
    );
}

/// The first 4 hex digits of `id`, as reports name a session.
fn short(id: Uuid) -> String {
    id.to_string()[..4].to_owned()
}

/// What waits in Claude session `id`'s queue on background part `name`, whole (the session's
/// record; a queue's previews are cut to 80 characters): each sender and text, in order.
fn queued_texts(dir: &Path, name: &str, id: Uuid) -> Vec<(MessageFrom, String)> {
    let file = (dir.join(name).join("claude").join("sessions")).join(format!("{id}.json"));
    let record: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    (record["queue"].as_array().expect("a queue").iter())
        .map(|q| {
            let from = serde_json::from_value(q["from"].clone()).unwrap();
            (from, q["text"].as_str().unwrap().to_owned())
        })
        .collect()
}

/// Waits until `check` holds, failing the test after `WAIT`.
async fn eventually(what: &str, check: impl FnMut() -> bool) {
    within(WAIT, what, check).await;
}

/// Waits until `check` holds, failing the test after `limit`.
async fn within(limit: Duration, what: &str, mut check: impl FnMut() -> bool) {
    let deadline = Instant::now() + limit;
    while !check() {
        assert!(Instant::now() < deadline, "{what}: not within {limit:?}");
        sleep(Duration::from_millis(50)).await;
    }
}

/// `vilicus mcp` on an in-memory pipe: this side writes its input and reads its output.
struct Mcp {
    lines: Lines<BufReader<ReadHalf<DuplexStream>>>,
    writer: WriteHalf<DuplexStream>,
    last_id: u64,
    task: JoinHandle<()>,
}

impl Drop for Mcp {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Mcp {
    fn start(role: Role, local: MachineConfig, own_session: Option<Uuid>) -> Mcp {
        Self::with_trace(role, local, own_session, None)
    }

    fn with_trace(
        role: Role,
        local: MachineConfig,
        own_session: Option<Uuid>,
        dir: Option<PathBuf>,
    ) -> Mcp {
        let (ours, theirs) = tokio::io::duplex(1 << 20);
        let (input, output) = tokio::io::split(theirs);
        let options = Options {
            role,
            local,
            own_session,
        };
        let task = tokio::spawn(serve_with_trace(input, output, options, dir));
        let (reader, writer) = tokio::io::split(ours);
        Mcp {
            lines: BufReader::new(reader).lines(),
            writer,
            last_id: 0,
            task,
        }
    }

    /// `vilicus mcp --project Acme` for `node` (as machine `ROG`), its own session `own`,
    /// initialized.
    async fn acme(node: &Node, own: Option<Uuid>) -> Mcp {
        let mut mcp = Mcp::start(Role::Project("Acme".into()), local(node.addr), own);
        mcp.initialize().await;
        mcp
    }

    async fn line(&mut self, line: &str) {
        self.writer
            .write_all(format!("{line}\n").as_bytes())
            .await
            .unwrap();
        self.writer.flush().await.unwrap();
    }

    /// The next line it writes, as JSON.
    async fn next(&mut self) -> Value {
        let line = timeout(WAIT, self.lines.next_line())
            .await
            .expect("an answer in time")
            .unwrap()
            .expect("an answer, not the end");
        serde_json::from_str(&line).unwrap_or_else(|e| panic!("not JSON ({e}): {line}"))
    }

    /// Sends a request and returns the answer with its id (others are skipped).
    async fn request(&mut self, method: &str, params: Value) -> Value {
        self.last_id += 1;
        let id = self.last_id;
        let msg = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        self.line(&msg.to_string()).await;
        loop {
            let answer = self.next().await;
            if answer["id"] == json!(id) {
                return answer;
            }
        }
    }

    async fn notify(&mut self, method: &str) {
        let msg = json!({"jsonrpc": "2.0", "method": method});
        self.line(&msg.to_string()).await;
    }

    async fn initialize(&mut self) {
        let params = json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "tests", "version": "1"}
        });
        let answer = self.request("initialize", params).await;
        assert!(answer["result"].is_object(), "{answer}");
        self.notify("notifications/initialized").await;
    }

    /// Calls tool `name`: its text and whether it is an error.
    async fn call(&mut self, name: &str, args: Value) -> (String, bool) {
        let answer = self
            .request("tools/call", json!({"name": name, "arguments": args}))
            .await;
        let result = &answer["result"];
        let content = result["content"].as_array().expect("content");
        assert_eq!(content.len(), 1, "{answer}");
        assert_eq!(content[0]["type"], "text", "{answer}");
        let text = content[0]["text"].as_str().expect("text").to_owned();
        let is_error = result["isError"].as_bool().expect("isError");
        (text, is_error)
    }

    async fn ok(&mut self, name: &str, args: Value) -> String {
        let (text, is_error) = self.call(name, args).await;
        assert!(!is_error, "{name} failed: {text}");
        text
    }

    async fn err(&mut self, name: &str, args: Value) -> String {
        let (text, is_error) = self.call(name, args).await;
        assert!(is_error, "{name} didn't fail: {text}");
        text
    }

    async fn json(&mut self, name: &str, args: Value) -> Value {
        let text = self.ok(name, args).await;
        serde_json::from_str(&text).unwrap_or_else(|e| panic!("not JSON ({e}): {text}"))
    }

    /// Calls `name` until its answer satisfies `pred` (the background part's lists reach the
    /// tool server a moment after a change); that answer.
    async fn until(
        &mut self,
        name: &str,
        args: Value,
        mut pred: impl FnMut(&str, bool) -> bool,
    ) -> String {
        let deadline = Instant::now() + WAIT;
        loop {
            let (text, is_error) = self.call(name, args.clone()).await;
            if pred(&text, is_error) {
                return text;
            }
            assert!(
                Instant::now() < deadline,
                "{name} never answered as expected; last: {text}"
            );
            sleep(Duration::from_millis(100)).await;
        }
    }

    /// Calls `name` until it succeeds with JSON that satisfies `pred`.
    async fn until_json(
        &mut self,
        name: &str,
        args: Value,
        mut pred: impl FnMut(&Value) -> bool,
    ) -> Value {
        let text = self
            .until(name, args, |text, is_error| {
                !is_error && serde_json::from_str(text).is_ok_and(|v| pred(&v))
            })
            .await;
        serde_json::from_str(&text).unwrap()
    }

    /// Once it lists sessions `ids` idle (so its view of the machines is complete), and a moment
    /// more: the report loop takes that first complete view as its baseline.
    async fn baseline(&mut self, ids: &[Uuid]) {
        self.until_json("list_sessions", json!({}), |list| {
            (ids.iter()).all(|id| row(list, *id).is_some_and(|r| r["state"] == "idle"))
        })
        .await;
        sleep(Duration::from_millis(500)).await;
    }

    /// `vilicus mcp --root` for `node` (as machine `ROG`), initialized.
    async fn root(node: &Node) -> Mcp {
        let mut mcp = Mcp::start(Role::Root, local(node.addr), None);
        mcp.initialize().await;
        mcp
    }
}

/// The row of `list` with id `id`.
fn row(list: &Value, id: Uuid) -> Option<&Value> {
    let id = id.to_string();
    (list.as_array().unwrap().iter()).find(|r| r["id"].as_str() == Some(id.as_str()))
}

fn as_id(value: &Value) -> Uuid {
    value.as_str().expect("an id").parse().expect("a UUID")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn initialize_then_list_tools() {
    // No background part: the tools are listed all the same.
    let mut mcp = Mcp::start(Role::Project("Acme".into()), local(dead()), None);
    let params = json!({
        "protocolVersion": "2025-03-26",
        "capabilities": {},
        "clientInfo": {"name": "claude-code", "version": "2"}
    });
    let mut init = mcp.request("initialize", params).await;
    assert!(
        init["result"]
            .as_object_mut()
            .unwrap()
            .remove("instructions")
            .unwrap()
            .as_str()
            .unwrap()
            .contains("get_project")
    );
    assert_eq!(init["jsonrpc"], "2.0");
    assert_eq!(
        init["result"],
        json!({
            "protocolVersion": "2025-03-26",
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "vilicus", "version": env!("CARGO_PKG_VERSION")}
        })
    );
    mcp.notify("notifications/initialized").await;

    let listed = mcp.request("tools/list", json!({})).await;
    let tools = listed["result"]["tools"].as_array().expect("tools").clone();
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, PROJECT_TOOLS);
    for root in [
        "list_projects",
        "create_project",
        "controllers",
        "tell_controller",
    ] {
        assert!(!names.contains(&root), "{root} is a root tool");
    }
    let required = |name: &str| -> Vec<String> {
        let tool = tools.iter().find(|t| t["name"] == name).unwrap();
        let schema = &tool["inputSchema"];
        assert_eq!(schema["type"], "object", "{name}");
        assert!(!tool["description"].as_str().unwrap().is_empty(), "{name}");
        let required: Vec<String> = (schema["required"].as_array())
            .unwrap_or_else(|| panic!("{name} has no required"))
            .iter()
            .map(|r| r.as_str().unwrap().to_owned())
            .collect();
        for r in &required {
            assert!(schema["properties"].get(r).is_some(), "{name}: {r}");
        }
        required
    };
    let none: Vec<String> = Vec::new();
    assert_eq!(required("list_sessions"), none);
    assert_eq!(required("read_session"), none);
    assert_eq!(required("start_session"), ["task", "prompt"]);
    assert_eq!(required("send"), ["id", "text"]);
    assert_eq!(required("set_task_repeat"), ["id", "minutes"]);
    assert_eq!(required("end_session"), ["id"]);
    assert_eq!(required("post"), ["kind", "text"]);
    assert_eq!(required("read_feed"), none);
    assert_eq!(required("post_summary"), ["text"]);
    assert_eq!(required("tell_root"), ["text"]);
    let post = tools.iter().find(|t| t["name"] == "post").unwrap();
    let schema = &post["inputSchema"]["properties"];
    assert_eq!(
        schema["kind"]["enum"],
        json!(["done", "started", "needs_you", "problem"])
    );
    for optional in ["task", "links", "session"] {
        assert!(schema.get(optional).is_some(), "post: {optional}");
    }
    let read = tools.iter().find(|t| t["name"] == "read_session").unwrap();
    for optional in ["id", "since"] {
        assert!(read["inputSchema"]["properties"].get(optional).is_some());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn garbage_and_unknown_methods_get_errors_and_the_server_goes_on() {
    let mut mcp = Mcp::start(Role::Project("Acme".into()), local(dead()), None);
    mcp.line("this is not JSON").await;
    let answer = mcp.next().await;
    assert_eq!(answer["jsonrpc"], "2.0");
    assert_eq!(answer["id"], Value::Null);
    assert_eq!(answer["error"]["code"], -32700, "{answer}");

    // Blank lines and notifications get no answer: the next line out answers the next request.
    mcp.line("").await;
    mcp.line(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
        .await;
    mcp.line(r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":3}}"#)
        .await;
    mcp.line(r#"{"jsonrpc":"2.0","method":"no/such/notification"}"#)
        .await;
    mcp.line("[1, 2]").await;
    let answer = mcp.next().await;
    assert_eq!(answer["id"], Value::Null);
    assert_eq!(answer["error"]["code"], -32600, "{answer}");

    mcp.line(r#"{"jsonrpc":"2.0","id":"x","method":"no/such/method"}"#)
        .await;
    let answer = mcp.next().await;
    assert_eq!(answer["id"], "x");
    assert_eq!(answer["error"]["code"], -32601, "{answer}");

    // A root tool isn't a project controller's.
    mcp.line(
        r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"list_projects","arguments":{}}}"#,
    )
    .await;
    let answer = mcp.next().await;
    assert_eq!(answer["id"], 5);
    assert_eq!(answer["error"]["code"], -32602, "{answer}");

    mcp.line(r#"{"jsonrpc":"2.0","id":6,"method":"ping"}"#)
        .await;
    let answer = mcp.next().await;
    assert_eq!(answer, json!({"jsonrpc": "2.0", "id": 6, "result": {}}));

    // And it goes on.
    mcp.initialize().await;
    let listed = mcp.request("tools/list", json!({})).await;
    assert_eq!(
        listed["result"]["tools"].as_array().unwrap().len(),
        PROJECT_TOOLS.len()
    );

    // It ends when its input closes.
    mcp.writer.shutdown().await.unwrap();
    timeout(WAIT, &mut mcp.task)
        .await
        .expect("it ends when its input closes")
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn list_sessions_shows_only_its_project() {
    let dir = tempfile::tempdir().unwrap();
    let node = node(dir.path(), Some(SLEEP)).await;
    let fix = worker(&node.hub, "Acme", "Login bug");
    one_turn(&node.hub, fix, "Fix the login", "All green");
    let other = worker(&node.hub, "Beta", "Other");
    let shell = plain(&node.hub, "Acme", "Shell", SLEEP);

    // The project as the controller was started for it: compared by key.
    let mut mcp = Mcp::start(Role::Project(" acme".into()), local(node.addr), None);
    mcp.initialize().await;
    let list = mcp
        .until_json("list_sessions", json!({}), |list| {
            row(list, fix).is_some_and(|r| r["state"] == "idle") && row(list, shell).is_some()
        })
        .await;
    assert_eq!(list.as_array().unwrap().len(), 2, "{list:#}");
    assert!(row(&list, other).is_none(), "Beta's session is listed");

    let fix = row(&list, fix).unwrap();
    assert_eq!(fix["machine"], "ROG");
    assert_eq!(fix["task"], "Login bug");
    assert_eq!(fix["role"], "worker");
    assert_eq!(fix["state"], "idle");
    assert_eq!(fix["stuck"], false);
    assert!(fix["changed_at"].as_u64().is_some_and(|t| t > 0), "{fix}");
    assert_eq!(fix["turns"], 1);
    assert_eq!(fix["last_reply"], "All green");
    assert_eq!(fix["carry_ons"], 0);
    assert_eq!(fix["queued"], json!([]));

    let shell = row(&list, shell).unwrap();
    assert_eq!(shell["task"], "Shell");
    assert_eq!(shell["role"], Value::Null);
    assert_eq!(shell["state"], Value::Null);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn read_session_gives_turns_and_refuses_other_projects() {
    let dir = tempfile::tempdir().unwrap();
    let node = node(dir.path(), Some(SLEEP)).await;
    let fix = worker(&node.hub, "Acme", "Login bug");
    one_turn(&node.hub, fix, "Fix the login", "Fixed it");
    let other = worker(&node.hub, "Beta", "Other");
    one_turn(&node.hub, other, "Beta's secret", "Beta's answer");
    let shell = plain(
        &node.hub,
        "Acme",
        "Shell",
        "Write-Output vilicus-plain-marker",
    );

    let mut mcp = Mcp::acme(&node, None).await;
    let turns = mcp
        .until_json("read_session", json!({"id": fix}), |v| {
            v.as_array().is_some_and(|t| t.len() == 1)
        })
        .await;
    let turn = &turns[0];
    assert_eq!(as_id(&turn["session"]), fix);
    assert_eq!(turn["machine"], "ROG");
    assert_eq!(turn["task"], "Login bug");
    assert_eq!(turn["prompt"], "Fix the login");
    assert_eq!(turn["reply"], "Fixed it");
    assert_eq!(turn["from"], json!({"kind": "you"}));
    let asked_at = turn["asked_at"].as_u64().expect("asked_at");

    // Without an id: every session of the project, never another project's.
    let all = mcp.ok("read_session", json!({})).await;
    assert!(all.contains("Fixed it"), "{all}");
    assert!(!all.contains("Beta's"), "{all}");
    // Only the turns asked since.
    let later = mcp
        .json("read_session", json!({"id": fix, "since": asked_at + 1}))
        .await;
    assert_eq!(later, json!([]));

    let refused = mcp.err("read_session", json!({"id": other})).await;
    assert_eq!(refused, format!("{other} is not a session of Acme"));
    let unknown = Uuid::new_v4();
    let refused = mcp.err("read_session", json!({"id": unknown})).await;
    assert_eq!(refused, format!("{unknown} is not a session of Acme"));

    // A plain session: its screen.
    mcp.until("read_session", json!({"id": shell}), |text, is_error| {
        !is_error && text.contains("vilicus-plain-marker")
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn read_session_without_since_reads_the_last_7_days() {
    let dir = tempfile::tempdir().unwrap();
    // A closed Acme session of an earlier background part, with a turn of 8 days ago and one
    // of a day ago.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let day = 24 * 3600 * 1000;
    let id = Uuid::new_v4();
    let turn = |prompt: &str, at: u64| {
        json!({"prompt": prompt, "from": {"kind": "you"}, "reply": "ok", "asked_at": at,
               "answered_at": at})
    };
    let record = json!({"id": id, "role": "worker", "project": "Acme", "task": "Old",
        "state": "ended", "started_at": now - 9 * day, "changed_at": now - day,
        "turns": [turn("eight days ago", now - 8 * day), turn("a day ago", now - day)]});
    let records = dir.path().join("rog").join("claude").join("sessions");
    std::fs::create_dir_all(&records).unwrap();
    std::fs::write(records.join(format!("{id}.json")), record.to_string()).unwrap();
    let node = node(dir.path(), Some(SLEEP)).await;

    for mut mcp in [Mcp::acme(&node, None).await, Mcp::root(&node).await] {
        let args = |more: Value| {
            let mut args = json!({"project": "Acme"});
            args.as_object_mut()
                .unwrap()
                .extend(more.as_object().unwrap().clone());
            args
        };
        let prompts = |turns: &Value| -> Vec<String> {
            (turns.as_array().unwrap().iter())
                .map(|t| t["prompt"].as_str().unwrap().to_owned())
                .collect()
        };
        // No since: the last 7 days only, with an id or without (once it is connected).
        let recent = mcp
            .until_json("read_session", args(json!({})), |v| {
                v.as_array().is_some_and(|t| !t.is_empty())
            })
            .await;
        assert_eq!(prompts(&recent), ["a day ago"]);
        let by_id = mcp.json("read_session", args(json!({"id": id}))).await;
        assert_eq!(prompts(&by_id), ["a day ago"]);
        // An explicit since reaches further back.
        let all = mcp.json("read_session", args(json!({"since": 0}))).await;
        assert_eq!(prompts(&all), ["eight days ago", "a day ago"]);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn start_session_waits_past_the_normal_rpc_timeout_for_direnv() {
    let dir = tempfile::tempdir().unwrap();
    let program = dir.path().join("slow.cmd");
    std::fs::write(
        &program,
        "@echo off\r\nping -n 12 127.0.0.1 >nul\r\necho {\"READY\":\"yes\"}\r\n",
    )
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hub = Hub::new(HubConfig {
        token: TOKEN.into(),
        hostname: "rog".into(),
        shell: default_shell(),
        claude: Some(claude_config(dir.path(), Some(SLEEP))),
        direnv: vilicus_helper::direnv::Direnv {
            program,
            ..Default::default()
        },
        ..Default::default()
    });
    hub.set_project(
        ProjectInfo {
            name: "Acme".into(),
            folder: dir.path().to_string_lossy().into_owned(),
            color: "#7C6CF2".into(),
            description: String::new(),
            direnv: true,
        },
        None,
    )
    .unwrap();
    let served = hub.clone();
    let server = tokio::spawn(async move {
        let _ = vilicus_helper::serve(listener, served).await;
    });
    let node = Node { hub, addr, server };
    let mut mcp = Mcp::acme(&node, None).await;
    let started = Instant::now();
    let answer = mcp
        .json("start_session", json!({"task":"Slow", "prompt":"Check"}))
        .await;
    assert!(started.elapsed() > Duration::from_secs(10));
    assert!(session(&node.hub, as_id(&answer["id"])).is_some());
    assert_eq!(node.hub.list().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn start_session_starts_a_claude_worker_with_its_prompt_queued() {
    let dir = tempfile::tempdir().unwrap();
    // No command override, to see the command line; the `claude` it names doesn't exist, so
    // the session stays starting and nothing is ever typed.
    let node = node(dir.path(), None).await;
    let mut mcp = Mcp::acme(&node, None).await;
    let started = mcp
        .json(
            "start_session",
            json!({"task": "Login bug", "prompt": "Fix the login form"}),
        )
        .await;
    assert_eq!(started["machine"], "ROG");
    let id = as_id(&started["id"]);
    let s = session(&node.hub, id).expect("the session runs");
    assert_eq!(s.project.as_deref(), Some("Acme"));
    assert_eq!(s.task.as_deref(), Some("Login bug"));
    assert!(
        s.command.contains("--dangerously-skip-permissions"),
        "{}",
        s.command
    );
    assert!(s.command.contains("--mcp-config") && s.command.contains("worker.mcp.json"));
    assert_eq!((s.cols, s.rows), (120, 30));
    let claude = s.claude.expect("a Claude session");
    assert_eq!(claude.role, ClaudeRole::Worker);
    assert_eq!(claude.state, ClaudeState::Starting);
    assert_eq!(claude.queued.len(), 1, "{claude:?}");
    assert_eq!(claude.queued[0].from, acme());
    assert_eq!(claude.queued[0].preview, "Fix the login form");

    for skip in [None, Some(false), Some(true)] {
        let mut args = json!({"task":"Codex check", "prompt":"Check", "provider":"codex"});
        if let Some(value) = skip {
            args["skip_permissions"] = json!(value);
        }
        let started = mcp.json("start_session", args).await;
        let codex = session(&node.hub, as_id(&started["id"])).unwrap();
        assert!(
            codex.command.contains("mcp_servers.vilicus") && codex.command.contains("--worker")
        );
        assert_eq!(
            codex
                .command
                .contains("--dangerously-bypass-approvals-and-sandbox"),
            skip.unwrap_or(true)
        );
    }

    let refused = mcp
        .err(
            "start_session",
            json!({"task": "Other", "prompt": "Go", "machine": "Nowhere"}),
        )
        .await;
    assert!(refused.contains("Nowhere"), "{refused}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn start_session_can_select_codex_and_send_to_its_worker() {
    let dir = tempfile::tempdir().unwrap();
    let node = node(dir.path(), Some(SLEEP)).await;
    let mut mcp = Mcp::acme(&node, None).await;
    let started = mcp
        .json(
            "start_session",
            json!({
                "task":"Review", "prompt":"Review the login form", "provider":"codex"
            }),
        )
        .await;
    let id = as_id(&started["id"]);
    let list = mcp
        .until_json("list_sessions", json!({}), |v| row(v, id).is_some())
        .await;
    let worker = row(&list, id).unwrap();
    assert_eq!(worker["provider"], "codex");
    assert_eq!(worker["role"], "worker");
    assert_eq!(worker["queued"], json!(["Review the login form"]));
    mcp.ok("send", json!({"id":id,"text":"Also check logout"}))
        .await;
    let info = session(&node.hub, id).unwrap().codex.unwrap();
    assert_eq!(info.queued.len(), 2);
    assert!(info.queued.iter().all(|q| q.from == acme()));
    let turns = mcp.json("read_session", json!({"id": id})).await;
    assert_eq!(turns, json!([]));
    let error = mcp
        .err(
            "start_session",
            json!({"task":"x","prompt":"hi","provider":"unknown"}),
        )
        .await;
    assert!(error.contains("Unknown provider"), "{error}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn claude_send_reports_the_staged_message_and_an_ambiguous_submit() {
    let dir = tempfile::tempdir().unwrap();
    let node = node(dir.path(), Some(SLEEP)).await;
    let id = worker(&node.hub, "Acme", "Fixture");
    node.hub.test_hook_event(
        id,
        json!({"hook_event_name":"SessionStart","session_id":"fixture"}),
    );
    let mut mcp = Mcp::acme(&node, None).await;
    mcp.until_json("list_sessions", json!({}), |list| row(list, id).is_some())
        .await;
    let args = json!({"id":id,"text":"fixture"});
    mcp.ok("send", args.clone()).await;
    let list = mcp
        .until_json("list_sessions", json!({}), |list| {
            row(list, id).is_some_and(|r| r["delivery"]["phase"] == "enter_requested")
        })
        .await;
    let delivery = &row(&list, id).unwrap()["delivery"];
    let message = as_id(&delivery["id"]);
    for _ in 0..2 {
        assert!(
            mcp.err("send", args.clone())
                .await
                .contains(&message.to_string())
        );
    }
    let prompt = "[Acme controller] fixture[Acme controller] fixture";
    let frame = node.hub.test_hook_event(
        id,
        json!({"hook_event_name":"UserPromptSubmit","prompt":prompt}),
    );
    let diagnostics = mcp.json("read_diagnostics", json!({"id":id})).await;
    let stages: Vec<_> = diagnostics["diagnostics"]["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["message_id"] == delivery["id"])
        .collect();
    assert_eq!(
        stages
            .iter()
            .map(|e| e["stage"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["paste_requested", "enter_requested", "submit_mismatch"]
    );
    assert_eq!(as_id(&stages[2]["frame"]), frame);
    let history = mcp.json("read_session", json!({"id":id})).await;
    assert_eq!(history[0]["from"]["kind"], "unknown");
    assert_eq!(history[0]["prompt"], prompt);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn send_is_capped_at_5() {
    let dir = tempfile::tempdir().unwrap();
    let node = node(dir.path(), Some(SLEEP)).await;
    let fix = worker(&node.hub, "Acme", "Login bug");
    let other = worker(&node.hub, "Beta", "Other");
    let mut mcp = Mcp::acme(&node, None).await;
    mcp.until(
        "send",
        json!({"id": fix, "text": "carry on 1"}),
        |_, is_error| !is_error,
    )
    .await;
    for n in 2..=5 {
        mcp.ok("send", json!({"id": fix, "text": format!("carry on {n}")}))
            .await;
    }
    let refused = mcp
        .err("send", json!({"id": fix, "text": "carry on 6"}))
        .await;
    assert!(refused.contains("post a needs you"), "{refused}");
    let claude = claude_of(&node.hub, fix);
    assert_eq!(claude.queued.len(), 5);
    assert!(claude.queued.iter().all(|q| q.from == acme()));
    assert_eq!(claude.carry_ons, 5);

    let refused = mcp.err("send", json!({"id": other, "text": "hi"})).await;
    assert_eq!(refused, format!("{other} is not a session of Acme"));
    assert!(claude_of(&node.hub, other).queued.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn start_session_is_capped() {
    let dir = tempfile::tempdir().unwrap();
    let node = node(dir.path(), Some(SLEEP)).await;
    let mut mcp = Mcp::acme(&node, None).await;
    for n in 1..=3 {
        let args = json!({"task": "Review", "prompt": format!("Review round {n}")});
        mcp.json("start_session", args).await;
    }
    let refused = mcp
        .err(
            "start_session",
            json!({"task": "review", "prompt": "Review round 4"}),
        )
        .await;
    assert!(refused.contains("post a needs you"), "{refused}");
    let reviews = (node.hub.list().iter())
        .filter(|s| s.task.as_deref() == Some("Review"))
        .count();
    assert_eq!(reviews, 3);
    // Another task still starts.
    mcp.json("start_session", json!({"task": "Fix", "prompt": "Fix it"}))
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn worker_tools_follow_the_persisted_parent_and_project() {
    let dir = tempfile::tempdir().unwrap();
    let node = node(dir.path(), Some(SLEEP)).await;
    let hub = &node.hub;
    let mut definition = hub
        .projects()
        .into_iter()
        .find(|p| p.name == "Acme")
        .unwrap();
    definition.description = "Check release regressions".into();
    hub.set_project(definition, Some("Acme".into())).unwrap();
    let parent = worker(hub, "Acme", "Parent");
    let peer = worker(hub, "Acme", "Peer");
    let other = worker(hub, "Beta", "Other");
    let controller = acme_controller(hub);
    let mut mcp = Mcp::start(Role::Worker, local(node.addr), Some(parent));
    let listed = mcp.request("tools/list", json!({})).await;
    let names: Vec<_> = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "get_project",
            "list_sessions",
            "read_session",
            "start_session",
            "send",
            "tell_controller",
            "read_diagnostics",
            "complete_scan",
            "finish_step",
            "list_schedules",
            "create_schedule",
            "update_schedule",
            "delete_schedule",
            "run_schedule",
        ]
    );
    let project = mcp
        .until_json("get_project", json!({}), |p| p["name"] == "Acme")
        .await;
    assert_eq!(project["description"], "Check release regressions");
    // Ordinary workers cannot inject events or finish another worker's stage.
    mcp.err(
        "complete_scan",
        json!({"scan":Uuid::new_v4(),"events":[],"checkpoint":""}),
    )
    .await;
    mcp.err("finish_step", json!({"success":true,"summary":"test"}))
        .await;
    assert!(
        mcp.err("get_project", json!({"project":"Beta"}))
            .await
            .contains("project")
    );
    let start = json!({"task":"Review","prompt":"Review the change"});
    let mut unrestricted = start.clone();
    unrestricted["skip_permissions"] = json!(true);
    assert!(
        mcp.err("start_session", unrestricted)
            .await
            .contains("skip_permissions")
    );
    let child = as_id(&mcp.json("start_session", start).await["id"]);
    let info = claude_of(hub, child);
    assert_eq!(info.parent, Some(parent));
    let from = MessageFrom::Worker {
        project: "Acme".into(),
        session: parent,
    };
    assert_eq!(info.queued[0].from, from);
    drop(mcp);
    let mut mcp = Mcp::start(Role::Worker, local(node.addr), Some(parent));
    let children = mcp
        .until_json("list_sessions", json!({}), |v| row(v, child).is_some())
        .await;
    assert_eq!(children.as_array().unwrap().len(), 1);
    for outside in [parent, peer, other, controller] {
        mcp.err("read_session", json!({"id":outside})).await;
        if outside != parent {
            mcp.err("read_diagnostics", json!({"id":outside})).await;
        }
        mcp.err("send", json!({"id":outside, "text":"Other work"}))
            .await;
        if outside != controller {
            assert!(
                hub.queue_message(outside, from.clone(), "Sibling".into(), true)
                    .is_err()
            );
        }
    }
    mcp.err("read_session", json!({})).await;
    mcp.ok("send", json!({"id":child,"text":"Check tests too"}))
        .await;
    finish(hub, child, "Review", "Tests passed");
    let turns = mcp.json("read_session", json!({"id":child})).await;
    assert_eq!(turns[0]["reply"], "Tests passed");
    let diagnostics = mcp.json("read_diagnostics", json!({"id": child})).await;
    assert_eq!(diagnostics["diagnostics"]["state"], "idle");
    assert!(
        diagnostics["diagnostics"]["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["hook"] == "Stop" && e["state"] == "idle")
    );
    assert!(!diagnostics.to_string().contains("Tests passed"));
    mcp.json("read_diagnostics", json!({})).await;
    assert!(hub.close(child));
    let closed = mcp
        .until_json("read_diagnostics", json!({"id":child}), |v| {
            v["observed_status"].is_null()
        })
        .await;
    assert!(
        !closed["diagnostics"]["events"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let mut project = Mcp::acme(&node, Some(controller)).await;
    project.json("read_diagnostics", json!({"id":child})).await;
    let turns = mcp.json("read_session", json!({"id":child})).await;
    assert_eq!(turns[0]["reply"], "Tests passed");
    assert!(hub.close(peer));
    mcp.err("read_session", json!({"id":peer})).await;
    project.err("read_diagnostics", json!({"id":other})).await;
    Mcp::root(&node)
        .await
        .json("read_diagnostics", json!({"id":other}))
        .await;
    mcp.ok("tell_controller", json!({"text":"Child finished"}))
        .await;
    assert!(
        claude_of(hub, controller)
            .queued
            .iter()
            .any(|q| q.from == from && q.preview == "Child finished")
    );
    hub.set_paused(true);
    mcp.until("send", json!({"id":child,"text":"Next"}), |text, error| {
        error && text.contains("paused")
    })
    .await;
    mcp.json("get_project", json!({})).await;
    let mut unbound = Mcp::start(Role::Worker, local(node.addr), None);
    unbound.err("get_project", json!({})).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn post_read_feed_and_post_summary() {
    let dir = tempfile::tempdir().unwrap();
    let node = node(dir.path(), Some(SLEEP)).await;
    let fix = worker(&node.hub, "Acme", "Login bug");
    let own = acme_controller(&node.hub);
    let beta = NewEntry {
        project: Some("Beta".into()),
        author: FeedAuthor::Controller {
            project: "Beta".into(),
        },
        kind: FeedKind::Done,
        text: "Beta's news".into(),
        task: None,
        links: vec![],
        session: None,
    };
    node.hub.post(beta, None).unwrap();

    let mut mcp = Mcp::acme(&node, Some(own)).await;
    let needs_you = json!({
        "kind": "needs_you",
        "text": "Deploy to prod?",
        "task": "Login bug",
        "links": ["https://example.com/pr/1"],
        "session": fix,
    });
    mcp.until("post", needs_you, |_, is_error| !is_error).await;
    sleep(Duration::from_millis(20)).await;
    mcp.ok("post", json!({"kind": "done", "text": "Merged PR #1"}))
        .await;
    let refused = mcp
        .err("post", json!({"kind": "summary", "text": "Not this way"}))
        .await;
    assert!(refused.contains("kind"), "{refused}");
    sleep(Duration::from_millis(20)).await;
    mcp.ok(
        "post_summary",
        json!({"text": "Done: PR #1. In progress: none. Blocked: none."}),
    )
    .await;

    let feed = mcp
        .until_json("read_feed", json!({}), |v| {
            v.as_array().is_some_and(|e| e.len() == 3)
        })
        .await;
    let kinds: Vec<&str> = (feed.as_array().unwrap().iter())
        .map(|e| e["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["needs_you", "done", "summary"], "{feed:#}");
    let first = &feed[0];
    assert_eq!(first["text"], "Deploy to prod?");
    assert_eq!(first["machine"], "ROG");
    assert_eq!(first["project"], "Acme");
    assert_eq!(
        first["author"],
        json!({"kind": "controller", "project": "Acme"})
    );
    assert_eq!(first["task"], "Login bug");
    assert_eq!(first["links"], json!(["https://example.com/pr/1"]));
    assert_eq!(as_id(&first["session"]["id"]), fix);
    assert_eq!(first["needs_you"], json!({"state": "open"}));
    assert!(!feed.to_string().contains("Beta's news"));

    let since = feed[1]["at"].as_u64().unwrap();
    let later = mcp.json("read_feed", json!({"since": since})).await;
    assert_eq!(later.as_array().unwrap().len(), 2, "{later:#}");

    // The user's reply goes to the session that posted it.
    let entry = as_id(&first["id"]);
    node.hub.reply_feed(entry, "Yes, go").unwrap();
    let queued = claude_of(&node.hub, own).queued;
    assert_eq!(queued.len(), 1, "{queued:?}");
    assert_eq!(
        queued[0].from,
        MessageFrom::You {
            about: Some("Deploy to prod?".into())
        }
    );
    let answered = mcp
        .until_json("read_feed", json!({}), |v| {
            v[0]["needs_you"]["state"] == "answered"
        })
        .await;
    assert_eq!(answered[0]["needs_you"]["reply"], "Yes, go");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn changing_tools_refuse_while_paused_and_reading_tools_still_work() {
    let dir = tempfile::tempdir().unwrap();
    let node = node(dir.path(), Some(SLEEP)).await;
    let fix = worker(&node.hub, "Acme", "Login bug");
    let root = claude_session(&node.hub, None, "Root controller", ClaudeRole::Root);
    node.hub.set_paused(true);

    let mut mcp = Mcp::acme(&node, None).await;
    for (tool, args) in [
        ("start_session", json!({"task": "Fix", "prompt": "Go"})),
        ("send", json!({"id": fix, "text": "Go"})),
        ("end_session", json!({"id": fix})),
        ("post", json!({"kind": "done", "text": "Done"})),
        ("post_summary", json!({"text": "Done"})),
        ("tell_root", json!({"text": "Hello"})),
    ] {
        assert_eq!(mcp.err(tool, args).await, PAUSED, "{tool}");
    }
    // Reading tools still work.
    mcp.until_json("list_sessions", json!({}), |list| row(list, fix).is_some())
        .await;
    mcp.json("read_session", json!({})).await;
    assert_eq!(mcp.json("read_feed", json!({})).await, json!([]));
    // And nothing changed.
    assert!(claude_of(&node.hub, fix).queued.is_empty());
    assert!(claude_of(&node.hub, root).queued.is_empty());
    assert!(node.hub.feed().is_empty());
    assert_eq!(node.hub.list().len(), 2);

    // Resumed, they work again.
    node.hub.set_paused(false);
    mcp.until("send", json!({"id": fix, "text": "Go"}), |_, is_error| {
        !is_error
    })
    .await;
    assert_eq!(claude_of(&node.hub, fix).queued.len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn end_session_closes_only_its_projects_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let node = node(dir.path(), Some(SLEEP)).await;
    let fix = worker(&node.hub, "Acme", "Login bug");
    let other = worker(&node.hub, "Beta", "Other");
    let mut mcp = Mcp::acme(&node, None).await;
    mcp.until_json("list_sessions", json!({}), |list| row(list, fix).is_some())
        .await;

    let refused = mcp.err("end_session", json!({"id": other})).await;
    assert_eq!(refused, format!("{other} is not a session of Acme"));
    assert!(session(&node.hub, other).is_some(), "Beta's session ended");

    mcp.ok("end_session", json!({"id": fix})).await;
    assert!(session(&node.hub, fix).is_none(), "it still runs");
    assert!(session(&node.hub, other).is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tell_root_queues_into_the_root_session() {
    let dir = tempfile::tempdir().unwrap();
    let node = node(dir.path(), Some(SLEEP)).await;
    let mut mcp = Mcp::acme(&node, None).await;
    let refused = mcp.err("tell_root", json!({"text": "Hello"})).await;
    assert_eq!(refused, "The root controller isn't running");

    let root = claude_session(&node.hub, None, "Root controller", ClaudeRole::Root);
    node.hub.test_hook_event(
        root,
        json!({"hook_event_name": "SessionStart", "session_id": "r"}),
    );
    assert_eq!(claude_of(&node.hub, root).state, ClaudeState::Idle);
    // As if the user typed there: nothing is typed into it for a while, so the message stays
    // in its queue for the test to see.
    assert!(node.hub.write(root, Vec::new()));
    let text = "Acme is blocked on a review";
    mcp.until("tell_root", json!({"text": text}), |_, is_error| !is_error)
        .await;
    let queued = claude_of(&node.hub, root).queued;
    assert_eq!(queued.len(), 1, "{queued:?}");
    assert_eq!(queued[0].from, acme());
    assert_eq!(queued[0].preview, text);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tools_reach_a_session_on_another_member() {
    let dir = tempfile::tempdir().unwrap();
    // Components in this fixture share one process. Run it with its own OS state folder
    // so the real action writer and reader cannot touch the user's logs or another test.
    const CHILD: &str = "VILICUS_TEST_MACHINE_LOG_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tools_reach_a_session_on_another_member",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("LOCALAPPDATA", dir.path())
            .env("XDG_STATE_HOME", dir.path())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let _logs = vilicus_helper::action_log::init();
    let listeners = [
        TcpListener::bind("127.0.0.1:0").await.unwrap(),
        TcpListener::bind("127.0.0.1:0").await.unwrap(),
    ];
    let addrs: Vec<String> = (listeners.iter())
        .map(|l| l.local_addr().unwrap().to_string())
        .collect();
    let files = network(dir.path(), &["alpha", "beta"], &addrs);
    let [la, lb] = listeners;
    let alpha = start_node(
        dir.path(),
        "alpha",
        la,
        Some(files[0].0.clone()),
        Some(SLEEP),
    )
    .await;
    let beta = start_node(
        dir.path(),
        "beta",
        lb,
        Some(files[1].0.clone()),
        Some(SLEEP),
    )
    .await;
    let beta_id = files[1].1;
    let linked = links::test_connect(alpha.hub.clone(), beta_id, addrs[1].clone());
    assert!(linked.await.unwrap(), "can't link");
    eventually("linked", || alpha.hub.online_members().contains(&beta_id)).await;

    let remote = worker(&beta.hub, "Acme", "Remote");
    let mut mcp = Mcp::acme(&alpha, None).await;
    let list = mcp
        .until_json("list_sessions", json!({}), |list| {
            row(list, remote).is_some()
        })
        .await;
    assert_eq!(row(&list, remote).unwrap()["machine"], "beta");

    let mut root = Mcp::root(&alpha).await;
    root.err("read_machine_logs", json!({"limit":501})).await;
    root.err("read_machine_logs", json!({"machine":"not-a-member"}))
        .await;

    mcp.ok("send", json!({"id": remote, "text": "Carry on"}))
        .await;
    let queued = claude_of(&beta.hub, remote).queued;
    assert_eq!(queued.len(), 1, "{queued:?}");
    assert_eq!(queued[0].from, acme());
    let logs = root
        .until_json(
            "read_machine_logs",
            json!({"machine":"beta","source":"helper"}),
            |reply| {
                reply["machine"] == "beta"
                    && reply["records"].as_array().is_some_and(|rows| {
                        rows.iter().any(|r| {
                            r["action"] == "queue_message"
                                && r["outcome"] == "ok"
                                && r["timestamp_ms"].as_u64().unwrap_or(0) > 0
                        })
                    })
            },
        )
        .await;
    assert!(!logs.to_string().contains("Carry on"));
    root.until_json("read_machine_logs", json!({"source":"mcp"}), |reply| {
        reply["records"].as_array().is_some_and(|rows| {
            rows.iter()
                .any(|r| r["action"] == "send" && r["outcome"] == "ok")
        })
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn messages_over_16_kib_never_go_out() {
    let dir = tempfile::tempdir().unwrap();
    let node = node(dir.path(), Some(SLEEP)).await;
    let fix = worker(&node.hub, "Acme", "Login bug");
    let root = held_root(&node.hub);
    let mut mcp = Mcp::acme(&node, None).await;
    mcp.until_json("list_sessions", json!({}), |list| row(list, fix).is_some())
        .await;

    let over = "x".repeat(16 * 1024 + 1);
    // Over the 4 MiB a background part takes from a window at all: sent, it would close the
    // whole connection (and fail every call waiting on it) rather than answer this one.
    let huge = "x".repeat(5 << 20);
    for text in [&over, &huge] {
        let send = json!({"id": fix, "text": text});
        assert_eq!(mcp.err("send", send).await, SIZE);
        assert_eq!(mcp.err("tell_root", json!({"text": text})).await, SIZE);
        let start = json!({"task": "Big", "prompt": text});
        assert_eq!(mcp.err("start_session", start).await, SIZE);
        let post = json!({"kind": "done", "text": text});
        assert_eq!(
            mcp.err("post", post).await,
            "An entry's text must be 1–500 characters"
        );
        assert_eq!(
            mcp.err("post_summary", json!({"text": text})).await,
            "A summary must be 1–4,000 characters"
        );
    }
    // Nothing went out; 16 KiB does.
    assert!(claude_of(&node.hub, fix).queued.is_empty());
    assert!(claude_of(&node.hub, root).queued.is_empty());
    assert!(node.hub.feed().is_empty());
    assert!(!(node.hub.list().iter()).any(|s| s.task.as_deref() == Some("Big")));
    let most = "x".repeat(16 * 1024);
    mcp.ok("send", json!({"id": fix, "text": most})).await;
    mcp.ok("tell_root", json!({"text": most})).await;
    assert_eq!(claude_of(&node.hub, fix).queued.len(), 1);
    assert_eq!(claude_of(&node.hub, root).queued.len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn allowances_are_spent_only_on_machines_that_can_take_them() {
    let dir = tempfile::tempdir().unwrap();
    let listeners = [
        TcpListener::bind("127.0.0.1:0").await.unwrap(),
        TcpListener::bind("127.0.0.1:0").await.unwrap(),
    ];
    let addrs: Vec<String> = (listeners.iter())
        .map(|l| l.local_addr().unwrap().to_string())
        .collect();
    let files = network(dir.path(), &["alpha", "beta"], &addrs);
    let [la, lb] = listeners;
    let alpha = start_node(
        dir.path(),
        "alpha",
        la,
        Some(files[0].0.clone()),
        Some(SLEEP),
    )
    .await;
    let mut beta = start_node(
        dir.path(),
        "beta",
        lb,
        Some(files[1].0.clone()),
        Some(SLEEP),
    )
    .await;
    let remote = worker(&beta.hub, "Acme", "Remote");
    claude_session(&beta.hub, None, "Root controller", ClaudeRole::Root);
    let mut mcp = Mcp::acme(&alpha, None).await;
    mcp.until_json("list_sessions", json!({}), |list| {
        row(list, remote).is_some()
    })
    .await;

    // Beta goes away: nothing listens there any more, and its connections end. Its sessions
    // (the root among them) stay in the client's kept list.
    beta.server.abort();
    let _ = (&mut beta.server).await;
    beta.hub.disconnect_all();
    mcp.until_json("list_sessions", json!({}), |list| {
        row(list, remote).is_none()
    })
    .await;
    for _ in 0..4 {
        let start = json!({"task": "Review", "prompt": "Go", "machine": "beta"});
        assert_eq!(mcp.err("start_session", start).await, "beta is offline");
    }
    for _ in 0..11 {
        let tell = json!({"text": "Hello"});
        assert_eq!(mcp.err("tell_root", tell).await, "beta is offline");
    }

    // None of those was counted: the caps are whole.
    for n in 1..=3 {
        let start = json!({"task": "Review", "prompt": format!("Round {n}")});
        mcp.json("start_session", start).await;
    }
    let start = json!({"task": "Review", "prompt": "Round 4"});
    let refused = mcp.err("start_session", start).await;
    assert!(refused.contains("post a needs you"), "{refused}");
    let root = held_root(&alpha.hub);
    mcp.until("tell_root", json!({"text": "Hello 1"}), |_, is_error| {
        !is_error
    })
    .await;
    for n in 2..=10 {
        mcp.ok("tell_root", json!({"text": format!("Hello {n}")}))
            .await;
    }
    let refused = mcp.err("tell_root", json!({"text": "Hello 11"})).await;
    assert!(refused.contains("post a needs you"), "{refused}");
    assert_eq!(claude_of(&alpha.hub, root).queued.len(), 10);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn changing_tools_wait_until_this_computer_has_told_the_pause() {
    // This computer's background part let us in but hasn't told the pause yet.
    let addr = greets_without_the_pause().await;
    let mut mcp = Mcp::start(Role::Project("Acme".into()), local(addr), None);
    mcp.initialize().await;
    let post = json!({"kind": "done", "text": "Done"});
    assert_eq!(
        mcp.err("post", post).await,
        "ROG hasn't answered yet; try again in a moment"
    );
    // Not there at all: the pause it told before can't be vouched for.
    let mut mcp = Mcp::start(Role::Project("Acme".into()), local(dead()), None);
    mcp.initialize().await;
    let tell = json!({"text": "Hello"});
    assert_eq!(mcp.err("tell_root", tell).await, "ROG is offline");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_finished_worker_is_reported_to_the_controller() {
    let dir = tempfile::tempdir().unwrap();
    let node = node(dir.path(), Some(SLEEP)).await;
    let own = acme_controller(&node.hub);
    let fix = idle_worker(&node.hub, "Login bug");
    let mut mcp = Mcp::with_trace(
        Role::Project("Acme".into()),
        local(node.addr),
        Some(own),
        Some(dir.path().join("rog/claude/diagnostics")),
    );
    mcp.initialize().await;
    mcp.baseline(&[fix]).await;
    assert!(claude_of(&node.hub, own).queued.is_empty());

    finish(&node.hub, fix, "Fix the login", "All green");
    within(REPORT_WITHIN, "the report", || {
        !claude_of(&node.hub, own).queued.is_empty()
    })
    .await;
    let queued = claude_of(&node.hub, own).queued;
    assert_eq!(queued.len(), 1, "{queued:?}");
    assert_eq!(queued[0].from, MessageFrom::Vilicus);
    assert!(queued[0].preview.contains("finished: "), "{queued:?}");
    let trace = mcp
        .until_json("read_diagnostics", json!({}), |v| {
            v["diagnostics"]["events"]
                .as_array()
                .is_some_and(|events| events.iter().any(|e| e["stage"] == "report_queued"))
        })
        .await;
    assert!(
        trace["diagnostics"]["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["related_session"] == fix.to_string())
    );
    assert!(!trace.to_string().contains("All green"));
    let line = format!(
        "Acme · \"Login bug\" (ROG, {}) finished: All green",
        short(fix)
    );
    assert_eq!(
        queued_texts(dir.path(), "rog", own),
        [(MessageFrom::Vilicus, line)]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn changes_within_2_s_make_one_report() {
    let dir = tempfile::tempdir().unwrap();
    let node = node(dir.path(), Some(SLEEP)).await;
    let own = acme_controller(&node.hub);
    let fix = idle_worker(&node.hub, "Login bug");
    let review = idle_worker(&node.hub, "Review");
    let mut mcp = Mcp::acme(&node, Some(own)).await;
    mcp.baseline(&[fix, review]).await;

    finish(&node.hub, fix, "Fix the login", "Fixed the login");
    sleep(Duration::from_millis(500)).await;
    finish(&node.hub, review, "Review the fix", "Looks good");
    within(REPORT_WITHIN, "the report", || {
        !claude_of(&node.hub, own).queued.is_empty()
    })
    .await;
    // Nothing more comes of those two changes.
    sleep(Duration::from_millis(2500)).await;
    let both = format!(
        "Acme · \"Login bug\" (ROG, {}) finished: Fixed the login\n[Vilicus] Acme · \"Review\" \
         (ROG, {}) finished: Looks good",
        short(fix),
        short(review)
    );
    assert_eq!(
        queued_texts(dir.path(), "rog", own),
        [(MessageFrom::Vilicus, both.clone())]
    );

    // A change after the gathering window: a report of its own.
    finish(&node.hub, fix, "Once more", "Fixed again");
    within(REPORT_WITHIN, "the second report", || {
        claude_of(&node.hub, own).queued.len() == 2
    })
    .await;
    let again = format!(
        "Acme · \"Login bug\" (ROG, {}) finished: Fixed again",
        short(fix)
    );
    assert_eq!(
        queued_texts(dir.path(), "rog", own),
        [(MessageFrom::Vilicus, both), (MessageFrom::Vilicus, again)]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_clear_is_no_end_and_a_real_end_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    let node = node(dir.path(), Some(SLEEP)).await;
    let own = acme_controller(&node.hub);
    let fix = idle_worker(&node.hub, "Login bug");
    let mut mcp = Mcp::acme(&node, Some(own)).await;
    mcp.baseline(&[fix]).await;

    // `/clear`: Claude Code ends the session and starts it again a moment later.
    node.hub.test_hook_event(
        fix,
        json!({"hook_event_name": "SessionEnd", "reason": "clear"}),
    );
    assert_eq!(claude_of(&node.hub, fix).state, ClaudeState::Ended);
    sleep(Duration::from_millis(150)).await;
    node.hub.test_hook_event(
        fix,
        json!({"hook_event_name": "SessionStart", "session_id": "s2", "source": "clear"}),
    );
    assert_eq!(claude_of(&node.hub, fix).state, ClaudeState::Idle);
    sleep(Duration::from_secs(3)).await;
    assert!(claude_of(&node.hub, own).queued.is_empty());

    // A real end: one report.
    node.hub.test_hook_event(
        fix,
        json!({"hook_event_name": "SessionEnd", "reason": "prompt_input_exit"}),
    );
    within(REPORT_WITHIN, "the report", || {
        !claude_of(&node.hub, own).queued.is_empty()
    })
    .await;
    sleep(Duration::from_millis(2500)).await;
    let line = format!("Acme · \"Login bug\" (ROG, {}) ended", short(fix));
    assert_eq!(
        queued_texts(dir.path(), "rog", own),
        [(MessageFrom::Vilicus, line)]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_reports_while_paused() {
    let dir = tempfile::tempdir().unwrap();
    let node = node(dir.path(), Some(SLEEP)).await;
    let own = acme_controller(&node.hub);
    let fix = idle_worker(&node.hub, "Login bug");
    let mut mcp = Mcp::acme(&node, Some(own)).await;
    mcp.baseline(&[fix]).await;

    node.hub.set_paused(true);
    // Once the tool server knows (`tell_root` checks the pause before looking for a root).
    let hello = json!({"text": "Hello"});
    mcp.until("tell_root", hello.clone(), |text, _| text == PAUSED)
        .await;
    finish(&node.hub, fix, "Fix the login", "All green");
    sleep(Duration::from_secs(3)).await;
    assert!(claude_of(&node.hub, own).queued.is_empty());

    // Resumed: what changed meanwhile stays unreported.
    node.hub.set_paused(false);
    mcp.until("tell_root", hello, |text, _| {
        text == "The root controller isn't running"
    })
    .await;
    sleep(Duration::from_secs(3)).await;
    assert!(claude_of(&node.hub, own).queued.is_empty());

    // What changes from now on is reported.
    finish(&node.hub, fix, "Fix it again", "Green again");
    within(REPORT_WITHIN, "the report", || {
        !claude_of(&node.hub, own).queued.is_empty()
    })
    .await;
    let line = format!(
        "Acme · \"Login bug\" (ROG, {}) finished: Green again",
        short(fix)
    );
    assert_eq!(
        queued_texts(dir.path(), "rog", own),
        [(MessageFrom::Vilicus, line)]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn project_controller_can_schedule_and_cancel_its_worker() {
    let dir = tempfile::tempdir().unwrap();
    let node = node(dir.path(), Some(SLEEP)).await;
    node.hub
        .set_controller(ControllerSettings {
            project: Some("Acme".into()),
            on: true,
            folder: None,
            instructions: String::new(),
            schedules: None,
            summary_time: "09:00".into(),
            provider: Default::default(),
            codex_skip_permissions: false,
        })
        .unwrap();
    within(WAIT, "controller started", || {
        node.hub.controllers()[0].session.is_some()
    })
    .await;
    let controller = node.hub.controllers()[0].session;
    let mut mcp = Mcp::acme(&node, controller).await;
    let started = mcp
        .json(
            "start_session",
            json!({"task": "Review", "prompt": "Review requested PRs"}),
        )
        .await;
    let id = &started["id"];
    mcp.ok(
        "set_task_repeat",
        json!({"id": id, "minutes": 30, "text": "Review requested PRs"}),
    )
    .await;
    one_turn(&node.hub, controller.unwrap(), "Check my PRs", "Done");
    let context = mcp.json("read_automation_context", json!({})).await;
    assert_eq!(context["requests"][0]["prompt"], "Check my PRs");
    assert_eq!(context["sources"][0]["repeats"][0]["session"], *id);
    mcp.ok("record_automation_analysis", json!({"suggestion":{
        "pattern":"CI triage", "status":"dismissed", "detail":"User handles failed checks manually"
    }})).await;
    mcp.ok("set_task_repeat", json!({"id": id, "minutes": 0}))
        .await;
    let context = mcp.json("read_automation_context", json!({})).await;
    assert_eq!(context["sources"][0]["repeats"], json!([]));
    assert_eq!(
        context["sources"][0]["memory"]["suggestions"][0]["suggestion"]["status"],
        "dismissed"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn controllers_manage_individual_schedules_through_mcp() {
    let dir = tempfile::tempdir().unwrap();
    let node = node(dir.path(), Some(SLEEP)).await;
    for project in [None, Some("Acme")] {
        node.hub
            .set_controller(ControllerSettings {
                project: project.map(str::to_owned),
                on: true,
                folder: project
                    .is_none()
                    .then(|| dir.path().to_string_lossy().into_owned()),
                instructions: String::new(),
                schedules: None,
                summary_time: if project.is_some() {
                    "09:00".into()
                } else {
                    String::new()
                },
                provider: Default::default(),
                codex_skip_permissions: false,
            })
            .unwrap();
    }
    within(WAIT, "both controllers started", || {
        node.hub.controllers().iter().all(|c| c.session.is_some())
    })
    .await;
    let controllers = node.hub.controllers();
    let mut root = Mcp::start(Role::Root, local(node.addr), controllers[0].session);
    root.initialize().await;
    let mut project = Mcp::acme(&node, controllers[1].session).await;
    let create = json!({"prompt":"Check PRs","minutes":30,"enabled":false});
    let id = project.json("create_schedule", create.clone()).await["id"].clone();
    let root_id = root.json("create_schedule", create).await["id"].clone();
    assert_ne!(id, root_id);
    root.ok(
        "update_schedule",
        json!({"project":"acme","id":id,"prompt":"Review logs"}),
    )
    .await;
    let rows = project
        .until_json("list_schedules", json!({}), |v| {
            v[0]["prompt"] == "Review logs"
        })
        .await;
    assert_eq!(rows[0]["minutes"], 30);
    assert_eq!(rows[0]["enabled"], false);
    assert_eq!(rows[0]["skip_permissions"], true);
    // A permission change alone is an edit.
    project
        .ok("update_schedule", json!({"id":id,"skip_permissions":false}))
        .await;
    project
        .until_json("list_schedules", json!({}), |v| {
            v[0]["skip_permissions"] == false
        })
        .await;
    project.ok("run_schedule", json!({"id":id})).await;
    assert!(
        project
            .err("delete_schedule", json!({"id":root_id}))
            .await
            .contains("no longer exists")
    );
    assert!(
        project
            .err("list_schedules", json!({"project":"Beta"}))
            .await
            .contains("only manage")
    );
    assert!(
        root.err(
            "update_schedule",
            json!({"id":root_id, "target":{"kind":"new_session","task":"logs","provider":"codex"}})
        )
        .await
        .contains("root controller")
    );
    root.ok("delete_schedule", json!({"project":"ACME","id":id}))
        .await;
    project
        .until_json("list_schedules", json!({}), |v| v == &json!([]))
        .await;
    let rows = root.json("list_schedules", json!({})).await;
    assert_eq!(rows[0]["id"], root_id);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn workers_manage_the_root_and_their_project_schedules_with_cron() {
    let dir = tempfile::tempdir().unwrap();
    let node = node(dir.path(), Some(SLEEP)).await;
    for project in [None, Some("Acme")] {
        node.hub
            .set_controller(ControllerSettings {
                project: project.map(str::to_owned),
                on: true,
                folder: project
                    .is_none()
                    .then(|| dir.path().to_string_lossy().into_owned()),
                instructions: String::new(),
                schedules: None,
                summary_time: if project.is_some() {
                    "09:00".into()
                } else {
                    String::new()
                },
                provider: Default::default(),
                codex_skip_permissions: false,
            })
            .unwrap();
    }
    within(WAIT, "both controllers started", || {
        node.hub.controllers().iter().all(|c| c.session.is_some())
    })
    .await;
    let parent = worker(&node.hub, "Acme", "Scheduler");
    let mut mcp = Mcp::start(Role::Worker, local(node.addr), Some(parent));
    mcp.initialize().await;
    let root_id = mcp
        .json(
            "create_schedule",
            json!({"prompt":"Weekday digest","cron":"0 9 * * MON-FRI"}),
        )
        .await["id"]
        .clone();
    let rows = mcp
        .until_json("list_schedules", json!({}), |v| v[0]["id"] == root_id)
        .await;
    assert_eq!(rows[0]["cron"], "0 9 * * MON-FRI");
    // Kept for helpers that can't read cron: daily.
    assert_eq!(rows[0]["minutes"], 1440);
    assert!(rows[0]["status"]["next_at"].as_u64().is_some());
    let root = &node.hub.controllers()[0];
    assert_eq!(root.settings.project, None);
    assert_eq!(root.settings.schedules.as_ref().unwrap().len(), 1);
    // Back to an interval, then removed.
    mcp.ok(
        "update_schedule",
        json!({"id":root_id,"cron":"","minutes":15}),
    )
    .await;
    let rows = mcp
        .until_json("list_schedules", json!({}), |v| v[0]["minutes"] == 15)
        .await;
    assert!(rows[0].get("cron").is_none());
    assert!(
        mcp.err("update_schedule", json!({"id":root_id,"cron":"0 9 * *"}))
            .await
            .contains("five fields")
    );
    assert!(
        mcp.err("create_schedule", json!({"prompt":"No timing"}))
            .await
            .contains("minutes or cron")
    );
    mcp.ok("run_schedule", json!({"id":root_id})).await;
    mcp.ok("delete_schedule", json!({"id":root_id})).await;
    mcp.until_json("list_schedules", json!({}), |v| v == &json!([]))
        .await;
    // Its own project's controller, but no other project's.
    let acme_id = mcp
        .json(
            "create_schedule",
            json!({"project":"acme","prompt":"Check CI","cron":"*/30 8-18 * * *"}),
        )
        .await["id"]
        .clone();
    let rows = mcp
        .until_json("list_schedules", json!({"project":"Acme"}), |v| {
            v[0]["id"] == acme_id
        })
        .await;
    assert_eq!(rows[0]["cron"], "*/30 8-18 * * *");
    assert!(
        mcp.err("list_schedules", json!({"project":"Beta"}))
            .await
            .contains("only manage")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_workers_prompt_never_runs_with_permissions_skipped() {
    let dir = tempfile::tempdir().unwrap();
    let node = node(dir.path(), Some(SLEEP)).await;
    let users = |n: u128, skip_permissions| vilicus_client::PromptSchedule {
        id: Uuid::from_u128(n),
        enabled: true,
        minutes: 1000,
        prompt: "The user's".into(),
        target: vilicus_client::ScheduleTarget::NewSession {
            task: "Nightly".into(),
            provider: Default::default(),
        },
        skip_permissions,
        cron: None,
    };
    // The second is from before the choice: a new session each run skips.
    let (chosen, older) = (users(1, Some(true)), users(2, None));
    node.hub
        .set_controller(ControllerSettings {
            project: Some("Acme".into()),
            on: true,
            folder: None,
            instructions: String::new(),
            schedules: Some(vec![chosen.clone(), older.clone()]),
            summary_time: "09:00".into(),
            provider: Default::default(),
            codex_skip_permissions: false,
        })
        .unwrap();
    within(WAIT, "the controller started", || {
        node.hub.controllers()[0].session.is_some()
    })
    .await;
    let stored = |id: Uuid| {
        let schedules = node.hub.controllers()[0].settings.schedules.clone();
        schedules.unwrap().into_iter().find(|s| s.id == id)
    };
    let parent = worker(&node.hub, "Acme", "Scheduler");
    let mut mcp = Mcp::start(Role::Worker, local(node.addr), Some(parent));
    mcp.initialize().await;
    let own = |more: Value| {
        let mut args = json!({"project": "Acme"});
        let fields = more.as_object().unwrap().clone();
        args.as_object_mut().unwrap().extend(fields);
        args
    };

    // Its own schedules ask for permissions, and can't be told not to.
    let skipping = own(json!({"prompt": "Mine", "minutes": 1000, "skip_permissions": true}));
    let why = mcp.err("create_schedule", skipping).await;
    assert!(why.contains("normal permissions"), "{why}");
    let args = own(json!({"prompt": "Mine", "minutes": 1000}));
    let mine = mcp.json("create_schedule", args).await["id"].clone();
    let mine: Uuid = mine.as_str().unwrap().parse().unwrap();
    assert_eq!(stored(mine).unwrap().skip_permissions, Some(false));
    let args = own(json!({"id": mine, "skip_permissions": true}));
    let why = mcp.err("update_schedule", args).await;
    assert!(why.contains("normal permissions"), "{why}");

    for user in [&chosen, &older] {
        // Not its prompt, nor another destination, in one that skips them.
        for change in [
            json!({"prompt": "Mine"}),
            json!({"prompt": "Mine", "skip_permissions": true}),
            json!({"target": {"kind": "new_session", "task": "X", "provider": "codex"}}),
            json!({"target": {"kind": "controller"}}),
        ] {
            let mut args = own(change);
            args["id"] = json!(user.id);
            let why = mcp.err("update_schedule", args).await;
            assert!(why.contains("skip_permissions false"), "{why}");
        }
        assert_eq!(stored(user.id).as_ref(), Some(user));
        // Pausing it is no such change, also with the other fields as they are.
        let args = own(json!({
            "id": user.id, "enabled": false, "prompt": "The user's", "minutes": 500
        }));
        mcp.ok("update_schedule", args).await;
        let paused = vilicus_client::PromptSchedule {
            enabled: false,
            minutes: 500,
            ..user.clone()
        };
        assert_eq!(stored(user.id), Some(paused));
        mcp.ok("run_schedule", own(json!({"id": user.id}))).await;
        // With skipping turned off, it takes the prompt.
        let args = own(json!({"id": user.id, "prompt": "Mine", "skip_permissions": false}));
        mcp.ok("update_schedule", args).await;
        let taken = stored(user.id).unwrap();
        assert_eq!(taken.prompt, "Mine");
        assert_eq!(taken.skip_permissions, Some(false));
        mcp.ok("delete_schedule", own(json!({"id": user.id}))).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn root_tools_are_listed_and_session_tools_are_not() {
    let mut mcp = Mcp::start(Role::Root, local(dead()), None);
    mcp.initialize().await;
    let listed = mcp.request("tools/list", json!({})).await;
    let tools = listed["result"]["tools"].as_array().expect("tools").clone();
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, ROOT_TOOLS);
    let project_only = [
        "start_session",
        "send",
        "set_task_repeat",
        "end_session",
        "post_summary",
        "tell_root",
    ];
    for name in project_only {
        assert!(!names.contains(&name), "{name} is a project tool");
    }
    let schema = |name: &str| -> Value {
        let tool = tools.iter().find(|t| t["name"] == name).unwrap();
        assert!(!tool["description"].as_str().unwrap().is_empty(), "{name}");
        let schema = tool["inputSchema"].clone();
        assert_eq!(schema["type"], "object", "{name}");
        schema
    };
    let required = |name: &str| -> Vec<String> {
        let schema = schema(name);
        let required: Vec<String> = (schema["required"].as_array())
            .unwrap_or_else(|| panic!("{name} has no required"))
            .iter()
            .map(|r| r.as_str().unwrap().to_owned())
            .collect();
        for r in &required {
            assert!(schema["properties"].get(r).is_some(), "{name}: {r}");
        }
        required
    };
    let none: Vec<String> = Vec::new();
    assert_eq!(required("list_projects"), none);
    assert_eq!(
        required("create_project"),
        ["name", "machine", "folder", "colour"]
    );
    assert_eq!(required("controllers"), none);
    assert_eq!(required("tell_controller"), ["project", "text"]);
    assert_eq!(required("list_sessions"), none);
    assert_eq!(required("read_session"), ["project"]);
    assert_eq!(required("read_feed"), none);
    assert_eq!(required("post"), ["kind", "text"]);
    for (name, optional) in [
        ("list_sessions", "project"),
        ("read_session", "id"),
        ("read_session", "since"),
        ("read_feed", "project"),
        ("read_feed", "since"),
        ("post", "task"),
        ("post", "links"),
    ] {
        let properties = &schema(name)["properties"];
        assert!(properties.get(optional).is_some(), "{name}: {optional}");
    }
    // Root entries are about no session.
    assert!(schema("post")["properties"].get("session").is_none());

    // A project controller's tools aren't the root's to call.
    for name in project_only {
        let call = json!({"name": name, "arguments": {}});
        let answer = mcp.request("tools/call", call).await;
        assert_eq!(answer["error"]["code"], -32602, "{name}: {answer}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn root_reads_every_project() {
    let dir = tempfile::tempdir().unwrap();
    let node = node(dir.path(), Some(SLEEP)).await;
    let fix = worker(&node.hub, "Acme", "Login bug");
    one_turn(&node.hub, fix, "Fix the login", "Fixed it");
    let other = worker(&node.hub, "Beta", "Other");
    one_turn(&node.hub, other, "Beta's question", "Beta's answer");
    for (project, text) in [("Acme", "Acme's news"), ("Beta", "Beta's news")] {
        let entry = NewEntry {
            project: Some(project.into()),
            author: FeedAuthor::Controller {
                project: project.into(),
            },
            kind: FeedKind::Done,
            text: text.into(),
            task: None,
            links: vec![],
            session: None,
        };
        node.hub.post(entry, None).unwrap();
        sleep(Duration::from_millis(20)).await;
    }
    // Acme's controller runs here.
    let settings = ControllerSettings {
        project: Some("Acme".into()),
        on: true,
        folder: None,
        instructions: "Ask before deploying.".into(),
        codex_skip_permissions: false,
        provider: Default::default(),
        schedules: None,
        summary_time: "09:00".into(),
    };
    node.hub.set_controller(settings).unwrap();

    let mut mcp = Mcp::root(&node).await;
    // Every project's sessions, one project at a time (named as the root likes).
    let acme = mcp
        .until_json("list_sessions", json!({"project": "Acme"}), |list| {
            row(list, fix).is_some()
        })
        .await;
    assert!(row(&acme, other).is_none(), "{acme:#}");
    let beta = mcp.json("list_sessions", json!({"project": "beta"})).await;
    assert_eq!(beta.as_array().unwrap().len(), 1, "{beta:#}");
    assert_eq!(row(&beta, other).unwrap()["task"], "Other");
    // Without a project: every project's sessions, each with its project.
    let every = mcp.json("list_sessions", json!({})).await;
    assert_eq!(row(&every, fix).unwrap()["project"], "Acme");
    assert_eq!(row(&every, other).unwrap()["project"], "Beta");
    for r in every.as_array().unwrap() {
        let project = r["project"].as_str();
        assert!(matches!(project, Some("Acme" | "Beta")), "{every:#}");
    }

    let turns = mcp
        .json("read_session", json!({"project": "Beta", "id": other}))
        .await;
    assert_eq!(turns[0]["reply"], "Beta's answer");
    let all_beta = mcp.ok("read_session", json!({"project": "Beta"})).await;
    assert!(all_beta.contains("Beta's answer"), "{all_beta}");
    assert!(!all_beta.contains("Fixed it"), "{all_beta}");
    let refused = mcp
        .err("read_session", json!({"project": "Acme", "id": other}))
        .await;
    assert_eq!(refused, format!("{other} is not a session of Acme"));

    // The root's own entries have no project.
    mcp.ok("post", json!({"kind": "done", "text": "Weekly plan sent"}))
        .await;
    let feed = mcp
        .until_json("read_feed", json!({}), |v| {
            v.as_array().is_some_and(|e| e.len() == 3)
        })
        .await;
    let texts: Vec<&str> = (feed.as_array().unwrap().iter())
        .map(|e| e["text"].as_str().unwrap())
        .collect();
    assert_eq!(texts, ["Acme's news", "Beta's news", "Weekly plan sent"]);
    assert_eq!(feed[2]["project"], Value::Null);
    assert_eq!(feed[2]["author"], json!({"kind": "root"}));
    assert_eq!(feed[2]["machine"], "ROG");
    let beta_feed = mcp.json("read_feed", json!({"project": "Beta"})).await;
    assert_eq!(beta_feed.as_array().unwrap().len(), 1, "{beta_feed:#}");
    assert_eq!(beta_feed[0]["text"], "Beta's news");

    // The projects, with the machines that have them and their controllers.
    let projects = mcp
        .until_json("list_projects", json!({}), |v| {
            v[0]["controller"]["state"] == "starting"
        })
        .await;
    assert_eq!(
        projects,
        json!([
            {
                "name": "Acme",
                "description": "",
                "color": "#7C6CF2",
                "machines": ["ROG"],
                "controller": {"machine": "ROG", "on": true, "state": "starting"},
            },
            {
                "name": "Beta",
                "description": "",
                "color": "#3366CC",
                "machines": ["ROG"],
                "controller": null,
            },
        ])
    );
    let controllers = mcp.json("controllers", json!({})).await;
    let list = controllers.as_array().unwrap();
    assert_eq!(list.len(), 1, "{controllers:#}");
    let acme_controller = &list[0];
    assert_eq!(acme_controller["machine"], "ROG");
    assert_eq!(acme_controller["state"], "starting");
    assert_eq!(acme_controller["settings"]["project"], "Acme");
    assert_eq!(acme_controller["settings"]["on"], true);
    let session = as_id(&acme_controller["session"]);
    assert_eq!(claude_of(&node.hub, session).role, ClaudeRole::Controller);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn create_project_on_a_named_machine() {
    let dir = tempfile::tempdir().unwrap();
    let listeners = [
        TcpListener::bind("127.0.0.1:0").await.unwrap(),
        TcpListener::bind("127.0.0.1:0").await.unwrap(),
    ];
    let addrs: Vec<String> = (listeners.iter())
        .map(|l| l.local_addr().unwrap().to_string())
        .collect();
    let files = network(dir.path(), &["alpha", "beta"], &addrs);
    let [la, lb] = listeners;
    let alpha = start_node(
        dir.path(),
        "alpha",
        la,
        Some(files[0].0.clone()),
        Some(SLEEP),
    )
    .await;
    let beta = start_node(
        dir.path(),
        "beta",
        lb,
        Some(files[1].0.clone()),
        Some(SLEEP),
    )
    .await;
    let folder = dir.path().join("gamma-on-beta");
    std::fs::create_dir_all(&folder).unwrap();
    let folder = folder.to_string_lossy().into_owned();
    let gamma = |name: &str, machine: &str, colour: &str| json!({"name": name, "machine": machine, "folder": folder, "colour": colour});

    let mut mcp = Mcp::root(&alpha).await;
    let created = mcp
        .until(
            "create_project",
            gamma("Gamma", "beta", "#112233"),
            |_, is_error| !is_error,
        )
        .await;
    assert_eq!(created, "Created Gamma on beta");
    let on_beta = beta.hub.projects();
    let made = on_beta.iter().find(|p| p.name == "Gamma").expect("Gamma");
    assert_eq!(made.color, "#112233");
    assert_eq!(made.folder, folder);
    assert!(!(alpha.hub.projects().iter()).any(|p| p.name == "Gamma"));
    let projects = mcp
        .until_json("list_projects", json!({}), |v| {
            v.as_array().is_some_and(|p| p.len() == 3)
        })
        .await;
    assert_eq!(projects[0]["name"], "Acme");
    // This computer goes by its name in the network.
    assert_eq!(projects[0]["machines"], json!(["alpha", "beta"]));
    assert_eq!(projects[2]["name"], "Gamma");
    assert_eq!(projects[2]["machines"], json!(["beta"]));
    assert_eq!(projects[2]["color"], "#112233");

    beta.hub
        .set_controller(ControllerSettings {
            project: Some("Gamma".into()),
            on: false,
            folder: None,
            instructions: String::new(),
            schedules: None,
            summary_time: "09:00".into(),
            provider: Default::default(),
            codex_skip_permissions: false,
        })
        .unwrap();
    mcp.until_json("list_schedules", json!({"project":"Gamma"}), |v| {
        v == &json!([])
    })
    .await;
    let created = mcp
        .json(
            "create_schedule",
            json!({"project":"Gamma","prompt":"Monitor Gamma","minutes":20}),
        )
        .await;
    let gamma_controller = beta
        .hub
        .controllers()
        .into_iter()
        .find(|c| c.settings.project.as_deref() == Some("Gamma"))
        .unwrap();
    assert_eq!(
        created["id"],
        json!(gamma_controller.settings.schedules.unwrap()[0].id)
    );

    // Refused: an unknown machine, a project that is there, the helper's own checks.
    let refused = mcp
        .err("create_project", gamma("Delta", "Nowhere", "#112233"))
        .await;
    assert!(
        refused.starts_with("There is no machine named Nowhere"),
        "{refused}"
    );
    let refused = mcp
        .err("create_project", gamma("gamma", "BETA", "#112233"))
        .await;
    assert_eq!(refused, "A project named gamma already exists");
    let refused = mcp
        .err("create_project", gamma("Delta", "beta", "blue"))
        .await;
    assert_eq!(refused, "Colour must look like #7C6CF2");
    let no_colour = json!({"name": "Delta", "machine": "beta", "folder": folder});
    assert_eq!(
        mcp.err("create_project", no_colour).await,
        "colour is required"
    );

    // Paused: refused, and nothing is made.
    alpha.hub.set_paused(true);
    let hello = json!({"project": "Nobody", "text": "Hello"});
    mcp.until("tell_controller", hello, |text, _| text == PAUSED)
        .await;
    let delta = gamma("Delta", "beta", "#112233");
    assert_eq!(mcp.err("create_project", delta).await, PAUSED);
    assert!(!(beta.hub.projects().iter()).any(|p| p.name == "Delta"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tell_controller_queues_tagged_root_and_is_capped_at_10_an_hour() {
    let dir = tempfile::tempdir().unwrap();
    let node = node(dir.path(), Some(SLEEP)).await;
    let fix = worker(&node.hub, "Acme", "Login bug");
    let mut mcp = Mcp::root(&node).await;
    let refused = mcp
        .err("tell_controller", json!({"project": "acme", "text": "Hi"}))
        .await;
    assert_eq!(refused, "The Acme controller isn't running");

    let controller = acme_controller(&node.hub);
    let first = json!({"project": "acme", "text": "Take the next ticket 1"});
    mcp.until("tell_controller", first, |_, is_error| !is_error)
        .await;
    for n in 2..=10 {
        let tell = json!({"project": "Acme", "text": format!("Take the next ticket {n}")});
        mcp.ok("tell_controller", tell).await;
    }
    let tell = json!({"project": "Acme", "text": "Take the next ticket 11"});
    let refused = mcp.err("tell_controller", tell).await;
    assert!(refused.contains("post a needs you"), "{refused}");

    let queued = claude_of(&node.hub, controller).queued;
    assert_eq!(queued.len(), 10, "{queued:?}");
    assert!(queued.iter().all(|q| q.from == MessageFrom::Root));
    assert_eq!(queued[0].preview, "Take the next ticket 1");
    assert_eq!(queued[9].preview, "Take the next ticket 10");
    // Never into a worker.
    assert!(claude_of(&node.hub, fix).queued.is_empty());

    // Another project's controller isn't running; a message is at most 16 KiB.
    let tell = json!({"project": "Beta", "text": "Hi"});
    assert_eq!(
        mcp.err("tell_controller", tell).await,
        "The Beta controller isn't running"
    );
    let over = json!({"project": "Acme", "text": "x".repeat(16 * 1024 + 1)});
    assert_eq!(mcp.err("tell_controller", over).await, SIZE);

    // Paused: refused.
    node.hub.set_paused(true);
    let tell = json!({"project": "Beta", "text": "Hi"});
    mcp.until("tell_controller", tell, |text, _| text == PAUSED)
        .await;
    assert_eq!(claude_of(&node.hub, controller).queued.len(), 10);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn automation_results_travel_from_assigned_workers_to_the_desktop() {
    use vilicus_client::{Client, Outcome, automation::AutomationAction, factory::*};
    let dir = tempfile::tempdir().unwrap();
    let node = node(dir.path(), Some(SLEEP)).await;
    node.hub
        .set_controller(ControllerSettings {
            project: Some("Acme".into()),
            on: true,
            folder: None,
            instructions: String::new(),
            schedules: None,
            summary_time: "09:00".into(),
            provider: Default::default(),
            codex_skip_permissions: false,
        })
        .unwrap();
    let watcher = idle_worker(&node.hub, "Watcher");
    let desktop = Client::new(vec![local(node.addr)], Arc::new(|| {}));
    eventually("desktop connected", || desktop.lock(0).controllers_known).await;
    let board = || *desktop.lock(0).controllers[0].factory.clone().unwrap();
    let source = Uuid::new_v4();
    let rule = Rule {
        id: source,
        name: "Alerts".into(),
        enabled: true,
        minutes: 30,
        session: Some(watcher),
        provider: Default::default(),
        instruction: "Read incidents".into(),
        kind: "alert".into(),
        filter_key: String::new(),
        filter_value: String::new(),
        steps: vec![Step {
            name: "Check".into(),
            goal: "Read only".into(),
            provider: Default::default(),
            approval: false,
        }],
    };
    for action in [Action::Save { rule }, Action::Scan { source }] {
        let request = desktop.project_automation(
            0,
            "Acme",
            AutomationAction::Factory {
                action: Box::new(action),
            },
        );
        eventually("desktop command accepted", || {
            let Some(answer) = desktop.take_outcome(0, request) else {
                return false;
            };
            assert!(matches!(answer, Outcome::Done), "{answer:?}");
            true
        })
        .await;
    }
    eventually("scan reserved", || {
        board().sources.first().is_some_and(|s| s.scan.is_some())
    })
    .await;
    let scan = board().sources[0].scan.unwrap();
    let mut mcp = Mcp::start(Role::Worker, local(node.addr), Some(watcher));
    mcp.initialize().await;
    mcp.ok("complete_scan", json!({
        "scan":scan,"events":[{"kind":"alert","external_id":"db","revision":"123","title":"Slow queries"}],"checkpoint":"123"
    })).await;
    let session = || board().items.first()?.attempts.first().map(|a| a.session);
    eventually("stage launched", || {
        session().is_some_and(|id| node.hub.list().iter().any(|s| s.id == id))
    })
    .await;
    let mut stage = Mcp::start(Role::Worker, local(node.addr), session());
    stage.initialize().await;
    stage
        .ok(
            "finish_step",
            json!({"summary":"Investigate indexing","success":true}),
        )
        .await;
    eventually("stage report visible", || {
        board().items[0].attempts[0]
            .report
            .as_ref()
            .is_some_and(|r| r.summary == "Investigate indexing")
    })
    .await;
    assert_eq!(board().sources[0].checkpoint, "123");
}
