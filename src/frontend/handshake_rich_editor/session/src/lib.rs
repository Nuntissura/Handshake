//! One open note: the document, caret, menus, drafts and saving, and every change a user can make to it.
//! The host draws it, reads the keyboard and pointer, and answers where text stands on the page.

mod caret;
mod commands;
mod completion;
mod find;
mod input;
mod insert;
mod links;
mod menus;
mod saving;
mod stage_embed;
mod undo;

use handshake_rich_document_model::history::UndoManager;
use handshake_rich_document_model::node::{BlockNode, Child, HsLinkNode};
use handshake_rich_document_model::position::DocPosition;
use handshake_rich_document_model::selection::Selection;
use handshake_rich_editor_composition::PreeditState;
use handshake_rich_editor_document_state::{DocumentEditOwner, EditorSaveContext};
use handshake_rich_editor_drafts::DraftManager;
use handshake_rich_editor_find_replace::FindReplaceState;
use handshake_rich_editor_links::autocomplete::AutocompleteState;
use handshake_rich_editor_links::events::EditorEvent;
use handshake_rich_editor_links::runtime::WikilinkRuntime;
use handshake_rich_editor_links::tag_menu::{TagAutocompleteState, TagEdgeIntent};
use handshake_rich_editor_properties::PropertiesState;
use handshake_rich_editor_saving::first_save::FirstSave;
use handshake_rich_editor_saving::SaveManager;
use handshake_rich_editor_slash_commands::SlashMenuState;

use caret::CaretHint;
pub use caret::{PaintedPage, Pick};
pub use completion::NotesCompletionSnapshot;
pub use input::{caret_in_list, is_command_active, refused_command_message, NoteInput};
pub use insert::{
    block_at_path, build_doc_from_swarm_text, insert_inline_child_at_selection,
    insert_inline_child_at_selection_at, set_hs_link_ref_value,
};
pub use menus::{choice_link, MenuKey};
pub use saving::{
    saved_content_contains_exact_hs_link, ConflictOutcome, DraftBannerOutcome, DraftStep, DrainedSave,
};
pub use stage_embed::StageEmbedSaveCompletion;
pub use undo::{RichUndoBatcher, RICH_UNDO_BATCH_MS};

/// The state of one open note: its document, caret, menus, and what is still to be saved. `V` is the host's
/// view of the note.
pub struct EditorSession<V> {
    /// The one owner of the document and its history.
    pub document_owner: DocumentEditOwner<V>,
    pub selection: Selection,
    /// Text an input method is still composing; it is not in the document.
    pub preedit: PreeditState,
    pub actor_id: String,
    pub wikilinks: WikilinkRuntime,
    pub wikilink_autocomplete: Option<AutocompleteState>,
    pub tag_autocomplete: Option<TagAutocompleteState>,
    /// The tags of the workspace, offered by the tag menu.
    pub tag_list: Vec<String>,
    pub slash_menu: Option<SlashMenuState>,
    /// A button opened the slash menu, so there is no "/" in the text.
    pub slash_menu_opened_explicitly: bool,
    /// What the user asked the host to open or do.
    pub pending_events: Vec<EditorEvent>,
    pub properties: Option<PropertiesState>,
    pub find_replace: Option<FindReplaceState>,
    pub save: Option<SaveManager>,
    pub draft: Option<DraftManager>,
    pub draft_reopen_context: Option<EditorSaveContext>,
    /// A save was asked for before there was anything to save with.
    pub deferred_shared_save_request: bool,
    pub first_save: FirstSave,
    pub undo_batcher: RichUndoBatcher,
    /// The document as it was when the running undo step began.
    pub undo_batch_before: Option<serde_json::Value>,
    /// Edits made outside the typed input, still to be recorded as undo steps.
    pub pending_bus_undo: Vec<(serde_json::Value, serde_json::Value)>,
    pub pending_undo_stands_alone: bool,
    pub pending_tag_edge_intent: Option<TagEdgeIntent>,
    pub(crate) caret_hint: Option<CaretHint>,
    /// The caret moved and has to be scrolled into sight.
    pub reveal_caret: bool,
    pub pointer_selecting: bool,
    /// The text wants the keyboard in the next frame.
    pub editor_focus_pending: bool,
    pub(crate) menus_seen_revision: Option<u64>,
    pub(crate) menus_may_open: bool,
    /// How often the whole document was written out for input.
    pub doc_snapshot_count: u64,
    /// Id, title and whether it is new, of the note made last from this one.
    pub last_slash_created_document: Option<(String, String, bool)>,
    pub pending_created_document_navigation: Option<(String, String, bool)>,
    pub pending_create_note_failure: Option<String>,
    pub wikilink_create_error: Option<String>,
    /// The last refusal, shown to the user.
    pub interop_error: Option<String>,
    /// The completion list of the writing assistant is open.
    pub handpick_inline_open: bool,
    /// The template list of the writing assistant is open.
    pub handpick_template_open: bool,
    /// A capture from Stage in this note that no save has confirmed yet.
    pub pending_stage_embed_save: Option<HsLinkNode>,
    pub pending_stage_embed_completion: Option<StageEmbedSaveCompletion>,
}

