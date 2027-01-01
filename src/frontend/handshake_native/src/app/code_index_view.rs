//! "Index this folder": start, stop, how far it is, and the plain words where there is no index yet.
use handshake_code_editor_files::plain;
use super::code_explorer_view::by_model;
use super::code_files::{self, IndexEnd, IndexRun, IndexServer};
use super::code_files_view::named_button;
use super::*;
use crate::code_explorer::{NOTHING_FOUND_FLAG, NO_INDEX_FLAG, NO_INDEX_NOTE};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

const ASK_AGAIN: std::time::Duration = std::time::Duration::from_secs(30);
const STOPPED_WAITING: &str = "Stopped waiting. The server may have stopped partway or may still finish.";

enum Done {
    Present { workspace_id: String, answer: Result<bool, String> },
    Ended { workspace_id: String, root: PathBuf, result: Result<IndexEnd, String> },
}

struct Running {
    workspace_id: String,
    started: std::time::Instant,
    /// Files in the folder, once they are counted here.
    files: Arc<AtomicUsize>,
    run: Arc<IndexRun>,
    task: tokio::task::AbortHandle,
}

/// A folder to index while the workspace's index is of another one.
struct Replace {
    workspace_id: String,
    root: PathBuf,
    other: String,
}

#[derive(Default)]
pub(super) struct CodeIndex {
    /// Whether a workspace has a code index; unknown workspaces are not in the map.
    present: HashMap<String, bool>,
    asked: HashMap<String, std::time::Instant>,
    running: Option<Running>,
    replace: Option<Replace>,
    /// What the last run did, for the workspace it ran in.
    last: Option<(String, String)>,
    done: Arc<Mutex<Vec<Done>>>,
}

/// The index lines of the folder panel.
pub(super) struct IndexLine {
    pub(super) running: bool,
    pub(super) text: Option<String>,
}

impl CodeIndex {
    pub(super) fn line(&self, workspace_id: &str) -> IndexLine {
        if let Some(running) = self.running.as_ref().filter(|running| running.workspace_id == workspace_id) {
            let seconds = running.started.elapsed().as_secs();
            let progress = *running.run.progress.lock().unwrap_or_else(|error| error.into_inner());
            let text = if running.run.stop.load(Ordering::SeqCst) {
                "Stopping…".to_owned()
            } else {
                match progress {
                    Some((done, Some(total))) => format!("Indexing… {done} of {total} files, {seconds} s"),
                    Some((_, None)) => format!("Reading the folder… {seconds} s"),
                    None => match running.files.load(Ordering::Relaxed) {
                        0 => format!("Indexing… {seconds} s"),
                        files => format!("Indexing… {seconds} s, {files} files in the folder"),
                    },
                }
            };
            return IndexLine { running: true, text: Some(text) };
        }
        let text = self
            .last
            .as_ref()
            .filter(|(last, _)| last == workspace_id)
            .map(|(_, text)| text.clone())
            .or_else(|| (self.present.get(workspace_id) == Some(&false)).then(|| NO_INDEX_NOTE.to_owned()));
        IndexLine { running: false, text }
    }
}

impl HandshakeApp {
    fn index_server(&self) -> IndexServer {
        IndexServer {
            base_url: self.rich_doc_base_url.clone(),
            workspace_id: self.active_project_id.clone(),
            session_run_id: crate::rich_editor::save::save_manager::new_session_run_id(),
            account: self.local_account.context.clone(),
        }
    }

    pub(super) fn start_code_index(&mut self, ctx: &egui::Context, root: PathBuf) {
        self.run_code_index(ctx, root, false);
    }

    /// `replace`: the person agreed to replace the index of another folder.
    fn run_code_index(&mut self, ctx: &egui::Context, root: PathBuf, replace: bool) {
        if self.code_files.index.running.is_some() {
            self.quick_switcher_nav_status =
                Some("A folder is already being indexed. Stop it first.".to_owned());
            return;
        }
        let runtime = self.runtime_handle.clone().unwrap_or_else(|| self.runtime().handle().clone());
        let server = self.index_server();
        let workspace_id = server.workspace_id.clone();
        let files = Arc::new(AtomicUsize::new(0));
        let run = Arc::new(IndexRun::default());
        {
            let (root, files, run) = (root.clone(), Arc::clone(&files), Arc::clone(&run));
            runtime.spawn_blocking(move || {
                files.store(code_files::count_files(&root, &run.stop), Ordering::Relaxed)
            });
        }
        let done = Arc::clone(&self.code_files.index.done);
        let wake = ctx.clone();
        let for_task = workspace_id.clone();
        let for_run = Arc::clone(&run);
        let task = runtime
            .spawn(async move {
                let result = server.index(&root, replace, &for_run).await;
                done.lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(Done::Ended { workspace_id: for_task, root, result });
                wake.request_repaint();
            })
            .abort_handle();
        let index = &mut self.code_files.index;
        index.last = None;
        index.replace = None;
        index.running = Some(Running { workspace_id, started: std::time::Instant::now(), files, run, task });
    }

    pub(super) fn stop_code_index(&mut self) {
        let index = &mut self.code_files.index;
        let Some(running) = &index.running else { return };
        running.run.stop.store(true, Ordering::SeqCst);
        // A server that takes a Stop ends the run itself and the task reports it. Otherwise only the
        // waiting can be given up.
        if running.run.waits_for_end.load(Ordering::SeqCst) {
            running.task.abort();
            index.last = Some((running.workspace_id.clone(), STOPPED_WAITING.to_owned()));
            index.running = None;
        }
    }

