use std::ops::Range;
use std::sync::Arc;

use document_state::Actor;
use handshake_code_editor_selection::lines::{line_end, line_of, line_start, line_text, seen_column};
use handshake_code_editor_selection::{LineColumn, Selections};
use handshake_code_editor_text_input::Composition;
use handshake_code_editor_typing::{copy_text, Applied, Command, Place, Rules, Typing};
use handshake_code_editor_view_model::caret_view::{scroll_to_show, CaretView};
use handshake_code_editor_view_model::row_moves::{page, RowMove, RowMoves};
use handshake_code_editor_view_model::visual_rows::{RowInputs, VisualRowIndex};
use handshake_code_structure::folding::{FoldRegion, FoldSet};
use handshake_text_heights::{Heights, Special};
use handshake_text_mechanics::buffer::TextBuffer;
use handshake_text_mechanics::cursor::{Cursor, MoveDir};
use handshake_text_mechanics::word_wrap::WrapConfig;

use crate::brackets::{Bracket, Brackets};
use crate::document::TextDocument;
use crate::folds::{self, Did, ViewFolds};
use crate::rows::Row;

/// Where a long line goes on in the next row.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Wrap {
    /// It goes on to the right.
    #[default]
    Off,
    /// At the edge of the area.
    Window,
    /// After this many letters, also when the area is narrower.
    Column(usize),
    /// After this many letters, or at the edge of a narrower area.
    Bounded(usize),
}

/// The cursors of one pane on a document, and which rows it shows. Sizes are in logical pixels.
///
/// The rows here are for letters of one width. A pane with rows of its own, as of a note, moves over them itself and
/// tells the new places with [`Self::move_heads`].
pub struct TextView {
    document: Arc<TextDocument>,
    /// The revision that the cursors belong to.
    seen: u64,
    selections: Selections,
    typing: Typing,
    rows: VisualRowIndex,
    folds: ViewFolds,
    /// The text that the rows were laid out for.
    laid_out: TextBuffer,
    hidden: Vec<Range<usize>>,
    row_moves: RowMoves,
    caret_view: CaretView,
    /// Rows that stay in sight above and below a caret that moved.
    around_caret: usize,
    read_only: bool,
    wrap: Wrap,
    /// The person turned the wrapping around for this view.
    wrap_turned: bool,
    scroll_beyond: bool,
    /// Where a block began that is being dragged.
    block: Option<LineColumn>,
    brackets: Brackets,
    size: (f32, f32),
    glyph: f32,
    line: f32,
    scroll_y: f32,
    /// Lines with room above them, in order, and that room.
    rooms: Vec<(usize, f32)>,
    room_below: f32,
    heights: Heights,
    /// What the heights were made for; `None`: make them again.
    placed: Option<(u64, Option<usize>, f32)>,
}

impl TextView {
    pub fn new(document: Arc<TextDocument>) -> Self {
        let (text, seen) = document.text();
        let folds = ViewFolds::default();
        let inputs = RowInputs {
            buffer_revision: seen,
            wrap: WrapConfig { enabled: false, wrap_column: None, viewport_width_px: 0.0 },
            glyph_width: 1.0,
        };
        let rows = VisualRowIndex::build(inputs, &text, folds.set());
        let heights = Heights::new(1.0, rows.total_rows(), &[], 0.0);
        Self {
            document,
            seen,
            selections: Selections::new(),
            typing: Typing::default(),
            rows,
            folds,
            laid_out: text,
            hidden: Vec::new(),
            row_moves: RowMoves::default(),
            caret_view: CaretView::default(),
            around_caret: 0,
            read_only: false,
            wrap: Wrap::Off,
            wrap_turned: false,
            scroll_beyond: true,
            block: None,
            brackets: Brackets::default(),
            size: (0.0, 0.0),
            glyph: 1.0,
            line: 1.0,
            scroll_y: 0.0,
            rooms: Vec::new(),
            room_below: 0.0,
            heights,
            placed: None,
        }
    }

    pub fn document(&self) -> &Arc<TextDocument> {
        &self.document
    }

