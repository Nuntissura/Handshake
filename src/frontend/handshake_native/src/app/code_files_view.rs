//! The screen side of code files: it joins the toolkit-free logic of `code_documents` to the tabs and
//! draws the questions. No file is read or written on the drawing thread.
use super::code_documents::{self as documents, Baseline, Baselines, OnDisk, Seen, Stamp, Watch};
use super::*;

const LOOK_EVERY: std::time::Duration = std::time::Duration::from_secs(1);

/// Key, the baseline the look was made against, and what was found.
type Looked = Vec<(String, std::path::PathBuf, Option<documents::Hash>, Option<(Stamp, OnDisk)>)>;

#[derive(Default)]
pub(super) struct CodeFiles {
    pub(super) baselines: Baselines,
    /// Forms of the reads under way, by load generation; they count once a tab shows that read.
    pub(super) loading: Arc<Mutex<HashMap<u64, Baseline>>>,
    pub(super) watch: Watch,
    looking: bool,
    looked: Arc<Mutex<Option<Looked>>>,
    last_look: Option<std::time::Instant>,
    pub(super) unsaved: super::code_recovery_view::UnsavedCode,
    pub(super) explorer: super::code_explorer_view::Explorer,
    pub(super) index: super::code_index_view::CodeIndex,
}

impl CodeFiles {
    /// The document is closed: nothing of it is kept here.
    pub(super) fn forget(&mut self, key: &str) {
        self.baselines.remove(key);
        self.watch.forget(key);
    }
}

#[derive(Clone, Copy)]
enum ConflictChoice {
    KeepMine,
    TakeTheirs,
    Compare,
    Later,
}

/// A button with a stable address for people's tools and models.
pub(super) fn named_button(ui: &mut egui::Ui, enabled: bool, label: &str, author_id: &str) -> egui::Response {
    let button = ui.add_enabled(enabled, egui::Button::new(label));
    ui.ctx().accesskit_node_builder(button.id, |node| {
        node.set_role(egui::accesskit::Role::Button);
        node.set_author_id(author_id.to_owned());
    });
    button
}

pub(super) fn is_dirty(panel: &CodeEditorPanel) -> bool {
    panel.saved_buffer_version() != panel.buffer_version_for_test()
}

impl HandshakeApp {
    /// The code document with this key, and the content id its tabs carry.
    pub(super) fn code_panel_for_key(&self, key: &str) -> Option<(String, Arc<CodeEditorPanel>)> {
        let store = &self.editor_mounts.code_documents;
        if store.contains(key) {
            return Some((key.to_owned(), store.panel_for_content_id(Some(key))));
        }
        let base = store.base_panel();
        let path = base.file_path();
        (!path.trim().is_empty() && code_document_key(std::path::Path::new(&path)) == key)
            .then(|| (String::new(), base))
    }

    pub(super) fn drive_code_files(&mut self, ctx: &egui::Context) {
        if self.capturing_snapshot {
            return;
        }
        self.restore_unsaved_code(ctx);
        self.apply_looked(ctx);
        self.look_at_open_files(ctx);
        self.drive_conflict_dialog(ctx);
        self.drive_code_explorer(ctx);
        self.drive_code_index(ctx);
        self.keep_unsaved_code(Some(ctx), false);
    }

    /// Look once a second whether another program changed an open file.
    fn look_at_open_files(&mut self, ctx: &egui::Context) {
        if self.code_files.baselines.is_empty() {
            return;
        }
        ctx.request_repaint_after(LOOK_EVERY);
        if self.code_files.looking || self.code_files.last_look.is_some_and(|last| last.elapsed() < LOOK_EVERY) {
            return;
        }
        let Some(runtime) = self.runtime_handle.clone() else { return };
        self.code_files.last_look = Some(std::time::Instant::now());
        let mut wanted = Vec::new();
        for (content_id, panel) in self.editor_mounts.code_documents.document_panels() {
            let path = panel.file_path();
            if path.trim().is_empty() {
                continue;
            }
            let path = std::path::PathBuf::from(path);
            let key = if content_id.is_empty() { code_document_key(&path) } else { content_id };
            let Some(baseline) = self.code_files.baselines.get(&key) else { continue };
            if !self.code_document_saves_in_flight.contains(&key) {
                wanted.push((key.clone(), path, baseline.hash, self.code_files.watch.stamps.get(&key).copied()));
            }
        }
        if wanted.is_empty() {
            return;
        }
        self.code_files.looking = true;
        let cell = Arc::clone(&self.code_files.looked);
        let wake = ctx.clone();
        runtime.spawn_blocking(move || {
            let mut changed = false;
            let looked: Looked = wanted
                .into_iter()
                .map(|(key, path, hash, seen)| {
                    let found = documents::look(&path, seen);
                    changed |= found.is_some();
                    (key, path, hash, found)
                })
                .collect();
            *cell.lock().unwrap_or_else(|error| error.into_inner()) = Some(looked);
            if changed {
                wake.request_repaint();
            }
        });
    }

