//! What the three areas share.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use handshake_code_programs::debug::{same_file, BreakpointId, Phase, Session, SessionId, Source, Step};
use handshake_code_programs::{Actor, OpenFiles, Programs, Setup, TrustedFolders, What};
use handshake_code_trust::AccountTrust;
use handshake_shell_part::PartWaker;
use tokio::runtime::Handle;
use zeroize::Zeroizing;

use crate::source::Shown;

/// What the window gives.
pub(crate) struct Home {
    /// The opened folders, the open files, and the folder of the account.
    pub files: OpenFiles,
    pub trust: AccountTrust,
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

pub(crate) struct State {
    home: Home,
    /// The list of the account that `programs` are of.
    account: Option<Arc<TrustedFolders>>,
    waker: Option<PartWaker>,
    pub programs: Option<Programs>,
    /// The opened folders.
    pub folders: Vec<PathBuf>,
    /// The file that the person was in last, as far as it is followed here.
    front: Option<PathBuf>,
    pub shown: Option<Shown>,
    /// The line that the keys are at.
    pub line: usize,
    /// What stands in the fields, and which option of a list counts, by their ids.
    pub typed: BTreeMap<String, Zeroizing<String>>,
    pub chosen: BTreeMap<String, usize>,
    pub results: Results,
    /// The breakpoint whose rule is changed.
    pub rule_of: Option<BreakpointId>,
    /// The task whose output is shown; the newest without one.
    pub run: Option<u64>,
    stood: Option<Place>,
}

impl State {
    pub fn new(home: Home) -> Self {
        Self {
            home,
            account: None,
            waker: None,
            programs: None,
            folders: Vec::new(),
            front: None,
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

    pub fn started(&mut self, waker: PartWaker) {
        let wake = waker.clone();
        self.home.files.on_change(move || wake.wake());
        self.waker = Some(waker);
    }

    pub fn is_signed_in(&self) -> bool {
        self.account.is_some()
    }

    /// What the person ran ends. For the next one it begins anew with [`State::follow_window`].
    pub fn person_left(&mut self) {
        self.account = None;
        self.open_folder(0);
        self.results = Results::Console;
    }

    /// The account, the opened folders and the file in front, as they are now. What ran for another one ends.
    pub fn follow_window(&mut self) {
        let account = self.home.trust.now();
        let same = match (&account, &self.account) {
            (Some(now), Some(before)) => Arc::ptr_eq(now, before),
            (None, None) => true,
            _ => false,
        };
        self.account = account;
        self.folders = self.home.files.folders();
        let open = self.programs.as_ref().map(|programs| programs.project().to_path_buf());
        if !same || open.as_ref().is_none_or(|open| !self.folders.contains(open)) {
            self.open_folder(0);
        }
        let front = self.front_file();
        if front != self.front {
            self.front = front.clone();
            // At the start there can be a file without a folder.
            if let Some(file) = front {
                let _ = self.show_file(&file, 0);
            }
        }
    }

    fn front_file(&self) -> Option<PathBuf> {
        let files = &self.home.files;
        files.front().and_then(|id| files.file(id))?.path
    }

    /// Runs and debugs this one of the opened folders from now on.
    pub fn open_folder(&mut self, at: usize) {
        self.programs = None;
        (self.shown, self.front, self.line) = (None, None, 0);
        (self.rule_of, self.run, self.stood) = (None, None, None);
        self.typed.clear();
        self.chosen.clear();
        let (Some(folder), Some(trust), Some(data)) =
            (self.folders.get(at), self.account.clone(), self.home.files.account_dir())
        else {
            return;
        };
        let Some(waker) = self.waker.clone() else { return };
        self.programs = Some(Programs::open(Setup {
            project: folder.clone(),
            data,
            trust,
            files: self.home.files.clone(),
            runtime: self.home.runtime.clone(),
            wake: Arc::new(move || waker.wake()),
        }));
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
        self.typed.get(field).map_or("", |text| text.as_str())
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
        // With one kind of separator.
        let file: PathBuf = file.components().collect();
        if !file.is_file() {
            return Err(format!("There is no file {}.", file.display()));
        }
        if self.file().is_none_or(|shown| !same_file(shown, &file)) {
            let waker = self.waker.clone().ok_or("The window is not open yet.")?;
            self.shown = Some(Shown::of_file(file, self.home.files.clone(), &self.home.runtime, waker));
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
        if let Some(waker) = self.waker.clone().filter(|_| source.source_reference.unwrap_or(0) != 0) {
            self.shown = Some(Shown::of_debugger(source.clone(), session.clone(), &self.home.runtime, waker));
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

    /// The file and the line of the cursor in the editor.
    pub fn place_in_editor(&self) -> Option<(PathBuf, usize)> {
        let files = &self.home.files;
        let id = files.front()?;
        let cursor = *files.cursors(id).first()?;
        let (text, _) = files.text(id)?.text();
        let text = text.to_string();
        let before = text.get(..cursor)?;
        Some((files.file(id)?.path?, before.matches('\n').count()))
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

    pub fn start(&mut self, debug: bool, by: Actor) -> Result<(), String> {
        let what = self.what()?;
        self.results = match (&what, debug) {
            (What::File(_), false) => Results::Tasks,
            _ => Results::Console,
        };
        self.run = None;
        self.programs()?.start(what, debug, by);
        Ok(())
    }

    pub fn build(&mut self, by: Actor) -> Result<(), String> {
        let build = self.programs()?.offer().build.ok_or("No task is marked as the one that builds.")?;
        self.run_task(build, by)
    }

    pub fn run_task(&mut self, label: String, by: Actor) -> Result<(), String> {
        self.programs()?.start(What::Task(label), false, by);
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
