//! The note editor inside the Journal page. It is no Notes tab, so the shell reaches it here.
use super::*;
use crate::editor_pane_factories::RoutedRichPaneEvent;
use crate::rich_editor::daily_notes::journal_panel::JournalPanelState;

impl HandshakeApp {
    pub(super) fn mounted_journal(&self) -> Option<Arc<Mutex<JournalPanelState>>> {
        self.editor_mounts.secondary.journal_slot.lock().ok().and_then(|slot| slot.clone())
    }

    pub(super) fn journal_editor(&self) -> Option<Arc<Mutex<RichEditorState>>> {
        let journal = self.mounted_journal()?;
        let editor = Arc::clone(&journal.lock().unwrap_or_else(|e| e.into_inner()).editor);
        Some(editor)
    }

    /// Links, tags, embeds and backlinks of the open day ask the backend like those of a note.
    pub(super) fn wire_journal_editor(&self, ctx: &egui::Context, runtime: &tokio::runtime::Handle) {
        let Some(journal) = self.mounted_journal() else { return };
        let mut journal = journal.lock().unwrap_or_else(|e| e.into_inner());
        if journal.wire_editor(runtime, &self.rich_doc_base_url, self.local_account.context.as_ref()) {
            ctx.request_repaint();
        }
    }

    /// What was clicked in the open day: links, tags, backlinks and embeds.
    pub(super) fn take_journal_editor_events(&self) -> Vec<RoutedRichPaneEvent> {
        let Some(journal) = self.mounted_journal() else { return Vec::new() };
        let journal = journal.lock().unwrap_or_else(|e| e.into_inner());
        let events = std::mem::take(
            &mut journal.editor.lock().unwrap_or_else(|e| e.into_inner()).pending_events,
        );
        let pane_id = journal.pane_id().to_string();
        events.into_iter()
            .map(|event| RoutedRichPaneEvent { event, pane_id: pane_id.clone(), document_id: None })
            .collect()
    }

    pub(super) fn shows_journal(&self, pane_id: &PaneId) -> bool {
        self.tab_bar_states
            .get(pane_id)
            .and_then(TabBarState::active)
            .is_some_and(|tab| tab.pane_type == PaneType::LoomDailyJournal)
    }

    /// Save for the Journal page. `false` when another page is active or there is nothing to send.
    pub(super) fn save_active_journal(&self) -> bool {
        let active = self.active_pane.as_ref().is_some_and(|pane| self.shows_journal(pane));
        let Some(journal) = self.mounted_journal().filter(|_| active) else {
            tracing::info!("editor Save requires an active editor target; no-op");
            return false;
        };
        let sent = journal.lock().unwrap_or_else(|e| e.into_inner()).save_now();
        sent
    }
}