impl<V> EditorSession<V> {
    pub fn new(document: BlockNode, wikilinks: WikilinkRuntime) -> Self {
        Self {
            document_owner: DocumentEditOwner::new(document),
            selection: Selection::caret(DocPosition::new(vec![0, 0], 0)),
            preedit: PreeditState::default(),
            actor_id: "operator".to_owned(),
            wikilinks,
            wikilink_autocomplete: None,
            tag_autocomplete: None,
            tag_list: Vec::new(),
            slash_menu: None,
            slash_menu_opened_explicitly: false,
            pending_events: Vec::new(),
            properties: None,
            find_replace: None,
            save: None,
            draft: None,
            draft_reopen_context: None,
            deferred_shared_save_request: false,
            first_save: FirstSave::default(),
            undo_batcher: RichUndoBatcher::new(),
            undo_batch_before: None,
            pending_bus_undo: Vec::new(),
            pending_undo_stands_alone: false,
            pending_tag_edge_intent: None,
            caret_hint: None,
            reveal_caret: false,
            pointer_selecting: false,
            editor_focus_pending: false,
            menus_seen_revision: None,
            menus_may_open: true,
            doc_snapshot_count: 0,
            last_slash_created_document: None,
            pending_created_document_navigation: None,
            pending_create_note_failure: None,
            wikilink_create_error: None,
            interop_error: None,
            handpick_inline_open: false,
            handpick_template_open: false,
            pending_stage_embed_save: None,
            pending_stage_embed_completion: None,
        }
    }

    /// Shows another document in this view and forgets everything that belonged to the previous one.
    pub fn open_document_owner(&mut self, document: BlockNode) {
        self.document_owner.invalidate();
        self.document_owner =
            DocumentEditOwner::new(handshake_rich_editor_document_state::editable_document(document));
        self.selection = Selection::caret(DocPosition::new(vec![0, 0], 0));
        self.preedit = PreeditState::default();
        self.save = None;
        self.draft = None;
        self.find_replace = None;
        self.pending_events.clear();
        self.pending_bus_undo.clear();
        self.pending_undo_stands_alone = false;
        self.undo_batcher.reset();
        self.undo_batch_before = None;
        self.wikilinks.invalidate_context();
        self.wikilink_autocomplete = None;
        self.tag_autocomplete = None;
        self.pending_tag_edge_intent = None;
        self.deferred_shared_save_request = false;
        self.first_save = FirstSave::default();
        self.pending_stage_embed_save = None;
        self.pending_stage_embed_completion = None;
    }

    pub fn document_owner(&self) -> handshake_rich_editor_document_state::DocumentEditOwner<V> {
        self.document_owner.clone()
    }

    pub fn document_snapshot(&self) -> Result<BlockNode, handshake_rich_editor_document_state::DocumentOwnerError> {
        self.document_owner.document_snapshot()
    }

    pub fn history_snapshot(&self) -> Result<UndoManager, handshake_rich_editor_document_state::DocumentOwnerError> {
        self.document_owner.history_snapshot()
    }

    pub fn with_document<R>(&self, read: impl FnOnce(&BlockNode) -> R) -> Result<R, handshake_rich_editor_document_state::DocumentOwnerError> {
        self.document_owner.with_document(read)
    }

