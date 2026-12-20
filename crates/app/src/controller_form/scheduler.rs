use std::time::{SystemTime, UNIX_EPOCH};

use eframe::egui::{Button, ComboBox, DragValue, TextEdit, Ui};
use vilicus_client::{
    AgentProvider, ClaudeRole, ClaudeState, PromptSchedule, ScheduleTarget, SessionInfo,
    SessionStatus, Uuid, cron::Cron,
};

use super::{ControllerForm, MachineView, dim};
use crate::{privacy, tree::key_of};

pub(super) fn editor(
    ui: &mut Ui,
    form: &mut ControllerForm,
    machine: &MachineView,
    project: Option<&str>,
) -> Option<Uuid> {
    if !machine.scheduler {
        ui.label(dim(
            "Update this machine's helper to use scheduled prompts.",
        ));
    } else if !form.on {
        ui.label(dim("Turn on the controller to run these schedules."));
    } else if machine.paused {
        ui.label(dim("Controllers are paused."));
    }
    let selection = ui.scope_id().with(("selected schedule", project));
    let schedules = form.schedules.as_deref().unwrap_or_default();
    let mut selected = ui
        .data(|d| d.get_temp::<Uuid>(selection))
        .and_then(|id| schedules.iter().position(|s| s.id == id))
        .unwrap_or(0);
    let add = ui
        .horizontal(|ui| {
            if schedules.is_empty() {
                ui.label(dim("No scheduled prompts"));
            } else {
                ComboBox::from_id_salt("schedules")
                    .selected_text(label(ui, &schedules[selected]))
                    .show_ui(ui, |ui| {
                        for (i, schedule) in schedules.iter().enumerate() {
                            ui.selectable_value(&mut selected, i, label(ui, schedule));
                        }
                    });
            }
            ui.add_enabled(
                machine.scheduler && schedules.len() < 32,
                eframe::egui::Button::new("Add schedule"),
            )
            .clicked()
        })
        .inner;
    if add {
        let schedules = form.schedules.get_or_insert_with(Vec::new);
        selected = schedules.len();
        schedules.push(PromptSchedule {
            id: Uuid::new_v4(),
            enabled: true,
            minutes: 30,
            target: ScheduleTarget::Controller,
            prompt: String::new(),
            skip_permissions: machine.schedule_permissions.then_some(true),
            cron: None,
        });
    }
    let schedules = form.schedules.as_mut()?;
    let schedule = schedules.get_mut(selected)?;
    ui.data_mut(|d| d.insert_temp(selection, schedule.id));
    let mut run = None;
    let remove = ui
        .push_id(schedule.id, |ui| {
            timing_editor(ui, schedule, machine.cron_schedules);
            if let Some(project) = project {
                target_editor(
                    ui,
                    schedule,
                    machine,
                    project,
                    form.provider,
                    form.codex_skip_permissions,
                );
            } else {
                ui.label(dim("Destination · Root controller"));
            }
            ui.label("Prompt");
            privacy::edit(ui, &mut schedule.prompt, |v| {
                TextEdit::multiline(v)
                    .desired_width(f32::INFINITY)
                    .desired_rows(3)
                    .hint_text("Review open PRs requesting my review and report new findings.")
            });
            let saved = machine
                .controllers
                .iter()
                .find(|c| c.settings.project.as_deref().map(key_of) == project.map(key_of));
            let status = saved
                .filter(|c| c.settings.schedules.iter().flatten().any(|s| s == schedule))
                .and_then(|c| c.schedule_status.get(&schedule.id));
            let reason = if !machine.online || !machine.schedule_actions {
                Some("Connect to a helper that supports Run now.")
            } else if status.is_none() {
                Some("Save this schedule before running it.")
            } else if machine.paused || !saved.is_some_and(|c| c.settings.on) {
                Some("Turn on the controller and resume controllers to run this schedule.")
            } else if status.is_some_and(|s| s.run_requested) {
                Some("A manual run is already pending.")
            } else {
                None
            };
            if ui
                .add_enabled(reason.is_none(), eframe::egui::Button::new("Run now"))
                .on_disabled_hover_text(reason.unwrap_or_default())
                .clicked()
            {
                run = Some(schedule.id);
            }
            if let Some(status) = status {
                if status.run_requested {
                    ui.label(dim("Manual run pending"));
                }
                if form.on && schedule.enabled && !machine.paused {
                    let now = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis() as u64;
                    let minutes = status.next_at.saturating_sub(now).div_ceil(60_000);
                    ui.label(dim(due_in(minutes)));
                }
                if let Some(last) = &status.last_result {
                    ui.label(dim(format!("Last run · {}", privacy::text(ui.ctx(), last))));
                }
            }
            ui.small_button("Remove schedule").clicked()
        })
        .inner;
    if remove {
        schedules.remove(selected);
    }
    run
}

