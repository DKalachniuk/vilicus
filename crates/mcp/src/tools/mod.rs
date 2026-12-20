//! The tools: their definitions per role ([`list`]) and what each call does ([`call`]); the
//! project controller's in [`project`], the root controller's in [`root`].
//!
//! A project controller's tools see and touch only its project's sessions and feed entries
//! (projects compared by key); the root controller's read every project and work through the
//! project controllers. Every tool that changes something first checks the pause on machine 0
//! (this computer) and refuses while the controllers are paused. A tool's answer is pretty JSON
//! or a sentence; a refusal or failure is an error result with the reason.

mod automation;
mod project;
mod root;
mod scheduler;
mod worker;

use serde_json::{Value, json};
use vilicus_client::{
    Client, ConnState, ControllerInfo, FeedEntry, FeedKind, Outcome, ProjectInfo, SessionInfo, Uuid,
};
use vilicus_helper::{
    claude::{MESSAGE_MAX, SIZE_REFUSED},
    projects::key,
};

use crate::{Role, Server};

/// What every changing tool answers while the controllers are paused.
pub(crate) const PAUSED: &str = "Controllers are paused; wait until the user resumes them";
/// The kinds a controller posts with `post`.
const POST_KINDS: [&str; 4] = ["done", "started", "needs_you", "problem"];

/// A tool's answer: a text, and whether it is an error.
pub(crate) struct ToolResult {
    text: String,
    pub(crate) is_error: bool,
}

impl ToolResult {
    fn ok(text: impl Into<String>) -> ToolResult {
        ToolResult {
            text: text.into(),
            is_error: false,
        }
    }

    fn err(text: impl Into<String>) -> ToolResult {
        ToolResult {
            text: text.into(),
            is_error: true,
        }
    }

    /// `value` as pretty JSON.
    fn json(value: &Value) -> ToolResult {
        ToolResult::ok(serde_json::to_string_pretty(value).unwrap_or_default())
    }

    /// The `tools/call` result.
    pub(crate) fn into_json(self) -> Value {
        json!({
            "content": [{"type": "text", "text": self.text}],
            "isError": self.is_error,
        })
    }
}

// ----- Definitions ------------------------------------------------------------------------

/// The tools of `role`, as `tools/list` gives them.
pub(crate) fn list(role: &Role) -> Vec<Value> {
    let mut tools = match role {
        Role::Worker => worker::tools(),
        Role::Project(_) => project::tools(),
        Role::Root => root::tools(),
    };
    tools.extend(scheduler::tools(role));
    tools
}

/// Whether `role` has tool `name`.
pub(crate) fn has(role: &Role, name: &str) -> bool {
    list(role).iter().any(|tool| tool["name"] == name)
}

fn tool(name: &str, description: &str, properties: Value, required: &[&str]) -> Value {
    json!({
        "name": name,
        "description": description,
        "inputSchema": {"type": "object", "properties": properties, "required": required},
    })
}

fn string(description: &str) -> Value {
    json!({"type": "string", "description": description})
}

fn session_id(description: &str) -> Value {
    string(&format!("{description}: its id, as list_sessions gives it"))
}

fn since(what: &str) -> Value {
    json!({
        "type": "integer",
        "minimum": 0,
        "description": format!("Only {what} at or after this time, in unix milliseconds"),
    })
}

/// `read_session`'s `since`, which defaults to 7 days ago.
fn since_turns() -> Value {
    json!({
        "type": "integer",
        "minimum": 0,
        "description": "Only the turns asked at or after this time, in unix milliseconds; \
                        default: 7 days ago",
    })
}

/// Unix milliseconds now.
fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// `post`'s `kind`.
fn post_kind_schema() -> Value {
    json!({
        "type": "string",
        "enum": POST_KINDS,
        "description": "done, started, needs_you or problem",
    })
}

/// `post`'s `links`.
fn links_schema() -> Value {
    json!({
        "type": "array",
        "items": {"type": "string"},
        "maxItems": 5,
        "description": "Up to 5 http(s) links",
    })
}

// ----- Calls ------------------------------------------------------------------------------

