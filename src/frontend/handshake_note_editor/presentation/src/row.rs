//! How one line looks. All places are bytes of the whole note.

use std::ops::Range;

use handshake_note_structure::{Block, Colour, Frame, Kind, Line, Piece, Signs, What};

use crate::callouts::{title_of, Rgb};
use crate::look::{flat, Ground, Look, Tone};
use crate::page::Page;
use crate::View;

/// Bytes that are shown as something else, or not at all when `shown` is empty.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Instead {
    pub range: Range<usize>,
    pub shown: String,
}

/// The box of a task. It stands before the text; `range` is its sign, which is hidden.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Check {
    pub range: Range<usize>,
    /// A space for an open task, `x` for a done one; other characters are a state of the person.
    pub status: char,
}

/// The dot with which the colour of a highlight is changed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Swatch {
    /// Where it stands: the colour sign, or nothing behind the opening `==`.
    pub range: Range<usize>,
    pub colour: Option<Colour>,
}

/// Something that another module draws: a picture, a part of a note.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Embed {
    pub range: Range<usize>,
    pub target: String,
    pub text: String,
    /// It is the whole line, so it may stand as a block of its own.
    pub alone: bool,
    /// The cursor is at it, so that its text is shown.
    pub signs: bool,
}

/// A line of a code block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodeRow {
    /// The start of the top-level block and the number of the code in it: a key for [`crate::CodeColours`].
    pub block: usize,
    pub number: usize,
    /// The line of the code, from 0. None: a fence.
    pub line: Option<usize>,
    pub first: bool,
    pub last: bool,
    /// The language, on the first line of the ground.
    pub language: String,
}

/// A box around the line, the outermost first.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FrameLook {
    /// The colour of a callout; None: a quote.
    pub colour: Option<Rgb>,
    /// The line is the first or the last one that is shown of it.
    pub first: bool,
    pub last: bool,
}

/// The look of a line.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Row {
    /// The bytes that it shows, without the line break.
    pub range: Range<usize>,
    pub frames: Vec<FrameLook>,
    /// How deep it stands in lists.
    pub depth: usize,
    /// 1 to 6 for a heading.
    pub heading: Option<u8>,
    pub blank: bool,
    /// Nothing of it is shown, but it keeps a little room: a fence or the line under a heading.
    pub thin: bool,
    /// A line over the whole width instead of text.
    pub rule: bool,
    /// In letters of one width as a whole.
    pub mono: bool,
    /// In order, without overlap.
    pub instead: Vec<Instead>,
    /// In order, without overlap. What is left out looks as the line does.
    pub looks: Vec<(Range<usize>, Look)>,
    /// The bullet or number before the text. Empty: none, or it stands in the text because the cursor is in it.
    pub marker: String,
    pub check: Option<Check>,
    pub swatches: Vec<Swatch>,
    pub embeds: Vec<Embed>,
    pub code: Option<CodeRow>,
    /// The icon of a callout before its title.
    pub icon: Option<String>,
    /// The title of a callout that can be folded, and whether it is open.
    pub open: Option<bool>,
}

/// Puts the look of one line together.
struct Maker<'a, 'b> {
    page: &'a Page<'b>,
    /// Where the block begins in the note.
    start: usize,
    row: Row,
    layers: Vec<(Range<usize>, Look)>,
    /// The cursor is in the line.
    touched: bool,
}

impl Row {
    pub(crate) fn of_line(page: &Page, start: usize, block: &Block, number: usize, line: &Line) -> Self {
        let range = start + line.range.start..start + line.range.end;
        let touched = page.touched(&range);
        let source = page.view == View::Source;
        let depth = if source { 0 } else { line.depth };
        let row = Row { range, depth, blank: line.kind == Kind::Blank, ..Row::default() };
        let mut maker = Maker { page, start, row, layers: Vec::new(), touched };
        if !source {
            maker.frames(block, number, line);
        }
        maker.signs(line);
        maker.kind(block, number, line);
        if !matches!(line.kind, Kind::Code(_) | Kind::Fence(_) | Kind::Properties) {
            maker.pieces(block, line.content..line.range.end);
        }
        maker.done()
    }

