//! The lists that open while typing: notes after "[[", tags after "#" and commands after "/".

use handshake_rich_document_model::node::HsLinkNode;
use handshake_rich_document_model::selection::Selection;
use handshake_rich_editor_links::autocomplete::{AutocompleteChoice, ChoiceTarget};
use handshake_rich_editor_links::confirm;
use handshake_rich_editor_links::tag_menu::tag_menu_items;
use handshake_rich_editor_slash_commands::registry::filter_slash_commands;

use crate::EditorSession;

/// A key an open list takes for itself. The command list leaves Tab to the editor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MenuKey {
    Down,
    Up,
    Enter,
    Tab,
    Escape,
}

impl<V> EditorSession<V> {
    /// Opens, refines or closes the lists after input. Only a changed document opens one; a moved caret
    /// refines or closes an open one.
    pub fn refresh_menus(&mut self) {
        let revision = self.document_owner.current_context().ok().map(|context| context.edit_revision);
        self.menus_may_open = revision != self.menus_seen_revision;
        self.menus_seen_revision = revision;
        if !self.handpick_inline_open {
            refresh_autocomplete_trigger(self);
            if !self.handpick_template_open
                && self.wikilink_autocomplete.is_none()
                && !self.slash_menu.as_ref().is_some_and(|menu| menu.prompt_active())
            {
                refresh_slash_trigger(self);
            }
            self.refresh_tag_menu();
        }
        self.menus_may_open = true;
    }

    /// Looks again which list belongs to the text before the caret, after another surface closed.
    pub fn reopen_menus(&mut self) {
        refresh_autocomplete_trigger(self);
        if self.wikilink_autocomplete.is_none() {
            refresh_slash_trigger(self);
        }
        self.refresh_tag_menu();
    }

    pub fn reopen_slash_menu(&mut self) {
        refresh_slash_trigger(self);
    }

    fn refresh_tag_menu(&mut self) {
        if self.wikilink_autocomplete.is_none() && self.slash_menu.is_none() {
            refresh_tag_trigger(self);
        } else {
            self.tag_autocomplete = None;
        }
    }