    /// Takes over what others changed, and lays out the rows that changed.
    fn sync(&mut self) -> TextBuffer {
        let before = self.rows.revision();
        let buffer = {
            let buffer = self.document.buffer();
            self.document.follow(&mut self.seen, &mut self.selections, &mut self.typing, &buffer);
            buffer.clone()
        };
        self.move_folds(before, &buffer);
        let inputs = RowInputs {
            buffer_revision: self.seen,
            wrap: self.wrap_config(),
            glyph_width: self.glyph,
        };
        self.rows.update(inputs, &buffer, self.folds.set());
        self.laid_out = buffer.clone();
        let now = Some((self.seen, inputs.columns(), self.line));
        if self.placed != now {
            self.placed = now;
            self.place_rows(&buffer);
        }
        buffer
    }

    fn folds_changed(&mut self) {
        self.rows.folds_changed();
        self.placed = None;
    }

    fn place_rows(&mut self, buffer: &TextBuffer) {
        // A folded line is not there, so its room is not either.
        let shown = self.rooms.iter().filter(|(line, _)| *line < buffer.len_lines() && self.folds.shown_line(*line) == *line);
        let special: Vec<Special> = shown
            .map(|(line, room)| Special {
                row: self.rows.row_of(line_start(*line, buffer), buffer),
                room_above: *room,
                height: self.line,
            })
            .collect();
        self.heights = Heights::new(self.line, self.rows.total_rows(), &special, self.room_below);
    }

    /// Room above lines, each with its height, for what is no text: old lines, a message. A line has one room, with the
    /// height of all that stands there. They stay with their lines until other ones are given.
    pub fn set_rooms(&mut self, mut rooms: Vec<(usize, f32)>, room_below: f32) {
        rooms.sort_by_key(|(line, _)| *line);
        rooms.dedup_by(|next, kept| {
            let same = next.0 == kept.0;
            if same {
                kept.1 += next.1;
            }
            same
        });
        if (&self.rooms, self.room_below) != (&rooms, room_below) {
            (self.rooms, self.room_below, self.placed) = (rooms, room_below, None);
        }
    }

    /// Where the rows stand, as of the last [`Self::lay_out`] or [`Self::rows`].
    pub fn heights(&self) -> &Heights {
        &self.heights
    }

    fn wrap_config(&self) -> WrapConfig {
        let column = match self.wrap_now() {
            Wrap::Off | Wrap::Window => None,
            Wrap::Column(column) => Some(column),
            Wrap::Bounded(column) => Some(column.min((self.size.0 / self.glyph) as usize)),
        };
        WrapConfig { enabled: self.wraps(), wrap_column: column, viewport_width_px: self.size.0 }
    }

    /// The folds keep their lines when lines come or go before them.
    fn move_folds(&mut self, before: u64, buffer: &TextBuffer) {
        let (old, new) = (self.laid_out.len_lines(), buffer.len_lines());
        if before == self.seen || old == new {
            return;
        }
        let changes = self.document.changes_since(before).unwrap_or_default();
        let first = changes.iter().flat_map(|change| change.edits.iter()).map(|edit| edit.start).min().unwrap_or(0);
        let line = line_of(first.min(self.laid_out.len_bytes()), &self.laid_out);
        let by = new as isize - old as isize;
        self.folds.lines_moved(line, by);
        for room in self.rooms.iter_mut().filter(|room| room.0 > line) {
            room.0 = room.0.saturating_add_signed(by).max(line);
        }
        self.folds_changed();
    }

    /// Looks for what can be folded in the text of now.
    fn find_folds(&mut self, buffer: &TextBuffer) {
        if !self.folds.is_late(self.seen) {
            return;
        }
        let Some((language, tree)) = self.document.structure(self.seen) else { return };
        if self.folds.find(self.seen, buffer, language, tree) {
            self.folds_changed();
        }
    }

    /// Something of the view is still being made on another thread: draw again soon.
    pub fn is_waiting(&self) -> bool {
        self.folds.is_late(self.seen) || self.brackets.is_late(self.seen)
    }

    // What is shown.

