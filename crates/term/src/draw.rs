//! Drawing helpers: walk a vt100 screen as styled text runs, resolve colours, place the cursor.

pub type Rgb = [u8; 3];

pub const DEFAULT_FG: Rgb = [204, 204, 204];
pub const DEFAULT_BG: Rgb = [12, 12, 16];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Style {
    pub fg: Rgb,
    pub bg: Rgb,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
}

/// A horizontal stretch of cells that can be drawn with one text call.
pub struct Run<'a> {
    pub row: u16,
    pub col: u16,
    /// Width in cells (a wide character is 2).
    pub cells: u16,
    pub text: &'a str,
    pub style: Style,
}

/// Walks the given visible rows (clamped to the screen) as runs. ASCII cells with the same style
/// are grouped; any other character is its own run, so it lands exactly on its column even when
/// the font falls back.
pub fn for_each_run(screen: &vt100::Screen, rows: std::ops::Range<u16>, f: impl FnMut(Run<'_>)) {
    for_each_visible_run(screen, rows, screen.size().1.get(), f);
}

/// Visits runs starting before `end_col`. A wide glyph crossing that edge is emitted whole.
pub fn for_each_visible_run(
    screen: &vt100::Screen,
    rows: std::ops::Range<u16>,
    end_col: u16,
    mut f: impl FnMut(Run<'_>),
) {
    let (screen_rows, cols) = screen.size();
    let (screen_rows, cols) = (screen_rows.get(), cols.get().min(end_col));
    let mut buf = String::new();
    for row in rows.start..rows.end.min(screen_rows) {
        let mut col = 0;
        while col < cols {
            let Some(cell) = screen.cell(row, col) else {
                break;
            };
            if cell.is_wide_continuation() {
                col += 1;
                continue;
            }
            let style = style_of(cell);
            let text = cell.contents();
            if text.len() <= 1 && !cell.is_wide() {
                let start = col;
                buf.clear();
                while col < cols {
                    let Some(c) = screen.cell(row, col) else {
                        break;
                    };
                    let t = c.contents();
                    if t.len() > 1
                        || c.is_wide()
                        || c.is_wide_continuation()
                        || style_of(c) != style
                    {
                        break;
                    }
                    buf.push_str(if t.is_empty() { " " } else { t });
                    col += 1;
                }
                f(Run {
                    row,
                    col: start,
                    cells: col - start,
                    text: &buf,
                    style,
                });
            } else {
                let w = if cell.is_wide() { 2 } else { 1 };
                f(Run {
                    row,
                    col,
                    cells: w,
                    text,
                    style,
                });
                col += w;
            }
        }
    }
}

/// Where to draw the cursor (row, col), if it should be drawn.
pub fn cursor(screen: &vt100::Screen) -> Option<(u16, u16)> {
    (!screen.hide_cursor() && screen.scrollback() == 0).then(|| screen.cursor_position())
}

/// Resolves a cell's colours: bold brightens palette 0-7, inverse swaps, dim mixes fg 45 % toward bg.
pub fn style_of(cell: &vt100::Cell) -> Style {
    let mut fg = color(cell.fgcolor(), DEFAULT_FG, cell.bold());
    let mut bg = color(cell.bgcolor(), DEFAULT_BG, false);
    if cell.inverse() {
        std::mem::swap(&mut fg, &mut bg);
    }
    if cell.dim() {
        fg = mix(fg, bg, 0.45);
    }
    Style {
        fg,
        bg,
        bold: cell.bold(),
        italic: cell.italic(),
        underline: cell.underline(),
    }
}

fn color(c: vt100::Color, default: Rgb, bold: bool) -> Rgb {
    match c {
        vt100::Color::Default => default,
        vt100::Color::Idx(i) => palette(if bold && i < 8 { i + 8 } else { i }),
        vt100::Color::Rgb(r, g, b) => [r, g, b],
    }
}

fn mix(a: Rgb, b: Rgb, t: f32) -> Rgb {
    let m = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    [m(a[0], b[0]), m(a[1], b[1]), m(a[2], b[2])]
}

/// xterm 256-colour palette with Windows Terminal "Campbell" for the first 16.
pub fn palette(i: u8) -> Rgb {
    const BASE: [Rgb; 16] = [
        [12, 12, 12],
        [197, 15, 31],
        [19, 161, 14],
        [193, 156, 0],
        [0, 55, 218],
        [136, 23, 152],
        [58, 150, 221],
        [204, 204, 204],
        [118, 118, 118],
        [231, 72, 86],
        [22, 198, 12],
        [249, 241, 165],
        [59, 120, 255],
        [180, 0, 158],
        [97, 214, 214],
        [242, 242, 242],
    ];
    match i {
        0..=15 => BASE[i as usize],
        16..=231 => {
            let i = i - 16;
            let level = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
            [level(i / 36), level((i / 6) % 6), level(i % 6)]
        }
        _ => {
            let v = 8 + (i - 232) * 10;
            [v, v, v]
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::num::NonZeroU16;

    fn nz(v: u16) -> NonZeroU16 {
        NonZeroU16::new(v).unwrap()
    }

    fn runs(p: &vt100::Parser, rows: std::ops::Range<u16>) -> Vec<(u16, u16, u16, String, Style)> {
        let mut got = vec![];
        for_each_run(p.screen(), rows, |r| {
            got.push((r.row, r.col, r.cells, r.text.to_string(), r.style))
        });
        got
    }

    #[test]
    fn runs_place_wide_chars_by_column() {
        let mut p = vt100::Parser::new(nz(5), nz(20), 0);
        p.process("ab你✻c".as_bytes());
        let got: Vec<_> = runs(&p, 0..1)
            .into_iter()
            .map(|r| (r.1, r.2, r.3))
            .collect();
        // The blank cells after "c" share the default style, so they join the last ASCII run.
        assert_eq!(
            &got[..4],
            &[
                (0, 2, "ab".into()),
                (2, 2, "你".into()),
                (4, 1, "✻".into()),
                (5, 15, "c              ".into())
            ]
        );
    }

    #[test]
    fn runs_split_on_style_change() {
        let mut p = vt100::Parser::new(nz(5), nz(20), 0);
        p.process(b"\x1b[31mred\x1b[mplain");
        let got = runs(&p, 0..1);
        assert_eq!((got[0].1, got[0].2, got[0].3.as_str()), (0, 3, "red"));
        assert_eq!(got[0].4.fg, palette(1));
        assert_eq!(got[1].1, 3);
        assert!(got[1].3.starts_with("plain"));
        assert_eq!(got[1].4.fg, DEFAULT_FG);
    }

    #[test]
    fn rows_outside_range_are_skipped() {
        let mut p = vt100::Parser::new(nz(5), nz(20), 0);
        p.process(b"zero\r\none\r\ntwo");
        let got = runs(&p, 1..2);
        assert!(!got.is_empty());
        assert!(got.iter().all(|r| r.0 == 1));
        assert!(got[0].3.starts_with("one"));
    }

    #[test]
    fn right_edge_clips_ascii_and_keeps_a_partial_wide_glyph() {
        let mut p = vt100::Parser::new(nz(2), nz(10), 0);
        p.process("abcdef\r\nab你cd".as_bytes());
        let mut runs = Vec::new();
        for_each_visible_run(p.screen(), 0..2, 3, |r| {
            runs.push((r.row, r.col, r.cells, r.text.to_owned()));
        });
        assert_eq!(
            runs,
            [
                (0, 0, 3, "abc".into()),
                (1, 0, 2, "ab".into()),
                (1, 2, 2, "你".into())
            ]
        );
    }

    #[test]
    fn range_past_screen_end_is_clamped() {
        let p = vt100::Parser::new(nz(2), nz(4), 0);
        assert!(runs(&p, 5..9).is_empty());
    }

    #[test]
    fn cursor_hidden_or_scrolled_back_is_none() {
        let mut p = vt100::Parser::new(nz(2), nz(10), 10);
        p.process(b"ab");
        assert_eq!(cursor(p.screen()), Some((0, 2)));
        p.process(b"\x1b[?25l");
        assert_eq!(cursor(p.screen()), None);
        p.process(b"\x1b[?25h1\r\n2\r\n3\r\n4");
        p.screen_mut().set_scrollback(1);
        assert_eq!(cursor(p.screen()), None);
    }

    #[test]
    fn style_bold_inverse_dim() {
        let mut p = vt100::Parser::new(nz(2), nz(10), 0);
        p.process(b"\x1b[1;31mA\x1b[0;7mB\x1b[0;2mC");
        let s = |c| style_of(p.screen().cell(0, c).unwrap());
        assert_eq!(s(0).fg, palette(9));
        assert!(s(0).bold);
        assert_eq!((s(1).fg, s(1).bg), (DEFAULT_BG, DEFAULT_FG));
        assert_eq!(
            s(2).fg,
            [
                (204.0_f32 + (12.0 - 204.0) * 0.45).round() as u8,
                (204.0_f32 + (12.0 - 204.0) * 0.45).round() as u8,
                (204.0_f32 + (16.0 - 204.0) * 0.45).round() as u8
            ]
        );
    }

    #[test]
    fn palette_cube_and_gray() {
        assert_eq!(palette(16), [0, 0, 0]);
        assert_eq!(palette(231), [255, 255, 255]);
        assert_eq!(palette(232), [8, 8, 8]);
    }
}
