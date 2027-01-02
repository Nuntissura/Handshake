//! Draws the embeds of a note with Kumihimo. The page keeps one [`EmbedRow`] for every embed in view and places it
//! between its lines of text; [`EnlargedView`] lies above the page. What is shown comes as data from
//! `handshake_embed_views_model`, and what the person does goes back as an act. Nothing is decided here.

mod enlarged;
mod nodes;
mod note;
mod row;

pub use enlarged::{EnlargedAct, EnlargedView};
pub use row::EmbedRow;

use kumihimo_ui::design::Design;
use kumihimo_ui::display::DisplayList;
use kumihimo_ui::geom::{Point, Rect, Scale};
use kumihimo_ui::semantic::{fnv64, Semantic, SemanticNode};
use kumihimo_ui::text::Text;
use kumihimo_ui::tree::{Builder, Interaction, Panel, PanelInputs};

/// The surroundings of a drawing.
#[derive(Clone, Copy)]
pub struct Around<'a> {
    /// The author ids begin with this: lower case, digits and hyphens, parts divided by dots. Every embed has its own.
    pub id: &'a str,
    pub scale: Scale,
    pub design: &'a Design,
    /// Of the whole page: what has the pointer and the keyboard.
    pub interaction: &'a Interaction,
}

/// What both drawings share: a panel that is built again only when something changed, and the act of each control.
struct Drawn<A> {
    panel: Panel,
    revision: u64,
    acts: Vec<(String, A)>,
}

impl<A> Default for Drawn<A> {
    fn default() -> Self {
        Self { panel: Panel::default(), revision: 0, acts: Vec::new() }
    }
}

impl<A: Copy> Drawn<A> {
    fn update(&mut self, around: &Around<'_>, size: (f32, f32), text: &mut Text, view: impl FnOnce(&mut Builder<'_>)) {
        let inputs = PanelInputs {
            state_rev: self.revision,
            ui: around.interaction,
            viewport: Rect::xywh(0.0, 0.0, size.0, size.1),
            scale: around.scale,
            design: around.design,
            author_ids: None,
        };
        // It is refused only for a wrong id, which the page gives; then the last drawing stays.
        let refused = self.panel.update_with(inputs, text, view).is_err();
        debug_assert!(!refused, "an author id under {} is not valid or not unique", around.id);
    }

    fn draw(&self, at: Point, list: &mut DisplayList) {
        list.items.extend(self.panel.display_list().items.iter().map(|item| item.translated(at.x, at.y)));
    }

    fn act(&self, author_id: &str) -> Option<A> {
        self.acts.iter().find(|(id, _)| id == author_id).map(|(_, act)| *act)
    }

    fn act_of_node(&self, node: u64) -> Option<A> {
        self.acts.iter().find(|(id, _)| fnv64(id) == node).map(|(_, act)| *act)
    }

    fn semantic(&self, at: Point) -> Semantic {
        fn moved(node: &mut SemanticNode, at: Point) {
            node.bounds = node.bounds.translate(at.x, at.y);
            node.children.iter_mut().for_each(|child| moved(child, at));
        }
        let mut semantic = self.panel.semantic(1000);
        semantic.roots.iter_mut().for_each(|root| moved(root, at));
        semantic
    }
}
