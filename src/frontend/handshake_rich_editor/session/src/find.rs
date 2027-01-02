//! Find and replace in the open note. The find panel and a model ask for the same steps here.

use handshake_rich_editor_find_replace::scanner::FindQuery;
use handshake_rich_editor_find_replace::{replace_all, replace_one, FindReplaceState};

use crate::EditorSession;

impl<V> EditorSession<V> {
    pub fn find_next(&mut self) {
        self.search_again(FindReplaceState::select_next);
    }

    pub fn find_previous(&mut self) {
        self.search_again(FindReplaceState::select_prev);
    }

    /// Changes what is searched for and looks again.
    pub fn change_find_query(&mut self, change: impl FnOnce(&mut FindQuery)) {
        if let Some(panel) = self.find_replace.as_mut() {
            change(&mut panel.query);
        }
        self.search_again(|_| {});
    }

    /// Replaces the active match, or the first when none is active. One undo step.
    pub fn replace_current_match(&mut self) -> bool {
        self.replace_matches(|panel, document, history, selection| {
            let index = panel.active.unwrap_or(0);
            let Some(found) = panel.scan.matches.get(index).cloned() else { return false };
            if !replace_one(document, history, selection, &found, &panel.replacement) {
                return false;
            }
            panel.active = Some(index);
            true
        })
    }

    /// Replaces every match. One undo step.
    pub fn replace_every_match(&mut self) -> bool {
        self.replace_matches(|panel, document, history, selection| {
            let replaced =
                replace_all(document, history, selection, &panel.scan.matches, &panel.replacement) > 0;
            panel.active = None;
            replaced
        })
    }

    fn search_again(&mut self, then: impl FnOnce(&mut FindReplaceState)) {
        let Ok(document) = self.document_snapshot() else { return };
        if let Some(panel) = self.find_replace.as_mut() {
            panel.rescan(&document);
            then(panel);
        }
    }

    fn replace_matches(
        &mut self,
        replace: impl FnOnce(
            &mut FindReplaceState,
            &mut handshake_rich_document_model::node::BlockNode,
            &mut handshake_rich_document_model::history::UndoManager,
            &mut handshake_rich_document_model::selection::Selection,
        ) -> bool,
    ) -> bool {
        let replaced = self
            .edit_once(|document, history, state| {
                let EditorSession { selection, find_replace, .. } = state;
                let Some(panel) = find_replace.as_mut() else { return false };
                // The matches have to be those of the document that is about to change.
                panel.rescan(document);
                let replaced = replace(panel, document, history, selection);
                panel.rescan(document);
                replaced
            })
            .unwrap_or_default();
        if replaced {
            self.keep_pending_undo_separate();
        }
        replaced
    }
}
