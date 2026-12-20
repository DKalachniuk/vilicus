//! Splits console output into chunks that each end in the terminal parser's ground state, so
//! a snapshot taken between two chunks never cuts an escape sequence or a character in half.

/// A held-back tail longer than this is passed on as-is: an unterminated string sequence
/// must not stall the output.
const MAX_HELD: usize = 16 * 1024;

const ESC: u8 = 0x1b;
const BEL: u8 = 0x07;
/// CAN and SUB abort any sequence.
const CAN: u8 = 0x18;
const SUB: u8 = 0x1a;
/// 8-bit String Terminator; ends a DCS in vte.
const ST_8BIT: u8 = 0x9c;

/// Where the parser is, following vte 0.15 (the parser under vt100) closely enough that
/// "ground" here means ground there.
#[derive(Clone, Copy, PartialEq)]
enum State {
    Ground,
    /// Inside a UTF-8 character, this many continuation bytes still to come.
    Utf8(u8),
    Escape,
    EscapeIntermediate,
    Csi,
    /// OSC: ends with BEL or ST (`ESC \`).
    Osc,
    /// DCS: ends with ST.
    Dcs,
    /// SOS, PM and APC: end with ST.
    SosPmApc,
}

fn next(state: State, byte: u8) -> State {
    use State::*;
    match (state, byte) {
        // Anywhere outside ground.
        (Escape | EscapeIntermediate | Csi | Osc | Dcs | SosPmApc, CAN | SUB) => Ground,
        (Escape | EscapeIntermediate | Csi | Osc | Dcs | SosPmApc, ESC) => Escape,

        (Utf8(n), 0x80..=0xbf) => {
            if n > 1 {
                Utf8(n - 1)
            } else {
                Ground
            }
        }
        // Cut-off character: vte prints a replacement and reads this byte afresh.
        (Utf8(_), _) => next(Ground, byte),
        (Ground, ESC) => Escape,
        (Ground, 0xc2..=0xdf) => Utf8(1),
        (Ground, 0xe0..=0xef) => Utf8(2),
        (Ground, 0xf0..=0xf4) => Utf8(3),
        (Ground, _) => Ground,

        (Escape, 0x20..=0x2f) => EscapeIntermediate,
        (Escape, b'[') => Csi,
        (Escape, b']') => Osc,
        (Escape, b'P') => Dcs,
        (Escape, b'X' | b'^' | b'_') => SosPmApc,
        // Final byte, including the `\` of an ST.
        (Escape, 0x30..=0x7e) => Ground,
        (EscapeIntermediate, 0x30..=0x7e) => Ground,
        (Csi, 0x40..=0x7e) => Ground,
        (Osc, BEL) => Ground,
        (Dcs, ST_8BIT) => Ground,
        // Control characters are executed without ending a sequence; everything else
        // continues it.
        (other, _) => other,
    }
}

/// Length of the longest prefix of `buf` (which starts in ground state) that ends in ground
/// state: not inside an escape sequence, string sequence or UTF-8 character. When the rest
/// would be longer than `MAX_HELD`, all of `buf`.
pub fn complete_len(buf: &[u8]) -> usize {
    let mut state = State::Ground;
    let mut complete = 0;
    for (i, &byte) in buf.iter().enumerate() {
        state = next(state, byte);
        if state == State::Ground {
            complete = i + 1;
        }
    }
    if buf.len() - complete > MAX_HELD {
        buf.len()
    } else {
        complete
    }
}

/// Holds back an incomplete trailing sequence until the rest of it arrives.
#[derive(Default)]
pub struct Chunker {
    held: Vec<u8>,
}

impl Chunker {
    /// Adds `bytes` and takes the part that ends in ground state (possibly empty).
    pub fn push(&mut self, bytes: &[u8]) -> Vec<u8> {
        self.held.extend_from_slice(bytes);
        let rest = self.held.split_off(complete_len(&self.held));
        std::mem::replace(&mut self.held, rest)
    }

    /// Takes whatever is still held, at the end of the stream.
    pub fn finish(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.held)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vilicus_term::{Screen, vt100::Color};

    #[test]
    fn plain_text_passes_through() {
        assert_eq!(complete_len(b""), 0);
        assert_eq!(complete_len(b"hello\r\n"), 7);
    }

    #[test]
    fn complete_sequences_pass_through() {
        for seq in [
            &b"\x1b[31mX\x1b[0m"[..],
            b"\x1b[?25l",
            b"\x1b]0;title\x07",
            b"\x1b]0;title\x1b\\",
            b"\x1b(B",
            b"\x1b7",
            b"\x1bP1$r0m\x1b\\",
            b"\x1b_payload\x1b\\",
            "\u{273b} done".as_bytes(),
        ] {
            assert_eq!(complete_len(seq), seq.len(), "{seq:?}");
        }
    }

