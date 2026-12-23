//! What waits for the person: the line at the top of the window and the tab "Jobs".
//!
//! Three lists of stopped jobs (`GET /jobs`) and the work that waits in Operator Chat
//! (`GET /operator-chat/routing/waiting`) are read at most every 30 seconds and after each answer. The
//! number at the top counts only what the person can act on. Everything else that waits stands in the tab
//! "Jobs" under "Stopped, cannot go on here", so that nothing that waits is hidden.
//!
//! The only act of this file is `POST /jobs/:id/resume`, for a job that was interrupted. What it did is
//! never assumed: the job is read again afterwards and its state is shown.

use std::collections::HashSet;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use chrono::{DateTime, Local, Utc};
use serde::Deserialize;
use serde_json::Value;

use crate::backend_client::{shared_http_client, AccountContext, HttpMethod, RequestSpec};
use crate::operator_chat_pane::{WaitingPage, WaitingWork};
use crate::pane_registry::{PaneFactory, PaneRenderContext, PaneType};

const ASK_EVERY: Duration = Duration::from_secs(30);
/// The states in which a job does nothing until somebody acts.
const STOPPED_STATES: [&str; 3] = ["stalled", "awaiting_user", "awaiting_validation"];
/// The most jobs that one answer of `GET /jobs` holds.
const JOBS_IN_ONE_ANSWER: usize = 200;
/// One page of the waiting work looks at 60 requests at most, also those that were answered before.
const PAGES_IN_ONE_ROUND: usize = 10;

/// Status and body of an answer; a body that is not JSON comes as a text. `Err` when there was no answer.
type Answer = Result<(u16, Value), String>;
type Done = Box<dyn FnOnce(Answer) + Send>;

trait Backend: Send + Sync {
    fn send(&self, request: RequestSpec, done: Done);
}

struct HttpBackend {
    runtime: tokio::runtime::Handle,
    account: AccountContext,
}

impl Backend for HttpBackend {
    fn send(&self, request: RequestSpec, done: Done) {
        let account = self.account.clone();
        self.runtime.spawn(async move { done(send(account, request).await) });
    }
}

async fn send(account: AccountContext, request: RequestSpec) -> Answer {
    let client = shared_http_client();
    let builder = match request.method {
        HttpMethod::Post => client.post(&request.url),
        _ => client.get(&request.url),
    };
    let response = crate::local_account::AuthenticatedRequest::new(client, account, builder).send().await?;
    let status = response.status().as_u16();
    let text = response.text().await.map_err(|error| error.to_string())?;
    Ok((status, serde_json::from_str(&text).unwrap_or(Value::String(text))))
}

/// The body of a good answer in the expected form. `GET /jobs` reports some faults as a plain text with
/// status 200, so the status alone says nothing.
fn read_as<T: serde::de::DeserializeOwned>(answer: Answer) -> Result<T, String> {
    let (status, body) = answer?;
    if !(200..300).contains(&status) {
        return Err(format!("status {status}: {body}"));
    }
    serde_json::from_value(body).map_err(|error| format!("unexpected answer: {error}"))
}

#[derive(Clone, Deserialize)]
struct Job {
    job_id: String,
    job_kind: String,
    state: String,
    status_reason: String,
    error_message: Option<String>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

impl Job {
    fn title(&self) -> String {
        let name = match self.job_kind.as_str() {
            "asr_transcribe" => "Transcript",
            "canvas_cluster" => "Canvas grouping",
            "debug_bundle_export" => "Export of a debug bundle",
            "distillation_eval" => "Distillation check",
            "doc_edit" => "Document edit",
            "doc_ingest" => "Document import",
            "doc_rewrite" => "Document rewrite",
            "doc_summarize" => "Document summary",
            "locus_operation" => "Work packet change",
            "loom_preview_generate" => "Preview picture",
            "media_downloader" => "Media download",
            "micro_task_execution" => "Micro task run",
            "model_run" => "Model session",
            "sheet_transform" => "Sheet change",
            "spec_router" => "Specification routing",
            "terminal_exec" => "Terminal command",
            "workflow_run" => "Workflow",
            _ => "Job",
        };
        format!("{name} of {}", local_time(self.created_at))
    }

    /// Whether the person can go on with it from here: the resume route takes it, and starting it again is
    /// no approval that the person could not see. A micro task run can stop at such questions.
    fn can_start_again(&self) -> bool {
        self.state == "stalled" && self.job_kind != "micro_task_execution"
    }