    /// Take finished answers, ask once whether there is an index, and tell the other surfaces.
    pub(super) fn drive_code_index(&mut self, ctx: &egui::Context) {
        let done = std::mem::take(&mut *self.code_files.index.done.lock().unwrap_or_else(|e| e.into_inner()));
        for done in done {
            let index = &mut self.code_files.index;
            match done {
                Done::Present { workspace_id, answer: Ok(present) } => {
                    index.present.insert(workspace_id, present);
                }
                Done::Present { answer: Err(error), .. } => {
                    tracing::debug!(%error, "could not ask whether there is a code index");
                }
                Done::Ended { workspace_id, root, result } => {
                    if index.running.as_ref().is_none_or(|running| running.workspace_id != workspace_id) {
                        continue;
                    }
                    index.running = None;
                    let text = match result {
                        Ok(IndexEnd::OtherFolder(other)) => {
                            index.present.insert(workspace_id.clone(), true);
                            index.replace = Some(Replace { workspace_id, root, other });
                            continue;
                        }
                        Ok(IndexEnd::Finished(found)) => {
                            index.present.insert(workspace_id.clone(), true);
                            format!(
                                "Indexed {} symbols in {} files ({} unchanged, {} failed).",
                                found.symbols, found.files, found.unchanged, found.failed
                            )
                        }
                        Ok(IndexEnd::Stopped) => {
                            // Asked again: a run stopped early may have left an index or none.
                            index.present.remove(&workspace_id);
                            index.asked.remove(&workspace_id);
                            "Stopped. The files indexed so far are kept.".to_owned()
                        }
                        Ok(IndexEnd::NotStarted) => "Indexing was stopped before it began.".to_owned(),
                        Err(error) => format!("Indexing failed: {error}"),
                    };
                    self.quick_switcher_nav_status = Some(text.clone());
                    index.last = Some((workspace_id, text));
                }
            }
            ctx.request_repaint();
        }
        self.ask_for_code_index(ctx);
        self.ask_before_replacing_index(ctx);

        let absent = self.code_files.index.present.get(&self.active_project_id) == Some(&false);
        let nothing_found = ctx.data_mut(|data| {
            data.insert_temp(egui::Id::new(NO_INDEX_FLAG), absent);
            data.remove_temp::<bool>(egui::Id::new(NOTHING_FOUND_FLAG)).unwrap_or(false)
        });
        if nothing_found && absent {
            self.quick_switcher_nav_status = Some(format!("No references found. {NO_INDEX_NOTE}"));
        }
        if self.code_files.index.running.is_some() {
            ctx.request_repaint_after(std::time::Duration::from_secs(1));
        }
    }

    /// A workspace keeps one code folder, so indexing another one is asked first.
    fn ask_before_replacing_index(&mut self, ctx: &egui::Context) {
        let Some(replace) = &self.code_files.index.replace else { return };
        if replace.workspace_id != self.active_project_id {
            return;
        }
        let message = format!(
            "This workspace has the code index of {}.\nA workspace keeps one code folder. Indexing {} marks the \
             other folder's files as out of date, and a file with the same path inside the folder replaces its \
             entry. Index this folder?",
            replace.other,
            plain(&replace.root)
        );
        let id = egui::Id::new("code-index-dialog");
        let mut confirm = false;
        let mut cancel = ctx.input(|input| input.key_pressed(egui::Key::Escape));
        centred(ctx, egui::Window::new("Index another folder?"))
            .id(id)
            .collapsible(false)
            .resizable(false)
            .show(ctx, |ui| {
                ui.ctx().accesskit_node_builder(id, |node| {
                    node.set_role(egui::accesskit::Role::Dialog);
                    node.set_author_id("code-index.dialog".to_owned());
                    node.set_value(message.clone());
                });
                ui.label(&message);
                ui.horizontal(|ui| {
                    confirm = named_button(ui, true, "Index this folder", "code-index.confirm").clicked();
                    cancel |= named_button(ui, true, "Cancel", "code-index.cancel").clicked();
                });
            });
        if confirm && by_model(ctx) {
            self.quick_switcher_nav_status =
                Some("Only the person at this computer replaces a code index.".to_owned());
            return;
        }
        if confirm || cancel {
            if let Some(replace) = self.code_files.index.replace.take().filter(|_| confirm) {
                self.run_code_index(ctx, replace.root, true);
            }
            ctx.request_repaint();
        }
    }

    /// Only when code is on screen: a file that was opened here or the folder panel.
    fn ask_for_code_index(&mut self, ctx: &egui::Context) {
        let workspace_id = self.active_project_id.clone();
        let code_is_open =
            !self.code_files.baselines.is_empty() || self.code_files.explorer.has_folder(&workspace_id);
        let signed_in = self.local_account.context.as_ref().is_some_and(|account| account.is_active());
        if !code_is_open
            || !signed_in
            || (self.workspace_activation.required() && !self.workspace_activation_is_admitted())
            || self.code_files.index.present.contains_key(&workspace_id)
            || self.code_files.index.asked.get(&workspace_id).is_some_and(|at| at.elapsed() < ASK_AGAIN)
        {
            return;
        }
        let Some(runtime) = self.runtime_handle.clone() else { return };
        self.code_files.index.asked.insert(workspace_id.clone(), std::time::Instant::now());
        let server = self.index_server();
        let done = Arc::clone(&self.code_files.index.done);
        let wake = ctx.clone();
        runtime.spawn(async move {
            let answer = server.indexed_folder().await.map(|folder| folder.is_some());
            done.lock().unwrap_or_else(|e| e.into_inner()).push(Done::Present { workspace_id, answer });
            wake.request_repaint();
        });
    }
}
