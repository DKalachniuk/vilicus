//! The root controller's tools. It reads every project (the reading tools, with a `project`
//! argument), posts entries of its own (about no project), lists and creates projects, sees
//! every controller, and works through the project controllers (`tell_controller`): it starts,
//! messages and ends no session itself.

use std::collections::BTreeMap;

use serde_json::{Value, json};
use vilicus_client::{
    Allowance, ClaudeRole, ClaudeState, ControllerInfo, ProjectInfo, SessionInfo,
};
use vilicus_helper::projects::key;

use super::{
    Machine, ToolResult, able, done, in_project, links_schema, machine_named, machines,
    message_arg, offline, post_kind_schema,
    project::{self, is_running, running},
    required_text, session_id, since, since_turns, string, text_arg, tool, unless_paused,
};
use crate::Server;

/// The root controller's tools.
pub(super) fn tools() -> Vec<Value> {
    vec![
        tool(
            "list_projects",
            "Every project of the network: its name, description, colour, the machines that have a \
             folder for it, and its controller (the machine it is set up on, whether it is on, \
             its session's state), or null without one.",
            json!({}),
            &[],
        ),
        tool(
            "create_project",
            "Creates a project on a machine, with its folder there and its colour.",
            json!({
                "name": string("The project's name"),
                "machine": string("The machine's name"),
                "folder": string("The project's folder on that machine: a full path to a folder that exists"),
                "colour": string("Its colour, as #RRGGBB"),
                "description": string("Shared project context for its sessions"),
            }),
            &["name", "machine", "folder", "colour"],
        ),
        tool(
            "controllers",
            "Every controller set up on every machine: the machine, its settings (its project, \
             null for the root controller; on or off; the user's instructions; the summary \
             time), its session and that session's state, whether it gave up \
             restarting, and when its latest summary was posted.",
            json!({}),
            &[],
        ),
        tool(
            "tell_controller",
            "Queues a message for a project's controller; it is typed, after your tag, once \
             the controller is idle (at most 10 an hour to each).",
            json!({
                "project": string("The project"),
                "text": string("The message, at most 16 KiB"),
            }),
            &["project", "text"],
        ),
        tool(
            "list_sessions",
            "A project's sessions on every machine (without a project, every project's, each \
             with its project): id, machine, task, provider, role and state (null for a plain \
             session), stuck at start, when the state changed (unix ms), completed turns, the \
             start of the last reply, its controller's messages it took in a row, and the \
             previews of the messages waiting to be typed into it.",
            json!({"project": string("The project; default: every project")}),
            &[],
        ),
        tool(
            "read_session",
            "The turns of one of a project's sessions (each prompt with its sender, and the \
             reply), oldest first: at most the newest 50 turns and 200 KB, of the last 7 days \
             unless you give since. Without an id, every session of the project. A plain \
             session gives its screen's text.",
            json!({
                "project": string("The project"),
                "id": session_id("The session"),
                "since": since_turns(),
            }),
            &["project"],
        ),
        tool(
            "read_feed",
            "The feed entries of a project from every machine (without a project, every entry: \
             every project's and yours), oldest first, at most the newest 100, each needs_you \
             entry with its state and the user's reply.",
            json!({
                "project": string("The project; default: every entry"),
                "since": since("the entries posted"),
            }),
            &[],
        ),
        tool(
            "post",
            "Posts an entry of yours (about no project) to the feed. A needs_you entry waits \
             for the user's answer, which is typed into you.",
            json!({
                "kind": post_kind_schema(),
                "text": string("The entry, 1 to 500 characters"),
                "task": string("The task it is about"),
                "links": links_schema(),
            }),
            &["kind", "text"],
        ),
        super::diagnostics_tool(false),
        tool(
            "read_machine_logs",
            "Read recent UI, web, MCP and helper operation timings and outcomes on a connected machine. Records are returned in write order, oldest first. Timestamp is UTC Unix milliseconds and duration is microseconds.",
            json!({
                "machine": string("Machine name, defaults to this machine"),
                "source": {"enum":["ui","web","mcp","helper"]},
                "since": since("actions"),
                "min_duration_ms": {"type":"integer","minimum":0},
                "limit": {"type":"integer","minimum":1,"maximum":vilicus_protocol::LogQuery::MAX_LIMIT,"default":100}
            }),
            &[],
        ),
    ]
}

