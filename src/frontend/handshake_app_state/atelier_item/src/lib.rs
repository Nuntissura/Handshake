//! How a note, a page or a card on the canvas names something in Atelier.

use serde::{Deserialize, Serialize};

/// The kinds of a link in a note that lead to Atelier.
pub const ATELIER_EMBED_REF_KINDS: [&str; 7] = [
    "atelier",
    "media",
    "media_album",
    "folder",
    "source_url",
    "character",
    "character_sheet",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AtelierItemKind {
    /// A media asset (image/video/album from the atelier intake store).
    Media,
    /// A CKC/Atelier media collection reference. This is a chip, not a renderable rich-editor `album`.
    MediaAlbum,
    /// A CKC/Atelier source-folder provenance reference.
    Folder,
    /// A CKC/Atelier source-URL provenance reference.
    SourceUrl,
    /// A character (atelier character record).
    Character,
    /// A versioned character sheet (`atelier://sheet/{character}/{version}`).
    CharacterSheet,
}

impl AtelierItemKind {
    /// The kind as a link in a note and a card on the canvas store it.
    pub fn ref_kind(self) -> &'static str {
        match self {
            AtelierItemKind::Media => "media",
            AtelierItemKind::MediaAlbum => "media_album",
            AtelierItemKind::Folder => "folder",
            AtelierItemKind::SourceUrl => "source_url",
            AtelierItemKind::Character => "character",
            AtelierItemKind::CharacterSheet => "character_sheet",
        }
    }

    /// Parse a backend/embed `refKind` string back into a kind, or `None` for a non-CKC kind (so the
    /// embed renderer can tell a CKC chip from a media embed / wikilink). `"atelier"` (the generic CKC
    /// kind) maps to [`AtelierItemKind::Media`] as the safe default for an unspecified atelier item.
    pub fn from_ref_kind(ref_kind: &str) -> Option<Self> {
        match ref_kind {
            "media" | "atelier" => Some(AtelierItemKind::Media),
            "media_album" | "collection" => Some(AtelierItemKind::MediaAlbum),
            "folder" | "source_folder" => Some(AtelierItemKind::Folder),
            "source_url" | "url" => Some(AtelierItemKind::SourceUrl),
            "character" => Some(AtelierItemKind::Character),
            "character_sheet" | "sheet" | "sheet_version" => Some(AtelierItemKind::CharacterSheet),
            _ => None,
        }
    }

    /// A short human/agent-facing badge label for the kind (shown on the side-panel row + the embed chip
    /// + the canvas card header).
    pub fn badge(self) -> &'static str {
        match self {
            AtelierItemKind::Media => "Media",
            AtelierItemKind::MediaAlbum => "Album",
            AtelierItemKind::Folder => "Folder",
            AtelierItemKind::SourceUrl => "URL",
            AtelierItemKind::Character => "Character",
            AtelierItemKind::CharacterSheet => "Sheet",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AtelierRef {
    /// The atelier item id (the backend `atelier_intake_item.item_id` / character id),
    /// used as the embed atom's `refValue`.
    pub item_id: String,
    /// The CKC artifact kind, mapped to the embed atom's `refKind`.
    pub item_kind: AtelierItemKind,
    /// The display label (shown on the embed chip / canvas card; `refValue` is the stable id).
    pub label: String,
    /// The Loom block id this atelier item resolves to (MT-032 "everything is a block"), when known.
    /// `Some` => the item converts directly to a canvas `loom://` block reference; `None` => the panel
    /// has not fabricated resolution and the canvas host must resolve the item through the canonical
    /// Loom block API before placement (RISK-3 / MC-3).
    pub loom_block_id: Option<String>,
    /// The intake item's source file. The canvas host imports it when the item has no Loom block yet.
    #[serde(default)]
    pub source_path: Option<String>,
}

impl AtelierRef {
    /// Build an atelier reference. `loom_block_id` is `None` until the item is resolved to a block id.
    pub fn new(
        item_id: impl Into<String>,
        item_kind: AtelierItemKind,
        label: impl Into<String>,
    ) -> Self {
        Self {
            item_id: item_id.into(),
            item_kind,
            label: label.into(),
            loom_block_id: None,
            source_path: None,
        }
    }

    /// Carry the intake item's source file for [`Self::source_path`].
    pub fn with_source_path(mut self, source_path: impl Into<String>) -> Self {
        self.source_path = Some(source_path.into());
        self
    }

    /// Same as [`Self::new`] but with a known `loom_block_id` (a CKC item already mirrored as a Loom
    /// block — placeable on the canvas).
    pub fn with_loom_block(
        item_id: impl Into<String>,
        item_kind: AtelierItemKind,
        label: impl Into<String>,
        loom_block_id: impl Into<String>,
    ) -> Self {
        Self {
            item_id: item_id.into(),
            item_kind,
            label: label.into(),
            loom_block_id: Some(loom_block_id.into()),
            source_path: None,
        }
    }

    /// Build a versioned CKC character-sheet reference. The `item_id`/`refValue`
    /// is the portable sheet address, not a copied block of sheet text.
    pub fn character_sheet_version(
        character_internal_id: impl AsRef<str>,
        sheet_version_id: impl AsRef<str>,
        label: impl Into<String>,
    ) -> Self {
        Self::new(
            format!(
                "atelier://sheet/{}/{}",
                character_internal_id.as_ref(),
                sheet_version_id.as_ref()
            ),
            AtelierItemKind::CharacterSheet,
            label,
        )
    }

    /// Build a CKC media-album/collection reference. The `media_album`
    /// refKind is deliberately distinct from rich-editor `album` embeds.
    pub fn media_album(collection_ref: impl Into<String>, label: impl Into<String>) -> Self {
        Self::new(collection_ref, AtelierItemKind::MediaAlbum, label)
    }

    /// MT-033: the entry a canvas card stores for this item, `"{refKind}:{item_id}"`.
    pub fn stored_ref(&self) -> String {
        format!("{}:{}", self.ref_kind(), self.item_id)
    }

    /// The reference behind a card's stored entry, labelled with the card's title.
    pub fn from_stored_ref(stored: &str, label: impl Into<String>) -> Option<Self> {
        let (kind, item_id) = stored.split_once(':')?;
        Some(Self::new(item_id, AtelierItemKind::from_ref_kind(kind)?, label))
    }

    /// The item that the chip of an `hsLink` atom in a note opens, the same one a canvas card opens for it, or
    /// `None` for a link that is not an Atelier one. `[[folder:...]]` is also a note link prefix; an Atelier
    /// folder ref always carries a scheme.
    pub fn from_link(ref_kind: &str, ref_value: &str) -> Option<Self> {
        let plain_folder = ref_kind == "folder" && !ref_value.contains("://");
        if !ATELIER_EMBED_REF_KINDS.contains(&ref_kind) || plain_folder {
            return None;
        }
        let target = atelier_open_targets(&[format!("{ref_kind}:{ref_value}")]).pop()?;
        Self::from_stored_ref(&target, ref_value)
    }

    /// The `hsLink` `refKind` this reference's embed atom carries (the `item_kind` mapping).
    pub fn ref_kind(&self) -> &'static str {
        self.item_kind.ref_kind()
    }

    /// The display label, falling back to `"{refKind}:{item_id}"` when the label is blank (mirrors the
    /// `HsLinkNode` blank-label render), so a chip is never empty.
    pub fn display_label(&self) -> String {
        if self.label.trim().is_empty() {
            format!("{}:{}", self.ref_kind(), self.item_id)
        } else {
            self.label.clone()
        }
    }
}

/// The character a sheet version reference (`atelier://sheet/{character}/{version}`) belongs to.
pub fn sheet_character_ref(sheet_ref: &str) -> Option<String> {
    let (character, _version) = sheet_ref.strip_prefix("atelier://sheet/")?.split_once('/')?;
    (!character.is_empty()).then(|| format!("atelier://character/{character}"))
}

/// MT-033: what "Open in Atelier" can open for a card's stored entries. A sheet version opens its
/// character, so the link outlives a newer sheet; no target is listed twice.
pub fn atelier_open_targets(stored: &[String]) -> Vec<String> {
    let mut targets: Vec<String> = Vec::new();
    for entry in stored {
        let target = entry
            .strip_prefix("character_sheet:")
            .and_then(sheet_character_ref)
            .map(|character| format!("character:{character}"))
            .unwrap_or_else(|| entry.clone());
        if !targets.contains(&target) {
            targets.push(target);
        }
    }
    targets
}
