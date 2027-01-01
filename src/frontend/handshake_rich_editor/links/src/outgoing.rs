//! The links that go out of a document.

use crate::resolver::{self, ResolverIndex, WikilinkResolution};
use handshake_wikilink_semantics::parser::legacy_native::{self, WikilinkKind};

/// The kind of outgoing link an entry represents. A `[[target]]` wikilink (`hsLink` atom) is
/// [`LinkKind::Wikilink`]; a `![[target]]` transclusion (`loomTransclusion` atom) is
/// [`LinkKind::Transclusion`]. The kind drives the small glyph an entry shows (link vs embed) and is
/// part of the de-duplication key, so a wikilink and a transclusion to the same target are TWO
/// distinct outgoing links (Obsidian shows them separately).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LinkKind {
    /// A `[[target]]` / `[[target|alias]]` wikilink (the `hsLink` inline atom).
    Wikilink,
    /// A `![[target]]` transclusion / embed (the `loomTransclusion` inline atom).
    Transclusion,
}

impl LinkKind {
    /// The small leading glyph the entry row shows: a link glyph for a wikilink, an embed glyph for a
    /// transclusion. Lets a reader (and a screenshot reviewer) tell the two kinds apart at a glance.
    pub fn glyph(self) -> &'static str {
        match self {
            LinkKind::Wikilink => "🔗",
            LinkKind::Transclusion => "📄",
        }
    }
}

/// One outgoing link extracted from the active document's `content_json`. `raw` is the original token
/// text (`prefix:value` / `prefix:value|alias`) for diagnostics; `target_value` is the resolved-against
/// target; `alias` is the explicit `|alias` display label when present; `kind` discriminates wikilink
/// vs transclusion; `resolved_target_id` is `Some(id)` once the link resolved to a live document/block,
/// else `None` (dangling).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutgoingLink {
    /// The raw token text (e.g. `"note:My Note"` or `"My Note|alias"`), for diagnostics / titles.
    pub raw: String,
    /// The target value the resolver looks up (e.g. `"My Note"`, `"WP-KERNEL-012"`), trimmed.
    pub target_value: String,
    /// The explicit `|alias` display label, if the token carried one.
    pub alias: Option<String>,
    /// Wikilink (`[[ ]]`) vs Transclusion (`![[ ]]`).
    pub kind: LinkKind,
    /// The resolved live document/block id (navigation target), or `None` if dangling.
    pub resolved_target_id: Option<String>,
}

impl OutgoingLink {
    /// The text the entry row displays: the explicit alias when present, else the target value. Matches
    /// the backlinks/unlinked panes' label rule for triad visual consistency.
    pub fn display_text(&self) -> &str {
        self.alias.as_deref().unwrap_or(&self.target_value)
    }

    /// The de-duplication key: `(kind, normalized target_value)`. Shared with the resolver's lookup key
    /// ([`resolver::normalize_target`]) so a link is bucketed against exactly the key the resolver
    /// resolves it by (RISK-003/MC-003). A wikilink and a transclusion to the same target are distinct
    /// (the kind is part of the key), matching Obsidian.
    fn dedup_key(&self) -> (LinkKind, String) {
        (self.kind, resolver::normalize_target(&self.target_value))
    }
}

/// Extract every outgoing link from a document's Tiptap `content_json` tree — a PURE, side-effect-free
/// function (no I/O, no async) so it is trivially unit-testable (AC-001). Walks the DocModel JSON
/// looking for the EXISTING inline atoms the rich editor stores:
///
/// - `{type:"hsLink", attrs:{refKind, refValue, label, resolved}}` -> a [`LinkKind::Wikilink`]. The
///   `refValue`/`label` are classified through the MT-015 parser ([`legacy_native::classify_wikilink`]) — NO
///   local regex/parser is defined here (AC-003). The `refKind`+`refValue` reconstruct the
///   `prefix:value` token the parser classifies, so the alias/label/target semantics are byte-for-byte
///   the same the backlinks pane uses (no triad parse drift).
/// - `{type:"loomTransclusion", attrs:{refValue}}` -> a [`LinkKind::Transclusion`].
///
/// De-duplicates identical `(kind, normalized target_value)` pairs, keeping the FIRST occurrence (and
/// its alias) — Obsidian shows each distinct outgoing target once. `resolved_target_id` is left `None`
/// here; resolution is a SEPARATE step ([`bucket_links`]) that needs the backend.
pub fn extract_outgoing_links(content_json: &serde_json::Value) -> Vec<OutgoingLink> {
    let mut out: Vec<OutgoingLink> = Vec::new();
    let mut seen: std::collections::HashSet<(LinkKind, String)> = std::collections::HashSet::new();
    walk_node(content_json, &mut out, &mut seen);
    out
}

/// Recursively walk a `content_json` node, pushing each `hsLink`/`loomTransclusion` atom (deduped) as
/// an [`OutgoingLink`]. Document order is preserved (children visited in order); the dedup set keeps the
/// first occurrence of each `(kind, normalized target)` pair.
fn walk_node(
    node: &serde_json::Value,
    out: &mut Vec<OutgoingLink>,
    seen: &mut std::collections::HashSet<(LinkKind, String)>,
) {
    if let Some(link) = node_to_outgoing_link(node) {
        let key = link.dedup_key();
        if seen.insert(key) {
            out.push(link);
        }
    }
    // Recurse into the `content` array (the Tiptap children key). A node may be BOTH a link atom and
    // a container in theory; in the real schema atoms are leaves, but recursing unconditionally is
    // harmless (an atom carries no `content`) and keeps the walk total.
    if let Some(children) = node.get("content").and_then(serde_json::Value::as_array) {
        for child in children {
            walk_node(child, out, seen);
        }
    }
}

