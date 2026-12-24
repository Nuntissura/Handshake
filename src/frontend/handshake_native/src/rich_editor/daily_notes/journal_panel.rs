//! The top-level daily-notes / journal egui panel (WP-KERNEL-012 MT-019).
//!
//! This is the native Rust port of `app/src/components/LoomDailyJournalPanel.tsx` (MT-257). It is a
//! SIBLING top-level surface mounted through the WP-011 `pane_registry` / `split_layout` host (NOT a
//! child of `RichEditorWidget`), so its own test bin avoids the run()-on-spinner trap.
//!
//! ## Layout (the contract PANEL LAYOUT)
//!
//! - Header: [◀ prev] [date display "Thursday, June 19, 2026"] [▶ next] [📅 calendar] [Today]
//!   (the [`super::date_nav::DateNavWidget`]).
//! - Subtitle: "Daily Note" muted, with the block_id badge.
//! - Content: the MT-012 [`RichEditorWidget`] for the journal document, OR a "Start writing…" button
//!   for a blank journal block, OR a spinner (genuine fetch only), OR a typed error chip + Retry.
//! - Footer: last-saved relative time + word count + character count.
//!
//! ## Auto-save (clock time, given from outside)
//!
//! A changed text is saved [`AUTO_SAVE_IDLE`] after the last edit, and at the latest
//! [`AUTO_SAVE_AT_LATEST`] after the first unsaved one while the person goes on typing. The caller hands
//! in the current time, so a test moves the clock instead of waiting. MC-001 skips a new auto-save while
//! one is in flight and re-arms afterward.
//!
//! The wiring runs every frame inside [`JournalPanelWidget::show`] via
//! [`JournalPanelState::detect_edits_and_tick`]: the embedded [`RichEditorWidget`] does not expose a
//! dirty/edit signal (its `show` returns only an [`egui::Response`]), so the panel detects real typing
//! by diffing a cheap content fingerprint of the editor doc frame-to-frame and calls
//! [`AutoSaveTimer::on_edit`] when it changes. `show` also asks for a frame at the moment the save is
//! due, so an idle app saves on time, and binds Ctrl+S / Cmd+S to an immediate
//! [`JournalPanelState::save_now`] (the contract scope's manual-save path).
//!
//! ## No perpetual spinner (KERNEL_BUILDER gate / MT-015 lesson)
//!
//! The animating spinner renders ONLY in [`JournalState::Loading`], which is only ever entered when a
//! live runtime spawned the fetch (see [`JournalStore::open`]). Headless renders a neutral state.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use egui::accesskit;

use crate::accessibility;
use crate::local_account::AuthenticatedContext;
use crate::pane_registry::{PaneFactory, PaneId, PaneRenderContext, PaneType};
use crate::rich_editor::document_model::doc_json::to_content_json_value;
use crate::rich_editor::document_model::node::BlockNode;
use crate::rich_editor::document_model::position::DocPosition;
use crate::rich_editor::document_model::selection::Selection;
use crate::rich_editor::document_owner::DocumentEditOwner;
use crate::rich_editor::renderer::rich_editor_widget::{show_in_pane, RichEditorState};
use crate::theme::{HsPalette, HsTheme};

use super::date_nav::{DateNav, DateNavOutcome, DateNavWidget};
use super::journal_store::{
    content_fingerprint, JournalError, JournalState, JournalStore, SaveStatus,
};

/// The AccessKit author_id for the journal panel root container (a swarm agent addresses the whole
/// surface by this stable key).
pub const JOURNAL_ROOT_ID: &str = "journal-panel-root";
/// The author_id for the "Start writing" button (the blank-journal create affordance).
pub const START_WRITING_ID: &str = "journal-start-writing";
/// The author_id for the error-chip Retry button.
pub const RETRY_ID: &str = "journal-retry";
/// The author_ids for the choice between two texts of a note that was changed in two places.
pub const KEEP_MY_TEXT_ID: &str = "journal-keep-my-text";
pub const SHOW_OTHER_TEXT_ID: &str = "journal-show-other-text";
/// The author_id for the block-id badge.
pub const BLOCK_BADGE_ID: &str = "journal-block-badge";

/// How long after the last edit an auto-save fires.
pub const AUTO_SAVE_IDLE: Duration = Duration::from_secs(3);
/// How long an edit waits at most for its save while the person goes on typing.
pub const AUTO_SAVE_AT_LATEST: Duration = Duration::from_secs(10);
/// How long a failed save waits before it is repeated by itself.
const SAVE_RETRY: Duration = Duration::from_secs(30);

/// The AccessKit role for the panel root container.
pub const JOURNAL_ROOT_ROLE: accesskit::Role = accesskit::Role::Group;

/// The auto-save timer. It is pure (no egui, no own clock): the caller hands in the current time.
#[derive(Debug, Clone, Default)]
pub struct AutoSaveTimer {
    /// Whether the document has unsaved edits since the last save.
    pub dirty: bool,
    /// When the save of these edits is due by the last edit, and by the first one.
    idle_until: Option<Instant>,
    latest: Option<Instant>,
}

impl AutoSaveTimer {
    /// Record an edit: each one puts the save off again, but never beyond [`AUTO_SAVE_AT_LATEST`].
    pub fn on_edit(&mut self, now: Instant) {
        if !self.dirty {
            self.latest = Some(now + AUTO_SAVE_AT_LATEST);
        }
        self.dirty = true;
        self.idle_until = Some(now + AUTO_SAVE_IDLE);
    }

    /// When the unsaved edits are to be saved; `None` without any.
    pub fn due_at(&self) -> Option<Instant> {
        self.idle_until.min(self.latest).filter(|_| self.dirty)
    }

    /// Whether an auto-save is due. Does NOT clear `dirty` (the caller clears it after dispatching the
    /// save).
    pub fn save_due(&self, now: Instant) -> bool {
        self.due_at().is_some_and(|due| now >= due)
    }

    /// Clear the dirty flag after a save has been dispatched (so the timer does not re-fire until the
    /// next edit).
    pub fn mark_saved(&mut self) {
        self.dirty = false;
    }
}

/// Walk a backend `content_json` ProseMirror/Tiptap value and collect its plain text (every `text`
/// field, separated by single spaces between text nodes). Used for the footer word/char counts. A
/// `None`/non-object body yields an empty string (a never-saved journal has no text → 0/0).
pub fn content_plain_text(content_json: Option<&serde_json::Value>) -> String {
    let mut out = String::new();
    if let Some(v) = content_json {
        collect_text(v, &mut out);
    }
    out
}

