//! How a terminal looks: font, cursor, colours and contrast. The person's settings, and the colour a cell gets.

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Rgb(pub u8, pub u8, pub u8);

/// A colour as a program names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Color {
    /// The ordinary text colour.
    Foreground,
    /// The ordinary background.
    Background,
    /// 0 to 15 are the basic colours, 16 to 255 the fixed ones.
    Indexed(u8),
    Rgb(Rgb),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Theme {
    pub foreground: Rgb,
    pub background: Rgb,
    pub cursor: Rgb,
    pub selection: Rgb,
    /// Black, red, green, yellow, blue, magenta, cyan, white, and their bright forms.
    pub basic: [Rgb; 16],
}

impl Default for Theme {
    /// The colours of Windows Terminal.
    fn default() -> Self {
        Self {
            foreground: Rgb(204, 204, 204),
            background: Rgb(12, 12, 12),
            cursor: Rgb(255, 255, 255),
            selection: Rgb(38, 79, 120),
            basic: [
                Rgb(12, 12, 12),
                Rgb(197, 15, 31),
                Rgb(19, 161, 14),
                Rgb(193, 156, 0),
                Rgb(0, 55, 218),
                Rgb(136, 23, 152),
                Rgb(58, 150, 221),
                Rgb(204, 204, 204),
                Rgb(118, 118, 118),
                Rgb(231, 72, 86),
                Rgb(22, 198, 12),
                Rgb(249, 241, 165),
                Rgb(59, 120, 255),
                Rgb(180, 0, 158),
                Rgb(97, 214, 214),
                Rgb(242, 242, 242),
            ],
        }
    }
}

impl Theme {
    pub fn indexed(&self, index: u8) -> Rgb {
        match index {
            0..=15 => self.basic[usize::from(index)],
            16..=231 => {
                let cube = index - 16;
                let level = |step: u8| if step == 0 { 0 } else { 55 + 40 * step };
                Rgb(level(cube / 36), level(cube / 6 % 6), level(cube % 6))
            }
            _ => {
                let grey = 8 + 10 * (index - 232);
                Rgb(grey, grey, grey)
            }
        }
    }

    pub fn color(&self, color: Color) -> Rgb {
        match color {
            Color::Foreground => self.foreground,
            Color::Background => self.background,
            Color::Indexed(index) => self.indexed(index),
            Color::Rgb(rgb) => rgb,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum CursorShape {
    #[default]
    Block,
    Underline,
    Bar,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Appearance {
    /// Empty for the font of the code editor.
    pub font_family: String,
    pub font_size: f32,
    /// Height of a line in parts of the font's own height.
    pub line_height: f32,
    /// Extra space between cells, in pixels.
    pub letter_spacing: f32,
    pub ligatures: bool,
    /// The cursor until a program asks for another.
    pub cursor: CursorShape,
    pub cursor_blinks: bool,
    /// Bold text in one of the first eight colours gets the bright form.
    pub bold_is_bright: bool,
    /// Text gets at least this contrast with its background, from 1 (as it is) to 21 (black and white).
    pub minimum_contrast: f32,
    pub theme: Theme,
}

impl Default for Appearance {
    fn default() -> Self {
        Self {
            font_family: String::new(),
            font_size: 14.0,
            line_height: 1.0,
            letter_spacing: 0.0,
            ligatures: false,
            cursor: CursorShape::default(),
            cursor_blinks: false,
            bold_is_bright: true,
            minimum_contrast: 4.5,
            theme: Theme::default(),
        }
    }
}

/// What decides the colours of one cell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ink {
    pub foreground: Color,
    pub background: Color,
    pub bold: bool,
    pub dim: bool,
    pub inverse: bool,
    pub hidden: bool,
}

impl Appearance {
    /// The colours to draw a cell with: text and background.
    pub fn colors(&self, ink: Ink) -> (Rgb, Rgb) {
        let foreground = match ink.foreground {
            Color::Indexed(index) if ink.bold && self.bold_is_bright && index < 8 => Color::Indexed(index + 8),
            other => other,
        };
        let (mut text, mut back) = (self.theme.color(foreground), self.theme.color(ink.background));
        if ink.inverse {
            (text, back) = (back, text);
        }
        if ink.hidden {
            return (back, back);
        }
        text = with_contrast(text, back, self.minimum_contrast);
        if ink.dim {
            text = mix(text, back, 0.5);
        }
        (text, back)
    }
}

fn mix(from: Rgb, to: Rgb, part: f32) -> Rgb {
    let channel = |from: u8, to: u8| (f32::from(from) + (f32::from(to) - f32::from(from)) * part).round() as u8;
    Rgb(channel(from.0, to.0), channel(from.1, to.1), channel(from.2, to.2))
}

/// Relative luminance as in WCAG 2.
fn luminance(color: Rgb) -> f32 {
    let channel = |value: u8| {
        let value = f32::from(value) / 255.0;
        if value <= 0.04045 {
            value / 12.92
        } else {
            ((value + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * channel(color.0) + 0.7152 * channel(color.1) + 0.0722 * channel(color.2)
}

/// Contrast as in WCAG 2, from 1 to 21.
pub fn contrast(one: Rgb, other: Rgb) -> f32 {
    let (one, other) = (luminance(one), luminance(other));
    (one.max(other) + 0.05) / (one.min(other) + 0.05)
}

/// `text`, moved towards white or black only as far as the contrast asks.
fn with_contrast(text: Rgb, back: Rgb, wanted: f32) -> Rgb {
    // Box drawing in the colour of its background is meant to be unseen.
    if text == back || contrast(text, back) >= wanted {
        return text;
    }
    let (white, black) = (Rgb(255, 255, 255), Rgb(0, 0, 0));
    let goal = if contrast(white, back) >= contrast(black, back) { white } else { black };
    (1..=10)
        .map(|step| mix(text, goal, step as f32 / 10.0))
        .find(|color| contrast(*color, back) >= wanted)
        .unwrap_or(goal)
}
