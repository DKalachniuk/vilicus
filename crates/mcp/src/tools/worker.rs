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
        tool(
            "complete_scan",
            "Only for a Vilicus watcher assignment. Atomically register one page of events in oldest-first order and its checkpoint. On failure pass error instead of advancing the checkpoint. Never include secrets.",
            json!({
                "scan":string("Scan UUID from the watcher assignment"),
                "events":{"type":"array","maxItems":16,"items":{"type":"object","properties":{
                    "kind":string("Exact requested event type"),"external_id":string("Stable item key including repository or workspace"),"revision":string("Stable revision, commit or occurrence ID"),"title":string("Short description"),"attributes":{"type":"object","additionalProperties":{"type":"string"}}
                },"required":["kind","external_id","revision","title"],"additionalProperties":false}},
                "checkpoint":string("Opaque next scan position, up to 512 bytes. Use empty string for full scans."),
                "error":string("Why the scan failed")
            }),
            &["scan"],
        ),
        tool(
            "finish_step",
            "Only for a Vilicus automation stage. Report success or failure exactly once. The result is handed to the next stage after this session finishes.",
            json!({
                "success":{"type":"boolean"},"summary":string("Result, evidence or blocker for the next stage, up to 1500 bytes")
            }),
            &["success", "summary"],
        ),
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
        "complete_scan" | "finish_step" => {
            use vilicus_client::{
                automation::AutomationAction,
                factory::{Action, Report},
            };
            let worker = server.own_session.ok_or("A worker session is required")?;
            let action = if name == "complete_scan" {
                let scan = serde_json::from_value(args["scan"].clone())
                    .map_err(|_| "Supply a valid scan UUID")?;
                let error = args
                    .get("error")
                    .map(|v| {
                        v.as_str()
                            .map(str::to_owned)
                            .ok_or("Expected an error string")
                    })
                    .transpose()?;
                let (events, checkpoint) = if error.is_some() {
                    (vec![], String::new())
                } else {
                    (
                        serde_json::from_value(args["events"].clone())
                            .map_err(|e| format!("Invalid events: {e}"))?,
                        args["checkpoint"]
                            .as_str()
                            .ok_or("Supply the next checkpoint")?
                            .to_owned(),
                    )
                };
                Action::CompleteScan {
                    worker,
                    scan,
                    events,
                    checkpoint,
                    error,
                }
            } else {
                let report: Report =
                    serde_json::from_value(args.clone()).map_err(|e| e.to_string())?;
                Action::FinishStep { worker, report }
            };
            let client = server.view().await;
            let request = client.project_automation(
                0,
                p,
                AutomationAction::Factory {
                    action: Box::new(action),
                },
            );
            super::done(server.outcome(&client, 0, request).await?)?;
            Ok(ToolResult::ok("Recorded"))
        }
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
