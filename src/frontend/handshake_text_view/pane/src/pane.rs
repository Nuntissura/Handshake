//! One view of a text on the screen.

use std::cell::Cell;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use handshake_shell_part::shortcuts::{self, Context, Value};
use handshake_shell_part::{
    node_key, CaretPlace, CursorShape, LogicalRect, MotionPreference, PartContext, PartFrame, PartInput, PartText,
};
use handshake_shell_window::{Origin, PointerButton};
use handshake_text_drawing::{Caret, Hit, Look, Shot, Surface, Zone};
use handshake_text_look::{CurrentLine, Options, Wrap, SIZES};
use handshake_text_view_session::{Actor, Assist, Composition, Cursor, Extra, ListEntry, Peek, TextDocument, TextView, Wrap as Wrapping};
use kumihimo_ui::composition::{CompositionEvent, CompositionState};
use kumihimo_ui::controls::Key;
use kumihimo_ui::design::Design;
use kumihimo_ui::display::Prim;
use kumihimo_ui::geom::{Point, Rect, Rgba8};
use kumihimo_ui::paragraph::RunStyle;
use kumihimo_ui::tokens::ColorToken;
use kumihimo_ui::tree::Axis;

use crate::around::Around;
use crate::bars::Bar;
use crate::inset::Between;
use crate::markdown::{MarkdownBox, Side};
use crate::peek;
use crate::popup::Popup;
use crate::rows::{self, Added, LineLook};

const BLINK: Duration = Duration::from_millis(530);
/// While colours are made on another thread, and while the pointer is held beside the text.
const SOON: Duration = Duration::from_millis(30);
/// The room of a scroll bar.
const LANE: f32 = 12.0;
/// Letters that stay in view beside the caret.
const BESIDE: f32 = 4.0;
/// Of every menu, under what the assist adds.
const USUAL: [(&str, &str); 4] = [("cut", "Cut"), ("copy", "Copy"), ("paste", "Paste"), ("select_all", "Select All")];

/// What the pointer does while its button is down.
struct Drag {
    at: Point,
    what: Dragged,
}

enum Dragged {
    Selecting,
    /// A block, with columns also behind the ends of the lines.
    Box,
    /// Selected text, from where it was pressed to where it would go: `None` until the pointer moved.
    Moving { pressed: Caret, to: Option<Caret> },
}

/// How far the pointer moves before selected text goes along, in logical pixels.
const PULL: f32 = 4.0;

/// The menu of the right button.
pub(crate) struct Menu {
    at: Point,
    entries: Vec<ListEntry>,
    /// How many of them come from the assist.
    given: usize,
    chosen: Option<usize>,
}

/// One view of an open text in an area of a part. Places are logical pixels of the part.
pub struct TextPane {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) view: TextView,
    assist: Option<Box<dyn Assist>>,
    /// The revision and the cursors that the assist knows.
    told: u64,
    told_cursors: Vec<Cursor>,
    options: Options,
    /// What the person added to the size of the letters here, in logical pixels.
    zoom: f32,
    look: Look,
    pub(crate) surface: Surface,
    composed: CompositionState,
    pub(crate) area: Rect,
    pub(crate) focused: bool,
    scroll_x: f32,
    down: Bar,
    across: Bar,
    added: Added,
    /// There is a bar for scrolling up and down.
    has_bar: bool,
    /// The rooms of `added`, or the height of a line, changed since the view knew them.
    pub(crate) rooms_moved: bool,
    pub(crate) between: Option<Between>,
    /// The small editor that the assist asked for, and whether the person closed it.
    peek: Option<Peek>,
    peek_closed: Rc<Cell<bool>>,
    pub(crate) around: Around,
    /// The lines that have words of the assist above them.
    below_words: Vec<usize>,
    pub(crate) tip: MarkdownBox,
    pub(crate) about: MarkdownBox,
    /// Where the pointer is, since when, and whether the assist knows that it rests there.
    pub(crate) pointer: Option<Point>,
    rests: Instant,
    told_rest: bool,
    drag: Option<Drag>,
    /// Since when the caret stands still.
    still: Instant,
    pub(crate) popup: Popup,
    pub(crate) menu: Option<Menu>,
}

impl TextPane {
    /// `id` is that of the field for assistive tools: it begins with the id of the part and a dot. `name` is what a screen
    /// reader says, for example the name of the file.
    pub fn new(id: &str, name: &str, document: Arc<TextDocument>) -> Self {
        let options = Options::default();
        Self {
            id: id.to_owned(),
            name: name.to_owned(),
            told: document.revision(),
            told_cursors: Vec::new(),
            view: TextView::new(document),
            assist: None,
            look: look_of(&options, 0.0),
            options,
            zoom: 0.0,
            surface: Surface::default(),
            composed: CompositionState::default(),
            area: Rect::default(),
            focused: false,
            scroll_x: 0.0,
            down: Bar::new(Axis::Column),
            across: Bar::new(Axis::Row),
            added: Added::default(),
            has_bar: true,
            rooms_moved: false,
            between: None,
            peek: None,
            peek_closed: Rc::default(),
            around: Around::default(),
            below_words: Vec::new(),
            tip: MarkdownBox::default(),
            about: MarkdownBox::default(),
            pointer: None,
            rests: Instant::now(),
            told_rest: false,
            drag: None,
            still: Instant::now(),
            popup: Popup::default(),
            menu: None,
        }
    }

