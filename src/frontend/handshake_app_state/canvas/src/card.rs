//! What lies on a canvas. A card refers to a block, it never holds a copy of it.

use handshake_app_state_atelier_item::atelier_open_targets;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CanvasCardKind {
    /// Made on the canvas by typing a text.
    TextCard,
    /// Shows a block that exists on its own.
    #[default]
    BlockRef,
}

impl CanvasCardKind {
    pub fn is_text_card(self) -> bool {
        matches!(self, Self::TextCard)
    }
}

/// What is known of the block behind a card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CanvasLinkResolution {
    Loading,
    Resolved,
    Unresolved { title: Option<String> },
    Failed { reason: String },
}

#[derive(Debug, Clone, PartialEq)]
pub struct CanvasPlacementCard {
    pub placement_id: String,
    pub placed_block_id: String,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub z_index: i32,
    pub group_id: Option<String>,
    pub live_title: Option<String>,
    pub link_resolution: CanvasLinkResolution,
    pub live_content_type: Option<String>,
    pub loom_content_hash: Option<String>,
    pub card_kind: CanvasCardKind,
    /// Text of a text card, while it is typed here.
    pub live_body: Option<String>,
    /// The Atelier items this card stands for, as `kind:id`.
    pub atelier_refs: Vec<String>,
}

impl CanvasPlacementCard {
    pub fn new(
        placement_id: impl Into<String>,
        placed_block_id: impl Into<String>,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
    ) -> Self {
        Self {
            placement_id: placement_id.into(),
            placed_block_id: placed_block_id.into(),
            x,
            y,
            w,
            h,
            z_index: 0,
            group_id: None,
            live_title: None,
            link_resolution: CanvasLinkResolution::Loading,
            live_content_type: None,
            loom_content_hash: None,
            card_kind: CanvasCardKind::BlockRef,
            live_body: None,
            atelier_refs: Vec::new(),
        }
    }

    pub fn mark_text_card(&mut self) {
        self.card_kind = CanvasCardKind::TextCard;
        self.live_body.get_or_insert_default();
    }

    /// The kind of the block and what it is in Atelier.
    pub fn subtitle(&self) -> Option<String> {
        let atelier = match atelier_open_targets(&self.atelier_refs).as_slice() {
            [] => None,
            [only] => only.split_once(':').map(|(kind, _)| format!("Atelier {kind}")),
            several => Some(format!("{} Atelier items", several.len())),
        };
        match (self.live_content_type.clone(), atelier) {
            (Some(content_type), Some(atelier)) => Some(format!("{content_type} · {atelier}")),
            (content_type, atelier) => content_type.or(atelier),
        }
    }

    pub fn mark_live_resolved(&mut self, block: &LiveBlock) {
        self.live_title = block.title.clone();
        self.live_content_type = Some(block.content_type.clone());
        self.loom_content_hash = block.content_hash.clone();
        self.link_resolution = CanvasLinkResolution::Resolved;
    }

    pub fn mark_live_unresolved(&mut self, title: Option<String>) {
        self.forget_block();
        self.link_resolution =
            CanvasLinkResolution::Unresolved { title: title.filter(|title| !title.trim().is_empty()) };
    }

    pub fn mark_live_failed(&mut self, reason: impl Into<String>) {
        self.forget_block();
        self.link_resolution = CanvasLinkResolution::Failed { reason: reason.into() };
    }

    fn forget_block(&mut self) {
        self.live_title = None;
        self.live_content_type = None;
        self.loom_content_hash = None;
    }

    pub fn unresolved_link_title(&self) -> Option<&str> {
        match &self.link_resolution {
            CanvasLinkResolution::Unresolved { title: Some(title) } if !title.trim().is_empty() => Some(title),
            _ => None,
        }
    }

    pub fn display_title(&self) -> &str {
        if let Some(title) = self.live_title.as_deref().filter(|title| !title.trim().is_empty()) {
            return title;
        }
        match &self.link_resolution {
            CanvasLinkResolution::Loading => "(loading reference)",
            CanvasLinkResolution::Failed { .. } => "(reference unavailable)",
            _ => self.unresolved_link_title().unwrap_or("(stale reference)"),
        }
    }
}

/// A line between two cards that exists on this canvas only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisualEdge {
    pub visual_edge_id: String,
    pub from_placement_id: String,
    pub to_placement_id: String,
}

/// The block behind a card as it is now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveBlock {
    pub title: Option<String>,
    pub content_type: String,
    pub content_hash: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlockError {
    Missing,
    Unavailable(String),
}