    /// The size of the area for the text, and of a letter and a row in it. Before each frame; it also scrolls to a
    /// cursor that moved, and then says so: the pane scrolls sideways itself.
    pub fn lay_out(&mut self, size: (f32, f32), glyph: f32, row: f32) -> bool {
        (self.size, self.glyph, self.line) = (size, glyph.max(1.0), row.max(1.0));
        let buffer = self.sync();
        self.find_folds(&buffer);
        let shows = self.caret_view.take(self.caret());
        if shows && self.folds.reveal(line_of(self.caret(), &buffer)) {
            self.folds_changed();
        }
        self.sync();
        if shows {
            let top = self.heights.place(self.row_of(self.caret(), &buffer)).1 as f32;
            if let Some(to) = scroll_to_show(self.scroll_y, self.size.1, top, top + self.line, self.around_caret as f32 * self.line) {
                self.scroll_y = to;
            }
        }
        self.scroll(0.0);
        shows
    }

    pub fn total_rows(&self) -> usize {
        self.rows.total_rows()
    }

    /// The rows in sight, and where the first one begins: 0, a little above the area, or below the room above it.
    pub fn rows(&mut self) -> (Vec<Row>, f32) {
        let buffer = self.sync();
        let shown = self.heights.in_view(f64::from(self.scroll_y), self.size.1);
        let first = self.heights.place(shown.start).1 - f64::from(self.scroll_y);
        let window = self.rows.window(shown, &buffer);
        let rows = window.rows.iter().enumerate().map(|(index, row)| {
            let end = line_end(row.logical_line, &buffer);
            let range = row.byte_start..end.clamp(row.byte_start, row.byte_end);
            let is_first = row.wrap_index == 0;
            let fold = self.folds.set().region_starting_at(row.logical_line).filter(|_| is_first).map(|region| region.folded);
            Row {
                number: window.first_row + index,
                line: row.logical_line,
                is_first,
                text: buffer.byte_slice_to_string(range.clone()),
                goes_on: range.end < end,
                range,
                fold,
            }
        });
        (rows.collect(), first as f32)
    }

    fn row_of(&self, at: usize, buffer: &TextBuffer) -> usize {
        self.rows.row_of(at, buffer).saturating_sub(usize::from(self.at_row_end(at)))
    }

    /// Whether the cursor at `head` is shown at the end of a row that goes on in the next one.
    pub fn at_row_end(&self, head: usize) -> bool {
        self.row_moves.ends_row(head, &self.selections.cursors, self.rows.revision())
    }

    /// How far the text is scrolled, and how far it can be.
    pub fn scrolled(&self) -> (f32, f32) {
        let furthest = match self.scroll_beyond {
            true => self.heights.place(self.heights.rows().saturating_sub(1)).0 as f32,
            false => (self.heights.total() as f32 - self.size.1).max(0.0),
        };
        (self.scroll_y, furthest)
    }

    pub fn set_around_caret(&mut self, rows: usize) {
        self.around_caret = rows;
    }

    /// Whether the last row can go up to the top, or only to the foot of the area.
    pub fn set_scroll_beyond(&mut self, beyond: bool) {
        self.scroll_beyond = beyond;
        self.scroll(0.0);
    }

    pub fn scroll(&mut self, by: f32) {
        self.scroll_y = (self.scroll_y + by).clamp(0.0, self.scrolled().1);
    }

    /// Whether a cursor moved that the pane has not shown yet; asking answers it. For a pane that scrolls itself.
    pub fn take_show_caret(&mut self) -> bool {
        self.caret_view.take(self.caret())
    }

    pub fn wraps(&self) -> bool {
        self.wrap_now() != Wrap::Off
    }

    fn wrap_now(&self) -> Wrap {
        match (self.wrap_turned, self.wrap) {
            (false, wrap) => wrap,
            (true, Wrap::Off) => Wrap::Window,
            (true, _) => Wrap::Off,
        }
    }

    /// How it is by the settings. The command `toggle_word_wrap` turns that around until the setting changes.
    pub fn set_wrap(&mut self, wrap: Wrap) {
        if self.wrap != wrap {
            (self.wrap, self.wrap_turned) = (wrap, false);
            self.caret_view.ask();
        }
    }

    /// The brackets in `range` that are code. Those of a large text come later: see [`Self::is_waiting`].
    pub fn brackets(&mut self, range: Range<usize>) -> Vec<Bracket> {
        self.find_brackets();
        self.brackets.within(range).to_vec()
    }

