use std::collections::hash_map::DefaultHasher;
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use handshake_app_state_language_host::TrustedFolders;
use handshake_code_documents::{Actor, OpenFiles};
use handshake_code_editor_debug_adapter::{Debugger, FolderTrust, Places, SavedDebug};
use handshake_code_editor_files::atomic_save;
use handshake_code_editor_run_tasks::{detect_tasks, detect_tool_tasks, LaunchFile, Shell, TaskRunner, TasksFile};
use handshake_left_running::{left_running, LeftRunning};
use tokio::runtime::Handle;
use tokio::task::JoinHandle;

use crate::asks::{Answer, Ask, Asks, Waiting};
use crate::{follow, launch};

/// What the app gives.
pub struct Setup {
    /// The open folder: an absolute path.
    pub project: PathBuf,
    /// A folder of Handshake, outside all projects: for breakpoints, and for the programs of single files in C and C++.
    pub data: PathBuf,
    /// The decisions that hold in the whole app.
    pub trust: Arc<TrustedFolders>,
    /// The open files of the window.
    pub files: OpenFiles,
    pub runtime: Handle,
    /// Asks for a new drawing, from any thread.
    pub wake: Arc<dyn Fn() + Send + Sync>,
}

/// Something that can be started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum What {
    /// A launch configuration or a compound of launch.json.
    Configuration(String),
    Task(String),
    /// "Run this file".
    File(PathBuf),
}

/// What tasks.json, launch.json and the tools of the project offer.
#[derive(Debug, Clone, Default)]
pub struct Offer {
    pub configurations: Vec<String>,
    /// The label, and where the task comes from.
    pub tasks: Vec<(String, String)>,
    /// The task for the key that builds.
    pub build: Option<String>,
    /// What is wrong in the files.
    pub problems: Vec<String>,
}

pub(crate) struct Inner {
    pub project: PathBuf,
    pub data: PathBuf,
    pub trust: Arc<TrustedFolders>,
    pub files: OpenFiles,
    pub asks: Arc<Asks>,
    pub debugger: Debugger,
    pub tasks: TaskRunner,
    pub runtime: Handle,
    offer: Mutex<Offer>,
    left: Mutex<Vec<LeftRunning>>,
}