    pub fn view(&mut self) -> &mut TextView {
        &mut self.view
    }

    /// What the person chose about the look. What was changed here with a command stays until the choice changes.
    pub fn set_options(&mut self, options: &Options) {
        if *options == self.options {
            return;
        }
        self.view.set_wrap(match options.wrap {
            Wrap::Off => Wrapping::Off,
            Wrap::Window => Wrapping::Window,
            Wrap::Column(column) => Wrapping::Column(column),
            Wrap::Bounded(column) => Wrapping::Bounded(column),
        });
        self.view.set_scroll_beyond(options.beyond_last);
        self.view.set_around_caret(options.around_caret);
        self.options = options.clone();
        self.look = look_of(&self.options, self.zoom);
        self.rooms_moved = true;
    }

    /// Makes the letters larger or smaller than chosen; 0 takes that back.
    pub fn set_zoom(&mut self, zoom: f32) {
        self.zoom = zoom.clamp(SIZES.start() - self.options.size, SIZES.end() - self.options.size);
        self.look = look_of(&self.options, self.zoom);
        self.rooms_moved = true;
    }

    pub(crate) fn line_height(&self) -> f32 {
        self.look.line_height
    }

    pub(crate) fn style(&self) -> RunStyle {
        self.look.style
    }

    /// What some lines show beside their text, in the order of the lines. They do not move when the text changes.
    pub fn set_lines(&mut self, lines: Vec<LineLook>) {
        self.rooms_moved |= !lines.iter().map(room).eq(self.added.lines.iter().map(room));
        self.added.lines = lines;
    }

    /// How far the text is scrolled to the right.
    pub fn scrolled_sideways(&self) -> f32 {
        self.scroll_x
    }

    /// Empty room under the last line, in rows.
    pub fn set_room_below(&mut self, rows: f32) {
        self.rooms_moved |= rows != self.added.room_below;
        self.added.room_below = rows;
    }

    /// The rooms in sight as they were drawn last, for who fills them: the line under each, and its place. The one under
    /// the last line has the number of the lines.
    pub fn room_rects(&self) -> Vec<(usize, Rect)> {
        let mut rooms = self.all_rooms();
        if let Some(between) = &self.between {
            // It stands at the top of the room under its line.
            if let Some(room) = rooms.iter_mut().find(|(line, _)| *line == between.inset.line + 1) {
                room.1.y0 += between.height;
            }
        }
        for (line, place) in &mut rooms {
            if self.below_words.binary_search(line).is_ok() {
                place.y1 -= self.look.line_height;
            }
        }
        rooms.retain(|(_, place)| place.h() > 0.5);
        rooms
    }

    /// Those of [`Self::room_rects`], with the inset.
    fn all_rooms(&self) -> Vec<(usize, Rect)> {
        let mut rooms: Vec<_> = self.surface.rooms().collect();
        let heights = self.view.heights();
        let scrolled = f64::from(self.view.scrolled().0);
        let y = |at: f64| self.area.y0 + (at - scrolled) as f32;
        let (end, total) = (y(heights.place(heights.rows()).0), y(heights.total()));
        if total > end && end < self.area.y1 {
            let words = self.surface.words();
            rooms.push((self.view.document().text().0.len_lines(), Rect::new(words.x0, end, words.x1, total)));
        }
        rooms
    }

    /// Grounds behind letters, as bytes of the document. They do not move when the text changes.
    pub fn set_fills(&mut self, fills: Vec<(Range<usize>, Rgba8)>) {
        self.added.fills = fills;
    }

    /// Without its own bar something else scrolls the view.
    pub fn set_bar(&mut self, has_bar: bool) {
        self.has_bar = has_bar;
    }

    /// Takes part in the typing from now on.
    pub fn set_assist(&mut self, assist: Box<dyn Assist>) {
        self.assist = Some(assist);
    }

    pub fn contains(&self, at: Point) -> bool {
        self.area.contains(at)
    }

    pub(crate) fn primary(&self) -> Caret {
        let at = self.view.caret();
        Caret { at, ends_row: self.view.at_row_end(at) }
    }

    fn with_assist<T>(&mut self, ask: impl FnOnce(&mut dyn Assist, &mut TextView) -> T) -> Option<T> {
        self.assist.as_deref_mut().map(|assist| ask(assist, &mut self.view))
    }

    /// For what came from the person, a model or another program: a snippet may put in what is on the clipboard.
    fn assist_with<T>(
        &mut self,
        context: &PartContext<'_>,
        ask: impl FnOnce(&mut dyn Assist, &mut TextView) -> T,
    ) -> Option<T> {
        self.with_assist(|assist, view| {
            assist.clipboard(&|| context.paste().ok().flatten());
            ask(assist, view)
        })
    }