    /// A footnote that is written in a sentence, at the end of a reading view.
    pub(crate) fn of_footnote(page: &Page, text: Range<usize>, number: usize) -> Self {
        let row = Row { range: text.clone(), ..Row::default() };
        let mut maker = Maker { page, start: 0, row, layers: Vec::new(), touched: false };
        if let Some((start, block)) = page.note.block_at(text.start) {
            maker.start = start;
            let outer = |piece: &&Piece| start + piece.range.start >= text.start;
            let inside = Block { pieces: block.pieces.iter().filter(outer).cloned().collect(), ..Block::default() };
            maker.pieces(&inside, text.start - start..text.end - start);
        }
        maker.instead(text.start..text.start, format!("{number}. "));
        maker.done()
    }
}

impl Maker<'_, '_> {
    fn is_source(&self) -> bool {
        self.page.view == View::Source
    }

    fn here(&self, range: &Range<usize>) -> Range<usize> {
        self.start + range.start..self.start + range.end
    }

    fn instead(&mut self, range: Range<usize>, shown: String) {
        if !(range.is_empty() && shown.is_empty()) {
            self.row.instead.push(Instead { range, shown });
        }
    }

    fn hide(&mut self, range: Range<usize>) {
        self.instead(range, String::new());
    }

    fn layer(&mut self, range: Range<usize>, look: Look) {
        if !range.is_empty() {
            self.layers.push((range, look));
        }
    }

    fn done(mut self) -> Row {
        self.row.instead.sort_by_key(|one| (one.range.start, !one.range.is_empty(), std::cmp::Reverse(one.range.end)));
        let mut end = 0;
        // What lies in something hidden is hidden with it.
        self.row.instead.retain(|one| {
            let free = one.range.start >= end;
            end = end.max(one.range.end);
            free
        });
        self.row.looks = flat(&self.layers);
        self.row
    }

    fn frames(&mut self, block: &Block, number: usize, line: &Line) {
        let before = number.checked_sub(1).map(|before| &block.lines[before]);
        // The line that is shown after this one, when a folded callout begins here.
        let folded = line.frames.iter().filter_map(|frame| match *frame {
            Frame::Callout(callout) if !self.page.is_open(self.start, block, callout) => Some(block.callouts[callout].lines.end),
            _ => None,
        });
        let next = block.lines.get(folded.fold(number + 1, usize::max));
        for (depth, frame) in line.frames.iter().enumerate() {
            let same = |other: Option<&Line>| other.is_some_and(|other| other.frames.get(depth) == Some(frame));
            let colour = match *frame {
                Frame::Quote => None,
                Frame::Callout(callout) => Some(self.page.types.of(&block.callouts[callout].name).colour),
            };
            self.row.frames.push(FrameLook { colour, first: !same(before), last: !same(next) });
        }
    }

