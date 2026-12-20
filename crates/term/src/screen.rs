//! Screen model: a `vt100` parser plus window title capture, answers to cursor-position
//! queries, and snapshots that carry scrollback history.

use std::{
    num::NonZeroU16,
    sync::atomic::{AtomicU64, Ordering},
};

use base64::{Engine, engine::general_purpose::STANDARD};

#[derive(Default)]
struct Callbacks {
    title: String,
    replies: Vec<u8>,
    /// The latest clipboard write (OSC 52) not taken yet.
    copy: Option<String>,
}

impl vt100::Callbacks for Callbacks {
    fn set_window_title(&mut self, _: &mut vt100::Screen, title: &[u8]) {
        self.title = String::from_utf8_lossy(title).into_owned();
    }

    // OSC 52 (`ESC ] 52 ; <targets> ; <base64> BEL`): Claude Code copies a mouse selection this
    // way. Windows has one clipboard: the targets that mean it are `c` and the default (empty,
    // xterm's `s0`), also inside a list; the primary selection and cut buffers alone aren't it.
    // Empty data (xterm: clear) and bad base64 are ignored. A read (`?`, `paste_from_clipboard`)
    // is never answered.
    fn copy_to_clipboard(&mut self, _: &mut vt100::Screen, ty: &[u8], data: &[u8]) {
        let clipboard = ty.is_empty() || ty.iter().any(|t| matches!(t, b'c' | b's'));
        if !clipboard || data.is_empty() {
            return;
        }
        if let Ok(bytes) = STANDARD.decode(data) {
            self.copy = Some(String::from_utf8_lossy(&bytes).into_owned());
        }
    }

    // vt100 doesn't answer queries; programs (and ConPTY at startup) block until DSR is answered.
    fn unhandled_csi(
        &mut self,
        screen: &mut vt100::Screen,
        i1: Option<u8>,
        i2: Option<u8>,
        params: &[&[u16]],
        c: char,
    ) {
        if c == 'n' && i1.is_none() && i2.is_none() && params == [&[6u16][..]] {
            let (row, col) = screen.cursor_position();
            self.replies
                .extend(format!("\x1b[{};{}R", row + 1, col + 1).into_bytes());
        }
    }
}

/// One console session's screen, scrollback and title.
pub struct Screen {
    parser: vt100::Parser<Callbacks>,
    instance: u64,
    revision: u64,
}

fn nz(v: u16) -> NonZeroU16 {
    NonZeroU16::new(v.max(1)).unwrap()
}

impl Screen {
    /// Sizes are clamped to at least 1.
    pub fn new(cols: u16, rows: u16, scrollback: usize) -> Screen {
        static NEXT_INSTANCE: AtomicU64 = AtomicU64::new(1);
        Screen {
            instance: NEXT_INSTANCE.fetch_add(1, Ordering::Relaxed),
            revision: 0,
            parser: vt100::Parser::new_with_callbacks(
                nz(rows),
                nz(cols),
                scrollback,
                Callbacks::default(),
            ),
        }
    }

    /// Rebuilds a screen from the output of [`Screen::snapshot`].
    pub fn from_snapshot(cols: u16, rows: u16, scrollback: usize, data: &[u8]) -> Screen {
        let mut s = Screen::new(cols, rows, scrollback);
        s.process(data);
        s
    }

    /// Feeds console output. Returns the bytes the program expects back (cursor-position
    /// reply), empty when there are none.
    pub fn process(&mut self, bytes: &[u8]) -> Vec<u8> {
        self.revision = self.revision.wrapping_add(1);
        self.parser.process(bytes);
        std::mem::take(&mut self.parser.callbacks_mut().replies)
    }

    pub fn resize(&mut self, cols: u16, rows: u16) {
        self.revision = self.revision.wrapping_add(1);
        self.parser.set_size(nz(rows), nz(cols));
    }

    /// (cols, rows)
    pub fn size(&self) -> (u16, u16) {
        let (rows, cols) = self.parser.screen().size();
        (cols.get(), rows.get())
    }