/// Carries out tool `name` for the root controller.
pub(super) async fn call(server: &Server, name: &str, args: &Value) -> Result<ToolResult, String> {
    match name {
        "read_machine_logs" => read_machine_logs(server, args).await,
        "read_diagnostics" => {
            super::read_diagnostics(server, vilicus_client::DiagnosticScope::Root, args).await
        }
        "list_projects" => list_projects(server).await,
        "create_project" => create_project(server, args).await,
        "controllers" => controllers(server).await,
        "tell_controller" => tell_controller(server, &project_arg(args)?, args).await,
        "list_sessions" => project::list_sessions(server, optional_project(args)?.as_deref()).await,
        "read_session" => project::read_session(server, &project_arg(args)?, args).await,
        "read_feed" => project::read_feed(server, optional_project(args)?.as_deref(), args).await,
        "post" => project::post(server, None, args, None).await,
        _ => Err(format!("Unknown tool: {name}")),
    }
}

async fn read_machine_logs(server: &Server, args: &Value) -> Result<ToolResult, String> {
    let machine = text_arg(args, "machine")?;
    let mut fields = args.as_object().cloned().ok_or("Expected an object")?;
    fields.remove("machine");
    let query: vilicus_protocol::LogQuery = serde_json::from_value(Value::Object(fields))
        .map_err(|e| format!("Invalid log query: {e}"))?;
    if !(1..=vilicus_protocol::LogQuery::MAX_LIMIT).contains(&query.limit) {
        return Err("limit must be 1 through 500".into());
    }
    let client = server.view().await;
    let all = machines(&client);
    let index = match machine {
        Some(machine) => machine_named(&all, &machine)?,
        None => 0,
    };
    offline(&all[index])?;
    let request = client.read_machine_logs(index, query);
    match server.outcome(&client, index, request).await? {
        vilicus_client::Outcome::MachineLogs(records) => Ok(ToolResult::json(&json!({
            "machine": all[index].name, "records": records
        }))),
        vilicus_client::Outcome::Failed(why) => Err(why),
        other => Err(super::unexpected(&other)),
    }
}

/// The `project` argument, which must be given.
fn project_arg(args: &Value) -> Result<String, String> {
    Ok(required_text(args, "project")?.trim().to_owned())
}

/// The `project` argument, if given (blank is none).
fn optional_project(args: &Value) -> Result<Option<String>, String> {
    let p = text_arg(args, "project")?;
    Ok(p.map(|p| p.trim().to_owned()).filter(|p| !p.is_empty()))
}

/// Every project the connected machines define, merged by key as the window merges them (the
/// name and colour from the first machine that has it), in the order of their keys: with the
/// machines that have a folder for it and its controller.
async fn list_projects(server: &Server) -> Result<ToolResult, String> {
    let client = server.view().await;
    let all = machines(&client);
    let mut projects: BTreeMap<String, (&ProjectInfo, Vec<&str>)> = BTreeMap::new();
    for machine in all.iter().filter(|m| m.connected && m.has_projects) {
        for p in &machine.projects {
            let (_, on) = projects.entry(key(&p.name)).or_insert((p, Vec::new()));
            on.push(&machine.name);
        }
    }
    let rows: Vec<Value> = (projects.iter())
        .map(|(k, (p, on))| {
            let controller = controller_of(&all, k).map(|(m, c)| {
                json!({
                    "machine": all[m].name,
                    "on": c.settings.on,
                    "state": state_of(&all[m], c),
                })
            });
            json!({
                "name": p.name.trim(),
                "description": p.description,
                "color": p.color,
                "machines": on,
                "controller": controller,
            })
        })
        .collect();
    Ok(ToolResult::json(&Value::Array(rows)))
}

/// The controller of the project with key `k`, as the connected machines have it set up: the
/// one that is on, else the one set last.
fn controller_of<'a>(all: &'a [Machine], k: &str) -> Option<(usize, &'a ControllerInfo)> {
    (all.iter().enumerate())
        .filter(|(_, machine)| machine.connected)
        .flat_map(|(m, machine)| {
            let ours = (machine.controller_list.iter())
                .filter(|c| (c.settings.project.as_deref()).is_some_and(|p| key(p) == k));
            ours.map(move |c| (m, c))
        })
        .max_by_key(|(_, c)| (c.settings.on, c.rev))
}

