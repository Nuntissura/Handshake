//! What waits for the person: one line at the top of the window, and the tab "Jobs" with a row for each.
//! The tab also lists the jobs of the account that run now, in every workspace, so that each can be stopped.
//!
//! Three lists of stopped jobs (`GET /jobs`) and the work that waits in Operator Chat
//! (`GET /operator-chat/routing/waiting`) are read at most every 30 seconds and after each answer. The
//! number at the top counts only what the person can act on. Everything else that waits stands in the tab
//! "Jobs" under "Stopped", so that nothing that waits is hidden; the line tells it until the tab was seen.
//! What was set aside or seen is kept in memory only.
//!
//! This is the only reader of the list of waiting work: the pane of Operator Chat takes it from here.
//!
//! The acts of this file are `POST /jobs/:id/resume`, for a job that was interrupted, and
//! `POST /jobs/:id/cancel`, which stops a job that runs or ends one that stands. What an act did is never
//! assumed: the job is read again afterwards and its state is shown.

use std::collections::HashSet;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use chrono::{DateTime, Local, Utc};
use serde::Deserialize;
use serde_json::Value;

use crate::backend_client::{shared_http_client, AccountContext, HttpMethod, RequestSpec};
use crate::operator_chat_pane::{WaitingList, WaitingPage, WaitingWork};
use crate::pane_registry::{PaneFactory, PaneRenderContext, PaneType};

const ASK_EVERY: Duration = Duration::from_secs(30);
const NOT_READ: &str = "Not everything that waits could be read.";
/// The states in which a job does nothing until somebody acts.
const STOPPED_STATES: [&str; 3] = ["stalled", "awaiting_user", "awaiting_validation"];
/// The states in which a job goes on by itself.
const ACTIVE_STATES: [&str; 2] = ["running", "queued"];
/// The most jobs that one answer of `GET /jobs` holds.
const JOBS_IN_ONE_ANSWER: usize = 200;
/// One page of the waiting work looks at 60 requests at most, also those that were answered before. The
/// pages after the first are read only while the tab "Jobs" is open.
const PAGES_IN_ONE_ROUND: usize = 10;

/// Status and body of an answer; a body that is not JSON comes as a text. `Err` when there was no answer.
pub(crate) type Answer = Result<(u16, Value), String>;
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

