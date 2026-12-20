//! The header above the terminal: machine › session, size and status, buttons for keys that
//! are awkward to type, and Close.

use eframe::egui::{self, Align, Button, Color32, Label, Layout, RichText, vec2};
use vilicus_client::{ClaudeInfo, SessionInfo, SessionStatus, Uuid};

use crate::theme::{self, color};

pub enum HeaderAction {
    /// Bytes for the session, from one of the key buttons.
    Send(Vec<u8>),
    /// Close was pressed (the app asks for confirmation).
    Close,
    /// Drop was pressed on this queued message of the shown session.
    Drop(Uuid),
}

/// Red for Close and the confirmation's Stop.
pub const DANGER: Color32 = Color32::from_rgb(240, 100, 100);

/// The status shown next to the size: "running", "exited (code)" or "offline".
pub fn status(info: &SessionInfo, offline: bool) -> String {
    match info.status {
        _ if offline => "offline".to_owned(),
        SessionStatus::Running if let Some(agent) = info.managed() => {
            if agent.stuck {
                return "stuck at start".into();
            }
            match agent.state {
                vilicus_client::ClaudeState::Idle => match agent.delivery.as_ref().map(|d| d.phase)
                {
                    Some(vilicus_protocol::DeliveryPhase::AwaitingManualSubmit) => {
                        "review draft in terminal"
                    }
                    Some(vilicus_protocol::DeliveryPhase::PasteRequested) => "staging prompt",
                    Some(vilicus_protocol::DeliveryPhase::EnterRequested) => {
                        "awaiting submit confirmation"
                    }
                    _ => "idle",
                },
                vilicus_client::ClaudeState::Starting => "starting",
                vilicus_client::ClaudeState::Working => "working",
                vilicus_client::ClaudeState::Waiting => "waiting for you",
                vilicus_client::ClaudeState::Ended => "agent ended",
                vilicus_client::ClaudeState::Unknown => "running",
            }
            .into()
        }
        SessionStatus::Running => "running".to_owned(),
        SessionStatus::Exited { code } => format!("exited ({code})"),
    }
}

/// The rows of a session's queued messages: (message id, "<from tag> <preview>").
pub fn queued_rows(ctx: &egui::Context, info: &ClaudeInfo) -> Vec<(Uuid, String)> {
    info.queued
        .iter()
        .map(|q| {
            let tag = match &q.from {
                vilicus_client::MessageFrom::Controller { .. } if crate::privacy::hidden(ctx) => {
                    "[Controller] ".to_owned()
                }
                from => crate::privacy::text(ctx, &from.tag()).into_owned(),
            };
            (
                q.id,
                format!("{tag}{}", crate::privacy::text(ctx, &q.preview)),
            )
        })
        .collect()
}

/// The side margin of the header's panel; the stripe starts at the panel's edge.
pub const MARGIN: i8 = 18;
/// Width of the project colour stripe.
const STRIPE_WIDTH: f32 = 4.0;

/// "Acme › Login bug › fix" for a project session (`project` = its name and task), else
/// "Remote PC › fix".
pub fn header_title(
    ctx: &egui::Context,
    project: Option<(&str, &str)>,
    machine: &str,
    session: &str,
) -> String {
    let session = crate::privacy::text(ctx, session);
    let (parent, task) = match project {
        Some((name, task)) => (
            if crate::privacy::hidden(ctx) {
                ""
            } else {
                name
            },
            crate::privacy::text(ctx, task),
        ),
        None => (machine, "".into()),
    };
    [parent, &task, &session]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" › ")
}