    /// The pair of brackets that the primary caret touches, the opening one first. With `around` also the innermost pair
    /// around it when it touches none. `None` while text is selected.
    pub fn bracket_pair(&mut self, around: bool) -> Option<[usize; 2]> {
        self.find_brackets();
        let primary = self.selections.cursors.primary();
        (!primary.is_selection()).then(|| self.brackets.pair(primary.head, around)).flatten()
    }

    fn find_brackets(&mut self) {
        let buffer = self.sync();
        let before = self.brackets.placed_for();
        if before != self.seen {
            let changes = self.document.changes_since(before);
            let edits = changes.map(|changes| changes.iter().flat_map(|change| change.edits.to_vec()).collect::<Vec<_>>());
            self.brackets.follow(self.seen, edits.as_deref());
        }
        self.brackets.find(self.seen, &buffer, self.document.structure(self.seen));
    }

    /// The places in `range` that read like the word at the primary caret, with that word itself, or like the selected
    /// text, without that text itself.
    pub fn same_words(&mut self, range: Range<usize>) -> Vec<Range<usize>> {
        let buffer = self.sync();
        self.selections.same_text(range, &buffer)
    }

    /// The regions that can be folded, from who knows them better than the text itself, as for a note. From then on they
    /// are not looked for here. One that was folded and begins at the same line stays so.
    pub fn set_folds(&mut self, regions: Vec<FoldRegion>) {
        self.folds.give(regions);
        self.folds_changed();
    }

    pub fn folds(&self) -> &FoldSet {
        self.folds.set()
    }

    /// Folds or unfolds the region that begins at `line`.
    pub fn toggle_fold(&mut self, line: usize) {
        if self.folds.toggle(line) {
            self.leave_folded();
        }
    }

    /// A cursor in lines that were folded goes to the end of the line that is left of them.
    fn leave_folded(&mut self) {
        self.folds_changed();
        let buffer = self.sync();
        let place = |at: usize| {
            let line = line_of(at, &buffer);
            let shown = self.folds.shown_line(line);
            if shown == line { at } else { line_end(shown, &buffer) }
        };
        let cursors = self.selections.cursors.cursors();
        if cursors.iter().all(|cursor| place(cursor.head) == cursor.head) {
            return;
        }
        let moved = cursors.iter().map(|cursor| match place(cursor.head) {
            head if head == cursor.head => *cursor,
            head => Cursor::caret(head),
        });
        let moved = moved.collect();
        self.selections.cursors.set_cursors(moved, &buffer);
        self.moved();
    }

    fn run_fold(&mut self, name: &str) -> bool {
        let buffer = self.sync();
        self.find_folds(&buffer);
        let cursors = &self.selections.cursors;
        let primary = cursors.primary();
        let selected = line_of(primary.min(), &buffer)..=line_of(primary.max(), &buffer);
        let lines: Vec<usize> = cursors.cursors().iter().map(|cursor| line_of(cursor.head, &buffer)).collect();
        match self.folds.run(name, line_of(primary.head, &buffer), selected, &lines) {
            None => return false,
            Some(Did::Nothing) => {}
            Some(Did::Folded) => self.leave_folded(),
            Some(Did::Goes(line)) => self.set_selections(vec![Cursor::caret(line_start(line, &buffer))]),
        }
        true
    }

    /// Stretches that are not shown, in order, such as the marks of a note. The cursors step over them.
    pub fn set_hidden(&mut self, hidden: Vec<Range<usize>>) {
        self.hidden = hidden;
    }

