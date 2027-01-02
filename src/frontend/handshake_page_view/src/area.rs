//! A text of more lines on a page: marks under what is wrong in it, and a list of completions at the caret.

use std::collections::BTreeMap;
use std::sync::Arc;

use document_state::Actor;
use kumihimo_text::edit::Selection;
use kumihimo_text::editor::{EditKind, TextEdit};
use kumihimo_ui::controls::scroll::ScrollDrag;
use kumihimo_ui::controls::Key;
use kumihimo_ui::design::{Design, MetricToken as M};
use kumihimo_ui::display::{DisplayList, Prim};
use kumihimo_ui::geom::{Point, Rect};
use kumihimo_ui::paragraph::Caret;
use kumihimo_ui::text::Text;
use kumihimo_ui::tokens::{ColorToken, TextToken};
use kumihimo_ui::tree::{Builder, Node, Paint, Size};

use crate::block::{Act, Area, Block, Choice};
use crate::choose::Open;
use crate::draw;
use crate::view::PageView;

/// How wide the list of completions is.
const OFFERS: f32 = 320.0;

/// What the areas of a page remember between drawings.
#[derive(Default)]
pub(crate) struct Areas {
    /// The caret of each, as the page was told.
    carets: BTreeMap<String, usize>,
    pub offered: Option<Open>,
    /// These were put away with Escape.
    dismissed: Vec<String>,
    drag: Option<(String, ScrollDrag)>,
}

/// What is drawn of an area.
pub(crate) struct AreaPart {
    area: Area,
    size: (f32, f32),
}

pub(crate) fn token(area: &Area) -> TextToken {
    if area.mono { TextToken::Mono } else { TextToken::Body }
}

pub(crate) fn lay_area(area: Area, width: f32, design: &Design, text: &mut Text, edit: Option<&mut TextEdit>) -> AreaPart {
    text.use_design(design);
    let line = text.style_of(token(&area), 0).line;
    let size = (width, line * area.shown.max(1) as f32 + 2.0 * design.metric(M::SpacingS5));
    if let Some(edit) = edit {
        // A refusal is kept in the diagnostics of `Text`.
        let _ = edit.lay_out(design, text, size);
    }
    AreaPart { area, size }
}

impl AreaPart {
    pub fn id(&self) -> &str {
        &self.area.id
    }
}

pub(crate) fn draw_area(b: &mut Builder<'_>, part: &AreaPart, edit: &TextEdit) {
    let (area, (width, height)) = (&part.area, part.size);
    let d = b.design();
    b.begin(Node::deco().size(Size::Fixed(width), Size::Fixed(height)).flags(|flags| flags.clip = true));
    draw::text_field(b, edit, &area.id, &area.name, &area.hint, part.size);
    let mut list = DisplayList::default();
    for mark in &area.marks {
        let place = |at| edit.document().and_then(|text| text.caret_rect(d, Caret::before(at)));
        let (Some(from), to) = (place(mark.range.start), place(mark.range.end)) else { continue };
        // A mark over more lines is drawn under the first.
        let end = to.filter(|to| to.y0 == from.y0).map_or(width, |to| to.x0);
        let color = d.color(if mark.bad { ColorToken::StatusError } else { ColorToken::StatusWarning });
        let under = |x| Point::new(x, from.y1);
        list.push(Prim::Line { a: under(from.x0), b: under(end.max(from.x0 + 4.0)), width: 2.0, color });
    }
    if edit.text().is_empty() && !edit.composing() && !area.hint.is_empty() {
        let pad = d.metric(M::SpacingS5);
        let hint = draw::label(&area.hint, TextToken::Body, Some(ColorToken::TextTertiary));
        b.leaf(hint.at(Rect::xywh(pad, pad, (width - 2.0 * pad).max(0.0), d.metric(M::SizeMenuItemH))));
    }
    b.leaf(Node::deco().at(Rect::xywh(0.0, 0.0, width, height)).paint(Paint::Drawn(Arc::new(list))));
    b.end();
}

/// Gives a field another text and leaves the caret where the texts begin to differ, after what is new.
pub(crate) fn replace_text(edit: &mut TextEdit, new: &str) {
    let old = edit.text().to_owned();
    if old == new {
        return;
    }
    let start: usize = old.chars().zip(new.chars()).take_while(|(old, new)| old == new).map(|(same, _)| same.len_utf8()).sum();
    let same_end = old[start..].chars().rev().zip(new[start..].chars().rev()).take_while(|(old, new)| old == new);
    let end: usize = same_end.map(|(same, _)| same.len_utf8()).sum();
    let middle = &new[start..new.len() - end];
    edit.select(Selection { anchor: start, focus: old.len() - end });
    let _ = edit.insert(middle);
    // Nothing new stands there, or the field did not take it as it is.
    if edit.text() != new {
        let _ = edit.set_text(new);
        edit.select(Selection { anchor: start + middle.len(), focus: start + middle.len() });
    }
}

impl PageView {
    /// The area with the keyboard.
    fn focused_area(&self, blocks: &[Block]) -> Option<Area> {
        let id = self.interaction.focused.as_deref().filter(|_| self.question.is_none())?;
        find_area(blocks, id).cloned()
    }

    /// Shows the completions that the page has now. They stand at the caret of the last drawing.
    pub(crate) fn take_offers(&mut self, blocks: &[Block]) {
        let area = self.focused_area(blocks).filter(|area| !area.offers.is_empty() && area.offers != self.areas.dismissed);
        let Some(area) = area else {
            self.areas.offered = None;
            return;
        };
        let same = |open: &Open| open.choice.id == area.id && open.choice.options == area.offers;
        if !self.areas.offered.as_ref().is_some_and(same) {
            let choice = Choice { id: area.id, name: "Completions".to_owned(), options: area.offers, chosen: 0 };
            self.areas.offered = Some(Open::new(choice));
        }
    }

