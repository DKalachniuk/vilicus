use serde_json::{Value, json};
use vilicus_client::{
    ConnState, Outcome,
    automation::{AutomationAction, REQUEST_LIMIT, Suggestion},
};

use super::{ToolResult, done, tool, unexpected, unless_paused};
use crate::Server;

pub(super) fn tools() -> Vec<Value> {
    vec![
        tool(
            "read_automation_context",
            "Read recent user requests (including your own project's controller sessions), active worker repeats, previous suggestions and decisions. Includes partial coverage when machines are offline or older. Also call list_schedules for saved schedules.",
            json!({}),
            &[],
        ),
        tool(
            "record_automation_analysis",
            "Remember a proposed automation or a user's decision using the same scoped pattern name. Omit suggestion to mark an analysis complete with no new idea. Records memory only.",
            json!({"suggestion": {"type":"object","properties":{
                "pattern":{"type":"string","description":"Stable name for this job and scope, up to 160 UTF-8 bytes"},
                "status":{"enum":["proposed","accepted","adjusted","dismissed"]},
                "detail":{"type":"string","description":"Concise evidence, occasions and decision, up to 1024 UTF-8 bytes"}
            },"required":["pattern","status","detail"],"additionalProperties":false}}),
            &[],
        ),
    ]
}

pub(super) async fn read(server: &Server, project: &str) -> Result<ToolResult, String> {
    let client = server.view().await;
    let mut pending = Vec::new();
    let mut unavailable = Vec::new();
    for m in 0..client.machine_count() {
        let (name, connected) = {
            let machine = client.lock(m);
            (
                machine.config.name.clone(),
                matches!(machine.conn, ConnState::Connected { .. }),
            )
        };
        if !connected {
            unavailable.push(json!({"machine":name, "reason":"offline"}));
        } else {
            pending.push((
                m,
                name,
                client.project_automation(m, project, AutomationAction::Read),
            ));
        }
    }
    let mut sources = Vec::new();
    let mut requests = Vec::new();
    let mut omitted = 0;
    for (m, name, request) in pending {
        let context = match server.outcome(&client, m, request).await {
            Ok(Outcome::AutomationContext(context)) => context,
            other => {
                let why = match other {
                    Ok(Outcome::Failed(why)) | Err(why) => why,
                    Ok(other) => unexpected(&other),
                };
                unavailable.push(json!({"machine":name, "reason":why}));
                continue;
            }
        };
        omitted += context.omitted_requests;
        requests.extend(context.requests.into_iter().map(|r| (r, name.clone())));
        sources.push(json!({"machine":name, "repeats":context.repeats, "memory":context.memory}));
    }
    requests.sort_by_key(|(r, _)| (r.asked_at, r.session));
    let skip = requests.len().saturating_sub(REQUEST_LIMIT);
    let requests: Vec<_> = requests.into_iter().skip(skip).map(|(r, machine)| json!({
        "machine":machine, "session":r.session, "task":r.task, "asked_at":r.asked_at, "prompt":r.prompt,
    })).collect();
    Ok(ToolResult::json(
        &json!({"requests":requests, "omitted_requests":omitted + skip,
        "sources":sources, "unavailable":unavailable}),
    ))
}

pub(super) async fn record(
    server: &Server,
    project: &str,
    args: &Value,
) -> Result<ToolResult, String> {
    let client = server.view().await;
    unless_paused(&client)?;
    let controller = server
        .own_session
        .ok_or("A running project controller is required")?;
    let suggestion = args
        .get("suggestion")
        .map(|v| serde_json::from_value::<Suggestion>(v.clone()))
        .transpose()
        .map_err(|e| e.to_string())?;
    let request = client.project_automation(
        0,
        project,
        AutomationAction::Record {
            controller,
            suggestion,
        },
    );
    done(server.outcome(&client, 0, request).await?)?;
    Ok(ToolResult::ok("Recorded"))
}
