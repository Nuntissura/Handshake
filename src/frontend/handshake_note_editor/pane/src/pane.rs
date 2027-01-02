//! What is done in a note, and its drawing as a whole.

use std::ops::Range;
use std::sync::Arc;
use std::time::{Duration, Instant};

use handshake_note_editing::{self as editing, Change, Selection};
use handshake_note_presentation::{CalloutType, CalloutTypes, CodeColours, Folds, NoteOptions, View};
use handshake_note_structure::{Callout, Colour, Footnote, Replaced, Signs, Structure, What};
use handshake_rich_editor_embed_loading::{EmbedSource, EmbedWish, NoteEmbeds};
use handshake_shell_part::shortcuts::Context;
use handshake_shell_part::{
    node_key, CaretPlace, CursorShape, LogicalRect, MotionPreference, PartContext, PartFrame, PartInput, PartText,
    PartWaker, Spot as MenuSpot,
};
use handshake_shell_window::PointerButton;
use handshake_text_pane::{actor, Bar, Popup};
use handshake_text_view_session::{Actor, Assist, Composition, Cursor, Edit, TextDocument, TextView};
use kumihimo_ui::composition::{CompositionEvent, CompositionState};
use kumihimo_ui::controls::{Key, Mods};
use kumihimo_ui::design::Design;
use kumihimo_ui::display::{ImageId, Prim};
use kumihimo_ui::geom::{Point, Rect};
use kumihimo_ui::paint::ImageRef;
use kumihimo_ui::text::Text;
use kumihimo_ui::tokens::ColorToken;
use kumihimo_ui::tree::Axis;

use crate::choose::{Choose, Subject};
use crate::commands;
use crate::embeds::Embeds;
use crate::links::{Followed, LinkKind};
use crate::line::{of_highlight, Spot, ICON, LINE};
use crate::rows::{Rows, Shown};

const BLINK: Duration = Duration::from_millis(530);
/// While the pointer is held above or under the text.
const SOON: Duration = Duration::from_millis(30);
const LANE: f32 = 12.0;
/// A line that is longer is hard to read.
const WIDEST: f32 = 720.0;
const SIDE: f32 = 28.0;
const TOP: f32 = 16.0;

/// One view of a note. Places are logical pixels of the part that holds it.
pub struct NotePane {
    pub(crate) id: String,
    name: String,
    pub(crate) view: TextView,
    /// The revision that `shown` has.
    seen: u64,
    pub(crate) shown: Shown,
    /// The next drawing scrolls to the caret.
    shows_caret: bool,
    /// Something changed that lines are made of.
    stale: bool,
    pub(crate) rows: Rows,
    pub(crate) area: Rect,
    /// Where the text stands in it.
    pub(crate) column: Rect,
    pub(crate) focused: bool,
    /// The cursor at this byte stands at the end of a line on the screen, not at the start of the next one.
    at_line_end: Option<usize>,
    /// Where moving up and down began, for the cursors at these bytes.
    goals: (Vec<usize>, Vec<f32>),
    selecting: Option<Point>,
    still: Instant,
    bar: Bar,
    pub(crate) choose: Option<Choose>,
    /// What takes part in the typing from outside, with the revision and the cursors that it knows, and its list.
    assist: Option<Box<dyn Assist>>,
    told: u64,
    told_cursors: Vec<Cursor>,
    pub(crate) list: Popup,
    pub(crate) followed: Option<Followed>,
    /// Where something that is dragged over the text would land.
    pub(crate) landing: Option<usize>,
    options: NoteOptions,
}

/// Something in a line that a press does more with than place the cursor.
enum Target {
    Check(usize),
    Fold(usize),
    Swatch(usize, Option<Colour>),
    /// The icon of a callout.
    Icon(usize),
}

impl NotePane {
    /// `id` is that of the text for assistive tools: it begins with the id of the part and a dot.
    pub fn new(id: &str, name: &str, document: Arc<TextDocument>, view: View, waker: PartWaker) -> Self {
        let (text, seen) = document.text();
        let shown = Shown {
            note: Structure::new(text.to_string()),
            view,
            folds: Folds::default(),
            types: CalloutTypes::default(),
            cursors: Vec::new(),
            colours: CodeColours::new(Arc::new(move || waker.wake())),
            composed: CompositionState::default(),
            composing_at: None,
            embeds: None,
        };
        Self {
            id: id.to_owned(),
            name: name.to_owned(),
            view: TextView::new(document),
            shows_caret: false,
            seen,
            shown,
            stale: true,
            rows: Rows::default(),
            area: Rect::default(),
            column: Rect::default(),
            focused: false,
            at_line_end: None,
            goals: Default::default(),
            selecting: None,
            still: Instant::now(),
            bar: Bar::new(Axis::Column),
            choose: None,
            assist: None,
            told: seen,
            told_cursors: Vec::new(),
            list: Popup::default(),
            followed: None,
            landing: None,
            options: NoteOptions::default(),
        }
    }

    /// What loads the embeds of this note, for this view alone. Without it an embed is shown as a link.
    pub fn set_embeds(&mut self, loads: NoteEmbeds) {
        self.shown.embeds = Some(Embeds::new(&self.id, loads));
        self.rows.forget();
    }

