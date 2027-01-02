//! A part's nodes for assistive tools and models, from Kumihimo's semantic tree, and the actions that come back.

use handshake_shell_accessibility::accesskit::{self, Action, Node, Toggled};
use handshake_shell_accessibility::{
    KeyPosition, KeySelection, NodeKey, RequestData, SemanticNode,
};
use kumihimo_ui::geom::Rect;
use kumihimo_ui::paragraph::TextRunData;
use kumihimo_ui::semantic::{fnv64, Semantic, SemanticNode as Drawn};
use kumihimo_ui::tree::Role;

/// The key of the node with this author id, as Kumihimo's panels number it.
pub fn node_key(author_id: &str) -> NodeKey {
    NodeKey(fnv64(author_id))
}

/// Something asked of a node, already checked: the node is there and offers the action.
#[derive(Clone, Copy, Debug)]
pub struct PartAction<'a> {
    pub node: NodeKey,
    pub action: Action,
    /// The value, number, selection or place that came with it. Keys are the part's own.
    pub data: Option<&'a RequestData>,
}

impl PartAction<'_> {
    /// Whether it is for the node with this author id.
    pub fn is_for(&self, author_id: &str) -> bool {
        self.node == node_key(author_id)
    }
}

/// The nodes of one part. Bounds are logical pixels in the parent's coordinates; top nodes lie in the part's area.
#[derive(Default)]
pub struct PartTree {
    pub top: Vec<NodeKey>,
    pub nodes: Vec<SemanticNode>,
    /// The node with the keyboard, while the part has it.
    pub focus: Option<NodeKey>,
}

impl PartTree {
    /// Everything a Kumihimo panel shows. Its focused node takes the focus.
    pub fn panel(&mut self, panel: &Semantic) {
        for root in &panel.roots {
            self.top.push(NodeKey(root.node_id));
            self.drawn(root, (0.0, 0.0));
        }
    }

    /// Add a node, in `parent` or at the top.
    pub fn add(&mut self, parent: Option<NodeKey>, node: SemanticNode) {
        match parent.and_then(|parent| self.find(parent)) {
            Some(parent) => parent.children.push(node.key),
            None => self.top.push(node.key),
        }
        self.nodes.push(node);
    }

    pub fn find(&mut self, key: NodeKey) -> Option<&mut SemanticNode> {
        self.nodes.iter_mut().find(|node| node.key == key)
    }

