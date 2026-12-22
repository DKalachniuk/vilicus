//! The feed pane: what the machines' controllers and Vilicus itself posted, with the entries that
//! wait for the user first. Draws copies; what the user asks for comes back as a [`FeedAction`].

use std::collections::{HashMap, HashSet};

use eframe::egui::{
    Align, Button, Frame, Key, Layout, Margin, RichText, ScrollArea, Sense, TextEdit, Ui, vec2,
};
use vilicus_client::{FeedAuthor, FeedEntry, FeedKind, NeedsYouState, Outcome, RequestId, Uuid};

use crate::theme::{self, Rgb, color};

/// Entries older than this are not shown: the background parts drop them after 30 days without
/// announcing it.
pub const KEEP_MS: u64 = 30 * 24 * 3_600_000;
/// The most rows under EARLIER.
const EARLIER_MAX: usize = 200;
const DAY_MS: i64 = 24 * 3_600_000;

/// What the pane keeps between frames.
#[derive(Default)]
pub struct FeedView {
    /// The project chip chosen (`None`: All).
    pub filter: Option<String>,
    /// The unsent reply text per open entry.
    replies: HashMap<Uuid, String>,
    /// The summary shown in full.
    open: Option<Uuid>,
    /// Local time minus UTC, in ms (`local_offset_ms`), for the time of day and the day's
    /// start. 0 shows UTC.
    pub offset_ms: i64,
    /// Replies sent and not answered yet: Send waits, the text stays.
    sending: HashSet<Uuid>,
    /// The requests of those replies: (machine, request, entry).
    pending: Vec<(usize, RequestId, Uuid)>,
    /// Why a reply failed, shown under its field.
    errors: HashMap<Uuid, String>,
}

impl FeedView {
    /// The app sent a `Reply` for entry `id` to `machine` as `request`.
    pub fn track(&mut self, machine: usize, request: RequestId, id: Uuid) {
        self.pending.push((machine, request, id));
    }

    /// The client is gone, and with it the answers to the replies sent: they can be sent again.
    pub fn client_reset(&mut self) {
        self.pending.clear();
        self.sending.clear();
    }

    /// Takes machine `m`'s answers to the replies out of its `outcomes`: `Done` clears the
    /// text; a failure keeps it and shows the message under the field.
    pub fn take_answers(&mut self, m: usize, outcomes: &mut HashMap<RequestId, Outcome>) {
        let mut i = 0;
        while i < self.pending.len() {
            let (machine, request, id) = self.pending[i];
            let outcome = if machine == m {
                outcomes.remove(&request)
            } else {
                None
            };
            let Some(outcome) = outcome else {
                i += 1;
                continue;
            };
            self.pending.remove(i);
            self.sending.remove(&id);
            match outcome {
                Outcome::Failed(message) => {
                    self.errors.insert(id, message);
                }
                _ => {
                    self.replies.remove(&id);
                    self.errors.remove(&id);
                }
            }
        }
    }
}

/// Whether `url` starts with `http://` or `https://` (any case).
fn is_web_link(url: &str) -> bool {
    let starts = |p: &str| {
        url.get(..p.len())
            .is_some_and(|s| s.eq_ignore_ascii_case(p))
    };
    starts("http://") || starts("https://")
}

/// What the user asked for in the pane.
#[derive(Debug, PartialEq)]
pub enum FeedAction {
    /// Answer the open entry `id` held by machine `machine` (an index of the client). `session`
    /// is the (machine id, session id) the entry is about: the app also resets that session's
    /// carry-on run.
    Reply {
        machine: usize,
        id: Uuid,
        text: String,
        session: Option<(Uuid, Uuid)>,
    },
    Dismiss {
        machine: usize,
        id: Uuid,
    },
    /// Show the session `id` of the machine whose network id is `machine`.
    OpenSession {
        machine: Uuid,
        id: Uuid,
    },
    Copy(String),
    /// Pause (`true`) or resume the network's controllers, through machine `machine` (this
    /// computer's, 0).
    SetPaused {
        machine: usize,
        paused: bool,
    },
}

/// One entry with the machine that holds it.
struct Row<'a> {
    machine: usize,
    name: &'a str,
    e: &'a FeedEntry,
}

fn is_open(e: &FeedEntry) -> bool {
    e.needs_you == Some(NeedsYouState::Open)
}