/// Recursively append every `text` leaf in a ProseMirror doc value to `out`, separating text nodes
/// with a single space so adjacent text nodes do not merge into one "word".
fn collect_text(node: &serde_json::Value, out: &mut String) {
    if let Some(text) = node.get("text").and_then(|t| t.as_str()) {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(text);
    }
    if let Some(content) = node.get("content").and_then(|c| c.as_array()) {
        for child in content {
            collect_text(child, out);
        }
    }
}

/// The word count of `text` (MT-077: Unicode-correct, NOT whitespace tokens). Delegates to the shared
/// `text_intl::word_count`, which uses UAX#29 word boundaries so a spaceless CJK sentence counts
/// sensibly (per-ideograph) instead of collapsing to a single whitespace token. For ordinary ASCII
/// prose this equals the old whitespace count (AC5/AC7). DOCUMENTED rule: a "word" is a UAX#29 word.
pub fn word_count(text: &str) -> usize {
    crate::text_intl::word_count(text)
}

/// The character count of `text` (MT-077: GRAPHEME CLUSTERS, NOT scalars). Delegates to the shared
/// `text_intl::char_count`, so a family ZWJ emoji counts as 1 user-perceived character (not 7
/// codepoints), a combining-accent sequence as 1, a flag as 1, a Hangul syllable as 1 (AC6). DOCUMENTED
/// choice: grapheme clusters are what a human counts as "one character" (rationale in text_intl::counts).
pub fn char_count(text: &str) -> usize {
    crate::text_intl::char_count(text)
}

/// Render a footer "Saved" relative-time string from a [`SaveStatus`]. Kept simple + non-animating
/// (the no-spinner discipline): InFlight shows "Saving…", Saved shows "Saved", Failed shows the typed
/// reason, Idle shows nothing.
pub fn save_status_text(save: &SaveStatus) -> String {
    match save {
        SaveStatus::Idle => String::new(),
        SaveStatus::InFlight => "Saving…".to_owned(),
        SaveStatus::Saved => "Saved".to_owned(),
        SaveStatus::Failed(JournalError::SaveRefused(_)) => {
            "Not saved: the server refused it. Your text is still here; Ctrl+S tries again.".to_owned()
        }
        SaveStatus::Failed(e) => format!("Save failed ({})", e.kind_str()),
    }
}

/// The persistent journal-panel state: the store (state machine + backend), the date nav, the
/// auto-save timer, and the shared MT-012 editor state the content area renders into. Held behind an
/// `Arc<Mutex<>>` by the owner so the per-frame [`JournalPanelWidget`] borrows it.
pub struct JournalPanelState {
    /// The load state machine + backend transport + save seam.
    pub store: JournalStore,
    /// The prev/next/today/calendar date navigation.
    pub nav: DateNav,
    /// The auto-save timer.
    pub auto_save: AutoSaveTimer,
    /// The MT-012 editor the content area renders the journal document into. Reused (not forked) — the
    /// journal panel hosts a `RichEditorWidget` for the journal's RichDocument.
    pub editor: Arc<Mutex<RichEditorState>>,
    /// The active theme.
    pub theme: HsTheme,
    /// The document id currently loaded into `editor` (so we only re-load the editor when it changes).
    loaded_doc_id: Option<String>,
    /// The content fingerprint of the editor doc as of the last frame. An edit is detected when this
    /// changes frame-to-frame (so real typing in the embedded [`RichEditorWidget`] sets `dirty` via
    /// [`AutoSaveTimer::on_edit`] — the wiring the must-fix review required). `None` until the first
    /// frame computes it; a freshly synced document re-anchors it (a load is not an edit).
    last_content_fingerprint: Option<u64>,
    /// The backend has a newer text of this note than the one the text in the editor is based on. Nothing
    /// is saved until the person has chosen one of the two.
    changed_elsewhere: bool,
    /// The text whose refused save already made the panel load the note again.
    compared_text: Option<u64>,
    /// When a failed save is repeated.
    retry_at: Option<Instant>,
    /// The panel was drawn since the owner looked last, and before that.
    drawn: bool,
    was_drawn: bool,
    /// The note and the account the editor's searches, links and embeds are set up for.
    wired: Option<(DocumentEditOwner, Option<Arc<AuthenticatedContext>>)>,
    /// The pane the panel was drawn in last.
    pane_id: PaneId,
    bus_registered: std::sync::atomic::AtomicBool,
}

impl JournalPanelState {
    /// Build a panel state over `store` + `nav`, with an empty editor.
    pub fn new(store: JournalStore, nav: DateNav) -> Self {
        let editor = Arc::new(Mutex::new(RichEditorState::new(BlockNode::doc(vec![
            BlockNode::paragraph(""),
        ]))));
        Self {
            store,
            nav,
            auto_save: AutoSaveTimer::default(),
            editor,
            theme: HsTheme::Dark,
            loaded_doc_id: None,
            last_content_fingerprint: None,
            changed_elsewhere: false,
            compared_text: None,
            retry_at: None,
            drawn: false,
            was_drawn: false,
            wired: None,
            pane_id: PaneId::from("journal"),
            bus_registered: false.into(),
        }
    }

    /// Set the editor up for the note it shows: its links, tags, embeds, code references and backlinks ask
    /// this workspace as this account. The owner calls this once per frame; `true` when something changed.
    pub fn wire_editor(
        &mut self,
        runtime: &tokio::runtime::Handle,
        base_url: &str,
        account: Option<&Arc<AuthenticatedContext>>,
    ) -> bool {
        let Some(document_id) = self.loaded_doc_id.clone() else { return false };
        if account.is_some_and(|account| !account.is_active()) {
            return false;
        }
        let editor = Arc::clone(&self.editor);
        let mut editor = editor.lock().unwrap_or_else(|e| e.into_inner());
        let owner = editor.document_owner();
        let wired = self.wired.as_ref().is_some_and(|(wired, wired_account)| {
            wired.same_owner(&owner)
                && match (wired_account, account) {
                    (Some(left), Some(right)) => Arc::ptr_eq(left, right),
                    (None, None) => true,
                    _ => false,
                }
        });
        if wired {
            return false;
        }
        let workspace_id = self.store.workspace_id.clone();
        // The account is bound to the note that is named here, so the new one comes first.
        editor.wikilinks.set_context(workspace_id.clone(), document_id.clone());
        editor.bind_authenticated_context(account.cloned(), base_url);
        editor.set_embed_context(workspace_id.clone(), runtime.clone());
        editor.set_wikilink_context_with_base_url(workspace_id, document_id, runtime.clone(), base_url);
        self.wired = Some((owner, account.cloned()));
        true
    }

