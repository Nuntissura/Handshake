use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::{Coverage, How};

const KEPT_RUNS: usize = 20;
const KEPT_LINES: usize = 20_000;

/// Stays the same as long as the test keeps its name and place.
pub type TestId = String;

/// A place in a file. Lines start at 0.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spot {
    pub file: PathBuf,
    pub line: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Everything one runner finds in one folder.
    Project,
    /// A file, module, class or `describe`.
    Group,
    /// One test. It has children when it runs several times with other values.
    Test,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Test {
    pub id: TestId,
    pub parent: Option<TestId>,
    pub name: String,
    pub kind: Kind,
    /// Where to put the mark. `None` when the runner does not tell.
    pub spot: Option<Spot>,
    /// What its runner calls it.
    pub(crate) key: String,
}

/// The tree. A child stands after its parent.
#[derive(Debug, Clone, Default)]
pub struct Tests {
    list: Vec<Test>,
    places: HashMap<TestId, usize>,
}

impl Tests {
    pub fn iter(&self) -> impl Iterator<Item = &Test> {
        self.list.iter()
    }

    pub fn get(&self, id: &str) -> Option<&Test> {
        self.places.get(id).map(|place| &self.list[*place])
    }

    /// `None` for the top of the tree.
    pub fn children<'a>(&'a self, id: Option<&'a str>) -> impl Iterator<Item = &'a Test> {
        self.list.iter().filter(move |test| test.parent.as_deref() == id)
    }