/// The pane. `feeds` are `(machine index, machine name, entries)`; `colors` maps a project's
/// name to its colour; `now_ms` is unix milliseconds. `pause` is whether the controllers are
/// paused as machine 0 says, `None` when machine 0 can't pause them (no Pause button, no bar).
/// At most one action per frame.
pub fn show(
    ui: &mut Ui,
    view: &mut FeedView,
    feeds: &[(usize, String, &[FeedEntry])],
    colors: &HashMap<String, Rgb>,
    now_ms: u64,
    pause: Option<bool>,
) -> Option<FeedAction> {
    // Each id once; when copies collide (a machine listed twice), a closed one wins over an
    // open one.
    let mut at: HashMap<Uuid, usize> = HashMap::new();
    let mut rows: Vec<Row> = Vec::new();
    for (machine, name, entries) in feeds {
        for e in entries.iter() {
            if e.at.saturating_add(KEEP_MS) < now_ms {
                continue;
            }
            let row = Row {
                machine: *machine,
                name,
                e,
            };
            match at.get(&e.id) {
                Some(&i) => {
                    if is_open(rows[i].e) && !is_open(e) {
                        rows[i] = row;
                    }
                }
                None => {
                    at.insert(e.id, rows.len());
                    rows.push(row);
                }
            }
        }
    }
    rows.sort_by(|a, b| b.e.at.cmp(&a.e.at).then(a.e.id.cmp(&b.e.id)));
    // A reply or an opened summary outlives only its entry. No entry is listed while a new client
    // connects, so typed text goes only once its entry is closed.
    let open_ids: HashSet<Uuid> = rows
        .iter()
        .filter(|r| is_open(r.e))
        .map(|r| r.e.id)
        .collect();
    view.replies
        .retain(|id, _| open_ids.contains(id) || !at.contains_key(id));
    view.errors.retain(|id, _| open_ids.contains(id));
    view.sending.retain(|id| open_ids.contains(id));
    if view
        .open
        .is_some_and(|id| !rows.iter().any(|r| r.e.id == id))
    {
        view.open = None;
    }
    let mut projects: Vec<&str> = rows.iter().filter_map(|r| r.e.project.as_deref()).collect();
    projects.sort_unstable();
    projects.dedup();
    if view
        .filter
        .as_ref()
        .is_some_and(|f| !projects.contains(&f.as_str()))
    {
        view.filter = None;
    }
    if let Some(f) = &view.filter {
        rows.retain(|r| r.e.project.as_deref() == Some(f.as_str()));
    }

    let needs: Vec<&Row> = rows.iter().filter(|r| is_open(r.e)).collect();
    // The latest summary per project.
    let mut summary_projects = HashSet::new();
    let summaries: Vec<&Row> = rows
        .iter()
        .filter(|r| {
            r.e.kind == FeedKind::Summary && summary_projects.insert(r.e.project.as_deref())
        })
        .collect();
    let shown_above: HashSet<Uuid> = needs.iter().chain(&summaries).map(|r| r.e.id).collect();
    let today = (now_ms as i64 + view.offset_ms).div_euclid(DAY_MS);
    let (today_rows, earlier): (Vec<&Row>, Vec<&Row>) = rows
        .iter()
        .filter(|r| !shown_above.contains(&r.e.id))
        .partition(|r| (r.e.at as i64 + view.offset_ms).div_euclid(DAY_MS) == today);

    let mut action = None;
    ScrollArea::vertical()
        .id_salt("feed")
        .auto_shrink([false; 2])
        .show(ui, |ui| {
            ui.add_space(8.0);
            if let Some(paused) = pause {
                ui.horizontal(|ui| {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let text = if paused {
                            "Resume controllers"
                        } else {
                            "Pause controllers"
                        };
                        let hint = if paused {
                            "Let the controllers work again"
                        } else {
                            "Stop every controller of the network from working until you resume"
                        };
                        if ui.button(text).on_hover_text(hint).clicked() {
                            action = Some(FeedAction::SetPaused {
                                machine: 0,
                                paused: !paused,
                            });
                        }
                    })
                });
                if paused {
                    ui.add_space(4.0);
                    Frame::new()
                        .fill(color(theme::ITEM_SELECTED))
                        .corner_radius(theme::CORNER_RADIUS)
                        .inner_margin(Margin::symmetric(10, 6))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.label(
                                RichText::new("Controllers are paused")
                                    .color(color(theme::WARNING)),
                            );
                        });
                }
                ui.add_space(6.0);
            }
            ui.horizontal_wrapped(|ui| {
                if ui.selectable_label(view.filter.is_none(), "All").clicked() {
                    view.filter = None;
                }
                let hide_names = crate::privacy::hidden(ui.ctx());
                for p in &projects {
                    let on = view.filter.as_deref() == Some(*p);
                    let label = if hide_names {
                        let rgb = colors.get(*p).copied().unwrap_or(theme::TEXT_DIM);
                        RichText::new("●").color(color(rgb))
                    } else {
                        RichText::new(*p)
                    };
                    if ui.selectable_label(on, label).clicked() {
                        view.filter = Some((*p).to_owned());
                    }
                }
            });
            if rows.is_empty() {
                ui.add_space(12.0);
                ui.label(RichText::new("Nothing in the feed").color(color(theme::TEXT_DIM)));
            }
            if !needs.is_empty() {
                section(ui, "NEEDS YOU");
                for r in &needs {
                    ui.push_id(r.e.id, |ui| {
                        entry_row(ui, r, colors, view.offset_ms, &mut action);
                        reply_line(ui, r, view, &mut action);
                    });
                    ui.add_space(6.0);
                }
            }
            if !summaries.is_empty() {
                section(ui, "SUMMARIES");
                for r in &summaries {
                    ui.push_id(r.e.id, |ui| summary_row(ui, r, view, colors, &mut action));
                }
            }
            if !today_rows.is_empty() {
                section(ui, "TODAY");
                for r in &today_rows {
                    ui.push_id(r.e.id, |ui| {
                        entry_row(ui, r, colors, view.offset_ms, &mut action);
                    });
                }
            }
            if !earlier.is_empty() {
                section(ui, "EARLIER");
                for r in earlier.iter().take(EARLIER_MAX) {
                    ui.push_id(r.e.id, |ui| {
                        entry_row(ui, r, colors, view.offset_ms, &mut action);
                    });
                }
            }
        });
    action
}

