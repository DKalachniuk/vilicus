use serde_json::{Value, json};
use vilicus_client::{
    ControllerSettings, PromptSchedule, ScheduleAction, SchedulePatch, ScheduleTarget, Uuid,
};

use super::{
    ToolResult, done, in_project, key, machines, offline, required_text, string, text_arg, tool,
    unless_paused,
};
use crate::{Role, Server};

pub(super) const NAMES: [&str; 5] = [
    "list_schedules",
    "create_schedule",
    "update_schedule",
    "delete_schedule",
    "run_schedule",
];

pub(super) fn tools(role: &Role) -> Vec<Value> {
    let mut scope = json!({});
    match role {
        Role::Root => {
            scope["project"] =
                string("Project controller to manage. Omit for the root controller.");
        }
        Role::Worker => {
            scope["project"] = string(
                "Your own project's name, to manage its controller's schedules. Omit for the root controller's.",
            );
        }
        Role::Project(_) => {}
    }
    let mut by_id = scope.clone();
    by_id["id"] = string("Schedule UUID from list_schedules");
    let mut fields = scope.clone();
    fields["prompt"] = string("Prompt to deliver (up to 16 KiB)");
    fields["minutes"] = json!({"type":"integer","minimum":1,"maximum":u32::MAX,"description":"Run every this many minutes. With cron, only helpers without cron support use it: defaults to 1440 then."});
    fields["cron"] = json!({"type":"string","description":"Run at the times this cron expression names instead of every `minutes`, in the controller machine's local time: minute hour day-of-month month day-of-week, e.g. \"0 9 * * 1-5\" for 09:00 on weekdays or \"*/30 8-18 * * *\". Takes ranges, lists, steps, JAN-DEC, SUN-SAT and @hourly, @daily, @weekly, @monthly, @yearly, @weekdays. On update, an empty string goes back to the interval."});
    fields["enabled"] =
        json!({"type":"boolean","description":"Run periodically. Defaults to true when creating."});
    fields["skip_permissions"] = json!({"type":"boolean","description":"Skip permission prompts in sessions this schedule starts (both new-session destinations). For Codex this also disables sandboxing. Defaults to true when creating; omit it when updating to keep the schedule's choice."});
    fields["target"] = json!({"description":"Defaults to a fresh worker using the project controller's provider, or to the root controller for root schedules. Older helpers send the project default to the project controller. Use new_session to specify a task and provider, or worker to reuse a session.","oneOf":[
        {"type":"object","properties":{"kind":{"const":"controller"}},"required":["kind"],"additionalProperties":false},
        {"type":"object","properties":{"kind":{"const":"worker"},"session":{"type":"string","format":"uuid"}},"required":["kind","session"],"additionalProperties":false},
        {"type":"object","properties":{"kind":{"const":"new_session"},"task":{"type":"string"},"provider":{"enum":["claude","codex"]}},"required":["kind","task","provider"],"additionalProperties":false}
    ]});
    let mut update = fields.clone();
    update["id"] = by_id["id"].clone();
    // Only creating has a default: a client that fills in defaults must not reset an existing
    // schedule's choice on every update.
    fields["skip_permissions"]["default"] = json!(*role != Role::Worker);
    if *role == Role::Worker {
        fields["skip_permissions"]["description"] = json!(
            "Always false for a worker: the sessions your schedules start have normal permissions."
        );
        update["skip_permissions"]["description"] = json!(
            "You can only turn this off: the sessions your schedules start have normal permissions. To change the prompt or target of a schedule that skips permissions, pass false in the same call."
        );
    }
    vec![
        tool(
            "list_schedules",
            "List the controller's saved schedules with IDs, prompts, intervals or cron expressions, destinations, next due times (status.next_at, unix ms) and last dispatch results.",
            scope,
            &[],
        ),
        tool(
            "create_schedule",
            "Save a recurring prompt on the controller, run every `minutes` or on a `cron` expression (give one). Returns its schedule ID.",
            fields,
            &["prompt"],
        ),
        tool(
            "update_schedule",
            "Edit the supplied fields of one saved schedule. Set enabled to false to suspend recurrence.",
            update,
            &["id"],
        ),
        tool(
            "delete_schedule",
            "Remove one saved schedule and any pending run.",
            by_id.clone(),
            &["id"],
        ),
        tool(
            "run_schedule",
            "Request one run as soon as the destination is available, even when recurrence is disabled. Early runs preserve the periodic deadline.",
            by_id,
            &["id"],
        ),
    ]
}

