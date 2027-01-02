//! One page on the screen: what is focused, scrolled, typed and asked.

use std::collections::BTreeMap;

use document_state::Actor;
use handshake_shell_part::accessibility::accesskit::Action;
use handshake_shell_part::accessibility::RequestData;
use handshake_shell_part::{
    node_key, CaretPlace, CursorShape, LogicalRect, OpenTarget, PartAction, PartContext, PartFrame, PartInput, PartText, PartTree,
    PartWaker,
};
use handshake_shell_window::{Origin, PointerButton};
use handshake_shortcuts::{Command, Context, Value};
use kumihimo_text::editor::{EditKind, Outcome, TextEdit};
use kumihimo_ui::controls::scroll::{scroll_bar, Scroll, ScrollDrag};
use kumihimo_ui::controls::{Key, Mods};
use kumihimo_ui::design::{Design, MetricToken as M};
use kumihimo_ui::geom::{Point, Rect};
use kumihimo_ui::tokens::{ColorToken, StyleKind, TextToken};
use kumihimo_ui::tree::{Align, Axis, Builder, Interaction, LayoutSpec, Node, Paint, Panel, PanelInputs, Role, Size, Tree};

use crate::area::{replace_text, token, Areas};
use crate::block::{Act, Ask, Block, Button, Choice, Page, Wish};
use crate::choose::Open;
use crate::draw::{self, Held, Laid};
use crate::grid::cell_edit;
use crate::part::chord_of;

/// How many nodes an assistive tool gets of one page.
const DESCRIBED: usize = 20_000;

/// So far the pointer goes before a press on a row becomes dragging, in logical pixels.
const FAR: f32 = 6.0;

/// A question over the page.
pub(crate) struct Question {
    button: String,
    ask: Ask,
    edit: Option<TextEdit>,
}

/// Draws one [`Page`] in an area of a part, and gives it what was done there. Its functions are those of a part.
pub struct PageView {
    /// The start of the ids that the view makes itself.
    id: String,
    name: String,
    pub(crate) page: Box<dyn Page>,
    panel: Panel,
    pub(crate) interaction: Interaction,
    pub(crate) held: Held,
    pub(crate) areas: Areas,
    /// The value that the page gave a field last, so that typing is not overwritten.
    given: BTreeMap<String, String>,
    pub(crate) question: Option<Question>,
    open: Option<Open>,
    /// Why the last thing was refused.
    pub(crate) refused: Option<String>,
    offset: f64,
    /// Bring the focus into view at the next drawing.
    reveal: bool,
    /// Bring this into view as soon as the page has it.
    seek: Option<String>,
    /// Tab at the end goes to another page of the part, not to the start.
    beside: bool,
    drag: ScrollDrag,
    /// The field that the pointer selects in.
    selecting: Option<String>,
    /// Where the pointer went down on a row that can be dragged away, and what that is.
    may_carry: Option<(Point, OpenTarget)>,
    /// Where is typed, as drawn last.
    typing: Option<PartText>,
    pub(crate) area: Rect,
    lane: f32,
    revision: u64,
}

impl PageView {
    /// `id` as of a block: it begins with the id of the part and a dot. `name` is for a screen reader.
    pub fn new(id: &str, name: &str, page: Box<dyn Page>) -> Self {
        Self {
            id: id.to_owned(),
            name: name.to_owned(),
            page,
            panel: Panel::default(),
            interaction: Interaction::default(),
            held: Held::default(),
            areas: Areas::default(),
            given: BTreeMap::new(),
            question: None,
            open: None,
            refused: None,
            offset: 0.0,
            reveal: false,
            seek: None,
            beside: false,
            drag: ScrollDrag::default(),
            selecting: None,
            may_carry: None,
            typing: None,
            area: Rect::xywh(0.0, 0.0, 1.0, 1.0),
            lane: 0.0,
            revision: 0,
        }
    }

    /// For a part with more than one page: [`PageView::input`] gives back Tab at the end of this one, and the part goes
    /// to the other with [`PageView::enter`].
    pub fn beside_another(self) -> Self {
        Self { beside: true, ..self }
    }

    /// Tab came here from the page beside it; `back` with Shift.
    pub fn enter(&mut self, back: bool) {
        self.interaction.focused = None;
        self.step(back);
    }

    /// Brings the block with this id into view, now or when the page has it.
    pub fn show(&mut self, id: &str) {
        self.seek = Some(id.to_owned());
    }

    /// Call it once, before the first drawing.
    pub fn started(&mut self, waker: PartWaker) {
        self.page.started(waker);
    }

