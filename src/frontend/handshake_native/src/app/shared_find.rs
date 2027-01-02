//! The search text that the code file and the note in front share.

use handshake_app_state_shared_find::{Effect, Seen, Surface};

use super::*;

impl HandshakeApp {
    /// Edit > Find. The other editor follows in [`Self::drive_shared_find`].
    pub(super) fn open_find(&mut self, ctx: &egui::Context, target: ActiveEditorTarget) -> bool {
        match target {
            ActiveEditorTarget::Code => self.active_mounted_code_panel().open_find(false),
            ActiveEditorTarget::Rich => {
                if let Ok(mut note) = self.active_rich_state().lock() {
                    note.open_find_replace_for_host(false);
                }
            }
        }
        ctx.request_repaint();
        true
    }

    /// Edit > Find in Files: the page that searches the whole workspace; the note in front looks for the
    /// same text.
    pub(super) fn open_find_in_files(&mut self, ctx: &egui::Context, replace: bool) -> bool {
        let has_editor = self.active_editor_target(ctx).is_some();
        let note = self.active_rich_state();
        let opened = self.open_content_on_active_pane(PaneType::FindInFiles, None);
        if opened && has_editor {
            if let Ok(mut note) = note.lock() {
                note.open_find_replace_passive(replace);
            }
            self.shared_find.open();
        }
        ctx.request_repaint();
        opened
    }

    /// After the panes were drawn, so that what was typed in this frame counts.
    pub(super) fn drive_shared_find(&mut self, ctx: &egui::Context) {
        let front = self.panes.active.as_ref().and_then(|pane| self.pane_type_for(pane));
        let active = if front == Some(PaneType::FindInFiles) {
            Surface::Files
        } else {
            match self.active_editor_target(ctx) {
                Some(ActiveEditorTarget::Code) => Surface::Code,
                Some(ActiveEditorTarget::Rich) => Surface::Note,
                None => return,
            }
        };
        let code = self.active_mounted_code_panel();
        let code_text = code.find_state().map(|find| find.query.pattern);
        let note = self.active_rich_state();
        let Ok(mut note) = note.lock() else {
            ctx.request_repaint();
            return;
        };
        let note_text = note.find_replace.as_ref().map(|find| find.query.pattern.clone());
        let files_text = self.find_in_files_state.lock().ok().and_then(|pages| {
            let page = self.panes.active.as_ref().and_then(|pane| pages.get(pane));
            page.map(|page| page.query.clone())
        });
        let effect = self.shared_find.update(Seen {
            active,
            code: code_text.as_deref(),
            note: note_text.as_deref(),
            files: files_text.as_deref(),
        });
        match effect {
            None => return,
            Some(Effect::Code(text)) => {
                if code_text.is_none() {
                    code.open_find_passive(false);
                }
                code.set_find_query(text);
            }
            Some(Effect::Note(text)) => {
                if note.find_replace.is_none() {
                    note.open_find_replace_passive(false);
                }
                let Ok(document) = note.with_document(Clone::clone) else {
                    return;
                };
                if let Some(find) = note.find_replace.as_mut() {
                    find.query.pattern = text;
                    find.rescan(&document);
                }
            }
            Some(Effect::CloseBoth) => {
                code.close_find();
                note.find_replace = None;
            }
        }
        ctx.request_repaint();
    }
}
