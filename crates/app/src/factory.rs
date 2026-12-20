//! A project controller's automation studio. Only live snapshots come from the host.
//! The animated preview is local and never submits a scan.
mod flow;

use crate::{
    privacy,
    theme::{self, color},
    tree::{MachineView, key_of},
};
use eframe::egui::{
    self, Button, Color32, ComboBox, DragValue, Frame, Id, Modal, RichText, ScrollArea, TextEdit,
    Ui,
};
use vilicus_client::{
    AgentProvider, ClaudeRole, ClaudeState, Client, Outcome, RequestId, SessionStatus, Uuid,
    automation::AutomationAction, factory::*,
};

const MINT: Color32 = Color32::from_rgb(89, 216, 185);
const LILAC: Color32 = Color32::from_rgb(175, 160, 255);
const RED: Color32 = Color32::from_rgb(255, 136, 141);

pub struct Dialog {
    machine: usize,
    project: String,
    source: Option<Uuid>,
    item: Option<Uuid>,
    draft: Option<Rule>,
    pending: Option<RequestId>,
    error: Option<String>,
    motion: bool,
    confirm_remove: bool,
}

fn step(name: &str, goal: &str, provider: AgentProvider) -> Step {
    Step {
        name: name.into(),
        goal: goal.into(),
        approval: true,
        provider,
    }
}

fn template(index: usize) -> Rule {
    use AgentProvider::{Claude, Codex};
    let (name, kind, instruction, steps) = match index {
        0 => (
            "PR reviews",
            "pr.updated",
            "Check open, non-draft pull requests requesting my review in this repository. Report new head commits. Use repository and PR number as the ID and the commit SHA as the revision.",
            vec![step(
                "Review",
                "Review the specified revision. Summarize findings with file locations. Keep the review private.",
                Codex,
            )],
        ),
        1 => (
            "Ready tickets",
            "ticket.ready",
            "Find tickets entering Ready for Development on my team with the automation label. Use the workspace and ticket key as ID and the change ID as revision.",
            vec![
                step(
                    "Plan",
                    "Read the ticket and produce an implementation plan with test cases. Do not edit files.",
                    Claude,
                ),
                step(
                    "Build",
                    "Implement the approved plan in an isolated worktree. Run relevant tests and report the worktree and commit. Do not push.",
                    Codex,
                ),
                step(
                    "Review",
                    "Independently review the commit and tests. Report any gaps without publishing.",
                    Claude,
                ),
            ],
        ),
        2 => (
            "Production alerts",
            "incident.open",
            "Check for newly opened production alerts. Group repeated alerts by monitor and service. Use the incident ID as revision.",
            vec![step(
                "Investigate",
                "Compare errors, traces and deployments. Recommend next steps with evidence. Read only.",
                Claude,
            )],
        ),
        _ => ("", "", "", vec![]),
    };
    Rule {
        id: Uuid::new_v4(),
        name: name.into(),
        kind: kind.into(),
        instruction: instruction.into(),
        steps,
        enabled: true,
        minutes: 15,
        provider: Codex,
        session: None,
        filter_key: String::new(),
        filter_value: String::new(),
    }
}

fn safe(ui: &Ui, value: &str) -> String {
    privacy::text(ui.ctx(), value).into_owned()
}

fn accent(ui: &mut Ui, label: &str) -> egui::Response {
    ui.add(
        Button::new(RichText::new(label).strong().color(Color32::WHITE)).fill(color(theme::ACCENT)),
    )
}

impl Dialog {
    pub fn new(machine: usize, project: String) -> Self {
        Self {
            machine,
            project,
            source: None,
            item: None,
            draft: None,
            pending: None,
            error: None,
            motion: true,
            confirm_remove: false,
        }
    }