    fn why_it_stands(&self) -> &'static str {
        if self.can_start_again() {
            return "It was interrupted: Handshake closed or changed the workspace while it ran. Start it again \
                    from the beginning? What it had already done may be done a second time.";
        }
        match (self.state.as_str(), self.job_kind.as_str(), self.status_reason.as_str()) {
            ("awaiting_user", "model_run", "paused_cloud_consent") => {
                "It asked for a cloud model, but its permission for the cloud is missing or does not hold. The \
                 permission cannot be added afterwards, so this session cannot go on. Choose a cloud model in \
                 Operator Chat instead, or start the session again with a local model."
            }
            ("awaiting_user", _, "procedural_write_requires_review") => {
                "It proposes changes to the memory that a person must review first. Handshake has no screen for \
                 this review yet, so it cannot be decided here. The changes are not applied."
            }
            _ => "This job waits. Handshake has no screen for it yet.",
        }
    }

    fn row(&self) -> Row {
        Row {
            key: format!("job.{}", self.job_id),
            text: format!("{}. {}", self.title(), self.why_it_stands()),
            act: self.can_start_again().then(|| Act::StartAgain(self.clone())),
            close: None,
            details: self.details(),
        }
    }

    fn details(&self) -> Vec<String> {
        let mut lines = vec![
            format!("Job {}", self.job_id),
            format!("Kind {}, state {}, reason {}", self.job_kind, self.state, self.status_reason),
            format!("Last change {}", local_time(self.updated_at)),
        ];
        lines.extend(self.error_message.iter().map(|error| format!("Message: {error}")));
        lines
    }
}

fn local_time(at: DateTime<Utc>) -> String {
    at.with_timezone(&Local).format("%d %B, %H:%M").to_string()
}

/// The row for work that waits in Operator Chat, and whether the person can act on it. `None` while the
/// validator works on it.
fn work_row(work: &WaitingWork) -> Option<(Row, bool)> {
    let validator = work.validator.as_ref().map(|validator| validator.state.as_str());
    let (text, can_act) = match (work.lease_has_ended, work.waits_for.as_str(), validator) {
        (true, ..) => ("The time for an answer has passed. The run can only be ended.", false),
        (false, "operator", _) => ("A model finished its work and asks for your approval.", true),
        (false, _, Some("ready")) => {
            ("A model finished its work. The review by the validator starts when you ask for it.", true)
        }
        (false, _, Some("busy")) => return None,
        (false, ..) => ("The validator of this work is gone. The run can only be ended.", false),
    };
    let request = work.request.text.as_deref().unwrap_or_default();
    let words = request.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut asked = words.chars().take(120).collect::<String>();
    if asked.len() < words.len() {
        asked.push('…');
    }
    let asked = if asked.is_empty() { asked } else { format!(" You asked: {asked}") };
    let row = Row {
        key: format!("work.{}.{}", work.execution_id, work.stage_id),
        text: format!("Operator Chat. {text}{asked}"),
        act: Some(Act::Open(Open::Work {
            execution_id: work.execution_id.clone(),
            stage_id: work.stage_id.clone(),
        })),
        close: None,
        details: vec![format!("Execution {}, stage {}", work.execution_id, work.stage_id)],
    };
    Some((row, can_act))
}

/// What was read last. After a failed read the older value stays, marked as failed.
struct Read<T> {
    value: Option<T>,
    failure: Option<String>,
}

impl<T> Default for Read<T> {
    fn default() -> Self {
        Self { value: None, failure: None }
    }
}

impl<T> Read<T> {
    fn store(&mut self, result: Result<T, String>) {
        match result {
            Ok(value) => *self = Self { value: Some(value), failure: None },
            Err(error) => self.failure = Some(error),
        }
    }
}

/// A job that the person started again, until its row is closed.
struct StartedAgain {
    job: Job,
    phase: Phase,
    /// Why the start was refused or has no answer yet, for "Details".
    trouble: Option<String>,
}

#[derive(Clone, Copy, PartialEq)]
enum Phase {
    /// No state of the job was read since the click.
    Asked,
    /// `job` was read after the click.
    Read,
    /// The job could not be read after the click.
    Unclear,
}

