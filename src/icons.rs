//! Lucide icon font (the design's icon set), embedded at build time.
//! Codepoints from lucide-static 0.525.0 font/info.json.

use iced::Font;
use iced::widget::{Text, text};

pub const FONT_BYTES: &[u8] = include_bytes!("../assets/lucide.ttf");
pub const FONT: Font = Font::with_name("lucide");

pub const MIC: char = '\u{e11c}';
pub const MIC_OFF: char = '\u{e11d}';
pub const MONITOR: char = '\u{e121}';
pub const SETTINGS: char = '\u{e245}';
pub const X: char = '\u{e1b2}';
pub const SCAN: char = '\u{e257}';
pub const SQUARE: char = '\u{e16b}';
pub const PAUSE: char = '\u{e132}';
pub const PLAY: char = '\u{e140}';
pub const FOLDER: char = '\u{e0db}';
pub const VOLUME: char = '\u{e1ab}';
pub const SLIDERS: char = '\u{e29a}';
pub const PALETTE: char = '\u{e1dd}';
pub const EYE: char = '\u{e0be}';
pub const EYE_OFF: char = '\u{e0bf}';
pub const ROTATE_CCW: char = '\u{e14c}';

pub fn icon(code: char, size: f32) -> Text<'static> {
    text(code.to_string()).font(FONT).size(size)
}