fn section(ui: &mut Ui, title: &str) {
    ui.add_space(14.0);
    ui.label(
        RichText::new(title)
            .size(12.0)
            .strong()
            .color(color(theme::TEXT_DIM)),
    );
    ui.add_space(4.0);
}

/// The project's colour dot and the time of day.
fn lead(ui: &mut Ui, r: &Row, colors: &HashMap<String, Rgb>, offset_ms: i64) {
    let rgb =
        r.e.project
            .as_ref()
            .and_then(|p| colors.get(p))
            .copied()
            .unwrap_or(theme::TEXT_DIM);
    let (dot, _) = ui.allocate_exact_size(vec2(10.0, 14.0), Sense::hover());
    ui.painter().circle_filled(dot.center(), 4.0, color(rgb));
    ui.label(RichText::new(clock(r.e.at, offset_ms)).color(color(theme::TEXT_DIM)));
}

/// `HH:MM` of unix milliseconds `at` at `offset_ms` from UTC.
fn clock(at: u64, offset_ms: i64) -> String {
    let in_day = (at as i64 + offset_ms).rem_euclid(DAY_MS);
    format!("{:02}:{:02}", in_day / 3_600_000, in_day / 60_000 % 60)
}

/// The task, the links and the session label of an entry.
fn tail(ui: &mut Ui, r: &Row, action: &mut Option<FeedAction>) {
    if let Some(task) = &r.e.task {
        ui.label(RichText::new(crate::privacy::text(ui.ctx(), task)).color(color(theme::TEXT_DIM)));
    }
    for url in &r.e.links {
        // Only web links open: an entry comes from another machine or from a controller's text,
        // and the system would open any other scheme (file:, ms-*:) as well.
        if is_web_link(url) {
            ui.scope(|ui| {
                ui.style_mut().url_in_tooltip = false;
                ui.hyperlink_to("↗", url)
                    .on_hover_text(crate::privacy::text(ui.ctx(), url));
            });
        } else {
            ui.label(
                RichText::new(crate::privacy::text(ui.ctx(), url)).color(color(theme::TEXT_DIM)),
            );
        }
    }
    if let Some(s) = &r.e.session {
        let hex = s.id.simple().to_string();
        let label = format!("{} · {}", r.name, &hex[..4]);
        if ui.link(label).on_hover_text("Show this session").clicked() {
            *action = Some(FeedAction::OpenSession {
                machine: s.machine,
                id: s.id,
            });
        }
    }
}

fn entry_row(
    ui: &mut Ui,
    r: &Row,
    colors: &HashMap<String, Rgb>,
    offset_ms: i64,
    action: &mut Option<FeedAction>,
) {
    ui.horizontal_wrapped(|ui| {
        lead(ui, r, colors, offset_ms);
        ui.label(crate::privacy::text(ui.ctx(), &r.e.text));
        tail(ui, r, action);
    });
}

/// The reply field of an open entry, with Send and Dismiss. Vilicus's own entries (a session
/// stuck or waiting on a question) have no field: a reply would reach no one (their helper
/// refuses it); they are answered in the session, which their label opens.
fn reply_line(ui: &mut Ui, r: &Row, view: &mut FeedView, action: &mut Option<FeedAction>) {
    if r.e.author == FeedAuthor::Vilicus {
        ui.horizontal(|ui| {
            ui.add_space(22.0);
            ui.label(RichText::new("Open the session to answer").color(color(theme::TEXT_DIM)));
            if ui.button("Dismiss").clicked() && action.is_none() {
                *action = Some(FeedAction::Dismiss {
                    machine: r.machine,
                    id: r.e.id,
                });
            }
        });
        return;
    }
    ui.horizontal(|ui| {
        ui.add_space(22.0);
        let width = (ui.available_width() - 150.0).max(80.0);
        let text = view.replies.entry(r.e.id).or_default();
        let edit = crate::privacy::edit(ui, text, |value| {
            TextEdit::singleline(value)
                .hint_text("Reply…")
                .desired_width(width)
        });
        let typed = text.trim().to_owned();
        // Enter in the field sends; the field keeps the keys, the session never sees them.
        let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
        let ready = !typed.is_empty() && !view.sending.contains(&r.e.id);
        let send = ui.add_enabled(ready, Button::new("Send")).clicked();
        if (send || (enter && ready)) && action.is_none() {
            view.errors.remove(&r.e.id);
            view.sending.insert(r.e.id);
            *action = Some(FeedAction::Reply {
                machine: r.machine,
                id: r.e.id,
                text: typed,
                session: r.e.session.map(|s| (s.machine, s.id)),
            });
        }
        if ui.button("Dismiss").clicked() && action.is_none() {
            *action = Some(FeedAction::Dismiss {
                machine: r.machine,
                id: r.e.id,
            });
        }
    });
    if let Some(error) = view.errors.get(&r.e.id) {
        ui.horizontal(|ui| {
            ui.add_space(22.0);
            ui.label(
                RichText::new(crate::privacy::text(ui.ctx(), error)).color(crate::sidebar::ERROR),
            );
        });
    }
}