#[derive(Default)]
struct State {
    workspace: String,
    /// Rises with the workspace; an answer for an older one is dropped.
    epoch: u64,
    frame: Option<egui::Context>,
    next_round: Option<Instant>,
    open_requests: usize,
    jobs: [Read<Vec<Job>>; 3],
    /// All pages of one round; `next` is set when even they did not reach the oldest request.
    work: Read<WaitingPage>,
    started: Vec<StartedAgain>,
    open: Option<Open>,
}

/// A place of the app that a click asked for. The app opens it in its next frame.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Open {
    /// Work that waits in Operator Chat.
    Work { execution_id: String, stage_id: String },
    Jobs,
}

#[derive(Clone)]
enum Act {
    StartAgain(Job),
    Open(Open),
}

struct Row {
    key: String,
    text: String,
    act: Option<Act>,
    /// Set for the result of a click: the job whose row can be closed.
    close: Option<String>,
    details: Vec<String>,
}

#[derive(Default)]
struct View {
    /// What the person can act on, and the results of clicks.
    rows: Vec<Row>,
    stopped: Vec<Row>,
    /// What is not known.
    notes: Vec<String>,
    failures: Vec<String>,
    /// Every list was read at least once.
    loaded: bool,
}

impl View {
    /// How many things wait for the person. The result of a click counts only when it asks again.
    fn number(&self) -> usize {
        self.rows.iter().filter(|row| row.act.is_some()).count()
    }
}

enum Click {
    Act(Act),
    Close(String),
}

/// The waiting things of one sign-in. Clones share the same state.
#[derive(Clone, Default)]
pub struct WaitingItems {
    backend: Option<Arc<dyn Backend>>,
    base_url: String,
    state: Arc<Mutex<State>>,
}

