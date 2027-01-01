use std::sync::{Arc, Mutex};
use std::time::Instant;

use alacritty_terminal::event::{Event, EventListener, WindowSize};
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line, Point, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::{Config, Term, TermDamage, TermMode};
use alacritty_terminal::vte::ansi::{CursorShape as AnsiShape, CursorStyle, NamedColor, Processor, Rgb as AnsiRgb};
use handshake_terminal_appearance::{Appearance, CursorShape, Rgb, Theme};

use crate::commands::{Command, Commands, Mark};
use crate::row::{cell, rgb, Place, Row, WholeLine, Width};
use crate::scan::{Piece, Scanner};

/// Output given to the emulation at once, so that the lines it pushes up can be counted.
const SLICE: usize = 1024;
/// Lines the emulation may hold above the wanted scrollback until they are counted.
const SLACK: usize = 10_000;
const LONGEST_TITLE: usize = 1_000;
const MOST_TITLES: usize = 64;
/// Characters that end a word for a double click.
const WORD_ENDS: &str = ",│`|:\"' ()[]{}<>\t";

#[derive(Clone, Debug)]
pub struct Options {
    pub rows: u16,
    pub columns: u16,
    /// Lines kept above the screen.
    pub scrollback: usize,
    pub appearance: Appearance,
}

/// What programs in the terminal have asked for. It decides what keys and the mouse send.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Modes {
    pub application_cursor: bool,
    pub application_keypad: bool,
    pub bracketed_paste: bool,
    /// A full-screen program is shown; there is no scrollback.
    pub alternate_screen: bool,
    /// The wheel sends arrow keys on the alternate screen.
    pub alternate_scroll: bool,
    pub focus_reports: bool,
    pub mouse_clicks: bool,
    pub mouse_drag: bool,
    pub mouse_motion: bool,
    pub mouse_sgr: bool,
    pub mouse_utf8: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cursor {
    pub place: Place,
    pub shape: CursorShape,
    pub blinks: bool,
    pub visible: bool,
    /// Set when a program chose one.
    pub color: Option<Rgb>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Notice {
    Bell,
    /// A program asks to put this on the clipboard.
    Copy(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pick {
    /// From cell to cell.
    Text,
    Word,
    Line,
    /// A rectangle.
    Block,
}

/// The selected cells, both ends included.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Selected {
    pub from: Place,
    pub to: Place,
    pub block: bool,
}

impl Selected {
    pub fn holds(&self, place: Place) -> bool {
        if self.block {
            (self.from.line..=self.to.line).contains(&place.line)
                && (self.from.column..=self.to.column).contains(&place.column)
        } else {
            (self.from..=self.to).contains(&place)
        }
    }
}

/// What has to be drawn again since the last time it was asked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Changes {
    All,
    Lines(Vec<u64>),
}

#[derive(Clone, Default)]
struct Events(Arc<Mutex<Vec<Event>>>);

impl EventListener for Events {
    fn send_event(&self, event: Event) {
        self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).push(event);
    }
}

impl Events {
    fn take(&self) -> Vec<Event> {
        std::mem::take(&mut self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner()))
    }
}

struct Size {
    rows: usize,
    columns: usize,
}

impl Dimensions for Size {
    fn total_lines(&self) -> usize {
        self.rows
    }

    fn screen_lines(&self) -> usize {
        self.rows
    }

    fn columns(&self) -> usize {
        self.columns
    }
}

/// A place by the whole line it is in, which another width does not change.
#[derive(Clone, Copy)]
struct Fixed {
    whole_line: u64,
    cells: usize,
}

/// The ordinary screen while the alternate one is shown; the emulation gives no access to it then.
struct Hidden {
    scrollback: usize,
    places: Vec<Option<Fixed>>,
    resized: bool,
}

