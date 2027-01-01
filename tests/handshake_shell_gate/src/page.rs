//! What the gate's windows show: a line of text, a button, a field and, when asked, a document, all Kumihimo's.

use std::cell::RefCell;
use std::rc::Rc;

use handshake_shell_accessibility::accesskit::{self, Node as Access};
use handshake_shell_accessibility::{NodeKey, SemanticFrame, SemanticNode};
use handshake_shell_input::{CaretPlace, LogicalRect};
use kumihimo_text::editor::{EditKind, Face, TextEdit};
use kumihimo_text::{FaceRole, FontFace, FontText};
use kumihimo_ui::controls::{Key, Mods};
use kumihimo_ui::design::Design;
use kumihimo_ui::geom::{Point, Rect, Scale};
use kumihimo_ui::paint::NoResources;
use kumihimo_ui::paragraph::TextRunData;
use kumihimo_ui::semantic;
use kumihimo_ui::text::Text;
use kumihimo_ui::tokens::{ColorToken, TextToken, Theme};
use kumihimo_ui::tree::{Align, Interaction, Node, Paint, Panel, PanelInputs, Role};
use kumihimo_ui::widgets;
use kumihimo_vulkan::prepare::{prepare_frame, FrameCaps, PreparedFrame};
use kumihimo_vulkan::UiLimits;

pub const BUTTON: &str = "gate.button";
pub const FIELD: &str = "gate.field";
pub const DOCUMENT: &str = "gate.document";
/// Where the field is, in logical pixels.
pub const FIELD_AT: Point = Point { x: 16.0, y: 84.0 };
pub const FIELD_SIZE: (f32, f32) = (400.0, 28.0);

pub const DOCUMENT_AT: Point = Point { x: 16.0, y: 124.0 };

pub type Fonts = Rc<RefCell<Text>>;

/// Windows' own fonts, in the order they are tried.
pub fn fonts() -> Fonts {
    let folder = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap_or("C:/Windows".into())).join("Fonts");
    let mut engine = FontText::new();
    for (family, file, weight, role, languages) in [
        ("Segoe UI", "segoeui.ttf", 400, FaceRole::Text, ""),
        ("Segoe UI", "seguisb.ttf", 600, FaceRole::Text, ""),
        ("Consolas", "consola.ttf", 400, FaceRole::Code, ""),
        ("Yu Gothic", "YuGothR.ttc", 400, FaceRole::Text, "ja"),
        ("Microsoft YaHei", "msyh.ttc", 400, FaceRole::Text, "zh"),
        ("Malgun Gothic", "malgun.ttf", 400, FaceRole::Text, "ko"),
        ("Segoe UI Symbol", "seguisym.ttf", 400, FaceRole::Text, ""),
        ("Segoe UI Emoji", "seguiemj.ttf", 400, FaceRole::Emoji, ""),
    ] {
        let bytes = std::fs::read(folder.join(file)).unwrap_or_else(|error| panic!("{file}: {error}"));
        let languages = languages.split_whitespace().map(str::to_owned).collect();
        let face = FontFace { family: family.to_owned(), weight, role, languages, bytes, index: 0 };
        engine.add_face(face).unwrap_or_else(|error| panic!("{file}: {error}"));
    }
    Rc::new(RefCell::new(Text::new(Box::new(engine))))
}

pub fn design() -> &'static Design {
    Design::builtin(Theme::Dark)
}

/// The colour a window is cleared to.
pub fn ground() -> [u8; 4] {
    let color = design().color(ColorToken::SurfacePanel);
    [color.r, color.g, color.b, 255]
}

pub struct Page {
    fonts: Fonts,
    panel: Panel,
    revision: u64,
    size: (f32, f32),
    pub title: String,
    pub edit: TextEdit,
    /// Its text focus, as the shell moves it.
    pub focused: bool,
    pub clicks: u32,
    pub document: Option<TextEdit>,
}