/// The Claude state of controller `c`'s session, as `machine` (where it is set up) lists it.
fn state_of(machine: &Machine, c: &ControllerInfo) -> Option<ClaudeState> {
    let id = c.session?;
    let s = machine.sessions.iter().find(|s| s.id == id)?;
    s.managed().map(|c| c.state)
}

/// Every controller set up on every connected machine, as that machine has it, with the
/// machine's name and the state of the controller's session.
async fn controllers(server: &Server) -> Result<ToolResult, String> {
    let client = server.view().await;
    let all = machines(&client);
    let rows: Vec<Value> = (all.iter())
        .filter(|machine| machine.connected)
        .flat_map(|machine| {
            machine.controller_list.iter().map(move |c| {
                let mut row = serde_json::to_value(c).unwrap_or_default();
                if let Value::Object(fields) = &mut row {
                    fields.insert("machine".to_owned(), json!(machine.name));
                    fields.insert("state".to_owned(), json!(state_of(machine, c)));
                }
                row
            })
        })
        .collect();
    Ok(ToolResult::json(&Value::Array(rows)))
}

/// Project `name` on the named machine, with its folder there and its colour: only on a
/// connected machine whose helper knows projects. The helper checks the rest (the name, the
/// colour, that the folder exists there, that the machine has no such project yet).
async fn create_project(server: &Server, args: &Value) -> Result<ToolResult, String> {
    let client = server.view().await;
    unless_paused(&client)?;
    let name = required_text(args, "name")?;
    let machine = required_text(args, "machine")?;
    let folder = required_text(args, "folder")?;
    let colour = required_text(args, "colour")?;
    let all = machines(&client);
    let m = machine_named(&all, &machine)?;
    offline(&all[m])?;
    if !all[m].has_projects {
        let name = &all[m].name;
        return Err(format!(
            "The helper on {name} is too old for projects; update it"
        ));
    }
    let project = ProjectInfo {
        description: text_arg(args, "description")?.unwrap_or_default(),
        name: name.trim().to_owned(),
        color: colour.trim().to_owned(),
        folder: folder.trim().to_owned(),
        direnv: false,
    };
    let request = client.set_project(m, project, None, false);
    done(server.outcome(&client, m, request).await?)?;
    Ok(ToolResult::ok(format!(
        "Created {} on {}",
        name.trim(),
        all[m].name
    )))
}

/// Queues `text` from the root controller for the controller of `project`, within the tell
/// cap. The allowance is asked for only once that controller's machine can take the message.
pub(super) async fn tell_controller(
    server: &Server,
    p: &str,
    args: &Value,
) -> Result<ToolResult, String> {
    let client = server.view().await;
    unless_paused(&client)?;
    let text = message_arg(args, "text")?;
    let all = machines(&client);
    let name = project_name(&all, p);
    let controller = |s: &SessionInfo| {
        is_running(s, ClaudeRole::Controller) && in_project(s.project.as_deref(), p)
    };
    let (m, session) =
        running(&all, controller).ok_or_else(|| format!("The {name} controller isn't running"))?;
    able(&all[m])?;
    let tell = Allowance::Tell {
        from: (server.role == crate::Role::Worker).then(|| p.to_owned()),
        to: Some(p.to_owned()),
    };
    let allowed = client.allow(0, tell);
    done(server.outcome(&client, 0, allowed).await?)?;
    let from = project::sender(server, p)?;
    let request = client.queue_message(m, session, from, &text);
    done(server.outcome(&client, m, request).await?)?;
    Ok(ToolResult::ok(format!("Queued for the {name} controller")))
}

/// Project `p`'s name as the connected machines define it (the first one's), else `p`.
fn project_name(all: &[Machine], p: &str) -> String {
    (all.iter())
        .filter(|machine| machine.connected)
        .flat_map(|machine| machine.projects.iter())
        .find(|q| key(&q.name) == key(p))
        .map_or_else(|| p.to_owned(), |q| q.name.trim().to_owned())
}
