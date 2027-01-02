//! What a search in the workspace finds, and what opening it means.

use serde::Deserialize;
use serde_json::Value;

/// Everything a search can find.
pub const SOURCE_KINDS: [&str; 9] = [
    "loom_block",
    "file",
    "tag_hub",
    "document",
    "symbol",
    "work_packet",
    "micro_task",
    "user_manual_page",
    "wiki_page",
];

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Hit {
    /// `loom_block`, `knowledge_entity`, `user_manual_page` or `wiki_page`.
    pub result_kind: String,
    /// One of [`SOURCE_KINDS`].
    pub source_kind: String,
    pub ref_id: String,
    pub title: String,
    #[serde(default)]
    pub excerpt: String,
    #[serde(default)]
    pub block: Value,
    #[serde(default)]
    pub metadata: Value,
}

/// What opening a hit opens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    UserManual { slug: String },
    WikiPage { projection_id: String },
    Document { document_id: String },
    LoomBlock { block_id: String },
    /// A saved view of a collection of blocks.
    BlockCollectionView { view_block_id: String },
    CodeSymbol { symbol_entity_id: String },
    WorkPacket { wp_id: String },
    MicroTask { mt_id: String, wp_id: Option<String> },
    /// The app has no place for it, so its row cannot be chosen.
    Unsupported,
}

impl Target {
    pub fn enabled(&self) -> bool {
        *self != Target::Unsupported
    }

    pub fn label(&self) -> &'static str {
        match self {
            Target::WikiPage { .. } => "Open wiki page",
            Target::UserManual { .. } => "Open UserManual page",
            Target::Document { .. } => "Open document",
            Target::LoomBlock { .. } => "Open Loom block",
            Target::BlockCollectionView { .. } => "Open block collection view",
            Target::CodeSymbol { .. } => "Open code symbol",
            Target::WorkPacket { .. } => "Open Kernel DCC work packet",
            Target::MicroTask { .. } => "Open Kernel DCC microtask",
            Target::Unsupported => "No direct app target yet",
        }
    }
}

fn filled(text: &str) -> Option<&str> {
    Some(text.trim()).filter(|text| !text.is_empty())
}

fn text<'a>(value: &'a Value, field: &str) -> Option<&'a str> {
    filled(value.get(field)?.as_str()?)
}

impl Hit {
    /// How the list of recent items names it.
    pub fn key(&self) -> String {
        format!("{}:{}", self.source_kind, self.ref_id)
    }

    pub fn kind_label(&self) -> &'static str {
        match self.source_kind.as_str() {
            "loom_block" => "Loom Block",
            "file" => "File",
            "tag_hub" => "Tag Hub",
            "document" => "Document",
            "symbol" => "Symbol",
            "work_packet" => "Work Packet",
            "micro_task" => "Microtask",
            "user_manual_page" => "UserManual Page",
            "wiki_page" => "Wiki Page",
            _ => "Unknown",
        }
    }

    /// The note that can be edited.
    pub fn document_id(&self) -> Option<&str> {
        text(&self.metadata, "rich_document_id")
            .or(text(&self.metadata, "document_id"))
            .or(text(&self.block, "document_id"))
            .or(filled(&self.ref_id).filter(|_| self.source_kind == "document"))
            .filter(|id| id.starts_with("KRD-"))
    }

    /// The order of the questions counts: a block that is a note opens as the note.
    pub fn target(&self) -> Target {
        let id = filled(&self.ref_id);
        let own = |kind: &str| id.filter(|_| self.source_kind == kind).map(str::to_owned);
        let meta = |field: &str| text(&self.metadata, field);
        if let Some(projection_id) = own("wiki_page") {
            return Target::WikiPage { projection_id };
        }
        if self.source_kind == "user_manual_page" {
            if let Some(slug) = meta("page_slug").or(id) {
                return Target::UserManual { slug: slug.to_owned() };
            }
        }
        let content_type = text(&self.block, "content_type").or(meta("content_type"));
        if let Some(view_block_id) = own("loom_block").filter(|_| content_type == Some("view_def")) {
            return Target::BlockCollectionView { view_block_id };
        }
        let block_document = text(&self.block, "document_id").filter(|_| self.source_kind == "loom_block");
        if let Some(document_id) = self.document_id().or(block_document) {
            return Target::Document { document_id: document_id.to_owned() };
        }
        if let Some(block_id) = own("loom_block").or_else(|| own("file")).or_else(|| own("tag_hub")) {
            return Target::LoomBlock { block_id };
        }
        if let Some(symbol_entity_id) = own("symbol") {
            return Target::CodeSymbol { symbol_entity_id };
        }
        let named = |prefix: &str| meta("entity_key").and_then(|key| first_id(key, prefix));
        let packet = meta("work_packet_id").or(meta("wp_id"));
        match self.source_kind.as_str() {
            "work_packet" => packet
                .or_else(|| named("WP-"))
                .or_else(|| first_id(&self.ref_id, "WP-"))
                .map(|id| Target::WorkPacket { wp_id: id.to_owned() }),
            "micro_task" => meta("micro_task_id")
                .or(meta("mt_id"))
                .or_else(|| named("MT-"))
                .or_else(|| first_id(&self.ref_id, "MT-"))
                .map(|id| Target::MicroTask {
                    mt_id: id.to_owned(),
                    wp_id: packet.or(meta("work_packet")).or_else(|| named("WP-")).map(str::to_owned),
                }),
            _ => None,
        }
        .unwrap_or(Target::Unsupported)
    }

    /// A note is found twice, as its block and as its document. It gets one line, that of the block.
    pub fn is_doubled_note(&self, all: &[Hit]) -> bool {
        let target = self.target();
        self.source_kind == "document"
            && target.enabled()
            && all.iter().filter(|other| other.source_kind == "loom_block").any(|other| {
                other.ref_id.trim() == self.ref_id.trim() || other.target() == target
            })
    }
}

/// The first id such as `WP-12` in a text, whole words only, in any case.
fn first_id<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    text.split(|letter: char| !letter.is_ascii_alphanumeric() && letter != '-').find(|word| {
        word.get(..prefix.len()).is_some_and(|start| start.eq_ignore_ascii_case(prefix)) && word.len() > prefix.len()
    })
}

/// What the person opened before comes first, the last one on top. The rest keeps the order of the search.
pub fn recent_first(hits: &mut [Hit], recent: &[String]) {
    hits.sort_by_cached_key(|hit| {
        let key = hit.key();
        recent.iter().position(|other| *other == key).unwrap_or(usize::MAX)
    });
}
