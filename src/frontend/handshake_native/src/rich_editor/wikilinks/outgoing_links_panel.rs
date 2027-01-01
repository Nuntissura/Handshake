//! The Outgoing Links pane (WP-KERNEL-012 MT-062) — the third leg of the Obsidian "links triad" for
//! the native knowledge surface: backlinks (MT-015 — links INTO this doc) + unlinked mentions
//! (MT-024 — text mentions not yet linked) + outgoing links (THIS MT — links OUT of this doc).
//!
//! The pane lists every link emanating FROM the active document — both wikilinks
//! (`hsLink` atoms: `[[target]]` / `[[target|alias]]`) and transclusions (`loomTransclusion` atoms:
//! `![[target]]` embeds) — extracted from the document's Tiptap `content_json` DocModel tree. Entries
//! are split into two buckets, **Resolved** and **Unresolved** (dangling), and every entry is
//! clickable: clicking routes the target through the shell navigation seam (the MT-030 navigation bus
//! reused over the WP-011 command/event bus) via the `on_open: FnMut(NavTarget)` callback.
//!
//! ## What is REUSED (no fork — RISK-001/MC-001, RISK-008/MC-008, RISK-007/MC-007)
//!
//! - The MT-015 wikilink parser ([`crate::rich_editor::wikilinks::parser`]): [`extract_outgoing_links`]
//!   classifies each extracted `hsLink` atom via [`parser::classify_wikilink`] — it defines NO local
//!   regex / parser (AC-003 grep-gate). Parse drift between the backlinks pane and this pane would
//!   silently break the triad, so both go through the one parser.
//! - The MT-057 resolution engine ([`crate::rich_editor::wikilinks::resolver`]): [`bucket_links`]
//!   resolves each link with [`resolver::resolve_wikilink`] and keys de-duplication on
//!   [`resolver::normalize_target`] — the SAME normalization key the resolver looks targets up by, so a
//!   link can never be bucketed against a different key than the resolver used (RISK-003/MC-003).
//! - The WP-011 AccessKit live-emission pattern (`accesskit_node_builder` + `set_author_id`, exactly as
//!   `backlinks_panel.rs` does it): every entry + section container carries a stable, de-duplicated
//!   `author_id` so swarm agents can address rows deterministically (RISK-004/MC-004).
//! - The WP-011 theme tokens ([`crate::theme::HsPalette`]): every color is a semantic token; NO
//!   `Color32` literal lives here (CONTROL-4, grep-enforced by `tests/test_theme.rs`).
//! - The backend is touched READ-ONLY through the two already-bound GETs
//!   (`GET /knowledge/documents/{id}` for `content_json`, `GET /loom/blocks/{id}` to resolve targets);
//!   this MT adds NO endpoint and NO SQLite (RISK-007/MC-007). Resolution runs OFF the egui render
//!   path: the host fills [`OutgoingLinksPanel::resolved`]/[`OutgoingLinksPanel::unresolved`] from the
//!   backend client (set `loading=true` while in flight); [`OutgoingLinksPanel::show`] renders the
//!   CACHED struct ONLY and never performs I/O (RISK-002/MC-002).
//!
//! ## What this MT proves NOW vs at E11
//!
//! The pure extraction + bucketing, the widget (`show`), the AccessKit ids, and the `on_open` seam are
//! all provable at the widget level by this MT. The live pane DOCK (`loom.outgoing_links` registered in
//! [`crate::pane_registry`]) and the host wiring of the `on_open` closure to the REAL navigation bus
//! land with the other panes at E11 (MT-069 host-mount) — exactly like the MT-015 backlinks pane.

use egui::accesskit;

use crate::rich_editor::wikilinks::parser::{self, WikilinkKind};
use crate::rich_editor::wikilinks::resolver::{self, ResolverIndex, WikilinkResolution};
use crate::theme::HsPalette;

/// The AccessKit author_id for the outgoing-links pane container.
pub const PANEL_AUTHOR_ID: &str = "outgoing.panel";

/// The AccessKit author_id for the Resolved section container.
pub const RESOLVED_SECTION_AUTHOR_ID: &str = "outgoing.section.resolved";