impl Page {
    pub fn new(fonts: &Fonts, title: &str, text: &str) -> Self {
        Self {
            fonts: fonts.clone(),
            panel: Panel::default(),
            revision: 0,
            size: (640.0, 360.0),
            title: title.to_owned(),
            edit: TextEdit::new(EditKind::Line, text, TextToken::Body).expect("a line"),
            focused: false,
            clicks: 0,
            document: None,
        }
    }

    pub fn button_text(&self) -> String {
        format!("Pressed {} times, {}", self.clicks, if self.focused { "typing" } else { "not typing" })
    }

    pub fn document_size(&self) -> (f32, f32) {
        (self.size.0 - 32.0, (self.size.1 - 140.0).max(1.0))
    }

    /// Lay it out and build what is drawn and read.
    pub fn build(&mut self, size: (f32, f32)) {
        self.size = size;
        self.revision += 1;
        let (fonts, design) = (self.fonts.clone(), design());
        let text = &mut *fonts.borrow_mut();
        let document = self.document_size();
        self.edit.lay_out(design, text, FIELD_SIZE).expect("the field is laid out");
        if let Some(edit) = &mut self.document {
            edit.lay_out(design, text, document).expect("the document is laid out");
        }
        let button = self.button_text();
        let (title, edit, more, focused) = (&self.title, &self.edit, &self.document, self.focused);
        let viewport = Rect::new(0.0, 0.0, size.0, size.1);
        let (ui, scale) = (Interaction::default(), Scale::ONE);
        let inputs = PanelInputs { state_rev: self.revision, ui: &ui, viewport, scale, design, author_ids: None };
        let built = self.panel.update_with(inputs, text, |b| {
            let paint = Paint::Label {
                text: title.clone(),
                token: TextToken::Body,
                weight: 0,
                color: Some(ColorToken::TextPrimary),
                align: Align::Start,
                ellipsis: false,
            };
            b.leaf(Node::new("gate.title", Role::Label).label(title).paint(paint).at(Rect::xywh(16.0, 12.0, 600.0, 22.0)));
            b.begin(Node::deco().at(Rect::xywh(16.0, 44.0, 300.0, 28.0)));
            widgets::button(b, BUTTON, &button, true);
            b.end();
            b.begin(Node::deco().at(Rect::xywh(FIELD_AT.x, FIELD_AT.y, FIELD_SIZE.0, FIELD_SIZE.1)));
            let face = Face { id: FIELD, label: "Name", placeholder: "", focused, caret_on: true, reason: None };
            edit.view(b, &face, FIELD_SIZE);
            b.end();
            if let Some(edit) = more {
                b.begin(Node::deco().at(Rect::xywh(DOCUMENT_AT.x, DOCUMENT_AT.y, document.0, document.1)));
                let face = Face { id: DOCUMENT, label: "Document", placeholder: "", focused: false, caret_on: false, reason: None };
                edit.view(b, &face, document);
                b.end();
            }
        });
        built.expect("the page is built");
    }

    pub fn backspace(&mut self) {
        let text = &mut *self.fonts.borrow_mut();
        let _ = self.edit.key(design(), text, FIELD_SIZE, Key::Backspace, Mods::NONE);
    }

    /// The page as a frame of `extent` pixels, `scale` pixels to a logical one.
    pub fn draw(&mut self, extent: (u32, u32), scale: f32) -> PreparedFrame {
        self.build((extent.0 as f32 / scale, extent.1 as f32 / scale));
        let scale = Scale::new(scale).expect("a scale");
        let text = &mut *self.fonts.borrow_mut();
        let (lists, caps) = ([self.panel.display_list()], FrameCaps::default());
        prepare_frame(extent, &lists, scale, text, &mut NoResources, UiLimits::default(), caps, false).expect("a frame")
    }

