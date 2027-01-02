//! The tab Problems: what the language servers report. A click opens the line.
//! What is shown is worked out in `crate::problems`.
use handshake_app_state_document_lifecycle::code_path;
use handshake_code_editor_files as documents;
use super::code_explorer_view::asked_now;
use super::code_files_view::named_button;
use super::*;
use crate::code_editor::lsp_client::{LspClient, LspDiagnostic};
use crate::context_menu::{ContextMenu, ContextMenuItem};
use crate::problems::{lines, summary, File, Line, Problem, Weight};
use std::path::PathBuf;
use std::time::{Duration, Instant};

const LOOK_EVERY: Duration = Duration::from_millis(500);
/// Then only the status bar shows the count.
const LOOK_WHILE_HIDDEN: Duration = Duration::from_secs(2);
/// So long a click waits for the file it opens.
const OPENING: Duration = Duration::from_secs(10);
const COPY: &str = "problems.copy";

/// The problem that was clicked.
struct Open {
    /// `None` when no tab shows the file.
    content_id: Option<String>,
    path: String,
    line: usize,
    /// Captured in the originating window, before the next frame resets the model marker.
    asked: Option<u64>,
}

#[derive(Default)]
struct View {
    files: Vec<File>,
    lines: Vec<Line>,
    filter: String,
    /// Drawn since the last look.
    shown: bool,
    open: Option<Open>,
}

/// What one language server reported for each file. All files are heard here, open or not.
#[derive(Default)]
struct Reports {
    files: BTreeMap<PathBuf, Vec<LspDiagnostic>>,
    changes: u64,
}

struct Listening {
    client: Arc<LspClient>,
    ran: bool,
    reports: Arc<Mutex<Reports>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Listening {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Listening {
    fn start(client: Arc<LspClient>, runtime: &tokio::runtime::Handle) -> Self {
        use tokio::sync::broadcast::error::RecvError;
        let mut heard = client.subscribe_diagnostics();
        let reports = Arc::new(Mutex::new(Reports::default()));
        let kept = Arc::clone(&reports);
        let task = runtime.spawn(async move {
            loop {
                let report = match heard.recv().await {
                    Ok(report) => report,
                    Err(RecvError::Lagged(_)) => continue,
                    Err(RecvError::Closed) => break,
                };
                let path = lsp_types::Url::parse(&report.uri).ok().and_then(|uri| uri.to_file_path().ok());
                let Some(path) = path else { continue };
                let mut kept = kept.lock().unwrap_or_else(|error| error.into_inner());
                kept.changes += 1;
                if report.diagnostics.is_empty() {
                    kept.files.remove(&path);
                } else {
                    kept.files.insert(path, report.diagnostics);
                }
            }
        });
        Self { client, ran: false, reports, task }
    }
}

/// What the tab shows; every open Problems tab shows the same.
#[derive(Clone, Default)]
pub(super) struct ProblemsPane(Arc<Mutex<View>>);

#[derive(Default)]
pub(super) struct Problems {
    pub(super) pane: ProblemsPane,
    listening: Vec<Listening>,
    /// The open files and the count of reports that the list was made from.
    made_from: Option<(Vec<String>, Vec<File>, u64)>,
    /// File key, line, person input counter (None for a model), and start time.
    opening: Option<(String, usize, Option<u64>, Instant)>,
    last_look: Option<Instant>,
}

impl ProblemsPane {
    fn lock(&self) -> std::sync::MutexGuard<'_, View> {
        self.0.lock().unwrap_or_else(|error| error.into_inner())
    }
}

impl PaneFactory for ProblemsPane {
    fn pane_type(&self) -> PaneType {
        PaneType::Problems
    }

