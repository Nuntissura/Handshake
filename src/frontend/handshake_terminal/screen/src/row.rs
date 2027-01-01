//! What the screen crate hands out for drawing and reading.

use alacritty_terminal::term::cell::{self, Flags};
use alacritty_terminal::term::color::Colors;
use alacritty_terminal::vte::ansi::{Color as AnsiColor, NamedColor};
use handshake_terminal_appearance::{Color, Ink, Rgb};

/// A cell of the terminal. Lines keep their number while the scrollback is trimmed; only another width of the
/// terminal gives them new ones.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Place {
    pub line: u64,
    pub column: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Width {
    One,
    /// This cell and the next.
    Two,
    /// Belongs to the wide character before it, or is left empty because that one did not fit. Draw only the background.
    Rest,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Underline {
    #[default]
    None,
    Single,
    Double,
    Curl,
    Dotted,
    Dashed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Style {
    pub ink: Ink,
    pub italic: bool,
    pub strikeout: bool,
    pub underline: Underline,
    /// `None` is the colour of the text.
    pub underline_color: Option<Color>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Cell {
    pub ch: char,
    /// Accents and other marks on top of `ch`.
    pub marks: Box<[char]>,
    pub width: Width,
    pub style: Style,
    /// The program gave it a link; see [`crate::Screen::link_at`].
    pub linked: bool,
}

#[derive(Clone, Debug)]
pub struct Row {
    pub cells: Vec<Cell>,
    /// The text goes on in the next line.
    pub wrapped: bool,
}

/// A line of text that may take several rows.
#[derive(Clone, Debug)]
pub struct WholeLine {
    pub text: String,
    pub first: u64,
    pub last: u64,
    /// Where each character starts: byte in `text`, and its cell.
    pub(crate) starts: Vec<(usize, Place)>,
}

impl WholeLine {
    /// The cell of the character that holds this byte of the text.
    pub fn place(&self, byte: usize) -> Place {
        let index = self.starts.partition_point(|(start, _)| *start <= byte);
        index.checked_sub(1).map_or(Place { line: self.first, column: 0 }, |index| self.starts[index].1)
    }

    /// The byte where the character at a cell starts, or the end of the text when it is further on.
    pub fn byte(&self, place: Place) -> usize {
        let index = self.starts.partition_point(|(_, start)| *start < place);
        self.starts.get(index).map_or(self.text.len(), |(byte, _)| *byte)
    }
}

pub(crate) fn rgb(color: alacritty_terminal::vte::ansi::Rgb) -> Rgb {
    Rgb(color.r, color.g, color.b)
}

fn color(color: AnsiColor, changed: &Colors) -> Color {
    let named = match color {
        AnsiColor::Spec(spec) => return Color::Rgb(rgb(spec)),
        AnsiColor::Indexed(index) => {
            return changed[usize::from(index)].map_or(Color::Indexed(index), |c| Color::Rgb(rgb(c)))
        }
        AnsiColor::Named(named) => named,
    };
    let (slot, plain) = match named {
        NamedColor::Background => (named, Color::Background),
        NamedColor::Foreground | NamedColor::BrightForeground | NamedColor::DimForeground | NamedColor::Cursor => {
            (NamedColor::Foreground, Color::Foreground)
        }
        other => {
            let number = other as usize;
            let index = if number < 16 { number } else { number - NamedColor::DimBlack as usize };
            return changed[index].map_or(Color::Indexed(index as u8), |c| Color::Rgb(rgb(c)));
        }
    };
    changed[slot].map_or(plain, |c| Color::Rgb(rgb(c)))
}

pub(crate) fn cell(from: &cell::Cell, changed: &Colors) -> Cell {
    let flags = from.flags;
    let underline = [
        (Flags::UNDERLINE, Underline::Single),
        (Flags::DOUBLE_UNDERLINE, Underline::Double),
        (Flags::UNDERCURL, Underline::Curl),
        (Flags::DOTTED_UNDERLINE, Underline::Dotted),
        (Flags::DASHED_UNDERLINE, Underline::Dashed),
    ];
    Cell {
        ch: if from.c == '\t' { ' ' } else { from.c },
        marks: from.zerowidth().unwrap_or_default().into(),
        width: if flags.contains(Flags::WIDE_CHAR) {
            Width::Two
        } else if flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER) {
            Width::Rest
        } else {
            Width::One
        },
        style: Style {
            ink: Ink {
                foreground: color(from.fg, changed),
                background: color(from.bg, changed),
                bold: flags.contains(Flags::BOLD),
                dim: flags.contains(Flags::DIM),
                inverse: flags.contains(Flags::INVERSE),
                hidden: flags.contains(Flags::HIDDEN),
            },
            italic: flags.contains(Flags::ITALIC),
            strikeout: flags.contains(Flags::STRIKEOUT),
            underline: underline
                .iter()
                .find(|(flag, _)| flags.contains(*flag))
                .map_or(Underline::None, |(_, kind)| *kind),
            underline_color: from.underline_color().map(|c| color(c, changed)),
        },
        linked: from.hyperlink().is_some(),
    }
}