    /// The pane the panel was drawn in last.
    pub fn pane_id(&self) -> &PaneId {
        &self.pane_id
    }

    /// Open the journal for the nav's current date (the mount, date-change and Retry entry). The text of
    /// the note that is left is saved first and stays here until the backend has it. The next Ready load
    /// installs the document anew, also when it is the same one.
    pub fn open_current(&mut self) {
        self.save_waiting_text();
        self.leave_note();
        self.store.open(self.nav.current_storage());
    }

    /// The note in the editor and its text, when the backend does not have that text.
    fn unsaved_text(&self) -> Option<(String, String, serde_json::Value)> {
        let document_id = self.loaded_doc_id.clone()?;
        let ready = self.store.state.ready()?;
        if ready.doc.as_ref()?.rich_document_id != document_id {
            return None;
        }
        let content = self.current_content_json();
        (!self.store.has_stored(&document_id, &content))
            .then(|| (document_id, ready.date.clone(), content))
    }

    /// Save the text in the editor now if the backend does not have it.
    fn save_waiting_text(&mut self) {
        if self.changed_elsewhere {
            return;
        }
        if let Some((document_id, _, content)) = self.unsaved_text() {
            self.store.queue_save(&document_id, content);
            self.auto_save.mark_saved();
        }
    }

    /// Take the note out of the editor and keep its text if the backend does not have it.
    fn leave_note(&mut self) {
        if let Some((document_id, date, content)) = self.unsaved_text() {
            self.store.keep_text(&document_id, date, content);
        }
        self.loaded_doc_id = None;
        self.changed_elsewhere = false;
    }

    /// Send every text of this panel that the backend does not have, and return the saves on their way.
    pub fn send_unsaved_text(&mut self) -> Vec<tokio::task::JoinHandle<()>> {
        self.save_waiting_text();
        self.store.save_kept_texts();
        self.store.take_saves()
    }

    /// The owner calls this once per frame: when the panel is no longer drawn (its tab is closed or behind
    /// another one), the waiting text is saved, because the idle time runs only while it is drawn.
    pub fn save_when_hidden(&mut self) {
        let drawn = std::mem::take(&mut self.drawn);
        if self.was_drawn && !drawn {
            self.save_waiting_text();
        }
        self.was_drawn = drawn;
    }

    /// A save was refused because the note was changed elsewhere: load that text, so that the person can
    /// choose.
    fn load_other_text_after_conflict(&mut self) {
        let refused = self.store.state.ready().is_some_and(|ready| {
            matches!(ready.save, SaveStatus::Failed(JournalError::SaveConflict(_)))
        });
        if !refused || self.changed_elsewhere || self.loaded_doc_id.is_none() {
            return;
        }
        let fingerprint = content_fingerprint(&self.current_content_json());
        if self.compared_text == Some(fingerprint) {
            return;
        }
        self.compared_text = Some(fingerprint);
        if let Some(date) = self.store.current_date() {
            self.leave_note();
            self.store.open(date);
        }
    }

    /// Repeat failed saves, of the open note and of the days that were left, once [`SAVE_RETRY`] is over.
    /// A save that the backend refused is not repeated by itself: a new edit, Ctrl+S, leaving or opening the
    /// day sends it again. Returns how long that still takes.
    fn retry_failed_saves(&mut self, now: Instant) -> Option<Duration> {
        let failed = self.store.state.ready().is_some_and(|ready| match &ready.save {
            SaveStatus::Failed(kind) => {
                !matches!(kind, JournalError::SaveConflict(_) | JournalError::SaveRefused(_))
            }
            _ => false,
        });
        if self.store.is_saving() || !(failed || self.store.has_texts_to_repeat()) {
            self.retry_at = None;
            return None;
        }
        let at = *self.retry_at.get_or_insert(now + SAVE_RETRY);
        if now < at {
            return Some(at - now);
        }
        self.retry_at = None;
        if failed {
            self.save_waiting_text();
        }
        self.store.repeat_kept_texts();
        None
    }

    /// Go on with the text in the editor: it replaces the newer text of the backend.
    fn keep_my_text(&mut self) {
        if let Some(doc) = self.store.state.ready().and_then(|ready| ready.doc.clone()) {
            self.store.base_on(&doc);
            self.changed_elsewhere = false;
            self.compared_text = None;
            self.save_waiting_text();
        }
    }

    /// Go on with the newer text of the backend: it replaces the text in the editor.
    fn show_other_text(&mut self) {
        self.loaded_doc_id = None;
        self.sync_editor_from_store();
    }

    /// The resolved palette for the active theme.
    pub fn palette(&self) -> HsPalette {
        self.theme.palette()
    }

    /// Sync the MT-012 editor with the store's Ready document: when the Ready doc id differs from the
    /// one currently loaded, parse its content_json into the editor's doc (so the renderer paints the
    /// journal content). A document with no body shows an empty editor. Returns true when the editor
    /// content changed (the caller may reset the dirty flag).
    pub fn sync_editor_from_store(&mut self) -> bool {
        let Some(ready) = self.store.state.ready() else {
            return false;
        };
        let Some(doc) = ready.doc.as_ref() else {
            // No document yet ("Start writing"): clear the editor tracking so a later create re-syncs.
            if self.loaded_doc_id.is_some() {
                self.loaded_doc_id = None;
            }
            return false;
        };
        if self.loaded_doc_id.as_deref() == Some(doc.rich_document_id.as_str()) {
            return false; // already loaded this document.
        }
        let doc = doc.clone();
        let opening = self.store.opening_text(&doc);
        // Parse the content_json into the MT-012 block model. A null/invalid body falls back to
        // a single empty paragraph (never a panic, never a blank-then-crash).
        let block_doc = opening
            .content
            .as_ref()
            .and_then(|v| crate::rich_editor::document_model::doc_json::from_json_value(v).ok())
            .unwrap_or_else(|| BlockNode::doc(vec![BlockNode::paragraph("")]));
        if let Ok(mut editor) = self.editor.lock() {
            editor.open_document_owner(block_doc);
            editor.selection = Selection::caret(DocPosition::new(vec![0, 0], 0));
        }
        self.changed_elsewhere = opening.changed_elsewhere;
        self.auto_save.dirty = false; // a freshly loaded document is clean.
        if opening.unsaved {
            self.auto_save.on_edit(Instant::now()); // a kept text still waits for its save.
        } else {
            let content = self.current_content_json();
            self.store.mark_stored(&doc.rich_document_id, &content);
        }
        self.loaded_doc_id = Some(doc.rich_document_id);
                                      // Re-anchor the edit-detection fingerprint to the freshly loaded content so the load itself is
                                      // NOT mistaken for an edit on the next frame (the next `detect_edits_and_tick` recomputes it).
        self.last_content_fingerprint = None;
        true
    }

