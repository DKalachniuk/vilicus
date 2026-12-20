use eframe::egui::Id;
use std::ops::Range;
use vilicus_term::{Link, Pos, Run, Screen, Style, for_each_visible_run, link_at, vt100};

// Keep only the last pane's visible rows. Separate scanning from painting so both
// wall times can be measured with one clock read per stage, even for glyph-heavy grids.
#[derive(Clone, Default, PartialEq)]
struct DrawRow {
    text: String,
    runs: Vec<DrawRun>,
}

#[derive(Clone, PartialEq)]
struct DrawRun {
    col: u16,
    cells: u16,
    text_end: usize,
    style: Style,
}

#[derive(Clone, Default)]
pub(super) struct DrawRows {
    view: Option<(Id, Range<u16>, u16)>,
    version: Option<(u64, u64, usize)>,
    rows: Vec<DrawRow>,
    previous: Vec<DrawRow>,
    hover: Option<(Pos, Option<Link>)>,
    file: Option<(Pos, Option<Link>)>,
}

impl DrawRows {
    pub(super) fn scan(&mut self, screen: &Screen, key: Id, range: Range<u16>, cols: u16) -> u16 {
        let view = (key, range.clone(), cols);
        let version = screen.view_version();
        let same_view = self.view.as_ref() == Some(&view);
        if same_view && self.version == Some(version) {
            return 0;
        }
        self.hover = None;
        self.file = None;
        std::mem::swap(&mut self.rows, &mut self.previous);
        self.rows.resize_with(range.len(), DrawRow::default);
        for row in &mut self.rows {
            row.text.clear();
            row.runs.clear();
        }
        for_each_visible_run(screen.vt(), range.clone(), cols, |run| {
            let row = &mut self.rows[usize::from(run.row - range.start)];
            row.text.push_str(run.text);
            row.runs.push(DrawRun {
                col: run.col,
                cells: run.cells,
                text_end: row.text.len(),
                style: run.style,
            });
        });
        let changed = if same_view {
            self.rows
                .iter()
                .zip(&self.previous)
                .filter(|(a, b)| a != b)
                .count()
        } else {
            self.rows.len()
        };
        self.view = Some(view);
        self.version = Some(version);
        changed as u16
    }

    pub(super) fn for_each_run(&self, first: u16, mut draw: impl FnMut(Run<'_>)) {
        for (i, row) in self.rows.iter().enumerate() {
            let mut start = 0;
            for run in &row.runs {
                draw(Run {
                    row: first + i as u16,
                    col: run.col,
                    cells: run.cells,
                    text: &row.text[start..run.text_end],
                    style: run.style,
                });
                start = run.text_end;
            }
        }
    }

    pub(super) fn hovered_file(&mut self, vt: &vt100::Screen, at: Pos) -> Option<&Link> {
        if self.file.as_ref().is_none_or(|(last, _)| *last != at) {
            self.file = Some((at, vilicus_term::file_at(vt, at)));
        }
        self.file.as_ref()?.1.as_ref()
    }

    pub(super) fn hovered_link(&mut self, vt: &vt100::Screen, at: Pos) -> Option<&Link> {
        if self.hover.as_ref().is_none_or(|(last, _)| *last != at) {
            self.hover = Some((at, link_at(vt, at)));
        }
        self.hover.as_ref()?.1.as_ref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hover_rechecks_the_line_after_output_and_pointer_movement() {
        let mut rows = DrawRows::default();
        let mut screen = Screen::new(40, 2, 0);
        let key = Id::unique("session");
        let at = Pos { row: 0, col: 4 };
        screen.process(b"https://one.example");
        rows.scan(&screen, key, 0..2, 40);
        assert_eq!(
            rows.hovered_link(screen.vt(), at).unwrap().url,
            "https://one.example"
        );
        assert!(
            rows.hovered_link(screen.vt(), Pos { row: 1, col: 4 })
                .is_none()
        );
        screen.process(b"\r\x1b[Khttps://two.example");
        rows.scan(&screen, key, 0..2, 40);
        assert_eq!(
            rows.hovered_link(screen.vt(), at).unwrap().url,
            "https://two.example"
        );
    }

    #[test]
    fn visible_rows_follow_edits_scroll_geometry_and_snapshot_replacement() {
        let mut rows = DrawRows::default();
        let key = Id::unique("session");
        let mut screen = Screen::new(10, 2, 10);
        screen.process(b"before\r\nmiddle\r\nafter");
        assert_eq!(rows.scan(&screen, key, 0..2, 10), 2);
        assert_eq!(rows.scan(&screen, key, 0..2, 10), 0);
        screen.process(b"\x1b[2;1H\x1b[31mafter");
        assert_eq!(rows.scan(&screen, key, 0..2, 10), 1);
        screen.set_scroll(1);
        assert_eq!(rows.scan(&screen, key, 0..2, 10), 2);
        assert_eq!(rows.rows[0].text.trim_end(), "before");
        assert_eq!(rows.scan(&screen, key, 0..2, 3), 2);
        assert_eq!(rows.rows[0].text, "bef");
        let mut replacement = Screen::new(10, 2, 10);
        replacement.process(b"new");
        assert_eq!(rows.scan(&replacement, key, 0..2, 3), 2);
        assert_eq!(rows.rows[0].text, "new");
        assert_eq!(rows.scan(&replacement, Id::unique("other"), 0..2, 3), 2);
    }
}