impl WaitingItems {
    /// Without a signed-in account nothing is asked.
    pub(crate) fn new(base_url: &str, runtime: tokio::runtime::Handle, account: AccountContext) -> Self {
        let backend = account
            .is_some()
            .then(|| Arc::new(HttpBackend { runtime, account }) as Arc<dyn Backend>);
        Self { backend, base_url: base_url.to_owned(), state: Arc::default() }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn get(&self, path: &str, query: &[(&str, &str)]) -> RequestSpec {
        let mut url = format!("{}{path}", self.base_url);
        if !query.is_empty() {
            url = reqwest::Url::parse_with_params(&url, query).map(String::from).unwrap_or(url);
        }
        RequestSpec { method: HttpMethod::Get, url, body: None }
    }

    /// Sends a request; `done` gets the answer, unless the workspace changed in the meantime.
    fn ask(&self, request: RequestSpec, done: impl FnOnce(&Self, Answer) + Send + 'static) {
        let Some(backend) = &self.backend else { return };
        let epoch = {
            let mut state = self.lock();
            state.open_requests += 1;
            state.epoch
        };
        let items = self.clone();
        backend.send(request, Box::new(move |answer| {
            {
                let mut state = items.lock();
                if state.epoch != epoch {
                    return;
                }
                state.open_requests -= 1;
            }
            done(&items, answer);
            let frame = items.lock().frame.clone();
            if let Some(frame) = frame {
                frame.request_repaint();
            }
        }));
    }

    /// Reads everything again when it is time. Only for the open workspace of a signed-in person.
    pub(crate) fn poll(&self, ctx: &egui::Context, workspace_id: &str) {
        if self.backend.is_none() || workspace_id.is_empty() {
            return;
        }
        let moving = {
            let mut state = self.lock();
            if state.workspace != workspace_id {
                *state = State {
                    workspace: workspace_id.to_owned(),
                    epoch: state.epoch + 1,
                    ..State::default()
                };
            }
            state.frame = Some(ctx.clone());
            if state.open_requests > 0 {
                return;
            }
            let now = Instant::now();
            if let Some(at) = state.next_round.filter(|at| *at > now) {
                ctx.request_repaint_after(at - now);
                return;
            }
            state.next_round = Some(now + ASK_EVERY);
            state.started.iter()
                .filter(|started| {
                    started.phase != Phase::Read || matches!(started.job.state.as_str(), "queued" | "running")
                })
                .map(|started| started.job.job_id.clone())
                .collect::<Vec<_>>()
        };
        for (list, job_state) in STOPPED_STATES.into_iter().enumerate() {
            let request = self.get("/jobs", &[("status", job_state), ("wsid", workspace_id)]);
            self.ask(request, move |items, answer| items.lock().jobs[list].store(read_as(answer)));
        }
        self.read_work(WaitingPage::default(), 1);
        for job_id in moving {
            self.read_started(job_id);
        }
    }

    /// Reads the page after `found`, and the ones behind it.
    fn read_work(&self, mut found: WaitingPage, page: usize) {
        let before = found.next.map(|next| next.to_string());
        let mut query = vec![("limit", "20")];
        query.extend(before.as_deref().map(|before| ("before", before)));
        let request = self.get("/operator-chat/routing/waiting", &query);
        self.ask(request, move |items, answer| {
            let result = read_as::<WaitingPage>(answer).map(|answer| {
                found.waiting.extend(answer.waiting);
                found.unreadable.extend(answer.unreadable);
                found.next = answer.next;
                found
            });
            match result {
                Ok(found) if found.next.is_some() && page < PAGES_IN_ONE_ROUND => items.read_work(found, page + 1),
                result => items.lock().work.store(result),
            }
        });
    }

    fn start_again(&self, job: Job) {
        let job_id = job.job_id.clone();
        {
            let mut state = self.lock();
            state.started.retain(|started| started.job.job_id != job_id);
            state.started.push(StartedAgain { job, phase: Phase::Asked, trouble: None });
        }
        let request = RequestSpec {
            method: HttpMethod::Post,
            url: format!("{}/jobs/{job_id}/resume", self.base_url),
            body: None,
        };
        // The answer comes when the job has ended, which can be after the time limit of this request. The
        // job goes on without the request, so only its own state tells what happened.
        self.ask(request, move |items, answer| {
            let trouble = match answer {
                Ok((200..=299, _)) => None,
                Ok((status, body)) => Some(format!("Answer to the start: status {status}: {body}")),
                Err(error) => Some(format!("No answer to the start yet: {error}")),
            };
            items.change_started(&job_id, |started| started.trouble = trouble);
            items.read_started(job_id);
            items.lock().next_round = None;
        });
    }

    fn read_started(&self, job_id: String) {
        let request = self.get(&format!("/jobs/{job_id}"), &[]);
        self.ask(request, move |items, answer| {
            let result = read_as::<Job>(answer);
            items.change_started(&job_id, |started| match result {
                Ok(job) => {
                    started.job = job;
                    started.phase = Phase::Read;
                }
                Err(error) => {
                    started.phase = Phase::Unclear;
                    started.trouble = Some(format!("The job could not be read: {error}"));
                }
            });
        });
    }

    fn change_started(&self, job_id: &str, change: impl FnOnce(&mut StartedAgain)) {
        let mut state = self.lock();
        if let Some(started) = state.started.iter_mut().find(|started| started.job.job_id == job_id) {
            change(started);
        }
    }

    /// The place that a click asked for, once.
    pub(crate) fn take_open(&self) -> Option<Open> {
        self.lock().open.take()
    }

    fn view(&self) -> View {
        let state = self.lock();
        let mut view = View { loaded: state.work.value.is_some(), ..View::default() };
        view.failures.extend(state.work.failure.clone());
        view.rows.extend(state.started.iter().map(started_row));
        let mut seen = state.started.iter().map(|started| started.job.job_id.as_str()).collect::<HashSet<_>>();
        if let Some(page) = &state.work.value {
            for (row, can_act) in page.waiting.iter().filter_map(work_row) {
                let list = if can_act { &mut view.rows } else { &mut view.stopped };
                list.push(row);
            }
            match page.unreadable.len() {
                0 => {}
                1 => view.notes.push("One item of Operator Chat cannot be read. It may wait for you.".to_owned()),
                many => view.notes.push(format!("{many} items of Operator Chat cannot be read. They may wait for you.")),
            }
            if page.next.is_some() {
                view.notes.push("The oldest requests of Operator Chat were not looked at.".to_owned());
            }
        }
        for read in &state.jobs {
            view.loaded &= read.value.is_some();
            view.failures.extend(read.failure.clone());
            let jobs = read.value.as_deref().unwrap_or_default();
            if jobs.len() >= JOBS_IN_ONE_ANSWER {
                view.notes.push(format!("There may be more stopped jobs: only the newest {JOBS_IN_ONE_ANSWER} are read."));
            }
            for job in jobs {
                if seen.insert(&job.job_id) {
                    let list = if job.can_start_again() { &mut view.rows } else { &mut view.stopped };
                    list.push(job.row());
                }
            }
        }
        view
    }

    /// The line at the top of the window. It is there only when something waits for the person, may wait, or
    /// the result of a click is still shown.
    pub(crate) fn show_line(&self, ctx: &egui::Context, allow_actions: bool) {
        let view = self.view();
        if view.rows.is_empty() && view.notes.is_empty() {
            return;
        }
        let mut clicked = None;
        egui::TopBottomPanel::top("handshake_waiting_items").show(ctx, |ui| {
            egui::ScrollArea::vertical().max_height(180.0).show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    let number = view.number();
                    if number > 0 {
                        let words = if number == 1 { "thing waits" } else { "things wait" };
                        let count = ui.strong(format!("{number} {words} for you"));
                        crate::accessibility::emit_interactive_node(ctx, count.id, "waiting-items.count");
                    }
                    if button(ui, "Show all in the tab Jobs", "waiting-items.show-jobs") {
                        clicked = Some(Click::Act(Act::Open(Open::Jobs)));
                    }
                });
                show_notes(ui, &view);
                show_rows(ui, "waiting-items.", &view.rows, &mut clicked);
            });
        });
        if let Some(clicked) = clicked.filter(|_| allow_actions) {
            self.apply(ctx, clicked);
        }
    }

    fn show_pane(&self, ui: &mut egui::Ui, prefix: &str) {
        if self.lock().workspace.is_empty() {
            ui.label("Sign in and choose a workspace to see what waits for you.");
            return;
        }
        let view = self.view();
        let mut clicked = None;
        egui::ScrollArea::vertical().show(ui, |ui| {
            if !view.failures.is_empty() {
                ui.label("Not everything that waits could be read. Handshake asks again every 30 seconds.");
                details_fold(ui, &format!("{prefix}failures.details"), |ui| {
                    for failure in &view.failures {
                        ui.label(failure);
                    }
                });
            } else if !view.loaded {
                ui.label("Handshake is looking for what waits.");
            } else if view.number() == 0 && view.notes.is_empty() {
                ui.label("Nothing waits for you.");
            }
            show_notes(ui, &view);
            show_rows(ui, prefix, &view.rows, &mut clicked);
            if !view.stopped.is_empty() {
                ui.add_space(8.0);
                ui.strong("Stopped, cannot go on here");
                show_rows(ui, prefix, &view.stopped, &mut clicked);
            }
        });
        if let Some(clicked) = clicked {
            self.apply(ui.ctx(), clicked);
        }
    }

    fn apply(&self, ctx: &egui::Context, clicked: Click) {
        match clicked {
            Click::Act(Act::StartAgain(job)) => self.start_again(job),
            Click::Act(Act::Open(open)) => self.lock().open = Some(open),
            Click::Close(job_id) => self.lock().started.retain(|started| started.job.job_id != job_id),
        }
        ctx.request_repaint();
    }
}