    fn signs(&mut self, line: &Line) {
        let task = line.task().is_some();
        for sign in &line.signs {
            let range = self.here(&sign.range);
            let shown = Look::tone(Tone::Sign);
            if self.is_source() {
                self.layer(range, shown);
                continue;
            }
            // A cursor in the sign, not only behind it, shows it as it is.
            let inside = range.start..range.end.saturating_sub(1).max(range.start);
            let edited = self.page.touched(&inside);
            match &sign.what {
                Signs::Quote | Signs::Heading | Signs::HeadingEnd if !self.touched => self.hide(range),
                Signs::Indent => self.hide(range),
                Signs::Bullet if task && !edited => self.hide(range),
                Signs::Bullet if !edited => {
                    self.row.marker.push('\u{2022}');
                    self.hide(range);
                }
                Signs::Number if !edited => {
                    self.row.marker.push_str(self.page.note.text()[range.clone()].trim());
                    self.hide(range);
                }
                Signs::Task(status) if !edited => {
                    self.row.check = Some(Check { range: range.clone(), status: *status });
                    self.hide(range);
                }
                Signs::Footnote(label) if self.page.view == View::Reading => {
                    let footnotes = self.page.note.footnotes();
                    let same = footnotes.iter().find(|one| !one.label.is_empty() && one.label.eq_ignore_ascii_case(label));
                    let name = same.map_or_else(|| label.clone(), |one| one.number.to_string());
                    self.instead(range, format!("{name}. "));
                }
                // It takes the room before the text that it else stands in.
                Signs::Bullet | Signs::Number => {
                    self.row.depth = self.row.depth.saturating_sub(1);
                    self.layer(range, shown);
                }
                // What stands for it comes with the title.
                Signs::Callout if !self.touched => {}
                _ => self.layer(range, shown),
            }
        }
        if !self.is_source() && matches!(line.task(), Some((_, 'x' | 'X'))) {
            let own = self.start + line.content..self.row.range.end;
            self.layer(own, Look { strike: true, ..Look::tone(Tone::Faint) });
        }
    }

    fn kind(&mut self, block: &Block, number: usize, line: &Line) {
        let own = self.start + line.content..self.row.range.end;
        match line.kind {
            Kind::Heading { level } => self.row.heading = Some(level),
            Kind::HeadingUnderline => self.only_at_cursor(own, self.touched),
            Kind::Rule if self.is_source() || self.touched => self.layer(own, Look::tone(Tone::Sign)),
            Kind::Rule => {
                self.row.rule = true;
                self.hide(own);
            }
            Kind::Table | Kind::Html => self.row.mono = true,
            Kind::Properties => {
                self.row.mono = true;
                self.layer(own, Look::tone(Tone::Faint));
            }
            Kind::Code(code) => self.code(block, code, number),
            Kind::Fence(code) => {
                let of = &block.codes[code];
                let last = (of.lines.end.max(of.lines.start + 1) - usize::from(!of.closed)).min(block.lines.len() - 1);
                let whole = block.lines[of.lines.start - 1].range.start..block.lines[last].range.end;
                let touched = self.page.touched(&self.here(&whole));
                self.only_at_cursor(own, touched);
                self.code(block, code, number);
            }
            Kind::CalloutTitle(callout) => self.title(block, callout, line),
            Kind::Blank | Kind::Text => {}
        }
    }

    fn only_at_cursor(&mut self, own: Range<usize>, touched: bool) {
        if self.is_source() || touched {
            self.layer(own, Look::tone(Tone::Sign));
        } else {
            self.row.thin = true;
            self.hide(own);
        }
    }

    fn code(&mut self, block: &Block, code: usize, number: usize) {
        let of = &block.codes[code];
        // A reading view leaves out the fences.
        let fences = of.fenced && self.page.view != View::Reading;
        let first = of.lines.start - usize::from(fences);
        let last = if fences && of.closed { of.lines.end } else { of.lines.end.max(first + 1) - 1 };
        self.row.mono = true;
        self.row.code = Some(CodeRow {
            block: self.start,
            number: code,
            line: of.lines.contains(&number).then(|| number - of.lines.start),
            first: number == first,
            last: number == last,
            language: if number == first { of.language.clone() } else { String::new() },
        });
    }

    fn title(&mut self, block: &Block, callout: usize, line: &Line) {
        let of = &block.callouts[callout];
        let bold = Look { bold: true, ..Look::default() };
        self.layer(self.start + line.content..self.row.range.end, bold);
        if self.is_source() {
            return;
        }
        self.row.icon = Some(self.page.types.of(&of.name).icon.clone());
        self.row.open = of.open.map(|_| self.page.is_open(self.start, block, callout));
        let sign = line.signs.iter().rfind(|sign| sign.what == Signs::Callout);
        if let Some(sign) = sign.filter(|_| !self.touched).map(|sign| self.here(&sign.range)) {
            let named = of.title.is_empty().then(|| title_of(&of.name));
            self.layer(sign.clone(), bold);
            self.instead(sign, named.unwrap_or_default());
        }
    }