    pub fn attach_document_owner(&mut self, owner: handshake_rich_editor_document_state::DocumentEditOwner<V>) -> Result<(), handshake_rich_editor_document_state::DocumentOwnerError> {
        owner.current_context()?;
        if let Some(existing) = self.document_owner.document_identity() {
            if owner.document_identity().as_ref() != Some(&existing) {
                return Err(handshake_rich_editor_document_state::DocumentOwnerError::WrongDocument);
            }
        }
        self.document_owner = owner;
        Ok(())
    }

    pub fn edit_document<R, E>(
        &mut self,
        mutate: impl FnOnce(&mut BlockNode, &mut UndoManager) -> Result<R, E>,
    ) -> Result<handshake_rich_document_model::edit_state::EditCommit<R>, handshake_rich_editor_document_state::DocumentOwnerEditError<E>> {
        let expected = self.document_owner.current_context()
            .map_err(handshake_rich_editor_document_state::DocumentOwnerEditError::Owner)?;
        let commit = self.document_owner.edit(expected, mutate)?;
        if commit.content_changed { self.mark_document_dirty(); }
        Ok(commit)
    }

    pub fn mark_document_dirty(&mut self) {
        let owner = self.document_owner();
        owner.with_save_gate(|gate| {
            if gate.current_context().is_none() || !gate.is_dirty() { return; }
            if let Some(save) = self.save.as_mut() { save.mark_dirty(); }
            if let Some(draft) = self.draft.as_mut() { draft.mark_dirty(std::time::Instant::now()); }
        });
    }

    pub fn edit_with_state<R>(
        &mut self,
        mutate: impl FnOnce(&mut BlockNode, &mut UndoManager, &mut Self) -> R,
    ) -> Option<R> {
        let owner = self.document_owner();
        let mut candidate = owner.prepare_edit().ok()?;
        let original_selection = self.selection.clone();
        let original_preedit = self.preedit.clone();
        let original_find_replace = self.find_replace.clone();
        let original_wikilink_popup = self.wikilink_autocomplete.clone();
        let original_tag_popup = self.tag_autocomplete.clone();
        let (document, history) = candidate.parts_mut();
        let output = mutate(document, history, self);
        match owner.commit_edit(candidate) {
            Ok(commit) => {
                if commit.content_changed { self.mark_document_dirty(); }
                Some(output)
            }
            Err(error) => {
                self.selection = original_selection;
                self.preedit = original_preedit;
                self.find_replace = original_find_replace;
                self.wikilink_autocomplete = original_wikilink_popup;
                self.tag_autocomplete = original_tag_popup;
                self.interop_error = Some(error.to_string());
                None
            }
        }
    }

    /// Makes one edit that is its own undo step. `mutate` says whether it changed the text.
    pub fn edit_once(
        &mut self,
        mutate: impl FnOnce(&mut BlockNode, &mut UndoManager, &mut Self) -> bool,
    ) -> Option<bool> {
        let before = self.current_content_json();
        let changed = self.edit_with_state(mutate);
        if changed == Some(true) {
            let after = self.current_content_json();
            self.pending_bus_undo.push((before, after));
        }
        changed
    }

    /// Open or refocus the rich editor find/replace panel from a host menu/palette command. Mirrors the
    /// Ctrl+F/Ctrl+H behavior: preserve an existing query, focus the find field, and reveal the replace
    /// row only when requested.
    pub fn open_find_replace_for_host(&mut self, with_replace: bool) {
        self.open_find_replace_with_focus(with_replace, true);
    }

    /// Open the rich-note half of app-wide shared Find without stealing focus from the active code pane.
    /// The same native find state machine remains visible and receives the shared query/results.
    pub fn open_find_replace_passive(&mut self, with_replace: bool) {
        self.open_find_replace_with_focus(with_replace, false);
    }

    pub fn open_find_replace_with_focus(&mut self, with_replace: bool, request_focus: bool) {
        use handshake_rich_editor_find_replace::FindReplaceState;

        match self.find_replace.as_mut() {
            Some(panel) => {
                panel.focus_find_input = request_focus;
                if with_replace {
                    panel.with_replace = true;
                }
            }
            None => {
                let mut panel = FindReplaceState::open(with_replace);
                panel.focus_find_input = request_focus;
                panel.rescan(&self.document_snapshot().expect("live rich document"));
                self.find_replace = Some(panel);
            }
        }
    }