/// `worker_project`: a worker's own project (from its running session).
pub(super) async fn call(
    server: &Server,
    worker_project: Option<&str>,
    name: &str,
    args: &Value,
) -> Result<ToolResult, String> {
    let project = match &server.role {
        Role::Root => text_arg(args, "project")?,
        Role::Project(own) => {
            if text_arg(args, "project")?.is_some_and(|p| key(&p) != key(own)) {
                return Err("You can only manage your project's schedules".into());
            }
            Some(own.clone())
        }
        // A worker manages the root controller's schedules, or its own project controller's.
        Role::Worker => {
            let own = worker_project.ok_or("A running project worker is required")?;
            match text_arg(args, "project")? {
                Some(p) if key(&p) != key(own) => {
                    return Err(
                        "You can only manage the root controller's or your own project's schedules"
                            .into(),
                    );
                }
                Some(_) => Some(own.to_owned()),
                None => None,
            }
        }
    };
    let client = server.view().await;
    if name != "list_schedules" {
        unless_paused(&client)?;
    }
    let all = machines(&client);
    let remote_project = server.role == Role::Root && project.is_some();
    let (m, controller) = all
        .iter()
        .enumerate()
        .filter(|(m, _)| remote_project || *m == 0)
        .flat_map(|(m, machine)| machine.controller_list.iter().map(move |c| (m, c)))
        .filter(|(_, c)| c.settings.project.as_deref().map(key) == project.as_deref().map(key))
        .max_by_key(|(_, c)| (c.settings.on, c.rev))
        .ok_or("Controller is not configured on an available machine")?;
    offline(&all[m])?;
    if !client
        .lock(m)
        .supports(vilicus_client::FEATURE_SCHEDULE_ACTIONS)
    {
        return Err(format!(
            "Update the helper on {} to manage schedules",
            all[m].name
        ));
    }
    if name == "list_schedules" {
        let schedules: Vec<_> = controller
            .settings
            .schedules
            .iter()
            .flatten()
            .map(|s| {
                let mut item = json!(s);
                item["status"] = json!(controller.schedule_status.get(&s.id));
                item
            })
            .collect();
        return Ok(ToolResult::json(&json!(schedules)));
    }
    let id = if name == "create_schedule" {
        Uuid::new_v4()
    } else {
        required_text(args, "id")?
            .parse::<Uuid>()
            .map_err(|_| "id must be a schedule UUID from list_schedules")?
    };
    let action = match name {
        "create_schedule" | "update_schedule" => {
            let mut patch: SchedulePatch =
                serde_json::from_value(args.clone()).map_err(|e| e.to_string())?;
            let supported = client
                .lock(m)
                .supports(vilicus_client::FEATURE_SCHEDULE_PERMISSIONS);
            if server.role == Role::Worker {
                worker_permissions(
                    &mut patch,
                    (name != "create_schedule").then_some(id),
                    &controller.settings,
                    supported,
                    &all[m].name,
                )?;
            }
            patch.skip_permissions = permissions(
                patch.skip_permissions,
                name == "create_schedule",
                supported,
                &all[m].name,
            )?;
            if patch.sets_cron() {
                vilicus_client::cron::Cron::parse(patch.cron.as_deref().unwrap_or_default())?;
                if !client
                    .lock(m)
                    .supports(vilicus_client::FEATURE_CRON_SCHEDULES)
                {
                    return Err(format!(
                        "Update the helper on {} to use cron schedules",
                        all[m].name
                    ));
                }
            } else if name == "create_schedule" {
                patch.cron = None;
            }
            if let Some(ScheduleTarget::Worker { session }) = &patch.target
                && !all[m].sessions.iter().any(|s| {
                    s.id == *session
                        && project
                            .as_deref()
                            .is_some_and(|p| in_project(s.project.as_deref(), p))
                        && super::project::is_running(s, vilicus_client::ClaudeRole::Worker)
                })
            {
                return Err(
                    "Choose a running worker in this project on the controller's machine".into(),
                );
            }
            if name == "create_schedule" {
                let schedule = PromptSchedule {
                    id,
                    prompt: patch.prompt.ok_or("prompt is required")?,
                    // A cron schedule's interval is only for helpers that can't read cron.
                    minutes: match (patch.minutes, &patch.cron) {
                        (Some(minutes), _) => minutes,
                        (None, Some(_)) => 24 * 60,
                        (None, None) => return Err("Give minutes or cron".into()),
                    },
                    enabled: patch.enabled.unwrap_or(true),
                    target: patch.target.unwrap_or(ScheduleTarget::Controller),
                    skip_permissions: patch.skip_permissions,
                    cron: patch.cron.map(|c| c.trim().to_owned()),
                };
                schedule.validate(project.is_none())?;
                ScheduleAction::Create { schedule }
            } else {
                if patch == SchedulePatch::default() {
                    return Err("Supply a schedule field to update".into());
                }
                ScheduleAction::Update { id, patch }
            }
        }
        "delete_schedule" => ScheduleAction::Remove { id },
        "run_schedule" => ScheduleAction::Run { id },
        _ => return Err("Unknown scheduler tool".into()),
    };
    let request = client.schedule_action(m, project, action);
    done(server.outcome(&client, m, request).await?)?;
    Ok(ToolResult::json(&json!({"id":id})))
}

