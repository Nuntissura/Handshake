use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use handshake_code_editor_helper_process::FolderTrust;
use handshake_code_editor_run_tasks::Configuration;
use handshake_dependencies::Places;
use tokio::runtime::Handle;
use tokio::sync::watch;

use crate::context::{Context, Event};
use crate::state::{Outcome, Phase, Test, TestId, TestResult, TestState};
use crate::suite::Suite;
use crate::Coverage;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum How {
    Plain,
    /// Also finds out which lines the tests reach. Slower: programs are built a second time for this.
    Coverage,
}

/// The tests of one project folder. Nothing here waits, except `debug`; results appear in the state.
pub struct TestExplorer {
    inner: Arc<Inner>,
}

struct Inner {
    project: PathBuf,
    places: Places,
    trust: Arc<dyn FolderTrust>,
    runtime: Handle,
    state: Mutex<TestState>,
    /// Locked while tests are found or run, so one at a time.
    suites: tokio::sync::Mutex<Vec<Suite>>,
    stop: watch::Sender<bool>,
    changes: watch::Sender<u64>,
}

impl TestExplorer {
    pub fn new(project: &Path, places: Places, trust: Arc<dyn FolderTrust>, runtime: Handle) -> Self {
        let inner = Inner {
            project: std::path::absolute(project).unwrap_or_else(|_| project.to_path_buf()),
            places,
            trust,
            runtime,
            state: Mutex::default(),
            suites: tokio::sync::Mutex::default(),
            stop: watch::Sender::new(false),
            changes: watch::Sender::new(0),
        };
        Self { inner: Arc::new(inner) }
    }

    /// Changes whenever there is something new to draw.
    pub fn changes(&self) -> watch::Receiver<u64> {
        self.inner.changes.subscribe()
    }

    /// Reads what the screen shows. Do not call the explorer from within.
    pub fn read<R>(&self, read: impl FnOnce(&TestState) -> R) -> R {
        read(&lock(&self.inner.state))
    }

    /// Finds all tests. Programs of Cargo are built for this.
    pub fn refresh(&self) -> Result<(), String> {
        self.inner.begin(Phase::Finding)?;
        let inner = Arc::clone(&self.inner);
        self.inner.runtime.spawn(async move { inner.find().await });
        Ok(())
    }

    /// Runs these tests and everything below them.
    pub fn run(&self, ids: &[TestId], how: How) -> Result<(), String> {
        let (ids, wanted) = self.read(|state| (ids.to_vec(), state.tests.wanted(ids)));
        if wanted.is_empty() {
            return Err("there are no tests here".to_owned());
        }
        self.inner.begin(Phase::Running)?;
        self.inner.update(|state| state.begin(how, ids, &wanted));
        let inner = Arc::clone(&self.inner);
        self.inner.runtime.spawn(async move { inner.run(wanted, how).await });
        Ok(())
    }

    pub fn run_all(&self, how: How) -> Result<(), String> {
        let all: Vec<_> = self.read(|state| state.tests.children(None).map(|test| test.id.clone()).collect());
        self.run(&all, how)
    }

    /// The last run once more.
    pub fn run_again(&self) -> Result<(), String> {
        let last = self.read(|state| state.runs.back().map(|run| (run.asked.clone(), run.how)));
        let (ids, how) = last.ok_or("no tests have run yet")?;
        self.run(&ids, how)
    }

    /// The tests whose last result is a failure.
    pub fn run_failed(&self) -> Result<(), String> {
        let failed = self.read(TestState::failed);
        self.run(&failed, How::Plain)
    }

    /// Stops finding or running, with everything that was started for it.
    pub fn cancel(&self) {
        self.inner.stop.send_replace(true);
    }

    /// The launch configuration for these tests and everything below them, all of one runner. Builds the program first
    /// when there is one.
    pub async fn debug(&self, ids: &[TestId]) -> Result<Configuration, String> {
        let wanted = self.read(|state| state.tests.wanted(ids));
        if wanted.is_empty() {
            return Err("there are no tests here".to_owned());
        }
        self.inner.begin(Phase::Building)?;
        let inner = Arc::clone(&self.inner);
        // On its own, so that it also ends well when nobody waits for it any more.
        let work = self.inner.runtime.spawn(async move { inner.debug(wanted).await });
        work.await.map_err(|error| error.to_string())?
    }

    /// Call it when a file was saved: the marks go to their new lines, and new tests are found where that needs no build.
    /// What is known about the lines of this file no longer fits it.
    pub fn file_saved(&self, file: &Path) {
        self.inner.update(|state| {
            if let Some(coverage) = &mut state.coverage {
                coverage.files.retain(|known, _| !crate::state::same_file(known, file));
            }
        });
        let (inner, file) = (Arc::clone(&self.inner), file.to_path_buf());
        self.inner.runtime.spawn(async move { inner.saved(&file).await });
    }
}

impl Drop for TestExplorer {
    fn drop(&mut self) {
        self.cancel();
    }
}

fn is_of(test: &Test, suite: &Suite) -> bool {
    test.id.strip_prefix(suite.id()).is_some_and(|rest| rest.starts_with('/'))
}

