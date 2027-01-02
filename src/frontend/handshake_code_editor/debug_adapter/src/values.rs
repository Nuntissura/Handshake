use std::collections::{HashMap, HashSet};

use crate::protocol::{WireScope, WireValue};

/// The same for the same value at every stop, such as `scope/Locals/point/x`. Use it as the id on the screen.
pub type NodeId = String;

/// From this many elements on, a list is shown in parts.
const PART: i64 = 100;

/// A scope, a variable, a watch or a result in the console.
#[derive(Debug, Clone, Default)]
pub struct Node {
    pub name: String,
    pub value: String,
    pub type_name: Option<String>,
    /// `property`, `method`, `class`, `data`, `virtual` and others, when the debugger says so.
    pub kind: Option<String>,
    pub children: Children,
    /// The value differs from the one at the last stop.
    pub changed: bool,
    /// Why there is no value.
    pub error: Option<String>,
    /// The value is fetched only when a person opens it, because that runs code of the program.
    pub lazy: bool,
    pub read_only: bool,
    /// An expression for the same value, for a new watch.
    pub expression: Option<String>,
    /// Where it is in memory, for [`Session::read_memory`](crate::Session::read_memory).
    pub memory: Option<String>,
    pub(crate) reference: i64,
    /// What holds it: needed to change it.
    pub(crate) container: i64,
    pub(crate) named: i64,
    pub(crate) indexed: i64,
    /// This node is a part of a long list: where it starts and how many it has.
    pub(crate) part: Option<(i64, i64)>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Children {
    #[default]
    None,
    Closed,
    Loading,
    Open(Vec<NodeId>),
    Failed(String),
}

/// All values of a session that were fetched.
#[derive(Debug, Default)]
pub struct Values {
    nodes: HashMap<NodeId, Node>,
    /// What the person opened. It is opened again after the next step.
    open: HashSet<NodeId>,
    before: HashMap<NodeId, String>,
    known_scopes: HashSet<NodeId>,
}

impl Values {
    pub fn get(&self, id: &str) -> Option<&Node> {
        self.nodes.get(id)
    }

    /// Makes room for the values of a new stop or another frame. What the console shows stays. With `compare`, values
    /// that differ from the old ones are marked as changed.
    pub(crate) fn clear(&mut self, compare: bool) {
        let (console, old): (HashMap<_, _>, HashMap<_, _>) =
            std::mem::take(&mut self.nodes).into_iter().partition(|(id, _)| id.starts_with("console/"));
        self.nodes = console;
        self.before = if compare { old.into_iter().map(|(id, node)| (id, node.value)).collect() } else { HashMap::new() };
    }

    pub(crate) fn insert(&mut self, id: NodeId, mut node: Node) {
        node.changed = node.error.is_none() && self.before.get(&id).is_some_and(|before| *before != node.value);
        self.nodes.insert(id, node);
    }

    pub(crate) fn remove(&mut self, id: &str) {
        let below = format!("{id}/");
        self.nodes.retain(|node, _| node != id && !node.starts_with(&below));
        self.open.retain(|node| node != id && !node.starts_with(&below));
    }

    /// The scopes of a frame. The first one that costs nothing is open until a person closes it.
    pub(crate) fn add_scopes(&mut self, scopes: Vec<WireScope>) -> Vec<NodeId> {
        let mut ids = Vec::new();
        let mut names = HashSet::new();
        for scope in scopes {
            let id = unique(&mut names, format!("scope/{}", scope.name));
            if ids.is_empty() && !scope.expensive && !self.known_scopes.contains(&id) {
                self.open.insert(id.clone());
            }
            self.known_scopes.insert(id.clone());
            let node = Node {
                name: scope.name,
                reference: scope.variables_reference,
                named: scope.named_variables.unwrap_or(0),
                indexed: scope.indexed_variables.unwrap_or(0),
                ..Node::default()
            };
            self.insert(id.clone(), node.closed());
            ids.push(id);
        }
        ids
    }

