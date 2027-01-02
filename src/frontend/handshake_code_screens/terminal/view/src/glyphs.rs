use std::collections::HashMap;
use std::rc::Rc;

use handshake_terminal_appearance::Appearance;
use kumihimo_ui::geom::Scale;
use kumihimo_ui::paragraph::{BaseDirection, Paragraph, ParagraphRequest, RunStyle};
use kumihimo_ui::text::{ShapedGlyph, Text, TextError};

use crate::CellSize;

/// Height of a line in parts of the font size, before the person's own line height.
const LINE: f32 = 1.2;
/// Different characters kept; reaching it forgets them all.
const MOST: usize = 8_192;

/// The letters of a cell.
pub(crate) struct Letter {
    pub glyphs: Vec<ShapedGlyph>,
    pub size: f32,
    pub width: f32,
}

/// The shapes of characters in the font and size of a terminal. Keep one for all terminals of a window.
#[derive(Default)]
pub struct Glyphs {
    made_for: Option<(u64, u32, u32, u32, u32)>,
    cell: Option<CellSize>,
    /// Width of a character as the font has it, without rounding.
    advance: f32,
    size: f32,
    letters: HashMap<(char, bool), Rc<Letter>>,
}

fn request(text: &str, size: f32, bold: bool) -> ParagraphRequest<'_> {
    let style = RunStyle { size, weight: if bold { 700 } else { 400 }, mono: true, tnum: false };
    // Programs place every cell themselves, so nothing is turned around here.
    ParagraphRequest { direction: BaseDirection::LeftToRight, ..ParagraphRequest::new(text, style, size * LINE) }
}

fn letter(paragraph: &Paragraph, size: f32) -> Letter {
    let line = paragraph.lines.first();
    let glyphs = line.map(|line| line.runs.iter().flat_map(|run| run.glyphs.iter().copied()).collect());
    let size = line.and_then(|line| line.runs.first()).map_or(size, |run| run.size);
    let width = line.and_then(|line| line.cells.last()).map_or(0.0, |cell| cell.x1);
    Letter { glyphs: glyphs.unwrap_or_default(), size, width }
}

impl Glyphs {
    /// The size of a cell. Call it before drawing; it notices another font, size or scale itself.
    pub fn cell(&mut self, text: &mut Text, look: &Appearance, scale: Scale) -> Result<CellSize, TextError> {
        let scale = scale.get();
        let size = look.font_size.clamp(4.0, 100.0);
        let key = (
            text.epoch(),
            size.to_bits(),
            look.line_height.to_bits(),
            look.letter_spacing.to_bits(),
            scale.to_bits(),
        );
        if let (Some(cell), true) = (self.cell, self.made_for == Some(key)) {
            return Ok(cell);
        }
        let paragraph = text.paragraph(&request("M", size, false))?;
        let line = paragraph.lines.first().ok_or(TextError::NoFace)?;
        let advance = line.cells.last().map_or(0.0, |cell| cell.x1);
        if advance <= 0.0 {
            return Err(TextError::NoFace);
        }
        let whole = |value: f32| (value * scale).round().max(1.0) / scale;
        let height = whole(size * LINE * look.line_height.clamp(0.8, 4.0));
        let cell = CellSize {
            width: whole(advance + look.letter_spacing.clamp(-2.0, 20.0)),
            height,
            baseline: whole(line.baseline + (height - line.height) / 2.0),
        };
        (self.made_for, self.cell, self.advance, self.size) = (Some(key), Some(cell), advance, size);
        self.letters.clear();
        Ok(cell)
    }

    /// A character of one cell or two. Nothing when the text engine refuses it.
    pub(crate) fn letter(&mut self, text: &mut Text, ch: char, marks: &[char], bold: bool) -> Option<Rc<Letter>> {
        if let Some(known) = self.letters.get(&(ch, bold)).filter(|_| marks.is_empty()) {
            return Some(Rc::clone(known));
        }
        let whole: String = std::iter::once(ch).chain(marks.iter().copied()).collect();
        let paragraph = text.paragraph(&request(&whole, self.size, bold)).ok()?;
        let made = Rc::new(letter(&paragraph, self.size));
        if marks.is_empty() {
            if self.letters.len() >= MOST {
                self.letters.clear();
            }
            self.letters.insert((ch, bold), Rc::clone(&made));
        }
        Some(made)
    }

    /// A stretch of plain characters shaped together, for fonts that join some of them. Nothing when the result does
    /// not keep to the cells.
    pub(crate) fn joined(&self, text: &mut Text, run: &str, bold: bool) -> Option<Letter> {
        let paragraph = text.paragraph(&request(run, self.size, bold)).ok()?;
        let mut made = letter(&paragraph, self.size);
        if (made.width - self.advance * run.len() as f32).abs() > 0.5 {
            return None;
        }
        let cell = self.cell?.width;
        for glyph in &mut made.glyphs {
            glyph.x *= cell / self.advance;
        }
        Some(made)
    }
}