    /// Nothing that a person or a model does in this view changes the text. Selecting and copying work.
    pub fn set_read_only(&mut self, read_only: bool) {
        self.read_only = read_only;
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// What closes by itself and how lines are indented.
    pub fn rules(&mut self) -> &mut Rules {
        &mut self.typing.rules
    }

    /// Typed text replaces what stands behind the caret.
    pub fn overtypes(&self) -> bool {
        self.typing.overtype
    }

    // The cursors.

    pub fn selections(&self) -> &Selections {
        &self.selections
    }

    /// Several at once, such as the stops of a snippet.
    pub fn set_selections(&mut self, cursors: Vec<Cursor>) {
        if cursors.is_empty() {
            return;
        }
        let buffer = self.sync();
        self.selections.cursors.set_cursors(cursors, &buffer);
        self.moved();
    }

    /// The place of the primary cursor in bytes.
    pub fn caret(&self) -> usize {
        self.selections.cursors.primary().head
    }

    /// Moves every cursor to its place in `heads`, which are in the order of the cursors. `extend` keeps the anchors.
    pub fn move_heads(&mut self, heads: &[usize], extend: bool) {
        let cursors = self.selections.cursors.cursors().iter().zip(heads);
        let moved = cursors.map(|(cursor, head)| Cursor::selection(if extend { cursor.anchor } else { *head }, *head));
        self.set_selections(moved.collect());
    }

    /// Goes to a line and column, both counted from 0. A place beyond the text becomes the nearest one.
    pub fn go_to(&mut self, line: usize, column: usize) {
        let buffer = self.sync();
        let line = line.min(buffer.len_lines().saturating_sub(1));
        let (start, end) = (line_start(line, &buffer), line_end(line, &buffer));
        let text = buffer.byte_slice_to_string(start..end);
        let inside = text.char_indices().nth(column).map_or(text.len(), |(at, _)| at);
        self.set_selections(vec![Cursor::caret(start + inside)]);
    }

    /// The line of the primary cursor up to it, and where that begins.
    pub fn line_before_caret(&mut self) -> (usize, String) {
        let buffer = self.sync();
        let head = self.caret();
        let start = line_start(line_of(head, &buffer), &buffer);
        (start, buffer.byte_slice_to_string(start..head))
    }

    /// The selected text, or the lines of the carets.
    pub fn copy_text(&mut self) -> Option<String> {
        let buffer = self.sync();
        copy_text(&self.selections, &buffer)
    }

    /// The cursors were moved here: show them, and let Ctrl+U find the way back.
    fn moved(&mut self) {
        self.caret_view.ask();
        self.selections.note_cursors(self.seen);
    }

    // Changes of the text. Each says whether the text changed.

    fn act(&mut self, actor: Actor, what: &'static str, act: impl FnOnce(&mut Typing, &mut Place) -> Applied) -> bool {
        let Self { document, seen, selections, typing, .. } = self;
        let places = document.act(actor, what, seen, selections, typing, act);
        self.moved();
        places > 0
    }

    fn write(&mut self, actor: Actor, what: &'static str, act: impl FnOnce(&mut Typing, &mut Place) -> Applied) -> bool {
        !self.read_only && self.act(actor, what, act)
    }

    /// Text from the keyboard, at every cursor, with the marks and the indent that come with it.
    pub fn type_text(&mut self, text: &str, actor: Actor) -> bool {
        self.write(actor, "Typing", |typing, place| typing.type_text(text, place))
    }

    /// Text at every cursor, just as it is.
    pub fn insert(&mut self, text: &str, actor: Actor) -> bool {
        self.write(actor, "Insert", |typing, place| typing.insert_text(text, place))
    }

    pub fn paste(&mut self, text: &str, actor: Actor) -> bool {
        self.write(actor, "Paste", |typing, place| typing.paste(text, place))
    }

    /// Text that was dragged: moves or copies what the primary cursor selects to byte `to`, in one undo step, and selects
    /// it there.
    pub fn move_selected(&mut self, to: usize, copy: bool, actor: Actor) -> bool {
        let what = if copy { "Copy by Dragging" } else { "Move by Dragging" };
        self.write(actor, what, |typing, place| typing.drop_selection(to, copy, place))
    }

    /// Replaces a stretch of the text in one undo step, and puts the cursor behind the new text.
    pub fn replace(&mut self, range: Range<usize>, text: &str, actor: Actor) -> bool {
        self.sync();
        let edits = [(range.clone(), text.to_owned())];
        let done = !self.read_only && self.document.change(actor, "Replace", self.seen, &edits).is_ok();
        if done {
            self.set_selections(vec![Cursor::caret(range.start + text.len())]);
        }
        done
    }

    /// One step of the input method. What is being composed is not in the text: the pane shows it at the caret. Only a
    /// commit puts it in the text, once, at every cursor.
    pub fn compose(&mut self, step: Composition, actor: Actor) -> bool {
        match step {
            Composition::Commit(text) if !text.is_empty() => self.type_text(&text, actor),
            _ => false,
        }
    }

    // Commands by their name in `handshake_shortcuts`.

    /// The names that [`Self::run`] knows. Copy, cut and paste need the clipboard, so they are for the pane: cut is
    /// [`Self::copy_text`] and then `run("cut")`.
    pub fn commands() -> impl Iterator<Item = &'static str> {
        let own = MOVES.iter().chain(&OTHERS).chain(&folds::COMMANDS).copied();
        own.chain(Command::ALL.iter().map(|command| command.id()))
    }