    /// WP-KERNEL-012 MT-035 FIX B (perf proof): the number of frames on which `apply_frame_input` ran the
    /// O(n) `doc_before`/`doc_after` undo snapshot. Stays flat across focused-idle repaints (empty input
    /// events skip the snapshot) and advances by one per input-carrying frame. Read by the perf test to
    /// prove a focused-idle large doc pays no per-frame serialization.
    pub fn doc_snapshot_count(&self) -> u64 {
        self.doc_snapshot_count
    }

    /// MT-017 / MC-001: the CURRENT document content as the backend `content_json` BARE doc node, pulled
    /// LIVE from the canonical document owner (NOT a cached copy). The title-save path uses the `/rename` endpoint (which
    /// never sends a content body, so it cannot clobber content), but this accessor exists so a future
    /// content-bearing save and the MC-001 test can read the live content (proving the editor never
    /// holds a stale snapshot for save purposes).
    pub fn current_content_json(&self) -> serde_json::Value {
        handshake_rich_document_model::doc_json::to_content_json_value(&self.document_snapshot().expect("live rich document"))
    }

    /// MT-031 (E5 melt-together): the currently selected text as `(block_idx, start, end, text)`, or
    /// `None` for a caret or a node selection. `block_idx` is the top-level block the selection starts
    /// in, `start` the flat offset in its text block and `end` is `start` plus the length of `text`. The
    /// selection may span several runs, blocks, list items and table cells
    /// ([`rich_selection::text_between`]).
    pub fn selected_text(&self) -> Option<(usize, usize, usize, String)> {
        if self.selection.is_collapsed() {
            return None;
        }
        let document = self.document_snapshot().ok()?;
        handshake_rich_editor_selection::selected_text(&document, &self.selection)
    }

    /// Materialize the current text selection for cross-surface routing. Unlike [`selected_text`], this
    /// handles a range whose anchor and head are in different top-level blocks. Block boundaries are
    /// represented by a newline in the routed payload; endpoints remain char-indexed within their
    /// addressed leaves, so Unicode text is never byte-sliced.
    pub fn selected_text_for_stage(&self) -> Option<String> {
        let document = match self.document_snapshot() { Ok(document) => document, Err(_) => { return None; } };
        handshake_rich_editor_selection::selected_text_for_stage(&document, &self.selection, |idx| {
            self.block_plain_text(idx)
        })
    }

    /// Canonical active document identity for cross-surface routing. Runtime wikilink context is the
    /// first source because the shell installs it on document load; SaveManager is the durable fallback.
    pub fn active_document_id(&self) -> Option<&str> {
        let wikilink_id = self.wikilinks.document_id.trim();
        if !wikilink_id.is_empty() {
            return Some(wikilink_id);
        }
        self.save
            .as_ref()
            .map(|save| save.document_id())
            .filter(|id| !id.trim().is_empty())
    }

    /// The plain text of the block at `idx` (for hit-testing / tests).
    ///
    /// ## Intentional divergence from [`handshake_rich_editor_links::inline_view::chip_label`]
    ///
    /// An `hsLink` atom contributes its RAW text here (`label`, else `ref_kind:ref_value`) — NOT the
    /// decorated chip text `chip_label` renders (`? …` unresolved prefix, `‹›`/`⎘` code/locus glyphs,
    /// `(unresolved)` suffix, code-ref short-name truncation). This is deliberate, not drift:
    /// `block_plain_text` is the STABLE MODEL projection (selection slicing by char offset, tests,
    /// AccessKit hit-testing against document content), so its output must not change when a link's
    /// RESOLUTION STATE flips or presentation glyphs are restyled. The PAINTED glyph/span authority
    /// for chips is `chip_label` via `layout_block` (the MT-068 single-span rule) — presentation-layer
    /// consumers must use that, never this. Keep the two in their lanes; do not "fix" one to match
    /// the other.
    pub fn block_plain_text(&self, idx: usize) -> Option<String> {
        let document = match self.document_snapshot() { Ok(document) => document, Err(_) => { return None; } };
        handshake_rich_editor_selection::block_plain_text(&document, idx)
    }