pub struct Screen {
    term: Term<Events>,
    processor: Processor,
    events: Events,
    scanner: Scanner,
    scrollback: usize,
    theme: Theme,
    cell_pixels: (u16, u16),
    /// Lines that have left the scrollback.
    dropped: u64,
    hidden: Option<Hidden>,
    /// First line shown, when the person has scrolled away from the end.
    view: Option<Place>,
    commands: Commands,
    title: Option<String>,
    titles: Vec<Option<String>>,
    replies: String,
    notices: Vec<Notice>,
}

impl std::fmt::Debug for Screen {
    /// Without the text: it is private.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Screen").field("rows", &self.rows()).field("columns", &self.columns()).finish_non_exhaustive()
    }
}

fn config(scrollback: usize, appearance: &Appearance) -> Config {
    Config {
        scrolling_history: scrollback.saturating_add(SLACK),
        default_cursor_style: CursorStyle {
            shape: match appearance.cursor {
                CursorShape::Block => AnsiShape::Block,
                CursorShape::Underline => AnsiShape::Underline,
                CursorShape::Bar => AnsiShape::Beam,
            },
            blinking: appearance.cursor_blinks,
        },
        semantic_escape_chars: WORD_ENDS.to_owned(),
        ..Config::default()
    }
}

fn size(rows: u16, columns: u16) -> Size {
    Size { rows: usize::from(rows.max(2)), columns: usize::from(columns.max(10)) }
}

impl Screen {
    pub fn new(options: Options) -> Self {
        let events = Events::default();
        let term = Term::new(
            config(options.scrollback, &options.appearance),
            &size(options.rows, options.columns),
            events.clone(),
        );
        Self {
            term,
            processor: Processor::new(),
            events,
            scanner: Scanner::default(),
            scrollback: options.scrollback,
            theme: options.appearance.theme,
            cell_pixels: (8, 16),
            dropped: 0,
            hidden: None,
            view: None,
            commands: Commands::default(),
            title: None,
            titles: Vec::new(),
            replies: String::new(),
            notices: Vec::new(),
        }
    }

    /// Changed settings of the person.
    pub fn set_options(&mut self, scrollback: usize, appearance: &Appearance) {
        self.scrollback = scrollback;
        self.theme = appearance.theme.clone();
        if self.hidden.is_none() {
            self.trim();
        }
        // The emulation would announce its own title here, which it never has.
        let mut config = config(scrollback, appearance);
        if self.hidden.is_some() {
            config.scrolling_history = usize::MAX / 2;
        }
        self.term.set_options(config);
        self.events.take();
    }

    /// The size of a cell in pixels, for programs that ask for it.
    pub fn set_cell_pixels(&mut self, width: u16, height: u16) {
        self.cell_pixels = (width, height);
    }

    // ---- Output of the shell ----

    pub fn feed(&mut self, bytes: &[u8]) {
        self.settle(Instant::now());
        let mut scanner = std::mem::take(&mut self.scanner);
        scanner.scan(bytes, |piece| self.piece(piece));
        self.scanner = scanner;
        self.take_events();
    }

    /// Part of the output is missing. What was half read is given up.
    pub fn skip(&mut self) {
        self.feed(b"\x18\r\n");
    }

    /// A program is drawing a picture that it wants shown in one go, and has not finished it.
    pub fn unfinished(&self) -> bool {
        self.processor.sync_timeout().sync_timeout().is_some()
    }

    /// Shows an unfinished picture whose time is over.
    pub fn settle(&mut self, now: Instant) {
        if self.processor.sync_timeout().sync_timeout().is_some_and(|until| until <= now) {
            self.show_unfinished();
        }
    }

    fn show_unfinished(&mut self) {
        if self.unfinished() {
            self.processor.stop_sync(&mut self.term);
            self.trim();
            self.take_events();
        }
    }