/// `title` comes from `header_title`. Without `info`, shows only the title. The key buttons
/// work only while the session runs and its machine is connected.
/// `stripe` (a project's colour) is painted as a bar on the panel's left edge; `machine` follows
/// the size and status.
pub fn show(
    ui: &mut egui::Ui,
    title: &str,
    info: Option<&SessionInfo>,
    offline: bool,
    stripe: Option<Color32>,
    machine: &str,
) -> Option<HeaderAction> {
    if let Some(stripe) = stripe {
        let rect = ui.max_rect();
        let bar = egui::Rect::from_min_size(
            egui::pos2(rect.left() - f32::from(MARGIN), rect.top()),
            vec2(STRIPE_WIDTH, rect.height()),
        );
        ui.painter().rect_filled(bar, 0.0, stripe);
    }
    let mut action = None;
    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
        if let Some(info) = info {
            let running = info.status == SessionStatus::Running;
            let close = ui.add(button("Close", DANGER)).on_hover_text(if offline {
                "Remove this session here and stop it when this window reconnects"
            } else {
                "Stop the session and remove it"
            });
            if close.clicked() {
                action = Some(HeaderAction::Close);
            }
            // Right to left: shown as Esc, Ctrl+C, Shift+Tab.
            let keys: [(&str, &[u8]); 3] = [
                ("Shift+Tab", b"\x1b[Z"),
                ("Ctrl+C", &[0x03]),
                ("Esc", &[0x1b]),
            ];
            for (label, bytes) in keys {
                let enabled = running && !offline;
                if ui
                    .add_enabled(enabled, button(label, color(theme::TEXT)))
                    .clicked()
                {
                    action = Some(HeaderAction::Send(bytes.to_vec()));
                }
            }
            ui.add_space(12.0);
            ui.label(
                RichText::new(format!(
                    "{}×{} · {} · {machine}",
                    info.cols,
                    info.rows,
                    status(info, offline)
                ))
                .size(12.5)
                .color(color(theme::TEXT_DIM)),
            );
            ui.add_space(12.0);
            if let Some(claude) = info.managed().filter(|c| !c.queued.is_empty()) {
                if let Some(message) = queued_menu(ui, claude, offline) {
                    action = Some(HeaderAction::Drop(message));
                }
                ui.add_space(12.0);
            }
        }
        // The rest of the row, left to right, cut short when the window is narrow.
        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
            ui.add(Label::new(RichText::new(title).size(15.0).strong()).truncate());
        });
    });
    action
}

/// "<n> queued ▾": opens a list of the queued messages, each with Drop; the header keeps its
/// height whatever the queue. The message whose Drop was pressed.
fn queued_menu(ui: &mut egui::Ui, claude: &ClaudeInfo, offline: bool) -> Option<Uuid> {
    let mut dropped = None;
    let title = RichText::new(format!("{} queued ▾", claude.queued.len()))
        .size(12.5)
        .color(color(theme::TEXT_DIM));
    ui.menu_button(title, |ui| {
        for (message, text) in queued_rows(ui.ctx(), claude) {
            ui.horizontal(|ui| {
                let drop = ui
                    .add_enabled(!offline, button("Drop", color(theme::TEXT)))
                    .on_hover_text("Take this message out of the queue");
                if drop.clicked() {
                    dropped = Some(message);
                    ui.close();
                }
                ui.add(Label::new(RichText::new(text).size(12.5)).truncate());
            });
        }
    });
    dropped
}

fn button(label: &str, text: Color32) -> Button<'static> {
    Button::new(RichText::new(label).size(13.0).color(text))
        .fill(color(theme::ITEM_SELECTED))
        .corner_radius(6.0)
        .min_size(vec2(0.0, 28.0))
}

#[cfg(test)]
mod tests {
    use vilicus_client::{ClaudeInfo, ClaudeRole, ClaudeState, MessageFrom, QueuedInfo, Uuid};

    use super::*;

    fn info(status: SessionStatus) -> SessionInfo {
        SessionInfo {
            busy: None,
            id: Uuid::nil(),
            command: "claude".into(),
            cwd: String::new(),
            title: String::new(),
            started_at: 0,
            status,
            cols: 120,
            rows: 40,
            project: None,
            task: None,
            codex: None,
            claude: None,
        }
    }

    #[test]
    fn status_text() {
        assert_eq!(status(&info(SessionStatus::Running), false), "running");
        assert_eq!(
            status(&info(SessionStatus::Exited { code: 1 }), false),
            "exited (1)"
        );
        assert_eq!(status(&info(SessionStatus::Running), true), "offline");
    }

    fn queued(n: u128, from: MessageFrom, preview: &str) -> QueuedInfo {
        QueuedInfo {
            id: Uuid::from_u128(n),
            from,
            preview: preview.into(),
        }
    }