    /// Tells the assist what changed since the last time.
    pub(crate) fn tell(&mut self) {
        let revision = self.view.document().revision();
        let changes = self.view.document().changes_since(self.told).unwrap_or_default();
        if let Some(between) = &mut self.between {
            between.follow(&changes, self.view.document());
            self.rooms_moved |= !changes.is_empty();
        }
        self.told = changes.last().map_or(revision, |change| change.revision);
        let Self { assist: Some(assist), view, .. } = self else { return };
        for change in &changes {
            assist.changed(change, view);
        }
        let cursors = view.selections().cursors.cursors();
        if cursors != self.told_cursors {
            self.told_cursors = cursors.to_vec();
            if changes.is_empty() {
                assist.moved(view, self.focused);
            }
        }
    }

    pub fn draw(&mut self, area: Rect, frame: &mut PartFrame<'_>) {
        self.area = area;
        self.focused = frame.focused;
        let document = Arc::clone(self.view.document());
        document.take_incoming();
        self.look.tab = document.indent().width;
        // Lines that go on behind a column can be wider than the view.
        self.look.wraps = self.view.wraps() && !matches!(self.options.wrap, Wrap::Column(_));
        self.look.current_line = match self.options.line_when_focused && !frame.focused {
            true => CurrentLine::None,
            false => self.options.current_line,
        };
        let right = if self.has_bar && self.options.bars[0] { LANE } else { 0.0 };
        let words = Rect::new(area.x0, area.y0, (area.x1 - right).max(area.x0), area.y1);
        let lines = document.text().0.len_lines();
        self.tell();
        self.with_assist(|assist, view| assist.frame(view));
        self.tell();
        self.follow_peek(frame.design);
        let below_words = self.assist.as_ref().map(|assist| assist.lines_below_words()).unwrap_or_default();
        if below_words != self.below_words {
            (self.below_words, self.rooms_moved) = (below_words, true);
        }
        let (glyph, width) = self.surface.measure(frame.text, &self.look, words, lines);
        let line = self.look.line_height;
        if let Some(between) = &mut self.between {
            let height = between.inset.part.height().max(0.0);
            self.rooms_moved |= height != between.height;
            between.height = height;
        }
        if std::mem::take(&mut self.rooms_moved) {
            let rooms = self.added.lines.iter().map(room).filter(|(_, rows)| *rows > 0.0);
            let mut rooms: Vec<_> = rooms.map(|(at, rows)| (at, rows * line)).collect();
            rooms.extend(self.below_words.iter().map(|at| (*at, line)));
            let mut below = self.added.room_below * line;
            match &self.between {
                Some(between) if between.inset.line + 1 < lines => rooms.push((between.inset.line + 1, between.height)),
                Some(between) => below += between.height,
                None => {}
            }
            self.view.set_rooms(rooms, below);
        }
        let shows = self.view.lay_out((width, area.h()), glyph, line);
        if self.drag_beside() {
            frame.again = Some(SOON);
        }
        let (scrolled, furthest) = self.view.scrolled();
        let (rows, more) = rows::drawn(
            &mut self.view,
            (&self.options, self.look.tab),
            (&self.added, &mut self.around),
            self.assist.as_deref(),
            frame.design,
        );
        if more || self.view.is_waiting() {
            frame.again = Some(SOON);
        }
        let cursors = self.view.selections().cursors.cursors();
        let mut shot = Shot {
            area: words,
            look: &self.look,
            rows,
            heights: self.view.heights(),
            lines,
            scroll: (self.scroll_x, f64::from(scrolled)),
            carets: cursors.iter().map(|one| Caret { at: one.head, ends_row: self.view.at_row_end(one.head) }).collect(),
            selections: cursors.iter().map(Cursor::range).filter(|range| !range.is_empty()).collect(),
            composed: &self.composed,
        };
        self.surface.lay_out(frame.text, &mut shot);

        let widest = if self.look.wraps { 0.0 } else { self.surface.content_width() };
        let follows = shows || self.composed.composing();
        let place = shot.carets.last().filter(|_| follows).and_then(|caret| self.surface.typing_place(*caret));
        if let Some(place) = place {
            let beside = (BESIDE * glyph).min(width / 3.0);
            let (from, to) = (words.x1 - width + beside, words.x1 - glyph - beside);
            self.scroll_x += (place.x0 - from).min(0.0) + (place.x0 - to).max(0.0);
        }
        self.scroll_x = if self.look.wraps { 0.0 } else { self.scroll_x.clamp(0.0, (widest - width).max(0.0)) };
        self.surface.scroll_to_x(self.scroll_x);

        let place = self.between.as_ref().and_then(|between| {
            let (_, room) = self.all_rooms().into_iter().find(|(line, _)| *line == between.inset.line + 1)?;
            Some(Rect { x1: words.x1, y1: room.y0 + between.height, ..room }).filter(|_| between.height > 0.0)
        });
        if let Some(between) = &mut self.between {
            between.area = place;
        }
        let focused = frame.focused;
        frame.focused &= !self.is_inset_focused();
        let shape = if self.view.overtypes() { self.options.overtype_caret } else { self.options.caret };
        let carets = self.blink(frame).then_some(shape);
        self.surface.draw(frame.design, frame.text, &shot, carets, frame.list);
        self.draw_around(words, (frame.design, &mut *frame.text, &mut *frame.list));
        if let Some(Drag { what: Dragged::Moving { to: Some(to), .. }, .. }) = &self.drag {
            if let Some(place) = self.surface.caret(*to).filter(|place| words.contains(Point::new(place.x0, place.y0))) {
                let rect = Rect { x1: place.x0 + 2.0, ..place };
                frame.list.push(Prim::Rect { rect, color: frame.design.color(ColorToken::AccentBase) });
            }
        }

        frame.focused = focused;
        if let Some(between) = &mut self.between {
            between.draw(words, focused, frame);
        }
        let lane = Rect::new(words.x1, area.y0, area.x1, area.y1);
        self.down.place(lane, f64::from(furthest + area.h()), area.h(), line);
        self.down.draw(frame.design, f64::from(scrolled), frame.list);
        let thick = if self.options.bars[1] { LANE } else { 0.0 };
        let lane = Rect::new((words.x1 - width).max(words.x0), (area.y1 - thick).max(area.y0), words.x1, area.y1);
        self.across.place(lane, f64::from(widest), width, glyph * 4.0);
        if self.options.bars[1] {
            self.across.draw(frame.design, f64::from(self.scroll_x), frame.list);
        }
        self.rest(frame);
        let tip = self.assist.as_ref().and_then(|assist| assist.tip());
        let place = tip.and_then(|tip| Some((self.surface.caret(Caret { at: tip.at, ends_row: false })?, tip)));
        let tools = (frame.design, &mut *frame.text, &mut *frame.list);
        match place {
            Some((anchor, tip)) => self.tip.draw(&tip.text, (anchor, Side::Above), area, tools),
            None => self.tip.close(),
        }
        self.draw_list(frame);
    }

