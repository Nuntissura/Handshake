//! What the three areas share.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use handshake_code_programs::debug::{same_file, BreakpointId, Phase, Session, SessionId, Source, Step};
use handshake_code_programs::{Programs, Setup, TrustedFolders, What};
use handshake_shell_part::PartWaker;
use tokio::runtime::Handle;

use crate::source::Shown;

/// What the app gives for the signed-in person.
#[derive(Clone)]
pub struct Home {
    /// A folder of Handshake, outside all projects.
    pub data: PathBuf,
    /// The decisions of the signed-in person, which hold in the whole app.
    pub trust: Arc<TrustedFolders>,
    pub runtime: Handle,
}

/// What the lowest area shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Results {
    Console,
    Problems,
    Tasks,
}

/// Where the program stood still when its source was shown last.
type Place = (SessionId, String, Option<usize>);

/// Gives it as it is now: none while nobody is signed in. Asked before every drawing.
pub type HomeNow = Box<dyn Fn() -> Option<Home>>;

pub(crate) struct State {
    home_now: HomeNow,
    pub home: Option<Home>,
    waker: Option<PartWaker>,
    pub programs: Option<Programs>,
    pub shown: Option<Shown>,
    /// The line that the keys are at.
    pub line: usize,
    /// What stands in the fields, and which option of a list counts, by their ids.
    pub typed: BTreeMap<String, String>,
    pub chosen: BTreeMap<String, usize>,
    pub results: Results,
    /// The breakpoint whose rule is changed.
    pub rule_of: Option<BreakpointId>,
    /// The task whose output is shown; the newest without one.
    pub run: Option<u64>,
    stood: Option<Place>,
}

fn last_folder(home: &Home) -> PathBuf {
    home.data.join("debug").join("last-folder.txt")
}

impl State {
    pub fn new(home_now: HomeNow) -> Self {
        Self {
            home_now,
            home: None,
            waker: None,
            programs: None,
            shown: None,
            line: 0,
            typed: BTreeMap::new(),
            chosen: BTreeMap::new(),
            results: Results::Console,
            rule_of: None,
            run: None,
            stood: None,
        }
    }

    fn home(&self) -> Result<Home, String> {
        self.home.clone().ok_or_else(|| "Sign in first.".to_owned())
    }

    pub fn started(&mut self, waker: PartWaker) {
        self.waker = Some(waker);
    }

    /// Somebody signed in or out: what ran for the other one ends, and the folder of the last time opens.
    pub fn follow_account(&mut self) {
        let now = (self.home_now)();
        let same = match (&now, &self.home) {
            (Some(now), Some(before)) => Arc::ptr_eq(&now.trust, &before.trust) && now.data == before.data,
            (None, None) => true,
            _ => false,
        };
        if same {
            return;
        }
        self.close_folder();
        self.home = now;
        let Some(home) = &self.home else { return };
        if let Ok(folder) = fs::read_to_string(last_folder(home)) {
            // It may be gone; then the page asks for one.
            let _ = self.open_folder(Path::new(&folder));
        }
    }

    fn close_folder(&mut self) {
        self.programs = None;
        (self.shown, self.line, self.rule_of, self.run, self.stood) = (None, 0, None, None, None);
        self.typed.clear();
        self.chosen.clear();
    }

    pub fn open_folder(&mut self, folder: &Path) -> Result<(), String> {
        if !folder.is_absolute() || !folder.is_dir() {
            return Err(format!("There is no folder {}. Write its whole path.", folder.display()));
        }
        let waker = self.waker.clone().ok_or("The window is not open yet.")?;
        let home = self.home()?;
        let kept = last_folder(&home);
        let setup = Setup {
            project: folder.to_path_buf(),
            data: home.data,
            trust: home.trust,
            runtime: home.runtime,
            wake: Arc::new(move || waker.wake()),
        };
        // What runs for the other folder ends here.
        self.close_folder();
        self.programs = Some(Programs::open(setup));
        fs::create_dir_all(kept.parent().unwrap_or(&kept))
            .and_then(|()| fs::write(&kept, folder.to_string_lossy().as_bytes()))
            .map_err(|error| format!("The folder is open, but will not be known the next time: {error}"))
    }

    /// Without a folder the page says itself what is missing.
    pub fn tell(&self, why: String) {
        if let Some(programs) = &self.programs {
            programs.tell(why);
        }
    }

    pub fn programs(&self) -> Result<&Programs, String> {
        self.programs.as_ref().ok_or_else(|| "Open a folder first.".to_owned())
    }

    pub fn session(&self) -> Result<Arc<Session>, String> {
        self.programs()?.debugger().focused().ok_or_else(|| "No program is being debugged.".to_owned())
    }

    pub fn text(&self, field: &str) -> &str {
        self.typed.get(field).map_or("", String::as_str)
    }

    pub fn choice(&self, id: &str) -> usize {
        self.chosen.get(id).copied().unwrap_or(0)
    }

    /// The path of the shown file, when it is one.
    pub fn file(&self) -> Option<&Path> {
        self.shown.as_ref()?.file()
    }