    /// Whether it is this one or stands somewhere below it.
    pub(crate) fn is_in<'a>(&'a self, mut test: &'a Test, id: &str) -> bool {
        loop {
            if test.id == id {
                return true;
            }
            let Some(parent) = test.parent.as_deref().and_then(|parent| self.get(parent)) else { return false };
            test = parent;
        }
    }

    /// The tests to run for these ids. What a test runs with other values belongs to it, unless only that was asked for.
    pub(crate) fn wanted(&self, ids: &[TestId]) -> Vec<Test> {
        let is_wanted = |test: &&Test| ids.iter().any(|id| self.is_in(test, id));
        let all: Vec<&Test> = self.iter().filter(|test| test.kind == Kind::Test).filter(is_wanted).collect();
        let chosen: HashSet<&str> = all.iter().map(|test| test.id.as_str()).collect();
        let whole = all.iter().filter(|test| !test.parent.as_deref().is_some_and(|parent| chosen.contains(parent)));
        whole.map(|test| (*test).clone()).collect()
    }

    /// Adds a test. Known ones keep their place in the tree and get the new spot.
    pub(crate) fn add(&mut self, test: Test) {
        if let Some(place) = self.places.get(&test.id) {
            self.list[*place] = test;
            return;
        }
        self.places.insert(test.id.clone(), self.list.len());
        self.list.push(test);
    }

    /// The same with a group, unless it is there. Returns its id.
    pub(crate) fn group(&mut self, parent: &str, name: &str, spot: Option<Spot>) -> TestId {
        let id = format!("{parent}/{name}");
        if self.get(&id).is_none() {
            let (parent, name) = (Some(parent.to_owned()), name.to_owned());
            self.add(Test { id: id.clone(), parent, key: name.clone(), name, kind: Kind::Group, spot });
        }
        id
    }

    pub(crate) fn project(&mut self, id: &str, name: String) {
        let (id, kind) = (id.to_owned(), Kind::Project);
        self.add(Test { id, parent: None, key: String::new(), name, kind, spot: None });
    }

    pub(crate) fn place_again(&mut self, spot_of: impl Fn(&Test) -> Option<Option<Spot>>) {
        for test in &mut self.list {
            if let Some(spot) = spot_of(test) {
                test.spot = spot;
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Outcome {
    /// Will run.
    Waiting,
    Running,
    Passed,
    Failed,
    Skipped,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Failure {
    pub text: String,
    pub expected: Option<String>,
    pub actual: Option<String>,
    /// Where it went wrong, as far as the runner tells.
    pub spot: Option<Spot>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TestResult {
    pub outcome: Outcome,
    /// Not every runner tells it.
    pub took: Option<Duration>,
    pub failures: Vec<Failure>,
    /// What the test wrote, when the runner keeps it apart.
    pub output: String,
}

impl TestResult {
    pub(crate) fn new(outcome: Outcome) -> Self {
        Self { outcome, took: None, failures: Vec::new(), output: String::new() }
    }

    pub(crate) fn failed(text: impl Into<String>) -> Self {
        Self { failures: vec![Failure { text: text.into(), ..Failure::default() }], ..Self::new(Outcome::Failed) }
    }
}

/// A run that ended or still goes on.
#[derive(Debug, Clone)]
pub struct Run {
    /// Counts up from 1.
    pub number: u64,
    pub how: How,
    pub(crate) asked: Vec<TestId>,
    pub results: HashMap<TestId, TestResult>,
    /// It was stopped, or could not go on: why.
    pub failure: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Phase {
    #[default]
    Idle,
    Finding,
    /// Before debugging.
    Building,
    Running,
}

/// Everything a screen shows of the tests of one project.
#[derive(Debug, Default)]
pub struct TestState {
    pub phase: Phase,
    pub tests: Tests,
    /// The last result of each test.
    pub results: HashMap<TestId, TestResult>,
    /// Oldest first. The last one may still go on.
    pub runs: VecDeque<Run>,
    /// What the runners and compilers wrote in the last run or search. It may hold colour codes of a terminal.
    pub output: VecDeque<String>,
    /// Why tests are missing from the tree.
    pub problems: Vec<String>,
    /// Of the last run with [`How::Coverage`].
    pub coverage: Option<Coverage>,
}

impl TestState {
    /// The mark of a test, or of a group from what is below it. `None` when nothing has run.
    pub fn outcome(&self, id: &str) -> Option<Outcome> {
        let below = self.tests.iter().filter(|test| test.kind == Kind::Test && self.tests.is_in(test, id));
        let all: HashSet<_> = below.filter_map(|test| Some(self.results.get(&test.id)?.outcome)).collect();
        let order = [Outcome::Running, Outcome::Waiting, Outcome::Failed, Outcome::Passed, Outcome::Skipped];
        order.into_iter().find(|outcome| all.contains(outcome))
    }

    /// The test at the cursor: the last one that starts at or above this line.
    pub fn at<'a>(&'a self, file: &'a Path, line: usize) -> Option<&'a Test> {
        self.in_file(file).filter(|(above, _)| *above <= line).max_by_key(|(above, _)| *above).map(|(_, test)| test)
    }

    /// The tests and groups of a file with their lines, for the marks beside the text.
    pub fn in_file<'a>(&'a self, file: &'a Path) -> impl Iterator<Item = (usize, &'a Test)> {
        self.tests.iter().filter_map(move |test| {
            let spot = test.spot.as_ref().filter(|spot| same_file(&spot.file, file))?;
            Some((spot.line, test))
        })
    }

    /// All failures of the last results, in the order of the tree.
    pub fn failures(&self) -> Vec<(&Test, &Failure)> {
        let of = |test: &Test| self.results.get(&test.id).map_or(&[][..], |result| &result.failures);
        self.tests.iter().flat_map(|test| of(test).iter().map(move |failure| (test, failure))).collect()
    }

    /// The results of one test in the kept runs, newest first, with the number of the run.
    pub fn history<'a>(&'a self, id: &'a str) -> impl Iterator<Item = (u64, &'a TestResult)> {
        self.runs.iter().rev().filter_map(move |run| Some((run.number, run.results.get(id)?)))
    }

    pub(crate) fn failed(&self) -> Vec<TestId> {
        let failed = self.tests.iter().filter(|test| self.results.get(&test.id).is_some_and(|result| result.outcome == Outcome::Failed));
        failed.map(|test| test.id.clone()).collect()
    }

    pub(crate) fn write(&mut self, line: String) {
        self.output.push_back(line);
        if self.output.len() > KEPT_LINES {
            self.output.pop_front();
        }
    }

    pub(crate) fn begin(&mut self, how: How, asked: Vec<TestId>, wanted: &[Test]) {
        self.phase = Phase::Running;
        self.output.clear();
        let number = self.runs.back().map_or(1, |run| run.number + 1);
        self.runs.push_back(Run { number, how, asked, results: HashMap::new(), failure: None });
        if self.runs.len() > KEPT_RUNS {
            self.runs.pop_front();
        }
        for test in wanted {
            self.results.insert(test.id.clone(), TestResult::new(Outcome::Waiting));
        }
    }

    pub(crate) fn ended(&mut self, id: TestId, result: TestResult) {
        if let Some(run) = self.runs.back_mut() {
            run.results.insert(id.clone(), result.clone());
        }
        self.results.insert(id, result);
    }

    /// Nothing waits any more. What did not run shows its result from before.
    pub(crate) fn finish(&mut self, failure: Option<String>) {
        self.phase = Phase::Idle;
        let open = [Outcome::Waiting, Outcome::Running];
        let left: Vec<_> = self.results.iter().filter(|(_, result)| open.contains(&result.outcome)).map(|(id, _)| id.clone()).collect();
        for id in left {
            let before = self.history(&id).next().map(|(_, result)| result.clone());
            match before {
                Some(before) => self.results.insert(id, before),
                None => self.results.remove(&id),
            };
        }
        if let Some(run) = self.runs.back_mut() {
            run.failure = failure;
        }
    }
}

/// Runners write the same path in other ways: `c:\a`, `C:/a`.
pub(crate) fn same_file(a: &Path, b: &Path) -> bool {
    a == b || cfg!(windows) && plain(a) == plain(b)
}

fn plain(path: &Path) -> String {
    path.to_string_lossy().trim_start_matches(r"\\?\").replace('/', "\\").to_lowercase()
}