    /// Shows the small editor that the assist has now, or none.
    fn follow_peek(&mut self, design: &Design) {
        if self.peek_closed.get() {
            self.close_peek();
        }
        let peek = self.assist.as_ref().and_then(|assist| assist.peek());
        let same = match (&peek, &self.peek) {
            (Some(now), Some(before)) => peek::is_same(now, before),
            (now, before) => now.is_none() && before.is_none(),
        };
        if same {
            return;
        }
        if let Some(peek) = &peek {
            self.peek_closed.set(false);
            let mark = design.color(ColorToken::AccentRowTint);
            let inset = peek::inset(peek, &self.options, mark, Rc::clone(&self.peek_closed));
            self.put_inset(Some(inset), true);
        } else if self.between.as_ref().is_some_and(|between| between.is_peek) {
            self.put_inset(None, false);
        }
        self.peek = peek;
    }

    pub(crate) fn close_peek(&mut self) {
        self.peek_closed.set(false);
        if self.peek.take().is_some() {
            self.put_inset(None, false);
            self.with_assist(|assist, view| assist.close_peek(view));
        }
    }

    /// Tells the assist once the pointer stood still over a letter for a moment.
    fn rest(&mut self, frame: &mut PartFrame<'_>) {
        let waits = self.options.explains && !self.told_rest;
        let Some(at) = self.pointer.filter(|_| waits && self.drag.is_none() && self.menu.is_none()) else { return };
        let left = self.options.rest.saturating_sub(self.rests.elapsed());
        if !left.is_zero() {
            frame.again = Some(frame.again.map_or(left, |again| again.min(left)));
            return;
        }
        self.told_rest = true;
        let hit = self.surface.hit(at).filter(|hit| hit.zone == Zone::Text && self.around.at(at).is_none());
        if let Some(hit) = hit {
            self.with_assist(|assist, view| assist.hovered(Some(hit.caret.at), view));
            frame.again = Some(SOON);
        }
    }

    /// The pointer moved on, or something else began: an explanation of what was under it goes.
    fn stir(&mut self, pointer: Option<Point>) {
        if std::mem::take(&mut self.told_rest) {
            self.with_assist(|assist, view| assist.hovered(None, view));
        }
        (self.pointer, self.rests) = (pointer, Instant::now());
    }

    /// The menu, or else the list of the assist.
    fn draw_list(&mut self, frame: &mut PartFrame<'_>) {
        let tools = (frame.design, &mut *frame.text, &mut *frame.list);
        if let Some(menu) = &self.menu {
            let anchor = Rect::xywh(menu.at.x, menu.at.y, 1.0, 1.0);
            self.about.close();
            return self.popup.draw(menu.entries.clone(), menu.chosen, anchor, self.area, tools);
        }
        let list = self.assist.as_ref().filter(|_| self.focused).and_then(|assist| assist.list());
        let place = list.and_then(|list| Some((self.surface.caret(Caret { at: list.at, ends_row: false })?, list)));
        match place {
            Some((anchor, list)) => {
                let (design, text, shown) = tools;
                self.popup.draw(list.entries, Some(list.chosen), anchor, self.area, (design, &mut *text, &mut *shown));
                self.about.draw(&list.about, (self.popup.rect(), Side::Right), self.area, (design, text, shown));
            }
            None => {
                self.popup.close();
                self.about.close();
            }
        }
    }

    /// Whether the caret is seen now. Asks for the frame in which that changes.
    fn blink(&self, frame: &mut PartFrame<'_>) -> bool {
        if !frame.focused || !self.options.blinks || frame.motion != MotionPreference::Normal {
            return frame.focused;
        }
        let since = self.still.elapsed().as_millis();
        let left = BLINK - Duration::from_millis((since % BLINK.as_millis()) as u64);
        frame.again = Some(frame.again.map_or(left, |again| again.min(left)));
        since / BLINK.as_millis() % 2 == 0
    }

