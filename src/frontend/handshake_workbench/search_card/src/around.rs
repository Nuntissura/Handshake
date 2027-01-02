//! What stands around the field and the note: the pins above, the x in the field, and the line under a note.

use handshake_search_bar::Note;
use handshake_shell_part::accessibility::accesskit::Action;
use handshake_shell_part::{PartAction, PartFrame, PartInput, PartTree};
use handshake_shell_window::PointerButton;
use kumihimo_ui::design::MetricToken as M;
use kumihimo_ui::display::{IconId, Prim};
use kumihimo_ui::geom::{Point, Rect};
use kumihimo_ui::icons;
use kumihimo_ui::tokens::{ColorToken, StyleKind, TextToken};
use kumihimo_ui::tree::{Action as Offers, Align, Axis, Interaction, LayoutSpec, Node, Paint, Panel, PanelInputs, Role, Size};
use kumihimo_ui::widgets::{button, ghost_icon_button};

/// The height of the row of pins.
pub(crate) const PINS: f32 = 28.0;
/// The height of the line and the buttons under a note.
pub(crate) const FOOT: f32 = 54.0;
/// The line alone.
const LINE: f32 = 22.0;
const PIN: f32 = 24.0;
const CLOSE: &str = "search-bar.close";
/// The buttons under a note. All but the one for a file are for a note that the backend has.
const BUTTONS: [(&str, &str, Press); 5] = [
    ("search-bar.save", "Save", Press::Save),
    ("search-bar.open-in-full", "Open in full", Press::OpenInFull),
    ("search-bar.copy-file", "Copy to a file", Press::CopyToFile),
    ("search-bar.add-folder", "Add a folder", Press::AddFolder),
    ("search-bar.unpin", "Close without a pin", Press::Unpin),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Press {
    Close,
    Pin(Note),
    /// Gives the note a name and a place.
    Save,
    OpenInFull,
    CopyToFile,
    AddFolder,
    /// Closes the note without a pin. It stays in Notes.
    Unpin,
}

/// One pinned note.
#[derive(Clone, PartialEq)]
pub(crate) struct Pin {
    pub note: Note,
    /// Its first line.
    pub name: String,
    pub is_open: bool,
}

/// What is there now.
#[derive(Clone, Default, PartialEq)]
pub(crate) struct Shown {
    pub area: Rect,
    pub pins: Vec<Pin>,
    /// Where the x is, and what it does.
    pub close: Option<(Rect, &'static str)>,
    pub foot: Option<Foot>,
}

/// The line under a note.
#[derive(Clone, PartialEq)]
pub(crate) struct Foot {
    pub rect: Rect,
    pub says: String,
    pub is_bad: bool,
    /// The backend has the note.
    pub is_there: bool,
}

#[derive(Default)]
pub(crate) struct Around {
    shown: Shown,
    revision: u64,
    panel: Panel,
    interaction: Interaction,
}

fn author(note: Note) -> String {
    format!("search-bar.pin-{}", note.number())
}

/// Shortened, because a name can be a whole paragraph.
fn cut(text: &str) -> String {
    text.chars().take(120).collect()
}

impl Around {
    /// Draws it over the field and the note.
    pub fn draw(&mut self, shown: Shown, frame: &mut PartFrame<'_>) {
        if self.shown != shown {
            self.shown = shown;
            self.revision += 1;
        }
        let Shown { area, pins, close, foot } = &self.shown;
        if let Some((rect, _)) = close {
            // Long text goes on behind it.
            let inside = Rect::new(rect.x0, rect.y0 + 2.0, rect.x1 - 2.0, rect.y1 - 2.0);
            frame.list.push(Prim::Rect { rect: inside, color: frame.design.color(ColorToken::SurfaceField) });
        }
        let (small, pad) = (frame.design.metric(M::ComponentIconMicro), frame.design.metric(M::SpacingS6));
        let radius = frame.design.metric(M::RadiusR1Control);
        let over = pins.iter().find(|pin| self.interaction.hovered == Some(author(pin.note)));
        let inputs = PanelInputs {
            state_rev: self.revision,
            ui: &self.interaction,
            viewport: *area,
            scale: frame.scale,
            design: frame.design,
            author_ids: None,
        };
        let icon = |name| icons::ui(name).unwrap_or(IconId(0));
        let text = |text: String, color| {
            let paint = Paint::Label { text, token: TextToken::Caption, weight: 0, color: Some(color), align: Align::Start, ellipsis: true };
            Node::deco().paint(paint).size(Size::Fill, Size::Fill)
        };
        let row = LayoutSpec { axis: Axis::Row, w: Size::Fill, h: Size::Fill, gap: 2.0, cross: Align::Center, ..LayoutSpec::default() };
        let built = self.panel.update_with(inputs, frame.text, |b| {
            b.begin(Node::deco().at(Rect::xywh(0.0, 0.0, area.w(), area.h())));
            if !pins.is_empty() {
                let wide = (area.w() - 2.0 * pad).max(1.0);
                let place = Rect::xywh(pad, 2.0, wide, PIN);
                let list = Node::new("search-bar.pins", Role::Group).label("Pinned quick notes");
                b.begin(list.layout(row).at(place).flags(|flags| flags.clip = true));
                for pin in pins {
                    let does = if pin.is_open { "Close" } else { "Open" };
                    let spot = LayoutSpec { axis: Axis::Row, w: Size::Fixed(PIN), h: Size::Fixed(PIN), main: Align::Center, cross: Align::Center, ..LayoutSpec::default() };
                    let button = Node::new(author(pin.note), Role::Button).label(format!("{does} the quick note {}", cut(&pin.name)));
                    let button = button.actions(&[Offers::Click, Offers::Focus]).flags(|flags| flags.selected = pin.is_open);
                    b.begin(button.layout(spot).paint(Paint::Surface { kind: StyleKind::Ghost, radius }));
                    let color = if pin.is_open { ColorToken::AccentBase } else { ColorToken::TextSecondary };
                    let sign = Paint::TintedIcon { icon: icon("pin"), size: small, color };
                    b.leaf(Node::deco().paint(sign).size(Size::Fixed(small), Size::Fixed(small)));
                    b.end();
                }
                // Which one it is.
                if let Some(pin) = over {
                    b.leaf(text(cut(&pin.name), ColorToken::TextSecondary));
                }
                b.end();
            }
            if let Some((rect, name)) = close {
                b.begin(Node::deco().layout(row).at(*rect));
                ghost_icon_button(b, CLOSE, name, icon("close"), rect.w(), rect.h(), small, None);
                b.end();
            }
            if let Some(Foot { rect, says, is_bad, is_there }) = foot {
                let color = if *is_bad { ColorToken::StatusError } else { ColorToken::TextTertiary };
                let line = Node::new("search-bar.kept", Role::Status).label(cut(says)).layout(row).at(Rect::xywh(rect.x0, rect.y0, rect.w(), LINE));
                b.begin(line);
                b.leaf(text(says.clone(), color));
                b.end();
                let buttons = Node::deco().layout(LayoutSpec { gap: pad, ..row });
                b.begin(buttons.at(Rect::new(rect.x0, rect.y0 + LINE, rect.x1, rect.y1)));
                for (id, label, press) in BUTTONS {
                    button(b, id, label, *is_there || press == Press::CopyToFile);
                }
                b.end();
            }
            b.end();
        });
        // Only an id that is used twice is refused; then the last good drawing stays.
        debug_assert!(built.is_ok(), "{built:?}");
        frame.list.items.extend_from_slice(&self.panel.display_list().items);
    }

    fn named(&self, id: &str) -> Option<Press> {
        if id == CLOSE {
            return self.shown.close.is_some().then_some(Press::Close);
        }
        if let Some(foot) = &self.shown.foot {
            if let Some((.., press)) = BUTTONS.into_iter().find(|(button, ..)| *button == id) {
                return (foot.is_there || press == Press::CopyToFile).then_some(press);
            }
        }
        self.shown.pins.iter().map(|pin| pin.note).find(|note| author(*note) == id).map(Press::Pin)
    }

    /// Whether one of its buttons is here.
    pub fn contains(&self, at: Point) -> bool {
        let hit = kumihimo_ui::hit::hit_test(self.panel.tree(), at);
        hit.is_some_and(|id| self.named(&self.panel.tree().get(id).author_id).is_some())
    }

    /// The pointer. Gives what was pressed.
    pub fn input(&mut self, input: &PartInput<'_>) -> Option<Press> {
        match input {
            PartInput::PointerMoved { at, .. } => _ = self.interaction.pointer_move(self.panel.tree(), *at),
            PartInput::PointerLeft => self.interaction.hovered = None,
            PartInput::PointerDown { at, button: PointerButton::Primary, .. } => {
                self.interaction.pointer_down(self.panel.tree(), *at);
            }
            PartInput::PointerUp { at, button: PointerButton::Primary, .. } => {
                let pressed = self.interaction.pointer_up(self.panel.tree(), *at);
                self.interaction.focused = None;
                return self.named(&pressed?);
            }
            _ => {}
        }
        None
    }

    pub fn accessibility(&self, tree: &mut PartTree) {
        tree.panel(&self.panel.semantic(1000));
    }

    /// What an assistive tool or a model asked; `None` when it was for something else.
    pub fn action(&self, action: &PartAction<'_>) -> Option<Option<Press>> {
        let pins = self.shown.pins.iter().map(|pin| author(pin.note));
        let id = pins.chain([CLOSE.to_owned()]).chain(BUTTONS.iter().map(|(id, ..)| (*id).to_owned())).find(|id| action.is_for(id))?;
        Some(self.named(&id).filter(|_| action.action == Action::Click))
    }
}