    /// A picture that was drawn here.
    pub fn image(&self, image: ImageId) -> Option<ImageRef<'_>> {
        self.shown.embeds.as_ref()?.image(image)
    }

    /// The embed under a point of the part, and that point from its top left.
    fn embed_at(&self, at: Point) -> Option<(EmbedSource, Point)> {
        let at = self.inside(at);
        self.rows.in_view().find_map(|(_, top, line)| {
            let at = Point::new(at.x, at.y - top);
            let placed = line.embeds.iter().find(|placed| placed.rect.contains(at))?;
            Some((placed.source.clone(), Point::new(at.x - placed.rect.x0, at.y - placed.rect.y0)))
        })
    }

    /// The pointer on an embed or an enlarged picture, which Escape closes. Whether that took it.
    fn embed_input(&mut self, input: &PartInput<'_>, by: Actor, context: &mut PartContext<'_>) -> bool {
        let over = match input {
            PartInput::PointerMoved { at, .. } | PartInput::PointerDown { at, .. } | PartInput::PointerUp { at, .. } => {
                self.embed_at(*at).filter(|_| self.contains(*at))
            }
            _ => None,
        };
        let over = over.as_ref().map(|(source, at)| (source, *at));
        let from = |at: &Point| Point::new(at.x - self.area.x0, at.y - self.area.y0);
        let Some(embeds) = &mut self.shown.embeds else { return false };
        let is_enlarged = embeds.is_enlarged();
        match input {
            PartInput::PointerMoved { at, .. } => {
                if embeds.pointer_moved(over, from(at)) {
                    context.redraw();
                }
                is_enlarged
            }
            PartInput::PointerDown { at, button: PointerButton::Primary, .. } => embeds.pointer_down(over, from(at)),
            PartInput::PointerUp { at, button: PointerButton::Primary, .. } => {
                if let Some((source, wish)) = embeds.pointer_up(over, from(at)) {
                    self.grant(&source, wish, by);
                }
                is_enlarged
            }
            PartInput::Key { key: Some(Key::Escape), .. } if is_enlarged => {
                embeds.close_enlarged();
                true
            }
            PartInput::Focus(_) | PartInput::PointerLeft => false,
            _ => is_enlarged,
        }
    }

    /// What an embed asks of the page.
    pub(crate) fn grant(&mut self, source: &EmbedSource, wish: EmbedWish, by: Actor) {
        match wish {
            EmbedWish::Open(target) => {
                self.followed = Some(Followed { target, kind: LinkKind::Embed, in_new_tab: false });
            }
            EmbedWish::Remove(_) => {
                let found = self.rows.in_view().find_map(|(_, _, line)| {
                    let at = line.embeds.iter().position(|placed| placed.source == *source)?;
                    line.row.embeds.get(at).map(|embed| embed.range.clone())
                });
                if let Some(range) = found {
                    let old = self.shown.note.text()[range.clone()].to_owned();
                    self.replace(range, &old, "", by);
                }
            }
        }
    }

    /// What takes part in the typing, such as the list of notes after `[[`.
    pub fn set_assist(&mut self, mut assist: Box<dyn Assist>) {
        assist.opened(self.view.document());
        self.assist = Some(assist);
    }

    fn with_assist<T>(&mut self, ask: impl FnOnce(&mut dyn Assist, &mut TextView) -> T) -> Option<T> {
        self.assist.as_deref_mut().map(|assist| ask(assist, &mut self.view))
    }

    /// For what came from the person, a model or another program: it may put in what is on the clipboard.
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
    fn tell(&mut self) {
        let Self { assist: Some(assist), view, shows_caret, .. } = self else { return };
        // The cursors of the view follow the text first.
        *shows_caret |= view.take_show_caret();
        view.lay_out((1.0, 1.0), 1.0, 1.0);
        let revision = view.document().revision();
        let changes = view.document().changes_since(self.told).unwrap_or_default();
        self.told = changes.last().map_or(revision, |change| change.revision);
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

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn document(&self) -> &Arc<TextDocument> {
        self.view.document()
    }

    pub fn contains(&self, at: Point) -> bool {
        self.area.contains(at)
    }

    pub fn view(&self) -> View {
        self.shown.view
    }

    /// Changes the view. What is at the top stays there, and so do the selections.
    pub fn set_view(&mut self, view: View) {
        self.shown.view = view;
        self.choose = None;
        self.stale = true;
    }

    pub fn set_options(&mut self, options: NoteOptions) {
        self.options = options;
    }

    /// The person's own types of callouts.
    pub fn set_callout_types(&mut self, own: &[CalloutType]) {
        if self.shown.types.own() != own {
            self.shown.types.set_own(own.to_vec());
            self.stale = true;
        }
    }

    /// The footnotes in the order of the text, as it is now.
    pub fn footnotes(&mut self) -> &[Footnote] {
        self.sync();
        self.shown.note.footnotes()
    }

    pub fn text(&mut self) -> &str {
        self.sync();
        self.shown.note.text()
    }

    /// Puts the cursor at this byte and shows it.
    pub fn go_to(&mut self, at: usize) {
        self.select(at..at);
    }

    /// Selects this stretch, as far as the text has it, and shows it.
    pub fn select(&mut self, range: Range<usize>) {
        self.sync();
        let text = self.shown.note.text();
        let on_character = |at: usize| (0..=at.min(text.len())).rev().find(|at| text.is_char_boundary(*at)).unwrap_or(0);
        self.view.set_selections(vec![Cursor::selection(on_character(range.start), on_character(range.end))]);
    }

    /// The byte at which the last cursor stands.
    pub fn caret(&self) -> usize {
        self.cursors().last().map_or(0, |cursor| cursor.head)
    }

    /// What is selected, when it is within one line: to search for it.
    pub fn selected_words(&self) -> Option<&str> {
        let range = self.cursors().last()?.range();
        self.shown.note.text().get(range).filter(|words| !words.is_empty() && !words.contains('\n'))
    }

    /// Replaces this stretch of the note when its text still is `old`. Whether it did.
    pub fn replace(&mut self, range: Range<usize>, old: &str, new: &str, by: Actor) -> bool {
        self.sync();
        self.shown.note.text().get(range.clone()) == Some(old)
            && self.apply(Change { what: "Edit", edits: vec![(range, new.to_owned())], selections: Vec::new() }, by)
    }

    /// Takes over the text and the cursors as they are now.
    pub(crate) fn sync(&mut self) {
        self.view.document().take_incoming();
        // Laying out the view answers the wish to show the caret, so that is asked first.
        self.shows_caret |= self.view.take_show_caret();
        // The sizes are only for rows of its own, which are not used here.
        self.view.lay_out((1.0, 1.0), 1.0, 1.0);
        let (text, revision) = self.view.document().text();
        if revision != self.seen {
            self.seen = revision;
            let new = text.to_string();
            let edit = Edit::between(self.shown.note.text().as_bytes(), new.as_bytes());
            if let Some(Edit { start, old_end, new_end, .. }) = edit {
                let edit = Replaced { at: start, removed: old_end - start, inserted: new_end - start };
                self.shown.note.edit(start, edit.removed, &new[start..new_end]);
                self.shown.folds.follow(edit);
                self.rows.follow(edit);
                self.stale = true;
            }
        }
        let shows = self.focused && self.shown.view == View::Layout;
        let cursors: Vec<_> = if shows { self.cursors().iter().map(Cursor::range).collect() } else { Vec::new() };
        if cursors != self.shown.cursors {
            self.shown.cursors = cursors;
            self.stale = true;
        }
    }

    pub(crate) fn cursors(&self) -> &[Cursor] {
        self.view.selections().cursors.cursors()
    }

    fn selections(&self) -> Vec<Selection> {
        self.cursors().iter().map(|one| Selection { anchor: one.anchor, head: one.head }).collect()
    }

    fn spot(&self, head: usize) -> Spot {
        (head, self.at_line_end == Some(head))
    }

    /// Puts a change in the text as one step of its history. Whether it did.
    fn apply(&mut self, change: Change, by: Actor) -> bool {
        // A change that someone else made in between is not overwritten.
        let done = self.view.document().change(by, change.what, self.seen, &change.edits).is_ok();
        if done && !change.selections.is_empty() {
            let cursors = change.selections.iter().map(|one| Cursor::selection(one.anchor, one.head));
            self.view.set_selections(cursors.collect());
        }
        self.sync();
        done
    }

    fn arrange(&mut self, design: &Design, text: &mut Text) {
        self.sync();
        let resized = self.rows.resize(self.column.w(), self.column.h());
        if std::mem::take(&mut self.stale) || resized {
            self.rows.renew(&self.shown);
        }
        self.rows.forget();
        self.rows.lay_out(&mut self.shown, (design, text));
    }

    pub fn draw(&mut self, area: Rect, frame: &mut PartFrame<'_>) {
        self.area = area;
        self.focused = frame.focused;
        let widest = if self.options.readable_lines { WIDEST } else { f32::INFINITY };
        let width = (area.w() - LANE - 2.0 * SIDE).clamp(80.0, widest);
        let left = area.x0 + ((area.w() - LANE - width) / 2.0).max(SIDE);
        self.column = Rect::new(left, area.y0 + TOP, left + width, area.y1.max(area.y0 + TOP + LINE));
        if self.select_beside() {
            frame.again = Some(SOON);
        }
        self.tell();
        self.with_assist(|assist, view| assist.frame(view));
        self.sync();
        let head = self.view.caret();
        self.shown.composing_at = self.shown.composed.composing().then_some(head);
        if let Some(embeds) = &mut self.shown.embeds {
            embeds.begin(self.shown.view, self.column.w(), (area.w(), area.h()), frame.scale);
        }
        self.arrange(frame.design, frame.text);
        if std::mem::take(&mut self.shows_caret) && self.rows.many() > 0 {
            let spot = self.spot(head);
            self.rows.show(spot, &mut self.shown, (frame.design, frame.text));
        }

        frame.list.push(Prim::PushScissor(area));
        let selections: Vec<_> = self.cursors().iter().map(Cursor::range).filter(|range| !range.is_empty()).collect();
        for (_, top, line) in self.rows.in_view() {
            let at = Point::new(self.column.x0, self.column.y0 + top);
            line.draw(frame.design, at, self.column.w(), &selections, frame.list);
            if let Some(embeds) = &mut self.shown.embeds {
                embeds.draw(line, at, frame.list);
            }
        }
        if let Some(embeds) = &mut self.shown.embeds {
            embeds.keep(self.rows.in_view().map(|(_, _, line)| line));
        }
        if self.shown.view != View::Reading && self.blink(frame) {
            let color = frame.design.color(ColorToken::TextPrimary);
            for rect in self.cursors().iter().filter_map(|cursor| self.caret_rect(cursor.head)) {
                frame.list.push(Prim::Rect { rect: Rect::xywh(rect.x0 - 1.0, rect.y0, 2.0, rect.h()), color });
            }
        }
        if let Some(rect) = self.landing.and_then(|at| self.caret_rect(at)) {
            let color = frame.design.color(ColorToken::AccentBase);
            frame.list.push(Prim::Rect { rect: Rect::xywh(rect.x0 - 1.0, rect.y0, 2.0, rect.h()), color });
        }
        let lane = Rect::new(area.x1 - LANE, area.y0, area.x1, area.y1);
        self.bar.place(lane, self.rows.total(), self.column.h(), LINE);
        self.bar.draw(frame.design, self.rows.scroll, frame.list);
        let anchor = self.choose.as_ref().and_then(|choose| {
            let (Subject::Colour(at) | Subject::Type(at)) = choose.subject;
            self.caret_rect(at)
        });
        match (&mut self.choose, anchor) {
            (Some(choose), Some(anchor)) => choose.draw(anchor, area, frame.design, frame.text, frame.list),
            _ => self.choose = None,
        }
        self.draw_list(frame);
        if let Some(embeds) = &mut self.shown.embeds {
            embeds.draw_enlarged(area, frame);
        }
        frame.list.push(Prim::PopScissor);
    }

    /// The list of the assist.
    fn draw_list(&mut self, frame: &mut PartFrame<'_>) {
        let writes = self.focused && self.choose.is_none() && self.shown.view != View::Reading;
        let list = self.assist.as_ref().filter(|_| writes).and_then(|assist| assist.list());
        match list.and_then(|list| Some((self.caret_rect(list.at)?, list))) {
            Some((anchor, list)) => {
                let tools = (frame.design, &mut *frame.text, &mut *frame.list);
                self.list.draw(list.entries, Some(list.chosen), anchor, self.area, tools);
            }
            None => self.list.close(),
        }
    }

    /// An entry of the list was pressed.
    pub(crate) fn pick(&mut self, entry: usize, context: &PartContext<'_>) {
        let by = actor(context.origin);
        self.assist_with(context, |assist, view| assist.pick(entry, view, by));
        self.tell();
    }

    /// Where the caret at this byte stands in the part, when its line is in view.
    pub(crate) fn caret_rect(&self, head: usize) -> Option<Rect> {
        Some(self.rows.caret(self.spot(head))?.translate(self.column.x0, self.column.y0))
    }

    /// Whether the caret is seen now. Asks for the frame in which that changes.
    fn blink(&self, frame: &mut PartFrame<'_>) -> bool {
        if !frame.focused || frame.motion != MotionPreference::Normal {
            return frame.focused;
        }
        let since = self.still.elapsed().as_millis();
        let left = BLINK - Duration::from_millis((since % BLINK.as_millis()) as u64);
        frame.again = Some(frame.again.map_or(left, |again| again.min(left)));
        since / BLINK.as_millis() % 2 == 0
    }

    // The cursors. Lines wrap by the real width of their letters, so moving over them is worked out here.

    fn heads(&self) -> Vec<usize> {
        self.cursors().iter().map(|cursor| cursor.head).collect()
    }

    fn move_lines(&mut self, lines: isize, extend: bool, (design, text): (&Design, &mut Text)) {
        let heads = self.heads();
        let goals = if self.goals.0 == heads { std::mem::take(&mut self.goals.1) } else { Vec::new() };
        let (mut moved, mut kept, mut ends) = (Vec::new(), Vec::new(), None);
        for (index, head) in heads.iter().enumerate() {
            let mut spot = self.spot(*head);
            let mut goal = goals.get(index).copied();
            for _ in 0..lines.unsigned_abs() {
                let (next, x) = self.step(spot, lines > 0, goal, (design, &mut *text));
                goal = Some(x);
                if next == spot {
                    break;
                }
                spot = next;
            }
            moved.push(spot.0);
            kept.push(goal.unwrap_or_default());
            ends = spot.1.then_some(spot.0);
        }
        self.view.move_heads(&moved, extend);
        // Cursors that met became one, and then begin anew.
        self.goals = if self.heads() == moved { (moved, kept) } else { Default::default() };
        self.at_line_end = ends;
    }

    /// One line on the screen up or down, towards the x where the moving began.
    fn step(&mut self, spot: Spot, down: bool, goal: Option<f32>, (design, text): (&Design, &mut Text)) -> (Spot, f32) {
        let end = self.shown.note.text().len();
        let mut row = self.rows.row_of(spot.0);
        let Some(line) = self.rows.line(row, &mut self.shown, (design, &mut *text)) else { return (spot, 0.0) };
        let goal = goal.unwrap_or_else(|| line.caret(spot).map_or(0.0, |caret| caret.x0));
        let start = line.row.range.start;
        let own = spot.0.clamp(start, line.row.range.end) - start;
        let by = if down { 1 } else { -1 };
        if let Some((at, ends, _)) = line.laid.vertical(own, spot.1, by, Some(goal - line.x)) {
            return ((start + at, ends), goal);
        }
        loop {
            let next = if down { Some(row + 1).filter(|next| *next < self.rows.many()) } else { row.checked_sub(1) };
            let Some(next) = next else { return ((if down { end } else { 0 }, false), goal) };
            row = next;
            if self.rows.has_text(row) {
                break;
            }
        }
        let Some(line) = self.rows.line(row, &mut self.shown, (design, text)) else { return (spot, goal) };
        let y = if down { line.above } else { line.above + line.inner() };
        (line.hit(Point::new(goal, y)), goal)
    }

    fn line_edge(&mut self, end: bool, extend: bool, (design, text): (&Design, &mut Text)) {
        let (mut moved, mut ends) = (Vec::new(), None);
        for head in self.heads() {
            let (at, ends_line) = self.spot(head);
            let row = self.rows.row_of(at);
            let spot = self.rows.line(row, &mut self.shown, (design, &mut *text)).map(|line| {
                let start = line.row.range.start;
                let own = at.clamp(start, line.row.range.end) - start;
                let (own, ends) = line.laid.line_edge(own, ends_line, end);
                (start + own, ends)
            });
            let (at, ends_line) = spot.unwrap_or((at, false));
            moved.push(at);
            ends = ends_line.then_some(at);
        }
        self.view.move_heads(&moved, extend);
        self.at_line_end = ends;
    }

    // Commands.

    /// Where the person works, for the conditions of shortcuts. With the list open it is nowhere, so that its keys come to
    /// [`Self::input`].
    pub fn key_context(&self) -> Context {
        if self.choose.is_some() {
            return Context::default();
        }
        if self.shown.view == View::Reading {
            return Context::of(&["noteReading", "textInputFocus"]);
        }
        let mut names = vec!["noteFocus", "textInputFocus", "inputFocus"];
        let in_list = self.shown.note.line_at(self.view.caret()).is_some_and(|(_, _, line)| line.depth > 0);
        if in_list {
            names.push("noteInList");
        }
        names.extend(self.assist.iter().flat_map(|assist| assist.context()));
        Context::of(&names)
    }

    /// The commands that it carries out.
    pub fn runs() -> Vec<&'static str> {
        let mut names: Vec<_> = commands::COMMANDS.iter().copied().chain(TextView::commands()).collect();
        names.sort_unstable();
        names.dedup();
        // The lines of a note always wrap.
        names.retain(|name| *name != "toggle_word_wrap");
        names
    }

    /// A command of `handshake_shortcuts`. False: it is not for a note, or does nothing here.
    pub fn run(&mut self, command: &str, context: &mut PartContext<'_>) -> bool {
        // What is composed stands at the caret, which stays there until it ends.
        if self.shown.composed.composing() {
            return false;
        }
        let by = actor(context.origin);
        let writes = self.shown.view != View::Reading;
        let taken = writes && self.assist_with(context, |assist, view| assist.run(command, view, by)) == Some(true);
        let done = taken || self.run_own(command, context);
        self.tell();
        done
    }

    fn run_own(&mut self, command: &str, context: &mut PartContext<'_>) -> bool {
        let by = actor(context.origin);
        self.still = Instant::now();
        self.sync();
        let reading = self.shown.view == View::Reading;
        if let Some(done) = self.run_move(command, by, context) {
            return done;
        }
        match command {
            "toggle_reading_view" => self.set_view(if reading { View::Layout } else { View::Reading }),
            "toggle_source_view" => {
                self.set_view(if self.shown.view == View::Source { View::Layout } else { View::Source });
            }
            "scroll_line_up" => self.rows.scroll -= f64::from(LINE),
            "scroll_line_down" => self.rows.scroll += f64::from(LINE),
            "scroll_page_up" => self.rows.scroll -= f64::from(self.column.h() - LINE),
            "scroll_page_down" => self.rows.scroll += f64::from(self.column.h() - LINE),
            "copy" => return self.copy(context),
            "select_all" => return self.run_in_view(command, by),
            "follow_link" | "follow_link_in_new_tab" => {
                return self.follow_link(self.view.caret(), command == "follow_link_in_new_tab");
            }
            "toggle_callout_fold" => return self.fold_at(self.view.caret()),
            _ if reading => return false,
            // The text goes only when it is on the clipboard.
            "cut" => return self.copy(context) && self.run_in_view("cut", by),
            "paste" | "paste_plain" => {
                let text = context.paste().ok().flatten();
                return text.is_some_and(|text| self.view.paste(&text, by));
            }
            "change_callout_type" => return self.choose_type(self.view.caret()),
            "insert_paragraph_break" if !self.options.smart_lists => return self.view.insert("\n", by),
            _ => {
                return match commands::change(command, &self.shown.note, &self.selections()) {
                    Some(Some(change)) => self.apply(change, by),
                    Some(None) => false,
                    // With several cursors each gets a plain new line.
                    None if command == "insert_paragraph_break" => self.view.insert("\n", by),
                    None => self.run_in_view(command, by),
                };
            }
        }
        true
    }

    /// Moving and selecting. `None`: it is another command.
    fn run_move(&mut self, command: &str, by: Actor, context: &mut PartContext<'_>) -> Option<bool> {
        let (step, extend) = match command.strip_prefix("move_cursor_") {
            Some(step) => (step, false),
            None => (command.strip_prefix("select_")?, true),
        };
        let page = (self.column.h() / LINE - 1.0).max(1.0) as isize;
        let lines = match step {
            "up" => -1,
            "down" => 1,
            "page_up" => -page,
            "page_down" => page,
            "left" | "right" | "word_left" | "word_right" | "line_start" | "line_end" | "doc_start" | "doc_end" => 0,
            _ => return None,
        };
        if self.shown.view == View::Reading && !extend {
            // No cursor is shown there, so that the keys scroll.
            self.rows.scroll = match step {
                "doc_start" => 0.0,
                "doc_end" => self.rows.furthest(),
                _ => self.rows.scroll + f64::from(lines as f32 * LINE),
            };
            return Some(true);
        }
        let tools = (context.design, &mut *context.text);
        match step {
            _ if lines != 0 => self.move_lines(lines, extend, tools),
            "line_start" | "line_end" => self.line_edge(step == "line_end", extend, tools),
            _ => return Some(self.run_in_view(command, by)),
        }
        Some(true)
    }

    fn run_in_view(&mut self, command: &str, by: Actor) -> bool {
        self.at_line_end = None;
        // What is hidden has no place for a cursor.
        let hidden = self.rows.in_view().flat_map(|(_, _, line)| &line.row.instead);
        let hidden = hidden.filter(|one| one.shown.is_empty()).map(|one| one.range.clone());
        let hidden = hidden.collect();
        self.view.set_hidden(hidden);
        self.view.run(command, by).is_some()
    }

    fn copy(&mut self, context: &mut PartContext<'_>) -> bool {
        self.view.copy_text().is_some_and(|text| context.copy(&text).is_ok())
    }

    /// The innermost callout at this byte, with the bytes of its title line and of everything in it.
    fn callout_at(&self, at: usize) -> Option<(Callout, Range<usize>, Range<usize>)> {
        let (start, block) = self.shown.note.block_at(at)?;
        let holds = |line: &Range<usize>| start + line.start <= at && at <= start + line.end;
        let line = block.lines.iter().position(|line| holds(&line.range))?;
        let mut callout = block.callouts.iter().rfind(|callout| callout.lines.contains(&line))?.clone();
        callout.name_at = start + callout.name_at.start..start + callout.name_at.end;
        let title = &block.lines[callout.lines.start].range;
        let last = &block.lines[callout.lines.end - 1].range;
        Some((callout, start + title.start..start + title.end, start + title.start..start + last.end))
    }

    /// Opens or folds the callout here. The text stays as it is.
    pub(crate) fn fold_at(&mut self, at: usize) -> bool {
        let Some((callout, title, all)) = self.callout_at(at).filter(|(callout, ..)| callout.open.is_some()) else {
            return false;
        };
        let open = self.shown.folds.is_open(title.start, callout.open);
        self.shown.folds.set(title.start, !open);
        // A cursor in the text would hold it open.
        if open && self.cursors().iter().any(|one| one.head > title.end && one.head <= all.end) {
            self.go_to(title.end);
        }
        self.stale = true;
        true
    }

    fn choose_type(&mut self, at: usize) -> bool {
        let Some((callout, ..)) = self.callout_at(at) else { return false };
        let now = self.shown.types.of(&callout.name).name.clone();
        let entries: Vec<_> = self.shown.types.all().map(|kind| (kind.name.clone(), kind.colour)).collect();
        let chosen = entries.iter().position(|(name, _)| *name == now).unwrap_or(0);
        self.choose = Some(Choose::new(Subject::Type(callout.name_at.start), entries, chosen));
        true
    }

    fn choose_colour(&mut self, at: usize, now: Option<Colour>) {
        let mut entries = vec![("No colour sign".to_owned(), of_highlight(None))];
        entries.extend(Colour::ALL.map(|colour| (colour.name().to_owned(), of_highlight(Some(colour)))));
        let chosen = now.and_then(|now| Colour::ALL.iter().position(|one| *one == now)).map_or(0, |place| place + 1);
        self.choose = Some(Choose::new(Subject::Colour(at), entries, chosen));
    }

    /// An entry of the open list was chosen.
    pub(crate) fn choose(&mut self, entry: usize, by: Actor) {
        let Some(choose) = self.choose.take() else { return };
        self.sync();
        let note = &self.shown.note;
        let change = match choose.subject {
            Subject::Type(at) => {
                let name = choose.entries.get(entry).map(|(name, _)| name);
                name.and_then(|name| editing::change_callout_type(note, at, name, &[]))
            }
            Subject::Colour(at) => {
                let colour = entry.checked_sub(1).and_then(|place| Colour::ALL.get(place)).copied();
                editing::highlight(note, &[Selection::caret(at)], colour)
            }
        };
        if let Some(change) = change {
            // The cursors stay where they are.
            self.apply(Change { selections: Vec::new(), ..change }, by);
        }
    }

    /// Ticks the task whose sign begins at this byte, or takes the tick away. Also in the reading view.
    pub(crate) fn tick(&mut self, at: usize, by: Actor) -> bool {
        self.sync();
        let change = editing::tick_at(&self.shown.note, at, &[]);
        change.is_some_and(|change| self.apply(change, by))
    }

    // Input.

    /// Typed and composed text, the pointer and the wheel. True: it was for this text. Keys are commands, for
    /// [`Self::run`], but for those of an open list.
    pub fn input(&mut self, input: &PartInput<'_>, context: &mut PartContext<'_>) -> bool {
        let by = actor(context.origin);
        if self.choose_input(input, by, context) || self.embed_input(input, by, context) {
            return true;
        }
        match input {
            PartInput::Text(text) if self.shown.view != View::Reading => {
                self.typed(text, context, |view| view.type_text(text, by));
            }
            PartInput::Compose { field, change } if *field == node_key(&self.id) => self.compose(change, context),
            PartInput::PointerDown { at, button, clicks, mods } if self.contains(*at) => {
                self.still = Instant::now();
                match button {
                    PointerButton::Primary => self.press(*at, *clicks, *mods, context),
                    PointerButton::Secondary => self.press_second(*at, context),
                    _ => return false,
                }
            }
            PartInput::PointerMoved { at, .. } => return self.pointer_moved(*at, context),
            PartInput::PointerUp { button: PointerButton::Primary, .. } => self.release(),
            PartInput::Wheel { at, y, .. } if self.contains(*at) => self.rows.scroll += f64::from(*y),
            // In a list this key is a command.
            PartInput::Key { key: Some(Key::Tab), mods, .. } if !mods.shift && self.shown.view != View::Reading => {
                self.still = Instant::now();
                self.view.insert("\t", by);
            }
            PartInput::Key { key: Some(Key::Menu), .. } => {
                let place = self.caret_rect(self.view.caret()).unwrap_or(self.column);
                context.menu(MenuSpot::NoteText, Point::new(place.x0, place.y1), &[]);
            }
            PartInput::Focus(on) => {
                self.still = Instant::now();
                self.focused = *on;
                if !on {
                    self.release();
                    self.choose = None;
                }
                self.assist_with(context, |assist, view| assist.moved(view, *on));
            }
            _ => return false,
        }
        self.tell();
        true
    }

    pub(crate) fn typed(&mut self, text: &str, context: &PartContext<'_>, with: impl FnOnce(&mut TextView) -> bool) {
        self.still = Instant::now();
        self.at_line_end = None;
        if with(&mut self.view) {
            self.tell();
            let by = actor(context.origin);
            self.assist_with(context, |assist, view| assist.typed(text, view, by));
        }
    }

    fn compose(&mut self, change: &CompositionEvent, context: &PartContext<'_>) {
        if self.shown.view == View::Reading {
            return;
        }
        // A refusal means that the input method spoke out of turn; the text stays as it is.
        if let Ok(Some(text)) = self.shown.composed.apply(change.clone()) {
            let by = actor(context.origin);
            self.typed(&text, context, |view| view.compose(Composition::Commit(text.clone()), by));
        }
    }

    /// The keys and the pointer while a list is open. False: there is none, or it closed and the input is for the text.
    fn choose_input(&mut self, input: &PartInput<'_>, by: Actor, context: &mut PartContext<'_>) -> bool {
        let Some(choose) = &mut self.choose else { return false };
        match input {
            PartInput::Key { key: Some(key @ (Key::Down | Key::Up)), .. } => choose.step(*key == Key::Down),
            PartInput::Key { key: Some(Key::Enter), .. } => {
                let chosen = choose.chosen;
                self.choose(chosen, by);
            }
            PartInput::Key { key: Some(Key::Escape), .. } => self.choose = None,
            PartInput::Key { .. } => {}
            PartInput::PointerMoved { at, .. } => {
                if let Some(entry) = choose.entry_at(*at).filter(|entry| *entry != choose.chosen) {
                    choose.chosen = entry;
                    context.redraw();
                }
            }
            PartInput::PointerDown { at, .. } if choose.contains(*at) => {
                if let Some(entry) = choose.entry_at(*at) {
                    self.choose(entry, by);
                }
            }
            PartInput::PointerDown { .. } | PartInput::Text(_) | PartInput::Compose { .. } | PartInput::Wheel { .. } => {
                self.choose = None;
                return false;
            }
            _ => return false,
        }
        true
    }

    /// A point of the part in the column of the text.
    fn inside(&self, at: Point) -> Point {
        Point::new(at.x - self.column.x0, at.y - self.column.y0)
    }

    /// The place in the text at a point of the part.
    pub(crate) fn hit(&self, at: Point) -> Option<Spot> {
        let at = self.inside(at);
        let (top, line) = self.rows.at(at.y)?;
        Some(line.hit(Point::new(at.x, at.y - top)))
    }

    fn press(
        &mut self,
        at: Point,
        clicks: u32,
        mods: Mods,
        context: &mut PartContext<'_>,
    ) {
        if self.list.contains(at) {
            if let Some(entry) = self.list.entry_at(at) {
                self.pick(entry, context);
            }
            return;
        }
        let by = actor(context.origin);
        if self.bar.contains(context.design, at) {
            if let Some(to) = self.bar.press(context.design, at, self.rows.scroll) {
                self.rows.scroll = to;
            }
            return;
        }
        match self.target(at) {
            Some(Target::Check(at)) => _ = self.tick(at, by),
            Some(Target::Fold(at)) => _ = self.fold_at(at),
            Some(Target::Swatch(at, now)) => self.choose_colour(at, now),
            Some(Target::Icon(at)) => _ = self.choose_type(at),
            None => {
                let Some((byte, ends)) = self.hit(at) else { return };
                let reading = self.shown.view == View::Reading;
                if (reading || mods.command) && self.follow_link(byte, reading && mods.command) {
                    return;
                }
                let taken = !reading
                    && self.assist_with(context, |assist, view| assist.press(byte, clicks, view, by)) == Some(true);
                if taken {
                    return;
                }
                self.view.press(byte, false, clicks, mods.shift, mods.alt);
                self.at_line_end = ends.then_some(byte);
                self.selecting = Some(at);
            }
        }
    }

    fn target(&self, at: Point) -> Option<Target> {
        let at = self.inside(at);
        let (top, line) = self.rows.at(at.y)?;
        let at = Point::new(at.x, at.y - top);
        if let (Some(rect), Some(check)) = (line.check(), &line.row.check) {
            // A little more than the box, which is small.
            if Rect::new(rect.x0 - 4.0, rect.y0 - 4.0, rect.x1 + 4.0, rect.y1 + 4.0).contains(at) {
                return Some(Target::Check(check.range.start));
            }
        }
        let start = line.row.range.start;
        let reading = self.shown.view == View::Reading;
        let in_line = at.y >= line.above && at.y <= line.above + line.inner();
        // In the reading view the whole title folds, as in Obsidian.
        if line.arrow().is_some_and(|arrow| reading && in_line || arrow.contains(at)) {
            return Some(Target::Fold(start));
        }
        if let Some((place, _)) = line.swatches().into_iter().find(|(_, rect)| rect.contains(at)) {
            let now = line.row.swatches.iter().find(|one| one.range.start == place)?.colour;
            return Some(Target::Swatch(place, now));
        }
        let on_icon = line.icon.is_some() && in_line && at.x < line.x && at.x > line.x - ICON;
        (on_icon && !reading).then_some(Target::Icon(start))
    }

    /// The menu belongs to what is selected, or else to the place of the pointer.
    fn press_second(&mut self, at: Point, context: &mut PartContext<'_>) {
        let Some((byte, _)) = self.hit(at) else { return };
        if !self.cursors().iter().any(|one| one.head == byte || one.range().contains(&byte)) {
            self.view.press(byte, false, 1, false, false);
            self.view.release();
        }
        if self.shown.view != View::Reading {
            // On the name of a callout its types are offered, as in Obsidian, and on the sign of a highlight its colours.
            let on_name = self.shown.note.line_at(byte).is_some_and(|(start, _, line)| {
                let mut names = line.signs.iter().filter(|sign| sign.what == Signs::Callout);
                names.any(|sign| start + sign.range.start <= byte && byte < start + sign.range.end)
            });
            if on_name && self.choose_type(byte) {
                return;
            }
            let pieces = self.shown.note.pieces_at(byte);
            let colour = pieces.into_iter().rev().find_map(|(start, piece)| match piece.what {
                What::Highlight(now) if byte < start + piece.open.end => Some((start + piece.open.start + 2, now)),
                _ => None,
            });
            if let Some((at, now)) = colour {
                return self.choose_colour(at, now);
            }
        }
        context.menu(MenuSpot::NoteText, at, &[]);
    }

    fn pointer_moved(&mut self, at: Point, context: &mut PartContext<'_>) -> bool {
        if let Some(to) = self.bar.drag(context.design, at, self.rows.scroll) {
            self.rows.scroll = to;
            context.redraw();
        } else if self.selecting.is_some() {
            self.selecting = Some(at);
            self.drag_to(at);
            context.cursor(CursorShape::Text);
            context.redraw();
        } else if !self.contains(at) {
            return false;
        } else if !self.bar.contains(context.design, at) && self.target(at).is_none() {
            context.cursor(CursorShape::Text);
        }
        true
    }

    fn drag_to(&mut self, at: Point) {
        if let Some((byte, ends)) = self.hit(at) {
            self.view.drag(byte);
            self.at_line_end = ends.then_some(byte);
        }
    }

    /// The pointer is held above or under the text: scrolls, and selects up to there.
    fn select_beside(&mut self) -> bool {
        let Some(at) = self.selecting else { return false };
        let beyond = (at.y - self.area.y0).min(0.0) + (at.y - self.area.y1).max(0.0);
        if beyond == 0.0 {
            return false;
        }
        self.rows.scroll += f64::from((beyond / 2.0).clamp(-3.0 * LINE, 3.0 * LINE));
        self.drag_to(at);
        true
    }

    fn release(&mut self) {
        if self.selecting.take().is_some() {
            self.view.release();
        }
        self.bar.release();
    }

    /// Where is typed, for the input method.
    pub fn text_focus(&self) -> Option<PartText> {
        let rect = |rect: Rect| LogicalRect {
            x: rect.x0.into(),
            y: rect.y0.into(),
            width: rect.w().into(),
            height: rect.h().into(),
        };
        // A caret that is scrolled away: the input method stays beside the text.
        let corner = Rect::xywh(self.area.x0, self.area.y0, 1.0, LINE);
        let place = self.caret_rect(self.view.caret()).unwrap_or(corner);
        // The caret is given where it is shown, so as content that is scrolled by the place of the field.
        let (scroll_x, scroll_y) = (f64::from(self.area.x0), f64::from(self.area.y0));
        let caret = CaretPlace { viewport: rect(self.area), caret: rect(place), scroll_x, scroll_y };
        Some(PartText { field: node_key(&self.id), accepts_ime: self.shown.view != View::Reading, caret })
    }
}
