//! Links and tags of the open note, and notes made from it.

use handshake_rich_document_model::node::{BlockNode, Child};

use crate::EditorSession;

impl<V> EditorSession<V> {
    /// Update every mounted code-link atom for one canonical symbol identity. This is used by the
    /// note->code resolver so a real backend 404 immediately greys the persisted chip instead of only
    /// writing a shell status string. Returns the number of matching atoms changed.
    pub fn set_code_ref_resolved(&mut self, symbol_entity_id: &str, resolved: bool) -> usize {
        fn visit(node: &mut BlockNode, symbol_entity_id: &str, resolved: bool) -> usize {
            let mut changed = 0;
            for child in &mut node.children {
                match child {
                    Child::Block(block) => changed += visit(block, symbol_entity_id, resolved),
                    Child::HsLink(link)
                        if link.ref_kind == "code" && link.ref_value == symbol_entity_id =>
                    {
                        if link.resolved != resolved {
                            link.resolved = resolved;
                            changed += 1;
                        }
                    }
                    Child::Text(_) | Child::HsLink(_) | Child::Transclusion(_) => {}
                }
            }
            changed
        }

        self.edit_document(|doc, _| Ok::<_, std::convert::Infallible>(visit(doc, symbol_entity_id, resolved)))
            .map(|commit| commit.output).unwrap_or_default()
    }

    /// WP-KERNEL-012 MT-058: install the cached MT-023 tag list (display names) the inline-tag `#`
    /// autocomplete menu sources its existing-tag rows from (`GET /loom/tags` — the VERIFIED route the
    /// shell fetches via [`crate::backend_client::LoomTagClient`]). The shell calls this when the editor
    /// mounts / when the menu opens; a free-typed NEW tag is always committable regardless (AC-006), so
    /// an empty list never blocks tag authoring.
    pub fn set_tag_list(&mut self, tags: Vec<String>) {
        self.tag_list = tags;
    }

    /// WP-KERNEL-012 MT-058: collect every distinct inline-tag display name in document order from the
    /// committed `Child::HsLink(ref_kind="tag")` atoms in the document tree. This is the INLINE half of
    /// the convergence union (RISK-004 / MC-004) — the caller unions it with the MT-017 property-panel
    /// tag set via [`handshake_rich_editor_links::tag_menu::build_tag_edge_payload`] at document COMMIT/SAVE
    /// (never per keystroke). Each name is the original-case display (recovered from the chip label), so
    /// the convergence builder normalizes them to dedupe.
    pub fn collect_inline_tags(&self) -> Vec<String> {
        fn walk(block: &BlockNode, out: &mut Vec<String>) {
            for child in &block.children {
                match child {
                    Child::HsLink(link) if handshake_rich_editor_links::tag_menu::is_tag_link(link) => {
                        if let Some(tag) = handshake_rich_editor_links::tag_menu::tag_from_link(link) {
                            out.push(tag.name);
                        }
                    }
                    Child::Block(b) => walk(b, out),
                    _ => {}
                }
            }
        }
        let mut out = Vec::new();
        walk(&self.document_snapshot().expect("live rich document"), &mut out);
        out
    }

    /// WP-KERNEL-012 MT-058: build the deduped convergence tag-edge payload for a document COMMIT/SAVE —
    /// the union of this document's inline tags ([`Self::collect_inline_tags`]) with the MT-017
    /// property-panel tag set, deduped by normalized identity (one tag, one hub — RISK-004 / MC-004 /
    /// AC-005). This is the payload the shell persists via `POST /loom/edges` (one edge per distinct
    /// canonical tag) on save; the LIVE POST is gated on a managed SurrealDB store + per-canonical tag_hub
    /// resolution (NEEDS_MANAGED_RESOURCE_PROOF), but the deduped builder output is provable standalone.
    /// The property tags are read from the live `tags`
    /// when present (MT-017's local-only list — see TB-058-NORMALIZE on its persistence gap).
    pub fn build_tag_edge_payload_for_save(
        &self,
    ) -> handshake_rich_editor_links::tag_menu::TagEdgePayload {
        let document = self.document_snapshot().expect("live rich document");
        let references = handshake_rich_editor_links::tag_menu::collect_tag_references(&document);
        self.tag_edge_payload_for_references(&references)
    }

    pub fn tag_edge_payload_for_references(
        &self,
        references: &[handshake_rich_document_model::node::HsLinkNode],
    ) -> handshake_rich_editor_links::tag_menu::TagEdgePayload {
        let property = self.properties.as_ref().map(|p| p.tags.clone()).unwrap_or_default();
        handshake_rich_editor_links::tag_menu::build_tag_reference_edge_payload(references, property)
    }

    /// Drain the one-shot navigation produced by a successful mounted create-note action.
    pub fn take_created_document_navigation(&mut self) -> Option<(String, String, bool)> {
        self.pending_created_document_navigation.take()
    }

    /// Drain one backend create-note outcome at shell ownership, fold it into the resolver/document,
    /// and stage exactly one navigation or typed failure for the host. This must be called independent
    /// of rich-pane visibility; rendering is not async-delivery authority.
    pub fn drain_create_note_outcome_for_host(&mut self) -> bool {
        let Some(completion) = self.wikilinks.drain_create_for_host() else {
            return false;
        };
        let rewrite_origin_mark = self
            .wikilinks
            .create_completion_matches_current(&completion);
        self.apply_create_note_outcome(completion.outcome, rewrite_origin_mark);
        true
    }

    /// Drain the one-shot shell status produced by a failed create-note action.
    pub fn take_create_note_failure(&mut self) -> Option<String> {
        self.pending_create_note_failure.take()
    }

    pub fn apply_create_note_outcome(
        &mut self,
        outcome: handshake_rich_editor_links::runtime::CreateNoteOutcome,
        rewrite_origin_mark: bool,
    ) {
        use handshake_rich_editor_links::runtime::CreateNoteOutcome;
        match outcome {
            CreateNoteOutcome::Created {
                normalized_title,
                display_title,
                document_id,
                created,
            } => {
                self.wikilink_create_error = None;
                self.pending_create_note_failure = None;
                self.last_slash_created_document =
                    Some((document_id.clone(), display_title.clone(), created));
                self.pending_created_document_navigation =
                    Some((document_id.clone(), display_title.clone(), created));
                if rewrite_origin_mark {
                    let _ = self.edit_document(|doc, _| Ok::<_, std::convert::Infallible>(handshake_rich_editor_links::confirm::rewrite_mark_to_resolved(
                        doc,
                        &normalized_title,
                        &document_id,
                        &display_title,
                    )));
                }
            }
            CreateNoteOutcome::Failed {
                normalized_title,
                reason,
            } => {
                let message = format!("Could not create note '{normalized_title}': {reason}");
                self.wikilink_create_error = Some(message.clone());
                self.pending_create_note_failure = Some(message);
            }
        }
    }
}
