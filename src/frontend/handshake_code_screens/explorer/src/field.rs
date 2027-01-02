//! A line to type in: the filter above the tree, and the name of a file in it.

use handshake_shell_part::{node_key, CaretPlace, LogicalRect, PartText};
use kumihimo_text::edit::Selection;
use kumihimo_text::editor::{EditKind, Face, Outcome, TextEdit};
use kumihimo_ui::design::Design;
use kumihimo_ui::geom::{Point, Rect};
use kumihimo_ui::text::Text;
use kumihimo_ui::tokens::TextToken;
use kumihimo_ui::tree::{Builder, Node};

pub(crate) struct Field {
    pub id: &'static str,
    label: &'static str,
    hint: &'static str,
    pub edit: TextEdit,
    /// Where it was drawn last, in the part.
    pub area: Rect,
    /// A model typed in it, so what it says is not the person's.
    pub by_model: bool,
    pub dragging: bool,
}

impl Field {
    /// `None`: the text is longer than a line may be.
    pub fn new(id: &'static str, label: &'static str, hint: &'static str, text: &str) -> Option<Self> {
        let edit = TextEdit::new(EditKind::Line, text, TextToken::Body)?;
        Some(Self { id, label, hint, edit, area: Rect::default(), by_model: false, dragging: false })
    }

    /// Selects the name without its ending, as for a new name of a file.
    pub fn select_stem(&mut self) {
        let text = self.edit.text();
        let end = text.rfind('.').filter(|at| *at > 0).unwrap_or(text.len());
        self.edit.select(Selection { anchor: 0, focus: end });
    }

    pub fn place(&mut self, area: Rect, design: &Design, text: &mut Text) {
        self.area = area;
        // A refusal is kept in the diagnostics of `Text`; the field then shows its last text.
        let _ = self.edit.lay_out(design, text, self.size());
    }

    fn size(&self) -> (f32, f32) {
        (self.area.w().max(1.0), self.area.h().max(1.0))
    }

    pub fn press(&mut self, design: &Design, at: Point, clicks: u32, extend: bool) {
        self.edit.press(design, self.inside(at), clicks, extend);
        self.dragging = true;
    }

    pub fn drag(&mut self, design: &Design, at: Point) {
        self.edit.drag(design, self.inside(at));
    }

    pub fn release(&mut self) {
        self.dragging = false;
        self.edit.release();
    }

    fn inside(&self, at: Point) -> Point {
        Point::new(at.x - self.area.x0, at.y - self.area.y0)
    }

    pub fn key(&mut self, design: &Design, text: &mut Text, key: kumihimo_ui::controls::Key, mods: kumihimo_ui::controls::Mods) -> Outcome {
        self.edit.key(design, text, self.size(), key, mods).unwrap_or_default()
    }

    /// Draws it at `at`, a place in the node that is open.
    pub fn draw(&self, b: &mut Builder<'_>, at: Rect, focused: bool) {
        b.begin(Node::deco().at(at));
        let face = Face { id: self.id, label: self.label, placeholder: self.hint, focused, caret_on: true, reason: None };
        self.edit.view(b, &face, self.size());
        b.end();
    }

    pub fn place_of_caret(&self, design: &Design) -> Option<PartText> {
        let caret = self.edit.caret_rect(design, self.size())?.translate(self.area.x0, self.area.y0);
        let rect = |rect: Rect| LogicalRect {
            x: rect.x0.into(),
            y: rect.y0.into(),
            width: rect.w().into(),
            height: rect.h().into(),
        };
        // The caret is given where it is shown, so as content that is scrolled by the place of the field.
        let (scroll_x, scroll_y) = (f64::from(self.area.x0), f64::from(self.area.y0));
        let caret = CaretPlace { viewport: rect(self.area), caret: rect(caret), scroll_x, scroll_y };
        Some(PartText { field: node_key(self.id), accepts_ime: true, caret })
    }
}
