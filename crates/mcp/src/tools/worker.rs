use serde_json::{Value, json};

use super::{ToolResult, project, root, session_id, since_turns, string, tool};
use crate::Server;

pub(super) fn tools() -> Vec<Value> {
    let mut tools = vec![
        project::get_project_tool(),
        tool(
            "list_sessions",
            "List your direct child sessions and their progress.",
            json!({}),
            &[],
        ),
        tool(
            "read_session",
            "Read the recent turns of one of your direct children.",
            json!({"id": session_id("Your child session"), "since": since_turns()}),
            &["id"],
        ),
        tool(
            "start_session",
            "Start a child worker in your project on this machine with normal provider permissions. Uses the project's start allowance.",
            json!({"task": string("Task name"), "prompt": string("First instruction"),
                "provider": {"type":"string","enum":["claude","codex"], "default":"claude"}}),
            &["task", "prompt"],
        ),
        tool(
            "send",
            "Queue a follow-up prompt for one of your direct children.",
            json!({"id": session_id("Your child session"), "text": string("The follow-up instruction")}),
            &["id", "text"],
        ),
        tool(
            "tell_controller",
            "Send an update or coordination request to your own project controller.",
            json!({"text": string("Message for the controller")}),
            &["text"],
        ),
        super::diagnostics_tool(true),
    ];
    for tool in &mut tools {
        tool["inputSchema"]["additionalProperties"] = json!(false);
    }
    tools
}

pub(super) async fn call(
    server: &Server,
    p: &str,
    name: &str,
    args: &Value,
) -> Result<ToolResult, String> {
    let definition = tools()
        .into_iter()
        .find(|t| t["name"] == name)
        .ok_or("Unknown worker tool")?;
    let fields = args
        .as_object()
        .ok_or("Expected an object of tool arguments")?;
    if let Some(key) = fields
        .keys()
        .find(|key| definition["inputSchema"]["properties"].get(key).is_none())
    {
        return Err(format!("Worker tool {name} has no argument {key}"));
    }
    match name {
        "read_diagnostics" => {
            super::read_diagnostics(
                server,
                vilicus_client::DiagnosticScope::Worker {
                    project: p.to_owned(),
                    session: server.own_session.ok_or("A running worker is required")?,
                },
                args,
            )
            .await
        }
        "get_project" => project::get_project(server, p).await,
        "list_sessions" => project::list_sessions(server, Some(p)).await,
        "read_session" => project::read_session(server, p, args).await,
        "start_session" => project::start_session(server, p, args).await,
        "send" => project::send(server, p, args).await,
        "tell_controller" => root::tell_controller(server, p, args).await,
        _ => Err(format!("Unknown worker tool: {name}")),
    }
}