    /// The page forgets what belongs to the person who left, and with it goes what its fields could undo.
    pub fn person_left(&mut self) {
        self.page.person_left();
        let wide_fields = self.held.wide_fields;
        (self.held, self.areas) = (Held { wide_fields, ..Held::default() }, Areas::default());
        self.given.clear();
        (self.question, self.open, self.refused, self.seek) = (None, None, None, None);
        (self.selecting, self.typing, self.offset) = (None, None, 0.0);
    }

    /// Whether this point of the part is in the area of the page.
    pub fn contains(&self, at: Point) -> bool {
        self.area.contains(at)
    }

    /// Draws the page in this area of the part. `focused`: it has the keyboard.
    pub fn draw(&mut self, area: Rect, focused: bool, frame: &mut PartFrame<'_>) {
        self.page.update();
        self.area = Rect::xywh(area.x0, area.y0, area.w().max(1.0), area.h().max(1.0));
        self.lane = frame.design.metric(M::SizeDockScrollLaneW);
        let blocks = self.page.blocks();
        self.take_fields(&blocks);
        self.take_offers(&blocks);
        self.build(&blocks, focused, frame);
        let room = self.room_for_rows(&blocks, frame.design);
        if room != self.held.room {
            self.held.room = room;
            self.build(&blocks, focused, frame);
        }
        let wanted = self.wanted_offset(frame.design);
        if wanted != self.offset {
            self.offset = wanted;
            self.build(&blocks, focused, frame);
        }
        self.reveal = false;
        if self.seek.as_deref().is_some_and(|id| self.bounds(id).is_some()) {
            self.seek = None;
        }
        self.typing = self.typing_place(frame.design);
        frame.list.items.extend_from_slice(&self.panel.display_list().items);
        if let Some(after) = self.page.again() {
            frame.again = Some(frame.again.map_or(after, |before| before.min(after)));
        }
    }

    fn part(&self, name: &str) -> String {
        format!("{}.{name}", self.id)
    }

    /// For a list that takes the room that the other blocks leave.
    fn room_for_rows(&self, blocks: &[Block], design: &Design) -> usize {
        const LEAST: isize = 3;
        let takes_room = |block: &Block| match block {
            Block::List(list) => list.shown == 0,
            Block::Table(table) => table.shown == 0,
            _ => false,
        };
        if !blocks.iter().any(takes_room) {
            return self.held.room;
        }
        let scroll = self.scroll();
        let more = ((scroll.view - scroll.content) / f64::from(design.metric(M::SizeMenuItemH))).floor() as isize;
        // One row is the least that was drawn.
        (self.held.room.max(1) as isize + more).max(LEAST) as usize
    }