    fn render(&self, ui: &mut egui::Ui, ctx: &PaneRenderContext) {
        let mut view = self.lock();
        view.shown = true;
        view.show(ui, &format!("problems.{}.", ctx.record.pane_id));
    }
}

impl View {
    fn show(&mut self, ui: &mut egui::Ui, prefix: &str) {
        if self.files.is_empty() {
            ui.label("No language server reports a problem. The status bar tells whether a language server runs.");
            return;
        }
        ui.horizontal_wrapped(|ui| {
            ui.label(summary(&self.files));
            let mut field = ui.add(egui::TextEdit::singleline(&mut self.filter).hint_text("Filter"));
            crate::mcp::accesskit_text_field(ui, &mut field, &mut self.filter);
            crate::accessibility::emit_interactive_node(ui.ctx(), field.id, &format!("{prefix}filter"));
            if field.changed() {
                self.lines = lines(&self.files, &self.filter);
            }
        });
        if self.lines.is_empty() {
            ui.label("No problem has this text.");
            return;
        }
        let height = ui.spacing().interact_size.y;
        let mut open = None;
        egui::ScrollArea::vertical().id_salt("problems").auto_shrink(false).show_rows(
            ui,
            height,
            self.lines.len(),
            |ui, visible| {
                for line in &self.lines[visible] {
                    match *line {
                        Line::File(file) => {
                            let file = &self.files[file];
                            let text = format!("{} ({})", file.path, file.problems.len());
                            ui.add(egui::Label::new(egui::RichText::new(text).strong()).truncate());
                        }
                        Line::Problem(file, at) => {
                            let file = &self.files[file];
                            let problem = &file.problems[at];
                            if show_problem(ui, &format!("{prefix}{}.{at}", file.path), problem) {
                                open = Some(Open {
                                    content_id: file.content_id.clone(),
                                    path: file.path.clone(),
                                    line: problem.line,
                                    asked: asked_now(ui.ctx()),
                                });
                            }
                        }
                    }
                }
            },
        );
        if open.is_some() {
            self.open = open;
            ui.ctx().request_repaint();
        }
    }
}

/// `true` when it was clicked.
fn show_problem(ui: &mut egui::Ui, address: &str, problem: &Problem) -> bool {
    let color = match problem.weight {
        Weight::Error => ui.visuals().error_fg_color,
        Weight::Warning => ui.visuals().warn_fg_color,
        Weight::Info | Weight::Hint => ui.visuals().text_color(),
    };
    let first = problem.message.lines().next().unwrap_or_default();
    let line = ui
        .push_id(address, |ui| {
            ui.horizontal(|ui| {
                ui.add_space(ui.spacing().indent);
                ui.colored_label(color, problem.weight.word());
                let text = format!("{first}  [line {}]", problem.line + 1);
                ui.add(egui::Button::selectable(false, text).truncate())
            })
            .inner
        })
        .inner;
    ui.ctx().accesskit_node_builder(line.id, |node| {
        node.set_role(egui::accesskit::Role::Button);
        node.set_author_id(address.to_owned());
        node.set_label(format!("{}, line {}: {}", problem.weight.word(), problem.line + 1, problem.message));
    });
    let line = line.on_hover_text(problem.message.as_str());
    crate::context_menu::offer_to_model(&line);
    let menu = ContextMenu::new("problems").items(vec![ContextMenuItem::action(COPY, "Copy message")]);
    if menu.show_on(&line) == Some(COPY) {
        ui.ctx().copy_text(problem.message.clone());
    }
    line.clicked() && !crate::accessibility::is_repeated_click(ui.ctx())
}

impl HandshakeApp {
    pub(super) fn drive_problems(&mut self, ctx: &egui::Context) {
        if self.capturing_snapshot {
            return;
        }
        let (shown, open) = {
            let mut view = self.problems.pane.lock();
            (std::mem::take(&mut view.shown), view.open.take())
        };
        if open.is_some() {
            self.problems.opening = None;
        }
        match open {
            Some(Open { content_id: Some(content_id), line, asked, .. }) => {
                self.open_problem(ctx, &content_id, line, asked)
            }
            Some(Open { path, line, asked, .. }) => {
                let model = asked.is_none();
                let path = PathBuf::from(path);
                // A model opens only what lies in the folder that the person opened.
                let folder = self.code_files.explorer.root(&self.active_project_id);
                if model && folder.is_none() {
                    self.quick_switcher_nav_status = Some("No code folder is open for a model.".to_owned());
                    return;
                }
                self.problems.opening = Some((code_path::key(&path), line, asked, Instant::now()));
                self.open_code_file(ctx, path, folder.filter(|_| model), asked);
            }
            None => {}
        }
        if let Some((key, line, asked, since)) = self.problems.opening.take() {
            if let Some((content_id, _)) = self.code_panel_for_key(&key) {
                self.open_problem(ctx, &content_id, line, asked);
            } else if since.elapsed() < OPENING {
                self.problems.opening = Some((key, line, asked, since));
            }
        }
        self.listen_to_servers();
        let wait = if shown { LOOK_EVERY } else { LOOK_WHILE_HIDDEN };
        let left = self.problems.last_look.map_or(Duration::ZERO, |last| wait.saturating_sub(last.elapsed()));
        if !left.is_zero() {
            if shown {
                ctx.request_repaint_after(left);
            }
            return;
        }
        self.problems.last_look = Some(Instant::now());
        let mut files: Vec<File> = Vec::new();
        let mut open: Vec<String> = Vec::new();
        for (content_id, panel) in self.editor_mounts.code_documents.document_panels() {
            let path = panel.file_path();
            if path.trim().is_empty() {
                continue;
            }
            // A document behind another tab is not drawn, so its reports are taken in here.
            panel.drain_lsp_diagnostics();
            let path = documents::plain(std::path::Path::new(&path));
            open.push(same_file_key(std::path::Path::new(&path)));
            files.extend(File::read(content_id, path, &panel.diagnostic_markers()));
        }
        let problems = &mut self.problems;
        let reports = |at: &Listening| at.reports.lock().unwrap_or_else(|error| error.into_inner()).changes;
        let changes = problems.listening.iter().map(reports).fold(problems.listening.len() as u64, u64::wrapping_add);
        // A very long list is put together only when something changed.
        let made_from = (open, files, changes);
        if problems.made_from.as_ref() != Some(&made_from) {
            let (open, mut files, _) = made_from.clone();
            for at in &problems.listening {
                let reports = at.reports.lock().unwrap_or_else(|error| error.into_inner());
                files.extend(reports.files.iter().filter_map(|(path, reports)| {
                    let path = documents::plain(path);
                    let shown = open.contains(&same_file_key(std::path::Path::new(&path)));
                    if shown { None } else { File::reported(path, reports) }
                }));
            }
            files.sort_by(|a, b| a.path.cmp(&b.path));
            let mut view = problems.pane.lock();
            view.lines = lines(&files, &view.filter);
            view.files = files;
            problems.made_from = Some(made_from);
            ctx.request_repaint();
        }
        if shown {
            ctx.request_repaint_after(wait);
        }
    }

