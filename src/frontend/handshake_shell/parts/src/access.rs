//! The shown parts as one tree for assistive tools, and their requests to the part that the node is of.

use handshake_shell_accessibility::accesskit::{self, Action, Node};
use handshake_shell_accessibility::{
    AccessRequest, AccessTarget, KeyPosition, KeySelection, NodeKey, RequestData, SemanticFrame, SemanticNode, TextTarget,
};
use handshake_shell_part::{node_key, PartAction, PartTree};
use handshake_shell_window::Control;

use crate::state::{By, State};

fn salted(selection: KeySelection, salt: u64) -> KeySelection {
    let at = |place: KeyPosition| KeyPosition { node: NodeKey(place.node.0 ^ salt), ..place };
    KeySelection { anchor: at(selection.anchor), focus: at(selection.focus) }
}

impl State {
    pub(crate) fn accessibility(&mut self, title: &str) -> Option<SemanticFrame> {
        if !std::mem::take(&mut self.drawn) {
            return None;
        }
        self.keys.clear();
        let mut frame = SemanticFrame { name: Some(title.to_owned()), ..SemanticFrame::default() };
        for part in self.shown() {
            let slot = &self.slots[part];
            let salt = slot.salt;
            let mut tree = PartTree::default();
            slot.part.accessibility(&mut tree);
            let own = |key: NodeKey| NodeKey(key.0 ^ salt);
            let group = NodeKey(salt);
            let mut node = Node::new(accesskit::Role::Region);
            node.set_label(slot.part.title());
            node.set_author_id(slot.id);
            node.add_action(Action::Focus);
            let edge = |value: f32| f64::from(value);
            let area = slot.area;
            node.set_bounds(accesskit::Rect::new(edge(area.x0), edge(area.y0), edge(area.x1), edge(area.y1)));
            let mut node = SemanticNode::new(group, node);
            node.children = tree.top.iter().copied().map(own).collect();
            frame.top.push(group);
            frame.nodes.push(node);
            self.keys.insert(group, part);
            let field = slot.part.text_focus().map(|text| text.field);
            let field = field.filter(|field| tree.nodes.iter().any(|node| node.key == *field));
            if part == self.focus {
                frame.focus = Some(field.or(tree.focus).map_or(group, own));
            }
            for mut node in tree.nodes {
                if field == Some(node.key) {
                    node.text_target = Some(TextTarget(salt ^ node.key.0));
                }
                node.key = own(node.key);
                node.children.iter_mut().for_each(|child| *child = own(*child));
                node.relations.iter_mut().for_each(|(_, other)| *other = own(*other));
                node.text_selection = node.text_selection.map(|selection| salted(selection, salt));
                self.keys.insert(node.key, part);
                frame.nodes.push(node);
            }
        }
        if let Some(said) = &self.keys_of.said {
            let mut node = Node::new(accesskit::Role::Status);
            node.set_value(said.as_str());
            node.set_author_id("window.keys");
            node.set_live(accesskit::Live::Polite);
            let key = node_key("window.keys");
            frame.top.push(key);
            frame.nodes.push(SemanticNode::new(key, node));
        }
        self.menu_nodes(&mut frame);
        Some(frame)
    }

    pub(crate) fn request(&mut self, control: &Control, request: &AccessRequest) {
        let AccessTarget::Node(key) = request.target() else {
            return;
        };
        let by = By { at: request.at(), origin: request.origin(), stamp: None };
        if self.menu_request(control, by, key, request.action()) {
            return;
        }
        let Some(part) = self.keys.get(&key).copied().filter(|part| self.is_free(*part)) else {
            return;
        };
        let salt = self.slots[part].salt;
        self.todo.redraw = true;
        if request.action() == Action::Focus {
            self.move_focus(control, by, part);
        }
        if key.0 == salt {
            return;
        }
        let data = request.data().map(|data| match data {
            RequestData::SetTextSelection(selection) => RequestData::SetTextSelection(salted(*selection, salt)),
            other => other.clone(),
        });
        let action = PartAction { node: NodeKey(key.0 ^ salt), action: request.action(), data: data.as_ref() };
        let ((), wishes) = self.call(control, by, part, |part, context| part.action(&action, context));
        self.carry_out(control, by, part, wishes);
    }
}