pub struct Programs {
    inner: Arc<Inner>,
    /// Work in the background that ends with this.
    background: Vec<JoinHandle<()>>,
    /// Starts that are under way, with what they ask and build.
    starts: Mutex<Vec<JoinHandle<()>>>,
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Programs {
    pub fn open(setup: Setup) -> Self {
        let Setup { project, data, trust, files, runtime, wake } = setup;
        let asks = Arc::new(Asks::new(Arc::clone(&wake)));
        let mut hasher = DefaultHasher::new();
        project.hash(&mut hasher);
        let kept = data.join("debug").join(format!("{:016x}.json", hasher.finish()));
        let saved = match fs::read(&kept) {
            Ok(text) => serde_json::from_slice(&text).unwrap_or_else(|error| {
                asks.tell(format!("The breakpoints of the last time cannot be read: {error}"));
                SavedDebug::default()
            }),
            Err(_) => SavedDebug::default(),
        };
        let folders: Arc<dyn FolderTrust> = trust.clone();
        let inner = Arc::new(Inner {
            debugger: Debugger::new(asks.clone(), folders.clone(), saved, runtime.clone()),
            tasks: TaskRunner::new(folders, Shell::of_this_system(&project), runtime.clone()),
            project,
            data,
            trust,
            files,
            asks,
            runtime: runtime.clone(),
            offer: Mutex::default(),
            left: Mutex::default(),
        });
        let background = vec![
            runtime.spawn(draw_and_keep(inner.clone(), wake, kept)),
            runtime.spawn(follow::files_with_breakpoints(inner.clone())),
            runtime.spawn(look_for_left(inner.clone())),
        ];
        let programs = Self { inner, background, starts: Mutex::default() };
        programs.read_again();
        programs
    }

    pub fn project(&self) -> &Path {
        &self.inner.project
    }

    pub fn is_trusted(&self) -> bool {
        self.inner.trust.is_trusted(&self.inner.project)
    }

    pub fn debugger(&self) -> &Debugger {
        &self.inner.debugger
    }

    pub fn tasks(&self) -> &TaskRunner {
        &self.inner.tasks
    }

    pub fn offer(&self) -> Offer {
        lock(&self.inner.offer).clone()
    }

    /// Reads tasks.json and launch.json again, and asks the tools of the project.
    pub fn read_again(&self) {
        let inner = self.inner.clone();
        self.begin(async move {
            inner.read_files().await;
        });
    }

    /// Runs or debugs this. What goes wrong is in [`told`](Self::told) or in the state of the session or task.
    pub fn start(&self, what: What, debug: bool, by: Actor) {
        let inner = self.inner.clone();
        self.begin(async move {
            if let Err(why) = launch::start(&inner, what, debug, by).await {
                inner.asks.tell(why);
            }
        });
    }

    /// Changes a value of the stopped program.
    pub fn set_value(&self, node: String, value: String) {
        let Some(session) = self.inner.debugger.focused() else { return };
        let inner = self.inner.clone();
        self.begin(async move {
            if let Err(why) = session.set_value(&node, &value).await {
                inner.asks.tell(format!("The value was not changed: {why}"));
            }
        });
    }

    fn begin(&self, work: impl std::future::Future<Output = ()> + Send + 'static) {
        let mut starts = lock(&self.starts);
        starts.retain(|start| !start.is_finished());
        starts.push(self.inner.runtime.spawn(work));
    }

    pub fn asks(&self) -> Vec<Waiting> {
        self.inner.asks.waiting()
    }

    /// Only for an answer of the person.
    pub fn answer(&self, id: u64, answer: Answer) {
        if let (Some(Ask::Trust(folder)), Answer::Yes) = (self.inner.asks.get(id), &answer) {
            if let Err(error) = self.inner.trust.decide(&folder, Some(true)) {
                self.inner.asks.tell(format!("The answer counts until Handshake closes: {error}"));
            }
        }
        self.inner.asks.answer(id, answer);
    }

    /// What the person should know, oldest first.
    pub fn told(&self) -> Vec<String> {
        self.inner.asks.told()
    }

    pub fn tell(&self, text: impl Into<String>) {
        self.inner.asks.tell(text);
    }

    pub fn clear_told(&self) {
        self.inner.asks.clear_told();
    }

    /// Programs that outlived a crash of Handshake.
    pub fn left(&self) -> Vec<LeftRunning> {
        lock(&self.inner.left).clone()
    }

    /// Ends one of them: only when the person chose it.
    pub fn end_left(&self, process: u32) {
        let chosen = self.left().into_iter().find(|left| left.process.id == process);
        if let Some(left) = chosen {
            if left.process.end() {
                lock(&self.inner.left).retain(|other| other.process != left.process);
            } else {
                self.inner.asks.tell(format!("The program with the id {process} could not be ended."));
            }
        }
    }
}

impl Drop for Programs {
    fn drop(&mut self) {
        // This work holds `inner`; without it the debugger and the runner go, and end what they started.
        self.background.iter().for_each(JoinHandle::abort);
        lock(&self.starts).iter().for_each(JoinHandle::abort);
        self.inner.tasks.stop_all();
        self.inner.debugger.sessions().iter().for_each(|session| session.stop());
    }
}

impl Inner {
    /// Asks for it when the folder is not trusted. An earlier no can be changed the same way.
    pub async fn ask_trust(&self) -> bool {
        self.trust.is_trusted(&self.project)
            || self.asks.ask(Ask::Trust(self.project.clone())).await == Answer::Yes
    }

