//! The last readings and the acts on their way, and from them the rows a pane draws. Row and offer ids come
//! from backend ids, so a row keeps its id from one reading to the next and after the app was opened again.

use std::collections::BTreeMap;

use serde_json::Value;

use super::client::{Limits, McpRequest, McpServer, McpStatus};
use crate::waiting_items::Job;

const RETRY_ACTION: &str = "retry_unconfirmed_attempt";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    StopJob { job_id: String },
    ResumeJob { job_id: String },
    /// The signed-in person accepts that what this attempt may have done is done again.
    RetryAttempt { job_id: String, attempt_id: String },
    CancelToolRequest { request_id: String },
    StopToolServer { server_id: String },
}

impl Command {
    fn job_id(&self) -> Option<&str> {
        match self {
            Command::StopJob { job_id }
            | Command::ResumeJob { job_id }
            | Command::RetryAttempt { job_id, .. } => Some(job_id),
            Command::CancelToolRequest { .. } | Command::StopToolServer { .. } => None,
        }
    }
}

/// Why something could not be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    NotPublished,
    Denied,
    Unreachable,
    Status(u16),
    Unexpected,
}

impl Fault {
    fn sentence(self) -> String {
        match self {
            Fault::NotPublished => "this backend does not publish it".to_owned(),
            Fault::Denied => "your login may not see it".to_owned(),
            Fault::Unreachable => "the backend did not answer".to_owned(),
            Fault::Status(status) => format!("the backend reported a fault (status {status})"),
            Fault::Unexpected => {
                "the answer was not understood; the app and the backend may differ in version".to_owned()
            }
        }
    }
}

/// What the backend answered to an act. Accepted is not done: the next reading tells what happened.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ActionAnswer {
    Accepted,
    Refused { status: u16, code: String },
    NoAnswer,
}

pub struct Readings {
    pub jobs: Result<Vec<Job>, Fault>,
    /// The jobs of [`Ticket::followed`] that could be read.
    pub followed: Vec<Job>,
    pub tools: Result<McpStatus, Fault>,
    pub limits: Result<Limits, Fault>,
}

/// Given out before a reading, so that an answer to an older question or to another sign-in is dropped.
pub struct Ticket {
    epoch: u64,
    order: u64,
    /// The jobs that the person acted on. They are read by their id, also after they have ended.
    pub followed: Vec<String>,
}