    /// Hear every language server from its first frame on, and forget what a server said that is gone.
    fn listen_to_servers(&mut self) {
        let clients = self.language_host.as_ref().map(|host| host.clients()).unwrap_or_default();
        self.problems.listening.retain(|old| clients.iter().any(|client| Arc::ptr_eq(client, &old.client)));
        for old in &mut self.problems.listening {
            let runs = old.client.is_running();
            if old.ran && !runs {
                let mut reports = old.reports.lock().unwrap_or_else(|error| error.into_inner());
                reports.files.clear();
                reports.changes += 1;
            }
            old.ran = runs;
        }
        for client in clients {
            if !self.problems.listening.iter().any(|old| Arc::ptr_eq(&client, &old.client)) {
                let runtime = self.runtime_handle.clone().unwrap_or_else(|| self.runtime().handle().clone());
                self.problems.listening.push(Listening::start(client, &runtime));
            }
        }
    }

    fn open_problem(&mut self, ctx: &egui::Context, content_id: &str, line: usize, asked: Option<u64>) {
        if asked.is_some() && asked != asked_now(ctx) {
            return;
        }
        let documents = self.editor_mounts.code_documents.document_panels();
        let panel = documents.into_iter().find(|(open, _)| open == content_id).map(|(_, panel)| panel);
        // The tab can have been closed since the list was made.
        let Some(panel) = panel.filter(|_| self.show_code_tab(content_id)) else {
            self.quick_switcher_nav_status = Some("This file is no longer open.".to_owned());
            return;
        };
        panel.record_jump_origin();
        panel.navigate_to_line(line);
        if asked.is_some() {
            panel.request_text_focus();
        }
    }

    /// The number of problems in the status bar. A click opens the tab.
    pub(super) fn problems_segment(&mut self, ui: &mut egui::Ui) {
        let text = summary(&self.problems.pane.lock().files);
        if !text.is_empty() && named_button(ui, true, &text, "status-bar.problems").clicked() {
            self.open_content_on_active_pane(PaneType::Problems, None);
        }
    }
}

/// The same file has the same key, however its path is written. Windows does not look at capitals.
fn same_file_key(path: &std::path::Path) -> String {
    let path = path.to_string_lossy().replace('\\', "/");
    let path = path.trim_start_matches("//?/").trim_end_matches('/');
    if cfg!(windows) { path.to_lowercase() } else { path.to_owned() }
}