    /// The pointer is held above or under the text: scrolls, and drags on up to there.
    fn drag_beside(&mut self) -> bool {
        let Some(at) = self.drag.as_ref().map(|drag| drag.at) else { return false };
        let beyond = (at.y - self.area.y0).min(0.0) + (at.y - self.area.y1).max(0.0);
        if beyond == 0.0 {
            return false;
        }
        let most = 3.0 * self.look.line_height;
        self.view.scroll((beyond / 2.0).clamp(-most, most));
        self.drag_to(at);
        true
    }

    pub(crate) fn is_dragging(&self) -> bool {
        self.drag.is_some()
    }

    fn drag_to(&mut self, at: Point) {
        let (Some(drag), Some(hit)) = (&mut self.drag, self.surface.hit(at)) else { return };
        let moved = (at.x - drag.at.x).abs().max((at.y - drag.at.y).abs());
        match &mut drag.what {
            Dragged::Selecting => _ = self.view.drag(hit.caret.at),
            Dragged::Box => _ = self.view.drag_box(hit.line, seen_column(&self.view, &hit)),
            Dragged::Moving { to, .. } => {
                if to.is_none() && moved < PULL {
                    return;
                }
                *to = Some(hit.caret);
            }
        }
        drag.at = at;
    }

    /// Where the person works here, for the conditions of shortcuts. With the menu open it is nowhere, so that the keys
    /// come to [`Self::input`].
    pub fn key_context(&self) -> Context {
        if self.menu.is_some() {
            return Context::default();
        }
        if let Some(between) = self.between.as_ref().filter(|between| between.focused) {
            let mut context = between.key_context();
            if between.is_peek {
                context.set("referenceSearchVisible", Value::Yes);
            }
            return context;
        }
        let mut names = vec!["editorTextFocus", "textInputFocus", "inputFocus"];
        let cursors = self.view.selections().cursors.cursors();
        let holds = [
            ("referenceSearchVisible", self.between.as_ref().is_some_and(|between| between.is_peek)),
            ("editorReadonly", self.view.is_read_only()),
            ("editorHasSelection", cursors.iter().any(Cursor::is_selection)),
            ("editorHasMultipleSelections", cursors.len() > 1),
            ("editorColumnSelection", self.options.selects_block),
            ("enterMakesNewLine", !self.options.enter_accepts),
        ];
        names.extend(holds.iter().filter(|(_, holds)| *holds).map(|(name, _)| *name));
        names.extend(self.assist.iter().flat_map(|assist| assist.context()));
        Context::of(&names)
    }

    /// A command of `handshake_shortcuts`: whether the text changed, `None` when it is not one for a text.
    pub fn run(&mut self, command: &str, context: &mut PartContext<'_>) -> Option<bool> {
        let is_peek = self.between.as_ref().is_some_and(|between| between.is_peek);
        match command {
            "close_peek" if is_peek => {
                self.close_peek();
                return Some(false);
            }
            // The assist goes to the next one, also from the small editor.
            "next_reference" | "previous_reference" if is_peek => {
                let by = actor(context.origin);
                return self.assist_with(context, |assist, view| assist.run(command, view, by)).map(|_| false);
            }
            _ => {}
        }
        if let Some(between) = self.between.as_mut().filter(|between| between.focused) {
            // What it does not carry out is no command for the text either.
            let command = shortcuts::COMMANDS.iter().find(|known| known.name == command)?;
            return between.run(command, context).then_some(false);
        }
        // What is composed stands at the caret, which stays there until it ends.
        if self.composed.composing() {
            return Some(false);
        }
        let by = actor(context.origin);
        self.still = Instant::now();
        let before = self.view.document().revision();
        let done = if self.assist_with(context, |assist, view| assist.run(command, view, by)) == Some(true) {
            Some(self.view.document().revision() != before)
        } else {
            match command {
                "copy" => {
                    self.copy(context);
                    Some(false)
                }
                // The text goes only when it is on the clipboard.
                "cut" if self.view.is_read_only() || !self.copy(context) => Some(false),
                "paste" => {
                    let text = context.paste().ok().flatten();
                    Some(text.is_some_and(|text| self.view.paste(&text, by)))
                }
                _ => self.view.run(command, by),
            }
        };
        self.tell();
        done
    }

    /// The selected text, or the lines of the carets. False: it is not on the clipboard.
    fn copy(&mut self, context: &mut PartContext<'_>) -> bool {
        let has_selection = self.view.selections().cursors.cursors().iter().any(|cursor| !cursor.range().is_empty());
        if !has_selection && !self.options.copies_line {
            return false;
        }
        self.view.copy_text().is_some_and(|text| context.copy(&text).is_ok())
    }