    /// Whether the text changed, or `None` when it is no command of the view.
    pub fn run(&mut self, name: &str, actor: Actor) -> Option<bool> {
        if MOVES.contains(&name) {
            self.run_move(name);
            return Some(false);
        }
        if folds::COMMANDS.contains(&name) && self.run_fold(name) {
            return Some(false);
        }
        match name {
            "undo" | "redo" if self.read_only => {}
            "undo" | "redo" => {
                let done = self.document.step(actor, name == "undo", &mut self.seen, &mut self.selections);
                self.typing.forget();
                self.caret_view.ask();
                return Some(done);
            }
            "select_all" => {
                let buffer = self.sync();
                self.selections.select_all(&buffer);
                self.selections.note_cursors(self.seen);
                self.caret_view.accept(self.caret());
            }
            "add_cursor_above" | "add_cursor_below" => {
                let buffer = self.sync();
                let cursors = &mut self.selections.cursors;
                if name == "add_cursor_above" {
                    cursors.add_cursor_above(&buffer);
                } else {
                    cursors.add_cursor_below(&buffer);
                }
                self.moved();
            }
            "scroll_line_up" => self.scroll(-self.line),
            "scroll_line_down" => self.scroll(self.line),
            "scroll_page_up" => self.scroll(-self.size.1),
            "scroll_page_down" => self.scroll(self.size.1),
            "toggle_word_wrap" => {
                self.wrap_turned = !self.wrap_turned;
                self.caret_view.ask();
            },
            _ => {
                let command = Command::ALL.iter().copied().find(|command| command.id() == name)?;
                if self.read_only && !LOOKS.contains(&name) {
                    return Some(false);
                }
                return Some(self.act(actor, command.label(), |typing, place| typing.run(command, place)));
            }
        }
        Some(false)
    }

    fn run_move(&mut self, name: &str) {
        let (step, extend) = match name.strip_prefix("select_") {
            Some(step) => (step, true),
            None => (name.trim_start_matches("move_cursor_"), false),
        };
        let rows = page((self.size.1 / self.line) as usize);
        let buffer = self.sync();
        let row = match step {
            "up" => Some(RowMove::Up(1)),
            "down" => Some(RowMove::Down(1)),
            "page_up" => Some(RowMove::Up(rows)),
            "page_down" => Some(RowMove::Down(rows)),
            "line_start" => Some(RowMove::Home),
            "line_end" => Some(RowMove::End),
            _ => None,
        };
        if let Some(step) = row {
            let tab = self.document.indent().width;
            self.row_moves.apply(step, extend, tab, &mut self.selections, &self.rows, &buffer);
        } else if let "doc_start" | "doc_end" = step {
            let head = if step == "doc_start" { 0 } else { buffer.len_bytes() };
            let anchor = if extend { self.selections.cursors.primary().anchor } else { head };
            self.selections.cursors.set_cursors(vec![Cursor::selection(anchor, head)], &buffer);
        } else {
            let direction = match step {
                "left" => MoveDir::Left,
                "right" => MoveDir::Right,
                "word_left" => MoveDir::WordLeft,
                _ => MoveDir::WordRight,
            };
            self.selections.move_all(direction, extend, &buffer);
        }
        let back = matches!(step, "left" | "word_left" | "up" | "page_up" | "line_start" | "doc_start");
        self.step_over_hidden(back, extend, &buffer);
        self.moved();
    }

    fn step_over_hidden(&mut self, back: bool, extend: bool, buffer: &TextBuffer) {
        let over = |head: usize| {
            let at = self.hidden.partition_point(|hidden| hidden.end <= head);
            match self.hidden.get(at).filter(|hidden| hidden.start < head) {
                Some(hidden) if back => hidden.start,
                Some(hidden) => hidden.end,
                None => head,
            }
        };
        let cursors = self.selections.cursors.cursors();
        if cursors.iter().all(|cursor| over(cursor.head) == cursor.head) {
            return;
        }
        let moved = cursors.iter().map(|cursor| {
            let head = over(cursor.head);
            Cursor::selection(if extend && cursor.is_selection() { cursor.anchor } else { head }, head)
        });
        let moved = moved.collect();
        self.selections.cursors.set_cursors(moved, buffer);
    }