    /// Where the completions stand, in the area of the part.
    pub(crate) fn offers_place(&self, design: &Design) -> Option<Rect> {
        let open = self.areas.offered.as_ref()?;
        let field = self.bounds(&open.choice.id)?;
        let edit = self.held.edits.get(&open.choice.id)?;
        let caret = edit.caret_rect(design, (field.w(), field.h()))?.translate(field.x0, field.y0);
        let x = caret.x0.min(self.area.x1 - OFFERS).max(self.area.x0);
        Some(Rect::xywh(x, caret.y0, OFFERS.min(self.area.w()), caret.h()))
    }

    /// A key for the list of completions.
    pub(crate) fn offers_key(&mut self, key: Key, by: Actor) -> bool {
        let Some(open) = &mut self.areas.offered else { return false };
        match key {
            Key::Up | Key::Down | Key::PageUp | Key::PageDown => open.key(key),
            Key::Enter | Key::Tab => {
                let (id, at) = (open.choice.id.clone(), open.at);
                self.take_offer(id, at, by);
                true
            }
            Key::Escape => {
                self.areas.dismissed = open.choice.options.clone();
                self.areas.offered = None;
                true
            }
            _ => false,
        }
    }

    /// The pointer went down on a completion: the area keeps the keyboard, and with it the list.
    pub(crate) fn hold_offers(&mut self, pressed: Option<&str>) -> bool {
        let Some(open) = &self.areas.offered else { return false };
        let on = pressed.is_some_and(|id| open.option(id).is_some());
        if on {
            self.interaction.focused = Some(open.choice.id.clone());
        }
        on
    }

    /// A press on one of the completions.
    pub(crate) fn press_offer(&mut self, id: &str, by: Actor) -> bool {
        let found = self.areas.offered.as_ref().and_then(|open| Some((open.choice.id.clone(), open.option(id)?)));
        let Some((area, at)) = found else { return false };
        self.interaction.focused = Some(area.clone());
        self.take_offer(area, at, by);
        true
    }

    fn take_offer(&mut self, area: String, at: usize, by: Actor) {
        self.areas.offered = None;
        self.act(Act::Take(area, at), by);
    }

    /// Tells the page where the caret is, when it moved.
    pub(crate) fn tell_caret(&mut self, by: Actor) {
        let Some((id, edit)) = self.focused_edit() else { return };
        if edit.kind() != EditKind::Lines {
            return;
        }
        let at = edit.selection().focus;
        if self.areas.carets.insert(id.clone(), at) != Some(at) {
            self.areas.dismissed.clear();
            // Where the caret is changes nothing, so there is nothing to refuse or to say.
            let _ = self.page.act(Act::Caret(id, at), by);
        }
    }

    /// The area at this point.
    fn area_at(&self, at: Point) -> Option<(String, Rect)> {
        let lines = self.held.edits.iter().filter(|(_, edit)| edit.kind() == EditKind::Lines);
        let mut here = lines.filter_map(|(id, _)| Some((id.clone(), self.bounds(id)?)));
        here.find(|(_, bounds)| bounds.contains(at))
    }

    /// The wheel over an area. False: there is none, or nothing more that way.
    pub(crate) fn wheel_area(&mut self, at: Point, y: f32, design: &Design) -> bool {
        let Some((id, bounds)) = self.area_at(at) else { return false };
        let Some(text) = self.held.edits.get_mut(&id).and_then(TextEdit::document_mut) else { return false };
        let offset = text.scroll_offset() + f64::from(y);
        text.scroll_to(design, (bounds.w(), bounds.h()), offset)
    }

    /// A press on the scroll bar of an area. True: it was there.
    pub(crate) fn press_area_bar(&mut self, at: Point, design: &Design) -> bool {
        let Some((id, bounds)) = self.area_at(at) else { return false };
        let Some(bar) = self.bounds(&format!("{id}.scroll-y")).filter(|bar| bar.contains(at)) else { return false };
        let Some(text) = self.held.edits.get_mut(&id).and_then(TextEdit::document_mut) else { return false };
        let (size, mut drag) = ((bounds.w(), bounds.h()), ScrollDrag::default());
        if let Some(offset) = drag.press(&text.scroll(design, size), design, bar, at, text.scroll_offset()) {
            text.scroll_to(design, size, offset);
        }
        self.areas.drag = Some((id, drag));
        true
    }

    /// The pointer moved while it holds the scroll bar of an area. False: it holds none.
    pub(crate) fn drag_area_bar(&mut self, at: Point, design: &Design) -> bool {
        let Some((id, drag)) = self.areas.drag.clone() else { return false };
        let (bounds, bar) = (self.bounds(&id), self.bounds(&format!("{id}.scroll-y")));
        let text = self.held.edits.get_mut(&id).and_then(TextEdit::document_mut);
        if let (Some(bounds), Some(bar), Some(text)) = (bounds, bar, text) {
            let size = (bounds.w(), bounds.h());
            if let Some(offset) = drag.drag(&text.scroll(design, size), design, bar, at, text.scroll_offset()) {
                text.scroll_to(design, size, offset);
            }
        }
        true
    }

    pub(crate) fn release_area_bar(&mut self) {
        self.areas.drag = None;
    }
}

fn find_area<'a>(blocks: &'a [Block], wanted: &str) -> Option<&'a Area> {
    blocks.iter().find_map(|block| match block {
        Block::Card(card) => find_area(&card.blocks, wanted),
        Block::Area(area) if area.id == wanted => Some(area),
        _ => None,
    })
}
