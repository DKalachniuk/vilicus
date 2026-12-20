//! Terminal screen model shared by the helper and the client.

mod draw;
mod keys;
mod mouse;
mod screen;
mod text;

pub use draw::{
    DEFAULT_BG, DEFAULT_FG, Rgb, Run, Style, cursor, for_each_run, for_each_visible_run, palette,
    style_of,
};
pub use keys::{Key, Mods, encode_ctrl, encode_key, encode_paste};
pub use mouse::{MouseAction, MouseButton, encode_mouse};
pub use screen::{Frozen, Screen};
pub use text::{Link, Pos, file_at, line_at, link_at, text_between, word_at};
pub use vt100;