    /// Shows a file at a line, counted from 0.
    pub fn show_file(&mut self, file: &Path, line: usize) -> Result<(), String> {
        let file = match &self.programs {
            Some(programs) => programs.project().join(file),
            None => file.to_path_buf(),
        };
        if !file.is_file() {
            return Err(format!("There is no file {}.", file.display()));
        }
        if self.file().is_none_or(|shown| !same_file(shown, &file)) {
            let waker = self.waker.clone().ok_or("The window is not open yet.")?;
            self.shown = Some(Shown::of_file(file, &self.home()?.runtime, waker));
        }
        self.line = line;
        Ok(())
    }

    /// Where the program stands still, its source comes into view, once for each stop.
    pub fn follow(&mut self) {
        let Ok(session) = self.session() else {
            self.stood = None;
            return;
        };
        let place = session.read(|state| {
            let frame = state.focused_frame().filter(|_| state.is_stopped())?;
            Some((frame.name.clone(), frame.line, frame.source.clone()))
        });
        let Some((name, line, source)) = place else {
            self.stood = None;
            return;
        };
        let stood = Some((session.id(), name, line));
        if self.stood == stood {
            return;
        }
        self.stood = stood;
        if let (Some(line), Some(source)) = (line, source) {
            self.show_source(&session, &source, line);
        }
    }

    pub fn show_source(&mut self, session: &Arc<Session>, source: &Source, line: usize) {
        let path = source.path.as_ref().filter(|_| source.source_reference.unwrap_or(0) == 0).map(PathBuf::from);
        if path.is_some_and(|path| self.show_file(&path, line).is_ok()) {
            return;
        }
        // Only the debugger has this one, such as the inside of a library.
        let waker = self.waker.clone().filter(|_| source.source_reference.unwrap_or(0) != 0);
        if let (Some(waker), Some(home)) = (waker, &self.home) {
            self.shown = Some(Shown::of_debugger(source.clone(), session.clone(), &home.runtime, waker));
            self.line = line;
        }
    }

    /// The line of the shown source at which the program stands still.
    pub fn stopped_at(&self) -> Option<usize> {
        let shown = self.shown.as_ref()?;
        self.session().ok()?.read(|state| {
            let frame = state.focused_frame().filter(|_| state.is_stopped())?;
            shown.is(frame.source.as_ref()?).then_some(frame.line)?
        })
    }

    pub fn toggle_breakpoint(&mut self, line: usize) -> Result<(), String> {
        let file = self.file().ok_or("Breakpoints need a file on disk.")?;
        self.programs()?.debugger().change_breakpoints(|points| {
            let on = !points.in_file(file).any(|point| points.shown_line(point) == line);
            if on {
                points.set_line(file, line, true);
            } else {
                // All of this line, also where the debugger moved them to it.
                let here = points.in_file(file).filter(|point| points.shown_line(point) == line);
                let here: Vec<_> = here.map(|point| point.id).collect();
                here.into_iter().for_each(|id| points.remove(id));
            }
        });
        Ok(())
    }

    /// What the key and the button for starting start.
    pub fn what(&self) -> Result<What, String> {
        let configurations = self.programs()?.offer().configurations;
        match self.choice(crate::steer::WHAT).checked_sub(1).and_then(|at| configurations.get(at)) {
            Some(name) => Ok(What::Configuration(name.clone())),
            None => self.this_file(),
        }
    }

    pub fn this_file(&self) -> Result<What, String> {
        self.file().map(|file| What::File(file.to_path_buf())).ok_or_else(|| "Open a file first.".to_owned())
    }

    pub fn run_to_line(&self) -> Result<(), String> {
        let file = self.file().ok_or("Open a file first.")?;
        self.session()?.run_to(file, self.line);
        Ok(())
    }

    pub fn start(&mut self, debug: bool) -> Result<(), String> {
        let what = self.what()?;
        self.results = match (&what, debug) {
            (What::File(_), false) => Results::Tasks,
            _ => Results::Console,
        };
        self.run = None;
        self.programs()?.start(what, debug);
        Ok(())
    }

    pub fn build(&mut self) -> Result<(), String> {
        let build = self.programs()?.offer().build.ok_or("No task is marked as the one that builds.")?;
        self.run_task(build)
    }

    pub fn run_task(&mut self, label: String) -> Result<(), String> {
        self.programs()?.start(What::Task(label), false);
        (self.results, self.run) = (Results::Tasks, None);
        Ok(())
    }

    /// For the keys and buttons that need a program that stands still.
    pub fn step(&self, step: Step) -> Result<(), String> {
        let session = self.session()?;
        if !session.read(|state| state.is_stopped()) {
            return Err("The program is not standing still.".to_owned());
        }
        session.step(step);
        Ok(())
    }
}

pub(crate) fn phase(session: &Session) -> String {
    session.read(|state| match state.phase {
        Phase::Starting => "starting".to_owned(),
        Phase::Active if state.is_stopped() => {
            let stop = state.focus.and_then(|focus| state.thread(focus.thread)).and_then(|thread| thread.stop.as_ref());
            let why = stop.map(|stop| stop.description.clone().unwrap_or_else(|| stop.reason.clone()));
            format!("stands still: {}", why.unwrap_or_default())
        }
        Phase::Active => "runs".to_owned(),
        Phase::Ending => "ending".to_owned(),
        Phase::Ended => match (&state.failure, state.exit_code) {
            (Some(why), _) => format!("ended: {why}"),
            (None, Some(code)) => format!("ended with exit code {code}"),
            (None, None) => "ended".to_owned(),
        },
    })
}
