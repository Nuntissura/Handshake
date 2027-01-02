//! What stands under the tree: a question to the person, or why something did not work.

use std::path::PathBuf;
use std::sync::Arc;

use handshake_code_editor_explorer::Work;
use kumihimo_ui::design::{Design, MetricToken as M};
use kumihimo_ui::display::DisplayList;
use kumihimo_ui::geom::{Point, Rect};
use kumihimo_ui::paragraph::{ParagraphRequest, RunStyle};
use kumihimo_ui::text::Text;
use kumihimo_ui::tokens::{ColorToken, StyleKind, TextToken};
use kumihimo_ui::tree::{Action, Align, Builder, Node, Paint, Role};

use crate::draw::words;

pub(crate) const YES: &str = "explorer.question.yes";
pub(crate) const NO: &str = "explorer.question.no";
pub(crate) const MESSAGE: &str = "explorer.message";

const PAD: f32 = 8.0;
const BUTTON: f32 = 96.0;

/// Only the person says yes.
pub(crate) struct Question {
    pub text: String,
    /// The words of the button that does it.
    pub yes: &'static str,
    pub after: AfterYes,
}

pub(crate) enum AfterYes {
    /// These go without the Recycle Bin.
    DeleteForGood(Vec<PathBuf>),
    /// Work in a place that asks before it.
    Start(Work),
}

/// Laid out for one drawing.
pub(crate) struct Foot {
    text: String,
    list: Arc<DisplayList>,
    words: f32,
    yes: Option<&'static str>,
    pub height: f32,
}

impl Foot {
    /// A question goes before an error.
    pub fn new(question: Option<&Question>, error: Option<&str>, width: f32, design: &Design, text: &mut Text) -> Option<Self> {
        let (shown, yes, color) = match (question, error) {
            (Some(question), _) => (question.text.as_str(), Some(question.yes), ColorToken::TextPrimary),
            (None, Some(error)) => (error, None, ColorToken::StatusError),
            (None, None) => return None,
        };
        let found = text.style_of(TextToken::Body, 0);
        let style = RunStyle { size: found.size, weight: found.weight, mono: found.mono, tnum: found.tnum };
        let wrap_width = Some((width - 2.0 * PAD).max(1.0));
        let request = ParagraphRequest { wrap_width, ..ParagraphRequest::new(shown, style, found.line) };
        let mut list = DisplayList::default();
        // A refusal is kept in the diagnostics of `Text`; the buttons stay.
        let words = text.paragraph(&request).map_or(found.line, |paragraph| {
            paragraph.draw(&mut list, Point::new(0.0, 0.0), 0..paragraph.lines.len(), design.color(color), &[]);
            paragraph.height
        });
        let buttons = if yes.is_some() { design.metric(M::SizeButtonH) + PAD } else { 0.0 };
        Some(Self { text: shown.to_owned(), list: Arc::new(list), words, yes, height: words + buttons + 2.0 * PAD })
    }

    pub fn draw(&self, b: &mut Builder<'_>, area: Rect) {
        let fill = if self.yes.is_some() { ColorToken::SurfaceRaised } else { ColorToken::StatusErrorBg };
        let role = if self.yes.is_some() { Role::Group } else { Role::Status };
        let mut node = Node::new(MESSAGE, role).label(self.text.as_str()).paint(Paint::Fill(fill)).at(area);
        if self.yes.is_none() {
            node = node.actions(&[Action::Click]);
        }
        b.begin(node);
        let inside = Rect::xywh(PAD, PAD, (area.w() - 2.0 * PAD).max(1.0), self.words);
        b.leaf(Node::deco().paint(Paint::Drawn(self.list.clone())).at(inside));
        if let Some(yes) = self.yes {
            let (height, radius) = (b.design().metric(M::SizeButtonH), b.design().metric(M::RadiusR1Control));
            let width = BUTTON.min((inside.w() - PAD) / 2.0).max(1.0);
            for (place, id, label) in [(0.0, YES, yes), (1.0, NO, "Cancel")] {
                let at = Rect::xywh(PAD + place * (width + PAD), 2.0 * PAD + self.words, width, height);
                let node = Node::new(id, Role::Button).label(label).actions(&[Action::Click]);
                b.begin(node.paint(Paint::Surface { kind: StyleKind::Control, radius }).at(at));
                let all = Rect::xywh(0.0, 0.0, width, height);
                words(b, label, TextToken::Body, ColorToken::TextPrimary, Align::Center, all);
                b.end();
            }
        }
        b.end();
    }
}