/// The AccessKit author_id for the Unresolved section container.
pub const UNRESOLVED_SECTION_AUTHOR_ID: &str = "outgoing.section.unresolved";

/// The exact text shown when the document has no outgoing links (RISK-006/MC-006). A literal the
/// kittest asserts; NO spinner, NO panic on this path.
pub const EMPTY_TEXT: &str = "No outgoing links";

/// The AccessKit author_id for one RESOLVED entry (`outgoing.resolved.{resolved_target_id}`), per the
/// MT contract. Keyed on the resolved target id so two links to the SAME document share one stable,
/// de-duplicated id (RISK-004/MC-004).
pub fn resolved_author_id(resolved_target_id: &str) -> String {
    format!("outgoing.resolved.{resolved_target_id}")
}

/// The AccessKit author_id for one UNRESOLVED entry (`outgoing.unresolved.{target_value}`), per the
/// MT contract. Keyed on the NORMALIZED target value (the resolver's key) so `[[Foo]]` and `[[ foo ]]`
/// — the same logical dangling target — share one id and never produce a duplicate author_id
/// (RISK-004/MC-004).
pub fn unresolved_author_id(target_value: &str) -> String {
    format!(
        "outgoing.unresolved.{}",
        resolver::normalize_target(target_value)
    )
}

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
///   `refValue`/`label` are classified through the MT-015 parser ([`parser::classify_wikilink`]) — NO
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
/// the atom attrs and runs it through the MT-015 [`parser::classify_wikilink`] so the kind/alias/target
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
            let parsed = parser::classify_wikilink(ref_kind, ref_value, label);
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

/// The Outgoing Links pane widget for the currently active rich document / loom block.
///
/// State is filled OFF the render path by the host: `active_document_id`/`active_block_id` identify the
/// document; `resolved`/`unresolved` are the bucketed [`OutgoingLink`]s the host computed from
/// [`extract_outgoing_links`] + [`bucket_links`] after its backend lookups; `loading` is `true` while a
/// fetch is in flight; `error` carries a typed fetch error. [`Self::show`] renders this CACHED state
/// ONLY and performs NO I/O (RISK-002/MC-002).
#[derive(Debug, Clone, Default)]
pub struct OutgoingLinksPanel {
    /// The active document id (the source of outgoing links), if any.
    pub active_document_id: Option<String>,
    /// The active loom block id, if the surface is a block rather than a document.
    pub active_block_id: Option<String>,
    /// The resolved outgoing links (each has `resolved_target_id = Some(..)`).
    pub resolved: Vec<OutgoingLink>,
    /// The unresolved (dangling) outgoing links (each has `resolved_target_id = None`).
    pub unresolved: Vec<OutgoingLink>,
    /// True while the host is fetching/resolving off the render path.
    pub loading: bool,
    /// A typed fetch/resolution error to surface inline, if any.
    pub error: Option<String>,
}

impl OutgoingLinksPanel {
    /// Build an empty pane.
    pub fn new() -> Self {
        Self::default()
    }

    /// Total outgoing-link count across both buckets.
    pub fn total(&self) -> usize {
        self.resolved.len() + self.unresolved.len()
    }