    pub fn show(
        &mut self,
        ctx: &egui::Context,
        machines: &[MachineView],
        client: &Client,
        selected: &mut Option<(usize, Uuid)>,
    ) -> bool {
        let Some(m) = machines.get(self.machine) else {
            return true;
        };
        if let Some(req) = self.pending
            && let Some(reply) = client.take_outcome(self.machine, req)
        {
            self.pending = None;
            match reply {
                Outcome::Done => {
                    self.draft = None;
                    self.error = None;
                    self.confirm_remove = false;
                }
                Outcome::Failed(why) => self.error = Some(why),
                _ => self.error = Some("Unexpected reply from the controller host".into()),
            }
        }
        let controller = m
            .controllers
            .iter()
            .find(|c| c.settings.project.as_deref() == Some(&self.project));
        let board = controller.and_then(|c| c.factory.as_deref());
        let live = m.online && !m.paused && controller.is_some_and(|c| c.settings.on);
        let mut close = false;
        let mut send = None;
        let mut open = None;
        let modal = Modal::new(Id::unique("project automations")).show(ctx, |ui| {
            ui.set_width((ctx.content_rect().width() - 68.).clamp(240., 780.));
            ui.horizontal_wrapped(|ui| {
                ui.heading("Automations");
                ui.label(RichText::new(safe(ui, &self.project)).color(LILAC));
                ui.weak(safe(ui, &m.name));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    close = ui
                        .add_enabled(self.pending.is_none(), Button::new("Close"))
                        .clicked();
                    ui.checkbox(&mut self.motion, "Motion");
                });
            });
            ui.separator();
            if let Some(why) = &self.error {
                ui.colored_label(RED, safe(ui, why));
            }
            let Some(board) = board else {
                ui.label("Reconnect to a controller host with automation support.");
                return;
            };
            if !live {
                ui.colored_label(
                    color(theme::WARNING),
                    if !m.online {
                        "Offline · last known state"
                    } else if m.paused {
                        "Controllers paused"
                    } else {
                        "Turn on the project controller to run automations"
                    },
                );
            }
            ScrollArea::vertical()
                .max_height((ctx.content_rect().height() - 165.).max(120.))
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 7.;
                    ui.add_enabled_ui(m.online && self.pending.is_none(), |ui| {
                        if let Some(rule) = &mut self.draft {
                            match editor(ui, rule, board, m, &self.project, self.motion) {
                                Edit::Save => {
                                    self.source = Some(rule.id);
                                    self.item = None;
                                    send = Some(Action::Save { rule: rule.clone() });
                                }
                                Edit::Cancel => {
                                    self.draft = None;
                                    self.error = None;
                                }
                                Edit::None => {}
                            }
                        } else {
                            send = self.dashboard(ui, board, m, live, &mut open);
                        }
                    });
                });
            if self.pending.is_some() {
                ui.spinner();
            }
        });
        if let Some(id) = open {
            *selected = Some((self.machine, id));
            return true;
        }
        if let Some(action) = send {
            self.error = None;
            self.pending = Some(client.project_automation(
                self.machine,
                &self.project,
                AutomationAction::Factory {
                    action: Box::new(action),
                },
            ));
        }
        close
            || (self.pending.is_none()
                && modal.is_top_modal
                && !modal.any_popup_open
                && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)))
    }

    fn dashboard(
        &mut self,
        ui: &mut Ui,
        board: &Board,
        m: &MachineView,
        live: bool,
        open: &mut Option<Uuid>,
    ) -> Option<Action> {
        let mut action = None;
        if board.sources.is_empty() {
            ui.add_space(6.);
            ui.label(
                RichText::new("Choose a starting workflow")
                    .strong()
                    .size(16.),
            );
            ui.label("Use a Claude or Codex session with access to your source. Edit the scan and approval rules before saving.");
            flow::draw(ui, &template(1), flow::View::Preview, self.motion);
            ui.horizontal_wrapped(|ui| {
                for (idx, label) in [
                    "Review PRs",
                    "Work on tickets",
                    "Investigate alerts",
                    "Custom source",
                ]
                .iter()
                .enumerate()
                {
                    if accent(ui, label).clicked() {
                        self.draft = Some(template(idx));
                    }
                }
            });
            return None;
        }
        ui.horizontal_wrapped(|ui| {
            let current = board
                .sources
                .iter()
                .find(|s| Some(s.rule.id) == self.source)
                .unwrap_or(&board.sources[0]);
            self.source = Some(current.rule.id);
            ComboBox::from_id_salt("factory source")
                .selected_text(safe(ui, &current.rule.name))
                .show_ui(ui, |ui| {
                    for s in &board.sources {
                        let pending = board
                            .items
                            .iter()
                            .filter(|i| {
                                i.source == s.rule.id
                                    && matches!(i.phase, Phase::Approval | Phase::Failed)
                            })
                            .count();
                        let mut name = safe(ui, &s.rule.name);
                        if pending > 0 {
                            name.push_str(&format!("  ·  {pending} pending"));
                        }
                        if ui
                            .selectable_value(&mut self.source, Some(s.rule.id), name)
                            .changed()
                        {
                            self.item = None;
                            self.confirm_remove = false;
                            self.error = None;
                        }
                    }
                });
            ui.menu_button("+ Source", |ui| {
                for (idx, label) in ["PR reviews", "Ready tickets", "Production alerts", "Custom"]
                    .iter()
                    .enumerate()
                {
                    if ui.button(*label).clicked() {
                        self.draft = Some(template(idx));
                        ui.close();
                    }
                }
            });
        });
        let source = board
            .sources
            .iter()
            .find(|s| Some(s.rule.id) == self.source)?;
        let rule = &source.rule;
        let running = live && rule.enabled;
        let items: Vec<_> = board
            .items
            .iter()
            .rev()
            .filter(|i| i.source == rule.id)
            .collect();
        let item = items
            .iter()
            .copied()
            .find(|i| Some(i.id) == self.item)
            .or_else(|| items.iter().copied().find(|i| i.phase == Phase::Running))
            .or_else(|| items.iter().copied().find(|i| !i.phase.terminal()))
            .or_else(|| items.first().copied());
        let view = if source.scan.is_some() && self.item.is_none() {
            flow::View::Scan
        } else {
            flow::View::Live(item)
        };
        flow::draw(ui, rule, view, self.motion && running);
        ui.horizontal_wrapped(|ui| {
            let status = if !rule.enabled {
                "Disabled"
            } else {
                &source.status
            };
            ui.colored_label(
                if status.starts_with("Scan failed") {
                    RED
                } else {
                    MINT
                },
                safe(ui, status),
            );
            if running && source.scan.is_none() {
                let minutes = source
                    .next_at
                    .saturating_sub(crate::feed_view::now_ms())
                    .div_ceil(60_000);
                if minutes == 0 {
                    ui.weak("Due · waiting for watcher");
                } else {
                    ui.weak(format!("Next scan in {minutes} min"));
                    ui.ctx()
                        .request_repaint_after(std::time::Duration::from_secs(30));
                }
            }
            if ui
                .add_enabled(running && source.scan.is_none(), Button::new("Scan now"))
                .clicked()
            {
                action = Some(Action::Scan { source: rule.id });
            }
            if let Some(id) = source.watcher
                && m.sessions.iter().any(|s| s.id == id)
                && ui.button("Open watcher").clicked()
            {
                *open = Some(id);
            }
            if ui.button("Edit rule").clicked() {
                self.draft = Some(rule.clone());
            }
            if ui
                .button(if rule.enabled { "Disable" } else { "Enable" })
                .clicked()
            {
                action = Some(Action::Enable {
                    source: rule.id,
                    enabled: !rule.enabled,
                });
            }
            if !rule.enabled && ui.button("Remove…").clicked() {
                self.confirm_remove = true;
            }
        });
        if self.confirm_remove && !rule.enabled {
            ui.horizontal_wrapped(|ui| {
                ui.label("Remove this source, checkpoint and work history?");
                if ui.button("Remove permanently").clicked() {
                    action = Some(Action::Remove { source: rule.id });
                }
                if ui.button("Cancel").clicked() {
                    self.confirm_remove = false;
                }
            });
        }
        ui.separator();
        ui.horizontal_wrapped(|ui| {
            ui.strong(format!("Work items · {}", items.len()));
            if self.item.is_some() && ui.button("Follow live").clicked() {
                self.item = None;
            }
            ui.weak(format!(
                "Needs attention · {}",
                items
                    .iter()
                    .filter(|i| matches!(i.phase, Phase::Approval | Phase::Failed))
                    .count()
            ));
        });
        let Some(item) = item else {
            ui.weak("No matches yet. Scan now or wait for the next interval.");
            return action;
        };
        Frame::new()
            .fill(color(theme::ITEM_HOVER))
            .corner_radius(10)
            .inner_margin(12)
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    ui.colored_label(
                        flow::tint(item.phase),
                        RichText::new(flow::label(item.phase)).strong(),
                    );
                    ui.strong(safe(ui, &item.event.title));
                });
                ui.weak(safe(
                    ui,
                    &format!(
                        "{}  ·  {}  ·  {}",
                        item.event.kind, item.event.external_id, item.event.revision
                    ),
                ));
                if !item.note.is_empty() {
                    ui.label(safe(ui, &item.note));
                }
                if !item.phase.terminal()
                    && let Some(step) = rule.steps.get(item.stage)
                {
                    ui.label(safe(
                        ui,
                        &format!("{} · {:?}  —  {}", step.name, step.provider, step.goal),
                    ));
                }
                if matches!(item.phase, Phase::Failed | Phase::Approval | Phase::Queued) {
                    ui.horizontal_wrapped(|ui| {
                        let decide = |approve| Action::Decide {
                            item: item.id,
                            stage: item.stage,
                            attempts: item.attempts.len(),
                            approve,
                        };
                        if item.phase != Phase::Queued
                            && ui
                                .add_enabled_ui(running, |ui| {
                                    accent(
                                        ui,
                                        if item.phase == Phase::Failed {
                                            "Retry stage"
                                        } else {
                                            "Approve stage"
                                        },
                                    )
                                })
                                .inner
                                .clicked()
                        {
                            action = Some(decide(true));
                        }
                        if ui.button("Dismiss").clicked() {
                            action = Some(decide(false));
                        }
                    });
                }
                if let Some(a) = item.attempts.last()
                    && item.phase == Phase::Running
                    && let Some(s) = m.sessions.iter().find(|s| s.id == a.session)
                {
                    ui.horizontal_wrapped(|ui| {
                        if let Some(info) = s.managed() {
                            ui.label(format!("Agent · {:?}", info.state));
                        }
                        if ui.button("Open session").clicked() {
                            *open = Some(a.session);
                        }
                    });
                }
                ui.push_id(item.id, |ui| {
                    ui.collapsing("Event details and stage history", |ui| {
                        for (k, v) in &item.event.attributes {
                            ui.label(safe(ui, &format!("{k}  ·  {v}")));
                        }
                        for a in &item.attempts {
                            let status = match &a.report {
                                Some(report) if report.success => "Success",
                                Some(_) => "Failed",
                                None => "No report",
                            };
                            ui.weak(format!(
                                "Stage {}  ·  {status}  ·  {}",
                                a.stage + 1,
                                a.session
                            ));
                            if let Some(report) = &a.report {
                                ui.label(safe(ui, &report.summary));
                            }
                        }
                    });
                });
            });
        for i in items {
            ui.horizontal(|ui| {
                ui.colored_label(flow::tint(i.phase), flow::label(i.phase));
                let title = safe(
                    ui,
                    &format!(
                        "{} · {}  {}",
                        i.event.external_id, i.event.revision, i.event.title
                    ),
                );
                if ui
                    .add(Button::selectable(item.id == i.id, title).truncate())
                    .clicked()
                {
                    self.item = Some(i.id);
                }
            });
        }
        action
    }
}