    /// Typed and composed text, the pointer and the wheel. True: it was for this text. Keys are commands, for
    /// [`Self::run`], but for those of an open menu.
    pub fn input(&mut self, input: &PartInput<'_>, context: &mut PartContext<'_>) -> bool {
        let by = actor(context.origin);
        if self.inset_input(input, context) {
            return true;
        }
        if self.menu.is_some() {
            return self.menu_input(input, context);
        }
        match input {
            PartInput::Text(text) => self.typed(text, context, |view| view.type_text(text, by)),
            PartInput::Compose { field, change } if *field == node_key(&self.id) => self.compose(change, context),
            PartInput::PointerDown { at, .. } if self.tip.contains(*at) || self.about.contains(*at) => {}
            PartInput::PointerDown { at, button, clicks, mods } if self.contains(*at) => {
                self.still = Instant::now();
                self.stir(None);
                let (follows, adds) = if self.options.ctrl_adds { (mods.alt, mods.command) } else { (mods.command, mods.alt) };
                if *button == PointerButton::Primary && follows && !mods.shift && self.follow(*at, adds, context) {
                    return true;
                }
                match button {
                    PointerButton::Primary => {
                        // Shift and Alt always select a block.
                        let adds = if mods.shift { mods.alt } else { adds };
                        self.press(*at, *clicks, mods.shift, adds, context);
                    }
                    PointerButton::Middle => self.press_box(*at, false),
                    PointerButton::Secondary if self.options.has_menu => self.open_menu(*at),
                    _ => return false,
                }
            }
            PartInput::PointerMoved { at, .. } => return self.pointer_moved(*at, context),
            PartInput::PointerLeft => {
                self.stir(None);
                context.redraw();
                return false;
            }
            PartInput::Wheel { at, y, .. } if self.tip.contains(*at) => self.tip.scroll(*y),
            PartInput::Wheel { at, y, .. } if self.about.contains(*at) => self.about.scroll(*y),
            PartInput::PointerUp { button: PointerButton::Primary | PointerButton::Middle, mods, .. } => {
                self.release(mods.command, by);
            }
            PartInput::Wheel { at, x, y, mods } if self.contains(*at) => {
                self.stir(None);
                if mods.command && self.options.wheel_zoom {
                    self.set_zoom(self.zoom - y.signum());
                    return true;
                }
                let times = self.options.wheel * if mods.alt { self.options.fast_wheel } else { 1.0 };
                let (x, y) = (&(x * times), &(y * times));
                // Shift turns the wheel sideways. What is too far is taken back when it is drawn.
                let (x, y) = if mods.shift && *x == 0.0 { (*y, 0.0) } else { (*x, *y) };
                self.view.scroll(y);
                self.scroll_x = (self.scroll_x + x).max(0.0);
            }
            PartInput::Key { key: Some(Key::Menu), .. } => {
                let place = self.surface.caret(self.primary()).unwrap_or(self.area);
                self.open_menu(Point::new(place.x0, place.y1));
            }
            PartInput::Focus(on) => {
                self.still = Instant::now();
                self.focused = *on;
                if !on {
                    // Nothing is dragged to another place without the keyboard.
                    self.drag = self.drag.take().filter(|drag| !matches!(drag.what, Dragged::Moving { .. }));
                    self.release(false, by);
                }
                self.assist_with(context, |assist, view| assist.moved(view, *on));
            }
            _ => return false,
        }
        self.tell();
        true
    }

    fn typed(&mut self, text: &str, context: &PartContext<'_>, with: impl FnOnce(&mut TextView) -> bool) {
        self.still = Instant::now();
        self.stir(None);
        if with(&mut self.view) {
            self.tell();
            let by = actor(context.origin);
            self.assist_with(context, |assist, view| assist.typed(text, view, by));
        }
    }

    fn compose(&mut self, change: &CompositionEvent, context: &PartContext<'_>) {
        // A refusal means that the input method spoke out of turn; the text stays as it is.
        if self.composed.apply(change.clone()).is_err() {
            return;
        }
        let text = if let CompositionEvent::Commit(text) = change { text } else { "" };
        let by = actor(context.origin);
        self.typed(text, context, |view| view.compose(step(change), by));
    }

    fn press(&mut self, at: Point, clicks: u32, extend: bool, add: bool, context: &mut PartContext<'_>) {
        if self.popup.contains(at) {
            if let Some(entry) = self.popup.entry_at(at) {
                self.choose(entry, context);
            }
            return;
        }
        let by = actor(context.origin);
        let (scrolled, _) = self.view.scrolled();
        if self.down.contains(context.design, at) {
            if let Some(to) = self.down.press(context.design, at, scrolled.into()) {
                self.view.scroll(to as f32 - scrolled);
            }
            return;
        }
        if self.across.contains(context.design, at) {
            if let Some(to) = self.across.press(context.design, at, self.scroll_x.into()) {
                self.scroll_x = to as f32;
            }
            return;
        }
        if let Some(which) = self.around.at(at) {
            self.assist_with(context, |assist, view| assist.press_extra(which, view, by));
            return;
        }
        let Some(hit) = self.surface.hit(at).filter(|_| !self.composed.composing()) else { return };
        if let Some(which) = hit.inlay.filter(|_| clicks == 1) {
            self.assist_with(context, |assist, view| assist.press_extra(Extra::Between(which), view, by));
        }
        match hit.zone {
            Zone::Fold => return self.view.toggle_fold(hit.line),
            // Beside the numbers a press takes the whole line.
            Zone::Margin => self.view.press(hit.caret.at, false, if extend { 1 } else { 3 }, extend, false),
            _ => {
                let taken = self.assist_with(context, |assist, view| assist.press(hit.caret.at, clicks, view, by));
                if taken == Some(true) {
                    return;
                }
                if extend && add {
                    return self.press_box(at, true);
                }
                let selected = self.view.selections().is_selected(hit.caret.at);
                let bare = clicks == 1 && !extend && !add && !self.view.is_read_only();
                if selected && bare && self.options.drag_text {
                    self.drag = Some(Drag { at, what: Dragged::Moving { pressed: hit.caret, to: None } });
                    return;
                }
                if self.options.selects_block && clicks == 1 && !add {
                    return self.press_box(at, extend);
                }
                self.view.press(hit.caret.at, hit.caret.ends_row, clicks, extend, add);
            }
        }
        self.drag = Some(Drag { at, what: Dragged::Selecting });
    }