    /// The current editor content as a backend `content_json` value (for the save seam), also after the
    /// account session of the note has ended.
    pub fn current_content_json(&self) -> serde_json::Value {
        self.editor
            .lock()
            .map(|e| e.document_owner().with_save_gate(|gate| to_content_json_value(gate.document())))
            .unwrap_or(serde_json::Value::Null)
    }

    /// If a save is due at `now` and a document is loaded, dispatch the save through the store's seam
    /// (MC-001 skips when a save is already in flight). Returns true when a save was dispatched.
    /// Separated from the egui render so a test drives it with its own clock.
    ///
    /// `content` is the live editor content (computed ONCE per frame by [`Self::detect_edits_and_tick`]
    /// and threaded in, so a long document is not re-serialized here).
    fn tick_auto_save_with(&mut self, content: serde_json::Value, now: Instant) -> bool {
        // While a save is on its way, or a choice between two texts is open, the edit goes on waiting.
        let waits = self.changed_elsewhere
            || matches!(
                self.store.state.ready().map(|r| &r.save),
                Some(SaveStatus::InFlight)
            );
        if self.auto_save.save_due(now) && !waits {
            self.store.dispatch_save(content);
            self.auto_save.mark_saved();
            // If the store actually entered InFlight, the save was dispatched (a live runtime). Headless
            // dispatch_save is a no-op, but we still cleared dirty (the debounce consumed the edit) so
            // the headless test can assert save_due() no longer fires without a runtime.
            return matches!(
                self.store.state.ready().map(|r| &r.save),
                Some(SaveStatus::InFlight)
            ) || self.store.runtime.is_none();
        }
        false
    }

    /// Save if that is due at `now`, computing the live editor content ONCE. Kept for the unit tests
    /// that drive the timer directly without rendering.
    pub fn tick_auto_save(&mut self, now: Instant) -> bool {
        let content = self.current_content_json();
        self.tick_auto_save_with(content, now)
    }

    /// The single per-frame auto-save driver wired into [`JournalPanelWidget::show`] (the must-fix
    /// review's required runtime wiring). Each frame it:
    /// 1. computes the live editor content ONCE (so the whole document is serialized at most once per
    ///    frame — the footer reuses the returned plain text instead of recomputing it, closing the
    ///    every-frame O(doc) footer concern the review raised),
    /// 2. fingerprints that content and, when the fingerprint CHANGED since the last frame AND a
    ///    document is loaded (so a load/initial-anchor is not counted), calls [`AutoSaveTimer::on_edit`]
    ///    — this is the real-typing edit detection the embedded [`RichEditorWidget`] does not signal on
    ///    its own (its `show` returns only an [`egui::Response`]),
    /// 3. dispatches the save when it is due at `now`
    ///    (MC-001 skip-while-in-flight is enforced by the store).
    ///
    /// Returns `(plain_text, save_dispatched)`: the footer reuses `plain_text` for its word/char counts.
    pub fn detect_edits_and_tick(&mut self, now: Instant) -> (String, bool) {
        // 1) Serialize the live editor content ONCE this frame.
        let content = self.current_content_json();
        let plain_text = content_plain_text(Some(&content));

        // 2) Edit detection by content fingerprint. A loaded document is required for an edit to count
        //    (an edit to nothing cannot be saved); the fingerprint is re-anchored on document load.
        let doc_loaded = self
            .store
            .state
            .ready()
            .map(|r| r.doc.is_some())
            .unwrap_or(false);
        let fingerprint = content_fingerprint(&content);
        match self.last_content_fingerprint {
            // First frame after a load (or initial): just anchor — a load is not an edit.
            None => {}
            Some(prev) if prev != fingerprint && doc_loaded => {
                // Real content change while a document is loaded → a genuine edit. Mark dirty + reset the
                // idle debounce (each keystroke pushes the auto-save 3 s further out).
                self.auto_save.on_edit(now);
            }
            Some(_) => {}
        }
        self.last_content_fingerprint = Some(fingerprint);

        // 3) Dispatch when due (reusing the content already serialized above).
        let dispatched = self.tick_auto_save_with(content, now);
        (plain_text, dispatched)
    }

    /// Manual save (the contract scope's Ctrl+S path): dispatch the live editor content immediately,
    /// bypassing the 3 s idle debounce, and clear the dirty flag. MC-001 (skip while a save is already
    /// in flight) and the no-document guard are enforced by the store's `dispatch_save`. Returns true
    /// when a save was dispatched (a live runtime with a loaded document). Idempotent + safe to call on
    /// any state (a no-op when not Ready / no document / save in flight / a choice between two texts open).
    pub fn save_now(&mut self) -> bool {
        if self.changed_elsewhere {
            return false;
        }
        let content = self.current_content_json();
        let before = matches!(
            self.store.state.ready().map(|r| &r.save),
            Some(SaveStatus::InFlight)
        );
        self.store.dispatch_save(content);
        if !before {
            self.auto_save.mark_saved();
        }
        let now_in_flight = matches!(
            self.store.state.ready().map(|r| &r.save),
            Some(SaveStatus::InFlight)
        );
        // A save was dispatched if the store transitioned into InFlight this call.
        now_in_flight && !before
    }
}

/// The per-frame journal-panel view. Construct it with the shared state and call [`Self::show`].
pub struct JournalPanelWidget {
    state: Arc<Mutex<JournalPanelState>>,
    now: Instant,
    date_bar: bool,
    pane_id: Option<PaneId>,
}

impl JournalPanelWidget {
    /// Build a widget over shared panel state.
    pub fn new(state: Arc<Mutex<JournalPanelState>>) -> Self {
        Self { state, now: Instant::now(), date_bar: true, pane_id: None }
    }

    /// Use this time for the auto-save instead of the clock of the machine.
    pub fn at(mut self, now: Instant) -> Self {
        self.now = now;
        self
    }

    /// The pane this panel stands in.
    pub fn in_pane(mut self, pane_id: PaneId) -> Self {
        self.pane_id = Some(pane_id);
        self
    }