    pub fn title(&self) -> &str {
        &self.parser.callbacks().title
    }

    /// The text the program last asked to put on the clipboard (OSC 52), once; `None` when
    /// it asked for nothing since the last call. Only the latest write is kept, and a snapshot
    /// carries none.
    pub fn take_copy(&mut self) -> Option<String> {
        self.parser.callbacks_mut().copy.take()
    }

    /// A copy of the screen's current state to build a snapshot from later. Copies the cells
    /// but formats nothing, so it is much cheaper than [`Screen::snapshot`]: take it while
    /// holding up the screen's owner, and build the snapshot afterwards.
    pub fn freeze(&self) -> Frozen {
        let mut screen = self.parser.screen().clone();
        // The live view, even when the user has scrolled back.
        screen.set_scrollback(0);
        Frozen { screen }
    }

    /// Same as `self.freeze().into_snapshot()`; see [`Frozen::snapshot`].
    pub fn snapshot(&self) -> Vec<u8> {
        self.freeze().into_snapshot()
    }

    /// Scrolls the view back by `lines`; returns the clamped offset.
    pub fn set_scroll(&mut self, lines: usize) -> usize {
        let s = self.parser.screen_mut();
        s.set_scrollback(lines);
        s.scrollback()
    }

    pub fn scroll(&self) -> usize {
        self.parser.screen().scrollback()
    }

    /// Identity of the currently displayed contents, including snapshot replacement
    /// and scroll position. Cursor and text overlays owned by the UI are independent.
    pub fn view_version(&self) -> (u64, u64, usize) {
        (self.instance, self.revision, self.scroll())
    }

    pub fn vt(&self) -> &vt100::Screen {
        self.parser.screen()
    }
}

/// A screen's state at one moment (see [`Screen::freeze`]); later output doesn't change it.
pub struct Frozen {
    /// Scrolled to the live view.
    screen: vt100::Screen,
}

impl Frozen {
    /// (cols, rows)
    pub fn size(&self) -> (u16, u16) {
        let (rows, cols) = self.screen.size();
        (cols.get(), rows.get())
    }

    /// Bytes that rebuild the frozen screen, its scrollback history, cursor and input modes
    /// in a fresh `Screen` of the same size. The scroll offset of the view does not matter.
    ///
    /// While a program uses the alternate screen, the main screen's history is not included
    /// (vt100 exposes only the active grid's history): the receiver gets the visible alternate
    /// screen and cursor, and no scrollback.
    pub fn snapshot(&self) -> Vec<u8> {
        Self {
            screen: self.screen.clone(),
        }
        .into_snapshot()
    }