    fn piece(&mut self, piece: Piece<'_>) {
        match piece {
            Piece::Bytes(bytes) => self.write(bytes),
            Piece::Text(text) => self.text_command(text),
            Piece::Alternate(bytes) => {
                self.show_unfinished();
                if self.hidden.is_none() {
                    self.hidden = Some(Hidden {
                        scrollback: self.term.history_size(),
                        places: self.fix_places(),
                        resized: false,
                    });
                    // Another width may need more lines; nothing else adds any while it is hidden.
                    self.term.grid_mut().update_history(usize::MAX / 2);
                }
                self.processor.advance(&mut self.term, bytes);
                self.leave_alternate();
            }
            Piece::ClearHistory(bytes) => {
                self.show_unfinished();
                let cleared = self.history();
                self.processor.advance(&mut self.term, bytes);
                if self.hidden.is_none() {
                    self.drop_lines(cleared);
                }
            }
            Piece::Reset(bytes) => {
                self.show_unfinished();
                let used = self.top_line() + self.rows() as u64;
                self.processor.advance(&mut self.term, bytes);
                self.hidden = None;
                self.dropped = used;
                self.view = None;
                self.commands.forget_before(used);
                self.term.grid_mut().update_history(self.scrollback + SLACK);
                self.title = None;
                self.titles.clear();
            }
            Piece::PushTitle => {
                if self.titles.len() < MOST_TITLES {
                    self.titles.push(self.title.clone());
                }
            }
            Piece::PopTitle => {
                if let Some(title) = self.titles.pop() {
                    self.title = title;
                }
            }
        }
    }

    fn write(&mut self, bytes: &[u8]) {
        for slice in bytes.chunks(SLICE) {
            self.processor.advance(&mut self.term, slice);
            self.trim();
        }
    }

    /// Back on the ordinary screen: its places are found again.
    fn leave_alternate(&mut self) {
        if self.term.mode().contains(TermMode::ALT_SCREEN) {
            return;
        }
        if let Some(hidden) = self.hidden.take() {
            if hidden.resized {
                self.restore_places(&hidden.places);
            }
            self.trim();
            self.term.grid_mut().update_history(self.scrollback + SLACK);
        }
    }

    /// Takes the lines above the wanted scrollback away, and counts them.
    fn trim(&mut self) {
        if self.hidden.is_some() {
            return;
        }
        let held = self.term.history_size();
        if held <= self.scrollback {
            return;
        }
        let limit = self.scrollback + SLACK;
        if held == limit {
            // More may have gone than can be counted, so no line keeps its number.
            self.dropped += limit as u64;
            self.commands.forget_before(u64::MAX);
            self.view = None;
        }
        self.term.grid_mut().update_history(self.scrollback);
        self.term.grid_mut().update_history(limit);
        self.drop_lines(held - self.scrollback);
    }

    fn drop_lines(&mut self, count: usize) {
        if count > 0 {
            self.dropped += count as u64;
            self.commands.forget_before(self.dropped);
        }
    }

    fn text_command(&mut self, text: &[u8]) {
        let whole = String::from_utf8_lossy(text);
        let (code, rest) = whole.split_once(';').unwrap_or((&whole, ""));
        match code {
            "0" | "2" => {
                let title: String = rest.chars().filter(|ch| !ch.is_control()).take(LONGEST_TITLE).collect();
                self.title = Some(title).filter(|title| !title.trim().is_empty());
            }
            // Colours, links, the shape of the cursor and the clipboard.
            "4" | "8" | "10" | "11" | "12" | "50" | "52" | "104" | "110" | "111" | "112" => {
                self.processor.advance(&mut self.term, b"\x1b]");
                self.processor.advance(&mut self.term, text);
                self.processor.advance(&mut self.term, b"\x1b\\");
            }
            _ => {
                if let Some(mark) = Mark::read(code, rest) {
                    self.mark(mark);
                }
            }
        }
    }

    fn mark(&mut self, mark: Mark) {
        self.show_unfinished();
        if let Mark::Folder(folder) = mark {
            self.commands.set_folder(folder);
        } else if self.hidden.is_none() {
            let at = self.cursor().place;
            let mut commands = std::mem::take(&mut self.commands);
            commands.mark(mark, at, |from, to| self.text_up_to(from, to));
            self.commands = commands;
        }
    }