impl Inner {
    fn update<R>(&self, change: impl FnOnce(&mut TestState) -> R) -> R {
        let result = change(&mut lock(&self.state));
        self.changes.send_modify(|number| *number += 1);
        result
    }

    /// Takes the one place for work.
    fn begin(&self, phase: Phase) -> Result<(), String> {
        if !self.trust.is_trusted(&self.project) {
            return Err(format!("the folder {} is not trusted", self.project.display()));
        }
        self.update(|state| match state.phase {
            Phase::Idle => {
                state.phase = phase;
                // Before anybody can see the new phase and stop it.
                self.stop.send_replace(false);
                Ok(())
            }
            Phase::Finding => Err("tests are being found".to_owned()),
            Phase::Building => Err("tests are being built".to_owned()),
            Phase::Running => Err("tests are running".to_owned()),
        })
    }

    fn context(self: &Arc<Self>) -> Context {
        let inner = Arc::clone(self);
        let tell = move |event| {
            inner.update(|state| match event {
                Event::Output(line) => state.write(line),
                Event::Started(id) => {
                    state.results.insert(id, TestResult::new(Outcome::Running));
                }
                Event::Ended(id, result) => state.ended(id, result),
                Event::Found(test) => state.tests.add(test),
            });
        };
        Context {
            project: self.project.clone(),
            places: self.places.clone(),
            trust: Arc::clone(&self.trust),
            stop: self.stop.subscribe(),
            tell: Box::new(tell),
        }
    }

    async fn find(self: Arc<Self>) {
        let mut suites = self.suites.lock().await;
        self.update(|state| state.output.clear());
        let context = self.context();
        let project = self.project.clone();
        let (mut tests, mut problems) = (crate::Tests::default(), Vec::new());
        match self.runtime.spawn_blocking(move || Suite::all(&project)).await {
            Ok(found) => *suites = found,
            Err(error) => problems.push(error.to_string()),
        }
        for suite in suites.iter_mut() {
            let mut found = crate::Tests::default();
            if let Err(problem) = suite.discover(&context, &mut found).await {
                problems.push(problem);
            }
            // After a stop or a broken build the tests from before say more than none.
            let before = || lock(&self.state).tests.clone();
            let found = if found.iter().next().is_some() { found } else { before() };
            found.iter().filter(|test| test.id == suite.id() || is_of(test, suite)).for_each(|test| tests.add(test.clone()));
        }
        self.update(|state| {
            state.results.retain(|id, _| tests.get(id).is_some());
            state.tests = tests;
            state.problems = problems;
            state.phase = Phase::Idle;
        });
    }

    async fn run(self: Arc<Self>, wanted: Vec<Test>, how: How) {
        let suites = self.suites.lock().await;
        let context = self.context();
        let (mut failures, mut coverage) = (Vec::new(), None);
        for suite in suites.iter() {
            let wanted: Vec<_> = wanted.iter().filter(|test| is_of(test, suite)).cloned().collect();
            if wanted.is_empty() {
                continue;
            }
            let all = lock(&self.state).tests.wanted(&[suite.id().to_owned()]).len() == wanted.len();
            match suite.run(&context, &wanted, all, how == How::Coverage).await {
                Ok(Some(found)) => coverage.get_or_insert_with(Coverage::default).add(found),
                Ok(None) => {}
                Err(failure) => failures.push(failure),
            }
            if *self.stop.borrow() {
                break;
            }
        }
        self.update(|state| {
            state.finish((!failures.is_empty()).then(|| failures.join("\n")));
            if how == How::Coverage {
                state.coverage = coverage;
            }
        });
    }

    async fn debug(self: Arc<Self>, wanted: Vec<Test>) -> Result<Configuration, String> {
        let suites = self.suites.lock().await;
        let suite = suites.iter().find(|suite| wanted.iter().all(|test| is_of(test, suite)));
        let result = match suite {
            Some(suite) => suite.debug(&self.context(), &wanted).await,
            None => Err("these tests cannot be debugged together".to_owned()),
        };
        self.update(|state| state.phase = Phase::Idle);
        result
    }

    async fn saved(self: Arc<Self>, file: &Path) {
        let mut suites = self.suites.lock().await;
        let context = self.context();
        for suite in suites.iter_mut() {
            let mut tests = lock(&self.state).tests.clone();
            if !suite.saved(file, &mut tests) {
                self.update(|state| state.tests = tests);
                continue;
            }
            if self.begin(Phase::Finding).is_err() {
                return;
            }
            let mut found = crate::Tests::default();
            let result = suite.discover(&context, &mut found).await;
            self.update(|state| {
                if let Err(problem) = result {
                    state.write(problem);
                }
                if found.iter().next().is_some() {
                    let (mut all, id) = (crate::Tests::default(), suite.id().to_owned());
                    state.tests.iter().filter(|test| test.id != id && !is_of(test, suite)).for_each(|test| all.add(test.clone()));
                    found.iter().for_each(|test| all.add(test.clone()));
                    state.results.retain(|id, _| all.get(id).is_some());
                    state.tests = all;
                }
                state.phase = Phase::Idle;
            });
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