/// An act that [`Model::begin`] let through.
pub struct Sending {
    epoch: u64,
    offer_id: String,
    pub command: Command,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Offer {
    pub id: String,
    pub label: &'static str,
    /// Asked before the act is carried out.
    pub question: &'static str,
    pub enabled: bool,
    pub command: Command,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Section {
    Jobs,
    ToolServers,
    ToolRequests,
    Limits,
}

#[derive(Clone, Debug)]
pub struct Row {
    pub id: String,
    pub section: Section,
    pub title: String,
    pub state: &'static str,
    /// The row shows what was read before; it can be out of date and offers nothing.
    pub stale: bool,
    pub lines: Vec<String>,
    pub offers: Vec<Offer>,
}

#[derive(Clone, Debug, Default)]
pub struct View {
    /// What could not be read, and what the backend does not publish.
    pub notes: Vec<String>,
    pub rows: Vec<Row>,
}

struct Source<T> {
    value: Option<T>,
    fault: Option<Fault>,
}

impl<T> Default for Source<T> {
    fn default() -> Self {
        Self { value: None, fault: None }
    }
}

impl<T> Source<T> {
    /// After a failed reading the older value stays. A route that is not there keeps nothing.
    fn store(&mut self, result: Result<T, Fault>) {
        match result {
            Ok(value) => *self = Self { value: Some(value), fault: None },
            Err(fault) => {
                if matches!(fault, Fault::NotPublished | Fault::Denied) {
                    self.value = None;
                }
                self.fault = Some(fault);
            }
        }
    }

    fn note(&self, what: &str, notes: &mut Vec<String>) {
        match (self.fault, &self.value) {
            (Some(fault), Some(_)) => {
                notes.push(format!("{what}: {}. What is shown was read before.", fault.sentence()))
            }
            (Some(fault), None) => notes.push(format!("{what}: not available, {}.", fault.sentence())),
            (None, None) => notes.push(format!("{what}: not read yet.")),
            (None, Some(_)) => {}
        }
    }
}

struct Followed {
    job: Job,
    /// The last reading held the job.
    read: bool,
}

struct Sent {
    command: Command,
    row_id: String,
    /// The order of the last ticket when the answer came, and whether the backend accepted the act.
    answered: Option<(u64, bool)>,
}

/// The state of the view for one sign-in and workspace.
#[derive(Default)]
pub struct Model {
    epoch: u64,
    order: u64,
    applied: u64,
    jobs: Source<Vec<Job>>,
    followed: BTreeMap<String, Followed>,
    tools: Source<McpStatus>,
    limits: Source<Limits>,
    /// By offer id: the acts that must not be sent a second time yet.
    sent: BTreeMap<String, Sent>,
    /// By row id: what came back for the last act that was not accepted.
    told: BTreeMap<String, String>,
}

impl Model {
    /// The sign-in or the workspace changed: nothing of the old one is shown, sent or taken over.
    pub fn reset(&mut self) {
        *self = Self { epoch: self.epoch + 1, ..Self::default() };
    }

    pub fn start_read(&mut self) -> Ticket {
        self.order += 1;
        Ticket { epoch: self.epoch, order: self.order, followed: self.followed.keys().cloned().collect() }
    }

    pub fn apply(&mut self, ticket: Ticket, readings: Readings) {
        if ticket.epoch != self.epoch || ticket.order <= self.applied {
            return;
        }
        self.applied = ticket.order;
        self.jobs.store(readings.jobs);
        self.tools.store(readings.tools);
        self.limits.store(readings.limits);
        for (job_id, followed) in &mut self.followed {
            let listed = self.jobs.value.iter().flatten().find(|job| &job.job_id == job_id);
            let by_id = readings.followed.iter().find(|job| &job.job_id == job_id);
            followed.read = self.jobs.fault.is_none() && (by_id.is_some() || listed.is_some());
            if let Some(job) = by_id.or(listed) {
                followed.job = job.clone();
            }
        }
        let jobs_read = self.jobs.fault.is_none();
        let tools_read = self.tools.fault.is_none();
        let followed = &self.followed;
        self.sent.retain(|_, sent| {
            let Some((answered, accepted)) = sent.answered else { return true };
            if ticket.order <= answered {
                return true;
            }
            match &sent.command {
                // A run that was told to stop may still read as running.
                Command::StopJob { job_id } if accepted => followed
                    .get(job_id)
                    .is_some_and(|followed| !followed.read || followed.job.can_stop()),
                Command::StopJob { .. } | Command::ResumeJob { .. } | Command::RetryAttempt { .. } => !jobs_read,
                Command::CancelToolRequest { .. } | Command::StopToolServer { .. } => !tools_read,
            }
        });
    }

    /// The act behind an offer of the current view. `None` when it is not offered any more or not now.
    pub fn begin(&mut self, offer_id: &str) -> Option<Sending> {
        let (row_id, offer) = self.view().rows.into_iter().find_map(|row| {
            let offer = row.offers.into_iter().find(|offer| offer.id == offer_id)?;
            Some((row.id, offer))
        })?;
        if !offer.enabled {
            return None;
        }
        if let Some(job_id) = offer.command.job_id() {
            let job = self.jobs.value.iter().flatten().find(|job| job.job_id == job_id);
            if let Some(job) = job {
                self.followed
                    .entry(job_id.to_owned())
                    .or_insert_with(|| Followed { job: job.clone(), read: true });
            }
        }
        self.told.remove(&row_id);
        self.sent
            .insert(offer.id.clone(), Sent { command: offer.command.clone(), row_id, answered: None });
        Some(Sending { epoch: self.epoch, offer_id: offer.id, command: offer.command })
    }

    pub fn answered(&mut self, sending: &Sending, answer: ActionAnswer) {
        if sending.epoch != self.epoch {
            return;
        }
        let Some(sent) = self.sent.get_mut(&sending.offer_id) else { return };
        match answer {
            ActionAnswer::Accepted => sent.answered = Some((self.order, true)),
            ActionAnswer::NoAnswer => {
                sent.answered = Some((self.order, false));
                self.told.insert(
                    sent.row_id.clone(),
                    "The request got no answer. It is not known whether it arrived.".to_owned(),
                );
            }
            ActionAnswer::Refused { status, code } => {
                self.told.insert(sent.row_id.clone(), format!("Not done: status {status} {code}"));
                self.sent.remove(&sending.offer_id);
            }
        }
    }

    pub fn view(&self) -> View {
        let mut view = View::default();
        self.jobs.note("Jobs", &mut view.notes);
        self.tools.note("Tool servers", &mut view.notes);
        self.limits.note("Limits", &mut view.notes);
        view.notes.push("The microtask queue: not available, the backend does not publish it.".to_owned());

        let mut jobs = BTreeMap::new();
        for job in self.jobs.value.iter().flatten() {
            jobs.insert(job.job_id.as_str(), (job, true));
        }
        for (job_id, followed) in &self.followed {
            jobs.insert(job_id.as_str(), (&followed.job, followed.read || self.jobs.fault.is_some()));
        }
        let mut jobs = jobs.into_values().collect::<Vec<_>>();
        jobs.sort_by(|(a, _), (b, _)| (b.created_at, &b.job_id).cmp(&(a.created_at, &a.job_id)));
        view.rows.extend(jobs.into_iter().map(|(job, read)| self.job_row(job, read)));

        if let Some(tools) = &self.tools.value {
            let stale = self.tools.fault.is_some();
            view.notes.extend(
                tools.configuration_problem.iter().map(|problem| format!("Tool servers: {problem}")),
            );
            view.rows.extend(tools.servers.iter().map(|server| self.server_row(server, stale)));
            view.rows.extend(tools.requests.iter().map(|request| self.request_row(request, stale)));
        }
        if let Some(limits) = &self.limits.value {
            if limits.remaining.get("exhausted").and_then(Value::as_bool) == Some(true) {
                view.notes.push("A limit is used up.".to_owned());
            }
            view.notes.push(format!("Model sessions that run now: {}.", limits.live_sessions));
            view.rows.extend(limit_rows(limits, self.limits.fault.is_some()));
        }
        for row in &mut view.rows {
            row.lines.extend(self.told.get(&row.id).cloned());
        }
        view
    }

    fn offer(
        &self,
        id: String,
        label: &'static str,
        question: &'static str,
        usable: bool,
        command: Command,
    ) -> Offer {
        let enabled = usable && !self.sent.contains_key(&id);
        Offer { id, label, question, enabled, command }
    }

    fn job_row(&self, job: &Job, read: bool) -> Row {
        let id = format!("dcc-job-{}", job.job_id);
        let stale = self.jobs.fault.is_some();
        let active = matches!(job.state.as_str(), "queued" | "running");
        let stop_accepted = self.sent.values().any(|sent| {
            matches!(&sent.command, Command::StopJob { job_id } if *job_id == job.job_id)
                && sent.answered.is_some_and(|(_, accepted)| accepted)
        });
        let state = match job.state.as_str() {
            _ if !read => "Unknown",
            "queued" | "running" | "awaiting_user" | "awaiting_validation" | "stalled" if stop_accepted => {
                "Stop requested"
            }
            "queued" => "Queued",
            "running" => "Running",
            "stalled" => "Stalled",
            "awaiting_user" => "Waiting for you",
            "awaiting_validation" => "Waiting for validation",
            "completed" => "Done",
            "completed_with_issues" => "Done with issues",
            "failed" | "poisoned" => "Failed",
            "cancelled" => "Stopped",
            _ => "Unknown",
        };
        let usable = read && !stale;
        // While one act on the job is on its way, only a stop is offered besides it.
        let idle = usable && !self.sent.values().any(|sent| sent.command.job_id() == Some(job.job_id.as_str()));
        let recovery = job.job_outputs.as_ref().map(|outputs| &outputs["recovery"]);
        let recovery_text = |name: &str| recovery.and_then(|recovery| recovery[name].as_str());
        let retry = recovery_text("attempt_id").filter(|_| {
            job.state == "awaiting_user"
                && recovery
                    .and_then(|recovery| recovery["allowed_actions"].as_array())
                    .is_some_and(|actions| actions.iter().any(|action| action.as_str() == Some(RETRY_ACTION)))
        });
        let kept_answer = job.state == "awaiting_user" && job.status_reason == "recorded_answer_kept";

        let mut lines = Vec::new();
        if !active && retry.is_none() && !kept_answer && job.can_stop() {
            lines.push(job.why_it_stands().to_owned());
        }
        if let Some(reason) = recovery_text("reason") {
            lines.push(format!("Step {}: {reason}.", recovery_text("mt_id").unwrap_or("unknown")));
        }
        lines.extend(recovery_text("attempt_id").map(|attempt| format!("Attempt {attempt}")));
        lines.extend(job.details());
        lines.extend(job.workflow_run_id.iter().map(|run| format!("Run {run}")));
        lines.extend(job.trace_id.iter().map(|trace| format!("Trace {trace}")));

        let job_id = job.job_id.clone();
        let mut offers = Vec::new();
        if let Some(attempt_id) = retry {
            let recorded = recovery.is_some_and(|recovery| recovery["provider_result_recorded"] == true);
            let (label, question) = if recorded {
                ("Run the checks", "The answer of the model is recorded. Run its checks again? The model is not asked again.")
            } else {
                ("Repeat the step", "This step may have been paid already. Repeat it?")
            };
            offers.push(self.offer(
                format!("{id}.retry.{attempt_id}"),
                label,
                question,
                idle,
                Command::RetryAttempt { job_id: job_id.clone(), attempt_id: attempt_id.to_owned() },
            ));
        } else if kept_answer || job.can_start_again() {
            let (label, question) = if kept_answer {
                ("Go on", "Go on with the recorded answer of the model?")
            } else {
                ("Start again", "What it had already done may be done a second time. Start it again?")
            };
            offers.push(self.offer(
                format!("{id}.resume"),
                label,
                question,
                idle,
                Command::ResumeJob { job_id: job_id.clone() },
            ));
        }
        if job.can_stop() {
            let (label, question) = if active {
                ("Stop", "Stop this job? A provider may still bill a request that was already sent.")
            } else {
                ("Stop for good", "End this job? It cannot be continued afterwards.")
            };
            offers.push(self.offer(format!("{id}.stop"), label, question, usable, Command::StopJob { job_id }));
        }
        Row { id, section: Section::Jobs, title: job.title(), state, stale, lines, offers }
    }

    fn server_row(&self, server: &McpServer, stale: bool) -> Row {
        let id = format!("dcc-mcp-server-{}", server.server_id);
        let process = &server.process;
        let state = match process.state.as_str() {
            "not_started" => "Not started",
            "starting" => "Starting",
            "running" => "Running",
            "exited" => "Exited",
            "stopped" => "Stopped",
            "start_unsettled" => "Start not settled",
            "cleanup_failed" => "Cleanup failed",
            "stop_unrecorded" => "Stop not recorded",
            _ => "Unknown",
        };
        let pid = process.pid.map(|pid| format!(", process id {pid}")).unwrap_or_default();
        let mut lines = vec![
            format!("Process: {}{pid}, started {} times", process.state, process.starts),
            format!("Connection: {}", server.connection.as_deref().unwrap_or("none")),
        ];
        if let Some(health) = &server.health {
            lines.push(format!(
                "Requests: {} waiting, {} with unknown outcome, {} timed out; {} reconnects; time limit {} ms",
                health.pending,
                health.unsettled,
                health.timeouts,
                health.reconnect_attempts,
                health.request_timeout_ms
            ));
            lines.extend(health.last_fault.iter().map(|fault| format!("Last fault: {fault}")));
        }
        lines.extend(process.problem.iter().map(|problem| format!("Problem: {problem}")));
        if !server.configured {
            lines.push("It is not in the configuration any more.".to_owned());
        }
        lines.push(format!("Network: {}", server.network.as_deref().unwrap_or("not known")));
        lines.push(format!("Tools: {}", server.tools.join(", ")));
        let offers = matches!(process.state.as_str(), "running" | "starting")
            .then(|| {
                self.offer(
                    format!("{id}.stop"),
                    "Stop server",
                    "Stop this tool server? Requests that run on it can end with an unknown outcome.",
                    !stale,
                    Command::StopToolServer { server_id: server.server_id.clone() },
                )
            })
            .into_iter()
            .collect();
        let title = format!("Tool server {}", server.server_id);
        Row { id, section: Section::ToolServers, title, state, stale, lines, offers }
    }

    fn request_row(&self, request: &McpRequest, stale: bool) -> Row {
        let id = format!("dcc-mcp-request-{}", request.request_id);
        let state = match request.state.as_str() {
            "running" => "Running",
            "completed" => "Done",
            "failed" => "Failed",
            "timed_out" => "Timed out",
            "cancel_requested" => "Stop requested",
            "outcome_unknown" => "Outcome unknown",
            _ => "Unknown",
        };
        let mut lines = vec![
            format!("Request {}, job {}", request.request_id, request.job_id),
            format!("Started {}", request.started_at),
        ];
        lines.extend(request.finished_at.iter().map(|at| format!("Finished {at}")));
        let offers = request
            .finished_at
            .is_none()
            .then(|| {
                self.offer(
                    format!("{id}.stop"),
                    "Stop",
                    "Ask the tool server to stop this request? Whether it does is not known.",
                    !stale,
                    Command::CancelToolRequest { request_id: request.request_id.clone() },
                )
            })
            .into_iter()
            .collect();
        let title = format!("{} of {}", request.tool, request.server_id);
        Row { id, section: Section::ToolRequests, title, state, stale, lines, offers }
    }
}

/// Id, title, key of the limit, key of what is left of it.
const LIMITS: [(&str, &str, &str, Option<&str>); 7] = [
    ("sessions-at-once", "Model sessions at once", "max_concurrent", Some("concurrency_permits_available")),
    ("sessions-in-total", "Model sessions started in total", "max_lifetime_spawns", Some("lifetime_spawns_remaining")),
    ("starts-at-once", "Models starting at once", "max_concurrent_cold_starts", None),
    ("work-units", "Work units at once", "max_concurrent_work_units", None),
    ("tokens", "Tokens", "max_total_tokens", Some("tokens_remaining")),
    ("cost", "Cost in millionths of the currency unit", "max_total_cost_micros", Some("cost_micros_remaining")),
    ("memory", "Committed memory in bytes", "max_committed_memory_bytes", Some("committed_memory_bytes_remaining")),
];

fn limit_rows(limits: &Limits, stale: bool) -> impl Iterator<Item = Row> + '_ {
    LIMITS.into_iter().map(move |(name, title, key, left)| {
        let mut lines = Vec::new();
        let state = match limits.budget.get(key) {
            Some(Value::Null) => "No limit",
            Some(limit) => {
                lines.push(format!("Limit {limit}"));
                let left = left.and_then(|left| limits.remaining.get(left)).filter(|left| !left.is_null());
                lines.extend(left.map(|left| format!("Left {left}")));
                "Limited"
            }
            None => "Not available",
        };
        if name == "cost" && limits.remaining.get("cost_usage_unknown").and_then(Value::as_bool) == Some(true) {
            lines.push("A provider reports no cost, so what was used of it is not complete.".to_owned());
        }
        Row {
            id: format!("dcc-limit-{name}"),
            section: Section::Limits,
            title: title.to_owned(),
            state,
            stale,
            lines,
            offers: Vec::new(),
        }
    })
}
