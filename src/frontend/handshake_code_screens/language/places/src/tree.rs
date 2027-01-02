//! Calls and types as a tree, of which a level is read when the person opens it.

use handshake_code_editor_language_server::{Calls, Family, LspClient, LspError, RelatedItem};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Way {
    Calls(Calls),
    Types(Family),
}

impl Way {
    pub fn other(self) -> Self {
        match self {
            Self::Calls(Calls::Incoming) => Self::Calls(Calls::Outgoing),
            Self::Calls(Calls::Outgoing) => Self::Calls(Calls::Incoming),
            Self::Types(Family::Above) => Self::Types(Family::Below),
            Self::Types(Family::Below) => Self::Types(Family::Above),
        }
    }

    pub fn words(self) -> &'static str {
        match self {
            Self::Calls(Calls::Incoming) => "Calls to",
            Self::Calls(Calls::Outgoing) => "Calls from",
            Self::Types(Family::Above) => "Types that it is made of:",
            Self::Types(Family::Below) => "Types made of",
        }
    }

    pub async fn below(self, client: &LspClient, item: &RelatedItem) -> Result<Vec<RelatedItem>, LspError> {
        match self {
            Self::Calls(calls) => client.calls(item, calls).await,
            Self::Types(family) => client.family(item, family).await,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Opened {
    Closed,
    Reading,
    Open,
    /// Nothing is below it.
    Empty,
}

#[derive(Clone)]
pub(crate) struct Node {
    /// Stays the same while rows come and go.
    pub id: u64,
    pub level: u8,
    pub opened: Opened,
    pub item: RelatedItem,
}

#[derive(Clone)]
pub(crate) struct Tree {
    pub way: Way,
    pub nodes: Vec<Node>,
    next: u64,
}

impl Tree {
    pub fn new(way: Way, roots: Vec<RelatedItem>) -> Self {
        let mut tree = Self { way, nodes: Vec::new(), next: 1 };
        tree.nodes = roots.into_iter().map(|item| tree.node(0, item)).collect();
        tree
    }

    fn node(&mut self, level: u8, item: RelatedItem) -> Node {
        self.next += 1;
        Node { id: self.next, level, opened: Opened::Closed, item }
    }

    pub fn close(&mut self, at: usize) {
        let level = self.nodes[at].level;
        let below = self.nodes[at + 1..].iter().take_while(|node| node.level > level).count();
        self.nodes.drain(at + 1..at + 1 + below);
        self.nodes[at].opened = Opened::Closed;
    }

    /// The answer for a node. It may be closed or gone meanwhile.
    pub fn fill(&mut self, id: u64, items: Vec<RelatedItem>) {
        let Some(at) = self.nodes.iter().position(|node| node.id == id && node.opened == Opened::Reading) else { return };
        let level = self.nodes[at].level.saturating_add(1);
        self.nodes[at].opened = if items.is_empty() { Opened::Empty } else { Opened::Open };
        let below: Vec<Node> = items.into_iter().map(|item| self.node(level, item)).collect();
        self.nodes.splice(at + 1..at + 1, below);
    }
}