    fn take_fields(&mut self, blocks: &[Block]) {
        for block in blocks {
            match block {
                Block::Card(card) => self.take_fields(&card.blocks),
                Block::Field(field) if self.given.get(&field.id) != Some(&field.value) => {
                    self.given.insert(field.id.clone(), field.value.clone());
                    match self.held.edits.get_mut(&field.id) {
                        Some(edit) if edit.text() == field.value => {}
                        Some(edit) => {
                            let _ = edit.set_text(&field.value);
                        }
                        None => {
                            // A value with more than one line has no field: it cannot be shown truthfully in one.
                            if let Some(edit) = TextEdit::new(EditKind::Line, &field.value, TextToken::Body) {
                                self.held.edits.insert(field.id.clone(), edit);
                            }
                        }
                    }
                }
                Block::Area(area) if self.given.get(&area.id) != Some(&area.value) => {
                    self.given.insert(area.id.clone(), area.value.clone());
                    if let Some(edit) = self.held.edits.get_mut(&area.id) {
                        replace_text(edit, &area.value);
                    } else if let Some(edit) = TextEdit::new(EditKind::Lines, &area.value, token(area)) {
                        self.held.edits.insert(area.id.clone(), edit);
                    }
                }
                Block::Secret(field) => {
                    // Made anew and not changed, so that nothing of the old one stays in it.
                    if self.held.edits.get(&field.id).is_none_or(|edit| edit.text() != field.value) {
                        if let Some(edit) = TextEdit::new(EditKind::Password, &field.value, TextToken::Body) {
                            self.held.edits.insert(field.id.clone(), edit);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    /// The height of everything on it, as it was drawn last; 0 when nothing stands on it.
    pub fn height(&self) -> f32 {
        if self.page.blocks().is_empty() {
            return 0.0;
        }
        // It is not known before the first drawing.
        self.bounds(&self.part("content")).map_or(1.0, |bounds| bounds.h().max(1.0))
    }

    fn scroll(&self) -> Scroll {
        let content = self.bounds(&self.part("content")).map_or(0.0, |bounds| bounds.h());
        let view = self.area.h();
        Scroll { axis: Axis::Column, content: f64::from(content), view: f64::from(view), lane: view, step: 48.0 }
    }

    /// Within the page, and with the focus in view when a key moved it.
    fn wanted_offset(&self, design: &Design) -> f64 {
        let scroll = self.scroll();
        let mut offset = scroll.clamp(self.offset);
        let focused = self.interaction.focused.as_deref().filter(|_| self.reveal && self.question.is_none());
        if let Some(bounds) = focused.and_then(|id| self.bounds(id)) {
            let margin = design.metric(M::SpacingS6);
            let (top, end) = (self.area.y0 + margin, self.area.y1 - margin);
            if bounds.y0 < top {
                offset -= f64::from(top - bounds.y0);
            } else if bounds.y1 > end {
                offset += f64::from(bounds.y1 - end);
            }
        }
        if let Some(bounds) = self.seek.as_deref().and_then(|id| self.bounds(id)) {
            offset += f64::from(bounds.y0 - self.area.y0 - design.metric(M::SpacingS6));
        }
        scroll.clamp(offset)
    }

    fn build(&mut self, blocks: &[Block], focused: bool, frame: &mut PartFrame<'_>) {
        self.revision += 1;
        let (design, text) = (frame.design, &mut *frame.text);
        let (width, height) = (self.area.w(), self.area.h());
        let pad = design.metric(M::SpacingS6);
        let lane = self.lane;
        let room = (width - lane - 2.0 * pad).max(1.0);
        let parts = draw::lay_out(blocks.to_vec(), room, design, text, &mut self.held);
        let error = (TextToken::Body, ColorToken::StatusError);
        let refused = self.refused.clone().map(|why| (draw::lay_words(text, design, &why, error, room), why));
        let box_width = design.metric(M::SizeDialogMediumW).min((width - 2.0 * pad).max(1.0));
        let inside = (box_width - 2.0 * pad).max(1.0);
        let asked = self.question.as_mut().map(|question| {
            if let Some(edit) = &mut question.edit {
                // A refusal is kept in the diagnostics of `Text`.
                let _ = edit.lay_out(design, text, (inside, design.metric(M::SizeFieldH)));
            }
            draw::lay_words(text, design, words_of(&question.ask), (TextToken::Body, ColorToken::TextPrimary), inside)
        });
        let scroll = self.scroll();
        let chooser = self.open.as_ref().and_then(|open| Some((open, self.bounds(&open.choice.id)?)));
        let offers = self.offers_place(design);
        let chooser = chooser.or_else(|| Some((self.areas.offered.as_ref()?, offers?)));
        let (offset, held, question, area) = (self.offset, &self.held, &self.question, self.area);
        let (own, name) = (self.id.as_str(), self.name.as_str());
        let id = |name: &str| format!("{own}.{name}");
        let mut interaction = self.interaction.clone();
        if !focused {
            interaction.focused = None;
        }
        let inputs = PanelInputs {
            state_rev: self.revision,
            ui: &interaction,
            viewport: area,
            scale: frame.scale,
            design,
            author_ids: None,
        };
        let built = self.panel.update_with(inputs, text, |b| {
            let page = Node::new(id("page"), Role::Region)
                .label(name)
                .paint(Paint::Fill(ColorToken::SurfacePanel))
                .at(Rect::xywh(0.0, 0.0, width, height))
                // Under a question nothing else can be used.
                .flags(|flags| (flags.clip, flags.disabled) = (true, question.is_some()));
            b.begin(page);
            let shown = Rect::xywh(0.0, -offset as f32, width - lane, height);
            b.begin(Node::deco().layout(draw::column(0.0, 0.0)).at(shown));
            let content = Node::new(id("content"), Role::Group).label(name);
            b.begin(content.layout(draw::column(design.metric(M::SpacingS5), pad)));
            draw::parts(b, &parts, held);
            b.end();
            b.end();
            // Over the page, so that it is seen wherever the person is on it.
            if let Some((laid, why)) = &refused {
                let high = laid.height + 2.0 * design.metric(M::SpacingS5);
                let place = Node::deco().at(Rect::xywh(0.0, 0.0, width, high));
                b.begin(place.paint(Paint::Fill(ColorToken::SurfaceRaised)));
                b.begin(Node::deco().at(Rect::xywh(pad, design.metric(M::SpacingS5), laid.width, laid.height)));
                draw::message(b, &id("message"), why, laid);
                b.end();
                b.end();
            }
            b.begin(Node::deco().at(Rect::xywh(width - lane, 0.0, lane, height)));
            scroll_bar(b, &id("scroll"), "Scroll", &scroll, offset);
            b.end();
            b.end();
            if let Some((open, field)) = chooser {
                open.draw(b, design, field.translate(-area.x0, -area.y0), height);
            }
            if let (Some(question), Some(laid)) = (question, &asked) {
                draw_question(b, &id, question, laid, (width, height), box_width, inside);
            }
        });
        // Only an id that is used twice or badly written is refused; then the last good drawing stays.
        debug_assert!(built.is_ok(), "{own}: {built:?}");
        // A field that the page no longer shows gets no more keys.
        let gone = |id: &String| self.held.edits.contains_key(id) && self.panel.tree().find(id).is_none();
        if built.is_ok() && self.interaction.focused.as_ref().is_some_and(gone) {
            self.interaction.focused = None;
        }
    }

    /// Where the person works on it, for the shortcuts of the window.
    pub fn key_context(&self) -> Context {
        let mut context = self.page.key_context();
        let mut names = Vec::new();
        if self.text_focus().is_some() {
            names.extend(["inputFocus", "textInputFocus"]);
        }
        if self.interaction.focused.as_ref().is_some_and(|id| self.held.grids.contains_key(id)) {
            names.push("listFocus");
        }
        if self.open.is_some() {
            names.push("inQuickOpen");
        }
        for name in names {
            context.set(name, Value::Yes);
        }
        context
    }

    /// The commands that the page carries out.
    pub fn runs(&self) -> &[&'static str] {
        self.page.runs()
    }

    /// Carries out one of them. False: not now. Under a question nothing else is done.
    pub fn run(&mut self, command: &'static Command, args: Option<&serde_json::Value>, context: &mut PartContext<'_>) -> bool {
        let done = self.question.is_none() && self.page.run(command, args, actor(context.origin));
        self.carry_out_wishes(context);
        done
    }

    /// Opens this, if the page can.
    pub fn open(&mut self, target: &OpenTarget, context: &mut PartContext<'_>) -> bool {
        let done = self.page.open(target, actor(context.origin));
        self.carry_out_wishes(context);
        done
    }

    /// A shortcut is being recorded: the page gets every key.
    pub fn records(&self) -> bool {
        self.page.records()
    }

    /// Takes the input of the part. True: it was for the page.
    pub fn input(&mut self, input: &PartInput<'_>, context: &mut PartContext<'_>) -> bool {
        let taken = self.take_input(input, context);
        self.tell_caret(actor(context.origin));
        self.carry_out_wishes(context);
        taken
    }

    /// For [`Part::woken`](handshake_shell_part::Part::woken).
    pub fn woken(&mut self, context: &mut PartContext<'_>) {
        self.carry_out_wishes(context);
    }

    fn carry_out_wishes(&mut self, context: &mut PartContext<'_>) {
        for wish in self.page.wishes() {
            match wish {
                Wish::Open(target) => context.open(target),
                Wish::Show(part) => context.show(part),
                Wish::Reveal(part) => context.reveal(part),
                Wish::Hide => context.hide(),
                Wish::Run(command) => context.run(command),
                Wish::Focus(id) if self.question.is_none() => {
                    self.interaction.focused = Some(id);
                    self.reveal = true;
                }
                Wish::Focus(_) => {}
            }
        }
    }

    fn take_input(&mut self, input: &PartInput<'_>, context: &mut PartContext<'_>) -> bool {
        let by = actor(context.origin);
        match input {
            PartInput::Key { exact, mods, .. } if self.page.records() => {
                if let Some(chord) = chord_of(exact, *mods) {
                    self.refused = self.page.key(chord, by).err();
                }
                true
            }
            // The keys of a recorded shortcut are no text.
            PartInput::Text(_) | PartInput::Compose { .. } if self.page.records() => true,
            PartInput::Key { key: Some(key), mods, .. } => self.key(*key, *mods, by, context),
            PartInput::Text(text) => match self.focused_edit() {
                Some((id, edit)) => {
                    let outcome = edit.insert(text);
                    self.typed(&id, outcome, by, context);
                    true
                }
                None => false,
            },
            PartInput::Compose { field, change } => match self.focused_edit() {
                Some((id, edit)) if node_key(&id) == *field => {
                    // A refusal means that the input method spoke out of turn; the text stays as it is.
                    let outcome = edit.compose(change.clone()).unwrap_or_default();
                    self.typed(&id, outcome, by, context);
                    true
                }
                _ => false,
            },
            PartInput::PointerMoved { at, .. } => {
                self.pointer_moved(*at, context);
                true
            }
            PartInput::Carried { at, what } => {
                let row = self.row_under(*at);
                if row.is_some_and(|(list, row)| self.question.is_none() && self.page.takes(&list, row, what)) {
                    context.cursor(CursorShape::Move);
                }
                true
            }
            PartInput::Dropped { at, what } => {
                if let Some((list, row)) = self.row_under(*at).filter(|_| self.question.is_none()) {
                    if self.page.takes(&list, row, what) {
                        self.refused = self.page.dropped(&list, row, what, by).err();
                    }
                }
                self.interaction.hovered = None;
                true
            }
            PartInput::PointerLeft | PartInput::CarriedAway => {
                if self.interaction.hovered.take().is_some() {
                    context.redraw();
                }
                true
            }
            PartInput::PointerDown { at, button: PointerButton::Primary, clicks, mods } => {
                self.pointer_down(*at, *clicks, mods.shift, by, context.design);
                true
            }
            PartInput::PointerUp { at, button: PointerButton::Primary, .. } => {
                self.may_carry = None;
                self.drag.end();
                self.held.grids.values_mut().for_each(|grid| grid.drag.end());
                self.release_area_bar();
                if let Some(edit) = self.selecting.take().and_then(|id| self.edit(&id)) {
                    edit.release();
                }
                if let Some(id) = self.interaction.pointer_up(self.panel.tree(), *at) {
                    self.activate(&id, by);
                }
                true
            }
            PartInput::Wheel { at, x, y, .. } => {
                if let Some(open) = &mut self.open {
                    open.scroll(*y > 0.0);
                } else if self.question.is_none() && !self.grid_at(*at).is_some_and(|(_, grid)| grid.wheel(*x, *y))
                    && !self.wheel_area(*at, *y, context.design)
                {
                    self.offset = self.scroll().clamp(self.offset + f64::from(*y));
                }
                true
            }
            PartInput::Focus(false) => {
                self.open = None;
                (self.selecting, self.may_carry) = (None, None);
                self.drag.end();
                self.interaction.pressed = None;
                true
            }
            _ => false,
        }
    }

    /// The list and the row at this point, which is then drawn as the one under the pointer.
    fn row_under(&mut self, at: Point) -> Option<(String, usize)> {
        self.interaction.pointer_move(self.panel.tree(), at);
        let (list, row, _) = self.cell(self.interaction.hovered.as_deref()?)?;
        Some((list, row))
    }

    fn pointer_moved(&mut self, at: Point, context: &mut PartContext<'_>) {
        if self.drag.dragging() {
            if let Some(offset) = self.drag.drag(&self.scroll(), context.design, self.bar(), at, self.offset) {
                self.offset = offset;
            }
            context.redraw();
            return;
        }
        if self.drag_grid_bar(at, context.design) || self.drag_area_bar(at, context.design) {
            context.redraw();
            return;
        }
        let far = |from: &Point| (from.x - at.x).abs().max((from.y - at.y).abs()) > FAR;
        if let Some((_, what)) = self.may_carry.take_if(|(from, _)| far(from)) {
            // The release is no press of the row any more.
            self.interaction.pressed = None;
            context.carry(vec![what]);
            return;
        }
        if let Some((edit, at)) = self.selecting.clone().and_then(|id| self.edit_at(&id, at)) {
            edit.drag(context.design, at);
            context.redraw();
        } else if self.interaction.pointer_move(self.panel.tree(), at) {
            context.redraw();
        }
        let over = self.interaction.hovered.clone();
        if over.is_some_and(|id| self.edit(&id).is_some()) {
            context.cursor(CursorShape::Text);
        }
    }

    fn pointer_down(&mut self, at: Point, clicks: u32, extend: bool, by: Actor, design: &Design) {
        let bar = self.bar();
        if self.question.is_none() && self.open.is_none() && bar.contains(at) {
            let scroll = self.scroll();
            if let Some(offset) = self.drag.press(&scroll, design, bar, at, self.offset) {
                self.offset = offset;
            }
            return;
        }
        if self.question.is_none() && self.open.is_none() && (self.press_grid_bar(at, design) || self.press_area_bar(at, design)) {
            return;
        }
        self.interaction.pointer_down(self.panel.tree(), at);
        let pressed = self.interaction.pressed.clone();
        if let Some(open) = &self.open {
            let choice = open.choice.id.clone();
            if !pressed.as_deref().is_some_and(|id| open.option(id).is_some()) {
                // A press beside the list only closes it.
                self.open = None;
                self.interaction.pressed = None;
            }
            self.interaction.focused = Some(choice);
            return;
        }
        if self.hold_offers(pressed.as_deref()) {
            return;
        }
        self.leave_cell(pressed.as_deref(), by);
        self.may_carry = pressed.as_deref().and_then(|id| self.cell(id)).and_then(|(list, row, _)| {
            Some((at, self.page.carries(&list, row)?))
        });
        if let Some(id) = pressed {
            if let Some((table, row, column)) = self.cell(&id).filter(|_| clicks == 2) {
                self.edit_cell(&table, row, column);
                if self.edited_table().is_some() {
                    self.interaction.pressed = None;
                    return;
                }
            }
            if let Some((edit, at)) = self.edit_at(&id, at) {
                edit.press(design, at, clicks, extend);
                self.selecting = Some(id);
            }
        }
    }

    fn key(&mut self, key: Key, mods: Mods, by: Actor, context: &mut PartContext<'_>) -> bool {
        if let Some(open) = &mut self.open {
            match key {
                Key::Enter | Key::Space | Key::Tab => {
                    let (choice, option) = (open.choice.id.clone(), open.at);
                    self.open = None;
                    self.act(Act::Choose(choice, option), by);
                }
                Key::Escape => self.open = None,
                // While the list is open no key does something else.
                _ => {
                    open.key(key);
                }
            }
            return true;
        }
        if !(mods.command || mods.alt || mods.shift) && self.offers_key(key, by) {
            return true;
        }
        if let Some(table) = self.edited_table().filter(|_| matches!(key, Key::Tab | Key::Escape)) {
            // Tab keeps what was typed, Escape does not.
            self.end_cell_edit(&table, key == Key::Tab, by);
            return true;
        }
        if key == Key::Tab && !mods.command && !mods.alt {
            return self.step(mods.shift);
        }
        if key == Key::Escape && self.question.is_some() {
            self.answer(false, by);
            return true;
        }
        if let Some(id) = self.interaction.focused.clone() {
            if self.question.is_none() && !(mods.command || mods.alt || mods.shift) && self.grid_key(&id, key, by) {
                return true;
            }
            let size = self.bounds(&id).map_or((1.0, 1.0), |bounds| (bounds.w(), bounds.h()));
            if let Some(edit) = self.edit(&id) {
                let outcome = edit.key(context.design, context.text, size, key, mods).unwrap_or_default();
                if outcome.handled {
                    self.typed(&id, outcome, by, context);
                    return true;
                }
            } else {
                let choice = || matches!(find(&self.page.blocks(), &id), Some(Found::Choice(_)));
                if matches!(key, Key::Enter | Key::Space) || matches!(key, Key::Up | Key::Down) && choice() {
                    return self.activate(&id, by);
                }
            }
        }
        let plain = self.question.is_none() && !(mods.command || mods.alt || mods.shift);
        match self.scroll().key(self.offset, key).filter(|_| plain) {
            Some(offset) => {
                self.offset = offset;
                true
            }
            None => false,
        }
    }

    /// The field that is typed in.
    pub fn text_focus(&self) -> Option<PartText> {
        self.typing
    }

    fn typing_place(&mut self, design: &Design) -> Option<PartText> {
        let (id, edit) = self.focused_edit()?;
        let accepts_ime = edit.kind() != EditKind::Password;
        let field = self.bounds(&id)?;
        let caret = self.edit(&id)?.caret_rect(design, (field.w(), field.h()))?.translate(field.x0, field.y0);
        let rect = |rect: Rect| LogicalRect {
            x: rect.x0.into(),
            y: rect.y0.into(),
            width: rect.w().into(),
            height: rect.h().into(),
        };
        // The caret is given where it is shown, so as content that is scrolled by the place of the field.
        let (scroll_x, scroll_y) = (f64::from(field.x0), f64::from(field.y0));
        let caret = CaretPlace { viewport: rect(field), caret: rect(caret), scroll_x, scroll_y };
        Some(PartText { field: node_key(&id), accepts_ime, caret })
    }

    pub fn accessibility(&self, tree: &mut PartTree) {
        tree.panel(&self.panel.semantic(DESCRIBED));
    }

    /// What an assistive tool or a model asked. True: it was for this page.
    pub fn action(&mut self, action: &PartAction<'_>, context: &mut PartContext<'_>) -> bool {
        let taken = self.take_action(action, context);
        self.carry_out_wishes(context);
        taken
    }

    fn take_action(&mut self, action: &PartAction<'_>, context: &mut PartContext<'_>) -> bool {
        let tree = self.panel.tree();
        let mut ids = tree.preorder().into_iter().map(|id| &tree.get(id).author_id).filter(|id| !id.is_empty());
        let Some(id) = ids.find(|id| action.is_for(id)).cloned() else { return false };
        let by = actor(context.origin);
        match (action.action, action.data) {
            (Action::Click | Action::Expand, _) => {
                self.activate(&id, by);
            }
            (Action::Focus, _) => {
                if stops(self.panel.tree()).contains(&id) {
                    self.interaction.focused = Some(id);
                    self.reveal = true;
                }
            }
            // The answer to a question is for the person.
            (Action::SetValue, Some(RequestData::Value(value))) if self.question.is_none() || by == Actor::Person => {
                if let Some(edit) = self.edit(&id) {
                    let outcome = edit.set_text(value);
                    self.typed(&id, outcome, by, context);
                }
            }
            (Action::SetValue, Some(RequestData::NumericValue(offset))) if id == self.part("scroll") => {
                self.offset = self.scroll().clamp(*offset);
            }
            (Action::Increment | Action::Decrement, _) if id == self.part("scroll") => {
                let key = if action.action == Action::Increment { Key::PageDown } else { Key::PageUp };
                self.offset = self.scroll().key(self.offset, key).unwrap_or(self.offset);
            }
            _ => {}
        }
        true
    }

    /// Presses something, as a click does. The page decides what a model may do; a question is only for a person.
    fn activate(&mut self, id: &str, by: Actor) -> bool {
        let tree = self.panel.tree();
        if tree.find(id).is_none_or(|node| tree.effectively_disabled(node)) {
            return false;
        }
        if self.question.is_some() {
            if id == self.part("question.yes") {
                self.answer(true, by);
            } else if id == self.part("question.no") {
                self.answer(false, by);
            }
            return true;
        }
        if let Some(open) = self.open.take() {
            if let Some(option) = open.option(id) {
                self.interaction.focused = Some(open.choice.id.clone());
                self.act(Act::Choose(open.choice.id, option), by);
                return true;
            }
        }
        if self.press_offer(id, by) || self.activate_in_grid(id, by) {
            return true;
        }
        match find(&self.page.blocks(), id).or_else(|| self.row_button(id).map(Found::Button)) {
            Some(Found::Button(Button { ask: Some(ask), .. })) if by == Actor::Person => {
                let edit = match &ask {
                    Ask::Yes(_) => None,
                    Ask::Text { .. } => TextEdit::new(EditKind::Line, "", TextToken::Body),
                };
                let first = if edit.is_some() { "question.text" } else { "question.no" };
                self.interaction.focused = Some(self.part(first));
                self.question = Some(Question { button: id.to_owned(), ask, edit });
            }
            Some(Found::Button(_)) => self.act(Act::Press(id.to_owned()), by),
            Some(Found::Switch(on)) => self.act(Act::Switch(id.to_owned(), !on), by),
            Some(Found::Choice(choice)) => self.open = Some(Open::new(choice)),
            None => return false,
        }
        true
    }

    pub(crate) fn act(&mut self, act: Act, by: Actor) {
        self.refused = self.page.act(act, by).err();
    }

    fn answer(&mut self, yes: bool, by: Actor) {
        // A model does not answer for the person.
        if yes && by == Actor::Model {
            return;
        }
        let Some(question) = self.question.take() else { return };
        self.interaction.focused = Some(question.button.clone());
        if yes {
            let act = match question.edit {
                Some(edit) => Act::Type(question.button, edit.text().to_owned()),
                None => Act::Press(question.button),
            };
            self.act(act, by);
        }
    }

    fn typed(&mut self, id: &str, mut outcome: Outcome, by: Actor, context: &mut PartContext<'_>) {
        if outcome.paste {
            if let (Ok(Some(text)), Some(edit)) = (context.paste(), self.edit(id)) {
                outcome = if edit.kind() == EditKind::Lines {
                    edit.insert(&text)
                } else {
                    // A field has one line: what stood on more lines is pasted as one.
                    let lines: Vec<_> = text.split(['\r', '\n']).filter(|line| !line.is_empty()).collect();
                    edit.insert(&lines.join(" "))
                };
            }
        }
        if outcome.copy.as_ref().is_some_and(|text| context.copy(text).is_err()) {
            self.refused = Some("This could not be copied. Another program may be using the clipboard.".to_owned());
        }
        if self.is_asked(id) {
            if outcome.submit {
                self.answer(true, by);
            }
            return;
        }
        if let Some(table) = self.edited_table().filter(|table| cell_edit(table) == id) {
            if outcome.submit {
                self.end_cell_edit(&table, true, by);
            }
            return;
        }
        if outcome.changed {
            let value = self.held.edits.get(id).map(|edit| edit.text().to_owned()).unwrap_or_default();
            if self.given.contains_key(id) {
                self.given.insert(id.to_owned(), value.clone());
            }
            self.act(Act::Type(id.to_owned(), value), by);
        }
        if outcome.submit {
            self.act(Act::Enter(id.to_owned()), by);
        }
    }

    fn is_asked(&self, id: &str) -> bool {
        self.question.is_some() && id == self.part("question.text")
    }

    pub(crate) fn focused_edit(&mut self) -> Option<(String, &mut TextEdit)> {
        let id = self.interaction.focused.clone()?;
        let edit = self.edit(&id)?;
        Some((id, edit))
    }

    fn edit(&mut self, id: &str) -> Option<&mut TextEdit> {
        if self.is_asked(id) {
            return self.question.as_mut()?.edit.as_mut();
        }
        self.held.edits.get_mut(id).filter(|_| self.question.is_none())
    }

    fn edit_at(&mut self, id: &str, at: Point) -> Option<(&mut TextEdit, Point)> {
        let bounds = self.bounds(id)?;
        Some((self.edit(id)?, Point::new(at.x - bounds.x0, at.y - bounds.y0)))
    }

    pub(crate) fn bounds(&self, id: &str) -> Option<Rect> {
        let tree = self.panel.tree();
        Some(tree.get(tree.find(id)?).bounds)
    }

    fn bar(&self) -> Rect {
        Rect::xywh(self.area.x1 - self.lane, self.area.y0, self.lane, self.area.h())
    }

    /// To the next thing with a focus, also when it is not in view yet.
    /// False: it was the last one and the page beside this one is next.
    fn step(&mut self, back: bool) -> bool {
        let stops = stops(self.panel.tree());
        if stops.is_empty() {
            return !self.beside;
        }
        let at = self.interaction.focused.as_ref().and_then(|focused| stops.iter().position(|stop| stop == focused));
        let last = if back { 0 } else { stops.len() - 1 };
        if self.beside && self.question.is_none() && at == Some(last) {
            self.interaction.focused = None;
            return false;
        }
        let next = match (at, back) {
            (None, false) => 0,
            (None, true) => stops.len() - 1,
            (Some(at), false) => (at + 1) % stops.len(),
            (Some(at), true) => (at + stops.len() - 1) % stops.len(),
        };
        self.interaction.focused = stops.into_iter().nth(next);
        self.interaction.focus_visible = true;
        self.reveal = true;
        true
    }
}

/// Only what the hardware sent counts as the person. Another program can be one that a model steers, and a message that
/// a program posts itself has no origin.
fn actor(origin: Origin) -> Actor {
    match origin {
        Origin::OperatorDevice => Actor::Person,
        Origin::ModelAction(_) | Origin::OtherProgram | Origin::Unattributed => Actor::Model,
    }
}

enum Found {
    Button(Button),
    Switch(bool),
    Choice(Choice),
}

fn find(blocks: &[Block], wanted: &str) -> Option<Found> {
    blocks.iter().find_map(|block| match block {
        Block::Card(card) => find(&card.blocks, wanted),
        Block::Buttons(buttons) => buttons.iter().find(|button| button.id == wanted).cloned().map(Found::Button),
        Block::Switch { id, on, .. } if id == wanted => Some(Found::Switch(*on)),
        Block::Choice(choice) if choice.id == wanted => Some(Found::Choice(choice.clone())),
        _ => None,
    })
}

/// In the order of reading. What is scrolled away counts too.
fn stops(tree: &Tree) -> Vec<String> {
    let stop = |id| {
        let node = tree.get(id);
        (node.flags.focusable && !node.author_id.is_empty() && !tree.effectively_disabled(id)).then(|| node.author_id.clone())
    };
    tree.preorder().into_iter().filter_map(stop).collect()
}

fn words_of(ask: &Ask) -> &str {
    match ask {
        Ask::Yes(question) | Ask::Text { question, .. } => question,
    }
}

fn draw_question(
    b: &mut Builder<'_>,
    id: &dyn Fn(&str) -> String,
    question: &Question,
    laid: &Laid,
    (width, height): (f32, f32),
    box_width: f32,
    inside: f32,
) {
    let d = b.design();
    let middle = LayoutSpec { axis: Axis::Column, main: Align::Center, cross: Align::Center, ..LayoutSpec::default() };
    b.begin(Node::deco().layout(middle).at(Rect::xywh(0.0, 0.0, width, height)));
    let (fill, border) = (Some(ColorToken::SurfaceRaised), Some(ColorToken::EdgeControl));
    let gap = d.metric(M::SpacingS6);
    let words = words_of(&question.ask);
    let node = Node::new(id("question"), Role::Group)
        .label(words)
        .layout(LayoutSpec { w: Size::Fixed(box_width), ..draw::column(gap, gap) })
        .paint(Paint::Round { fill, radius: d.metric(M::RadiusR5Dialog), border });
    b.begin(node);
    draw::words(b, laid);
    if let (Some(edit), Ask::Text { hint, .. }) = (&question.edit, &question.ask) {
        draw::field(b, edit, &id("question.text"), words, hint, inside);
    }
    b.begin(Node::deco().layout(draw::row(d.metric(M::SpacingS4))));
    let (yes, no) = if question.edit.is_some() { ("OK", "Cancel") } else { ("Yes", "No") };
    for (name, label, kind) in [("question.yes", yes, StyleKind::Primary), ("question.no", no, StyleKind::Control)] {
        let button = Button {
            id: id(name),
            label: label.to_owned(),
            name: label.to_owned(),
            ask: None,
            disabled: None,
            on: None,
        };
        draw::button(b, &button, kind);
    }
    b.end();
    b.end();
    b.end();
}
