//! Opening a place in code from another document: looks a symbol up in the index, reads the file, and shows the place.

use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc};

use handshake_app_state_document_lifecycle::code_opening::{Front, Latest, Origin, Sources};
use handshake_app_state_document_lifecycle::code_path;
use handshake_code_editor_files::DiskText;

use super::{CodeEditorPanel, HandshakeApp, PaneId, PaneType, DEFAULT_PROJECT_ID};
use crate::code_editor::code_nav::CodeNavClient;
use crate::interop::cross_ref::{resolve_code_ref_with_workspace, CodeRef, CrossRefError};
use crate::quick_switcher::NavDispatchOutcome;

pub(super) struct CodeOpening {
    pub(super) client: CodeNavClient,
    pub(super) sources: Sources,
    front: Front,
    reads: Latest<Read>,
    lookups: Latest<Lookup>,
    sender: mpsc::Sender<Answer>,
    answers: mpsc::Receiver<Answer>,
}

/// The index knows the target file as this source of this workspace.
struct Source {
    workspace: String,
    id: String,
}

struct Read {
    target: String,
    path: PathBuf,
    place: Place,
    front: u64,
    source: Option<Source>,
    keep_origin: bool,
}

#[derive(Clone, Copy)]
struct Place {
    line: usize,
    byte: Option<usize>,
}

struct Lookup {
    symbol: String,
    workspace: String,
    source_file: String,
    source_panel: Arc<CodeEditorPanel>,
    byte: Option<usize>,
    keep_origin: bool,
    /// The note with the clicked link, as pane and document. Code is in front by the time the answer comes.
    note: Option<(String, Option<String>)>,
}

enum Answer {
    Read { origin: Origin, number: u64, text: Result<DiskText, String> },
    Lookup { origin: Origin, number: u64, found: Result<CodeRef, CrossRefError> },
}

impl CodeOpening {
    pub(super) fn new(client: CodeNavClient) -> Self {
        let (sender, answers) = mpsc::channel();
        Self {
            client,
            sources: Sources::default(),
            front: Front::default(),
            reads: Latest::default(),
            lookups: Latest::default(),
            sender,
            answers,
        }
    }
}

fn show_place(panel: &CodeEditorPanel, place: Place) {
    match place.byte {
        Some(byte) => panel.navigate_to_byte_offset(byte),
        None => panel.navigate_to_line(place.line),
    }
}

fn is_file_address(path: &Path) -> bool {
    path.is_absolute()
        || path.to_string_lossy().get(..7).is_some_and(|start| start.eq_ignore_ascii_case("file://"))
}

/// The index stores a path from the root of the repository, the editor a whole one.
fn is_same_file(mounted: &str, indexed: &str) -> bool {
    let normal = |path: &str| {
        let path = path.replace('\\', "/");
        if cfg!(windows) { path.to_ascii_lowercase() } else { path }
    };
    let (mounted, indexed) = (normal(mounted), normal(indexed));
    mounted == indexed || mounted.ends_with(&format!("/{indexed}"))
}

impl HandshakeApp {
    pub(super) fn note_code_in_front(&mut self) {
        let (document, _) = self.active_code_panel_and_content_id();
        self.code_opening.front.shows(Origin { pane: self.panes.active.clone(), document });
    }

    fn origin_is_still_in_front(&self, origin: &Origin, front: u64) -> bool {
        let tab_is_current = origin.pane.as_ref().is_none_or(|pane| {
            self.panes.bars.get(pane).and_then(|bar| bar.active()).is_some_and(|tab| {
                let id = tab.content_id.as_deref().unwrap_or_default();
                let mounted = if self.editor_mounts.code_documents.contains(id) { id } else { "" };
                matches!(tab.pane_type, PaneType::CodeSymbol) && mounted == origin.document
            })
        });
        if origin.pane.as_ref().is_some_and(|pane| self.popout_manager.is_popped_out(pane)) {
            return tab_is_current;
        }
        tab_is_current
            && (origin.pane.is_none() || self.panes.active.is_none() || origin.pane == self.panes.active)
            && self.active_code_panel_and_content_id().0 == origin.document
            && front == self.code_opening.front.count()
    }