    fn take_events(&mut self) {
        for event in self.events.take() {
            match event {
                Event::PtyWrite(text) => self.replies.push_str(&text),
                Event::ColorRequest(index, format) => {
                    let color = self.term.colors()[index].map_or_else(
                        || match index {
                            0..=255 => self.theme.indexed(index as u8),
                            _ if index == NamedColor::Background as usize => self.theme.background,
                            _ if index == NamedColor::Cursor as usize => self.theme.cursor,
                            _ => self.theme.foreground,
                        },
                        rgb,
                    );
                    self.replies.push_str(&format(AnsiRgb { r: color.0, g: color.1, b: color.2 }));
                }
                Event::TextAreaSizeRequest(format) => {
                    let (rows, columns) = (self.rows() as u16, self.columns() as u16);
                    let size = WindowSize {
                        num_lines: rows,
                        num_cols: columns,
                        cell_width: self.cell_pixels.0.min(u16::MAX / columns),
                        cell_height: self.cell_pixels.1.min(u16::MAX / rows),
                    };
                    self.replies.push_str(&format(size));
                }
                Event::Bell => {
                    if !self.notices.contains(&Notice::Bell) {
                        self.notices.push(Notice::Bell);
                    }
                }
                Event::ClipboardStore(_, text) => {
                    self.notices.retain(|notice| !matches!(notice, Notice::Copy(_)));
                    self.notices.push(Notice::Copy(text));
                }
                _ => {}
            }
        }
    }

    /// What the terminal itself answers to the program. It goes to the shell like typed text.
    pub fn take_replies(&mut self) -> String {
        std::mem::take(&mut self.replies)
    }

    pub fn take_notices(&mut self) -> Vec<Notice> {
        std::mem::take(&mut self.notices)
    }

    // ---- Size ----

    pub fn rows(&self) -> usize {
        self.term.screen_lines()
    }

    pub fn columns(&self) -> usize {
        self.term.columns()
    }

    /// Lines are wrapped anew for another width. The view and the marks of commands stay at their text.
    pub fn resize(&mut self, rows: u16, columns: u16) {
        let size = size(rows, columns);
        if (size.rows, size.columns) == (self.rows(), self.columns()) {
            return;
        }
        if let Some(hidden) = &mut self.hidden {
            hidden.resized = true;
            self.term.resize(size);
            return;
        }
        let places = self.fix_places();
        self.term.grid_mut().update_history(usize::MAX / 2);
        self.term.resize(size);
        self.restore_places(&places);
        // Counted exactly here, so the limit has to be above what is held.
        let held = self.term.history_size();
        if held > self.scrollback {
            self.term.grid_mut().update_history(self.scrollback);
            self.drop_lines(held - self.scrollback);
        }
        self.term.grid_mut().update_history(self.scrollback + SLACK);
    }

    fn places(&mut self) -> impl Iterator<Item = &mut Option<Place>> {
        self.commands.places().chain(std::iter::once(&mut self.view))
    }

    fn fix_places(&mut self) -> Vec<Option<Fixed>> {
        let starts = self.line_starts();
        let (first, columns) = (self.first_line(), self.columns());
        self.places()
            .map(|place| {
                let place = (*place)?;
                let row = usize::try_from(place.line.checked_sub(first)?).ok()?;
                let index = starts.partition_point(|start| *start <= row).checked_sub(1)?;
                let cells = (row - starts[index]) * columns + place.column;
                Some(Fixed { whole_line: index as u64, cells })
            })
            .collect()
    }

    fn restore_places(&mut self, fixed: &[Option<Fixed>]) {
        let starts = self.line_starts();
        let (first, columns) = (self.first_line(), self.columns());
        let end = self.term.total_lines();
        for (place, fixed) in self.places().zip(fixed) {
            *place = fixed.and_then(|fixed| {
                let index = usize::try_from(fixed.whole_line).ok()?;
                let start = *starts.get(index)?;
                let last = starts.get(index + 1).copied().unwrap_or(end) - 1;
                let row = (start + fixed.cells / columns).min(last);
                Some(Place { line: first + row as u64, column: fixed.cells % columns })
            });
        }
    }

