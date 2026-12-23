//! Copying the full path of a file named in a session's output (Ctrl+Shift+click), and the note
//! that says what was copied.

use eframe::egui::{self, Pos2, RichText, vec2};
use vilicus_client::download::PathLookup;

use crate::{
    header, privacy,
    theme::{self, color},
};

/// How long the note stays, in seconds: long enough to read a path.
const NOTE: f64 = 4.0;
/// The note's widest text; longer paths wrap.
const NOTE_WIDTH: f32 = 460.0;

#[derive(Default)]
pub struct PathCopy {
    /// The last click's lookup. A newer click replaces it.
    lookup: Option<Lookup>,
    note: Option<Note>,
}

struct Lookup {
    path: PathLookup,
    /// The other computer the file is on.
    machine: Option<String>,
    at: Pos2,
}

struct Note {
    /// The copied path, or why nothing was copied.
    result: Result<String, String>,
    machine: Option<String>,
    at: Pos2,
    since: f64,
}

impl PathCopy {
    /// Copies what `path` finds, with the note at `at`. `machine`: the other computer it is on.
    pub fn start(&mut self, path: PathLookup, machine: Option<String>, at: Pos2) {
        self.note = None;
        self.lookup = Some(Lookup { path, machine, at });
    }

    pub fn client_reset(&mut self) {
        self.lookup = None;
    }

    pub fn show(&mut self, ctx: &egui::Context) {
        if let Some(result) = self.lookup.as_mut().and_then(|l| l.path.poll())
            && let Some(Lookup { machine, at, .. }) = self.lookup.take()
        {
            self.finish(ctx, result, machine, at);
        }
        self.show_note(ctx);
    }

    fn finish(
        &mut self,
        ctx: &egui::Context,
        result: Result<String, String>,
        machine: Option<String>,
        at: Pos2,
    ) {
        if let Ok(path) = &result {
            ctx.copy_text(path.clone());
        }
        self.note = Some(Note {
            result,
            machine,
            at,
            since: ctx.input(|i| i.time),
        });
    }

    fn show_note(&mut self, ctx: &egui::Context) {
        let Some(note) = &self.note else { return };
        let left = NOTE - (ctx.input(|i| i.time) - note.since);
        if left <= 0.0 {
            self.note = None;
            return;
        }
        let (title, tint, text) = match &note.result {
            Ok(path) => {
                let title = match &note.machine {
                    Some(machine) => format!("Path on {machine} copied"),
                    None => "Path copied".to_owned(),
                };
                (title, color(theme::ACCENT), path)
            }
            Err(reason) => ("Path not copied".to_owned(), header::DANGER, reason),
        };
        // Not an egui popup: those keep the keyboard from the session while open.
        egui::Area::new(egui::Id::unique("copied-path"))
            .order(egui::Order::Tooltip)
            .fixed_pos(note.at + vec2(12.0, 18.0))
            .constrain(true)
            .interactable(false)
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    ui.set_max_width(NOTE_WIDTH);
                    ui.label(RichText::new(title).size(12.0).strong().color(tint));
                    ui.add(
                        egui::Label::new(RichText::new(privacy::text(ctx, text)).monospace())
                            .wrap_mode(egui::TextWrapMode::Wrap),
                    );
                });
            });
        ctx.request_repaint_after(std::time::Duration::from_secs_f64(left));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One frame at `time`: the texts drawn and the ones put on the clipboard.
    fn frame(ctx: &egui::Context, time: f64, copy: &mut PathCopy) -> (Vec<String>, Vec<String>) {
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(Pos2::ZERO, vec2(800.0, 600.0))),
            time: Some(time),
            ..Default::default()
        };
        let mut full = ctx.run_ui(raw, |ui| copy.show(ui.ctx()));
        full.textures_delta.clear();
        let drawn = full.shapes.iter().filter_map(|s| match &s.shape {
            egui::Shape::Text(t) => Some(t.galley.text().to_owned()),
            _ => None,
        });
        let copied = full
            .platform_output
            .commands
            .iter()
            .filter_map(|c| match c {
                egui::OutputCommand::CopyText(text) => Some(text.clone()),
                _ => None,
            });
        (drawn.collect(), copied.collect())
    }

    /// A lookup's answer at 1 s, for a click at `at`: the frame after it.
    fn answer(
        ctx: &egui::Context,
        copy: &mut PathCopy,
        result: Result<&str, &str>,
        machine: Option<&str>,
        at: Pos2,
    ) -> (Vec<String>, Vec<String>) {
        frame(ctx, 1.0, copy);
        let result = result.map(str::to_owned).map_err(str::to_owned);
        copy.finish(ctx, result, machine.map(str::to_owned), at);
        // egui measures a new area in its first frame and shows it in the next.
        let (_, copied) = frame(ctx, 1.1, copy);
        (frame(ctx, 1.2, copy).0, copied)
    }

    #[test]
    fn a_copied_path_is_shown_for_a_moment() {
        let ctx = egui::Context::default();
        let mut copy = PathCopy::default();
        let path = r"C:\work\src\main.rs";
        let at = Pos2::new(100.0, 100.0);
        let (drawn, copied) = answer(&ctx, &mut copy, Ok(path), None, at);
        assert_eq!(drawn, ["Path copied", path]);
        assert_eq!(copied, [path]);
        // The note doesn't keep the keyboard from the session.
        assert!(!crate::terminal::covered(&ctx));
        let (drawn, copied) = frame(&ctx, 1.0 + NOTE + 0.1, &mut copy);
        assert!(drawn.is_empty() && copied.is_empty(), "{drawn:?}");
    }

    #[test]
    fn the_note_names_the_other_computer() {
        let ctx = egui::Context::default();
        let mut copy = PathCopy::default();
        let (drawn, _) = answer(&ctx, &mut copy, Ok("/a/b.rs"), Some("Office"), Pos2::ZERO);
        assert_eq!(drawn, ["Path on Office copied", "/a/b.rs"]);
    }

    #[test]
    fn a_missing_file_leaves_the_clipboard_alone() {
        let ctx = egui::Context::default();
        let mut copy = PathCopy::default();
        let reason = r"C:\work\gone.rs: not found";
        let (drawn, copied) = answer(&ctx, &mut copy, Err(reason), None, Pos2::ZERO);
        assert_eq!(drawn, ["Path not copied", reason]);
        assert!(copied.is_empty());
    }

    #[test]
    fn the_note_stays_inside_the_window() {
        let ctx = egui::Context::default();
        let mut copy = PathCopy::default();
        let path = format!(r"C:\{}\main.rs", "a long folder name ".repeat(12));
        answer(&ctx, &mut copy, Ok(&path), None, Pos2::new(790.0, 590.0));
        let area = ctx
            .memory(|m| m.area_rect(egui::Id::unique("copied-path")))
            .unwrap();
        let window = egui::Rect::from_min_size(Pos2::ZERO, vec2(800.0, 600.0));
        assert!(window.contains_rect(area), "{area:?}");
        assert!(area.width() < NOTE_WIDTH + 40.0, "{area:?}");
    }
}