    /// Jumps that the code documents asked for. `only` are the documents in windows of their own.
    pub(super) fn follow_code_jumps(
        &mut self,
        ctx: &egui::Context,
        only: Option<&std::collections::HashSet<String>>,
    ) {
        for (document, panel) in self.editor_mounts.code_documents.document_panels() {
            if only.is_some_and(|only| !only.contains(&document)) || !self.is_code_document_open(&document) {
                continue;
            }
            let Some((jump, pane)) = panel.take_pending_cross_file_jump_with_origin() else { continue };
            // The jump came from this panel, so its own pane is the origin, whatever has the focus.
            let pane = pane
                .or_else(|| self.pane_for_active_code_content_id(&document))
                .or_else(|| self.panes.active.clone());
            let place = Place { line: jump.position.line, byte: None };
            self.open_code_target(Origin { pane, document }, panel, &jump.file_path, place, None, false, ctx);
            ctx.request_repaint();
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn open_code_target(
        &mut self,
        origin: Origin,
        source_panel: Arc<CodeEditorPanel>,
        file: &Path,
        place: Place,
        source: Option<Source>,
        keep_origin: bool,
        ctx: &egui::Context,
    ) {
        self.note_code_in_front();
        let front = self.code_opening.front.count();
        if !keep_origin && !self.origin_is_still_in_front(&origin, front) {
            tracing::debug!(document = %origin.document, "a jump from code that is not in front is left out");
            return;
        }
        // Even a jump within the file replaces the read that is on its way for this origin.
        self.code_opening.reads.cancel(&origin);
        let source_file = source_panel.file_path();
        // The index may name a source that is no file here: then the line is in the code that is shown.
        if !is_file_address(file) && !Path::new(&source_file).is_file() {
            show_place(&source_panel, place);
            self.quick_switcher_nav_status = None;
            return;
        }
        let path = match code_path::navigation_target(file, &source_file, &self.active_workspace_root_text()) {
            Ok(path) => path,
            Err(error) => {
                self.quick_switcher_nav_status = Some(format!("Code navigation failed: {error}"));
                return;
            }
        };
        let target = code_path::key(&path);
        let is_source = code_path::key(Path::new(&source_file)) == target;
        if is_source || self.editor_mounts.code_documents.contains(&target) {
            if let Some(source) = source {
                self.code_opening.sources.set(&source.workspace, &target, &source.id);
            }
            if is_source {
                show_place(&source_panel, place);
            } else {
                let panel = self.editor_mounts.code_documents.panel_for_content_id(Some(&target));
                self.show_opened_code(origin.pane, target, &path, &panel, place);
            }
            self.quick_switcher_nav_status = None;
            return;
        }
        let read = Read { target, path: path.clone(), place, front, source, keep_origin };
        let number = self.code_opening.reads.ask(origin.clone(), read);
        let (sender, wake) = (self.code_opening.sender.clone(), ctx.clone());
        self.any_runtime().spawn_blocking(move || {
            let text = handshake_code_editor_files::read_text_file(&path);
            let _ = sender.send(Answer::Read { origin, number, text });
            wake.request_repaint();
        });
    }

    fn show_opened_code(
        &mut self,
        pane: Option<PaneId>,
        target: String,
        path: &Path,
        panel: &CodeEditorPanel,
        place: Place,
    ) {
        show_place(panel, place);
        let _ = self.open_code_document_tab_on_origin(pane, target, &code_path::label(path));
        // The source panel got the focus when the jump began.
        panel.request_text_focus();
    }

    pub(super) fn take_opened_code(&mut self, ctx: &egui::Context) {
        let answers: Vec<_> = self.code_opening.answers.try_iter().collect();
        for answer in answers {
            match answer {
                Answer::Read { origin, number, text } => {
                    if let Some(read) = self.code_opening.reads.answered(&origin, number) {
                        self.show_read_code(origin, read, text);
                    }
                }
                Answer::Lookup { origin, number, found } => {
                    if let Some(lookup) = self.code_opening.lookups.answered(&origin, number) {
                        self.follow_lookup(origin, lookup, found, ctx);
                        ctx.request_repaint();
                    }
                }
            }
        }
    }

    fn show_read_code(&mut self, origin: Origin, read: Read, text: Result<DiskText, String>) {
        if !read.keep_origin && !self.origin_is_still_in_front(&origin, read.front) {
            tracing::debug!(target = %read.target, "the person went elsewhere before the file was read");
            return;
        }
        let Read { target, path, place, source, .. } = read;
        let disk = match text {
            Ok(disk) => disk,
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "a file with code was not read");
                self.quick_switcher_nav_status =
                    Some(format!("Code navigation failed for {}: {error}", path.display()));
                return;
            }
        };
        let fresh = !self.editor_mounts.code_documents.contains(&target);
        let panel = self.editor_mounts.code_documents.insert_loaded_document(target.clone(), &path, &disk.text);
        if fresh {
            self.code_files.forget(&target);
            self.code_files.baselines.set(&target, disk.form);
        }
        if let Some(source) = source {
            self.code_opening.sources.set(&source.workspace, &target, &source.id);
        }
        self.sync_editor_prefs_to_panel();
        self.show_opened_code(origin.pane, target, &path, &panel, place);
        self.quick_switcher_nav_status = None;
    }

    /// From a link in a note to a symbol in code.
    pub(super) fn open_code_symbol_from_note(
        &mut self,
        symbol: &str,
        note: (String, Option<String>),
    ) -> NavDispatchOutcome {
        let surface = self.focus_code_page(super::Place::Shown);
        self.look_up_code_symbol(surface, symbol, None, false, Some(note))
    }

    pub(super) fn open_code_symbol_in_front(&mut self, symbol: &str) -> NavDispatchOutcome {
        let surface = self.focus_code_page(super::Place::Shown);
        self.look_up_code_symbol(surface, symbol, None, false, None)
    }