    /// The rows at which a new line of text starts, counted from the oldest.
    fn line_starts(&self) -> Vec<usize> {
        let grid = self.term.grid();
        let (history, last) = (self.term.history_size() as i32, Column(self.columns() - 1));
        let mut starts = vec![0];
        for row in 0..self.term.total_lines() - 1 {
            if !grid[Line(row as i32 - history)][last].flags.contains(Flags::WRAPLINE) {
                starts.push(row + 1);
            }
        }
        starts
    }

    // ---- Lines ----

    fn history(&self) -> usize {
        self.hidden.as_ref().map_or_else(|| self.term.history_size(), |hidden| hidden.scrollback)
    }

    /// Number of the oldest line that can be shown.
    pub fn first_line(&self) -> u64 {
        if self.hidden.is_some() {
            self.top_line()
        } else {
            self.dropped
        }
    }

    /// Number of the first line of the screen itself, below the scrollback.
    pub fn top_line(&self) -> u64 {
        self.dropped + self.history() as u64
    }

    pub fn last_line(&self) -> u64 {
        self.top_line() + self.rows() as u64 - 1
    }

    fn line(&self, number: u64) -> Option<Line> {
        (self.first_line()..=self.last_line())
            .contains(&number)
            .then(|| Line((number as i64 - self.top_line() as i64) as i32))
    }

    fn number(&self, line: Line) -> u64 {
        (self.top_line() as i64 + i64::from(line.0)).max(0) as u64
    }

    /// The cells of a line, in the colours the program chose.
    pub fn row(&self, number: u64) -> Option<Row> {
        let row = &self.term.grid()[self.line(number)?];
        let cells: Vec<_> = (0..self.columns()).map(|column| cell(&row[Column(column)], self.term.colors())).collect();
        let wrapped = row[Column(self.columns() - 1)].flags.contains(Flags::WRAPLINE);
        Some(Row { cells, wrapped })
    }

    /// The colour behind everything, when a program changed it.
    pub fn background(&self) -> Option<Rgb> {
        self.term.colors()[NamedColor::Background].map(rgb)
    }

