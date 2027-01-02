use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use handshake_code_editor_helper_process::{FolderTrust, Framing, Helper, Hidden, Limits, StartError, Stream};
use tokio::runtime::Handle;
use tokio::sync::watch;

use crate::cargo_build::{read_line, BuiltProgram};
use crate::matcher::Work;
use crate::task::Command;
use crate::{Answers, Input, Place, Problem, ProblemReader, Question, Severity, Shell, Task};

const KEPT_LINES: usize = 20_000;
const LINE_BYTES: usize = 16 * 1024 * 1024;

/// A task with all tasks it depends on.
#[derive(Debug, Clone)]
pub struct Plan {
    task: String,
    /// With dots for the hidden answers once it is filled in.
    tasks: HashMap<String, Task>,
    /// The real commands, where they differ from those of `tasks`.
    commands: HashMap<String, Command>,
    hidden: Hidden,
}

impl Plan {
    /// `all` are the tasks of the project: of tasks.json first, and then those found by themselves.
    pub fn new(label: &str, all: &[Task]) -> Result<Self, String> {
        let mut plan = Self { task: label.to_owned(), tasks: HashMap::new(), commands: HashMap::new(), hidden: Hidden::default() };
        plan.add(label, all, &mut Vec::new())?;
        Ok(plan)
    }

    /// A task that is on no list, such as one of [`run_file`](crate::run_file).
    pub fn of(task: Task) -> Result<Self, String> {
        let label = task.label.clone();
        Self::new(&label, &[task])
    }

    fn add(&mut self, label: &str, all: &[Task], path: &mut Vec<String>) -> Result<(), String> {
        if path.iter().any(|known| known == label) {
            return Err(format!("{label} waits for itself"));
        }
        if self.tasks.contains_key(label) {
            return Ok(());
        }
        let task = all.iter().find(|task| task.label == label).ok_or_else(|| format!("there is no task named {label}"))?;
        path.push(label.to_owned());
        for other in &task.depends_on {
            self.add(other, all, path)?;
        }
        path.pop();
        self.tasks.insert(label.to_owned(), task.clone());
        Ok(())
    }

    /// What must be asked before the start.
    pub fn questions(&self, inputs: &[Input]) -> Result<Vec<Question>, String> {
        let mut seen = HashSet::new();
        let mut all = Vec::new();
        for task in self.tasks.values() {
            all.extend(task.questions(inputs)?.into_iter().filter(|question| seen.insert(question.key())));
        }
        Ok(all)
    }

    /// `shown` are the same answers with [`Hidden::DOTS`] for those that nobody may read.
    pub fn fill(mut self, place: &Place, answers: &Answers, shown: &Answers) -> Result<Self, String> {
        let hidden = answers.iter().filter(|(key, answer)| shown.get(*key) != Some(*answer));
        self.hidden = Hidden::new(hidden.map(|(_, answer)| answer.as_str()));
        for (label, task) in &mut self.tasks {
            let mut filled = task.filled(place, shown)?;
            let real = task.filled(place, answers).map_err(|error| self.hidden.cover(&error).into_owned())?;
            self.commands.extend(real.command.map(|command| (label.clone(), command)));
            // The plan knows the tasks by the names in the file.
            filled.depends_on = std::mem::take(&mut task.depends_on);
            filled.reports_json = task.reports_json;
            *task = filled;
        }
        Ok(self)
    }