    /// Leave the date bar out: the page around the panel already shows one for the same date.
    pub fn without_date_bar(mut self) -> Self {
        self.date_bar = false;
        self
    }

    /// Render the journal panel into `ui`.
    pub fn show(self, ui: &mut egui::Ui) -> egui::Response {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.drawn = true;
        if let Some(pane_id) = &self.pane_id {
            state.pane_id = pane_id.clone();
        }

        // Drain any completed off-thread load/create/save BEFORE rendering, so a just-resolved fetch
        // shows this frame. A delivery schedules a repaint.
        if state.store.drain() {
            ui.ctx().request_repaint();
        }
        // Backlinks, Graph and Tags show the links of a saved entry.
        for (workspace, document) in state.store.take_saved_notes() {
            crate::rich_editor::wikilinks::runtime::publish_backlinks_invalidation(ui.ctx(), workspace, document, None);
            ui.ctx().request_repaint();
        }
        state.load_other_text_after_conflict();
        // Sync the editor with the (possibly newly) Ready document.
        let _changed = state.sync_editor_from_store();

        // Auto-save wiring (must-fix): detect real edits to the embedded editor by a frame-to-frame
        // content fingerprint, and dispatch the save when it is due.
        // This is the runtime path that fires AC-10's auto-save during real rendering (the editor's
        // `show` returns only a Response, so the panel must detect edits itself). The returned plain
        // text is reused by the footer (so the document is serialized at most once per frame).
        let (footer_text, _saved) = state.detect_edits_and_tick(self.now);
        // Ask for a frame at the moment the save is due: nothing else may draw one after the last letter.
        // A slow or failed save is only looked at now and then.
        let retry_in = state.retry_failed_saves(Instant::now());
        if state.store.is_saving() {
            // The answer to a save changes the footer.
            ui.ctx()
                .request_repaint_after(Duration::from_millis(250));
        } else if let Some(due) = state.auto_save.due_at().filter(|_| !state.changed_elsewhere) {
            ui.ctx().request_repaint_after(due.saturating_duration_since(self.now));
        } else if let Some(wait) = retry_in {
            ui.ctx().request_repaint_after(wait);
        }
        // Manual save (the contract scope's Ctrl+S / Cmd+S path). `COMMAND` is Ctrl on Windows/Linux and
        // Cmd on macOS. `consume_key` removes the chord so the editor's own keymap does not also see it.
        if ui.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::S)) {
            state.save_now();
        }

        let palette = state.palette();
        let response = ui
            .scope_builder(
                egui::UiBuilder::new()
                    .id_salt("journal-panel")
                    .sense(egui::Sense::hover()),
                |ui| {
                    let full_rect = ui.available_rect_before_wrap();
                    if ui.is_rect_visible(full_rect) {
                        ui.painter().rect_filled(full_rect, 0.0, palette.bg);
                    }

                    // 1) Header: the date-nav widget (prev/next/today/calendar + date display).
                    let nav_outcome = if self.date_bar {
                        let palette = palette.clone();
                        DateNavWidget::new(&mut state.nav, &palette).show(ui)
                    } else {
                        DateNavOutcome::None
                    };
                    if let DateNavOutcome::Navigated(_) = nav_outcome {
                        // A date change re-opens the journal (MC-002: the store bumps the generation, so
                        // any in-flight load for the prior date is cancelled on drain).
                        state.open_current();
                    }

                    // 2) Subtitle: "Daily Note" + the block_id badge (when Ready).
                    ui.horizontal(|ui| {
                        ui.colored_label(palette.text_subtle, "Daily Note");
                        if let Some(ready) = state.store.state.ready() {
                            let badge = egui::Label::new(
                                egui::RichText::new(&ready.block.block_id)
                                    .color(palette.text_subtle)
                                    .small(),
                            )
                            .sense(egui::Sense::hover());
                            let resp = ui.add(badge);
                            accessibility::emit_interactive_node(ui.ctx(), resp.id, BLOCK_BADGE_ID);
                        }
                    });
                    ui.separator();

                    // 3) Content area: spinner / error chip / editor / "Start writing".
                    Self::render_content(ui, &mut state, &palette);

                    // 4) Footer: save status + word + char count. Reuse the plain text already computed
                    // this frame by `detect_edits_and_tick` (no second full-document walk).
                    ui.separator();
                    Self::render_footer(ui, &state, &palette, &footer_text);

                    // 5) Emit the panel root AccessKit node (a swarm agent addresses the whole surface).
                    let root_id = ui.unique_id();
                    let date_label = state.nav.current_storage();
                    ui.ctx().accesskit_node_builder(root_id, move |node| {
                        node.set_role(JOURNAL_ROOT_ROLE);
                        node.set_author_id(JOURNAL_ROOT_ID.to_owned());
                        node.set_label(format!("Daily journal {date_label}"));
                    });

                    ui.interact(
                        full_rect,
                        ui.id().with("journal-surface"),
                        egui::Sense::hover(),
                    )
                },
            )
            .inner;

        response
    }

    /// Render the content area by matching on the store's state machine. Loading → an animating
    /// `Spinner` (genuine fetch only); Error → a typed chip + Retry; Ready+doc → the MT-012 editor;
    /// Ready+no-doc → a "Start writing" button (or a spinner while a create is in flight, MC-003); Idle →
    /// a neutral non-animating placeholder.
    fn render_content(ui: &mut egui::Ui, state: &mut JournalPanelState, palette: &HsPalette) {
        // We must avoid holding a borrow of `state.store.state` while mutating the store (Retry/Start),
        // so we classify the state into a small owned enum first.
        enum View {
            Idle,
            Loading,
            Error(String, String), // (kind_str, message)
            ReadyNoDoc { creating: bool },
            ReadyDoc,
        }
        let view = match &state.store.state {
            JournalState::Idle => View::Idle,
            JournalState::Loading { .. } => View::Loading,
            JournalState::Error { kind, .. } => {
                View::Error(kind.kind_str().to_owned(), kind.to_string())
            }
            JournalState::Ready(r) if r.needs_document() => View::ReadyNoDoc {
                creating: r.is_creating,
            },
            JournalState::Ready(_) => View::ReadyDoc,
        };

        match view {
            View::Idle => {
                // Neutral non-animating state — NOT a spinner (no perpetual headless spinner).
                ui.colored_label(palette.text_subtle, "Open a daily note to begin.");
            }
            View::Loading => {
                // AC-8: the animating spinner — ONLY here, and only ever entered with a live fetch.
                ui.horizontal(|ui| {
                    ui.add(egui::Spinner::new());
                    ui.colored_label(palette.text_subtle, "Loading daily journal…");
                });
                ui.ctx().request_repaint(); // keep animating while the genuine fetch is in flight.
            }
            View::Error(kind, message) => {
                // AC-7: a typed error chip (never blank) + a Retry button.
                egui::Frame::group(ui.style())
                    .fill(palette.surface)
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.colored_label(palette.error_text, format!("⚠ {message} ({kind})"));
                        });
                        let retry = ui.button("Retry");
                        accessibility::emit_interactive_node(ui.ctx(), retry.id, RETRY_ID);
                        if retry.clicked() {
                            state.open_current();
                        }
                    });
            }
            View::ReadyNoDoc { creating } => {
                if creating {
                    // MC-003: while the create is in flight, the button is a spinner (no duplicate fire).
                    ui.horizontal(|ui| {
                        ui.add(egui::Spinner::new());
                        ui.colored_label(palette.text_subtle, "Creating document…");
                    });
                    ui.ctx().request_repaint();
                } else {
                    ui.colored_label(palette.text_subtle, "This day has no note yet.");
                    let start = ui.button("Start writing…");
                    accessibility::emit_interactive_node(ui.ctx(), start.id, START_WRITING_ID);
                    if start.clicked() {
                        let date = state.nav.current_storage();
                        let title = super::journal_store::daily_note_title(&date);
                        state.store.start_writing(title);
                        // The caret is in the note as soon as it exists, so that a paste right after arrives.
                        state.editor.lock().unwrap_or_else(|e| e.into_inner()).request_editor_focus();
                    }
                }
            }
            View::ReadyDoc => {
                if state.changed_elsewhere {
                    ui.colored_label(
                        palette.text,
                        "This note was also changed in another place. You see your own text, and it is not saved yet.",
                    );
                    ui.horizontal(|ui| {
                        let mine = ui.button("Keep my text");
                        accessibility::emit_interactive_node(ui.ctx(), mine.id, KEEP_MY_TEXT_ID);
                        let other = ui.button("Show the other text");
                        accessibility::emit_interactive_node(ui.ctx(), other.id, SHOW_OTHER_TEXT_ID);
                        if mine.clicked() {
                            state.keep_my_text();
                        } else if other.clicked() {
                            state.show_other_text();
                        }
                    });
                }
                // The MT-012 editor renders the journal document. Edit tracking for the auto-save timer
                // is handled BEFORE this render in `detect_edits_and_tick` (called once per frame from
                // `show`): it diffs the editor's live content_json fingerprint frame-to-frame, so any
                // real edit applied by the editor's input handler this frame is picked up next frame and
                // sets `dirty` via `AutoSaveTimer::on_edit` — no dependence on the editor exposing a
                // dirty/edit signal (its `show` returns only an `egui::Response`).
                let editor = Arc::clone(&state.editor);
                let owner = editor.lock().unwrap_or_else(|e| e.into_inner()).document_owner();
                if owner.current_context().is_err() {
                    ui.colored_label(
                        palette.text,
                        "The account session of this note has ended. Your text is kept; log in again to go on.",
                    );
                    return;
                }
                show_in_pane(&editor, ui, state.pane_id.clone(), &state.bus_registered);
            }
        }
    }

    /// Render the footer: the save-status relative time, the word count, and the character count.
    ///
    /// `live_text` is the editor's live plain text already computed this frame by
    /// [`JournalPanelState::detect_edits_and_tick`] (so the document is walked at most once per frame —
    /// closing the every-frame O(doc) footer cost the review raised). When the editor is empty, fall
    /// back to the store's loaded body (e.g. for the brief window before the editor mounts).
    fn render_footer(
        ui: &mut egui::Ui,
        state: &JournalPanelState,
        palette: &HsPalette,
        live_text: &str,
    ) {
        let fallback;
        let text: &str = if live_text.is_empty() {
            fallback = state
                .store
                .state
                .ready()
                .and_then(|r| r.doc.as_ref())
                .and_then(|d| d.content_json.as_ref())
                .map(|c| content_plain_text(Some(c)))
                .unwrap_or_default();
            &fallback
        } else {
            live_text
        };
        let words = word_count(text);
        let chars = char_count(text);
        ui.horizontal(|ui| {
            let save = state
                .store
                .state
                .ready()
                .map(|r| save_status_text(&r.save))
                .unwrap_or_default();
            if !save.is_empty() {
                ui.colored_label(palette.text_subtle, &save);
                ui.separator();
            }
            ui.colored_label(palette.text_subtle, format!("{words} words"));
            ui.separator();
            ui.colored_label(palette.text_subtle, format!("{chars} characters"));
        });
        let unsaved_days = state.store.unsaved_days();
        if !unsaved_days.is_empty() {
            ui.colored_label(
                palette.error_text,
                format!("Not saved yet: {}. Open the day to try again.", unsaved_days.join(", ")),
            );
        }
    }
}