    pub(super) fn show_code_symbol_in_pane(&mut self, pane: &str, symbol: &str) -> NavDispatchOutcome {
        let surface = self.focus_code_page(super::Place::Pane(pane.into()));
        self.look_up_code_symbol(surface, symbol, None, true, None)
    }

    pub(super) fn show_code_location_in_pane(&mut self, pane: &str, symbol: &str, byte: usize) -> NavDispatchOutcome {
        let surface = self.focus_code_page(super::Place::Pane(pane.into()));
        if surface.is_some() {
            self.active_mounted_code_panel().navigate_to_byte_offset(byte);
        }
        self.look_up_code_symbol(surface, symbol, Some(byte), true, None)
    }

    /// The code is in front at once. Its file and line follow when the index has answered.
    fn look_up_code_symbol(
        &mut self,
        surface: Option<String>,
        symbol: &str,
        byte: Option<usize>,
        keep_origin: bool,
        note: Option<(String, Option<String>)>,
    ) -> NavDispatchOutcome {
        let Some(surface) = surface else { return NavDispatchOutcome::NoTargetPane };
        let (document, source_panel) = self.active_code_panel_and_content_id();
        let origin = Origin { pane: self.panes.active.clone(), document };
        // A new wish replaces the file that the last one is still reading.
        self.code_opening.reads.cancel(&origin);
        let Some(runtime) = self.runtime_handle.clone() else { return NavDispatchOutcome::Opened { surface } };
        let workspace = [source_panel.workspace_id(), self.active_project_id.clone()]
            .into_iter()
            .find(|workspace| !workspace.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_PROJECT_ID.to_owned());
        let lookup = Lookup {
            symbol: symbol.to_owned(),
            workspace: workspace.clone(),
            source_file: source_panel.file_path(),
            source_panel,
            byte,
            keep_origin,
            note,
        };
        let number = self.code_opening.lookups.ask(origin.clone(), lookup);
        let (client, sender) = (self.code_opening.client.clone(), self.code_opening.sender.clone());
        let (symbol, wake) = (symbol.to_owned(), self.frame_ctx.clone());
        runtime.spawn(async move {
            let found = resolve_code_ref_with_workspace(&client, &workspace, &symbol).await;
            let _ = sender.send(Answer::Lookup { origin, number, found });
            if let Some(wake) = wake {
                wake.request_repaint();
            }
        });
        NavDispatchOutcome::Opened { surface }
    }

    /// Whether the link in the note leads anywhere.
    fn mark_code_link(&self, lookup: &Lookup, found: bool) {
        let Some((pane, document)) = &lookup.note else { return };
        let note = self.editor_mounts.rich_documents.state_for_view(document.as_deref(), pane);
        if let Ok(mut note) = note.lock() {
            note.set_code_ref_resolved(&lookup.symbol, found);
        };
    }

    fn follow_lookup(
        &mut self,
        origin: Origin,
        lookup: Lookup,
        found: Result<CodeRef, CrossRefError>,
        ctx: &egui::Context,
    ) {
        let failed = |why: &dyn std::fmt::Display| Some(format!("Code symbol resolve failed for {}: {why}", lookup.symbol));
        let found = match found {
            Ok(found) => found,
            Err(error) => {
                if error.is_unresolved() {
                    self.mark_code_link(&lookup, false);
                }
                tracing::warn!(symbol = %lookup.symbol, %error, "the index did not find a symbol");
                self.quick_switcher_nav_status = failed(&error);
                return;
            }
        };
        let is_link = |target: &str| target.strip_prefix("code-ref-chip-") == Some(lookup.symbol.as_str());
        if self.observed.cross_reference.target().is_some_and(is_link)
            || self.dispatched_activation().is_some_and(|(target, _, _)| is_link(&target))
        {
            self.observed.resolved_code_ref = Some(found.clone());
        }
        self.mark_code_link(&lookup, true);
        if found.file_path.trim().is_empty() {
            self.quick_switcher_nav_status = failed(&"backend projection omitted a target file");
            return;
        }
        let place = Place { line: found.line_start as usize, byte: lookup.byte };
        let mounted = lookup.source_panel.file_path();
        let mounted_is_file = Path::new(&mounted).is_file();
        if mounted_is_file && is_same_file(&mounted, &found.file_path) {
            if !origin.document.is_empty() {
                self.code_opening.sources.set(&lookup.workspace, &origin.document, &found.source_id);
            }
            show_place(&lookup.source_panel, place);
            self.quick_switcher_nav_status = None;
            return;
        }
        let source_file = if mounted_is_file { &mounted } else { &lookup.source_file };
        let root = self.active_workspace_root_text();
        let path = match code_path::reference_target(Path::new(&found.file_path), source_file, &root) {
            Ok(path) => path,
            Err(error) => {
                self.quick_switcher_nav_status = failed(&error);
                return;
            }
        };
        let source = Source { workspace: lookup.workspace, id: found.source_id };
        self.open_code_target(origin, lookup.source_panel, &path, place, Some(source), lookup.keep_origin, ctx);
    }
}