    /// Render the pane into `ui`. `on_open` is the navigation seam the shell wires to the MT-030 nav
    /// bus: a resolved entry click fires `on_open(NavTarget::block(id))`; an unresolved entry click
    /// fires `on_open(NavTarget::unresolved(value))` (the link is never dropped — RISK-005/MC-005).
    ///
    /// Renders the CACHED struct state ONLY — NO network/disk I/O happens here (RISK-002/MC-002). If
    /// `loading`, shows a spinner; if `error`, shows the error text; if BOTH buckets are empty (and not
    /// loading / no error), shows the literal [`EMPTY_TEXT`] with NO spinner and NO panic
    /// (RISK-006/MC-006).
    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        palette: &HsPalette,
        on_open: &mut dyn FnMut(NavTarget),
    ) {
        let header = format!("Outgoing Links ({})", self.total());
        let header_response = ui.label(egui::RichText::new(header).strong().color(palette.text));
        emit_node_author(
            ui.ctx(),
            header_response.id,
            accesskit::Role::List,
            PANEL_AUTHOR_ID,
        );

        if self.loading {
            ui.horizontal(|ui| {
                ui.add(egui::Spinner::new());
                ui.colored_label(palette.text_subtle, "Resolving outgoing links…");
            });
            return;
        }

        if let Some(err) = &self.error {
            ui.colored_label(palette.error_text, format!("Outgoing links failed: {err}"));
            return;
        }

        if self.resolved.is_empty() && self.unresolved.is_empty() {
            // Empty document path: the exact literal, no spinner, no panic (RISK-006/MC-006).
            ui.colored_label(palette.text_subtle, EMPTY_TEXT);
            return;
        }

        // ── Resolved section ─────────────────────────────────────────────────────────────────────
        let resolved_header = format!("Resolved ({})", self.resolved.len());
        let resolved_resp = egui::CollapsingHeader::new(resolved_header)
            .id_salt("outgoing-links-resolved")
            .default_open(true)
            .show(ui, |ui| {
                for link in &self.resolved {
                    // A resolved entry always has Some(id) here (bucket_links guarantees it); fall back
                    // to the target value defensively so a malformed cache can never panic.
                    let id = link
                        .resolved_target_id
                        .clone()
                        .unwrap_or_else(|| link.target_value.clone());
                    let row_text = format!("{} {}", link.kind.glyph(), link.display_text());
                    let row = ui.add(
                        egui::Label::new(egui::RichText::new(row_text).color(palette.accent))
                            .sense(egui::Sense::click()),
                    );
                    emit_node_author(
                        ui.ctx(),
                        row.id,
                        accesskit::Role::Link,
                        &resolved_author_id(&id),
                    );
                    if row.clicked() {
                        on_open(NavTarget::block(id));
                    }
                }
            });
        emit_node_author(
            ui.ctx(),
            resolved_resp.header_response.id,
            accesskit::Role::Group,
            RESOLVED_SECTION_AUTHOR_ID,
        );

        // ── Unresolved (dangling) section ────────────────────────────────────────────────────────
        let unresolved_header = format!("Unresolved ({})", self.unresolved.len());
        let unresolved_resp = egui::CollapsingHeader::new(unresolved_header)
            .id_salt("outgoing-links-unresolved")
            .default_open(true)
            .show(ui, |ui| {
                for link in &self.unresolved {
                    // Dangling entries render DIMMED (text_subtle) but remain present + addressable +
                    // clickable (never dropped). A click still fires on_open so the bus can decide a
                    // fallback (RISK-005/MC-005).
                    let row_text = format!("{} {}", link.kind.glyph(), link.display_text());
                    let row = ui.add(
                        egui::Label::new(egui::RichText::new(row_text).color(palette.text_subtle))
                            .sense(egui::Sense::click()),
                    );
                    emit_node_author(
                        ui.ctx(),
                        row.id,
                        accesskit::Role::Link,
                        &unresolved_author_id(&link.target_value),
                    );
                    if row.clicked() {
                        on_open(NavTarget::unresolved(link.target_value.clone()));
                    }
                }
            });
        emit_node_author(
            ui.ctx(),
            unresolved_resp.header_response.id,
            accesskit::Role::Group,
            UNRESOLVED_SECTION_AUTHOR_ID,
        );
    }
}

/// Emit a stable AccessKit author_id (+ role) onto an already-rendered node — the SAME helper shape the
/// backlinks pane (`backlinks_panel.rs`) and transclusion dispatch use, so the live-emission path is
/// shared, not forked. A Button keeps egui's own role; any other role is set explicitly.
fn emit_node_author(ctx: &egui::Context, id: egui::Id, role: accesskit::Role, author_id: &str) {
    let role_for_closure = role;
    let author = author_id.to_owned();
    ctx.accesskit_node_builder(id, move |node| {
        if !matches!(role_for_closure, accesskit::Role::Button) {
            node.set_role(role_for_closure);
        }
        node.set_author_id(crate::rich_editor::scoped_author_id(author));
    });
}
