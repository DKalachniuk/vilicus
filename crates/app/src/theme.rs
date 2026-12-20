//! Colours and sizes shared by the UI.

pub type Rgb = [u8; 3];

pub const WINDOW_BG: Rgb = [18, 18, 22];
pub const SIDEBAR_BG: Rgb = [24, 25, 30];
pub const ITEM_HOVER: Rgb = [34, 36, 44];
pub const ITEM_SELECTED: Rgb = [44, 46, 58];
pub const ACCENT: Rgb = [124, 108, 242];
pub const TEXT: Rgb = [230, 230, 235];
pub const TEXT_DIM: Rgb = [140, 142, 152];
pub const RUNNING: Rgb = [80, 200, 120];
pub const EXITED: Rgb = [120, 120, 128];
pub const WARNING: Rgb = [230, 170, 60];
/// The terminal's default background: cells with it are not filled.
pub const TERM_BG: Rgb = vilicus_term::DEFAULT_BG;
/// Room for the title and toolbar at the narrowest expanded width.
pub const SIDEBAR_MIN_WIDTH: f32 = 224.0;
pub const SIDEBAR_WIDTH: f32 = 260.0;
/// The sidebar folded to a rail.
pub const RAIL_WIDTH: f32 = 44.0;
pub const HEADER_HEIGHT: f32 = 44.0;
pub const TERM_PADDING: f32 = 10.0;
pub const TERM_FONT_SIZE: f32 = 14.0;
pub const CORNER_RADIUS: f32 = 8.0;

pub fn color(rgb: Rgb) -> eframe::egui::Color32 {
    eframe::egui::Color32::from_rgb(rgb[0], rgb[1], rgb[2])
}