/// Check the live session on the local helper before dispatching a managed call.
pub(crate) async fn call(server: &Server, name: &str, args: &Value) -> ToolResult {
    if server.own_session.is_none() && server.sync().lock(0).config.token.is_empty() {
        return ToolResult::err("Launch a managed Vilicus session to use its tools");
    }
    let mut worker_project = None;
    if let Some(id) = server.own_session {
        let client = server.view().await;
        let local = client.lock(0);
        let own = local.sessions.iter().find(|s| s.id == id);
        let valid = matches!(local.conn, ConnState::Connected { .. })
            && own.is_some_and(|s| {
                use vilicus_client::ClaudeRole;
                match &server.role {
                    Role::Root => project::is_running(s, ClaudeRole::Root),
                    Role::Project(p) => project_controller(s, p),
                    Role::Worker => {
                        worker_project.clone_from(&s.project);
                        worker_project.is_some() && project::is_running(s, ClaudeRole::Worker)
                    }
                }
            });
        if !valid {
            return ToolResult::err(
                "The running session does not have this Vilicus role in this project",
            );
        }
    }
    if scheduler::NAMES.contains(&name) {
        return scheduler::call(server, worker_project.as_deref(), name, args)
            .await
            .unwrap_or_else(ToolResult::err);
    }
    let done = match &server.role {
        Role::Worker => match worker_project {
            Some(p) => worker::call(server, &p, name, args).await,
            None => Err("A running project worker is required".into()),
        },
        Role::Project(p) => project::call(server, p, name, args).await,
        Role::Root => root::call(server, name, args).await,
    };
    done.unwrap_or_else(ToolResult::err)
}

fn diagnostics_tool(worker: bool) -> Value {
    let mut fields = json!({"id": string("Managed session id, defaults to your own")});
    if !worker {
        fields["machine"] = string("Machine name for a closed session, defaults to this machine");
    }
    tool(
        "read_diagnostics",
        "Troubleshoot stale status icons and missing controller reports. Returns recent timestamped hook, publication and reporting events, current status and helper build. Inspect both the worker and its controller when diagnosing a missed report.",
        fields,
        &[],
    )
}

async fn read_diagnostics(
    server: &Server,
    scope: vilicus_client::DiagnosticScope,
    args: &Value,
) -> Result<ToolResult, String> {
    let id = id_arg(args, "id")?
        .or(server.own_session)
        .ok_or("A session id is required")?;
    let client = server.view().await;
    let all = machines(&client);
    let m = if server.role == Role::Worker {
        0
    } else if let Some(machine) = text_arg(args, "machine")? {
        machine_named(&all, &machine)?
    } else {
        find(&all, id).map_or(0, |(m, _)| m)
    };
    offline(&all[m])?;
    let request = client.read_diagnostics(m, id, scope);
    match server.outcome(&client, m, request).await? {
        Outcome::Diagnostics(snapshot) => {
            let machine = client.lock(m);
            let observed = machine.sessions.iter().find(|s| s.id == id).map(|s| json!({
                    "process": s.status, "busy": s.busy, "agent_state": s.managed().map(|a| a.state),
                    "stuck": s.managed().is_some_and(|a| a.stuck), "changed_at": s.managed().map(|a| a.changed_at),
                }));
            Ok(ToolResult::json(
                &json!({"machine": machine.config.name, "helper_build": machine.helper.build,
                "observed_status": observed, "diagnostics": snapshot}),
            ))
        }
        Outcome::Failed(why) => Err(why),
        other => Err(unexpected(&other)),
    }
}

/// What a tool reads of one machine, copied under a brief lock.
struct Machine {
    name: String,
    connected: bool,
    /// Its id in the network; nil without one.
    id: Uuid,
    /// Its helper runs Claude sessions.
    controllers: bool,
    codex_sessions: bool,
    /// Its helper knows projects.
    has_projects: bool,
    sessions: Vec<SessionInfo>,
    feed: Vec<FeedEntry>,
    projects: Vec<ProjectInfo>,
    /// The controllers set up there.
    controller_list: Vec<ControllerInfo>,
}

/// Every machine of `client`, in its order (this computer first).
fn machines(client: &Client) -> Vec<Machine> {
    (0..client.machine_count())
        .map(|m| {
            let s = client.lock(m);
            Machine {
                name: s.config.name.clone(),
                connected: matches!(s.conn, ConnState::Connected { .. }),
                id: s.machine_id.unwrap_or_default(),
                controllers: s.supports_controllers(),
                codex_sessions: s.supports(vilicus_client::FEATURE_CODEX_SESSIONS),
                has_projects: s.supports_projects(),
                sessions: s.sessions.clone(),
                feed: s.feed.clone(),
                projects: s.projects.clone(),
                controller_list: s.controllers.clone(),
            }
        })
        .collect()
}

/// The machine (index) that lists session `id`, and the session.
fn find(machines: &[Machine], id: Uuid) -> Option<(usize, &SessionInfo)> {
    machines.iter().enumerate().find_map(|(m, machine)| {
        let session = machine.sessions.iter().find(|s| s.id == id)?;
        Some((m, session))
    })
}

