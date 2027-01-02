//! The text for screen readers and models.

use handshake_shell_part::accessibility::accesskit::{Action, Node, Rect as Bounds, Role};
use handshake_shell_part::accessibility::{RequestData, SemanticNode};
use handshake_shell_part::{node_key, PartAction, PartContext, PartTree};

use crate::pane::{actor, TextPane};

impl TextPane {
    /// The text in view, by character and word, with the selection, and the list over it.
    pub fn accessibility(&self, tree: &mut PartTree) {
        let mut node = Node::new(Role::MultilineTextInput);
        node.set_author_id(self.id.clone());
        node.set_label(self.name.clone());
        let area = self.area;
        node.set_bounds(Bounds::new(area.x0.into(), area.y0.into(), area.x1.into(), area.y1.into()));
        node.add_action(Action::Focus);
        node.add_action(Action::ScrollUp);
        node.add_action(Action::ScrollDown);
        if self.view.is_read_only() {
            node.set_read_only();
        } else {
            node.add_action(Action::SetValue);
            node.add_action(Action::ReplaceSelectedText);
        }
        let key = node_key(&self.id);
        tree.add(None, SemanticNode::new(key, node));
        if self.focused && !self.is_inset_focused() {
            tree.focus = Some(key);
        }
        let primary = self.view.selections().cursors.primary();
        let (text, runs, selection) = self.surface.accessible(primary.anchor, self.primary());
        tree.text(&self.id, &text, &runs, selection);
        self.popup.accessibility(&self.list_id(), if self.menu.is_some() { "Menu" } else { "Suggestions" }, tree);
        self.tip.accessibility(&format!("{}.tip", self.id), tree);
        self.about.accessibility(&format!("{}.about", self.id), tree);
        if let Some(between) = &self.between {
            between.accessibility(tree);
        }
    }

    fn list_id(&self) -> String {
        format!("{}.list", self.id)
    }

    /// What an assistive tool or a model asked. True: it was for this text.
    pub fn action(&mut self, action: &PartAction<'_>, context: &mut PartContext<'_>) -> bool {
        if self.between.as_mut().is_some_and(|between| between.action(action, context)) {
            return true;
        }
        let by = actor(context.origin);
        if let Some(entry) = self.popup.entry_of(&self.list_id(), |id| action.is_for(id)) {
            if action.action == Action::Click {
                self.choose(entry, context);
            }
            return true;
        }
        if !action.is_for(&self.id) {
            return false;
        }
        self.focus_inset(false, context);
        match (action.action, action.data) {
            // The whole text, in one undo step.
            (Action::SetValue, Some(RequestData::Value(text))) => {
                let all = 0..self.view.document().text().0.len_bytes();
                self.view.replace(all, text, by);
            }
            (Action::ReplaceSelectedText, Some(RequestData::Value(text))) => {
                self.view.insert(text, by);
            }
            (Action::ScrollUp, _) => _ = self.view.run("scroll_page_up", by),
            (Action::ScrollDown, _) => _ = self.view.run("scroll_page_down", by),
            _ => {}
        }
        self.tell();
        true
    }
}