    /// The marked text in `part` of the block.
    fn pieces(&mut self, block: &Block, part: Range<usize>) {
        let cut = |range: &Range<usize>| {
            let start = range.start.clamp(part.start, part.end);
            start..range.end.clamp(start, part.end)
        };
        for piece in &block.pieces {
            if piece.range.start >= part.end {
                break;
            }
            if piece.range.end > part.start {
                let shown = Piece {
                    range: cut(&piece.range),
                    open: cut(&piece.open),
                    close: cut(&piece.close),
                    what: piece.what.clone(),
                };
                let signs = self.is_source() || self.page.touched(&self.here(&piece.range));
                self.piece(shown, signs, piece.range == part);
            }
        }
    }

    /// One piece as far as it is in the line. `signs`: they are shown.
    fn piece(&mut self, piece: Piece, signs: bool, alone: bool) {
        let reading = self.page.view == View::Reading;
        let whole = self.here(&piece.range);
        let look = match &piece.what {
            What::Strong => Look { bold: true, ..Look::default() },
            What::Emphasis => Look { italic: true, ..Look::default() },
            What::Strike => Look { strike: true, ..Look::default() },
            What::Underline => Look { underline: true, ..Look::default() },
            What::Highlight(colour) => Look { ground: Some(Ground::Highlight(*colour)), ..Look::default() },
            What::Code => Look { mono: true, ground: Some(Ground::Code), ..Look::tone(Tone::Code) },
            What::Link { .. } | What::Wiki { .. } | What::Embed { .. } => Look::tone(Tone::Link),
            What::Escape => Look::default(),
            What::Math => return self.layer(whole, Look { mono: true, ..Look::tone(Tone::Code) }),
            What::Tag(_) => return self.layer(whole, Look { ground: Some(Ground::Tag), ..Look::tone(Tone::Tag) }),
            What::Comment if reading => return self.hide(whole),
            What::Comment => return self.layer(whole, Look::tone(Tone::Comment)),
            What::BlockId(_) if reading => return self.hide(whole),
            What::BlockId(_) => return self.layer(whole, Look::tone(Tone::Faint)),
            What::FootnoteName(_) if !signs => return self.footnote(whole),
            What::FootnoteInline if reading => return self.footnote(whole),
            What::FootnoteName(_) | What::FootnoteInline => {
                return self.layer(whole, Look::tone(Tone::Link));
            }
        };
        let (open, close) = (self.here(&piece.open), self.here(&piece.close));
        self.layer(self.here(&piece.inner()), look);
        if let What::Embed { target, text } = piece.what {
            self.row.embeds.push(Embed { range: whole, target, text, alone, signs });
        } else if let (What::Highlight(colour), true, false) = (&piece.what, signs, self.is_source()) {
            if piece.open.len() >= 2 {
                let sign = open.start + 2..open.end;
                self.row.swatches.push(Swatch { range: sign.clone(), colour: *colour });
                self.instead(sign, "   ".to_owned());
            }
        }
        if signs {
            self.layer(open, Look::tone(Tone::Sign));
            self.layer(close, Look::tone(Tone::Sign));
        } else {
            self.hide(open);
            self.hide(close);
        }
    }

    /// The number of a footnote where the text names it.
    fn footnote(&mut self, whole: Range<usize>) {
        let footnotes = self.page.note.footnotes();
        let Some(found) = footnotes.iter().find(|one| one.named.contains(&whole)) else { return };
        let number = format!("[{}]", found.number);
        self.layer(whole.clone(), Look { small: true, ..Look::tone(Tone::Link) });
        self.instead(whole, number);
    }
}