    /// The whole line of text that a row belongs to, without the blanks at its end.
    pub fn whole_line(&self, number: u64) -> Option<WholeLine> {
        self.line(number)?;
        let grid = self.term.grid();
        let last_column = Column(self.columns() - 1);
        let goes_on =
            |number: u64| self.line(number).is_some_and(|line| grid[line][last_column].flags.contains(Flags::WRAPLINE));
        let (mut first, mut last) = (number, number);
        while first > self.first_line() && goes_on(first - 1) {
            first -= 1;
        }
        while last < self.last_line() && goes_on(last) {
            last += 1;
        }
        let (mut text, mut starts) = (String::new(), Vec::new());
        for number in first..=last {
            let row = &grid[self.line(number)?];
            for column in 0..self.columns() {
                let cell = &row[Column(column)];
                if cell.flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER) {
                    continue;
                }
                starts.push((text.len(), Place { line: number, column }));
                text.push(if cell.c == '\t' { ' ' } else { cell.c });
                text.extend(cell.zerowidth().unwrap_or_default());
            }
        }
        let length = text.trim_end().len();
        text.truncate(length);
        starts.truncate(starts.partition_point(|(start, _)| *start < length));
        Some(WholeLine { text, first, last, starts })
    }

    /// The text from one place up to another, which is not included.
    fn text_up_to(&self, from: Place, to: Place) -> String {
        let (mut text, mut line) = (String::new(), from.line);
        while let Some(whole) = self.whole_line(line).filter(|whole| whole.first <= to.line) {
            let start = if whole.first <= from.line { whole.byte(from) } else { 0 };
            let end = whole.byte(to).max(start);
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&whole.text[start..end]);
            line = whole.last + 1;
        }
        text
    }

    /// The address a program gave to this cell. What is shown there can be another one.
    pub fn link_at(&self, place: Place) -> Option<String> {
        let row = &self.term.grid()[self.line(place.line)?];
        (place.column < self.columns())
            .then(|| row[Column(place.column)].hyperlink())
            .flatten()
            .map(|link| link.uri().to_owned())
    }

    pub fn cursor(&self) -> Cursor {
        let point = self.term.grid().cursor.point;
        let style = self.term.cursor_style();
        Cursor {
            place: Place { line: self.number(point.line), column: point.column.0 },
            shape: match style.shape {
                AnsiShape::Underline => CursorShape::Underline,
                AnsiShape::Beam => CursorShape::Bar,
                _ => CursorShape::Block,
            },
            blinks: style.blinking,
            visible: self.term.mode().contains(TermMode::SHOW_CURSOR) && style.shape != AnsiShape::Hidden,
            color: self.term.colors()[NamedColor::Cursor].map(rgb),
        }
    }

    pub fn modes(&self) -> Modes {
        let has = |mode| self.term.mode().contains(mode);
        Modes {
            application_cursor: has(TermMode::APP_CURSOR),
            application_keypad: has(TermMode::APP_KEYPAD),
            bracketed_paste: has(TermMode::BRACKETED_PASTE),
            alternate_screen: has(TermMode::ALT_SCREEN),
            alternate_scroll: has(TermMode::ALTERNATE_SCROLL),
            focus_reports: has(TermMode::FOCUS_IN_OUT),
            mouse_clicks: has(TermMode::MOUSE_REPORT_CLICK),
            mouse_drag: has(TermMode::MOUSE_DRAG),
            mouse_motion: has(TermMode::MOUSE_MOTION),
            mouse_sgr: has(TermMode::SGR_MOUSE),
            mouse_utf8: has(TermMode::UTF8_MOUSE),
        }
    }

    /// The title a program gave the terminal.
    pub fn title(&self) -> Option<&str> {
        self.title.as_deref()
    }

    /// Lines whose text changed. Selection, view and blinking are not in it.
    pub fn take_changes(&mut self) -> Changes {
        let top = self.top_line();
        let changes = match self.term.damage() {
            TermDamage::Full => Changes::All,
            TermDamage::Partial(lines) => Changes::Lines(lines.map(|line| top + line.line as u64).collect()),
        };
        self.term.reset_damage();
        changes
    }

    // ---- What the person looks at ----

    /// The first line to show. New output does not move what a person reads further up.
    pub fn view_top(&self) -> u64 {
        let top = self.top_line();
        self.view.filter(|_| self.hidden.is_none()).map_or(top, |view| view.line.clamp(self.first_line(), top))
    }

    pub fn at_end(&self) -> bool {
        self.view_top() == self.top_line()
    }

    /// Shows this line at the top, or the end when it is not in the scrollback.
    pub fn show_from(&mut self, line: u64) {
        let top = self.top_line();
        self.view =
            (line < top && self.hidden.is_none()).then(|| Place { line: line.max(self.first_line()), column: 0 });
    }

    /// Negative goes up.
    pub fn scroll(&mut self, lines: i64) {
        self.show_from(self.view_top().saturating_add_signed(lines));
    }

    pub fn show_end(&mut self) {
        self.view = None;
    }

    /// Scrolls only when the line is not in view, and then shows it in the middle.
    pub fn reveal(&mut self, line: u64) {
        let view = self.view_top();
        if !(view..view + self.rows() as u64).contains(&line) {
            self.show_from(line.saturating_sub(self.rows() as u64 / 2));
        }
    }

    // ---- Selection ----

    fn point(&self, place: Place) -> Point {
        let line = place.line.clamp(self.first_line(), self.last_line());
        let line = Line((line as i64 - self.top_line() as i64) as i32);
        Point::new(line, Column(place.column.min(self.columns() - 1)))
    }

    /// Starts a selection at a cell, at its right half when `right` is set.
    pub fn select(&mut self, pick: Pick, place: Place, right: bool) {
        let kind = match pick {
            Pick::Text => SelectionType::Simple,
            Pick::Word => SelectionType::Semantic,
            Pick::Line => SelectionType::Lines,
            Pick::Block => SelectionType::Block,
        };
        let side = if right { Side::Right } else { Side::Left };
        self.term.selection = Some(Selection::new(kind, self.point(place), side));
    }

    /// Moves the end of the selection to a cell.
    pub fn select_to(&mut self, place: Place, right: bool) {
        let point = self.point(place);
        if let Some(selection) = &mut self.term.selection {
            selection.update(point, if right { Side::Right } else { Side::Left });
        }
    }

    /// Selects these cells, both included.
    pub fn select_between(&mut self, from: Place, to: Place) {
        self.select(Pick::Text, from, false);
        self.select_to(to, true);
    }

    pub fn select_all(&mut self) {
        let end = Place { line: self.last_line(), column: self.columns() - 1 };
        self.select_between(Place { line: self.first_line(), column: 0 }, end);
    }

    pub fn clear_selection(&mut self) {
        self.term.selection = None;
    }

    pub fn selected(&self) -> Option<Selected> {
        let range = self.term.selection.as_ref()?.to_range(&self.term)?;
        let place = |point: Point| Place { line: self.number(point.line), column: point.column.0 };
        Some(Selected { from: place(range.start), to: place(range.end), block: range.is_block })
    }

    /// The selected text. Wrapped lines are one line, blanks at the end of a line are left out.
    pub fn selected_text(&self) -> Option<String> {
        self.term.selection_to_string().filter(|text| !text.is_empty())
    }

    // ---- Commands ----

    /// From old to new. Empty when the shell does not mark its commands.
    pub fn commands(&self) -> impl DoubleEndedIterator<Item = &Command> {
        self.commands.all().iter()
    }

    /// The folder the shell last reported.
    pub fn folder(&self) -> Option<&str> {
        self.commands.folder()
    }

    /// The command at the prompt or running.
    pub fn current_command(&self) -> Option<&Command> {
        self.commands.current()
    }

    /// What stands at the prompt up to the cursor. `None` while a program runs, or when the shell does not mark it.
    pub fn typed(&self) -> Option<String> {
        let command = self.current_command().filter(|command| command.progress == crate::Progress::Typing)?;
        let (input, cursor) = (command.input.filter(|_| self.hidden.is_none())?, self.cursor().place);
        if cursor < input {
            return None;
        }
        let mut text = self.text_up_to(input, cursor);
        // Blanks before the cursor count, though the line of text ends there.
        let row = self.row(cursor.line)?;
        let start = if input.line == cursor.line { input.column } else { 0 };
        let blanks = row.cells[start..cursor.column].iter().rev();
        text.truncate(text.trim_end_matches(' ').len());
        text.extend(blanks.take_while(|cell| cell.width == Width::One && cell.ch == ' ').map(|cell| cell.ch));
        Some(text)
    }

    /// The line of the next command below `line`, or of the one above it.
    pub fn command_line_from(&self, line: u64, back: bool) -> Option<u64> {
        let mut lines = self.commands().filter_map(Command::line);
        if back {
            lines.rev().find(|at| *at < line)
        } else {
            lines.find(|at| *at > line)
        }
    }

    /// The command whose output is in view while its own line is above it.
    pub fn command_above_view(&self) -> Option<&Command> {
        let top = self.view_top();
        self.commands()
            .rev()
            .find(|command| command.line().is_some_and(|line| line < top))
            .filter(|command| command.end.map_or(command.progress == crate::Progress::Running, |end| end.line > top))
    }

    /// The output of a command, as far as it is still in the scrollback.
    pub fn command_output(&self, id: u64) -> Option<String> {
        let command = self.commands().find(|command| command.id == id)?;
        let from = command.output.or_else(|| {
            let line = command.line()?;
            Some(Place { line: self.whole_line(line)?.last + 1, column: 0 })
        })?;
        Some(self.text_up_to(from, command.end.unwrap_or(self.cursor().place)).trim_end().to_owned())
    }
}