fn summary_row(
    ui: &mut Ui,
    r: &Row,
    view: &mut FeedView,
    colors: &HashMap<String, Rgb>,
    action: &mut Option<FeedAction>,
) {
    let open = view.open == Some(r.e.id);
    ui.horizontal_wrapped(|ui| {
        lead(ui, r, colors, view.offset_ms);
        if ui.small_button("Copy").clicked() {
            *action = Some(FeedAction::Copy(r.e.text.clone()));
        }
        if ui
            .small_button(if open { "▾" } else { "▸" })
            .on_hover_text(if open { "Fold" } else { "Show the full text" })
            .clicked()
        {
            view.open = if open { None } else { Some(r.e.id) };
        }
        if !open {
            ui.label(crate::privacy::text(
                ui.ctx(),
                r.e.text.lines().next().unwrap_or(""),
            ));
        }
        tail(ui, r, action);
    });
    if open {
        ui.horizontal(|ui| {
            ui.add_space(22.0);
            ui.label(crate::privacy::text(ui.ctx(), &r.e.text));
        });
    }
}

/// Unix milliseconds now.
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// Local time minus UTC now, in milliseconds (0 where the system can't say).
#[cfg(windows)]
pub fn local_offset_ms() -> i64 {
    use windows_sys::Win32::Foundation::SYSTEMTIME;
    use windows_sys::Win32::System::SystemInformation::{GetLocalTime, GetSystemTime};
    fn ms(t: &SYSTEMTIME) -> i64 {
        days_from_civil(t.wYear.into(), t.wMonth.into(), t.wDay.into()) * DAY_MS
            + i64::from(t.wHour) * 3_600_000
            + i64::from(t.wMinute) * 60_000
            + i64::from(t.wSecond) * 1000
            + i64::from(t.wMilliseconds)
    }
    // SAFETY: both calls only write into the struct they are given.
    let (local, utc) = unsafe {
        let mut local: SYSTEMTIME = std::mem::zeroed();
        let mut utc: SYSTEMTIME = std::mem::zeroed();
        GetLocalTime(&mut local);
        GetSystemTime(&mut utc);
        (local, utc)
    };
    ms(&local) - ms(&utc)
}

#[cfg(unix)]
pub use vilicus_helper::clock::local_offset_ms;