    /// Which children must be fetched to open this node. `None`: nothing has to be fetched.
    pub(crate) fn begin_open(&mut self, id: &str) -> Option<Fetch> {
        self.open.insert(id.to_owned());
        let node = self.nodes.get_mut(id)?;
        if node.reference <= 0 || !matches!(node.children, Children::Closed | Children::Failed(_)) {
            return None;
        }
        node.children = Children::Loading;
        let (reference, lazy) = (node.reference, node.lazy);
        let (start, count) = node.part.unwrap_or((0, node.indexed));
        if count <= PART && node.part.is_none() {
            return Some(Fetch { reference, lazy, filter: None });
        }
        if count <= PART {
            return Some(Fetch { reference, lazy, filter: Some(("indexed", start, count)) });
        }
        // A long list: first its named children, and then parts of at most a hundred parts.
        let named = node.named;
        let whole = node.part.is_none();
        let mut size = PART;
        while count > size * PART {
            size *= PART;
        }
        let mut parts = Vec::new();
        for from in (start..start + count).step_by(size as usize) {
            let length = size.min(start + count - from);
            let part = Node {
                name: format!("[{from}..{}]", from + length - 1),
                reference,
                part: Some((from, length)),
                ..Node::default()
            };
            let part_id = format!("{id}/{}", part.name);
            self.insert(part_id.clone(), part.closed());
            parts.push(part_id);
        }
        if let Some(node) = self.nodes.get_mut(id) {
            node.children = Children::Open(parts);
        }
        (whole && named > 0).then_some(Fetch { reference, lazy, filter: Some(("named", 0, 0)) })
    }

    pub(crate) fn close(&mut self, id: &str) {
        self.open.remove(id);
        if let Some(node) = self.nodes.get_mut(id) {
            if node.reference > 0 {
                node.children = Children::Closed;
            }
        }
    }

    /// Takes in fetched children. Returns those that were open before.
    pub(crate) fn add_children(&mut self, id: &str, fetched: Result<Vec<WireValue>, String>) -> Vec<NodeId> {
        let Some(parent) = self.nodes.get_mut(id) else { return Vec::new() };
        let reference = parent.reference;
        let values = match fetched {
            Ok(values) => values,
            Err(error) => {
                parent.children = Children::Failed(error);
                return Vec::new();
            }
        };
        if parent.lazy {
            // The one child is the value itself.
            if let Some(value) = values.into_iter().next() {
                let name = std::mem::take(&mut parent.name);
                let mut node = Node::from_wire(value, parent.container);
                (node.name, node.lazy) = (name, false);
                self.insert(id.to_owned(), node);
            }
            return Vec::new();
        }
        // The parts of a long list stand there already; its named children come before them.
        let parts = match std::mem::take(&mut parent.children) {
            Children::Open(parts) => parts,
            _ => Vec::new(),
        };
        let mut children = Vec::new();
        let mut names = HashSet::new();
        for value in values {
            let child = unique(&mut names, format!("{id}/{}", value.name));
            self.insert(child.clone(), Node::from_wire(value, reference));
            children.push(child);
        }
        let again = children.iter().filter(|child| self.open.contains(*child)).cloned().collect();
        children.extend(parts);
        if let Some(parent) = self.nodes.get_mut(id) {
            parent.children = Children::Open(children);
        }
        again
    }

    pub(crate) fn is_open(&self, id: &str) -> bool {
        self.open.contains(id)
    }
}

pub(crate) struct Fetch {
    pub reference: i64,
    pub lazy: bool,
    /// Which children, from where and how many.
    pub filter: Option<(&'static str, i64, i64)>,
}

impl Node {
    pub(crate) fn from_wire(value: WireValue, container: i64) -> Self {
        let has = |name: &str| value.presentation_hint.attributes.iter().any(|attribute| attribute == name);
        let read_only = has("readOnly");
        let error = has("failedEvaluation").then(|| value.value.clone());
        Self {
            name: value.name,
            value: value.value,
            type_name: value.type_name,
            kind: value.presentation_hint.kind,
            error,
            lazy: value.presentation_hint.lazy,
            read_only,
            expression: value.evaluate_name,
            memory: value.memory_reference,
            reference: value.variables_reference,
            container,
            named: value.named_variables.unwrap_or(0),
            indexed: value.indexed_variables.unwrap_or(0),
            ..Self::default()
        }
        .closed()
    }

    pub(crate) fn failed(name: String, error: String) -> Self {
        Self { name, error: Some(error), ..Self::default() }
    }

    fn closed(mut self) -> Self {
        self.children = if self.reference > 0 { Children::Closed } else { Children::None };
        self
    }
}

/// Rust programs often have two variables with one name.
fn unique(names: &mut HashSet<NodeId>, id: NodeId) -> NodeId {
    let mut free = id.clone();
    let mut number = 1;
    while !names.insert(free.clone()) {
        number += 1;
        free = format!("{id}#{number}");
    }
    free
}
