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
//!   `Color32` literal lives here (CONTROL-4).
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

use crate::rich_editor::wikilinks::resolver;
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

pub use handshake_rich_editor_links::outgoing::*;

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