    /// Ctrl was down: goes where the text at the pointer points to. Whether it did.
    fn follow(&mut self, at: Point, aside: bool, context: &PartContext<'_>) -> bool {
        let covered = self.popup.contains(at) || self.around.at(at).is_some() || self.composed.composing();
        let Some(hit) = self.surface.hit(at).filter(|hit| !covered && hit.zone == Zone::Text) else { return false };
        let by = actor(context.origin);
        self.assist_with(context, |assist, view| assist.follow(hit.caret.at, aside, view, by)) == Some(true)
    }

    /// `from_caret`: the block begins at the caret, and not at the pointer.
    fn press_box(&mut self, at: Point, from_caret: bool) {
        let Some(hit) = self.surface.hit(at).filter(|_| !self.composed.composing()) else { return };
        self.view.press_box(hit.line, seen_column(&self.view, &hit), from_caret);
        self.drag = Some(Drag { at, what: Dragged::Box });
    }

    fn pointer_moved(&mut self, at: Point, context: &mut PartContext<'_>) -> bool {
        let (scrolled, _) = self.view.scrolled();
        if let Some(to) = self.down.drag(context.design, at, scrolled.into()) {
            self.view.scroll(to as f32 - scrolled);
            context.redraw();
        } else if let Some(to) = self.across.drag(context.design, at, self.scroll_x.into()) {
            self.scroll_x = to as f32;
            context.redraw();
        } else if self.drag.is_some() {
            self.drag_to(at);
            self.tell();
            context.cursor(CursorShape::Text);
            context.redraw();
        } else if !self.contains(at) {
            self.stir(None);
            return false;
        } else if self.tip.contains(at) || self.about.contains(at) {
            // An explanation stays while the pointer is in it.
        } else {
            let over = |at: Option<Point>| at.and_then(|at| self.around.at(at));
            let changes = over(self.pointer) != over(Some(at));
            // The next frame starts to wait; while one waits already it sees where the pointer went.
            if changes || self.told_rest || self.pointer.is_none() {
                context.redraw();
            }
            self.stir(Some(at));
            let covered = self.popup.contains(at)
                || self.around.at(at).is_some()
                || self.down.contains(context.design, at)
                || self.across.contains(context.design, at);
            let zone = self.surface.hit(at).map(|hit| hit.zone);
            if !covered && matches!(zone, Some(Zone::Text | Zone::Beside)) {
                context.cursor(CursorShape::Text);
            }
        }
        true
    }

    /// The button went up. `copy`: dragged text also stays where it was.
    fn release(&mut self, copy: bool, by: Actor) {
        match self.drag.take().map(|drag| drag.what) {
            Some(Dragged::Moving { to: Some(to), .. }) => {
                if !self.view.selections().is_selected(to.at) {
                    self.view.move_selected(to.at, copy, by);
                }
            }
            // It was only a click in the selected text.
            Some(Dragged::Moving { pressed, to: None }) => {
                self.view.press(pressed.at, pressed.ends_row, 1, false, false);
                self.view.release();
            }
            Some(_) => self.view.release(),
            None => {}
        }
        self.down.release();
        self.across.release();
    }

    /// The menu belongs to what is selected, or else to the place of the pointer.
    fn open_menu(&mut self, at: Point) {
        let Some(hit) = self.surface.hit(at).filter(|_| !self.composed.composing()) else { return };
        let place = hit.caret.at;
        let cursors = self.view.selections().cursors.cursors();
        let chosen = |one: &Cursor| one.head == place || one.range().contains(&place);
        if !cursors.iter().any(chosen) {
            self.view.press(place, hit.caret.ends_row, 1, false, false);
            self.view.release();
        }
        let mut entries = self.with_assist(|assist, view| assist.menu(place, view)).unwrap_or_default();
        let given = entries.len();
        let usual = USUAL.iter().map(|(_, words)| ListEntry { text: (*words).to_owned(), ..ListEntry::default() });
        entries.extend(usual);
        self.popup.close();
        self.menu = Some(Menu { at, entries, given, chosen: None });
    }