    /// Drives the list of notes. Returns the row to scroll into sight when the keys chose another one.
    pub fn autocomplete_keys(&mut self, keys: &[MenuKey]) -> Option<(u64, u64, ChoiceTarget)> {
        // Input precedes workspace reset and result delivery. Do not confirm a previous workspace's
        // selection or reveal a row on refresh alone.
        let resetting = self.wikilinks.autocomplete.reset_pending();
        let choosing = keys.iter().any(|key| *key != MenuKey::Escape);
        let rows = if choosing && !resetting {
            self.wikilink_autocomplete
                .as_mut()
                .map(|list| self.wikilinks.autocomplete.choices(list, &self.wikilinks.resolver_index))
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let before = self.wikilinks.autocomplete.selected_choice(&rows).map(|row| row.target.clone());
        for key in keys {
            match key {
                MenuKey::Down | MenuKey::Up => {
                    if let Some(list) = self.wikilink_autocomplete.as_mut() {
                        self.wikilinks.autocomplete.move_choice(list, &rows, *key == MenuKey::Down);
                    }
                }
                MenuKey::Enter | MenuKey::Tab => {
                    let confirmed = self.wikilink_autocomplete.as_ref().and_then(|list| {
                        let row = self.wikilinks.autocomplete.selected_choice(&rows)?;
                        Some((list.leaf_path.clone(), list.trigger_start_char, choice_link(row)))
                    });
                    match confirmed {
                        _ if resetting => {}
                        Some((leaf_path, start, link)) => self.confirm_wikilink(&leaf_path, start, link),
                        // Enter on an empty list closes it.
                        None if rows.is_empty() => self.wikilink_autocomplete = None,
                        None => {}
                    }
                }
                MenuKey::Escape => {
                    let Some(list) = self.wikilink_autocomplete.clone() else { continue };
                    self.edit_with_state(|doc, undo, state| {
                        state.wikilink_autocomplete = None;
                        let caret = caret_char_offset(state);
                        let EditorSession { selection, actor_id, .. } = state;
                        confirm::cancel_wikilink(
                            doc,
                            undo,
                            selection,
                            &list.leaf_path,
                            list.trigger_start_char,
                            caret,
                            actor_id.as_str(),
                        );
                    });
                }
            }
        }
        let list = self.wikilink_autocomplete.as_ref()?;
        let row = self.wikilinks.autocomplete.selected_choice(&rows)?;
        (Some(&row.target) != before.as_ref())
            .then(|| (self.wikilinks.autocomplete.popup_epoch(), list.generation, row.target.clone()))
    }

    /// Puts the chosen note in place of the typed "[[" text. A refused edit leaves the list open.
    pub fn confirm_wikilink(&mut self, leaf_path: &[usize], trigger_start: usize, link: HsLinkNode) {
        match self.replace_trigger(leaf_path, trigger_start, link) {
            Some(true) => self.wikilink_autocomplete = None,
            Some(false) => {
                self.interop_error =
                    Some("Wikilink insertion failed. The popup remains open so you can retry.".to_owned());
            }
            None => {}
        }
    }

    fn replace_trigger(&mut self, leaf_path: &[usize], trigger_start: usize, link: HsLinkNode) -> Option<bool> {
        let caret = caret_char_offset(self);
        self.edit_once(|doc, undo, state| {
            let EditorSession { selection, actor_id, .. } = state;
            confirm::confirm_wikilink(
                doc,
                undo,
                selection,
                leaf_path,
                trigger_start,
                caret,
                link,
                actor_id.as_str(),
            )
        })
    }

    pub fn tag_menu_keys(&mut self, keys: &[MenuKey]) {
        for key in keys {
            match key {
                MenuKey::Down => {
                    if let Some(list) = self.tag_autocomplete.as_mut() {
                        let count = tag_menu_items(&list.query, &self.tag_list).len();
                        list.select_next(count);
                    }
                }
                MenuKey::Up => {
                    if let Some(list) = self.tag_autocomplete.as_mut() {
                        list.select_prev();
                    }
                }
                MenuKey::Enter | MenuKey::Tab => self.commit_selected_tag(),
                // The typed "#" text stays.
                MenuKey::Escape => self.tag_autocomplete = None,
            }
        }
    }

    /// Drives the command list. True when the host has to open the search for code symbols.
    #[must_use]
    pub fn slash_menu_keys(&mut self, keys: &[MenuKey]) -> bool {
        let mut decided = None;
        for key in keys {
            let Some(menu) = self.slash_menu.as_mut() else { continue };
            let last = filter_slash_commands(&menu.filter).len().checked_sub(1);
            match (key, last) {
                (MenuKey::Down, Some(last)) => menu.selected = menu.selected.saturating_add(1).min(last),
                (MenuKey::Up, Some(last)) => menu.selected = menu.selected.min(last).saturating_sub(1),
                (MenuKey::Enter, Some(last)) => decided = Some(Some(menu.selected.min(last))),
                (MenuKey::Enter, None) | (MenuKey::Escape, _) => decided = Some(None),
                _ => {}
            }
        }
        match decided {
            Some(Some(index)) => execute_slash_selection(self, index),
            Some(None) => {
                // The typed "/" stays.
                self.slash_menu = None;
                self.slash_menu_opened_explicitly = false;
                false
            }
            None => false,
        }
    }

    /// Runs a command of the list. True when the host has to open the search for code symbols.
    #[must_use]
    pub fn run_slash_command(&mut self, filtered_index: usize) -> bool {
        execute_slash_selection(self, filtered_index)
    }

    /// Records a command that was asked for by name, or says that it changed nothing.
    pub fn finish_direct_slash_payload(&mut self, before: serde_json::Value, changed: bool) {
        finish_direct_slash_payload(self, before, changed)
    }

    /// WP-KERNEL-012 MT-058: commit the currently-selected inline-tag menu row (or, when the menu has no
    /// rows but the query is a valid tag, the free-typed tag) as a `Child::HsLink(ref_kind="tag")` atom
    /// at the `#` trigger span, then close the menu. Reuses the EXISTING `confirm_wikilink` insert (the
    /// `[[` confirm path) so the tag atom round-trips `content_json` and the caret lands after the chip.
    /// A no-op when the resolved tag identity is empty (a bare `#` — never committed).
    pub fn commit_selected_tag(&mut self) {
        use handshake_rich_editor_links::tag_menu::{menu_item_to_hs_link, TagMenuItem};

        let Some(ac) = self.tag_autocomplete.as_ref() else {
            return;
        };
        let items = tag_menu_items(&ac.query, &self.tag_list);
        // The selected row, or — when the list is empty (no existing match + an empty/invalid query) —
        // a free-typed tag from the raw query (so Enter on a typed `#wip` with no list still commits).
        let chosen: Option<TagMenuItem> = items.get(ac.selected).cloned().or_else(|| {
            let q = ac.query.trim();
            if q.is_empty() {
                None
            } else {
                Some(TagMenuItem::new_tag(q))
            }
        });
        let Some(item) = chosen else {
            // Nothing to commit (empty query, no rows): just close the menu, leave the `#` as text.
            self.tag_autocomplete = None;
            return;
        };
        let link = menu_item_to_hs_link(&item);
        // A bare `#` (empty canonical) is never committed (the atom would be identity-less).
        if link.ref_value.is_empty() {
            self.tag_autocomplete = None;
            return;
        }
        let leaf_path = ac.leaf_path.clone();
        let trigger_start = ac.trigger_start_char;
        match self.replace_trigger(&leaf_path, trigger_start, link) {
            Some(true) => self.tag_autocomplete = None,
            Some(false) => {
                self.interop_error = Some("Tag insertion failed. The popup remains open so you can retry.".to_owned());
            }
            None => {}
        }
    }
}

/// Navigation and click confirmation insert the same routing identity and canonical title.
pub fn choice_link(row: &AutocompleteChoice) -> handshake_rich_document_model::node::HsLinkNode {
    let mut link = handshake_rich_document_model::node::HsLinkNode::new(
        row.target.0.clone(),
        row.target.1.clone(),
        row.title.clone(),
    );
    if row.resolved_note {
        link.resolved = true;
    }
    link
}

/// Re-detect the `[[` autocomplete trigger from the caret's current text-before-caret. Opens the
/// popup when a new open trigger appears, updates the query (debounce/generation) when it refines,
/// and closes the popup when the caret leaves the open token (`]]` typed, or the trigger gone).
fn refresh_autocomplete_trigger<V>(state: &mut EditorSession<V>) {
    use handshake_rich_editor_links::autocomplete::AutocompleteState;
    use handshake_wikilink_semantics::parser::legacy_native::open_wikilink_query;

    // The caret's text leaf + the text before the caret within it.
    let Some((leaf_path, before)) = caret_text_before(state) else {
        state.wikilink_autocomplete = None; // no text caret -> no popup.
        return;
    };
    match open_wikilink_query(&before) {
        Some((trigger_start_char, query)) => {
            match state.wikilink_autocomplete.as_mut() {
                // Same open token in the same leaf -> update the query (debounce + generation).
                Some(ac)
                    if ac.leaf_path == leaf_path
                        && ac.trigger_start_char == trigger_start_char =>
                {
                    ac.set_query(query);
                }
                // A new/relocated trigger -> open a fresh popup.
                _ if !state.menus_may_open => state.wikilink_autocomplete = None,
                _ => {
                    state.wikilinks.autocomplete.begin_popup();
                    state.wikilink_autocomplete = Some(AutocompleteState::open(
                        trigger_start_char,
                        leaf_path,
                        query,
                    ));
                }
            }
        }
        // No open trigger before the caret -> close the popup.
        None => state.wikilink_autocomplete = None,
    }
}

/// The caret's text leaf path + the text before the caret within that leaf (for `[[` trigger
/// detection). Returns `None` when the selection is not a text caret resolving to a text leaf.
fn caret_text_before<V>(state: &EditorSession<V>) -> Option<(Vec<usize>, String)> {
    let Selection::Text { head, .. } = &state.selection else {
        return None;
    };
    let (leaf_idx, block_path) = head.path.split_last()?;
    let document = state.document_snapshot().ok()?;
    let mut node = &document;
    for &idx in block_path {
        node = node.children.get(idx)?.as_block()?;
    }
    let leaf = node.children.get(*leaf_idx)?.as_text()?;
    let before = leaf.text.slice_chars(0, head.char_offset);
    Some((head.path.clone(), before))
}

/// WP-KERNEL-012 MT-058: re-detect the inline-tag `#` trigger from the caret's text-before-caret.
/// Opens the tag menu when a new open `#` trigger appears at a word boundary, updates the live filter
/// when the body refines, and closes the menu when the caret leaves the open token (a space / non-tag
/// char typed after the body, the `#` deleted, or the trigger gone). Mirrors
/// [`refresh_autocomplete_trigger`] for `[[`, using the egui-free
/// [`handshake_rich_editor_links::tags::open_tag_query`] detector (parser.rs stays AccessKit/egui-free,
/// AC-007). Byte-safe on multi-byte UTF-8 (the parser walks chars — RISK-003 / MC-003).
fn refresh_tag_trigger<V>(state: &mut EditorSession<V>) {
    use handshake_rich_editor_links::{tag_menu::TagAutocompleteState, tags::open_tag_query};

    let Some((leaf_path, before)) = caret_text_before(state) else {
        state.tag_autocomplete = None; // no text caret -> no menu.
        return;
    };
    match open_tag_query(&before) {
        Some((trigger_start_char, query)) => {
            match state.tag_autocomplete.as_mut() {
                // Same open token in the same leaf -> update the live filter (selection resets).
                Some(ac)
                    if ac.leaf_path == leaf_path
                        && ac.trigger_start_char == trigger_start_char =>
                {
                    ac.set_query(query);
                }
                // A new/relocated trigger -> open a fresh menu.
                _ if !state.menus_may_open => state.tag_autocomplete = None,
                _ => {
                    state.tag_autocomplete = Some(TagAutocompleteState::open(
                        trigger_start_char,
                        leaf_path,
                        query,
                    ));
                }
            }
        }
        // No open trigger before the caret -> close the menu.
        None => state.tag_autocomplete = None,
    }
}

/// The caret's in-leaf char offset (the head's `char_offset`), or 0 for a non-text selection.
fn caret_char_offset<V>(state: &EditorSession<V>) -> usize {
    match &state.selection {
        Selection::Text { head, .. } => head.char_offset,
        Selection::Node { .. } => 0,
    }
}

/// MT-016: execute the slash command at `filtered_index` into the CURRENTLY filtered list, via the
/// executor. Translates the executor outcome into editor state: `Done` closes the menu;
/// `OpenPrompt` keeps the menu open carrying the prompt (the list hides, the modal shows);
/// `OpenWikilinkAutocomplete` closes the menu (the autocomplete refresh then opens the popup).
///
/// WP-KERNEL-012 MT-035 (wave-2 remediation): the WHOLE execution is snapshotted `(before, after)`
/// and queued on `pending_bus_undo` when the doc actually changed, so a `Done` outcome
/// (SetBlock / InsertNode / InsertTemplate — e.g. `/divider`) lands on the MT-035 unified undo bus
/// exactly like the prompt-confirm path. Both call sites — the popup Enter (input phase, BEFORE the
/// frame's `doc_before` capture) and the menu-row click (render phase, AFTER the frame-input diff)
/// — run where the frame diff cannot see them, so without this pair a real Ctrl+Z could not revert
/// a slash-inserted block. The diff-gated push also covers the transactional trigger-text removal
/// the deferred outcomes (OpenPrompt / OpenWikilinkAutocomplete / OpenCodeSymbolSearch) perform at
/// execute time (the same invisible-mutation class); a no-op execution pushes nothing.
fn execute_slash_selection<V>(state: &mut EditorSession<V>, filtered_index: usize) -> bool {
    use handshake_rich_editor_slash_commands::executor::{
        execute_slash_command, execute_slash_command_without_trigger, SlashExecContext,
        SlashExecOutcome,
    };
    use handshake_rich_editor_slash_commands::registry::filter_slash_commands;

    let Some(menu) = state.slash_menu.clone() else {
        return false;
    };
    let filtered = filter_slash_commands(&menu.filter);
    let Some(cmd) = filtered.get(filtered_index).copied() else {
        state.slash_menu = None;
        state.slash_menu_opened_explicitly = false;
        return false;
    };
    let opened_explicitly = state.slash_menu_opened_explicitly;
    let before =
        handshake_rich_document_model::doc_json::to_content_json_value(&state.document_snapshot().expect("live rich document"));
    let outcome = { state.edit_with_state(|doc, undo, state| {
        let EditorSession {
            selection,
            actor_id,
            ..
        } = state;
        let mut ctx = SlashExecContext {
            doc,
            history: undo,
            selection,
            actor_id: actor_id.as_str(),
        };
        if opened_explicitly {
            execute_slash_command_without_trigger(&mut ctx, &menu, cmd)
        } else {
            execute_slash_command(&mut ctx, &menu, cmd)
        }
    }).unwrap_or(SlashExecOutcome::Done { changed: false }) };
    let after = handshake_rich_document_model::doc_json::to_content_json_value(&state.document_snapshot().expect("live rich document"));
    if after != before {
        state.pending_bus_undo.push((before, after));
    }
    match outcome {
        SlashExecOutcome::Done { .. } => {
            state.slash_menu = None;
            state.slash_menu_opened_explicitly = false;
        }
        SlashExecOutcome::OpenPrompt(prompt) => {
            // Keep the menu open carrying the prompt; the list hides and the modal renders.
            if let Some(m) = state.slash_menu.as_mut() {
                m.prompt = Some(prompt);
            }
        }
        SlashExecOutcome::OpenWikilinkAutocomplete => {
            // The `[[` was inserted; close the slash menu and let the autocomplete refresh take it.
            state.slash_menu = None;
            state.slash_menu_opened_explicitly = false;
        }
        SlashExecOutcome::OpenCodeSymbolSearch => {
            // MT-034: close the slash menu and open the code-symbol search dialog (scoped to the
            // editor's code-ref workspace + runtime context). The dialog renders next frame; on
            // select it inserts a `code` hsLink atom at the caret (where the `/code-ref` was).
            state.slash_menu = None;
            state.slash_menu_opened_explicitly = false;
            return true;
        }
    }
    false
}

/// MT-016: re-detect the `/` slash-command trigger from the caret's text-before-caret. Opens the
/// menu when a new open `/` trigger appears (at a blank-line start or after whitespace, never inside
/// a URL/path — RISK-1/MC-001), updates the filter when it refines, and closes the menu when the
/// trigger is gone (the `/` was backspaced, a space ended the token, or the caret moved out).
fn refresh_slash_trigger<V>(state: &mut EditorSession<V>) {
    use handshake_rich_editor_slash_commands::{
        caret_char_offset, caret_leaf_text, open_slash_trigger, SlashMenuState,
    };

    // Toolbar/AccessKit opening deliberately does not insert a `/` character. Its menu is closed by
    // execute/cancel, not by the detector that owns only document-authored slash tokens.
    if state.slash_menu_opened_explicitly {
        return;
    }

    let Ok(document) = state.document_snapshot() else {
        state.slash_menu = None;
        return;
    };
    // The caret's leaf text + the caret's char offset within it.
    let (Some((leaf_path, leaf_text)), Some(caret_char)) = (
        caret_leaf_text(&document, &state.selection),
        caret_char_offset(&state.selection),
    ) else {
        state.slash_menu = None; // no text caret -> no menu.
        return;
    };
    // A prompt modal owns the input — never touch the menu while one is up.
    let prompt_active = state.slash_menu.as_ref().is_some_and(|m| m.prompt_active());
    if prompt_active {
        return;
    }
    match open_slash_trigger(&leaf_text, caret_char) {
        Some((trigger_char, filter)) => {
            // Is the existing menu the SAME open token (same leaf + trigger char)?
            let same_token = state.slash_menu.as_ref().is_some_and(|m| {
                m.trigger_leaf_path == leaf_path && m.trigger_char == trigger_char
            });
            if same_token {
                // Refine the filter in place (reset the selection on a change).
                if let Some(menu) = state.slash_menu.as_mut() {
                    if menu.filter != filter {
                        menu.filter = filter;
                        menu.selected = 0;
                    }
                }
            } else if !state.menus_may_open {
                state.slash_menu = None;
            } else {
                // A new/relocated trigger -> open a fresh menu.
                let mut menu = SlashMenuState::open(leaf_path, trigger_char);
                menu.filter = filter;
                state.slash_menu = Some(menu);
                state.slash_menu_opened_explicitly = false;
            }
        }
        // No open trigger -> close the menu.
        None => state.slash_menu = None,
    }
}

/// Complete a direct slash payload mutation on the same save/draft/unified-undo surfaces as an
/// operator-selected slash command. A rejected model insertion is surfaced, never reported dirty.
fn finish_direct_slash_payload<V>(
    state: &mut EditorSession<V>,
    before: serde_json::Value,
    changed: bool,
) {
    let after = handshake_rich_document_model::doc_json::to_content_json_value(&state.document_snapshot().expect("live rich document"));
    if !changed || after == before {
        state.interop_error = Some(
            "insert-slash-command could not insert at the current rich-editor selection"
                .to_owned(),
        );
        return;
    }
    state.pending_bus_undo.push((before, after));
    state.mark_document_dirty();
    let document = state.document_snapshot().expect("live rich document");
    if let Some(find_replace) = state.find_replace.as_mut() {
        find_replace.rescan(&document);
    }
    state.interop_error = None;
}