    /// Formats an owned frozen screen, reusing its grid to walk history.
    pub fn into_snapshot(self) -> Vec<u8> {
        let mut screen = self.screen;
        let (rows, cols) = screen.size();
        let history = screen.scrollback_len();
        let mut out = String::new();
        // Oldest first: scrolling back k rows puts history row (history - k) at the top.
        for k in (1..=history).rev() {
            screen.set_scrollback(k);
            if let Some(row) = screen.rows_formatted(0, cols.get()).next() {
                out.push_str(&row);
            }
            out.push_str("\x1b[m\r\n");
        }
        // Push those lines off the top into the receiver's scrollback.
        for _ in 1..rows.get() {
            out.push('\n');
        }
        screen.set_scrollback(0);
        if screen.alternate_screen() {
            out.push_str("\x1b[?1049h");
        }
        out.push_str(&screen.state_formatted());
        out.into_bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn history_text(s: &Screen) -> Vec<String> {
        let mut vt = s.vt().clone();
        let len = vt.scrollback_len();
        let cols = vt.size().1.get();
        let mut out = Vec::new();
        for k in (1..=len).rev() {
            vt.set_scrollback(k);
            out.push(vt.rows(0, cols).next().unwrap_or_default());
        }
        out
    }

    #[test]
    fn dsr_is_answered_with_cursor_position() {
        let mut s = Screen::new(80, 24, 0);
        s.process(b"abc");
        assert_eq!(s.process(b"\x1b[6n"), b"\x1b[1;4R".to_vec());
    }
    #[test]
    fn dsr_split_across_chunks_is_answered() {
        let mut s = Screen::new(80, 24, 0);
        assert!(s.process(b"\x1b[").is_empty());
        assert_eq!(s.process(b"6n"), b"\x1b[1;1R".to_vec());
    }
    #[test]
    fn title_is_captured() {
        let mut s = Screen::new(80, 24, 0);
        s.process(b"\x1b]0;\xe2\x9c\xb3 Fix bug\x07");
        assert_eq!(s.title(), "✳ Fix bug");
    }
    #[test]
    fn a_clipboard_write_is_taken_once() {
        let mut s = Screen::new(80, 24, 0);
        assert_eq!(s.take_copy(), None);
        // "héllo ✳" in UTF-8, ended by BEL as Claude Code sends it.
        assert!(s.process(b"\x1b]52;c;aMOpbGxvIOKcsw==\x07").is_empty());
        assert_eq!(s.take_copy().as_deref(), Some("héllo ✳"));
        assert_eq!(s.take_copy(), None);
    }
    #[test]
    fn a_clipboard_write_ended_by_st_or_split_across_chunks_is_taken() {
        let mut s = Screen::new(80, 24, 0);
        s.process(b"\x1b]52;c;dmls");
        assert_eq!(s.take_copy(), None);
        s.process(b"aWN1cw==\x1b\\");
        assert_eq!(s.take_copy().as_deref(), Some("vilicus"));
    }
    #[test]
    fn the_latest_clipboard_write_wins() {
        let mut s = Screen::new(80, 24, 0);
        s.process(b"\x1b]52;c;Zmlyc3Q=\x07\x1b]52;c;c2Vjb25k\x07");
        assert_eq!(s.take_copy().as_deref(), Some("second"));
    }
    #[test]
    fn clipboard_targets_other_than_the_clipboard_are_ignored() {
        let mut s = Screen::new(80, 24, 0);
        // Primary selection and cut buffer only: not the Windows clipboard.
        s.process(b"\x1b]52;p;cHJpbWFyeQ==\x07\x1b]52;0;Y3V0\x07");
        assert_eq!(s.take_copy(), None);
        // The default target (xterm's "s0") and a list naming the clipboard are taken.
        s.process(b"\x1b]52;;ZGVmYXVsdA==\x07");
        assert_eq!(s.take_copy().as_deref(), Some("default"));
        s.process(b"\x1b]52;pc;Ym90aA==\x07");
        assert_eq!(s.take_copy().as_deref(), Some("both"));
    }
    #[test]
    fn a_clipboard_read_is_never_answered() {
        let mut s = Screen::new(80, 24, 0);
        assert!(s.process(b"\x1b]52;c;?\x07").is_empty());
        assert_eq!(s.take_copy(), None);
    }
    #[test]
    fn an_empty_or_broken_clipboard_write_is_ignored() {
        let mut s = Screen::new(80, 24, 0);
        // Empty data would clear the clipboard in xterm; bad padding isn't base64.
        s.process(b"\x1b]52;c;\x07\x1b]52;c;dm=l\x07");
        assert_eq!(s.take_copy(), None);
    }
    #[test]
    fn a_snapshot_carries_no_clipboard_write() {
        let mut a = Screen::new(80, 24, 0);
        a.process(b"\x1b]52;c;dmlsaWN1cw==\x07shown");
        let mut b = Screen::from_snapshot(80, 24, 0, &a.snapshot());
        assert_eq!(b.take_copy(), None);
    }
    #[test]
    fn snapshot_round_trip_keeps_screen_and_history() {
        let mut a = Screen::new(40, 10, 5_000);
        for i in 0..100 {
            a.process(format!("\x1b[3{}mline {i}\x1b[m\r\n", i % 7).as_bytes());
        }
        a.process(b"\x1b[?2004h> prompt");
        let b = Screen::from_snapshot(40, 10, 5_000, &a.snapshot());
        assert_eq!(b.vt().contents(), a.vt().contents());
        assert_eq!(b.vt().cursor_position(), a.vt().cursor_position());
        assert!(b.vt().bracketed_paste());
        assert_eq!(b.vt().scrollback_len(), a.vt().scrollback_len());
        assert_eq!(history_text(&b), history_text(&a));
        assert_eq!(
            b.vt().cell(0, 0).unwrap().fgcolor(),
            a.vt().cell(0, 0).unwrap().fgcolor()
        );
    }
    #[test]
    fn snapshot_of_short_history_has_no_blank_padding() {
        let mut a = Screen::new(40, 10, 5_000);
        for i in 0..12 {
            a.process(format!("{i}\r\n").as_bytes());
        }
        let b = Screen::from_snapshot(40, 10, 5_000, &a.snapshot());
        assert_eq!(b.vt().scrollback_len(), a.vt().scrollback_len());
        assert_eq!(history_text(&b), history_text(&a));
        assert_eq!(b.vt().contents(), a.vt().contents());
    }
    #[test]
    fn snapshot_ignores_scroll_offset() {
        let mut a = Screen::new(40, 10, 5_000);
        for i in 0..50 {
            a.process(format!("line {i}\r\n").as_bytes());
        }
        a.process(b"> prompt");
        let live = a.snapshot();
        assert_eq!(a.set_scroll(7), 7);
        assert_eq!(a.snapshot(), live);
        assert_eq!(a.scroll(), 7);
    }
    #[test]
    fn snapshot_in_alternate_screen_reproduces_visible_screen() {
        let mut a = Screen::new(40, 10, 5_000);
        for i in 0..30 {
            a.process(format!("main {i}\r\n").as_bytes());
        }
        a.process(b"\x1b[?1049h\x1b[2;5Halt screen\x1b[4;3H");
        assert!(a.vt().alternate_screen());
        let b = Screen::from_snapshot(40, 10, 5_000, &a.snapshot());
        assert!(b.vt().alternate_screen());
        assert_eq!(b.vt().contents(), a.vt().contents());
        assert_eq!(b.vt().cursor_position(), a.vt().cursor_position());
        assert_eq!(b.vt().scrollback_len(), 0);
    }
    #[test]
    fn freeze_then_snapshot_equals_snapshot() {
        let mut a = Screen::new(40, 10, 5_000);
        for i in 0..100 {
            a.process(format!("\x1b[3{}mline {i}\x1b[m\r\n", i % 7).as_bytes());
        }
        a.process(b"\x1b[?2004h> prompt");
        a.set_scroll(5);
        let frozen = a.freeze();
        assert_eq!(frozen.size(), (40, 10));
        assert_eq!(frozen.snapshot(), a.snapshot());
        a.process(b"\x1b[?1049h\x1b[2;5Halt screen");
        assert_eq!(a.freeze().snapshot(), a.snapshot());
    }
    #[test]
    fn frozen_screen_ignores_later_output() {
        let mut a = Screen::new(40, 10, 5_000);
        for i in 0..30 {
            a.process(format!("line {i}\r\n").as_bytes());
        }
        let before = a.snapshot();
        let frozen = a.freeze();
        a.process(b"later output\r\n");
        a.resize(50, 12);
        assert_eq!(frozen.snapshot(), before);
        assert_eq!(frozen.size(), (40, 10));
    }
    #[test]
    fn resize_changes_size() {
        let mut s = Screen::new(80, 24, 0);
        s.resize(100, 30);
        assert_eq!(s.size(), (100, 30));
    }
    #[test]
    fn scroll_is_clamped_to_history() {
        let mut s = Screen::new(20, 5, 100);
        for i in 0..12 {
            s.process(format!("{i}\r\n").as_bytes());
        }
        assert_eq!(s.set_scroll(1_000), s.vt().scrollback_len());
    }
}