    /// Where the field's caret is, for the input method.
    pub fn caret_place(&self) -> CaretPlace {
        let caret = self.edit.caret_rect(design(), FIELD_SIZE).unwrap_or(Rect::xywh(0.0, 0.0, 1.0, FIELD_SIZE.1));
        let rect = |x: f32, y: f32, width: f32, height: f32| LogicalRect {
            x: f64::from(x),
            y: f64::from(y),
            width: f64::from(width),
            height: f64::from(height),
        };
        CaretPlace {
            viewport: rect(FIELD_AT.x, FIELD_AT.y, FIELD_SIZE.0, FIELD_SIZE.1),
            caret: rect(caret.x0, caret.y0, caret.w(), caret.h()),
            scroll_x: 0.0,
            scroll_y: 0.0,
        }
    }

    /// The page for assistive tools and models, as it was built last.
    pub fn semantics(&mut self) -> SemanticFrame {
        self.build(self.size);
        let tree = self.panel.semantic(1000);
        let mut frame = SemanticFrame { name: Some(self.title.clone()), ..SemanticFrame::default() };
        for root in &tree.roots {
            frame.top.push(NodeKey(root.node_id));
            self.add(root, (0.0, 0.0), &mut frame);
        }
        frame.focus = Some(NodeKey(semantic::fnv64(if self.focused { FIELD } else { BUTTON })));
        frame
    }

    fn add(&self, from: &semantic::SemanticNode, parent: (f32, f32), frame: &mut SemanticFrame) {
        let mut node = Access::new(match from.role {
            Role::Button => accesskit::Role::Button,
            Role::TextInput => accesskit::Role::TextInput,
            Role::MultilineTextInput => accesskit::Role::MultilineTextInput,
            Role::Label => accesskit::Role::Label,
            Role::ScrollBar => accesskit::Role::ScrollBar,
            _ => accesskit::Role::Group,
        });
        node.set_author_id(from.author_id.clone());
        if let Some(label) = &from.label {
            node.set_label(label.clone());
        }
        if let Some(value) = &from.value {
            node.set_value(value.clone());
        }
        for action in &from.actions {
            match *action {
                "click" => node.add_action(accesskit::Action::Click),
                "focus" => node.add_action(accesskit::Action::Focus),
                _ if from.author_id == FIELD => node.add_action(accesskit::Action::SetValue),
                _ => {}
            }
        }
        let bounds = |r: Rect, at: (f32, f32)| {
            let edge = |value: f32, from: f32| f64::from(value - from);
            accesskit::Rect::new(edge(r.x0, at.0), edge(r.y0, at.1), edge(r.x1, at.0), edge(r.y1, at.1))
        };
        node.set_bounds(bounds(from.bounds, parent));
        let mut made = SemanticNode::new(NodeKey(from.node_id), node);
        made.children = from.children.iter().map(|child| NodeKey(child.node_id)).collect();
        if from.author_id == FIELD {
            for (at, run) in self.edit.text_runs(design(), FIELD_SIZE).iter().enumerate() {
                let key = NodeKey(from.node_id ^ (at as u64 + 1));
                made.children.push(key);
                frame.nodes.push(SemanticNode::new(key, text_run(self.edit.text(), run, bounds(run.bounds, (0.0, 0.0)))));
            }
        }
        frame.nodes.push(made);
        for child in &from.children {
            self.add(child, (from.bounds.x0, from.bounds.y0), frame);
        }
    }
}

fn text_run(text: &str, run: &TextRunData, bounds: accesskit::Rect) -> Access {
    let mut node = Access::new(accesskit::Role::TextRun);
    node.set_value(&text[run.range.clone()]);
    node.set_character_lengths(run.character_lengths.clone());
    node.set_character_positions(run.character_positions.clone());
    node.set_character_widths(run.character_widths.clone());
    let direction = if run.rtl { accesskit::TextDirection::RightToLeft } else { accesskit::TextDirection::LeftToRight };
    node.set_text_direction(direction);
    node.set_bounds(bounds);
    node
}