    fn menu_input(&mut self, input: &PartInput<'_>, context: &mut PartContext<'_>) -> bool {
        let Some(menu) = &mut self.menu else { return false };
        let many = menu.entries.len();
        match input {
            PartInput::Key { key: Some(Key::Down), .. } => {
                menu.chosen = Some(menu.chosen.map_or(0, |chosen| (chosen + 1) % many));
            }
            PartInput::Key { key: Some(Key::Up), .. } => {
                menu.chosen = Some(menu.chosen.map_or(many - 1, |chosen| (chosen + many - 1) % many));
            }
            PartInput::Key { key: Some(Key::Enter), .. } => {
                if let Some(chosen) = menu.chosen {
                    self.choose(chosen, context);
                }
            }
            PartInput::PointerMoved { at, .. } => {
                let under = self.popup.entry_at(*at);
                if under.is_some() && under != menu.chosen {
                    menu.chosen = under;
                    context.redraw();
                }
            }
            PartInput::PointerDown { at, .. } => match self.popup.entry_at(*at) {
                Some(entry) => self.choose(entry, context),
                None if self.popup.contains(*at) => {}
                None => self.menu = None,
            },
            PartInput::Key { key: Some(Key::Escape), .. } | PartInput::Wheel { .. } => self.menu = None,
            PartInput::Focus(on) => {
                self.menu = None;
                return self.input(&PartInput::Focus(*on), context);
            }
            // What is typed goes to the text.
            PartInput::Text(_) | PartInput::Compose { .. } => {
                self.menu = None;
                return self.input(input, context);
            }
            _ => return false,
        }
        true
    }

    /// An entry of the menu or of the list was pressed.
    pub(crate) fn choose(&mut self, entry: usize, context: &mut PartContext<'_>) {
        let by = actor(context.origin);
        match self.menu.take() {
            Some(menu) if entry >= menu.given => {
                if let Some((command, _)) = USUAL.get(entry - menu.given) {
                    self.run(command, context);
                }
            }
            Some(_) => _ = self.assist_with(context, |assist, view| assist.menu_pick(entry, view, by)),
            None => _ = self.assist_with(context, |assist, view| assist.pick(entry, view, by)),
        }
        self.popup.close();
        self.tell();
    }

    /// Where is typed, for the input method.
    pub fn text_focus(&self) -> Option<PartText> {
        if let Some(between) = self.between.as_ref().filter(|between| between.focused) {
            return between.text_focus();
        }
        let rect = |rect: Rect| LogicalRect {
            x: rect.x0.into(),
            y: rect.y0.into(),
            width: rect.w().into(),
            height: rect.h().into(),
        };
        // A caret that is scrolled away: the input method stays beside the text.
        let corner = Rect::xywh(self.area.x0, self.area.y0, 1.0, self.look.line_height);
        let place = self.surface.typing_place(self.primary()).unwrap_or(corner);
        // The caret is given where it is shown, so as content that is scrolled by the place of the field.
        let (scroll_x, scroll_y) = (f64::from(self.area.x0), f64::from(self.area.y0));
        let caret = CaretPlace { viewport: rect(self.area), caret: rect(place), scroll_x, scroll_y };
        Some(PartText { field: node_key(&self.id), accepts_ime: !self.view.is_read_only(), caret })
    }
}

/// The line, and the rows of room above it.
fn room(look: &LineLook) -> (usize, f32) {
    (look.line, look.room_above)
}

/// The column of the pointer in its line, counted from 0, also behind the end of it.
fn seen_column(view: &TextView, hit: &Hit) -> usize {
    if hit.is_first {
        return hit.column;
    }
    // A later row of a line that wraps.
    let (text, _) = view.document().text();
    let before = text.byte_slice_to_string(text.line_to_byte(hit.line).unwrap_or(hit.caret.at)..hit.caret.at);
    let tab = view.document().indent().width.max(1);
    before.chars().fold(0, |at, letter| if letter == '\t' { (at / tab + 1) * tab } else { at + 1 })
}

/// The look of a view that is zoomed by this many logical pixels. The width of a tab and the wrapping are those of the
/// text when it is drawn.
fn look_of(options: &Options, zoom: f32) -> Look {
    let size = (options.size + zoom).clamp(*SIZES.start(), *SIZES.end());
    Look {
        style: RunStyle { size, weight: if options.bold { 700 } else { 400 }, mono: true, tnum: false },
        line_height: options.line_height_of(size),
        tab: 4,
        numbers: options.numbers,
        folds: options.folds,
        rulers: options.rulers.clone(),
        blanks: options.blanks,
        current_line: options.current_line,
        caret_width: if options.caret_width > 0.0 { options.caret_width } else { 2.0 },
        wraps: false,
    }
}

/// A step of the input method, as every editor takes it.
fn step(change: &CompositionEvent) -> Composition {
    match change.clone() {
        CompositionEvent::Enabled => Composition::Enabled,
        CompositionEvent::Preedit { text, cursor } => Composition::Preedit { text, cursor },
        CompositionEvent::Commit(text) => Composition::Commit(text),
        CompositionEvent::Cancel => Composition::Cancel,
        CompositionEvent::Disabled => Composition::Disabled,
    }
}

/// Only what the hardware sent counts as the person. Another program can be one that a model steers, and a message that a
/// program posts itself has no origin.
pub fn actor(origin: Origin) -> Actor {
    match origin {
        Origin::OperatorDevice => Actor::Person,
        Origin::ModelAction(_) | Origin::OtherProgram | Origin::Unattributed => Actor::Model,
    }
}
