//! Keyboard encoding: the bytes a terminal sends for special keys, Ctrl+letter and paste.

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Key {
    Enter,
    Tab,
    Backspace,
    Escape,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PageUp,
    PageDown,
    Insert,
    Delete,
    F(u8),
}

#[derive(Clone, Copy, Default, Debug)]
pub struct Mods {
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
}

/// Bytes a terminal sends for a special key. `app_cursor` is `screen.application_cursor()`.
pub fn encode_key(key: Key, m: Mods, app_cursor: bool) -> Vec<u8> {
    let modifier = 1 + m.shift as u8 + 2 * m.alt as u8 + 4 * m.ctrl as u8;
    let csi_letter = |c: char| -> Vec<u8> {
        if modifier > 1 {
            format!("\x1b[1;{modifier}{c}").into_bytes()
        } else if app_cursor {
            format!("\x1bO{c}").into_bytes()
        } else {
            format!("\x1b[{c}").into_bytes()
        }
    };
    let tilde = |n: u8| -> Vec<u8> {
        if modifier > 1 {
            format!("\x1b[{n};{modifier}~")
        } else {
            format!("\x1b[{n}~")
        }
        .into_bytes()
    };
    match key {
        // Shift/Alt+Enter = ESC CR, which Claude Code treats as "new line" in its prompt.
        Key::Enter => {
            if m.shift || m.alt {
                b"\x1b\r".to_vec()
            } else {
                b"\r".to_vec()
            }
        }
        Key::Tab => {
            if m.shift {
                b"\x1b[Z".to_vec()
            } else {
                b"\t".to_vec()
            }
        }
        Key::Backspace => {
            if m.ctrl {
                vec![0x17]
            } else if m.alt {
                b"\x1b\x7f".to_vec()
            } else {
                vec![0x7f]
            }
        }
        Key::Escape => vec![0x1b],
        Key::Up => csi_letter('A'),
        Key::Down => csi_letter('B'),
        Key::Right => csi_letter('C'),
        Key::Left => csi_letter('D'),
        Key::Home => csi_letter('H'),
        Key::End => csi_letter('F'),
        Key::Insert => tilde(2),
        Key::Delete => tilde(3),
        Key::PageUp => tilde(5),
        Key::PageDown => tilde(6),
        // Unmodified always `ESC O P`; else as the arrows (`ESC [ 1 ; modifier P`).
        Key::F(n @ 1..=4) => {
            let c = (b'P' + n - 1) as char;
            if modifier > 1 {
                csi_letter(c)
            } else {
                format!("\x1bO{c}").into_bytes()
            }
        }
        Key::F(n) => {
            let code = match n {
                5 => 15,
                6 => 17,
                7 => 18,
                8 => 19,
                9 => 20,
                10 => 21,
                11 => 23,
                _ => 24,
            };
            tilde(code)
        }
    }
}

/// Ctrl+letter (or `[`, `/`, ...) -> control byte (Ctrl+C = 0x03).
pub fn encode_ctrl(c: char) -> Option<u8> {
    match c.to_ascii_lowercase() {
        c @ 'a'..='z' => Some(c as u8 & 0x1f),
        ' ' | '@' => Some(0),
        '[' => Some(0x1b),
        '\\' => Some(0x1c),
        ']' => Some(0x1d),
        '^' => Some(0x1e),
        '_' | '/' => Some(0x1f),
        _ => None,
    }
}

/// Pasted text, newline-normalised and wrapped when the program asked for bracketed paste.
pub fn encode_paste(text: &str, bracketed: bool) -> Vec<u8> {
    let mut text = text.replace("\r\n", "\r").replace('\n', "\r");
    text.retain(|ch| matches!(ch, '\r' | '\t') || !ch.is_control());
    if bracketed {
        format!("\x1b[200~{text}\x1b[201~").into_bytes()
    } else {
        text.into_bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arrows_follow_cursor_mode() {
        assert_eq!(encode_key(Key::Up, Mods::default(), false), b"\x1b[A");
        assert_eq!(encode_key(Key::Up, Mods::default(), true), b"\x1bOA");
        assert_eq!(
            encode_key(
                Key::Up,
                Mods {
                    ctrl: true,
                    ..Default::default()
                },
                false
            ),
            b"\x1b[1;5A"
        );
    }

    #[test]
    fn special_keys() {
        assert_eq!(
            encode_key(
                Key::Enter,
                Mods {
                    shift: true,
                    ..Default::default()
                },
                false
            ),
            b"\x1b\r"
        );
        assert_eq!(
            encode_key(
                Key::Tab,
                Mods {
                    shift: true,
                    ..Default::default()
                },
                false
            ),
            b"\x1b[Z"
        );
        assert_eq!(encode_key(Key::Backspace, Mods::default(), false), b"\x7f");
        assert_eq!(encode_key(Key::Delete, Mods::default(), false), b"\x1b[3~");
        assert_eq!(encode_key(Key::F(5), Mods::default(), false), b"\x1b[15~");
    }

    #[test]
    fn modifiers_reach_backspace_and_the_first_function_keys() {
        let alt = Mods {
            alt: true,
            ..Default::default()
        };
        let shift = Mods {
            shift: true,
            ..Default::default()
        };
        assert_eq!(encode_key(Key::Backspace, alt, false), b"\x1b\x7f");
        assert_eq!(encode_key(Key::F(1), Mods::default(), false), b"\x1bOP");
        assert_eq!(encode_key(Key::F(1), shift, false), b"\x1b[1;2P");
        assert_eq!(encode_key(Key::F(4), alt, true), b"\x1b[1;3S");
    }

    #[test]
    fn ctrl_punctuation() {
        assert_eq!(encode_ctrl('/'), Some(0x1f));
        assert_eq!(encode_ctrl('_'), Some(0x1f));
        assert_eq!(encode_ctrl('^'), Some(0x1e));
    }

    #[test]
    fn ctrl_letters() {
        assert_eq!(encode_ctrl('c'), Some(3));
        assert_eq!(encode_ctrl('Z'), Some(26));
        assert_eq!(encode_ctrl('1'), None);
    }

    #[test]
    fn paste_normalises_newlines_and_brackets() {
        assert_eq!(encode_paste("a\r\nb\nc", false), b"a\rb\rc");
        assert_eq!(encode_paste("x", true), b"\x1b[200~x\x1b[201~");
        assert_eq!(encode_paste("x\x1b\u{009b}\t\x03y", false), b"x\ty");
        assert_eq!(
            encode_paste("x\x1b\u{009b}\t\x03y", true),
            b"\x1b[200~x\ty\x1b[201~"
        );
    }
}