    #[test]
    fn lone_trailing_esc_is_held() {
        assert_eq!(complete_len(b"ab\x1b"), 2);
    }

    #[test]
    fn esc_with_intermediate_is_held_until_its_final_byte() {
        assert_eq!(complete_len(b"ab\x1b("), 2);
        assert_eq!(complete_len(b"ab\x1b(B"), 5);
    }

    #[test]
    fn split_csi_is_held() {
        // A control character inside a CSI is executed without ending it.
        for tail in [
            &b"\x1b["[..],
            b"\x1b[3",
            b"\x1b[12;5",
            b"\x1b[?25",
            b"\x1b[3\r",
        ] {
            let buf = [&b"ab"[..], tail].concat();
            assert_eq!(complete_len(&buf), 2, "{tail:?}");
        }
    }

    #[test]
    fn split_osc_is_held_until_bel_or_st() {
        assert_eq!(complete_len(b"x\x1b]0;tit"), 1);
        let bel = b"x\x1b]0;title\x07";
        assert_eq!(complete_len(bel), bel.len());
        // The ESC that starts the ST.
        assert_eq!(complete_len(b"x\x1b]0;title\x1b"), 1);
        let st = b"x\x1b]0;title\x1b\\";
        assert_eq!(complete_len(st), st.len());
    }

    #[test]
    fn dcs_sos_pm_apc_are_held_until_st() {
        for start in [&b"\x1bP1$r"[..], b"\x1bX", b"\x1b^", b"\x1b_"] {
            let open = [&b"x"[..], start, b"data"].concat();
            assert_eq!(complete_len(&open), 1, "{start:?}");
            // BEL ends only OSC.
            let bel = [&open[..], b"\x07"].concat();
            assert_eq!(complete_len(&bel), 1, "{start:?}");
            let closed = [&open[..], b"\x1b\\"].concat();
            assert_eq!(complete_len(&closed), closed.len(), "{start:?}");
        }
    }

    #[test]
    fn split_utf8_is_held() {
        for ch in ["\u{e9}", "\u{273b}", "\u{1f600}"] {
            let bytes = ch.as_bytes();
            for cut in 1..bytes.len() {
                let buf = [&b"a"[..], &bytes[..cut]].concat();
                assert_eq!(complete_len(&buf), 1, "{ch} cut at {cut}");
            }
            let whole = [&b"a"[..], bytes].concat();
            assert_eq!(complete_len(&whole), whole.len(), "{ch}");
        }
    }

    #[test]
    fn invalid_utf8_does_not_stall() {
        assert_eq!(complete_len(b"a\xe2A"), 3);
        assert_eq!(complete_len(b"\x9c"), 1);
    }

    #[test]
    fn cancel_ends_a_sequence() {
        assert_eq!(complete_len(b"\x1b[3\x18"), 4);
        assert_eq!(complete_len(b"\x1b]0;t\x1a"), 6);
    }

    #[test]
    fn overlong_tail_is_flushed() {
        let mut buf = b"x\x1b]0;".to_vec();
        // A tail of exactly MAX_HELD bytes is still held...
        buf.resize(1 + MAX_HELD, b'a');
        assert_eq!(complete_len(&buf), 1);
        // ...one more and everything goes.
        buf.push(b'a');
        assert_eq!(complete_len(&buf), buf.len());
    }

    #[test]
    fn chunker_holds_back_and_finishes() {
        let mut c = Chunker::default();
        assert_eq!(c.push(b"ab\x1b[3"), b"ab");
        assert_eq!(c.push(b"1mX\x1b"), b"\x1b[31mX");
        assert_eq!(c.finish(), b"\x1b");
        assert!(c.finish().is_empty());
    }

    #[test]
    fn snapshot_between_halves_of_a_sequence_matches_the_stream() {
        // Without hold-back the server's parser is inside `ESC[3` when the snapshot is taken,
        // the new viewer's parser is not, and it prints the rest of the sequence as text.
        let mut server = Screen::new(20, 5, 100);
        server.process(b"\x1b[3");
        let mut viewer = Screen::from_snapshot(20, 5, 100, &server.snapshot());
        server.process(b"1mX");
        viewer.process(b"1mX");
        assert_ne!(viewer.vt().contents(), server.vt().contents());

        // With hold-back the screen never sees the partial bytes.
        let mut chunker = Chunker::default();
        let mut server = Screen::new(20, 5, 100);
        server.process(&chunker.push(b"\x1b[3"));
        let mut viewer = Screen::from_snapshot(20, 5, 100, &server.snapshot());
        let rest = chunker.push(b"1mX");
        server.process(&rest);
        viewer.process(&rest);
        assert_eq!(server.vt().contents().trim(), "X");
        assert_eq!(viewer.vt().contents(), server.vt().contents());
        assert_eq!(viewer.vt().cell(0, 0).unwrap().fgcolor(), Color::Idx(1));
    }
}