    /// Give the node `author_id` the text it shows, so that it can be read by character and word. `runs` come from
    /// Kumihimo's text controls, with bounds in that node; `selection` is its anchor and caret as bytes of `text`.
    pub fn text(&mut self, author_id: &str, text: &str, runs: &[TextRunData], selection: Option<(usize, usize)>) {
        let field = node_key(author_id);
        let key = |at: usize| NodeKey(field.0 ^ (at as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let position = |byte: usize| {
            let at = runs
                .iter()
                .position(|run| run.range.contains(&byte))
                .or_else(|| runs.iter().rposition(|run| run.range.end == byte))?;
            let mut left = byte - runs[at].range.start;
            let characters = runs[at].character_lengths.iter().take_while(|length| {
                let inside = left >= usize::from(**length);
                left = left.saturating_sub(usize::from(**length));
                inside
            });
            Some(KeyPosition { node: key(at), character_index: characters.count() })
        };
        let selection = selection.and_then(|(anchor, focus)| {
            Some(KeySelection { anchor: position(anchor)?, focus: position(focus)? })
        });
        let Some(node) = self.find(field) else {
            return;
        };
        node.text_selection = selection;
        node.children.extend((0..runs.len()).map(key));
        for (at, run) in runs.iter().enumerate() {
            let mut node = Node::new(accesskit::Role::TextRun);
            node.set_value(text.get(run.range.clone()).unwrap_or_default());
            node.set_character_lengths(run.character_lengths.clone());
            node.set_character_positions(run.character_positions.clone());
            node.set_character_widths(run.character_widths.clone());
            node.set_word_lengths(run.word_lengths.clone());
            node.set_text_direction(if run.rtl {
                accesskit::TextDirection::RightToLeft
            } else {
                accesskit::TextDirection::LeftToRight
            });
            node.set_bounds(bounds(run.bounds, (0.0, 0.0)));
            self.nodes.push(SemanticNode::new(key(at), node));
        }
    }

    fn drawn(&mut self, from: &Drawn, parent: (f32, f32)) {
        let mut node = Node::new(role(from.role));
        node.set_author_id(from.author_id.clone());
        node.set_bounds(bounds(from.bounds, parent));
        if let Some(label) = &from.label {
            node.set_label(label.clone());
        }
        if let Some(value) = &from.value {
            node.set_value(value.clone());
        }
        if let Some(number) = &from.numeric {
            node.set_numeric_value(number.value);
            node.set_min_numeric_value(number.min);
            node.set_max_numeric_value(number.max);
            node.set_numeric_value_step(number.step);
        }
        if let Some(reason) = from.availability.as_ref().and_then(|state| state.reason_text.clone()) {
            node.set_description(reason);
        }
        if from.disabled {
            node.set_disabled();
        }
        match from.role {
            Role::CheckBox | Role::MenuItemCheckBox => {
                node.set_toggled(if from.selected { Toggled::True } else { Toggled::False });
            }
            Role::Tab | Role::TreeItem => node.set_selected(from.selected),
            _ if from.selected => node.set_selected(true),
            _ => {}
        }
        for action in &from.actions {
            node.add_action(match *action {
                "click" => Action::Click,
                "focus" => Action::Focus,
                "increment" => Action::Increment,
                "decrement" => Action::Decrement,
                "set_value" => Action::SetValue,
                "expand" => Action::Expand,
                "collapse" => Action::Collapse,
                _ => continue,
            });
        }
        let key = NodeKey(from.node_id);
        if from.focused {
            self.focus = Some(key);
        }
        let mut made = SemanticNode::new(key, node);
        made.children = from.children.iter().map(|child| NodeKey(child.node_id)).collect();
        self.nodes.push(made);
        for child in &from.children {
            self.drawn(child, (from.bounds.x0, from.bounds.y0));
        }
    }
}

fn bounds(rect: Rect, parent: (f32, f32)) -> accesskit::Rect {
    let at = |value: f32, from: f32| f64::from(value - from);
    accesskit::Rect::new(at(rect.x0, parent.0), at(rect.y0, parent.1), at(rect.x1, parent.0), at(rect.y1, parent.1))
}

fn role(role: Role) -> accesskit::Role {
    match role {
        Role::Generic => accesskit::Role::GenericContainer,
        Role::Group => accesskit::Role::Group,
        Role::Toolbar => accesskit::Role::Toolbar,
        Role::Button => accesskit::Role::Button,
        Role::TabList => accesskit::Role::TabList,
        Role::Tab => accesskit::Role::Tab,
        Role::Slider => accesskit::Role::Slider,
        Role::SpinButton => accesskit::Role::SpinButton,
        Role::Tree => accesskit::Role::Tree,
        Role::TreeItem => accesskit::Role::TreeItem,
        Role::Label => accesskit::Role::Label,
        Role::Image => accesskit::Role::Image,
        Role::CheckBox => accesskit::Role::CheckBox,
        Role::MenuBar => accesskit::Role::MenuBar,
        Role::MenuItem => accesskit::Role::MenuItem,
        Role::TabPanel => accesskit::Role::TabPanel,
        Role::Status => accesskit::Role::Status,
        Role::ComboBox => accesskit::Role::ComboBox,
        Role::SearchInput => accesskit::Role::SearchInput,
        Role::Canvas => accesskit::Role::Canvas,
        Role::ScrollBar => accesskit::Role::ScrollBar,
        Role::Region => accesskit::Role::Region,
        Role::Menu => accesskit::Role::Menu,
        Role::Tooltip => accesskit::Role::Tooltip,
        Role::MenuItemCheckBox => accesskit::Role::MenuItemCheckBox,
        Role::TextInput => accesskit::Role::TextInput,
        Role::PasswordInput => accesskit::Role::PasswordInput,
        Role::MultilineTextInput => accesskit::Role::MultilineTextInput,
    }
}