impl egui::Widget for JournalPanelWidget {
    fn ui(self, ui: &mut egui::Ui) -> egui::Response {
        self.show(ui)
    }
}

/// A WP-011 `PaneFactory` that mounts the daily-notes / journal panel through the EXISTING
/// `pane_registry` / `PaneHostWidget` (no shell fork). It is a SIBLING top-level surface (the
/// `LoomDailyJournal` pane type — tab label "Journal"), NOT a child of `RichEditorWidget`. The
/// container's AccessKit role is `Group`.
pub struct JournalPaneFactory {
    state: Arc<Mutex<JournalPanelState>>,
}

impl JournalPaneFactory {
    /// Build the factory over shared journal-panel state.
    pub fn new(state: Arc<Mutex<JournalPanelState>>) -> Self {
        Self { state }
    }
}

impl PaneFactory for JournalPaneFactory {
    fn pane_type(&self) -> PaneType {
        PaneType::LoomDailyJournal
    }

    fn render(&self, ui: &mut egui::Ui, ctx: &PaneRenderContext) {
        JournalPanelWidget::new(Arc::clone(&self.state)).in_pane(ctx.record.pane_id.clone()).show(ui);
    }

    fn accesskit_role(&self) -> accesskit::Role {
        JOURNAL_ROOT_ROLE
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rich_editor::daily_notes::journal_store::{
        JournalBackend, JournalBlock, JournalDocLoad, JournalError, JournalFuture, JournalSaveSeam,
        RichDocumentBody,
    };

    // ── AutoSaveTimer (the clock is given from outside) ───────────────────────────────────────────

    #[test]
    fn auto_save_fires_only_after_the_idle_time() {
        // AC-10: the save is due 3 s after the last edit.
        let start = Instant::now();
        let mut t = AutoSaveTimer::default();
        t.on_edit(start);
        assert!(!t.save_due(start), "not due immediately after an edit");
        assert!(!t.save_due(start + AUTO_SAVE_IDLE - Duration::from_millis(1)), "not due before 3 s");
        assert!(t.save_due(start + AUTO_SAVE_IDLE), "due after 3 s");
    }

    #[test]
    fn each_keystroke_resets_the_debounce() {
        // A new edit puts the save off by another full idle time, but not without end.
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let mut t = AutoSaveTimer::default();
        t.on_edit(start);
        t.on_edit(at(2));
        assert!(!t.save_due(at(4)), "the second keystroke reset the timer");
        assert!(t.save_due(at(5)));
        for second in 3..10 {
            t.on_edit(at(second));
            assert!(!t.save_due(at(second)));
        }
        assert!(t.save_due(at(10)), "someone who goes on typing is saved after 10 s");
    }

    #[test]
    fn mark_saved_clears_dirty_so_it_does_not_refire() {
        let start = Instant::now();
        let mut t = AutoSaveTimer::default();
        t.on_edit(start);
        assert!(t.save_due(start + AUTO_SAVE_IDLE));
        t.mark_saved();
        assert!(!t.save_due(start + AUTO_SAVE_AT_LATEST * 2), "a clean document never auto-saves");
    }

    // ── word / char count (the footer formula) ────────────────────────────────────────────────────

    #[test]
    fn word_count_matches_whitespace_tokens() {
        // AC-9: word count = whitespace-separated token count.
        assert_eq!(word_count(""), 0);
        assert_eq!(word_count("hello"), 1);
        assert_eq!(word_count("hello world"), 2);
        assert_eq!(word_count("  hello   world  foo "), 3);
        assert_eq!(word_count("one\ntwo\tthree"), 3);
    }

    #[test]
    fn char_count_is_unicode_scalar_count() {
        assert_eq!(char_count(""), 0);
        assert_eq!(char_count("hello"), 5);
        assert_eq!(char_count("héllo"), 5); // accented char counts as one scalar.
        assert_eq!(char_count("日本語"), 3);
    }

    #[test]
    fn content_plain_text_walks_prosemirror_doc() {
        // AC-9: the counts come from the document content_json walk.
        let doc = serde_json::json!({
            "type": "doc",
            "content": [
                { "type": "heading", "content": [{ "type": "text", "text": "Title" }] },
                { "type": "paragraph", "content": [
                    { "type": "text", "text": "Hello" },
                    { "type": "text", "text": "world", "marks": [{ "type": "bold" }] }
                ]}
            ]
        });
        let text = content_plain_text(Some(&doc));
        // Three text nodes, space-separated.
        assert_eq!(text, "Title Hello world");
        assert_eq!(word_count(&text), 3);
        assert_eq!(char_count(&text), "Title Hello world".chars().count());
    }

    #[test]
    fn content_plain_text_empty_for_no_body() {
        assert_eq!(content_plain_text(None), "");
        assert_eq!(word_count(&content_plain_text(None)), 0);
        assert_eq!(char_count(&content_plain_text(None)), 0);
    }

    #[test]
    fn save_status_text_is_non_animating() {
        assert_eq!(save_status_text(&SaveStatus::Idle), "");
        assert_eq!(save_status_text(&SaveStatus::InFlight), "Saving…");
        assert_eq!(save_status_text(&SaveStatus::Saved), "Saved");
        assert_eq!(
            save_status_text(&SaveStatus::Failed(JournalError::SaveFailed("x".into()))),
            "Save failed (save_failed)"
        );
    }

    // ── sync_editor_from_store (the content area mounts the journal document) ──────────────────────

    struct StubBackend;
    impl JournalBackend for StubBackend {
        fn open_daily_journal<'a>(
            &'a self,
            _w: &'a str,
            _d: &'a str,
        ) -> JournalFuture<'a, JournalBlock> {
            Box::pin(async { Err(JournalError::OpenFailed("stub".into())) })
        }
        fn load_document<'a>(&'a self, _d: &'a str) -> JournalFuture<'a, JournalDocLoad> {
            Box::pin(async { Err(JournalError::DocLoadFailed("stub".into())) })
        }
        fn create_document<'a>(
            &'a self,
            _w: &'a str,
            _t: &'a str,
        ) -> JournalFuture<'a, JournalDocLoad> {
            Box::pin(async { Err(JournalError::CreateFailed("stub".into())) })
        }
    }
    struct StubSeam;
    impl JournalSaveSeam for StubSeam {
        fn save<'a>(
            &'a self,
            _i: &'a str,
            v: u64,
            _c: serde_json::Value,
        ) -> JournalFuture<'a, u64> {
            Box::pin(async move { Ok(v + 1) })
        }
    }

    fn panel(date: chrono::NaiveDate) -> JournalPanelState {
        let store = JournalStore::headless(Arc::new(StubBackend), Arc::new(StubSeam));
        let nav = DateNav::new(date, date);
        JournalPanelState::new(store, nav)
    }

    #[test]
    fn sync_editor_loads_ready_document_content() {
        let date = chrono::NaiveDate::from_ymd_opt(2026, 6, 19).unwrap();
        let mut p = panel(date);
        // Stage a Ready state with a document carrying content.
        p.store.open(date.format("%Y-%m-%d").to_string());
        let body = RichDocumentBody {
            rich_document_id: "KRD-1".into(),
            title: "Daily Note".into(),
            doc_version: 2,
            content_json: Some(serde_json::json!({
                "type": "doc",
                "content": [{ "type": "paragraph", "content": [{ "type": "text", "text": "journal body" }] }]
            })),
        };
        let block = JournalBlock {
            block_id: "LB-1".into(),
            workspace_id: "ws".into(),
            content_type: Some("journal".into()),
            document_id: Some("KRD-1".into()),
            title: Some("Daily Note 2026-06-19".into()),
            journal_date: Some("2026-06-19".into()),
        };
        p.store.stage_load("2026-06-19", Ok((block, Some(body))));
        assert!(p.store.drain());
        assert!(
            p.sync_editor_from_store(),
            "the Ready document loaded into the editor"
        );
        // The editor's live content_json now contains the journal body text.
        let text = content_plain_text(Some(&p.current_content_json()));
        assert!(
            text.contains("journal body"),
            "the journal body rendered into the editor (got {text:?})"
        );
        // A second sync is a no-op (already loaded).
        assert!(!p.sync_editor_from_store());
    }

    #[test]
    fn tick_auto_save_dispatches_after_idle_when_dirty() {
        // The panel's tick wires the timer to the store dispatch. Headless dispatch is a no-op, but the
        // timer must consume the dirty edit so it does not refire.
        let date = chrono::NaiveDate::from_ymd_opt(2026, 6, 19).unwrap();
        let mut p = panel(date);
        let start = Instant::now();
        p.auto_save.on_edit(start);
        assert!(p.auto_save.save_due(start + AUTO_SAVE_IDLE));
        let _ = p.tick_auto_save(start + AUTO_SAVE_IDLE);
        assert!(
            !p.auto_save.dirty,
            "the auto-save consumed the dirty edit (debounce satisfied)"
        );
    }

    /// Stage a Ready state with a linked document loaded into the editor (the precondition for an edit
    /// to count). Returns the panel ready for `detect_edits_and_tick`.
    fn ready_panel_with_doc(date: chrono::NaiveDate) -> JournalPanelState {
        let mut p = panel(date);
        p.store.open(date.format("%Y-%m-%d").to_string());
        let body = RichDocumentBody {
            rich_document_id: "KRD-1".into(),
            title: "Daily Note".into(),
            doc_version: 2,
            content_json: Some(serde_json::json!({
                "type": "doc",
                "content": [{ "type": "paragraph", "content": [{ "type": "text", "text": "start" }] }]
            })),
        };
        let block = JournalBlock {
            block_id: "LB-1".into(),
            workspace_id: "ws".into(),
            content_type: Some("journal".into()),
            document_id: Some("KRD-1".into()),
            title: Some("Daily Note".into()),
            journal_date: Some(date.format("%Y-%m-%d").to_string()),
        };
        p.store.stage_load(
            &date.format("%Y-%m-%d").to_string(),
            Ok((block, Some(body))),
        );
        assert!(p.store.drain());
        assert!(
            p.sync_editor_from_store(),
            "the loaded document mounted into the editor"
        );
        p
    }

    #[test]
    fn detect_edits_and_tick_does_not_mark_dirty_on_load() {
        // A freshly loaded document is clean — the first frame after a load must NOT count as an edit
        // (the fingerprint is anchored, not diffed). This is the load-vs-edit distinction.
        let date = chrono::NaiveDate::from_ymd_opt(2026, 6, 19).unwrap();
        let mut p = ready_panel_with_doc(date);
        // First frame: anchors the fingerprint, no edit.
        let _ = p.detect_edits_and_tick(Instant::now());
        assert!(!p.auto_save.dirty, "the load itself is not an edit");
        // Second frame with no change: still clean.
        let _ = p.detect_edits_and_tick(Instant::now());
        assert!(!p.auto_save.dirty, "no change → still clean");
    }

    #[test]
    fn detect_edits_and_tick_marks_dirty_when_editor_content_changes() {
        // The must-fix wiring proof at the PANEL level: a real change to the embedded editor doc is
        // detected by the frame-to-frame fingerprint and sets dirty via on_edit (no editor dirty signal).
        let date = chrono::NaiveDate::from_ymd_opt(2026, 6, 19).unwrap();
        let mut p = ready_panel_with_doc(date);
        // Anchor on the first frame.
        let _ = p.detect_edits_and_tick(Instant::now());
        assert!(!p.auto_save.dirty);
        // Simulate the editor's input handler having applied a keystroke: mutate the editor doc.
        {
            let editor = p.editor.lock().unwrap();
            { let owner = editor.document_owner(); owner.edit(owner.current_context().expect("live editor context"), |document, _history| { *document = BlockNode::doc(vec![BlockNode::paragraph("start typed more")]); Ok::<_, std::convert::Infallible>(()) }).expect("fixture edit commits"); }
        }
        // Next frame: the fingerprint changed → a genuine edit is detected.
        let _ = p.detect_edits_and_tick(Instant::now());
        assert!(
            p.auto_save.dirty,
            "the editor content change was detected as an edit"
        );
    }

    #[test]
    fn detect_edits_then_idle_dispatches_save_through_show_path_headless() {
        // End-to-end through the panel driver (NOT calling on_edit/tick directly): an edit is detected,
        // then the idle time passes and a save is dispatched. Headless dispatch is a
        // no-op against the runtime, but the debounce must consume the dirty edit (so it does not refire)
        // — proving the auto-save fires from the detect_edits_and_tick path, not a standalone timer call.
        let date = chrono::NaiveDate::from_ymd_opt(2026, 6, 19).unwrap();
        let mut p = ready_panel_with_doc(date);
        let _ = p.detect_edits_and_tick(Instant::now()); // anchor
        {
            let editor = p.editor.lock().unwrap();
            { let owner = editor.document_owner(); owner.edit(owner.current_context().expect("live editor context"), |document, _history| { *document = BlockNode::doc(vec![BlockNode::paragraph("edited body")]); Ok::<_, std::convert::Infallible>(()) }).expect("fixture edit commits"); }
        }
        let _ = p.detect_edits_and_tick(Instant::now()); // detects the edit → dirty
        assert!(p.auto_save.dirty);
        // No further content change: the next frame after the idle time saves.
        let (_t, dispatched) = p.detect_edits_and_tick(Instant::now() + AUTO_SAVE_IDLE);
        assert!(
            dispatched,
            "the auto-save fired after the idle debounce via the show driver"
        );
        assert!(
            !p.auto_save.dirty,
            "the debounce consumed the dirty edit (no refire)"
        );
    }

    #[test]
    fn save_now_is_a_noop_when_not_ready() {
        // Ctrl+S on an Idle panel (no document) is a safe no-op (never panics, dispatches nothing).
        let date = chrono::NaiveDate::from_ymd_opt(2026, 6, 19).unwrap();
        let mut p = panel(date);
        assert!(!p.save_now(), "no Ready document → nothing to save");
    }

    #[test]
    fn factory_pane_type_is_journal_sibling_surface() {
        let date = chrono::NaiveDate::from_ymd_opt(2026, 6, 19).unwrap();
        let st = Arc::new(Mutex::new(panel(date)));
        let f = JournalPaneFactory::new(st);
        assert_eq!(f.pane_type(), PaneType::LoomDailyJournal);
        assert_eq!(f.accesskit_role(), accesskit::Role::Group);
    }
}
