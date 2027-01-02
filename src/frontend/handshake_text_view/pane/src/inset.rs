//! A part of its own between two lines of the text: remarks, a definition, what Git had there.

use std::time::Duration;

use handshake_shell_part::shortcuts::{Command, Context};
use handshake_shell_part::{Part, PartAction, PartContext, PartFrame, PartInput, PartText, PartTree};
use handshake_text_view_session::{Change, TextDocument};
use kumihimo_ui::display::{DisplayList, ImageId, Prim};
use kumihimo_ui::geom::{Point, Rect};
use kumihimo_ui::paint::ImageRef;

use crate::pane::TextPane;

/// A part under a line. It is as high as its [`Part::height`], and nothing of it is seen while that is 0. Who gives it
/// calls [`Part::started`] before, and its `backend_changed` and `woken` after.
pub struct Inset {
    /// Counted from 0. It stays the same line when the text before it changes.
    pub line: usize,
    pub part: Box<dyn Part>,
}

/// The inset of a pane, as it was drawn last.
pub(crate) struct Between {
    pub inset: Inset,
    /// The first byte of the line.
    pub at: usize,
    /// The height that the view keeps for it.
    pub height: f32,
    pub area: Option<Rect>,
    /// It has the keyboard, and not the text.
    pub focused: bool,
    /// The small editor of the assist, and not of the owner of the pane.
    pub is_peek: bool,
    /// A button went down in it and is still down.
    held: bool,
    under_pointer: bool,
}

impl Between {
    /// Stays under its line when the text changes.
    pub fn follow(&mut self, changes: &[Change], document: &TextDocument) {
        for edit in changes.iter().flat_map(|change| change.edits.iter()) {
            self.at = edit.moved(&(self.at..self.at)).start;
        }
        if !changes.is_empty() {
            self.inset.line = document.text().0.byte_to_line(self.at).unwrap_or(self.inset.line);
        }
    }

    fn contains(&self, at: Point) -> bool {
        self.area.is_some_and(|area| area.contains(at))
    }

    fn local(&self, at: Point) -> Point {
        let area = self.area.unwrap_or_default();
        Point::new(at.x - area.x0, at.y - area.y0)
    }

    fn give(&mut self, input: &PartInput<'_>, context: &mut PartContext<'_>) {
        let corner = self.area.map_or(Point::new(0.0, 0.0), |area| Point::new(area.x0, area.y0));
        context.inside(corner, |context| self.inset.part.input(input, context));
    }

    fn focus(&mut self, on: bool, context: &mut PartContext<'_>) {
        if on != self.focused {
            self.focused = on;
            self.give(&PartInput::Focus(on), context);
        }
    }

    /// Draws it in the part of the window's area `sight`. `focused`: the pane has the keyboard.
    pub fn draw(&mut self, sight: Rect, focused: bool, frame: &mut PartFrame<'_>) {
        let Some(area) = self.area else { return };
        let mut own = DisplayList::default();
        let mut inner = PartFrame {
            size: (area.w(), area.h()),
            scale: frame.scale,
            design: frame.design,
            text: &mut *frame.text,
            list: &mut own,
            focused: focused && self.focused,
            motion: frame.motion,
            again: None,
        };
        self.inset.part.draw(&mut inner);
        let mut again = inner.again;
        if (self.inset.part.height() - self.height).abs() > 0.5 {
            // It knows its height once it was drawn.
            again = Some(Duration::ZERO);
        }
        if let Some(again) = again {
            frame.again = Some(frame.again.map_or(again, |before| before.min(again)));
        }
        frame.list.push(Prim::PushScissor(area.intersect(&sight)));
        frame.list.items.extend(own.items.iter().map(|item| item.translated(area.x0, area.y0)));
        frame.list.push(Prim::PopScissor);
    }

    pub fn key_context(&self) -> Context {
        self.inset.part.key_context()
    }

    pub fn run(&mut self, command: &'static Command, context: &mut PartContext<'_>) -> bool {
        let corner = self.area.map_or(Point::new(0.0, 0.0), |area| Point::new(area.x0, area.y0));
        context.inside(corner, |context| self.inset.part.run(command, None, context))
    }

    pub fn text_focus(&self) -> Option<PartText> {
        let (mut text, area) = (self.inset.part.text_focus()?, self.area?);
        text.caret.viewport.x += f64::from(area.x0);
        text.caret.viewport.y += f64::from(area.y0);
        Some(text)
    }