    /// WP-KERNEL-012 MT-056 (E2 — outline/TOC): a content-derived REVISION of the heading-relevant
    /// document structure. The outline panel gates its tree rebuild on this value: it rebuilds ONLY when
    /// the revision advances and does NOT rebuild on a frame where the revision is unchanged (RISK-001 /
    /// MC-001 / AC-004 — never a per-frame rebuild).
    ///
    /// ## Why a content fingerprint, not an instrumented counter (reconciliation)
    ///
    /// The MT contract names `doc.revision()`, but the real MT-011 DocModel is a value tree with NO
    /// revision/dirty counter, and edits flow through `apply_transaction` at ~50 decentralized call
    /// sites (input/IME/formatting/find-replace/slash). Instrumenting all of them to bump a counter is
    /// out of MT-056 scope and risky. Instead this is a PURE fingerprint over only the heading-relevant
    /// data (each top-level Heading's level + plain text + ordinal position), computed from the PUBLIC
    /// DocModel surface — no reach into DocModel internals (MC-006), no mutation-site instrumentation. A
    /// non-heading edit (typing in a paragraph) leaves the fingerprint UNCHANGED, so the outline truly
    /// does not rebuild then; adding/removing/retitling/re-leveling a heading changes it, firing exactly
    /// one rebuild on the next frame.
    pub fn doc_revision(&self) -> u64 {
        // FNV-1a over the heading-relevant structure, in document order. Deterministic + cheap (one walk
        // of the top-level blocks). The walk only fingerprints level + plain text + ordinal of each
        // top-level Heading; everything else contributes nothing, so non-heading edits do not perturb it.
        const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
        const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
        let mut hash = FNV_OFFSET;
        let mut mix = |bytes: &[u8]| {
            for &b in bytes {
                hash ^= b as u64;
                hash = hash.wrapping_mul(FNV_PRIME);
            }
        };
        for (idx, child) in self.document_snapshot().expect("live rich document").children.iter().enumerate() {
            let Some(block) = child.as_block() else {
                continue;
            };
            if let Some(level) = block.heading_level() {
                mix(&(idx as u64).to_le_bytes()); // ordinal position (a re-order changes the outline)
                mix(&[level]); // heading level (a re-level changes nesting)
                if let Some(text) = self.block_plain_text(idx) {
                    mix(text.as_bytes()); // heading text (a retitle changes the entry label)
                }
                mix(&[0xff]); // entry separator
            }
        }
        hash
    }

    /// WP-KERNEL-012 MT-056: resolve a stable `block_id` (the `re-block-{hash}` string from
    /// [`handshake_rich_editor_selection::block_author_id`]) back to its top-level block path against the LIVE document. Scans the
    /// current top-level blocks and returns the path whose [`handshake_rich_editor_selection::block_author_id`] matches — so the
    /// lookup is authoritative against the live doc and is ITSELF the stale-id guard: a deleted heading's
    /// id matches no live block, yielding `None` (RISK-003 / MC-003). O(top-level blocks); called only on
    /// a click/Press, never per frame. The FNV path hash is one-way, so a forward scan is the correct
    /// inverse (and it cannot resolve to a block that no longer exists).
    pub fn block_path_from_id(&self, block_id: &str) -> Option<Vec<usize>> {
        for idx in 0..self.document_snapshot().expect("live rich document").children.len() {
            if self.document_snapshot().expect("live rich document").children[idx].as_block().is_some()
                && handshake_rich_editor_selection::block_author_id(&[idx]) == block_id
            {
                return Some(vec![idx]);
            }
        }
        None
    }

    /// WP-KERNEL-012 MT-056: true when the top-level block at path `[idx]` still exists in the LIVE
    /// document (the stale-`block_id` guard, RISK-003 / MC-003). The outline addresses blocks by their
    /// top-level index path; a deleted heading leaves a dangling entry until the next revision-gated
    /// rebuild, so click/Press first checks this and skips silently if the block is gone.
    pub fn block_path_exists(&self, path: &[usize]) -> bool {
        match path.first() {
            Some(&idx) => self.document_snapshot().expect("live rich document")
                .children
                .get(idx)
                .and_then(Child::as_block)
                .is_some(),
            None => false,
        }
    }
}