/// Enabled, and when it runs: every so many minutes, or (on a helper that takes them, or for a
/// schedule that already has one) a cron expression.
fn timing_editor(ui: &mut Ui, schedule: &mut PromptSchedule, cron_supported: bool) {
    ui.horizontal(|ui| {
        ui.checkbox(&mut schedule.enabled, "Enabled");
        if cron_supported || schedule.cron.is_some() {
            let mut on_cron = schedule.cron.is_some();
            ui.selectable_value(&mut on_cron, false, "Every");
            if ui
                .add_enabled(
                    cron_supported || on_cron,
                    Button::selectable(on_cron, "Cron"),
                )
                .clicked()
            {
                on_cron = true;
            }
            if on_cron != schedule.cron.is_some() {
                schedule.cron = on_cron.then(|| "0 9 * * 1-5".to_owned());
            }
        } else {
            ui.label("Every");
        }
        match &mut schedule.cron {
            Some(cron) => {
                ui.add(
                    TextEdit::singleline(cron)
                        .desired_width(140.0)
                        .hint_text("0 9 * * 1-5"),
                )
                .on_hover_text(
                    "minute hour day-of-month month day-of-week, in this machine's local time. \
                     For example 0 9 * * 1-5 (09:00 on weekdays) or */30 8-18 * * *.",
                );
            }
            None => {
                ui.add(
                    DragValue::new(&mut schedule.minutes)
                        .range(1..=u32::MAX)
                        .suffix(" min"),
                );
            }
        }
    });
    if let Some(Err(why)) = schedule.cron.as_deref().map(Cron::parse) {
        ui.label(dim(why));
    } else if schedule.cron.is_some() && !cron_supported {
        ui.label(dim("Update this machine's helper to run cron schedules."));
    }
}

/// "Due", or "Due in …" for `minutes` from now.
fn due_in(minutes: u64) -> String {
    match minutes {
        0 => "Due".into(),
        1..120 => format!("Due in {minutes} min"),
        120..2_880 => format!("Due in {} h {} min", minutes / 60, minutes % 60),
        _ => format!("Due in {} days", minutes / 1_440),
    }
}

fn label(ui: &Ui, schedule: &PromptSchedule) -> String {
    let text = privacy::text(ui.ctx(), schedule.prompt.trim());
    let first = text.lines().next().unwrap_or("New prompt");
    let preview: String = first.chars().take(32).collect();
    match &schedule.cron {
        Some(cron) => format!("{preview} · {cron}"),
        None => format!("{preview} · {} min", schedule.minutes),
    }
}

fn session_label(ui: &Ui, session: &SessionInfo) -> String {
    let task = session.task.as_deref().unwrap_or(&session.title);
    format!(
        "{} · {}",
        privacy::text(ui.ctx(), task),
        &session.id.to_string()[..8]
    )
}

fn target_editor(
    ui: &mut Ui,
    schedule: &mut PromptSchedule,
    machine: &MachineView,
    project: &str,
    controller_provider: AgentProvider,
    codex_skip_permissions: bool,
) {
    let workers: Vec<_> = machine
        .sessions
        .iter()
        .filter(|s| {
            s.project
                .as_deref()
                .is_some_and(|p| key_of(p) == key_of(project))
                && s.status == SessionStatus::Running
                && s.managed()
                    .is_some_and(|a| a.role == ClaudeRole::Worker && a.state != ClaudeState::Ended)
        })
        .collect();
    let target = &mut schedule.target;
    let default_label = if machine.direct_project_schedules {
        "New session (project settings)"
    } else {
        "This controller"
    };
    let current = match target {
        ScheduleTarget::Controller => default_label.into(),
        ScheduleTarget::NewSession { .. } => "New session each run".into(),
        ScheduleTarget::Worker { session } => workers
            .iter()
            .find(|s| s.id == *session)
            .map(|s| session_label(ui, s))
            .unwrap_or_else(|| format!("Unavailable · {}", &session.to_string()[..8])),
    };
    ComboBox::from_label("Destination")
        .selected_text(current)
        .show_ui(ui, |ui| {
            ui.selectable_value(target, ScheduleTarget::Controller, default_label);
            if ui
                .selectable_label(
                    matches!(target, ScheduleTarget::NewSession { .. }),
                    "New session each run",
                )
                .clicked()
                && !matches!(target, ScheduleTarget::NewSession { .. })
            {
                *target = ScheduleTarget::NewSession {
                    task: String::new(),
                    provider: controller_provider,
                };
            }
            for worker in workers {
                ui.selectable_value(
                    target,
                    ScheduleTarget::Worker { session: worker.id },
                    session_label(ui, worker),
                );
            }
        });
    if let ScheduleTarget::NewSession { task, provider } = target {
        ui.horizontal(|ui| {
            ui.label("Task");
            privacy::edit(ui, task, |v| {
                TextEdit::singleline(v)
                    .hint_text("PR reviews")
                    .desired_width(140.0)
            });
            ui.selectable_value(provider, AgentProvider::Claude, "Claude");
            ui.selectable_value(provider, AgentProvider::Codex, "Codex");
        });
        if !machine.schedule_permissions {
            ui.label(dim(match provider {
                AgentProvider::Claude => "New Claude sessions skip permission prompts.",
                AgentProvider::Codex => "New Codex sessions bypass approvals and sandboxing.",
            }));
        }
    }
    // The provider of the session this schedule starts, if it starts one.
    let starts = match &schedule.target {
        ScheduleTarget::NewSession { provider, .. } => Some(*provider),
        ScheduleTarget::Controller if machine.direct_project_schedules => Some(controller_provider),
        _ => None,
    };
    let Some(provider) = starts else {
        return;
    };
    if machine.schedule_permissions {
        let mut skip = schedule.skips_permissions(controller_provider, codex_skip_permissions);
        let hover = match provider {
            AgentProvider::Claude => "Start Claude with --dangerously-skip-permissions.",
            AgentProvider::Codex => {
                "Run Codex with --dangerously-bypass-approvals-and-sandbox. This disables approval prompts and sandboxing."
            }
        };
        if ui
            .checkbox(&mut skip, "Skip permissions")
            .on_hover_text(hover)
            .changed()
        {
            schedule.skip_permissions = Some(skip);
        }
    }
    ui.label(dim(
        "The daily limit is 3 session starts per task and 10 per project.",
    ));
}
