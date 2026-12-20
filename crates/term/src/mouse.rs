//! Mouse reports for programs that turned on xterm mouse tracking (Claude Code does, for its
//! clickable UI). The program chooses what to receive (`MouseProtocolMode`) and how it is
//! encoded (`MouseProtocolEncoding`); `vt100` tracks both from the program's output.

use vt100::{MouseProtocolEncoding, MouseProtocolMode};

use crate::Mods;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MouseButton {
    Left,
    Middle,
    Right,
    WheelUp,
    WheelDown,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MouseAction {
    Press(MouseButton),
    Release(MouseButton),
    /// The pointer moved while this button is held.
    Drag(MouseButton),
    /// The pointer moved with no button held.
    Move,
}

/// Bytes reporting `action` at zero-based `col`/`row`, or `None` when the program didn't ask
/// for this kind of event (or the position can't be encoded).
pub fn encode_mouse(
    action: MouseAction,
    col: u16,
    row: u16,
    mods: Mods,
    mode: MouseProtocolMode,
    encoding: MouseProtocolEncoding,
) -> Option<Vec<u8>> {
    let wanted = match (mode, action) {
        (MouseProtocolMode::None, _) => false,
        (_, MouseAction::Press(_)) => true,
        (MouseProtocolMode::Press, _) => false,
        (_, MouseAction::Release(b)) => !matches!(b, MouseButton::WheelUp | MouseButton::WheelDown),
        (MouseProtocolMode::PressRelease, _) => false,
        (_, MouseAction::Drag(_)) => true,
        (MouseProtocolMode::ButtonMotion, MouseAction::Move) => false,
        (MouseProtocolMode::AnyMotion, MouseAction::Move) => true,
    };
    if !wanted {
        return None;
    }

    let button_code = |b: MouseButton| match b {
        MouseButton::Left => 0,
        MouseButton::Middle => 1,
        MouseButton::Right => 2,
        MouseButton::WheelUp => 64,
        MouseButton::WheelDown => 65,
    };
    let sgr = encoding == MouseProtocolEncoding::Sgr;
    let mut code: u32 = match action {
        MouseAction::Press(b) => button_code(b),
        // Only SGR says which button was released; the older encodings use 3.
        MouseAction::Release(b) => {
            if sgr {
                button_code(b)
            } else {
                3
            }
        }
        MouseAction::Drag(b) => button_code(b) + 32,
        MouseAction::Move => 3 + 32,
    };
    // X10 mode (press only) carries no modifiers.
    if mode != MouseProtocolMode::Press {
        code += 4 * mods.shift as u32 + 8 * mods.alt as u32 + 16 * mods.ctrl as u32;
    }
    let (x, y) = (u32::from(col) + 1, u32::from(row) + 1);

    match encoding {
        MouseProtocolEncoding::Sgr => {
            let end = if matches!(action, MouseAction::Release(_)) {
                'm'
            } else {
                'M'
            };
            Some(format!("\x1b[<{code};{x};{y}{end}").into_bytes())
        }
        MouseProtocolEncoding::Default => {
            // One byte per value, offset by 32: positions beyond 223 can't be expressed.
            let byte = |v: u32| u8::try_from(v + 32).ok();
            Some(vec![0x1b, b'[', b'M', byte(code)?, byte(x)?, byte(y)?])
        }
        MouseProtocolEncoding::Utf8 => {
            // Like Default, but each value is a UTF-8 encoded character (up to 2015).
            let mut out = b"\x1b[M".to_vec();
            for v in [code, x, y] {
                let ch = char::from_u32(v + 32).filter(|_| v + 32 < 2048)?;
                out.extend(ch.to_string().as_bytes());
            }
            Some(out)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use MouseAction::*;
    use MouseButton::*;
    use MouseProtocolEncoding as Enc;
    use MouseProtocolMode as Mode;

    fn none() -> Mods {
        Mods::default()
    }

    #[test]
    fn sgr_press_and_release_name_the_button_and_one_based_cell() {
        let m = Mode::PressRelease;
        assert_eq!(
            encode_mouse(Press(Left), 4, 2, none(), m, Enc::Sgr),
            Some(b"\x1b[<0;5;3M".to_vec())
        );
        assert_eq!(
            encode_mouse(Release(Left), 4, 2, none(), m, Enc::Sgr),
            Some(b"\x1b[<0;5;3m".to_vec())
        );
        assert_eq!(
            encode_mouse(Press(Right), 0, 0, none(), m, Enc::Sgr),
            Some(b"\x1b[<2;1;1M".to_vec())
        );
    }

    #[test]
    fn wheel_is_buttons_64_and_65_without_release() {
        let m = Mode::PressRelease;
        assert_eq!(
            encode_mouse(Press(WheelUp), 9, 9, none(), m, Enc::Sgr),
            Some(b"\x1b[<64;10;10M".to_vec())
        );
        assert_eq!(
            encode_mouse(Press(WheelDown), 9, 9, none(), m, Enc::Sgr),
            Some(b"\x1b[<65;10;10M".to_vec())
        );
        assert_eq!(
            encode_mouse(Release(WheelUp), 9, 9, none(), m, Enc::Sgr),
            None
        );
    }

    #[test]
    fn modifiers_add_shift_4_alt_8_ctrl_16() {
        let ctrl = Mods {
            ctrl: true,
            ..Mods::default()
        };
        let all = Mods {
            shift: true,
            alt: true,
            ctrl: true,
        };
        assert_eq!(
            encode_mouse(Press(Left), 0, 0, ctrl, Mode::PressRelease, Enc::Sgr),
            Some(b"\x1b[<16;1;1M".to_vec())
        );
        assert_eq!(
            encode_mouse(Press(Left), 0, 0, all, Mode::PressRelease, Enc::Sgr),
            Some(b"\x1b[<28;1;1M".to_vec())
        );
        // X10 (press only) has no modifiers.
        assert_eq!(
            encode_mouse(Press(Left), 0, 0, ctrl, Mode::Press, Enc::Sgr),
            Some(b"\x1b[<0;1;1M".to_vec())
        );
    }

    #[test]
    fn the_mode_decides_which_events_are_reported() {
        let at = |a, m| encode_mouse(a, 1, 1, none(), m, Enc::Sgr).is_some();
        assert!(!at(Press(Left), Mode::None));
        assert!(at(Press(Left), Mode::Press));
        assert!(!at(Release(Left), Mode::Press));
        assert!(at(Release(Left), Mode::PressRelease));
        assert!(!at(Drag(Left), Mode::PressRelease));
        assert!(at(Drag(Left), Mode::ButtonMotion));
        assert!(!at(Move, Mode::ButtonMotion));
        assert!(at(Move, Mode::AnyMotion));
        assert_eq!(
            encode_mouse(Drag(Left), 1, 1, none(), Mode::ButtonMotion, Enc::Sgr),
            Some(b"\x1b[<32;2;2M".to_vec())
        );
        assert_eq!(
            encode_mouse(Move, 1, 1, none(), Mode::AnyMotion, Enc::Sgr),
            Some(b"\x1b[<35;2;2M".to_vec())
        );
    }

    #[test]
    fn default_encoding_is_offset_bytes_with_release_as_3() {
        let m = Mode::PressRelease;
        assert_eq!(
            encode_mouse(Press(Left), 4, 2, none(), m, Enc::Default),
            Some(vec![0x1b, b'[', b'M', 32, 37, 35])
        );
        assert_eq!(
            encode_mouse(Release(Right), 4, 2, none(), m, Enc::Default),
            Some(vec![0x1b, b'[', b'M', 35, 37, 35])
        );
        // Column 223 (zero-based 222) is the last one a byte can carry.
        assert!(encode_mouse(Press(Left), 222, 0, none(), m, Enc::Default).is_some());
        assert_eq!(
            encode_mouse(Press(Left), 223, 0, none(), m, Enc::Default),
            None
        );
    }

    #[test]
    fn utf8_encoding_carries_large_positions_as_characters() {
        let got = encode_mouse(Press(Left), 299, 0, none(), Mode::PressRelease, Enc::Utf8);
        let mut want = b"\x1b[M ".to_vec();
        want.extend("\u{14c}".as_bytes()); // 300 + 32 = 332
        want.push(b'!');
        assert_eq!(got, Some(want));
    }
}