    /// A plan of one task that is filled in already, and the same task with dots for the hidden answers.
    pub(crate) fn of_filled(real: Task, shown: Task, hidden: Hidden) -> Result<Self, String> {
        let mut plan = Self::of(shown)?;
        plan.commands.extend(real.command.map(|command| (plan.task.clone(), command)));
        plan.hidden = hidden;
        Ok(plan)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TaskPhase {
    /// For the tasks it depends on.
    #[default]
    Waiting,
    Working,
    /// A watcher that has done its work and waits for the next change.
    Idle,
    Ended,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskEnd {
    /// The exit code; `None` when something outside ended it.
    Code(Option<i32>),
    Stopped,
    /// The person has not trusted this folder.
    NotTrusted(PathBuf),
    NotStarted(String),
}

impl TaskEnd {
    pub fn is_good(&self) -> bool {
        *self == Self::Code(Some(0))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputLine {
    /// Goes up by one with every line of this run.
    pub id: u64,
    pub error_stream: bool,
    /// May hold colour codes of a terminal.
    pub text: String,
}

/// Everything a screen shows of one run.
#[derive(Debug, Default)]
pub struct TaskState {
    pub phase: TaskPhase,
    /// The command line that runs, with dots for the hidden answers.
    pub command: String,
    pub output: VecDeque<OutputLine>,
    /// Of a watcher: those of its last round.
    pub problems: Vec<Problem>,
    pub end: Option<TaskEnd>,
    pub(crate) programs: Vec<BuiltProgram>,
    last_line: u64,
}

impl TaskState {
    fn write(&mut self, text: &str, error_stream: bool) {
        self.last_line += 1;
        self.output.push_back(OutputLine { id: self.last_line, error_stream, text: text.to_owned() });
        if self.output.len() > KEPT_LINES {
            self.output.pop_front();
        }
    }
}

/// One run of one task.
pub struct TaskRun {
    id: u64,
    task: Task,
    project: PathBuf,
    state: Mutex<TaskState>,
    helper: Mutex<Option<Arc<Helper>>>,
    /// The first work is done, or it has ended.
    ready: watch::Sender<bool>,
    stop: watch::Sender<bool>,
    changes: watch::Sender<u64>,
}

impl TaskRun {
    /// No other run of this Handshake has the same.
    pub fn id(&self) -> u64 {
        self.id
    }

    /// With dots for the hidden answers.
    pub fn task(&self) -> &Task {
        &self.task
    }

    pub fn read<R>(&self, read: impl FnOnce(&TaskState) -> R) -> R {
        read(&lock(&self.state))
    }

    pub fn has_ended(&self) -> bool {
        self.read(|state| state.phase == TaskPhase::Ended)
    }

    /// Ends the program and everything it started.
    pub fn stop(&self) {
        self.stop.send_replace(true);
    }

    /// Writes a line to the input of the program.
    pub fn send_line(&self, text: &str) -> Result<(), String> {
        let helper = lock(&self.helper).clone().ok_or("the program does not run")?;
        helper.send(text.as_bytes().to_vec()).map_err(|error| error.to_string())
    }

    /// Waits until the work is done: the end of a task, or the first round of a watcher. Call it before a debug session
    /// that needs the task. An error says why the session should not start; the person may decide otherwise.
    pub async fn ready(&self) -> Result<(), String> {
        // The sender lives in `self`, so this cannot fail.
        let _ = self.ready.subscribe().wait_for(|ready| *ready).await;
        let label = &self.task.label;
        self.read(|state| match &state.end {
            Some(TaskEnd::Code(Some(0))) | None => {
                let errors = state.problems.iter().filter(|problem| problem.severity == Severity::Error).count();
                if errors > 0 { Err(format!("{label} found {errors} errors")) } else { Ok(()) }
            }
            Some(TaskEnd::Code(Some(code))) => Err(format!("{label} ended with exit code {code}")),
            Some(TaskEnd::Code(None)) => Err(format!("{label} was ended from outside")),
            Some(TaskEnd::Stopped) => Err(format!("{label} was stopped")),
            Some(TaskEnd::NotTrusted(folder)) => Err(format!("{label}: the folder {} is not trusted", folder.display())),
            Some(TaskEnd::NotStarted(why)) => Err(format!("{label}: {why}")),
        })
    }

    fn update(&self, change: impl FnOnce(&mut TaskState)) {
        change(&mut lock(&self.state));
        self.changes.send_modify(|number| *number += 1);
    }

    fn finish(&self, end: TaskEnd) {
        self.update(|state| {
            state.phase = TaskPhase::Ended;
            state.end = Some(end);
        });
        self.ready.send_replace(true);
    }

    async fn stopped(&self) {
        let _ = self.stop.subscribe().wait_for(|stop| *stop).await;
    }
}

/// Runs the tasks of the editor. Nothing here waits; results appear in the state of the runs.
pub struct TaskRunner {
    inner: Arc<Inner>,
}

struct Inner {
    trust: Arc<dyn FolderTrust>,
    runtime: Handle,
    shell: Mutex<Option<Shell>>,
    runs: Mutex<(u64, Vec<Arc<TaskRun>>)>,
    changes: watch::Sender<u64>,
}

impl TaskRunner {
    /// `shell` runs the command lines; `None` takes the one of this system.
    pub fn new(trust: Arc<dyn FolderTrust>, shell: Option<Shell>, runtime: Handle) -> Self {
        let inner = Inner { trust, runtime, shell: Mutex::new(shell), runs: Mutex::default(), changes: watch::Sender::new(0) };
        Self { inner: Arc::new(inner) }
    }

    pub fn set_shell(&self, shell: Option<Shell>) {
        *lock(&self.inner.shell) = shell;
    }

    /// Changes whenever there is something new to draw.
    pub fn changes(&self) -> watch::Receiver<u64> {
        self.inner.changes.subscribe()
    }

    /// The last run of each task, oldest first.
    pub fn runs(&self) -> Vec<Arc<TaskRun>> {
        lock(&self.inner.runs).1.clone()
    }

    /// The run of this task that has not ended. Ask the person before you start it a second time.
    pub fn active(&self, label: &str) -> Option<Arc<TaskRun>> {
        self.inner.active(label)
    }

    /// Starts a task after those it depends on. A watcher among those that runs already is used as it is. Nothing of a
    /// folder runs that the person does not trust.
    pub fn start(&self, mut plan: Plan, project: &Path) -> Arc<TaskRun> {
        let project = std::path::absolute(project).unwrap_or_else(|_| project.to_path_buf());
        let commands = Mutex::new(std::mem::take(&mut plan.commands));
        let round = Arc::new(Round { plan, commands, project, started: Mutex::default() });
        self.inner.begin(&round, &round.plan.task)
    }

    pub fn stop_all(&self) {
        self.runs().iter().for_each(|run| run.stop());
    }

    /// Takes an ended run off the list.
    pub fn forget(&self, id: u64) {
        lock(&self.inner.runs).1.retain(|run| run.id != id || !run.has_ended());
        self.inner.changes.send_modify(|number| *number += 1);
    }
}

impl Drop for TaskRunner {
    fn drop(&mut self) {
        self.stop_all();
    }
}

/// One start of a plan. Two tasks that depend on the same third one share its run.
struct Round {
    plan: Plan,
    /// The real commands. Each is taken out when its task starts.
    commands: Mutex<HashMap<String, Command>>,
    project: PathBuf,
    started: Mutex<HashMap<String, Arc<TaskRun>>>,
}

impl Inner {
    fn active(&self, label: &str) -> Option<Arc<TaskRun>> {
        lock(&self.runs).1.iter().rfind(|run| run.task.label == label && !run.has_ended()).cloned()
    }

    fn begin(self: &Arc<Self>, round: &Arc<Round>, label: &str) -> Arc<TaskRun> {
        let mut started = lock(&round.started);
        if let Some(run) = started.get(label) {
            return Arc::clone(run);
        }
        let run = {
            let mut runs = lock(&self.runs);
            runs.0 += 1;
            let run = Arc::new(TaskRun {
                id: runs.0,
                // A plan holds every task that its tasks name.
                task: round.plan.tasks[label].clone(),
                project: round.project.clone(),
                state: Mutex::default(),
                helper: Mutex::new(None),
                ready: watch::Sender::new(false),
                stop: watch::Sender::new(false),
                changes: self.changes.clone(),
            });
            runs.1.retain(|old| old.task.label != label || !old.has_ended());
            runs.1.push(Arc::clone(&run));
            run
        };
        started.insert(label.to_owned(), Arc::clone(&run));
        drop(started);
        let (inner, round, this) = (Arc::clone(self), Arc::clone(round), Arc::clone(&run));
        self.runtime.spawn(async move {
            let before = tokio::select! {
                before = inner.before(&round, &this) => before,
                () = this.stopped() => Err(TaskEnd::Stopped),
            };
            let command = lock(&round.commands).remove(&this.task.label);
            let hidden = round.plan.hidden.clone();
            // With the last task of the round the real commands are gone.
            drop(round);
            let end = match before {
                Ok(()) => tokio::select! {
                    end = inner.run(&this, command, hidden) => end,
                    () = this.stopped() => TaskEnd::Stopped,
                },
                Err(end) => end,
            };
            this.finish(end);
        });
        self.changes.send_modify(|number| *number += 1);
        run
    }

    /// Runs what the task depends on. Stopping the task stops these too, except watchers that ran before.
    async fn before(self: &Arc<Self>, round: &Arc<Round>, run: &TaskRun) -> Result<(), TaskEnd> {
        let mut others = StopOnDrop(Vec::new());
        for label in &run.task.depends_on {
            let running = self.active(label).filter(|run| run.task.background);
            let other = running.unwrap_or_else(|| {
                let other = self.begin(round, label);
                others.0.push(Arc::clone(&other));
                other
            });
            if run.task.in_sequence {
                Self::wait_for(&other).await?;
            }
        }
        for other in &others.0 {
            Self::wait_for(other).await?;
        }
        others.0.clear();
        Ok(())
    }

    async fn wait_for(other: &TaskRun) -> Result<(), TaskEnd> {
        let _ = other.ready.subscribe().wait_for(|ready| *ready).await;
        // Errors in its output do not count here, as in VS Code: only how it ended.
        match other.read(|state| state.end.clone()) {
            None => Ok(()),
            Some(end) if end.is_good() => Ok(()),
            Some(TaskEnd::NotTrusted(folder)) => Err(TaskEnd::NotTrusted(folder)),
            Some(_) => Err(TaskEnd::NotStarted(format!("{} did not succeed", other.task.label))),
        }
    }

    /// `real` is the command to start; the run itself knows only the one with dots for the hidden answers.
    async fn run(&self, run: &TaskRun, real: Option<Command>, hidden: Hidden) -> TaskEnd {
        // A task may only hold others together.
        let Some(shown) = &run.task.command else { return TaskEnd::Code(Some(0)) };
        let command = real.unwrap_or_else(|| shown.clone());
        let not_started = |error: &str| TaskEnd::NotStarted(hidden.cover(error).into_owned());
        let shell = lock(&self.shell).clone().or_else(|| Shell::of_this_system(&run.project));
        let program = match command.program(&run.project, shell.as_ref()) {
            Ok(program) => program,
            Err(error) => return not_started(&error),
        };
        let limits = Limits { framing: Framing::Lines, message_bytes: LINE_BYTES, live_stderr: true, ..Limits::default() };
        let (helper, mut output) = match Helper::start(&program, &limits, &*self.trust) {
            Ok((helper, output)) => (Arc::new(helper), output),
            Err(StartError::NotTrusted(folder)) => return TaskEnd::NotTrusted(folder),
            Err(error) => return not_started(&error.to_string()),
        };
        *lock(&run.helper) = Some(Arc::clone(&helper));
        let folder = command.folder(&run.project);
        drop((program, command, hidden));
        let mut readers = [(); 2].map(|()| ProblemReader::new(&run.task.matchers, &folder));
        let watches = run.task.background;
        let knows_its_rounds = run.task.matchers.iter().any(crate::Matcher::watches);
        let idle = watches && knows_its_rounds && !readers[0].active_on_start();
        run.update(|state| {
            state.command = shown.text(shell.as_ref());
            state.phase = if idle { TaskPhase::Idle } else { TaskPhase::Working };
        });
        if watches && !knows_its_rounds {
            // Nobody can say when its work is done, so nobody waits for it.
            run.ready.send_replace(true);
        }
        loop {
            let (stream, line) = tokio::select! {
                line = output.next_marked() => match line {
                    Some(line) => line,
                    None => break,
                },
                () = run.stopped() => {
                    helper.kill();
                    helper.ended().await;
                    lock(&run.helper).take();
                    return TaskEnd::Stopped;
                }
            };
            let error_stream = stream == Stream::Stderr;
            let line = String::from_utf8_lossy(&line);
            let (shown, program) = if run.task.reports_json && !error_stream { read_line(&line) } else { (Some(line.into_owned()), None) };
            let reader = &mut readers[usize::from(error_stream)];
            run.update(|state| {
                state.programs.extend(program);
                for line in shown.iter().flat_map(|text| text.lines().chain(text.is_empty().then_some(""))) {
                    state.write(line, error_stream);
                    let (work, problems) = reader.line(line);
                    match work.filter(|_| watches) {
                        Some(Work::Begins) => {
                            state.problems.clear();
                            state.phase = TaskPhase::Working;
                        }
                        Some(Work::Ends) => {
                            state.phase = TaskPhase::Idle;
                            run.ready.send_replace(true);
                        }
                        None => {}
                    }
                    for problem in problems {
                        if !state.problems.contains(&problem) {
                            state.problems.push(problem);
                        }
                    }
                }
            });
        }
        let end = helper.ended().await;
        lock(&run.helper).take();
        TaskEnd::Code(end.code)
    }
}

/// Stops what was started for a task that will not run any more.
struct StopOnDrop(Vec<Arc<TaskRun>>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.iter().for_each(|run| run.stop());
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