/// Session `id` of project `p`, and its machine; refused when no machine lists it in `p`.
fn find_ours(machines: &[Machine], id: Uuid, p: &str) -> Result<(usize, SessionInfo), String> {
    match find(machines, id) {
        Some((m, s)) if in_project(s.project.as_deref(), p) => Ok((m, s.clone())),
        _ => Err(not_ours(id, p)),
    }
}

pub(crate) fn project_controller(s: &SessionInfo, p: &str) -> bool {
    project::is_running(s, vilicus_client::ClaudeRole::Controller)
        && in_project(s.project.as_deref(), p)
}

fn in_project(project: Option<&str>, p: &str) -> bool {
    project.is_some_and(|q| key(q) == key(p))
}

fn not_ours(id: Uuid, p: &str) -> String {
    format!("{id} is not a session of {p}")
}

/// The machine named `name` (ignoring case); refused with the names there are.
fn machine_named(machines: &[Machine], name: &str) -> Result<usize, String> {
    (machines.iter())
        .position(|machine| machine.name.eq_ignore_ascii_case(name.trim()))
        .ok_or_else(|| {
            let names: Vec<&str> = machines.iter().map(|m| m.name.as_str()).collect();
            format!(
                "There is no machine named {name}; the machines are {}",
                names.join(", ")
            )
        })
}

fn offline(machine: &Machine) -> Result<(), String> {
    if machine.connected {
        Ok(())
    } else {
        Err(format!("{} is offline", machine.name))
    }
}

/// Refused while the network's controllers are paused, as this computer (machine 0) says, and
/// while that isn't known (see [`pause_check`]).
fn unless_paused(client: &Client) -> Result<(), String> {
    let s = client.lock(0);
    let connected = matches!(s.conn, ConnState::Connected { .. });
    let supports = s.supports_controllers();
    pause_check(
        &s.config.name,
        connected,
        supports,
        s.controllers_known,
        s.paused,
    )
}

/// Whether a changing tool may go on, from what machine `name` (this computer) said: only
/// while it is connected, its helper has controllers, it has told the pause on this connection
/// (`known`), and that is not `paused`. Never on a pause state it can't vouch for.
fn pause_check(
    name: &str,
    connected: bool,
    supports: bool,
    known: bool,
    paused: bool,
) -> Result<(), String> {
    if !connected {
        Err(format!("{name} is offline"))
    } else if !supports {
        Err(too_old(name))
    } else if !known {
        Err(format!("{name} hasn't answered yet; try again in a moment"))
    } else if paused {
        Err(PAUSED.to_owned())
    } else {
        Ok(())
    }
}

/// Why machine `name` can't run what controllers ask.
fn too_old(name: &str) -> String {
    format!("The helper on {name} is too old for controllers; update it")
}

/// Refused unless `machine` is connected and its helper runs Claude sessions: checked before an
/// allowance is spent on it.
fn able(machine: &Machine) -> Result<(), String> {
    offline(machine)?;
    if machine.controllers {
        Ok(())
    } else {
        Err(too_old(&machine.name))
    }
}

/// `Done`, or the reason it failed.
fn done(outcome: Outcome) -> Result<(), String> {
    match outcome {
        Outcome::Done => Ok(()),
        Outcome::Failed(why) => Err(why),
        // Controllers never ask to create folders: the same words as a helper without the
        // `project_folders` feature.
        Outcome::FolderMissing(folder) => Err(format!("Folder not found: {folder}")),
        other => Err(unexpected(&other)),
    }
}

fn unexpected(outcome: &Outcome) -> String {
    format!("Unexpected answer: {outcome:?}")
}

// ----- Arguments --------------------------------------------------------------------------

/// String argument `name`, if given.
fn text_arg(args: &Value, name: &str) -> Result<Option<String>, String> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(format!("{name} must be a string")),
    }
}

/// String argument `name`, which must be given and not blank.
fn required_text(args: &Value, name: &str) -> Result<String, String> {
    (text_arg(args, name)?)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| format!("{name} is required"))
}

/// A message to be typed into a session (argument `name`): given, not blank, and within the
/// helper's limit, with the helper's own sentence. A larger one never goes out (over 4 MiB the
/// helper would close the whole connection, and every call waiting on it).
fn message_arg(args: &Value, name: &str) -> Result<String, String> {
    let text = required_text(args, name)?;
    if text.len() > MESSAGE_MAX {
        return Err(SIZE_REFUSED.to_owned());
    }
    Ok(text)
}