/// Map a single `content_json` node to an [`OutgoingLink`] if it is an `hsLink` or `loomTransclusion`
/// atom, else `None`. The wikilink path reconstructs the `prefix:value`/`prefix:value|alias` token from
/// the atom attrs and runs it through the MT-015 [`legacy_native::classify_wikilink`] so the kind/alias/target
/// semantics match the rest of the triad exactly (AC-003).
fn node_to_outgoing_link(node: &serde_json::Value) -> Option<OutgoingLink> {
    let ty = node.get("type").and_then(serde_json::Value::as_str)?;
    let attrs = node.get("attrs");
    match ty {
        "hsLink" => {
            let ref_value = attrs
                .and_then(|a| a.get("refValue"))
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|v| !v.is_empty())?;
            let ref_kind = attrs
                .and_then(|a| a.get("refKind"))
                .and_then(serde_json::Value::as_str)
                .unwrap_or("unknown");
            // An explicit, non-empty `label` that DIFFERS from the bare ref value is an alias the user
            // typed (`[[target|alias]]`); a label equal to the value (the parser's default) is NOT an
            // alias. We classify through the MT-015 parser to stay byte-identical with the rest of the
            // triad rather than re-deriving alias rules locally.
            let label = attrs
                .and_then(|a| a.get("label"))
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|l| !l.is_empty());
            let parsed = legacy_native::classify_wikilink(ref_kind, ref_value, label);
            // `target_value` is the parser's trimmed ref value; the explicit alias is the label only
            // when it is NOT the parser's default (the bare value / `prefix:value`).
            let alias = match &parsed.kind {
                WikilinkKind::Known(_) if parsed.label != parsed.ref_value => {
                    Some(parsed.label.clone())
                }
                WikilinkKind::Unknown(_)
                    if parsed.label != format!("{}:{}", parsed.raw_prefix, parsed.ref_value) =>
                {
                    Some(parsed.label.clone())
                }
                _ => None,
            };
            Some(OutgoingLink {
                raw: format!("{ref_kind}:{ref_value}"),
                target_value: parsed.ref_value,
                alias,
                kind: LinkKind::Wikilink,
                resolved_target_id: None,
            })
        }
        "loomTransclusion" => {
            let ref_value = attrs
                .and_then(|a| a.get("refValue"))
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|v| !v.is_empty())?;
            Some(OutgoingLink {
                raw: ref_value.to_owned(),
                target_value: ref_value.to_owned(),
                alias: None,
                kind: LinkKind::Transclusion,
                resolved_target_id: None,
            })
        }
        _ => None,
    }
}

/// Resolve + bucket extracted links into `(resolved, unresolved)` using the MT-057 resolution engine —
/// a PURE function over the pure extraction output and the [`ResolverIndex`] the host builds from the
/// backend (`GET /loom/blocks/{id}` lookups). Each link is resolved with
/// [`resolver::resolve_wikilink`]: a [`WikilinkResolution::Resolved`] stamps `resolved_target_id` and
/// goes to the resolved bucket; a [`WikilinkResolution::Unresolved`] leaves it `None` and goes to the
/// unresolved (dangling) bucket. Because resolution uses the resolver's own normalization, a link can
/// never be bucketed against a different key than the resolver used (RISK-003/MC-003).
pub fn bucket_links(
    links: Vec<OutgoingLink>,
    index: &ResolverIndex,
) -> (Vec<OutgoingLink>, Vec<OutgoingLink>) {
    let mut resolved = Vec::new();
    let mut unresolved = Vec::new();
    for mut link in links {
        match resolver::resolve_wikilink(index, &link.target_value) {
            WikilinkResolution::Resolved { document_id, .. } => {
                link.resolved_target_id = Some(document_id);
                resolved.push(link);
            }
            WikilinkResolution::Ambiguous { .. } | WikilinkResolution::Unresolved { .. } => {
                link.resolved_target_id = None;
                unresolved.push(link);
            }
        }
    }
    (resolved, unresolved)
}

/// The navigation target an outgoing-link click hands to the shell navigation seam (the MT-030
/// navigation bus, reached over the WP-011 `command_registry` + `event_bus`). This is a small value
/// type carried by the `on_open: FnMut(NavTarget)` callback so [`OutgoingLinksPanel`] stays decoupled
/// from the concrete bus type — the host wires the closure to the real bus at E11 (RISK-008/MC-008,
/// AC-007). No new navigation CHANNEL is created here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NavTarget {
    /// Open a resolved live block/document by its id (a resolved entry click).
    Block {
        /// The resolved target id (`OutgoingLink::resolved_target_id`).
        id: String,
    },
    /// A dangling/unresolved target the bus decides a fallback for (e.g. a future create-note flow). An
    /// unresolved entry click still fires this (the link is NEVER silently dropped — RISK-005/MC-005).
    Unresolved {
        /// The (trimmed) target value the unresolved link pointed at.
        value: String,
    },
}

impl NavTarget {
    /// Build a [`NavTarget::Block`] for a resolved entry click.
    pub fn block(id: impl Into<String>) -> Self {
        NavTarget::Block { id: id.into() }
    }

    /// Build a [`NavTarget::Unresolved`] for a dangling entry click.
    pub fn unresolved(value: impl Into<String>) -> Self {
        NavTarget::Unresolved {
            value: value.into(),
        }
    }
}
