//! Paragraphs that show an embed instead of text.

use handshake_asset_resolver::MediaEmbedKind;
use handshake_rich_document_model::node::{BlockNode, Child, HsLinkNode, NodeKind};

/// The media link of a paragraph that holds nothing else but blank text.
pub fn block_media_embed(block: &BlockNode) -> Option<&HsLinkNode> {
    if !matches!(block.kind, NodeKind::Paragraph) {
        return None;
    }
    let mut embed: Option<&HsLinkNode> = None;
    for child in &block.children {
        match child {
            // Whitespace-only text leaves are ignored (an embed block may carry trailing
            // whitespace); any non-whitespace text means this is a mixed paragraph -> not an
            // embed block.
            Child::Text(t) => {
                if !t.text.to_string().trim().is_empty() {
                    return None;
                }
            }
            Child::HsLink(link) => {
                // A non-media wikilink chip -> normal inline path (not an embed block).
                MediaEmbedKind::from_ref_kind(&link.ref_kind)?;
                if embed.is_some() {
                    return None; // more than one embed in the block -> not a standalone embed.
                }
                embed = Some(link);
            }
            // A transclusion atom in the block means it is NOT a media embed; the renderer routes
            // a standalone transclusion via the separate transclusion dispatch (block_transclusion).
            Child::Transclusion(_) => return None,
            Child::Block(_) => return None,
        }
    }
    embed
}

/// The embedded note of a paragraph that holds nothing else but blank text.
pub fn block_transclusion(
    block: &BlockNode,
) -> Option<&handshake_rich_document_model::node::TransclusionNode> {
    if !matches!(block.kind, NodeKind::Paragraph) {
        return None;
    }
    let mut found: Option<&handshake_rich_document_model::node::TransclusionNode> = None;
    for child in &block.children {
        match child {
            Child::Text(t) => {
                if !t.text.to_string().trim().is_empty() {
                    return None; // mixed paragraph -> inline path, not a standalone transclusion.
                }
            }
            Child::Transclusion(t) => {
                if found.is_some() {
                    return None; // more than one -> not a standalone transclusion block.
                }
                found = Some(t);
            }
            // A wikilink/media atom alongside a transclusion -> not a standalone transclusion block.
            Child::HsLink(_) => return None,
            Child::Block(_) => return None,
        }
    }
    found
}

/// An embed has no text a caret can stand in.
pub fn takes_caret(block: &BlockNode) -> bool {
    block_media_embed(block).is_none() && block_transclusion(block).is_none()
}