/// One sentence of what is true after "Start again", from the state that was read.
fn started_row(started: &StartedAgain) -> Row {
    let job = &started.job;
    let text = match (started.phase, job.state.as_str()) {
        (Phase::Asked, _) => "Handshake was asked to start it again.",
        (Phase::Unclear, _) => "It is not clear whether it started again. Handshake looks again every 30 seconds.",
        (Phase::Read, "queued") => "It is in the queue and starts by itself.",
        (Phase::Read, "running") => "It runs again.",
        (Phase::Read, "completed") => "It ran again and is done.",
        (Phase::Read, "completed_with_issues") => "It ran again and is done, with issues.",
        (Phase::Read, "cancelled") => "It was cancelled.",
        (Phase::Read, "failed" | "poisoned") => "It ran again and failed. The reason is under Details.",
        (Phase::Read, "stalled") => "It did not start. Try it again. The reason is under Details.",
        (Phase::Read, _) => job.why_it_stands(),
    };
    let mut row = job.row();
    row.text = format!("{}. {text}", job.title());
    if started.phase != Phase::Read {
        row.act = None;
    }
    row.close = (started.phase != Phase::Asked).then(|| job.job_id.clone());
    row.details.extend(started.trouble.clone());
    row
}

fn button(ui: &mut egui::Ui, text: &str, author_id: &str) -> bool {
    let button = ui.button(text);
    crate::accessibility::emit_interactive_node(ui.ctx(), button.id, author_id);
    if button.clicked() {
        crate::mcp::argus::acknowledge_action_effect_allow_target_transition(ui.ctx(), author_id);
    }
    button.clicked()
}