pub(crate) async fn send(account: AccountContext, request: RequestSpec) -> Answer {
    let client = shared_http_client();
    let builder = match request.method {
        HttpMethod::Post => client.post(&request.url),
        _ => client.get(&request.url),
    };
    let builder = match &request.body {
        Some(body) => builder.json(body),
        None => builder,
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

/// A job as `GET /jobs` gives it; also read by the Dev Command Center.
#[derive(Clone, Debug, Deserialize)]
pub struct Job {
    pub(crate) job_id: String,
    pub(crate) job_kind: String,
    pub(crate) state: String,
    pub(crate) status_reason: String,
    error_message: Option<String>,
    job_inputs: Option<Value>,
    #[serde(default)]
    pub(crate) job_outputs: Option<Value>,
    #[serde(default)]
    pub(crate) workflow_run_id: Option<String>,
    #[serde(default)]
    pub(crate) trace_id: Option<String>,
    pub(crate) created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

impl Job {
    pub(crate) fn title(&self) -> String {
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
        let title = format!("{name} of {}", local_time(self.created_at));
        match self.what_runs(|text| shorten(&one_line(text), 160)) {
            Some(what) => format!("{title}: {what}"),
            None => title,
        }
    }

    /// What "Start again" runs, with each text as `show` gives it. The person must see it before the click,
    /// because another sign-in can have made the job. `None` when the stored input does not tell it in
    /// words that a person can judge.
    fn what_runs(&self, show: impl Fn(&str) -> String) -> Option<String> {
        let inputs = self.job_inputs.as_ref()?;
        let text = |name: &str| inputs[name].as_str().filter(|text| !text.trim().is_empty());
        let texts = |name: &str| inputs[name].as_array().into_iter().flatten().filter_map(Value::as_str);
        match self.job_kind.as_str() {
            "terminal_exec" => {
                let mut command = text("program")?.to_owned();
                for argument in texts("args") {
                    if argument.is_empty() || argument.contains(char::is_whitespace) {
                        command.push_str(&format!(" \"{argument}\""));
                    } else {
                        command.push_str(&format!(" {argument}"));
                    }
                }
                let folder = text("cwd").map(|folder| format!(" in the folder {}", show(folder)));
                Some(show(&command) + &folder.unwrap_or_default())
            }
            "model_run" => {
                let model = show(text("model_id")?);
                let prompt = text("prompt").map(|prompt| format!(" with the text: {}", show(prompt)));
                Some(format!("model {model}{}", prompt.unwrap_or_default()))
            }
            "media_downloader" => {
                let sources = texts("sources").collect::<Vec<_>>().join(", ");
                (!sources.is_empty()).then(|| show(&sources))
            }
            _ => None,
        }
    }

    fn input_is_set(&self, name: &str) -> bool {
        self.job_inputs.as_ref().is_some_and(|inputs| match &inputs[name] {
            Value::Null => false,
            Value::Object(entries) => !entries.is_empty(),
            _ => true,
        })
    }

    /// Whether the person can go on with it from here: the resume route takes it, the row says what runs,
    /// and starting it again is no approval that the person could not see. A micro task run can stop at such
    /// questions.
    pub(crate) fn can_start_again(&self) -> bool {
        self.state == "stalled" && self.what_runs(str::to_owned).is_some()
    }

    /// Whether the job has not ended, so that the cancel route can take it.
    pub(crate) fn can_stop(&self) -> bool {
        !matches!(self.state.as_str(), "completed" | "completed_with_issues" | "cancelled" | "failed" | "poisoned")
    }

    pub(crate) fn why_it_stands(&self) -> &'static str {
        if self.can_start_again() && self.job_kind == "model_run" && self.input_is_set("cloud_escalation_bundle") {
            return "It was interrupted. Start it again from the beginning? Its text is sent to the cloud provider \
                    again.";
        }
        if self.can_start_again() {
            return "It was interrupted. Start it again from the beginning? What it had already done may be done a \
                    second time.";
        }
        match (self.state.as_str(), self.job_kind.as_str(), self.status_reason.as_str()) {
            ("running", ..) => "It runs.",
            ("queued", ..) => "It waits in the queue and starts by itself.",
            ("awaiting_user", "model_run", "paused_cloud_consent") => {
                "It asked for a cloud model, but its permission for the cloud is missing or does not hold. The \
                 permission cannot be added afterwards, so this session cannot go on. Choose a cloud model in \
                 Operator Chat instead, or start the session again with a local model."
            }
            ("awaiting_user", _, "procedural_write_requires_review") => {
                "It proposes changes to the memory that a person must review first. Handshake has no screen for \
                 this review yet, so it cannot be decided here. The changes are not applied."
            }
            ("stalled", ..) => {
                "It was interrupted. Handshake cannot show here what it would do, so it cannot be started again here."
            }
            _ => "This job waits. Handshake has no screen for it yet.",
        }
    }

    fn key(&self) -> String {
        format!("job.{}", self.job_id)
    }

    fn row(&self) -> Row {
        Row {
            key: self.key(),
            text: format!("{}. {}", self.title(), self.why_it_stands()),
            act: self.can_start_again().then(|| Act::StartAgain(self.clone())),
            stop: self.can_stop().then(|| self.clone()),
            stop_asked: false,
            close: None,
            not_now: false,
            details: self.details(),
        }
    }

    pub(crate) fn details(&self) -> Vec<String> {
        let mut lines = vec![
            format!("Job {}", self.job_id),
            format!("Kind {}, state {}, reason {}", self.job_kind, self.state, self.status_reason),
            format!("Last change {}", local_time(self.updated_at)),
        ];
        lines.extend(self.error_message.iter().map(|error| format!("Message: {error}")));
        if self.state == "stalled" {
            lines.push("Handshake closed or changed the workspace while it ran.".to_owned());
        }
        lines.extend(self.what_runs(str::to_owned).map(|what| format!("It runs: {what}")));
        let sign_in = self.job_inputs.as_ref().and_then(|inputs| inputs["auth"]["mode"].as_str());
        if self.job_kind == "media_downloader" && sign_in.is_some_and(|mode| mode != "none") {
            lines.push("It uses a stored sign-in for the site.".to_owned());
        }
        if self.input_is_set("env_overrides") {
            // Neither names nor values: they can be secrets.
            lines.push("It also sets environment values.".to_owned());
        }
        lines
    }
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn shorten(text: &str, most: usize) -> String {
    let mut short = text.chars().take(most).collect::<String>();
    if short.len() < text.len() {
        short.push('…');
    }
    short
}

fn local_time(at: DateTime<Utc>) -> String {
    at.with_timezone(&Local).format("%d %B, %H:%M").to_string()
}

/// The row for work that waits in Operator Chat, and whether the person can act on it. `None` while the
/// validator works on it.
fn work_row(work: &WaitingWork) -> Option<(Row, bool)> {
    let validator = work.validator.as_ref().map(|validator| validator.state.as_str());
    let (text, can_act) = match (work.lease_has_ended, work.waits_for.as_str(), validator) {
        (true, "operator", _) => (
            "Handshake was restarted or interrupted, so this work can no longer be approved. Open it to copy the \
             text, then end the run.",
            false,
        ),
        (true, ..) => (
            "Handshake was restarted or interrupted, so this work can no longer be reviewed. Open it to copy the \
             text, then end the run.",
            false,
        ),
        (false, "operator", _) => ("A model finished its work and asks for your approval.", true),
        (false, _, Some("ready")) => {
            ("A model finished its work. The review by the validator starts when you ask for it.", true)
        }
        (false, _, Some("busy")) => return None,
        (false, ..) => (
            "The validator of this work is gone, so it can no longer be reviewed. Open it to copy the text, then \
             end the run.",
            false,
        ),
    };
    let request = work.request.text.as_deref().unwrap_or_default();
    let words = one_line(request);
    let asked = if words.is_empty() { words } else { format!(" You asked: {}", shorten(&words, 120)) };
    let row = Row {
        key: format!("work.{}.{}", work.execution_id, work.stage_id),
        text: format!("Operator Chat. {text}{asked}"),
        act: Some(Act::Open(Open::Work {
            execution_id: work.execution_id.clone(),
            stage_id: work.stage_id.clone(),
        })),
        stop: None,
        stop_asked: false,
        close: None,
        not_now: false,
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

/// A job that the person started again or stopped, until its row is closed.
struct Followed {
    job: Job,
    phase: Phase,
    /// Set when the last click was "Stop".
    stop: Option<StopAnswer>,
    /// Its row stood under "Running" at the first click and stays there.
    in_running: bool,
    /// Why the start or the stop was refused or has no answer yet, for "Details".
    trouble: Option<String>,
    /// Set when the start got no answer: until then a job that still stands may be about to start.
    unanswered: Option<Instant>,
}

/// What the request to stop has answered so far.
#[derive(Clone, Copy, PartialEq)]
enum StopAnswer {
    Waited,
    Accepted,
    Refused,
    Missing,
}

/// The part of the tab in which the row of a job stands.
#[derive(Clone, Copy)]
enum Place {
    Waits,
    Running,
    Stopped,
}

#[derive(Clone, Copy, PartialEq)]
enum Phase {
    /// No state of the job was read since the click.
    Asked,
    /// `job` was read after the click.
    Read,
    /// The job could not be read after the click, or what was read does not tell whether it starts.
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
    /// The jobs that run or wait in the queue, of every workspace of the account.
    active: [Read<Vec<Job>>; 2],
    /// The pages that were read; `next` is set when they did not reach the oldest request.
    work: Read<Arc<WaitingPage>>,
    work_pages: usize,
    /// Somebody answered since `work` was asked for.
    work_outdated: bool,
    /// A read of the work is on its way. Its answer is dropped when `work_epoch` has changed.
    work_asked: bool,
    work_epoch: u64,
    next_work: Option<Instant>,
    /// The tab "Jobs" was drawn since the last poll, and before it.
    tab_drawn: bool,
    tab_open: bool,
    followed: Vec<Followed>,
    /// The job whose row asks "Stop for good?".
    stop_asked: Option<String>,
    /// The keys of the jobs that the person does not want to start now.
    set_aside: HashSet<String>,
    /// What the person saw in the tab: the keys of stopped things, and the note about unreadable ones.
    seen: HashSet<String>,
    open: Option<Open>,
}

impl State {
    fn followed(&mut self, job_id: &str) -> Option<&mut Followed> {
        self.followed.iter_mut().find(|followed| followed.job.job_id == job_id)
    }

    /// A click on a job: from here on its row tells what the click did.
    fn follow(&mut self, job: Job, stop: Option<StopAnswer>) {
        let in_running = match self.followed(&job.job_id) {
            Some(before) => before.in_running,
            None => ACTIVE_STATES.contains(&job.state.as_str()),
        };
        self.followed.retain(|followed| followed.job.job_id != job.job_id);
        self.stop_asked = None;
        // When it stops once more, that is news.
        let key = job.key();
        self.set_aside.remove(&key);
        self.seen.remove(&key);
        self.followed
            .push(Followed { job, phase: Phase::Asked, stop, in_running, trouble: None, unanswered: None });
    }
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
    /// The job that "Stop" ends.
    stop: Option<Job>,
    /// The row asks before it ends a job for good.
    stop_asked: bool,
    /// Set for the result of a click: the job whose row can be closed.
    close: Option<String>,
    /// The row can be set aside.
    not_now: bool,
    details: Vec<String>,
}

#[derive(Default)]
struct View {
    /// What the person can act on, and the results of clicks.
    rows: Vec<Row>,
    running: Vec<Row>,
    stopped: Vec<Row>,
    /// How many of `stopped` the person has not seen yet.
    new_stopped: usize,
    /// What is not known, for the tab.
    notes: Vec<String>,
    /// The one note that the line shows too, until it was seen in the tab.
    unreadable: Option<String>,
    unreadable_is_new: bool,
    /// More things may wait than are listed.
    more: bool,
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
    Stop(Job),
    /// The row of this job asks "Stop for good?"; `None` takes the question back.
    AskStop(Option<String>),
    Close(String),
    /// Sets the row with this key aside.
    NotNow(String),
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

    /// Sends a request. `read` takes the answer apart without the lock; `done` stores the result under the
    /// same lock that found the workspace unchanged. After a change of the workspace nothing is stored.
    fn ask<T: 'static>(
        &self,
        request: RequestSpec,
        read: fn(Answer) -> T,
        done: impl FnOnce(MutexGuard<'_, State>, &Self, T) + Send + 'static,
    ) {
        let Some(backend) = &self.backend else { return };
        let epoch = {
            let mut state = self.lock();
            state.open_requests += 1;
            state.epoch
        };
        let items = self.clone();
        backend.send(request, Box::new(move |answer| {
            let result = read(answer);
            let mut state = items.lock();
            if state.epoch != epoch {
                return;
            }
            state.open_requests -= 1;
            let frame = state.frame.clone();
            done(state, &items, result);
            if let Some(frame) = frame {
                frame.request_repaint();
            }
        }));
    }

    /// Reads everything again when it is time. Only for the open workspace of a signed-in person, once in
    /// each frame.
    pub(crate) fn poll(&self, ctx: &egui::Context, workspace_id: &str) {
        if self.backend.is_none() || workspace_id.is_empty() {
            return;
        }
        let now = Instant::now();
        let (read_jobs, work) = {
            let mut state = self.lock();
            if state.workspace != workspace_id {
                *state = State {
                    workspace: workspace_id.to_owned(),
                    epoch: state.epoch + 1,
                    work_epoch: state.work_epoch + 1,
                    set_aside: std::mem::take(&mut state.set_aside),
                    seen: std::mem::take(&mut state.seen),
                    ..State::default()
                };
            }
            state.frame = Some(ctx.clone());
            state.tab_open = std::mem::take(&mut state.tab_drawn);
            let due = |at: Option<Instant>| !at.is_some_and(|at| at > now);
            let read_jobs = state.open_requests == 0 && due(state.next_round);
            if read_jobs {
                state.next_round = Some(now + ASK_EVERY);
            }
            let work = if state.work_asked {
                None
            } else if due(state.next_work) {
                state.next_work = Some(now + ASK_EVERY);
                Some((WaitingPage::default(), 1))
            } else {
                // The tab was opened after the first page was read.
                let further = state.tab_open && !state.work_outdated && state.work_pages < PAGES_IN_ONE_ROUND;
                let found = state.work.value.as_ref().filter(|found| further && found.next.is_some());
                found.map(|found| (WaitingPage::clone(found), state.work_pages + 1))
            };
            let work = work.map(|(found, page)| (found, page, state.work_epoch));
            state.work_asked |= work.is_some();
            if let Some(at) = [state.next_round, state.next_work].into_iter().flatten().filter(|at| *at > now).min() {
                ctx.request_repaint_after(at - now);
            }
            (read_jobs, work)
        };
        if let Some((found, page, epoch)) = work {
            self.read_work(found, page, epoch);
        }
        if read_jobs {
            self.read_jobs(workspace_id);
        }
    }

    fn read_jobs(&self, workspace_id: &str) {
        for (list, job_state) in STOPPED_STATES.into_iter().enumerate() {
            let request = self.get("/jobs", &[("status", job_state), ("wsid", workspace_id)]);
            self.ask(request, read_as::<Vec<Job>>, move |mut state, _, jobs| state.jobs[list].store(jobs));
        }
        for (list, job_state) in ACTIVE_STATES.into_iter().enumerate() {
            // Without a workspace: paid work can be stopped from here wherever it was started. The backend
            // gives a sign-in the jobs of its own account only.
            let request = self.get("/jobs", &[("status", job_state)]);
            self.ask(request, read_as::<Vec<Job>>, move |mut state, _, jobs| state.active[list].store(jobs));
        }
        let moving = self.lock().followed.iter()
            .filter(|followed| {
                followed.phase != Phase::Read || matches!(followed.job.state.as_str(), "queued" | "running")
            })
            .map(|followed| followed.job.job_id.clone())
            .collect::<Vec<_>>();
        for job_id in moving {
            self.read_followed(job_id);
        }
    }

    /// Reads the page after `found`, and the ones behind it while the tab "Jobs" is open.
    fn read_work(&self, mut found: WaitingPage, page: usize, epoch: u64) {
        let before = found.next.map(|next| next.to_string());
        let mut query = vec![("limit", "20")];
        query.extend(before.as_deref().map(|before| ("before", before)));
        let request = self.get("/operator-chat/routing/waiting", &query);
        self.ask(request, read_as::<WaitingPage>, move |mut state, items, answer| {
            if state.work_epoch != epoch {
                return;
            }
            let result = answer.map(|answer| {
                found.waiting.extend(answer.waiting);
                found.unreadable.extend(answer.unreadable);
                found.next = answer.next;
                found
            });
            let further = match result {
                Ok(found) if found.next.is_some() && state.tab_open && page < PAGES_IN_ONE_ROUND => found,
                result => {
                    // After a failure the next round begins with the first page again.
                    state.work_pages = if result.is_ok() { page } else { PAGES_IN_ONE_ROUND };
                    state.work_outdated &= result.is_err();
                    state.work.store(result.map(Arc::new));
                    state.work_asked = false;
                    return;
                }
            };
            drop(state);
            items.read_work(further, page + 1, epoch);
        });
    }

    fn stop(&self, job: Job) {
        let job_id = job.job_id.clone();
        self.lock().follow(job, Some(StopAnswer::Waited));
        let request = RequestSpec {
            method: HttpMethod::Post,
            url: format!("{}/jobs/{job_id}/cancel", self.base_url),
            body: None,
        };
        self.ask(request, |answer| answer, move |mut state, items, answer| {
            let (stop, trouble) = match answer {
                Ok((200..=299, _)) => (StopAnswer::Accepted, None),
                Ok((status, body)) => {
                    (StopAnswer::Refused, Some(format!("Answer to the stop: status {status}: {body}")))
                }
                Err(error) => (StopAnswer::Missing, Some(format!("No answer to the stop: {error}"))),
            };
            if let Some(followed) = state.followed(&job_id) {
                followed.stop = Some(stop);
                followed.trouble = trouble;
            }
            // A run that was told to stop ends at once, so look again soon.
            state.next_round = Some(Instant::now() + Duration::from_secs(2));
            drop(state);
            items.read_followed(job_id);
        });
    }

    fn start_again(&self, job: Job) {
        let job_id = job.job_id.clone();
        self.lock().follow(job, None);
        let request = RequestSpec {
            method: HttpMethod::Post,
            url: format!("{}/jobs/{job_id}/resume", self.base_url),
            body: None,
        };
        // The answer comes when the job has ended, which can be after the time limit of this request. The
        // job goes on without the request, so only its own state tells what happened.
        self.ask(request, |answer| answer, move |mut state, items, answer| {
            // Without an answer the job gets time to start before a read of it can tell that it stands.
            let unanswered = answer.is_err().then(|| Instant::now() + ASK_EVERY);
            let trouble = match answer {
                Ok((200..=299, _)) => None,
                Ok((status, body)) => Some(format!("Answer to the start: status {status}: {body}")),
                Err(error) => Some(format!("No answer to the start yet: {error}")),
            };
            // A start that ends because the person stopped the job says nothing new.
            if let Some(followed) = state.followed(&job_id).filter(|followed| followed.stop.is_none()) {
                followed.unanswered = unanswered;
                followed.trouble = trouble;
                state.next_round = unanswered;
            }
            drop(state);
            items.read_followed(job_id);
        });
    }

    fn read_followed(&self, job_id: String) {
        let request = self.get(&format!("/jobs/{job_id}"), &[]);
        self.ask(request, read_as::<Job>, move |mut state, _, result| {
            let Some(followed) = state.followed(&job_id) else { return };
            match result {
                Ok(job) => {
                    let too_early = job.state == "stalled"
                        && followed.unanswered.is_some_and(|until| Instant::now() < until);
                    followed.job = job;
                    followed.phase = if too_early { Phase::Unclear } else { Phase::Read };
                }
                Err(error) => {
                    followed.phase = Phase::Unclear;
                    followed.trouble = Some(format!("The job could not be read: {error}"));
                }
            }
        });
    }

    /// The place that a click asked for, once.
    pub(crate) fn take_open(&self) -> Option<Open> {
        self.lock().open.take()
    }

    fn view(&self) -> View {
        let state = self.lock();
        let mut view = View { loaded: state.work.value.is_some(), ..View::default() };
        view.failures.extend(state.work.failure.clone());
        let mut jobs = state.followed.iter()
            .map(|followed| {
                let place = if followed.in_running { Place::Running } else { Place::Waits };
                (&followed.job, followed_row(followed), place)
            })
            .collect::<Vec<_>>();
        let mut known = state.followed.iter().map(|followed| followed.job.job_id.as_str()).collect::<HashSet<_>>();
        if let Some(page) = &state.work.value {
            for (row, can_act) in page.waiting.iter().filter_map(work_row) {
                let list = if can_act { &mut view.rows } else { &mut view.stopped };
                list.push(row);
            }
            view.unreadable = match page.unreadable.len() {
                0 => None,
                1 => Some("One item of Operator Chat cannot be read. It may wait for you.".to_owned()),
                many => Some(format!("{many} items of Operator Chat cannot be read. They may wait for you.")),
            };
            view.unreadable_is_new = view.unreadable.as_ref().is_some_and(|note| !state.seen.contains(note));
            view.more = page.next.is_some() || view.unreadable.is_some();
            if page.next.is_some() {
                view.notes.push(if state.work_pages < PAGES_IN_ONE_ROUND {
                    "Handshake is still looking at older requests of Operator Chat.".to_owned()
                } else {
                    "The oldest requests of Operator Chat were not looked at.".to_owned()
                });
            }
        }
        for read in &state.jobs {
            view.loaded &= read.value.is_some();
            view.failures.extend(read.failure.clone());
            let list = read.value.as_deref().unwrap_or_default();
            if list.len() >= JOBS_IN_ONE_ANSWER {
                view.notes.push(format!("There may be more stopped jobs: only the newest {JOBS_IN_ONE_ANSWER} are read."));
            }
            for job in list {
                if known.insert(&job.job_id) {
                    let mut row = job.row();
                    let waits = job.can_start_again() && !state.set_aside.contains(&row.key);
                    row.not_now = waits;
                    jobs.push((job, row, if waits { Place::Waits } else { Place::Stopped }));
                }
            }
        }
        for read in &state.active {
            view.loaded &= read.value.is_some();
            view.failures.extend(read.failure.clone());
            let list = read.value.as_deref().unwrap_or_default();
            if list.len() >= JOBS_IN_ONE_ANSWER {
                view.notes.push(format!("There may be more running jobs: only the newest {JOBS_IN_ONE_ANSWER} are read."));
            }
            for job in list {
                if known.insert(&job.job_id) {
                    jobs.push((job, job.row(), Place::Running));
                }
            }
        }
        // By age alone: a job keeps its place when it is started again, so that no other button comes under
        // the pointer.
        jobs.sort_by(|(a, ..), (b, ..)| (b.created_at, &b.job_id).cmp(&(a.created_at, &a.job_id)));
        for (job, mut row, place) in jobs {
            row.stop_asked = state.stop_asked.as_deref() == Some(job.job_id.as_str());
            let list = match place {
                Place::Waits => &mut view.rows,
                Place::Running => &mut view.running,
                Place::Stopped => &mut view.stopped,
            };
            list.push(row);
        }
        view.new_stopped = view.stopped.iter().filter(|row| !state.seen.contains(&row.key)).count();
        view
    }

    /// The line at the top of the window; the rows stand in the tab. It is there only when something waits
    /// for the person, something stopped that the person has not seen in the tab, or a list could not be read.
    pub(crate) fn show_line(&self, ctx: &egui::Context, allow_actions: bool) {
        let view = self.view();
        let number = view.number();
        if number == 0 && view.new_stopped == 0 && !view.unreadable_is_new && view.failures.is_empty() {
            return;
        }
        let mut show_jobs = false;
        egui::TopBottomPanel::top("handshake_waiting_items").show(ctx, |ui| {
            ui.horizontal_wrapped(|ui| {
                if number > 0 {
                    let at_least = if view.more { "At least " } else { "" };
                    let words = if number == 1 { "thing waits" } else { "things wait" };
                    let count = ui.strong(format!("{at_least}{number} {words} for you."));
                    crate::accessibility::emit_interactive_node(ctx, count.id, "waiting-items.count");
                }
                if view.new_stopped > 0 {
                    let words = if view.new_stopped == 1 { "thing has" } else { "things have" };
                    let stopped = ui.label(format!("{} {words} stopped.", view.new_stopped));
                    crate::accessibility::emit_interactive_node(ctx, stopped.id, "waiting-items.stopped");
                }
                if let Some(note) = view.unreadable.as_ref().filter(|_| view.unreadable_is_new) {
                    ui.label(note);
                }
                if !view.failures.is_empty() {
                    ui.label(NOT_READ);
                }
                show_jobs = button(ui, "Show all in the tab Jobs", "waiting-items.show-jobs");
            });
        });
        if show_jobs && allow_actions {
            self.apply(ctx, Click::Act(Act::Open(Open::Jobs)));
        }
    }

    fn show_pane(&self, ui: &mut egui::Ui, prefix: &str) {
        if self.lock().workspace.is_empty() {
            ui.label("Sign in and choose a workspace to see what waits for you.");
            return;
        }
        let view = self.view();
        {
            // The person sees everything that stopped from here on.
            let mut state = self.lock();
            state.tab_drawn = true;
            state.seen.extend(view.stopped.iter().map(|row| row.key.clone()).chain(view.unreadable.clone()));
        }
        if view.new_stopped > 0 || view.unreadable_is_new {
            // The line at the top was drawn before.
            ui.ctx().request_repaint();
        }
        let mut clicked = None;
        egui::ScrollArea::vertical().show(ui, |ui| {
            if !view.failures.is_empty() {
                ui.label(format!("{NOT_READ} Handshake asks again every 30 seconds."));
                details_fold(ui, &format!("{prefix}failures.details"), |ui| {
                    for failure in &view.failures {
                        ui.label(failure);
                    }
                });
            } else if !view.loaded {
                ui.label("Handshake is looking for what waits.");
            } else if view.number() == 0 && !view.more && view.notes.is_empty() {
                ui.label("Nothing waits for you.");
            }
            for note in view.unreadable.iter().chain(&view.notes) {
                ui.label(note);
            }
            show_rows(ui, prefix, &view.rows, &mut clicked);
            if !view.running.is_empty() {
                ui.add_space(8.0);
                ui.strong("Running");
                show_rows(ui, prefix, &view.running, &mut clicked);
            }
            if !view.stopped.is_empty() {
                ui.add_space(8.0);
                ui.strong("Stopped");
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
            Click::Stop(job) => self.stop(job),
            Click::AskStop(job_id) => self.lock().stop_asked = job_id,
            Click::Act(Act::Open(open)) => self.lock().open = Some(open),
            Click::Close(job_id) => {
                let mut state = self.lock();
                state.followed.retain(|followed| followed.job.job_id != job_id);
                // The lists can be older than the click.
                let state = &mut *state;
                for jobs in state.jobs.iter_mut().chain(&mut state.active).filter_map(|read| read.value.as_mut()) {
                    jobs.retain(|job| job.job_id != job_id);
                }
                state.next_round = None;
            }
            Click::NotNow(key) => {
                let mut state = self.lock();
                state.followed.retain(|followed| followed.job.key() != key);
                state.seen.insert(key.clone());
                state.set_aside.insert(key);
            }
        }
        ctx.request_repaint();
    }
}

/// One sentence of what is true after "Stop", from the state that was read.
fn stopped_text(stop: StopAnswer, phase: Phase, job_state: &str) -> &'static str {
    match (phase, job_state) {
        (Phase::Asked, _) => "Handshake was asked to stop it.",
        (Phase::Unclear, _) => "It is not known yet whether it stopped. Handshake looks again every 30 seconds.",
        (Phase::Read, "cancelled") => "It was stopped.",
        (Phase::Read, "completed" | "completed_with_issues") => "It was done before it was stopped.",
        (Phase::Read, "failed" | "poisoned") => "It failed. The reason is under Details.",
        (Phase::Read, _) => match stop {
            StopAnswer::Waited | StopAnswer::Accepted => "Stopping was asked for. It is not stopped yet.",
            StopAnswer::Refused => "It was not stopped. The reason is under Details.",
            StopAnswer::Missing => "The stop got no answer and it is not stopped. Try it again.",
        },
    }
}

/// One sentence of what is true after "Start again", from the state that was read.
fn started_text(followed: &Followed) -> &'static str {
    let job = &followed.job;
    match (followed.phase, job.state.as_str()) {
        (Phase::Asked, _) => "Handshake was asked to start it again.",
        (Phase::Unclear, _) => "It is not known yet whether it started. Handshake looks again every 30 seconds.",
        (Phase::Read, "queued") => "It is in the queue and starts by itself.",
        (Phase::Read, "running") => "It runs again.",
        (Phase::Read, "completed") => "It ran again and is done.",
        (Phase::Read, "completed_with_issues") => "It ran again and is done, with issues.",
        (Phase::Read, "cancelled") => "It was cancelled.",
        (Phase::Read, "failed" | "poisoned") => "It failed. The reason is under Details.",
        (Phase::Read, "stalled") if followed.unanswered.is_none() => {
            "It did not start. Try it again. The reason is under Details."
        }
        (Phase::Read, _) => job.why_it_stands(),
    }
}

/// The row of a job after a click.
fn followed_row(followed: &Followed) -> Row {
    let job = &followed.job;
    let text = match followed.stop {
        Some(stop) => stopped_text(stop, followed.phase, &job.state),
        None => started_text(followed),
    };
    let mut row = job.row();
    row.text = format!("{}. {text}", job.title());
    // While a stop is on its way, nothing else is offered for the job.
    let stopping = matches!(followed.stop, Some(StopAnswer::Waited | StopAnswer::Accepted));
    if stopping {
        row.stop = None;
    }
    if followed.phase != Phase::Read || stopping {
        row.act = None;
    }
    row.not_now = row.act.is_some();
    // While the result is unclear, closing it would bring back "Start again" from the list.
    row.close = (followed.phase == Phase::Read && !row.not_now).then(|| job.job_id.clone());
    row.details.extend(followed.trouble.clone());
    row
}

/// The second click of a double click does nothing: after the first one another row can stand there.
fn button(ui: &mut egui::Ui, text: &str, author_id: &str) -> bool {
    let button = ui.button(text);
    crate::accessibility::emit_interactive_node(ui.ctx(), button.id, author_id);
    let clicked = button.clicked() && !crate::accessibility::is_repeated_click(ui.ctx());
    if clicked {
        crate::mcp::argus::acknowledge_action_effect_allow_target_transition(ui.ctx(), author_id);
    }
    clicked
}

/// One text with its buttons for each row. `prefix` keeps the author ids of two open tabs apart.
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
                if row.not_now && button(ui, "Not now", &author("not-now")) {
                    *clicked = Some(Click::NotNow(row.key.clone()));
                }
                if let Some(job) = &row.stop {
                    if ACTIVE_STATES.contains(&job.state.as_str()) {
                        if button(ui, "Stop", &author("stop")) {
                            *clicked = Some(Click::Stop(job.clone()));
                        }
                    } else if !row.stop_asked {
                        // A job that stands cannot be continued after this: the button says so and the row asks.
                        if button(ui, "Stop for good", &author("stop")) {
                            *clicked = Some(Click::AskStop(Some(job.job_id.clone())));
                        }
                    } else {
                        ui.label("Stop for good?");
                        if button(ui, "Yes", &author("stop-yes")) {
                            *clicked = Some(Click::Stop(job.clone()));
                        }
                        if button(ui, "No", &author("stop-no")) {
                            *clicked = Some(Click::AskStop(None));
                        }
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

impl WaitingList for WaitingItems {
    /// `None` until the first read and after `read_waiting_work_again`. A new list is a new `Arc`.
    fn waiting_work(&self) -> (Option<Arc<WaitingPage>>, bool) {
        let state = self.lock();
        let work = state.work.value.clone().filter(|_| !state.work_outdated);
        (work, state.work.failure.is_some())
    }

    /// What `waiting_work` gives afterwards was asked for after this call. The jobs are not read.
    fn read_waiting_work_again(&self) {
        let frame = {
            let mut state = self.lock();
            state.work_outdated = true;
            state.work.failure = None;
            state.work_asked = false;
            state.work_epoch += 1;
            state.next_work = None;
            state.frame.clone()
        };
        if let Some(frame) = frame {
            frame.request_repaint();
        }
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
    use crate::operator_chat_pane::{
        LaunchCell, ModelsCell, OperatorChatBackend, OperatorChatLaunchPaneFactory, OperatorChatLaunchSelection,
        OperatorChatModelInventory, OperatorChatRoutingAction, RoutingCell, SelectionCell, TranscriptCell,
    };
    use crate::pane_registry::{DirtyState, LockState, PaneAuthority, PaneRecord};
    use crate::test_picture::picture;
    use egui_kittest::kittest::Queryable;
    use egui_kittest::Harness;
    use serde_json::json;

    const BASE: &str = "http://127.0.0.1:9";
    const JOB: &str = "018f0000-0000-7000-8000-000000000001";

    /// Answers at once and keeps every request. `null` stands for no answer.
    struct TestBackend {
        sent: Mutex<Vec<RequestSpec>>,
        answer: Box<dyn Fn(&RequestSpec) -> Value + Send + Sync>,
    }

    impl Backend for TestBackend {
        fn send(&self, request: RequestSpec, done: Done) {
            let answer = (self.answer)(&request);
            self.sent.lock().unwrap().push(request);
            done(if answer.is_null() { Err("no answer".to_owned()) } else { Ok((200, answer)) });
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
            "job_inputs": { "program": "cargo", "args": ["check"], "cwd": "D:/project",
                "env_overrides": { "API_KEY": "secret-value" } },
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

    /// The line at the top with the tab "Jobs", or alone.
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
        const NEWER: &str = "018f0000-0000-7000-8000-000000000002";
        let (items, backend) = items(|request| {
            if request.url.contains("status=stalled") {
                json!([
                    job(JOB, "terminal_exec", "stalled", "stalled"),
                    job(NEWER, "terminal_exec", "stalled", "stalled"),
                ])
            } else if request.url.ends_with(JOB) {
                job(JOB, "terminal_exec", "running", "running")
            } else {
                nothing(request)
            }
        });
        let mut harness = screen(&items, true);
        harness.get_by_label("2 things wait for you.");
        let what = ": cargo check in the folder D:/project. It was interrupted.";
        assert_eq!(harness.query_all_by_label_contains(what).count(), 2, "what runs is shown before the click");
        for row in items.view().rows {
            let told = format!("{} {}", row.text, row.details.join(" "));
            assert!(told.contains("It also sets environment values."));
            assert!(!told.contains("API_KEY") && !told.contains("secret-value"));
        }
        let mut download = job(JOB, "media_downloader", "stalled", "stalled");
        download["job_inputs"] = json!({
            "sources": ["https://example.org/a"],
            "auth": { "mode": "stage_session", "stage_session_id": "session-7" },
        });
        let told = serde_json::from_value::<Job>(download).unwrap().details().join(" ");
        assert!(told.contains("It uses a stored sign-in for the site."));
        assert!(!told.contains("stage_session") && !told.contains("session-7"));
        backend.sent.lock().unwrap().clear();

        harness.get_all_by_label("Start again").last().unwrap().click();
        harness.run();
        let sent = backend.sent.lock().unwrap().clone();
        let request = |method, path: String| RequestSpec { method, url: format!("{BASE}{path}"), body: None };
        assert_eq!(sent[0], request(HttpMethod::Post, format!("/jobs/{JOB}/resume")));
        assert_eq!(sent[1], request(HttpMethod::Get, format!("/jobs/{JOB}")));
        assert_eq!(sent.iter().filter(|request| request.method == HttpMethod::Post).count(), 1);
        harness.get_by_label_contains("It runs again.");
        harness.get_by_label("1 thing waits for you.");
        harness.get_by_label("Start again");
    }

    #[test]
    fn a_stop_is_told_as_asked_until_the_job_reads_cancelled() {
        let state = Arc::new(Mutex::new("running"));
        let read = state.clone();
        let (items, backend) = items(move |request| {
            if request.url.contains("status=awaiting_user") {
                json!([job(JOB, "micro_task_execution", "awaiting_user", "recorded_answer_kept")])
            } else if request.url.ends_with(JOB) {
                job(JOB, "micro_task_execution", *read.lock().unwrap(), "stopped_by_user")
            } else {
                nothing(request)
            }
        });
        let mut harness = screen(&items, true);
        harness.get_by_label("Stop for good").click();
        harness.run();
        harness.get_by_label("Stop for good?");
        harness.get_by_label("No").click();
        harness.run();
        assert!(!backend.sent.lock().unwrap().iter().any(|request| request.method == HttpMethod::Post));
        harness.get_by_label("Stop for good").click();
        harness.run();
        harness.get_by_label("Yes").click();
        harness.run();
        let posts = backend.sent.lock().unwrap().iter()
            .filter(|request| request.method == HttpMethod::Post)
            .map(|request| request.url.clone())
            .collect::<Vec<_>>();
        assert_eq!(posts, [format!("{BASE}/jobs/{JOB}/cancel")]);
        harness.get_by_label_contains("It is not stopped yet.");
        assert!(harness.query_by_label("Stop").is_none());

        *state.lock().unwrap() = "cancelled";
        items.read_followed(JOB.to_owned());
        harness.run();
        harness.get_by_label_contains("It was stopped.");
        harness.get_by_label("Close");
    }

    #[test]
    fn a_job_that_runs_is_listed_with_stop_wherever_it_was_started() {
        let (items, backend) = items(|request| {
            if request.url.contains("status=running") {
                json!([job(JOB, "model_run", "running", "running")])
            } else if request.url.ends_with(JOB) {
                job(JOB, "model_run", "cancelled", "stopped_by_user")
            } else {
                nothing(request)
            }
        });
        let mut harness = screen(&items, true);
        harness.get_by_label("Running");
        harness.get_by_label_contains("It runs.");
        harness.get_by_label("Nothing waits for you.");
        let every_workspace = format!("{BASE}/jobs?status=running");
        assert!(backend.sent.lock().unwrap().iter().any(|request| request.url == every_workspace));

        harness.get_by_label("Stop").click();
        harness.run();
        harness.get_by_label_contains("It was stopped.");
        harness.get_by_label("Running");
    }

    #[test]
    fn an_unclear_start_cannot_be_closed_or_repeated() {
        let (items, _) = items(|request| {
            if request.method == HttpMethod::Post {
                Value::Null
            } else if request.url.contains("status=stalled") {
                json!([job(JOB, "terminal_exec", "stalled", "stalled")])
            } else if request.url.ends_with(JOB) {
                job(JOB, "terminal_exec", "stalled", "stalled")
            } else {
                nothing(request)
            }
        });
        let mut harness = screen(&items, true);
        harness.get_by_label("Start again").click();
        harness.run();
        harness.get_by_label_contains("It is not known yet whether it started.");
        assert!(harness.query_by_label("Close").is_none());
        assert!(harness.query_by_label("Start again").is_none());
    }

    #[test]
    fn an_answered_start_does_not_shorten_the_wait_of_an_unclear_one() {
        const OTHER: &str = "018f0000-0000-7000-8000-000000000002";
        let (items, _) = items(|request| {
            if request.method == HttpMethod::Post {
                if request.url.contains(JOB) { Value::Null } else { json!({}) }
            } else if request.url.contains("status=stalled") {
                let mut other = job(OTHER, "terminal_exec", "stalled", "stalled");
                other["job_inputs"]["args"] = json!([
                    "test", "--manifest-path", "src/frontend/handshake_native/Cargo.toml", "--features", "integration",
                    "--test", "test_operator_chat_selection_and_transcript_argus", "--", "--nocapture",
                    "--test-threads=1", "a text with blanks",
                ]);
                json!([job(JOB, "terminal_exec", "stalled", "stalled"), other])
            } else if request.url.contains("status=awaiting_user") {
                json!([job("job-cloud", "model_run", "awaiting_user", "paused_cloud_consent")])
            } else if request.url.contains("/routing/waiting") {
                json!({ "waiting": [work("execution-1", false)], "unreadable": [], "next": null })
            } else if request.url.ends_with(JOB) {
                job(JOB, "terminal_exec", "stalled", "stalled")
            } else if request.url.ends_with(OTHER) {
                job(OTHER, "terminal_exec", "running", "running")
            } else {
                nothing(request)
            }
        });
        let mut harness = screen(&items, true);
        // The older job stands below.
        harness.get_all_by_label("Start again").last().unwrap().click();
        harness.run();
        picture(&mut harness, "tab-jobs", &format!("jobs-pane.test.job.{OTHER}.start-again"));
        harness.get_by_label("Start again").click();
        harness.run();
        harness.get_by_label_contains("It runs again.");
        harness.get_by_label_contains("It is not known yet whether it started.");
        assert!(harness.query_by_label("Start again").is_none());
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
        let mut harness = screen(&items, true);
        harness.get_by_label("1 thing waits for you.");
        harness.get_by_label_contains("asks for your approval. You asked: Write a short text.");
        harness.get_all_by_label("Look at the work").next().unwrap().click();
        harness.run();
        assert_eq!(items.take_open(), Some(Open::Work {
            execution_id: "execution-1".to_owned(),
            stage_id: "operator-decision".to_owned(),
        }));
    }

    /// Operator Chat without models, runs or earlier chats.
    struct EmptyChat;

    impl OperatorChatBackend for EmptyChat {
        fn fetch_models(&self, cell: ModelsCell) {
            *cell.lock().unwrap() = Some(Ok(OperatorChatModelInventory::default()));
        }
        fn record_selection(&self, _: OperatorChatLaunchSelection, _: Option<String>, _: SelectionCell) {}
        fn launch(&self, _: uuid::Uuid, _: OperatorChatLaunchSelection, _: &str, _: &str, _: &str, _: Option<&str>, _: LaunchCell) {}
        fn fetch_transcript(&self, _: &str, _: TranscriptCell) {}
        fn routing_action(&self, _: OperatorChatRoutingAction, _: String, _: RoutingCell) {}
    }

    #[test]
    fn the_line_the_tab_and_operator_chat_share_one_request_in_a_round() {
        let (items, backend) = items(|request| {
            if request.url.contains("/routing/waiting") {
                json!({ "waiting": [work("execution-1", false)], "unreadable": [], "next": null })
            } else {
                nothing(request)
            }
        });
        let chat = OperatorChatLaunchPaneFactory::with_backend(Arc::new(EmptyChat))
            .with_waiting_list(Arc::new(items.clone()));
        let record = PaneRecord::new(
            Arc::from("chat"), PaneType::OperatorChatLaunch, "workspace-1", None, LockState::Unlocked,
            DirtyState::Clean, PaneAuthority::Human,
        );
        let mut harness = Harness::builder().with_size(egui::vec2(1280.0, 720.0)).build(move |ctx| {
            items.poll(ctx, "workspace-1");
            items.show_line(ctx, true);
            egui::SidePanel::right("chat").exact_width(640.0).show(ctx, |ui| {
                chat.render(ui, &PaneRenderContext { record: &record, egui_id: egui::Id::new("chat") });
            });
            egui::CentralPanel::default().show(ctx, |ui| items.show_pane(ui, "jobs-pane.test."));
        });
        harness.run();
        assert_eq!(harness.query_all_by_label("Look at the work").count(), 1);
        harness.get_by_label("1 thing waits for you.");
        assert!(harness.query_all_by_label_contains("This work waits for your approval.").count() > 0);
        let sent = backend.sent.lock().unwrap();
        assert_eq!(sent.iter().filter(|request| request.url.contains("/routing/waiting")).count(), 1);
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
        harness.get_by_label("Nothing waits for you.");
        harness.get_by_label("Stopped");
        harness.get_by_label_contains("Choose a cloud model in Operator Chat instead");
        harness.get_by_label_contains("it cannot be decided here");
        assert_eq!(harness.query_all_by_label_contains("Handshake has no screen for it yet.").count(), 2);
        assert!(harness.query_by_label("Start again").is_none());
    }

    #[test]
    fn a_job_can_be_set_aside_and_a_stopped_job_is_told_until_it_was_seen() {
        let (items, _) = items(|request| {
            if request.url.contains("status=stalled") {
                json!([job(JOB, "terminal_exec", "stalled", "stalled")])
            } else if request.url.contains("status=awaiting_user") {
                json!([job("job-cloud", "model_run", "awaiting_user", "paused_cloud_consent")])
            } else {
                nothing(request)
            }
        });
        let mut line = screen(&items, false);
        line.get_by_label("1 thing waits for you.");
        line.get_by_label("1 thing has stopped.");
        picture(&mut line, "line-at-the-top", "waiting-items.count");

        let mut tab = screen(&items, true);
        tab.get_by_label("Not now").click();
        tab.run();
        tab.get_by_label("Nothing waits for you.");
        tab.get_by_label("Start again");
        assert!(tab.query_by_label("Not now").is_none());
        line.run();
        assert!(line.query_by_label("Show all in the tab Jobs").is_none(), "everything was seen, so there is no line");
    }
}