    #[test]
    fn queued_messages_show_with_drop() {
        let mut claude = ClaudeInfo {
            parent: None,
            role: ClaudeRole::Worker,
            state: ClaudeState::Working,
            stuck: false,
            changed_at: 0,
            turns: 0,
            last_reply: None,
            carry_ons: 0,
            delivery: None,
            queued: vec![
                queued(1, MessageFrom::Vilicus, "run the tests"),
                queued(
                    2,
                    MessageFrom::Controller {
                        project: "Acme".into(),
                    },
                    "fix the login",
                ),
            ],
            waiting: None,
        };
        assert_eq!(
            queued_rows(&egui::Context::default(), &claude),
            [
                (Uuid::from_u128(1), "[Vilicus] run the tests".to_owned()),
                (
                    Uuid::from_u128(2),
                    "[Acme controller] fix the login".to_owned()
                ),
            ]
        );
        // The user's own text has no tag.
        claude.queued = vec![queued(3, MessageFrom::You { about: None }, "hello")];
        assert_eq!(
            queued_rows(&egui::Context::default(), &claude),
            [(Uuid::from_u128(3), "hello".to_owned())]
        );
        claude.queued = vec![
            queued(1, MessageFrom::Vilicus, "run the tests"),
            queued(2, MessageFrom::Root, "second"),
        ];

        let mut session = info(SessionStatus::Running);
        session.claude = Some(claude);
        let mut plain = session.clone();
        plain.claude.as_mut().unwrap().queued.clear();
        let ctx = egui::Context::default();
        // Returns the action, the shapes and the height the header used.
        let run = |ctx: &egui::Context, session: &SessionInfo, events: Vec<egui::Event>| {
            let (mut action, mut used) = (None, 0.0);
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    vec2(900.0, 400.0),
                )),
                events,
                ..Default::default()
            };
            let mut out = ctx.run_ui(raw, |ui| {
                action = show(ui, "title", Some(session), false, None, "Studio");
                used = ui.min_rect().height();
            });
            let shapes = std::mem::take(&mut out.shapes);
            out.drop_without_applying_deltas();
            (action, shapes, used)
        };
        let click = |ctx: &egui::Context, session: &SessionInfo, at: egui::Pos2| {
            let button = |pressed| egui::Event::PointerButton {
                pos: at,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            let (mut dropped, mut shapes) = (None, Vec::new());
            for events in [
                vec![egui::Event::PointerMoved(at)],
                vec![button(true)],
                vec![button(false)],
                vec![],
                vec![],
            ] {
                let (a, s, _) = run(ctx, session, events);
                dropped = dropped.or(a);
                shapes = s;
            }
            (dropped, shapes)
        };
        // The header is as tall with two queued messages as with none.
        let (_, _, with_queue) = run(&ctx, &session, vec![]);
        let (_, _, without) = run(&egui::Context::default(), &plain, vec![]);
        assert_eq!(with_queue, without);

        // Closed: only "2 queued ▾". No control without a queue.
        let (_, shapes, _) = run(&ctx, &session, vec![]);
        let control = text_rect(&shapes, "2 queued ▾").expect("the queued control");
        assert!(text_rect(&shapes, "[Vilicus] run the tests").is_none());
        let (_, shapes, _) = run(&egui::Context::default(), &plain, vec![]);
        assert!(text_rects(&shapes, "0 queued ▾").is_empty());

        // Opened: both rows, one Drop each; the second's gives its id.
        let (none, shapes) = click(&ctx, &session, control.center());
        assert!(none.is_none());
        assert!(text_rect(&shapes, "[Vilicus] run the tests").is_some());
        assert!(text_rect(&shapes, "[Root controller] second").is_some());
        let drops = text_rects(&shapes, "Drop");
        assert_eq!(drops.len(), 2, "one Drop per queued message");
        let (dropped, _) = click(&ctx, &session, drops[1].center());
        match dropped {
            Some(HeaderAction::Drop(id)) => assert_eq!(id, Uuid::from_u128(2)),
            _ => panic!("Drop of the second message was not asked"),
        }
    }

    fn text_rects(shapes: &[egui::epaint::ClippedShape], text: &str) -> Vec<egui::Rect> {
        fn walk(shape: &egui::Shape, text: &str, out: &mut Vec<egui::Rect>) {
            match shape {
                egui::Shape::Text(t) if t.galley.job.text == text => {
                    out.push(t.visual_bounding_rect())
                }
                egui::Shape::Vec(v) => v.iter().for_each(|s| walk(s, text, out)),
                _ => {}
            }
        }
        let mut out = Vec::new();
        shapes.iter().for_each(|c| walk(&c.shape, text, &mut out));
        out
    }

    fn text_rect(shapes: &[egui::epaint::ClippedShape], text: &str) -> Option<egui::Rect> {
        text_rects(shapes, text).into_iter().next()
    }

    #[test]
    fn header_titles() {
        assert_eq!(
            header_title(
                &egui::Context::default(),
                Some(("Acme", "Login bug")),
                "Remote PC",
                "fix"
            ),
            "Acme › Login bug › fix"
        );
        assert_eq!(
            header_title(&egui::Context::default(), None, "Remote PC", "fix"),
            "Remote PC › fix"
        );
    }
}