    fn apply_looked(&mut self, ctx: &egui::Context) {
        let looked = self.code_files.looked.lock().unwrap_or_else(|error| error.into_inner()).take();
        let Some(looked) = looked else { return };
        self.code_files.looking = false;
        for (key, path, looked_against, found) in looked {
            let Some((stamp, disk)) = found else { continue };
            let (Some((_, panel)), Some(baseline)) =
                (self.code_panel_for_key(&key), self.code_files.baselines.get(&key))
            else {
                continue;
            };
            // A save since the look makes it old news.
            if baseline.hash != looked_against || self.code_document_saves_in_flight.contains(&key) {
                continue;
            }
            self.code_files.watch.stamps.insert(key.clone(), stamp);
            match self.code_files.watch.seen(&key, &path, disk, baseline, is_dirty(&panel)) {
                Seen::Reload(text) => {
                    panel.replace_text_from_disk(&text.text);
                    self.code_files.baselines.set(&key, text.form);
                    self.quick_switcher_nav_status =
                        Some(format!("Reloaded {}: it changed outside Handshake", documents::plain(&path)));
                    ctx.request_repaint();
                }
                Seen::Gone => {
                    self.quick_switcher_nav_status = Some(format!(
                        "{} was deleted or moved outside Handshake. Its tab still has the text.",
                        documents::plain(&path)
                    ));
                }
                Seen::Ask | Seen::Nothing => {}
            }
        }
    }

    fn drive_conflict_dialog(&mut self, ctx: &egui::Context) {
        let Some(conflict) = self.code_files.watch.conflicts.first() else { return };
        let (key, path, theirs) = (conflict.key.clone(), conflict.path.clone(), conflict.theirs.clone());
        let Some((content_id, panel)) = self.code_panel_for_key(&key) else {
            self.code_files.watch.forget(&key);
            return;
        };
        let message = match &theirs {
            None => format!("{} was changed outside Handshake. Reading it now.", documents::plain(&path)),
            Some(OnDisk::Text(_)) => format!(
                "{} was changed outside Handshake. Nothing is written until you choose.\n\
                 Compare shows the file on the left and your text on the right.",
                documents::plain(&path)
            ),
            Some(OnDisk::Gone) => format!(
                "{} was deleted or moved outside Handshake. Keep mine writes your text there again.",
                documents::plain(&path)
            ),
            Some(OnDisk::Other { why, .. }) => {
                format!("{} was changed outside Handshake. {why}", documents::plain(&path))
            }
        };
        let is_text = matches!(theirs, Some(OnDisk::Text(_)));
        let mut choice = None;
        let id = egui::Id::new("code-conflict-dialog");
        centred(ctx, egui::Window::new("File changed outside Handshake")).id(id).collapsible(false).resizable(false).show(ctx, |ui| {
            ui.ctx().accesskit_node_builder(id, |node| {
                node.set_role(egui::accesskit::Role::Dialog);
                node.set_author_id("code-conflict.dialog".to_owned());
                node.set_value(message.clone());
            });
            ui.label(&message);
            ui.horizontal(|ui| {
                for (enabled, label, name, answer) in [
                    (theirs.is_some(), "Keep mine", "keep-mine", ConflictChoice::KeepMine),
                    (is_text, "Take the file's version", "take-file", ConflictChoice::TakeTheirs),
                    (is_text, "Compare", "compare", ConflictChoice::Compare),
                    (true, "Decide later", "later", ConflictChoice::Later),
                ] {
                    if named_button(ui, enabled, label, &format!("code-conflict.{name}")).clicked() {
                        choice = Some(answer);
                    }
                }
            });
        });
        let Some(choice) = choice else { return };
        ctx.request_repaint();
        match (choice, theirs) {
            (ConflictChoice::KeepMine, Some(theirs)) => {
                if let Some(baseline) = self.code_files.baselines.get(&key) {
                    self.code_files.baselines.set(&key, Baseline { hash: theirs.hash(), ..baseline });
                    self.code_files.watch.take(&key);
                    self.begin_code_document_save(&content_id, panel, ctx);
                }
            }
            (ConflictChoice::TakeTheirs, Some(OnDisk::Text(text))) => {
                panel.replace_text_from_disk(&text.text);
                self.code_files.baselines.set(&key, text.form);
                self.code_files.watch.take(&key);
                self.quick_switcher_nav_status =
                    Some(format!("Took the file's version of {}. Undo brings your text back.", documents::plain(&path)));
            }
            (ConflictChoice::Compare, Some(OnDisk::Text(text))) => {
                let extension = path.extension().and_then(|value| value.to_str()).unwrap_or_default();
                let file = crate::code_editor::TextBuffer::new(&text.text);
                let mine = crate::code_editor::TextBuffer::new(&panel.buffer().to_string());
                self.open_diff(file, mine, extension);
            }
            (ConflictChoice::Later, _) => self.code_files.watch.later(&key),
            _ => {}
        }
    }
}