    /// Writes every open file, so that what starts is what the person sees.
    pub async fn save_all(&self, by: Actor) -> Result<(), String> {
        /// For a slow drive.
        const LONGEST: u32 = 200;
        self.files.save_all(by);
        for _ in 0..LONGEST {
            let files = self.files.files();
            let mut open = files.iter().filter(|file| file.path.is_some() && file.unsaved);
            let Some(file) = open.next() else { return Ok(()) };
            if let Some(why) = &file.problem {
                return Err(format!("{} could not be saved: {why}", file.name));
            }
            if file.outside.is_some() {
                return Err(format!("{} was also changed by another program. Decide first which text stays.", file.name));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Err("The open files are not saved yet. Nothing was started.".to_owned())
    }

    pub async fn read_files(&self) -> (TasksFile, LaunchFile) {
        let project = self.project.clone();
        let read = tokio::task::spawn_blocking(move || {
            let mut problems = Vec::new();
            let mut tasks = TasksFile::read(&project).unwrap_or_else(|why| {
                problems.push(format!("tasks.json: {why}"));
                TasksFile::default()
            });
            let launch = LaunchFile::read(&project).unwrap_or_else(|why| {
                problems.push(format!("launch.json: {why}"));
                LaunchFile::default()
            });
            problems.extend(tasks.problems.iter().map(|why| format!("tasks.json: {why}")));
            problems.extend(launch.problems.iter().map(|why| format!("launch.json: {why}")));
            let (found, why) = detect_tasks(&project);
            tasks.add_found(found);
            problems.extend(why);
            (tasks, launch, problems)
        });
        let Ok((mut tasks, launch, mut problems)) = read.await else { return Default::default() };
        // These run a tool of the project.
        if self.trust.is_trusted(&self.project) {
            let (found, why) = detect_tool_tasks(&self.project, &*self.trust).await;
            tasks.add_found(found);
            problems.extend(why);
        }
        let shown = launch.configurations.iter().filter(|one| !one.hidden).map(|one| one.name.clone());
        let configurations = launch.compounds.iter().map(|one| one.name.clone()).chain(shown).collect();
        let build = default_build(&tasks);
        let shown = tasks.tasks.iter().filter(|task| !task.hidden);
        let list = shown.map(|task| (task.label.clone(), task.source.clone())).collect();
        *lock(&self.offer) = Offer { configurations, tasks: list, build, problems };
        (self.asks.wake)();
        (tasks, launch)
    }
}

/// The one that is marked as such; else the only one that builds.
pub(crate) fn default_build(tasks: &TasksFile) -> Option<String> {
    let of_build = |kind: &str| kind == "build";
    let mut build = tasks.tasks.iter().filter(|task| task.group.as_ref().is_some_and(|group| of_build(&group.kind)));
    let marked = build.clone().find(|task| task.group.as_ref().is_some_and(|group| group.default));
    let only = build.next().filter(|_| build.next().is_none());
    marked.or(only).map(|task| task.label.clone())
}

pub(crate) fn places(project: &Path) -> Places {
    Places::of_this_computer(vec![project.to_path_buf()])
}

/// Draws after every change, and keeps the breakpoints, the watches and what was typed.
async fn draw_and_keep(inner: Arc<Inner>, wake: Arc<dyn Fn() + Send + Sync>, file: PathBuf) {
    let (mut debugger, mut tasks) = (inner.debugger.changes(), inner.tasks.changes());
    let mut kept = serde_json::to_vec(&inner.debugger.saved()).unwrap_or_default();
    loop {
        let more = tokio::select! {
            more = debugger.changed() => more,
            more = tasks.changed() => more,
        };
        if more.is_err() {
            return;
        }
        wake();
        let now = serde_json::to_vec(&inner.debugger.saved()).unwrap_or_default();
        if now != kept {
            let save = || -> Result<(), String> {
                fs::create_dir_all(file.parent().unwrap_or(&file)).map_err(|error| error.to_string())?;
                atomic_save(&file, &now, None).map(drop).map_err(|error| error.to_string())
            };
            if let Err(why) = save() {
                inner.asks.tell(format!("The breakpoints could not be kept: {why}"));
            }
            kept = now;
        }
        // A program that writes much must not fill the time with drawing.
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
}

async fn look_for_left(inner: Arc<Inner>) {
    if let Ok(found) = tokio::task::spawn_blocking(left_running).await {
        *lock(&inner.left) = found;
        (inner.asks.wake)();
    }
}