    pub fn accessibility(&self, tree: &mut PartTree) {
        let Some(area) = self.area else { return };
        let mut own = PartTree::default();
        self.inset.part.accessibility(&mut own);
        for node in own.nodes.iter_mut().filter(|node| own.top.contains(&node.key)) {
            if let Some(mut bounds) = node.node.bounds() {
                let (x, y) = (f64::from(area.x0), f64::from(area.y0));
                (bounds.x0, bounds.x1, bounds.y0, bounds.y1) = (bounds.x0 + x, bounds.x1 + x, bounds.y0 + y, bounds.y1 + y);
                node.node.set_bounds(bounds);
            }
        }
        if self.focused {
            tree.focus = own.focus;
        }
        tree.top.extend(own.top);
        tree.nodes.extend(own.nodes);
    }

    /// True: it was for one of its nodes.
    pub fn action(&mut self, action: &PartAction<'_>, context: &mut PartContext<'_>) -> bool {
        let mut own = PartTree::default();
        self.inset.part.accessibility(&mut own);
        if own.find(action.node).is_none() {
            return false;
        }
        self.focus(true, context);
        let corner = self.area.map_or(Point::new(0.0, 0.0), |area| Point::new(area.x0, area.y0));
        context.inside(corner, |context| self.inset.part.action(action, context));
        true
    }

    /// True: the text does not get it.
    fn input(&mut self, input: &PartInput<'_>, context: &mut PartContext<'_>) -> bool {
        match *input {
            PartInput::PointerDown { at, button, clicks, mods } => {
                let here = self.contains(at);
                self.focus(here, context);
                self.held = here;
                if here {
                    self.give(&PartInput::PointerDown { at: self.local(at), button, clicks, mods }, context);
                }
                here
            }
            PartInput::PointerUp { at, button, mods } if self.held => {
                self.held = false;
                self.give(&PartInput::PointerUp { at: self.local(at), button, mods }, context);
                true
            }
            PartInput::PointerMoved { at, mods } if self.held || self.contains(at) => {
                self.under_pointer = true;
                self.give(&PartInput::PointerMoved { at: self.local(at), mods }, context);
                true
            }
            PartInput::PointerMoved { .. } | PartInput::PointerLeft if self.under_pointer => {
                self.under_pointer = false;
                self.give(&PartInput::PointerLeft, context);
                context.redraw();
                false
            }
            // Without the keyboard it does not stop the text from scrolling.
            PartInput::Wheel { at, x, y, mods } if self.focused && self.contains(at) => {
                self.give(&PartInput::Wheel { at: self.local(at), x, y, mods }, context);
                true
            }
            PartInput::Files { at, paths } if self.contains(at) => {
                self.give(&PartInput::Files { at: self.local(at), paths }, context);
                true
            }
            PartInput::Key { .. } | PartInput::Text(_) | PartInput::Compose { .. } | PartInput::Focus(_) if self.focused => {
                self.give(input, context);
                true
            }
            _ => false,
        }
    }
}

impl TextPane {
    /// Shows this part under its line, or none. The text keeps the keyboard until [`Self::focus_inset`] or a press in it.
    pub fn set_inset(&mut self, inset: Option<Inset>) {
        if self.between.as_ref().is_some_and(|between| between.is_peek) {
            if inset.is_none() {
                return;
            }
            self.close_peek();
        }
        self.put_inset(inset, false);
    }

    /// `is_peek`: it is the small editor of the assist, which has the keyboard at once.
    pub(crate) fn put_inset(&mut self, inset: Option<Inset>, is_peek: bool) {
        self.between = inset.map(|inset| {
            let at = self.view.document().text().0.line_to_byte(inset.line).unwrap_or(0);
            Between { inset, at, height: 0.0, area: None, focused: is_peek, is_peek, held: false, under_pointer: false }
        });
        self.rooms_moved = true;
    }

    pub fn inset(&mut self) -> Option<&mut Inset> {
        self.between.as_mut().map(|between| &mut between.inset)
    }

    /// Gives the keyboard of this pane to the inset, or back to the text.
    pub fn focus_inset(&mut self, on: bool, context: &mut PartContext<'_>) {
        if let Some(between) = &mut self.between {
            between.focus(on, context);
        }
    }

    pub fn is_inset_focused(&self) -> bool {
        self.between.as_ref().is_some_and(|between| between.focused)
    }

    /// A picture of the inset, for [`Part::image`].
    pub fn image(&self, image: ImageId) -> Option<ImageRef<'_>> {
        self.between.as_ref()?.inset.part.image(image)
    }

    pub(crate) fn inset_input(&mut self, input: &PartInput<'_>, context: &mut PartContext<'_>) -> bool {
        // The menu and a selection that goes over it stay with the text.
        if self.menu.is_some() || self.is_dragging() {
            return false;
        }
        match input {
            PartInput::PointerDown { at, .. } | PartInput::PointerMoved { at, .. }
                if !self.contains(*at) && !self.between.as_ref().is_some_and(|between| between.held) =>
            {
                false
            }
            _ => self.between.as_mut().is_some_and(|between| between.input(input, context)),
        }
    }
}