    // The pointer. The pane says which byte it is at.

    /// The main button went down. `row_end`: behind the last letter of a row that goes on in the next one. `add` (Alt)
    /// sets one more cursor; `extend` (Shift) selects up to there.
    pub fn press(&mut self, at: usize, row_end: bool, clicks: u32, extend: bool, add: bool) {
        let buffer = self.sync();
        if add {
            self.selections.cursors.add_cursor(at, &buffer);
        } else {
            self.selections.pointer_press(at, clicks.clamp(1, 3) as u8, extend, &buffer);
            if row_end && clicks == 1 {
                self.row_moves.stay_at_row_end(&self.selections.cursors, self.rows.revision());
            }
        }
        self.step_over_hidden(false, true, &buffer);
        self.caret_view.accept(self.caret());
        self.selections.note_cursors(self.seen);
    }

    /// The pointer moved with the button down. Whether that selects.
    pub fn drag(&mut self, at: usize) -> bool {
        let buffer = self.sync();
        self.selections.pointer_drag(at, &buffer)
    }

    /// The button went down to select a block. `column` is counted from 0 as seen, with tabs at their width, and may be
    /// behind the end of the line. `from_caret` (Shift) begins it at the primary cursor.
    pub fn press_box(&mut self, line: usize, column: usize, from_caret: bool) {
        let buffer = self.sync();
        let anchor = self.selections.cursors.primary().anchor;
        let begin = match from_caret {
            true => {
                let line = line_of(anchor, &buffer);
                let inside = anchor - line_start(line, &buffer);
                LineColumn { line, column: seen_column(&line_text(line, &buffer), inside, self.document.indent().width) }
            }
            false => LineColumn { line: line.min(buffer.len_lines().saturating_sub(1)), column },
        };
        self.block = Some(begin);
        self.drag_box(line, column);
    }

    /// The pointer moved with the button down. Whether a block is being dragged.
    pub fn drag_box(&mut self, line: usize, column: usize) -> bool {
        let Some(begin) = self.block else { return false };
        let buffer = self.sync();
        let to = LineColumn { line: line.min(buffer.len_lines().saturating_sub(1)), column };
        let begin = LineColumn { line: begin.line.min(buffer.len_lines().saturating_sub(1)), ..begin };
        self.selections.select_block(begin, to, self.document.indent().width, &buffer);
        self.caret_view.accept(self.caret());
        true
    }

    pub fn release(&mut self) {
        self.block = None;
        self.selections.pointer_release();
        self.selections.note_cursors(self.seen);
    }
}

const MOVES: [&str; 24] = [
    "move_cursor_up",
    "move_cursor_down",
    "move_cursor_page_up",
    "move_cursor_page_down",
    "move_cursor_line_start",
    "move_cursor_line_end",
    "move_cursor_left",
    "move_cursor_right",
    "move_cursor_word_left",
    "move_cursor_word_right",
    "move_cursor_doc_start",
    "move_cursor_doc_end",
    "select_up",
    "select_down",
    "select_page_up",
    "select_page_down",
    "select_line_start",
    "select_line_end",
    "select_left",
    "select_right",
    "select_word_left",
    "select_word_right",
    "select_doc_start",
    "select_doc_end",
];

const OTHERS: [&str; 10] = [
    "undo",
    "redo",
    "select_all",
    "add_cursor_above",
    "add_cursor_below",
    "scroll_line_up",
    "scroll_line_down",
    "scroll_page_up",
    "scroll_page_down",
    "toggle_word_wrap",
];

/// Commands of the typing crate that leave the text as it is, so they also work in a text that is only read.
const LOOKS: [&str; 15] = [
    "select_lines",
    "carets_at_line_ends",
    "select_next_occurrence",
    "skip_occurrence",
    "select_all_occurrences",
    "undo_cursors",
    "redo_cursors",
    "expand_selection",
    "shrink_selection",
    "jump_to_bracket",
    "select_to_bracket",
    "column_select_left",
    "column_select_right",
    "column_select_up",
    "column_select_down",
];