/// Days from 1970-01-01 to the civil date (proleptic Gregorian).
#[cfg(windows)]
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::{self, Pos2, Rect, vec2};
    use vilicus_client::{FeedAuthor, FeedEntry, FeedKind, FeedSession, NeedsYouState};

    /// 2026-11-27 12:00 UTC.
    const NOW: u64 = 1_795_780_800_000;
    const HOUR: u64 = 3_600_000;
    const DAY: u64 = 24 * HOUR;

    /// An entry from the project's controller (the root's without a project).
    fn entry(n: u128, project: Option<&str>, kind: FeedKind, text: &str, at: u64) -> FeedEntry {
        FeedEntry {
            id: Uuid::from_u128(n),
            at,
            project: project.map(str::to_owned),
            author: match project {
                Some(p) => FeedAuthor::Controller {
                    project: p.to_owned(),
                },
                None => FeedAuthor::Root,
            },
            needs_you: (kind == FeedKind::NeedsYou).then_some(NeedsYouState::Open),
            kind,
            text: text.into(),
            task: None,
            links: vec![],
            session: None,
        }
    }

    fn find_text(shapes: &[egui::epaint::ClippedShape], text: &str) -> Option<Rect> {
        fn walk(shape: &egui::Shape, text: &str) -> Option<Rect> {
            match shape {
                egui::Shape::Text(t) if t.galley.job.text == text => Some(t.visual_bounding_rect()),
                egui::Shape::Vec(v) => v.iter().find_map(|s| walk(s, text)),
                _ => None,
            }
        }
        shapes.iter().find_map(|c| walk(&c.shape, text))
    }

    /// Frames of the pane with `events`; the actions returned and the last frame's shapes.
    fn frames(
        ctx: &egui::Context,
        view: &mut FeedView,
        feeds: &[(usize, String, &[FeedEntry])],
        events: Vec<Vec<egui::Event>>,
    ) -> (Vec<FeedAction>, Vec<egui::epaint::ClippedShape>) {
        frames_paused(ctx, view, feeds, None, events)
    }

    /// `frames` with `pause` as Pause's state (`None`: machine 0 has no controllers).
    fn frames_paused(
        ctx: &egui::Context,
        view: &mut FeedView,
        feeds: &[(usize, String, &[FeedEntry])],
        pause: Option<bool>,
        events: Vec<Vec<egui::Event>>,
    ) -> (Vec<FeedAction>, Vec<egui::epaint::ClippedShape>) {
        let colors = HashMap::from([("Acme".to_owned(), [200, 80, 80])]);
        let (mut actions, mut shapes) = (Vec::new(), Vec::new());
        for events in events {
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(800.0, 1000.0))),
                events,
                ..Default::default()
            };
            let mut out = ctx.run_ui(raw, |ui| {
                actions.extend(show(ui, view, feeds, &colors, NOW, pause));
            });
            shapes = std::mem::take(&mut out.shapes);
            out.drop_without_applying_deltas();
        }
        (actions, shapes)
    }

    #[test]
    fn pause_asks_machine_0() {
        let ctx = egui::Context::default();
        let feeds: [(usize, String, &[FeedEntry]); 1] = [(0, "Studio".to_owned(), &[])];
        let mut view = FeedView::default();
        // Not offered where machine 0 has no controllers.
        let (_, shapes) = frames_paused(&ctx, &mut view, &feeds, None, vec![vec![], vec![]]);
        assert!(find_text(&shapes, "Pause controllers").is_none());
        assert!(find_text(&shapes, "Resume controllers").is_none());
        let (_, shapes) = frames_paused(&ctx, &mut view, &feeds, Some(false), vec![vec![], vec![]]);
        assert!(find_text(&shapes, "Resume controllers").is_none());
        let pause = find_text(&shapes, "Pause controllers").expect("Pause is drawn");
        let (actions, _) = frames_paused(
            &ctx,
            &mut view,
            &feeds,
            Some(false),
            click_at(pause.center()),
        );
        assert_eq!(
            actions,
            [FeedAction::SetPaused {
                machine: 0,
                paused: true
            }]
        );
        // Paused, the same place says Resume.
        let (_, shapes) = frames_paused(&ctx, &mut view, &feeds, Some(true), vec![vec![], vec![]]);
        assert!(find_text(&shapes, "Pause controllers").is_none());
        let resume = find_text(&shapes, "Resume controllers").expect("Resume is drawn");
        let (actions, _) = frames_paused(
            &ctx,
            &mut view,
            &feeds,
            Some(true),
            click_at(resume.center()),
        );
        assert_eq!(
            actions,
            [FeedAction::SetPaused {
                machine: 0,
                paused: false
            }]
        );
    }

    #[test]
    fn the_paused_bar_shows() {
        let ctx = egui::Context::default();
        let feeds: [(usize, String, &[FeedEntry]); 1] = [(0, "Studio".to_owned(), &[])];
        let mut view = FeedView::default();
        let (_, shapes) = frames_paused(&ctx, &mut view, &feeds, Some(false), vec![vec![], vec![]]);
        assert!(find_text(&shapes, "Controllers are paused").is_none());
        let (_, shapes) = frames_paused(&ctx, &mut view, &feeds, Some(true), vec![vec![], vec![]]);
        assert!(find_text(&shapes, "Controllers are paused").is_some());
        let (_, shapes) = frames_paused(&ctx, &mut view, &feeds, None, vec![vec![], vec![]]);
        assert!(find_text(&shapes, "Controllers are paused").is_none());
    }

    fn click_at(at: Pos2) -> Vec<Vec<egui::Event>> {
        let button = |pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        vec![
            vec![egui::Event::PointerMoved(at)],
            vec![button(true)],
            vec![button(false)],
            vec![],
        ]
    }

    /// A pane with one open question on machine 1, typed `yes` into its reply field; the shapes
    /// after, ready for a click on Send.
    fn typed_yes(
        ctx: &egui::Context,
        view: &mut FeedView,
        feeds: &[(usize, String, &[FeedEntry])],
    ) -> Vec<egui::epaint::ClippedShape> {
        let (_, shapes) = frames(ctx, view, feeds, vec![vec![]]);
        let field = find_text(&shapes, "Reply…").expect("the reply field's hint");
        let mut typing = click_at(field.center());
        typing.push(vec![egui::Event::Text("yes".into())]);
        typing.push(vec![]);
        frames(ctx, view, feeds, typing).1
    }

    fn click_text(
        ctx: &egui::Context,
        view: &mut FeedView,
        feeds: &[(usize, String, &[FeedEntry])],
        text: &str,
    ) -> Vec<FeedAction> {
        let (_, shapes) = frames(ctx, view, feeds, vec![vec![], vec![]]);
        let at = find_text(&shapes, text).unwrap_or_else(|| panic!("{text} is drawn"));
        frames(ctx, view, feeds, click_at(at.center())).0
    }

    #[test]
    fn needs_you_comes_first_then_summaries_then_today() {
        let ctx = egui::Context::default();
        let entries = vec![
            entry(
                1,
                Some("Acme"),
                FeedKind::Summary,
                "Standup summary",
                NOW - 2 * HOUR,
            ),
            entry(
                2,
                Some("Acme"),
                FeedKind::NeedsYou,
                "Deploy to prod?",
                NOW - HOUR,
            ),
            entry(
                3,
                Some("Acme"),
                FeedKind::Done,
                "Tests passed",
                NOW - HOUR / 2,
            ),
            entry(4, Some("Acme"), FeedKind::Done, "Old news", NOW - 2 * DAY),
        ];
        let feeds = [(0, "Studio".to_owned(), entries.as_slice())];
        let mut view = FeedView::default();
        let (_, shapes) = frames(&ctx, &mut view, &feeds, vec![vec![], vec![]]);
        let y = |t: &str| {
            find_text(&shapes, t)
                .unwrap_or_else(|| panic!("{t} is drawn"))
                .min
                .y
        };
        assert!(y("NEEDS YOU") < y("Deploy to prod?"));
        assert!(y("Deploy to prod?") < y("SUMMARIES"));
        assert!(y("SUMMARIES") < y("Standup summary"));
        assert!(y("Standup summary") < y("TODAY"));
        assert!(y("TODAY") < y("Tests passed"));
        assert!(y("Tests passed") < y("EARLIER"));
        assert!(y("EARLIER") < y("Old news"));
        // The time of day, in the view's own offset (UTC here).
        assert!(find_text(&shapes, "11:00").is_some());
    }

    #[test]
    fn chips_filter_by_project() {
        let ctx = egui::Context::default();
        let entries = vec![
            entry(1, Some("Acme"), FeedKind::Done, "acme thing", NOW - HOUR),
            entry(2, Some("Beta"), FeedKind::Done, "beta thing", NOW - HOUR),
        ];
        let feeds = [(0, "Studio".to_owned(), entries.as_slice())];
        let mut view = FeedView::default();
        let (_, shapes) = frames(&ctx, &mut view, &feeds, vec![vec![], vec![]]);
        assert!(find_text(&shapes, "All").is_some());
        assert!(find_text(&shapes, "acme thing").is_some());
        assert!(find_text(&shapes, "beta thing").is_some());
        let beta = find_text(&shapes, "Beta").expect("a chip for Beta");
        let (_, shapes) = frames(&ctx, &mut view, &feeds, click_at(beta.center()));
        assert_eq!(view.filter.as_deref(), Some("Beta"));
        assert!(find_text(&shapes, "acme thing").is_none());
        assert!(find_text(&shapes, "beta thing").is_some());
        let all = find_text(&shapes, "All").expect("the All chip");
        let (_, shapes) = frames(&ctx, &mut view, &feeds, click_at(all.center()));
        assert_eq!(view.filter, None);
        assert!(find_text(&shapes, "acme thing").is_some());

        crate::privacy::sync(&ctx, true, ["Acme", "Beta"].into_iter());
        let (_, shapes) = frames(&ctx, &mut view, &feeds, vec![vec![]]);
        assert!(find_text(&shapes, "Beta").is_none());
        assert!(find_text(&shapes, "Project 1").is_none());
        let acme = find_text(&shapes, "●").unwrap();
        let (_, shapes) = frames(&ctx, &mut view, &feeds, click_at(acme.center()));
        assert_eq!(view.filter.as_deref(), Some("Acme"));
        assert!(find_text(&shapes, "thing").is_some());
    }

    #[test]
    fn a_pasted_project_name_is_masked_in_the_same_frame() {
        let ctx = egui::Context::default();
        crate::privacy::sync(&ctx, true, ["Acme"].into_iter());
        let entries = [entry(7, Some("Acme"), FeedKind::NeedsYou, "Deploy?", NOW)];
        let feeds = [(0, "Studio".to_owned(), entries.as_slice())];
        let mut view = FeedView::default();
        typed_yes(&ctx, &mut view, &feeds);
        let (_, shapes) = frames(
            &ctx,
            &mut view,
            &feeds,
            vec![vec![egui::Event::Paste(" Acme".into())]],
        );
        assert_eq!(view.replies[&entries[0].id], "yes Acme");
        assert!(find_text(&shapes, "yes Acme").is_none());
        let masked = egui::epaint::text::PASSWORD_REPLACEMENT_CHAR
            .to_string()
            .repeat(8);
        assert!(find_text(&shapes, &masked).is_some());
    }

    #[test]
    fn a_new_client_keeps_the_reply_text_and_lets_it_be_sent_again() {
        let ctx = egui::Context::default();
        let entries = [entry(7, Some("Acme"), FeedKind::NeedsYou, "Deploy?", NOW)];
        let feeds = [(0, "Studio".to_owned(), entries.as_slice())];
        let mut view = FeedView::default();
        typed_yes(&ctx, &mut view, &feeds);
        assert_eq!(click_text(&ctx, &mut view, &feeds, "Send").len(), 1);
        view.track(0, 5, entries[0].id);

        view.client_reset();
        // Request 5 of the new client is something else: its answer is not this reply's.
        let mut outcomes = HashMap::from([(5, Outcome::Done)]);
        view.take_answers(0, &mut outcomes);
        assert_eq!(outcomes.len(), 1);
        // Until the new client is connected no entry is listed.
        frames(&ctx, &mut view, &[], vec![vec![]]);
        let actions = click_text(&ctx, &mut view, &feeds, "Send");
        assert!(
            matches!(actions.as_slice(), [FeedAction::Reply { text, .. }] if text == "yes"),
            "{actions:?}"
        );
    }

    #[test]
    fn send_replies_to_the_machine_holding_the_entry() {
        let ctx = egui::Context::default();
        let none: Vec<FeedEntry> = vec![];
        let held = vec![entry(
            7,
            Some("Acme"),
            FeedKind::NeedsYou,
            "Deploy?",
            NOW - HOUR,
        )];
        let feeds = [
            (0, "Studio".to_owned(), none.as_slice()),
            (1, "Laptop".to_owned(), held.as_slice()),
        ];
        let mut view = FeedView::default();
        let shapes = typed_yes(&ctx, &mut view, &feeds);
        let send = find_text(&shapes, "Send").expect("Send is drawn");
        let (actions, shapes) = frames(&ctx, &mut view, &feeds, click_at(send.center()));
        match actions.as_slice() {
            [
                FeedAction::Reply {
                    machine: 1,
                    id,
                    text,
                    session: None,
                },
            ] => {
                assert_eq!(*id, Uuid::from_u128(7));
                assert_eq!(text, "yes");
            }
            other => panic!("{other:?}"),
        }
        // The text stays until the answer; a second Send waits for it.
        assert!(find_text(&shapes, "yes").is_some());
        let send = find_text(&shapes, "Send").unwrap();
        let (actions, _) = frames(&ctx, &mut view, &feeds, click_at(send.center()));
        assert!(actions.is_empty(), "{actions:?}");
        // Done clears the text.
        view.track(1, 5, Uuid::from_u128(7));
        let mut outcomes = HashMap::from([(5, Outcome::Done)]);
        view.take_answers(1, &mut outcomes);
        assert!(outcomes.is_empty());
        let (_, shapes) = frames(&ctx, &mut view, &feeds, vec![vec![], vec![]]);
        assert!(find_text(&shapes, "yes").is_none());
        assert!(find_text(&shapes, "Reply…").is_some());
    }

    #[test]
    fn a_failed_reply_keeps_its_text_and_shows_the_error() {
        let ctx = egui::Context::default();
        let held = vec![entry(7, None, FeedKind::NeedsYou, "Deploy?", NOW - HOUR)];
        let feeds = [(1, "Laptop".to_owned(), held.as_slice())];
        let mut view = FeedView::default();
        let shapes = typed_yes(&ctx, &mut view, &feeds);
        let send = find_text(&shapes, "Send").unwrap();
        let (actions, _) = frames(&ctx, &mut view, &feeds, click_at(send.center()));
        assert_eq!(actions.len(), 1);
        view.track(1, 9, Uuid::from_u128(7));
        // Another machine's answers don't touch it.
        let mut other = HashMap::from([(9, Outcome::Done)]);
        view.take_answers(0, &mut other);
        assert_eq!(other.len(), 1);
        let mut outcomes = HashMap::from([(9, Outcome::Failed("no such session".into()))]);
        view.take_answers(1, &mut outcomes);
        let (_, shapes) = frames(&ctx, &mut view, &feeds, vec![vec![], vec![]]);
        assert!(find_text(&shapes, "yes").is_some(), "the text is kept");
        assert!(find_text(&shapes, "no such session").is_some());
        // Send works again.
        let send = find_text(&shapes, "Send").unwrap();
        let (actions, _) = frames(&ctx, &mut view, &feeds, click_at(send.center()));
        assert_eq!(actions.len(), 1, "{actions:?}");
    }

    #[test]
    fn only_web_links_become_links() {
        assert!(is_web_link("https://example.com/x"));
        assert!(is_web_link("HTTP://example.com"));
        for bad in [
            "file:///C:/Windows/notepad.exe",
            "ms-msdt:/id",
            "javascript:1",
            "ftp://x",
            "http:/x",
            "",
            "htt",
        ] {
            assert!(!is_web_link(bad), "{bad}");
        }
        let ctx = egui::Context::default();
        let mut e = entry(1, None, FeedKind::Done, "see", NOW - HOUR);
        e.links = vec!["https://example.com/ok".into(), "file:///C:/x".into()];
        let feeds = [(0, "Studio".to_owned(), std::slice::from_ref(&e))];
        let mut view = FeedView::default();
        let (_, shapes) = frames(&ctx, &mut view, &feeds, vec![vec![], vec![]]);
        assert!(find_text(&shapes, "↗").is_some(), "the web link");
        // The other one is plain, dim text: not a link.
        assert!(find_text(&shapes, "file:///C:/x").is_some());
    }

    #[test]
    fn a_closed_copy_wins_over_an_open_one() {
        let ctx = egui::Context::default();
        let open = entry(7, None, FeedKind::NeedsYou, "Deploy?", NOW - HOUR);
        let mut closed = open.clone();
        closed.needs_you = Some(NeedsYouState::Dismissed { at: NOW });
        let (a, b) = (std::slice::from_ref(&open), std::slice::from_ref(&closed));
        for feeds in [
            [(0, "A".to_owned(), a), (1, "B".to_owned(), b)],
            [(1, "B".to_owned(), b), (0, "A".to_owned(), a)],
        ] {
            let mut view = FeedView::default();
            let (_, shapes) = frames(&ctx, &mut view, &feeds, vec![vec![], vec![]]);
            assert!(find_text(&shapes, "NEEDS YOU").is_none());
            assert!(find_text(&shapes, "Deploy?").is_some(), "once, under TODAY");
        }
    }

    #[test]
    fn a_reply_about_a_session_carries_it() {
        let ctx = egui::Context::default();
        let mut e = entry(7, Some("Acme"), FeedKind::NeedsYou, "Deploy?", NOW - HOUR);
        e.session = Some(FeedSession {
            machine: Uuid::from_u128(5),
            id: Uuid::from_u128(6),
        });
        let held = vec![e];
        let feeds = [(0, "Studio".to_owned(), held.as_slice())];
        let mut view = FeedView::default();
        let shapes = typed_yes(&ctx, &mut view, &feeds);
        let send = find_text(&shapes, "Send").expect("Send is drawn");
        let (actions, shapes) = frames(&ctx, &mut view, &feeds, click_at(send.center()));
        match actions.as_slice() {
            [
                FeedAction::Reply {
                    machine: 0,
                    text,
                    session: Some((m, s)),
                    ..
                },
            ] => {
                assert_eq!(text, "yes");
                assert_eq!((*m, *s), (Uuid::from_u128(5), Uuid::from_u128(6)));
            }
            other => panic!("{other:?}"),
        }
        // The session's label opens it.
        let label = format!("Studio · {}", &Uuid::from_u128(6).simple().to_string()[..4]);
        let at = find_text(&shapes, &label).expect("the session label");
        let (actions, _) = frames(&ctx, &mut view, &feeds, click_at(at.center()));
        assert!(
            matches!(actions.as_slice(), [FeedAction::OpenSession { machine, id }]
                if *machine == Uuid::from_u128(5) && *id == Uuid::from_u128(6)),
            "{actions:?}"
        );
    }

    #[test]
    fn vilicus_own_needs_you_is_answered_in_its_session() {
        let ctx = egui::Context::default();
        let mut e = entry(7, Some("Acme"), FeedKind::NeedsYou, "Stuck?", NOW - HOUR);
        e.author = FeedAuthor::Vilicus;
        e.session = Some(FeedSession {
            machine: Uuid::from_u128(5),
            id: Uuid::from_u128(6),
        });
        let held = vec![e];
        let feeds = [(0, "Studio".to_owned(), held.as_slice())];
        let mut view = FeedView::default();
        let (_, shapes) = frames(&ctx, &mut view, &feeds, vec![vec![], vec![]]);
        assert!(find_text(&shapes, "NEEDS YOU").is_some());
        // No reply box: a reply would reach no one.
        assert!(find_text(&shapes, "Reply…").is_none());
        assert!(find_text(&shapes, "Send").is_none());
        // The session's label opens it; Dismiss closes the entry.
        let label = format!("Studio · {}", &Uuid::from_u128(6).simple().to_string()[..4]);
        let at = find_text(&shapes, &label).expect("the session label");
        let (actions, _) = frames(&ctx, &mut view, &feeds, click_at(at.center()));
        assert!(
            matches!(actions.as_slice(), [FeedAction::OpenSession { id, .. }]
                if *id == Uuid::from_u128(6)),
            "{actions:?}"
        );
        let actions = click_text(&ctx, &mut view, &feeds, "Dismiss");
        assert!(
            matches!(actions.as_slice(), [FeedAction::Dismiss { machine: 0, id }]
                if *id == Uuid::from_u128(7)),
            "{actions:?}"
        );
    }

    #[test]
    fn dismiss_gives_dismiss() {
        let ctx = egui::Context::default();
        let held = vec![entry(7, None, FeedKind::NeedsYou, "Deploy?", NOW - HOUR)];
        let feeds = [(2, "Studio".to_owned(), held.as_slice())];
        let mut view = FeedView::default();
        let actions = click_text(&ctx, &mut view, &feeds, "Dismiss");
        assert!(
            matches!(actions.as_slice(), [FeedAction::Dismiss { machine: 2, id }]
                if *id == Uuid::from_u128(7)),
            "{actions:?}"
        );
    }

    #[test]
    fn copy_gives_the_summary_text() {
        let ctx = egui::Context::default();
        let summary = vec![entry(
            1,
            Some("Acme"),
            FeedKind::Summary,
            "line one\nline two",
            NOW - HOUR,
        )];
        let feeds = [(0, "Studio".to_owned(), summary.as_slice())];
        let mut view = FeedView::default();
        let (_, shapes) = frames(&ctx, &mut view, &feeds, vec![vec![], vec![]]);
        assert!(find_text(&shapes, "line one").is_some(), "the first line");
        assert!(find_text(&shapes, "line two").is_none());
        let actions = click_text(&ctx, &mut view, &feeds, "Copy");
        assert!(
            matches!(actions.as_slice(), [FeedAction::Copy(t)] if t == "line one\nline two"),
            "{actions:?}"
        );
        // ▸ opens the full text.
        let (_, shapes) = frames(&ctx, &mut view, &feeds, vec![vec![], vec![]]);
        let arrow = find_text(&shapes, "▸").expect("the open arrow");
        let (_, shapes) = frames(&ctx, &mut view, &feeds, click_at(arrow.center()));
        assert!(find_text(&shapes, "line one\nline two").is_some());
    }

    #[test]
    fn a_reply_keeps_its_text_while_the_pane_is_redrawn() {
        let ctx = egui::Context::default();
        let held = vec![entry(7, None, FeedKind::NeedsYou, "Deploy?", NOW - HOUR)];
        let feeds = [(0, "Studio".to_owned(), held.as_slice())];
        let mut view = FeedView::default();
        let shapes = typed_yes(&ctx, &mut view, &feeds);
        assert!(find_text(&shapes, "yes").is_some());
        let (_, shapes) = frames(&ctx, &mut view, &feeds, vec![vec![], vec![]]);
        assert!(find_text(&shapes, "yes").is_some());
        assert_eq!(
            view.replies.get(&Uuid::from_u128(7)).map(String::as_str),
            Some("yes")
        );
    }
}

#[cfg(all(test, windows))]
mod time_tests {
    use super::*;

    #[test]
    fn civil_days_and_the_local_offset() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2026, 11, 27), 20_784);
        assert_eq!(days_from_civil(2024, 3, 1), 19_783);
        // Real zones run from -12 h to +14 h.
        let offset = local_offset_ms();
        assert!(
            (-12 * 3_600_000..=14 * 3_600_000).contains(&offset),
            "{offset}"
        );
    }
}