/// Holds a worker's `patch` of the schedule `id` (`None`: a new one) of the controller `settings`
/// to normal permissions, as its child sessions are: what it creates never skips them, and
/// neither does a schedule whose prompt or target it changes. The user's schedules can still be
/// paused or retimed as they are.
fn worker_permissions(
    patch: &mut SchedulePatch,
    id: Option<Uuid>,
    settings: &ControllerSettings,
    supported: bool,
    machine: &str,
) -> Result<(), String> {
    let refused = "A worker's schedules start sessions with normal permissions";
    let Some(id) = id else {
        if patch.skip_permissions == Some(true) {
            return Err(refused.into());
        }
        if !supported {
            return Err(format!(
                "Update the helper on {machine} to create schedules"
            ));
        }
        patch.skip_permissions = Some(false);
        return Ok(());
    };
    let current = (settings.schedules.iter().flatten())
        .find(|s| s.id == id)
        .ok_or("No such schedule on this controller; check list_schedules and try again")?;
    let skips = |s: &PromptSchedule| {
        s.skips_permissions(settings.provider, settings.codex_skip_permissions)
    };
    if patch.skip_permissions == Some(true) {
        if !skips(current) {
            return Err(refused.into());
        }
        // It does already: no change.
        patch.skip_permissions = None;
    }
    let mut changed = current.clone();
    patch.clone().apply(&mut changed);
    if (&changed.prompt, &changed.target) == (&current.prompt, &current.target) {
        return Ok(());
    }
    if skips(&changed) {
        return Err(
            "This schedule skips permissions: pass skip_permissions false to change its prompt or target"
                .into(),
        );
    }
    // Also if it was turned on since this view of it.
    if supported {
        patch.skip_permissions = Some(false);
    }
    Ok(())
}

/// The `skip_permissions` to send for the value the caller `given` (`create`: a new
/// schedule, which skips unless told otherwise). A helper that doesn't know the choice
/// (`supported` false) gets none, and a caller who set one is told to update it.
fn permissions(
    given: Option<bool>,
    create: bool,
    supported: bool,
    machine: &str,
) -> Result<Option<bool>, String> {
    match (given, supported) {
        (Some(_), false) => Err(format!(
            "Update the helper on {machine} to set skip_permissions"
        )),
        (None, false) => Ok(None),
        (None, true) if create => Ok(Some(true)),
        (given, true) => Ok(given),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn updating_a_schedule_has_no_permission_default() {
        // A client that fills in schema defaults must not re-enable skipping on every update.
        let tools = tools(&Role::Project("Acme".into()));
        let field = |name: &str| {
            let tool = tools.iter().find(|t| t["name"] == name).unwrap();
            tool["inputSchema"]["properties"]["skip_permissions"].clone()
        };
        assert_eq!(field("update_schedule")["type"], "boolean");
        assert!(field("update_schedule").get("default").is_none());
        assert_eq!(field("create_schedule")["type"], "boolean");
        assert_eq!(field("create_schedule")["default"], true);
    }

    #[test]
    fn a_worker_is_told_its_schedules_keep_normal_permissions() {
        let tools = tools(&Role::Worker);
        for (name, default) in [("create_schedule", Some(false)), ("update_schedule", None)] {
            let tool = tools.iter().find(|t| t["name"] == name).unwrap();
            let field = &tool["inputSchema"]["properties"]["skip_permissions"];
            assert_eq!(field.get("default").and_then(Value::as_bool), default);
            let told = field["description"].as_str().unwrap();
            assert!(told.contains("normal permissions"), "{told}");
        }
    }

    #[test]
    fn schedule_permissions_default_on_and_need_a_helper_that_knows_them() {
        assert_eq!(permissions(None, true, true, "Desk"), Ok(Some(true)));
        assert_eq!(
            permissions(Some(false), true, true, "Desk"),
            Ok(Some(false))
        );
        assert_eq!(permissions(None, false, true, "Desk"), Ok(None));
        assert_eq!(permissions(Some(true), false, true, "Desk"), Ok(Some(true)));
        assert_eq!(permissions(None, true, false, "Desk"), Ok(None));
        assert_eq!(
            permissions(Some(false), false, false, "Desk"),
            Err("Update the helper on Desk to set skip_permissions".into())
        );
    }
}