fn show_notes(ui: &mut egui::Ui, view: &View) {
    for note in &view.notes {
        ui.label(note);
    }
}

/// One text with its buttons for each row. `prefix` keeps the author ids of the places apart.
fn show_rows(ui: &mut egui::Ui, prefix: &str, rows: &[Row], clicked: &mut Option<Click>) {
    for row in rows {
        let author = |part: &str| format!("{prefix}{}.{part}", row.key);
        ui.push_id(&row.key, |ui| {
            ui.separator();
            ui.label(&row.text);
            ui.horizontal_wrapped(|ui| {
                if let Some(act) = &row.act {
                    let (text, part) = match act {
                        Act::StartAgain(_) => ("Start again", "start-again"),
                        Act::Open(_) => ("Look at the work", "open"),
                    };
                    if button(ui, text, &author(part)) {
                        *clicked = Some(Click::Act(act.clone()));
                    }
                }
                if let Some(job_id) = &row.close {
                    if button(ui, "Close", &author("close")) {
                        *clicked = Some(Click::Close(job_id.clone()));
                    }
                }
            });
            details_fold(ui, &author("details"), |ui| {
                for line in &row.details {
                    ui.label(line);
                }
            });
        });
    }
}

/// A closed "Details" fold for ids, paths and other texts that a person rarely needs. It stays open or
/// closed by its author id alone, also when its place on the screen changes.
pub(crate) fn details_fold(
    ui: &mut egui::Ui,
    author_id: &str,
    add_contents: impl FnOnce(&mut egui::Ui),
) {
    let header = ui
        .scope_builder(egui::UiBuilder::new().id(author_id), |ui| {
            egui::CollapsingHeader::new("Details")
                .show(ui, add_contents)
                .header_response
        })
        .inner;
    crate::accessibility::emit_interactive_node(ui.ctx(), header.id, author_id);
    if header.clicked() {
        crate::mcp::argus::acknowledge_action_effect(ui.ctx(), author_id);
    }
}

/// The tab "Jobs".
impl PaneFactory for WaitingItems {
    fn pane_type(&self) -> PaneType {
        PaneType::Jobs
    }

    fn render(&self, ui: &mut egui::Ui, ctx: &PaneRenderContext) {
        self.show_pane(ui, &format!("jobs-pane.{}.", ctx.record.pane_id));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui_kittest::kittest::Queryable;
    use egui_kittest::Harness;
    use serde_json::json;

    const BASE: &str = "http://127.0.0.1:9";
    const JOB: &str = "018f0000-0000-7000-8000-000000000001";

    /// Answers at once and keeps every request.
    struct TestBackend {
        sent: Mutex<Vec<RequestSpec>>,
        answer: Box<dyn Fn(&RequestSpec) -> Value + Send + Sync>,
    }

    impl Backend for TestBackend {
        fn send(&self, request: RequestSpec, done: Done) {
            let answer = (self.answer)(&request);
            self.sent.lock().unwrap().push(request);
            done(Ok((200, answer)));
        }
    }

    fn items(answer: impl Fn(&RequestSpec) -> Value + Send + Sync + 'static) -> (WaitingItems, Arc<TestBackend>) {
        let backend = Arc::new(TestBackend { sent: Mutex::default(), answer: Box::new(answer) });
        let items = WaitingItems {
            backend: Some(backend.clone()),
            base_url: BASE.to_owned(),
            state: Arc::default(),
        };
        (items, backend)
    }

    fn job(id: &str, kind: &str, state: &str, reason: &str) -> Value {
        json!({
            "job_id": id, "job_kind": kind, "state": state, "status_reason": reason, "error_message": null,
            "created_at": "2026-12-23T14:02:11Z", "updated_at": "2026-12-23T14:03:11Z",
        })
    }

    fn work(execution_id: &str, lease_has_ended: bool) -> Value {
        json!({
            "execution_id": execution_id, "stage_id": "operator-decision", "waits_for": "operator",
            "lease_has_ended": lease_has_ended,
            "request": { "text": "Write a short text.", "shortened": false, "characters": 19 },
            "work": { "text": "Good morning", "shortened": false, "characters": 12 },
            "model": null, "candidate": null, "routing_request": null, "validator": null,
        })
    }

    fn nothing(request: &RequestSpec) -> Value {
        if request.url.contains("/routing/waiting") {
            json!({ "waiting": [], "unreadable": [], "next": null })
        } else {
            json!([])
        }
    }

    /// The line at the top and the tab "Jobs", or the line alone.
    fn screen(items: &WaitingItems, with_tab: bool) -> Harness<'static> {
        let items = items.clone();
        let mut harness = Harness::builder().with_size(egui::vec2(1280.0, 720.0)).build(move |ctx| {
            items.poll(ctx, "workspace-1");
            items.show_line(ctx, true);
            if with_tab {
                egui::CentralPanel::default().show(ctx, |ui| items.show_pane(ui, "jobs-pane.test."));
            }
        });
        harness.run();
        harness
    }