/// Session id argument `name`, if given.
fn id_arg(args: &Value, name: &str) -> Result<Option<Uuid>, String> {
    let parse = |text: String| {
        (text.trim().parse::<Uuid>())
            .map_err(|_| format!("{name} must be a session id, as list_sessions gives it"))
    };
    text_arg(args, name)?.map(parse).transpose()
}

fn required_id(args: &Value, name: &str) -> Result<Uuid, String> {
    id_arg(args, name)?.ok_or_else(|| format!("{name} is required"))
}

/// `since` (unix ms), if given.
fn since_arg(args: &Value) -> Result<Option<u64>, String> {
    match args.get("since") {
        None | Some(Value::Null) => Ok(None),
        Some(v) => (v.as_u64())
            .or_else(|| v.as_f64().filter(|f| *f >= 0.0).map(|f| f as u64))
            .map(Some)
            .ok_or_else(|| "since must be a time in unix milliseconds".to_owned()),
    }
}

/// `links`: a list of strings, none when not given.
fn links_arg(args: &Value) -> Result<Vec<String>, String> {
    let wrong = || "links must be a list of strings".to_owned();
    match args.get("links") {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => (items.iter())
            .map(|item| item.as_str().map(str::to_owned).ok_or_else(wrong))
            .collect(),
        Some(_) => Err(wrong()),
    }
}

fn post_kind(kind: &str) -> Result<FeedKind, String> {
    match kind.trim() {
        "done" => Ok(FeedKind::Done),
        "started" => Ok(FeedKind::Started),
        "needs_you" => Ok(FeedKind::NeedsYou),
        "problem" => Ok(FeedKind::Problem),
        _ => Err("kind must be one of done, started, needs_you or problem".to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_folder_reads_as_before_to_a_controller() {
        assert_eq!(
            done(Outcome::FolderMissing(r"C:\Work\New".into())),
            Err(r"Folder not found: C:\Work\New".to_owned())
        );
    }

    #[test]
    fn arguments_are_checked() {
        let args = json!({"text": " ", "since": -1, "links": [1], "id": "nope", "kind": "summary"});
        assert_eq!(
            required_text(&args, "text").unwrap_err(),
            "text is required"
        );
        assert_eq!(
            required_text(&args, "task").unwrap_err(),
            "task is required"
        );
        assert!(since_arg(&args).is_err());
        assert!(links_arg(&args).is_err());
        assert!(id_arg(&args, "id").is_err());
        assert!(post_kind("summary").is_err());
        let args = json!({"since": 5, "links": ["https://a"], "id": Uuid::from_u128(1)});
        assert_eq!(since_arg(&args), Ok(Some(5)));
        assert_eq!(links_arg(&args), Ok(vec!["https://a".to_owned()]));
        assert_eq!(id_arg(&args, "id"), Ok(Some(Uuid::from_u128(1))));
        for kind in POST_KINDS {
            assert!(post_kind(kind).is_ok(), "{kind}");
        }
    }

    #[test]
    fn changes_go_on_only_on_a_pause_state_that_is_known_and_off() {
        assert_eq!(pause_check("ROG", true, true, true, false), Ok(()));
        assert_eq!(
            pause_check("ROG", true, true, true, true),
            Err(PAUSED.to_owned())
        );
        assert_eq!(
            pause_check("ROG", true, true, false, false),
            Err("ROG hasn't answered yet; try again in a moment".to_owned())
        );
        // Kept from an earlier connection: not vouched for while offline.
        assert_eq!(
            pause_check("ROG", false, false, true, false),
            Err("ROG is offline".to_owned())
        );
        assert_eq!(
            pause_check("ROG", true, false, false, false),
            Err("The helper on ROG is too old for controllers; update it".to_owned())
        );
    }

    #[test]
    fn a_message_is_1_byte_to_16_kib() {
        let at_most = "é".repeat(MESSAGE_MAX / 2);
        assert_eq!(
            message_arg(&json!({"text": at_most}), "text"),
            Ok(at_most.clone())
        );
        let over = format!("{at_most}x");
        assert_eq!(
            message_arg(&json!({"text": over}), "text"),
            Err(SIZE_REFUSED.to_owned())
        );
        assert_eq!(
            message_arg(&json!({"text": " "}), "text"),
            Err("text is required".to_owned())
        );
    }

    #[test]
    fn the_root_has_no_project_tools() {
        assert!(has(&Role::Project("Acme".into()), "tell_root"));
        assert!(!has(&Role::Root, "tell_root"));
        assert!(!has(&Role::Root, "send"));
        assert!(has(&Role::Root, "list_projects"));
        assert!(has(&Role::Root, "list_sessions"));
        assert!(!has(&Role::Project("Acme".into()), "list_projects"));
    }
}