enum Edit {
    None,
    Cancel,
    Save,
}

fn provider(ui: &mut Ui, value: &mut AgentProvider) {
    ui.selectable_value(value, AgentProvider::Claude, "Claude");
    ui.selectable_value(value, AgentProvider::Codex, "Codex");
}

fn editor(
    ui: &mut Ui,
    r: &mut Rule,
    board: &Board,
    m: &MachineView,
    project: &str,
    motion: bool,
) -> Edit {
    let mut result = Edit::None;
    ui.horizontal_wrapped(|ui| {
        ui.strong("Workflow preview");
        ui.weak("Simulation only · no agents started");
    });
    flow::draw(ui, r, flow::View::Preview, motion);
    ui.horizontal_wrapped(|ui| {
        ui.strong("01   Watch");
        privacy::edit(ui, &mut r.name, |v| {
            TextEdit::singleline(v)
                .hint_text("Source name")
                .desired_width(185.)
        });
        ui.checkbox(&mut r.enabled, "Enabled");
        ui.label("Every");
        ui.add(
            DragValue::new(&mut r.minutes)
                .range(1..=525600)
                .suffix(" min"),
        );
    });
    ui.horizontal_wrapped(|ui| {
        let worker = |s: &vilicus_client::SessionInfo| {
            format!(
                "{} · {}",
                privacy::text(ui.ctx(), s.task.as_deref().unwrap_or(&s.title)),
                &s.id.to_string()[..8]
            )
        };
        let workers = m
            .sessions
            .iter()
            .filter(|s| {
                s.project
                    .as_deref()
                    .is_some_and(|p| key_of(p) == key_of(project))
                    && board.watcher_available(r.id, s.id)
                    && s.status == SessionStatus::Running
                    && s.managed().is_some_and(|a| {
                        a.role == ClaudeRole::Worker && a.state != ClaudeState::Ended
                    })
            })
            .map(|s| (s.id, worker(s)))
            .collect::<Vec<_>>();
        let current = r
            .session
            .map(|id| {
                workers
                    .iter()
                    .find(|w| w.0 == id)
                    .map(|w| w.1.clone())
                    .unwrap_or("Unavailable worker".into())
            })
            .unwrap_or("Dedicated watcher".into());
        ComboBox::from_id_salt("watcher")
            .selected_text(current)
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut r.session, None, "Dedicated watcher");
                for (id, name) in workers {
                    ui.selectable_value(&mut r.session, Some(id), name);
                }
            });
        if r.session.is_none() {
            provider(ui, &mut r.provider);
        }
    });
    privacy::edit(ui, &mut r.instruction, |v| {
        TextEdit::multiline(v)
            .desired_width(f32::INFINITY)
            .desired_rows(2)
            .hint_text("Which tools, account and records should the agent check?")
    });
    ui.separator();
    ui.horizontal_wrapped(|ui| {
        ui.strong("02   Match");
        privacy::edit(ui, &mut r.kind, |v| {
            TextEdit::singleline(v)
                .desired_width(138.)
                .hint_text("Event type")
        });
        privacy::edit(ui, &mut r.filter_key, |v| {
            TextEdit::singleline(v)
                .desired_width(138.)
                .hint_text("Optional attribute")
        });
        ui.label("=");
        privacy::edit(ui, &mut r.filter_value, |v| {
            TextEdit::singleline(v)
                .desired_width(135.)
                .hint_text("Exact value")
        });
    });
    ui.weak("One work item per external ID and revision. New revisions replace waiting ones.");
    ui.separator();
    ui.horizontal_wrapped(|ui| {
        ui.strong("03   Respond");
        if r.steps.is_empty() {
            ui.label("Notify only · post matches to the feed");
        }
        if ui
            .add_enabled(r.steps.len() < MAX_STEPS, Button::new("+ Stage"))
            .clicked()
        {
            r.steps.push(step("", "", r.provider));
        }
    });
    let mut remove = None;
    for (n, s) in r.steps.iter_mut().enumerate() {
        ui.push_id(n, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.colored_label(LILAC, format!("{}", n + 1));
                privacy::edit(ui, &mut s.name, |v| {
                    TextEdit::singleline(v)
                        .desired_width(128.)
                        .hint_text("Stage name")
                });
                provider(ui, &mut s.provider);
                ui.checkbox(&mut s.approval, "Require approval");
                if ui.small_button("Remove").clicked() {
                    remove = Some(n);
                }
            });
            privacy::edit(ui, &mut s.goal, |v| {
                TextEdit::multiline(v)
                    .desired_width(f32::INFINITY)
                    .desired_rows(2)
                    .hint_text("Outcome, boundaries and evidence to hand off")
            });
        });
    }
    if let Some(n) = remove {
        r.steps.remove(n);
    }
    ui.weak("Approval controls stage starts. Agents retain access to their configured tools. Use read-only credentials for watchers.");
    ui.horizontal_wrapped(|ui| {
        let valid = r.validate();
        if ui
            .add_enabled_ui(valid.is_ok(), |ui| accent(ui, "Save rule"))
            .inner
            .clicked()
        {
            result = Edit::Save;
        }
        if ui.button("Cancel").clicked() {
            result = Edit::Cancel;
        }
        if let Err(why) = valid {
            ui.colored_label(color(theme::WARNING), why);
        }
    });
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presets_preview_in_both_orientations_with_optional_motion() {
        for idx in 0..3 {
            let rule = template(idx);
            rule.validate().unwrap();
            assert!(rule.steps.iter().all(|step| step.approval));
            for (width, motion) in [(780., true), (250., false)] {
                let ctx = egui::Context::default();
                let mut height = 0.;
                let raw = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(width, 500.),
                    )),
                    time: Some(3.2),
                    ..Default::default()
                };
                let out = ctx.run_ui(raw, |ui| {
                    flow::draw(ui, &rule, flow::View::Preview, motion);
                    height = ui.min_rect().height();
                });
                assert!(!out.shapes.is_empty());
                out.drop_without_applying_deltas();
                assert_eq!(height > 150., width < 300.);
            }
        }
    }
}