    #[test]
    fn an_interrupted_job_is_started_again_by_one_request_and_then_read() {
        let (items, backend) = items(|request| {
            if request.url.contains("status=stalled") {
                json!([job(JOB, "terminal_exec", "stalled", "stalled")])
            } else if request.url.ends_with(JOB) {
                job(JOB, "terminal_exec", "running", "running")
            } else {
                nothing(request)
            }
        });
        let mut harness = screen(&items, false);
        harness.get_by_label("1 thing waits for you");
        harness.get_by_label_contains("Start it again from the beginning?");
        backend.sent.lock().unwrap().clear();

        harness.get_by_label("Start again").click();
        harness.run();
        let sent = backend.sent.lock().unwrap().clone();
        let request = |method, path: String| RequestSpec { method, url: format!("{BASE}{path}"), body: None };
        assert_eq!(sent[0], request(HttpMethod::Post, format!("/jobs/{JOB}/resume")));
        assert_eq!(sent[1], request(HttpMethod::Get, format!("/jobs/{JOB}")));
        assert_eq!(sent.iter().filter(|request| request.method == HttpMethod::Post).count(), 1);
        harness.get_by_label_contains("It runs again.");
        assert!(harness.query_by_label("Start again").is_none());
        assert!(harness.query_by_label("1 thing waits for you").is_none(), "nothing is left to act on");
    }

    #[test]
    fn work_in_operator_chat_is_counted_while_it_can_be_approved_and_opens_there() {
        let (items, _) = items(|request| {
            if request.url.contains("/routing/waiting") {
                let waiting = [work("execution-1", false), work("execution-2", true)];
                json!({ "waiting": waiting, "unreadable": [], "next": null })
            } else {
                nothing(request)
            }
        });
        let mut harness = screen(&items, false);
        harness.get_by_label("1 thing waits for you");
        harness.get_by_label_contains("asks for your approval. You asked: Write a short text.");
        harness.get_by_label("Look at the work").click();
        harness.run();
        assert_eq!(items.take_open(), Some(Open::Work {
            execution_id: "execution-1".to_owned(),
            stage_id: "operator-decision".to_owned(),
        }));
    }

    #[test]
    fn jobs_that_cannot_go_on_are_listed_without_a_button_and_not_counted() {
        let (items, _) = items(|request| {
            if request.url.contains("status=awaiting_user") {
                json!([
                    job("job-cloud", "model_run", "awaiting_user", "paused_cloud_consent"),
                    job("job-memory", "workflow_run", "awaiting_user", "procedural_write_requires_review"),
                    job("job-other", "micro_task_execution", "awaiting_user", "paused_human_gate"),
                ])
            } else if request.url.contains("status=awaiting_validation") {
                json!([job("job-check", "workflow_run", "awaiting_validation", "prepared_not_published")])
            } else {
                nothing(request)
            }
        });
        let harness = screen(&items, true);
        assert!(harness.query_by_label("Show all in the tab Jobs").is_none(), "there is no line at the top");
        harness.get_by_label("Nothing waits for you.");
        harness.get_by_label("Stopped, cannot go on here");
        harness.get_by_label_contains("Choose a cloud model in Operator Chat instead");
        harness.get_by_label_contains("it cannot be decided here");
        assert_eq!(harness.query_all_by_label_contains("Handshake has no screen for it yet.").count(), 2);
        assert!(harness.query_by_label("Start again").is_none());
    }
}
