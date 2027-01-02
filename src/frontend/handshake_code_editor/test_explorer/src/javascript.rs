use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::Duration;

use handshake_code_editor_helper_process::{Program, Stream};
use handshake_code_editor_run_tasks::Configuration;
use regex::Regex;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::context::{below, last_lines, Context, Event};
use crate::javascript_source::{tests, UNKNOWN};
use crate::python::worst;
use crate::state::{same_file, Failure, Kind, Outcome, Spot, Test, TestId, TestResult, Tests};
use crate::suite::{configuration, folder_name};
use crate::Coverage;

/// Stands between the names of the groups and the test in a key.
const BETWEEN: &str = "\u{1}";
const REPORTER: &str = include_str!("reporter.mjs");

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Runner {
    Node,
    Vitest,
    Jest,
    Mocha,
}

/// One runner in the folder of the package that names it.
pub(crate) struct JavaScript {
    pub id: String,
    runner: Runner,
    project: PathBuf,
    folder: PathBuf,
    files: Vec<PathBuf>,
    /// The keys of tests that have others in them, by file.
    outer: HashMap<PathBuf, HashSet<String>>,
}

/// A test that was asked for. One with parts that are filled in later stands for several.
struct Asked<'a> {
    test: &'a Test,
    file: &'a Path,
    several: Option<Regex>,
}

/// What a runner says about one test.
struct Told {
    file: PathBuf,
    names: Vec<String>,
    line: Option<usize>,
    result: TestResult,
}

/// A line of our reporter for Node.js.
#[derive(Deserialize)]
struct NodeEvent {
    r#type: String,
    file: Option<PathBuf>,
    name: String,
    nesting: usize,
    line: Option<usize>,
    took: Option<f64>,
    #[serde(default)]
    skipped: bool,
    #[serde(default)]
    group: bool,
    #[serde(default)]
    inside: bool,
    error: Option<NodeError>,
}

#[derive(Deserialize)]
struct NodeError {
    text: String,
    stack: Option<String>,
    expected: Option<String>,
    actual: Option<String>,
}

impl JavaScript {
    pub fn all(project: &Path, files: &[PathBuf]) -> Vec<Self> {
        let mut found: BTreeMap<(Runner, PathBuf), Vec<PathBuf>> = BTreeMap::new();
        let mut packages = HashMap::new();
        for file in files.iter().filter(|file| is_script(file)) {
            if let Some((runner, folder)) = runner_of(project, file, &mut packages) {
                found.entry((runner, folder)).or_default().push(file.clone());
            }
        }
        let suite = |((runner, folder), files): ((Runner, PathBuf), Vec<PathBuf>)| Self {
            id: format!("{}:{}:", runner.name(), folder.display()),
            runner,
            project: project.to_path_buf(),
            folder,
            files,
            outer: HashMap::new(),
        };
        found.into_iter().map(suite).collect()
    }

    /// Whether the file is one of its own, or may be a new one.
    pub fn has(&self, file: &Path) -> bool {
        let found = is_script(file).then(|| runner_of(&self.project, file, &mut HashMap::new())).flatten();
        self.files.iter().any(|known| known == file) || found.is_some_and(|(runner, folder)| runner == self.runner && folder == self.folder)
    }

    pub fn discover(&mut self, context: &Context, all: &mut Tests) -> Result<(), String> {
        let name = folder_name(&context.project, &self.folder);
        all.project(&self.id, format!("{}: {name}", self.runner.name()));
        self.outer.clear();
        for file in &self.files {
            let Ok(text) = fs::read_to_string(file) else { continue };
            let found = tests(&text);
            if found.is_empty() {
                continue;
            }
            let spot = |line| Some(Spot { file: file.clone(), line });
            let group = all.group(&self.id, &below(&self.folder, file), spot(0));
            let mut known: HashMap<String, TestId> = HashMap::new();
            for one in found {
                let key = one.names.join(BETWEEN);
                let above = one.names[..one.names.len() - 1].join(BETWEEN);
                let parent = known.get(&above).unwrap_or(&group).clone();
                let name = one.names.last().map(|name| name.replace(UNKNOWN, "…")).unwrap_or_default();
                let id = format!("{parent}/{name}");
                if all.get(&parent).is_some_and(|test| test.kind == Kind::Test) {
                    self.outer.entry(file.clone()).or_default().insert(above);
                }
                let kind = if one.is_group { Kind::Group } else { Kind::Test };
                known.insert(key.clone(), id.clone());
                all.add(Test { id, parent: Some(parent), name, kind, spot: spot(one.line), key });
            }
        }
        Ok(())
    }

    pub async fn run(&self, context: &Context, wanted: &[Test], coverage: bool) -> Result<Option<Coverage>, String> {
        let temporary = tempfile::tempdir().map_err(|error| error.to_string())?;
        let asked = self.asked(wanted)?;
        let files: HashSet<&Path> = asked.iter().map(|asked| asked.file).collect();
        let patterns = self.patterns(&asked);
        let (program, report) = self.program(context, &files, &patterns, temporary.path(), coverage)?;
        let ended: Mutex<Vec<(TestId, Outcome)>> = Mutex::default();
        let tell = |told: Told| {
            let Some(id) = self.id_of(context, &asked, &told) else { return };
            ended.lock().unwrap_or_else(PoisonError::into_inner).push((id.clone(), told.result.outcome));
            (context.tell)(Event::Ended(id, told.result));
        };
        let errors = match self.runner {
            Runner::Node => self.follow_node(context, &program, &asked, &tell).await?,
            _ => {
                wanted.iter().for_each(|test| (context.tell)(Event::Started(test.id.clone())));
                let mut errors = String::new();
                context
                    .run(&program, &[], |_, line| {
                        context.output(line);
                        errors.push_str(line);
                        errors.push('\n');
                    })
                    .await?;
                match fs::read_to_string(&report) {
                    Ok(text) => self.read_report(&text, &asked)?.into_iter().for_each(tell),
                    Err(_) => return Err(format!("{} gave no results: {}", self.runner.name(), last_lines(&errors))),
                }
                errors
            }
        };
        let ended = ended.into_inner().unwrap_or_else(PoisonError::into_inner);
        for asked in asked.iter().filter(|asked| !ended.iter().any(|(id, _)| *id == asked.test.id)) {
            let start = format!("{}/", asked.test.id);
            let inside: Vec<_> = ended.iter().filter(|(id, _)| id.starts_with(&start)).map(|(_, outcome)| *outcome).collect();
            let result = match worst(&inside) {
                Some(outcome) => TestResult::new(outcome),
                None => TestResult::failed(format!("it did not run: {}", last_lines(&errors))),
            };
            (context.tell)(Event::Ended(asked.test.id.clone(), result));
        }
        if !coverage {
            return Ok(None);
        }
        let text = fs::read_to_string(temporary.path().join("lcov.info"));
        let text = text.map_err(|_| format!("{} wrote no coverage: {}", self.runner.name(), last_lines(&errors)))?;
        Ok(Some(Coverage::from_lcov(&text, &self.folder, &self.project)))
    }

    fn asked<'a>(&'a self, wanted: &'a [Test]) -> Result<Vec<Asked<'a>>, String> {
        let asked = wanted.iter().filter_map(|test| {
            let file = &test.spot.as_ref()?.file;
            let file = self.files.iter().find(|known| *known == file)?;
            let several = test.key.contains(UNKNOWN).then(|| Regex::new(&format!("^(?s:{})$", pattern(&test.key, BETWEEN))));
            Some(several.transpose().map(|several| Asked { test, file, several }).map_err(|error| error.to_string()))
        });
        asked.collect()
    }

    /// The names to run, as regular expressions that all runners take. Node.js runs the tests inside another test only
    /// together with that one, so then it is the one around it.
    fn patterns(&self, asked: &[Asked]) -> Vec<String> {
        let mut patterns: Vec<String> = Vec::new();
        for asked in asked {
            let names: Vec<&str> = asked.test.key.split(BETWEEN).collect();
            let outer = self.outer.get(asked.file);
            let around = (1..names.len()).map(|length| names[..length].join(BETWEEN));
            let around = around.into_iter().find(|key| outer.is_some_and(|outer| outer.contains(key)));
            // Vitest has both signs between names, by version.
            let between = if self.runner == Runner::Vitest { "(?: > | )" } else { " " };
            let pattern = format!("^{}$", pattern(around.as_deref().unwrap_or(&asked.test.key), between));
            if !patterns.contains(&pattern) {
                patterns.push(pattern);
            }
        }
        patterns
    }

    /// The program, and the file where it writes its results.
    fn program(
        &self,
        context: &Context,
        files: &HashSet<&Path>,
        patterns: &[String],
        temporary: &Path,
        coverage: bool,
    ) -> Result<(Program, PathBuf), String> {
        let report = temporary.join("results.json");
        // So that the files of a run always have the same order.
        let mut files: Vec<&Path> = files.iter().copied().collect();
        files.sort();
        let node = context.program(&context.tool("node")?, &self.folder);
        let all = self.files.iter().filter(|file| files.contains(&file.as_path())).count() == self.files.len();
        // A long command line with all names is too long for Windows; the runner can also read them from one pattern, but
        // not from a file. So when everything runs there is no pattern.
        let length: usize = patterns.iter().map(|pattern| pattern.len() + 30).sum();
        let patterns = if length > 20_000 && all { &[] } else { patterns };
        if length > 20_000 && !all {
            return Err("these are too many tests for one start: run their file or all of them".to_owned());
        }
        let one = || format!("({})", patterns.join("|"));
        let option = |name: &str, value: &Path| format!("{name}={}", value.display());
        let program = match self.runner {
            Runner::Node => {
                let reporter = temporary.join("reporter.mjs");
                fs::write(&reporter, REPORTER).map_err(|error| error.to_string())?;
                let mut program = node
                    .args(["--test", "--test-reporter=spec", "--test-reporter-destination=stderr"])
                    .args([format!("--test-reporter={}", url(&reporter)), "--test-reporter-destination=stdout".to_owned()])
                    .args(patterns.iter().map(|pattern| format!("--test-name-pattern={pattern}")));
                if coverage {
                    let file = temporary.join("lcov.info");
                    program = program
                        .args(["--experimental-test-coverage", "--test-reporter=lcov"])
                        .args([option("--test-reporter-destination", &file)]);
                }
                program.args(files)
            }
            Runner::Vitest => {
                let mut program = node
                    .args([self.script("vitest")?])
                    .args(["run", "--reporter=default", "--reporter=json"])
                    .args([option("--outputFile.json", &report)]);
                if !patterns.is_empty() {
                    program = program.args(["-t".to_owned(), one()]);
                }
                if coverage {
                    program = program
                        .args(["--coverage.enabled", "--coverage.reporter=lcovonly", "--coverage.reportOnFailure"])
                        .args([option("--coverage.reportsDirectory", temporary)]);
                }
                // It looks for files by a part of their path, with these signs.
                program.args(files.iter().map(|file| file.to_string_lossy().replace('\\', "/")))
            }
            Runner::Jest => {
                let mut program = node.args([self.script("jest")?]).args(["--json"]).args([option("--outputFile", &report)]);
                if !patterns.is_empty() {
                    program = program.args(["-t".to_owned(), one()]);
                }
                if coverage {
                    program = program
                        .args(["--coverage", "--coverageReporters=lcovonly"])
                        .args([option("--coverageDirectory", temporary)]);
                }
                program.args(["--testLocationInResults", "--runTestsByPath"]).args(files)
            }
            Runner::Mocha => {
                let mut program = node;
                if coverage {
                    let c8 = self.script("c8").map_err(|_| "coverage with Mocha needs the package c8 in the project")?;
                    program = program
                        .args([c8])
                        .args(["--reporter=lcovonly".to_owned(), option("--reports-dir", temporary)])
                        .args([context.tool("node")?.file]);
                }
                program = program.args([self.script("mocha")?]).args(["--reporter", "json"]);
                program = program.args(["--reporter-option".to_owned(), option("output", &report)]);
                if !patterns.is_empty() {
                    program = program.args(["--grep".to_owned(), one()]);
                }
                program.args(files)
            }
        };
        Ok((program, report))
    }

    /// The start file of a package that the project has installed.
    fn script(&self, package: &str) -> Result<PathBuf, String> {
        let missing = || format!("{package} is not installed in this project");
        let folders = self.folder.ancestors().take_while(|folder| folder.starts_with(&self.project));
        let installed = folders.map(|folder| folder.join("node_modules").join(package)).find(|folder| folder.is_dir());
        let folder = installed.ok_or_else(missing)?;
        let text = fs::read_to_string(folder.join("package.json")).map_err(|_| missing())?;
        let about: Value = serde_json::from_str(&text).map_err(|error| format!("{package}: {error}"))?;
        let start = about["bin"].as_str().or(about["bin"][package].as_str()).ok_or_else(missing)?;
        Ok(folder.join(start).components().collect())
    }

    /// Which test in the tree this is. One that the files do not show gets its own place.
    fn id_of(&self, context: &Context, asked: &[Asked], told: &Told) -> Option<TestId> {
        let here = || asked.iter().filter(|asked| same_file(asked.file, &told.file));
        let key = told.names.join(BETWEEN);
        if let Some(asked) = here().find(|asked| asked.test.key == key) {
            return Some(asked.test.id.clone());
        }
        let (length, parent) = (1..=told.names.len()).rev().find_map(|length| {
            let key = told.names[..length].join(BETWEEN);
            let fits = |asked: &&Asked| asked.test.key == key || asked.several.as_ref().is_some_and(|several| several.is_match(&key));
            Some((length, here().find(fits)?))
        })?;
        let start = if length == told.names.len() { length - 1 } else { length };
        let name = told.names[start..].join(" ");
        let id = format!("{}/{name}", parent.test.id);
        let spot = told.line.map(|line| Spot { file: parent.file.to_path_buf(), line }).or_else(|| parent.test.spot.clone());
        let test = Test { id: id.clone(), parent: Some(parent.test.id.clone()), name, kind: Kind::Test, spot, key };
        (context.tell)(Event::Found(test));
        Some(id)
    }

    /// Returns what it wrote besides its report.
    async fn follow_node(
        &self,
        context: &Context,
        program: &Program,
        asked: &[Asked<'_>],
        tell: &(impl Fn(Told) + Sync),
    ) -> Result<String, String> {
        let mut errors = String::new();
        // The open tests around the next one. Node.js reports file by file.
        let mut names: Vec<String> = Vec::new();
        context
            .run(program, &[], |stream, line| {
                let event = serde_json::from_str::<NodeEvent>(line).ok().filter(|_| stream == Stream::Stdout);
                let Some(event) = event else {
                    context.output(line);
                    errors.push_str(line);
                    errors.push('\n');
                    return;
                };
                names.truncate(event.nesting);
                names.push(event.name.clone());
                let Some(file) = event.file.clone() else { return };
                if event.r#type == "test:start" {
                    let key = names.join(BETWEEN);
                    if let Some(asked) = asked.iter().find(|asked| asked.test.key == key && same_file(asked.file, &file)) {
                        (context.tell)(Event::Started(asked.test.id.clone()));
                    }
                } else if !event.group {
                    tell(self.node_result(event, file, names.clone()));
                }
            })
            .await?;
        Ok(errors)
    }

    fn node_result(&self, event: NodeEvent, file: PathBuf, names: Vec<String>) -> Told {
        let outcome = match event.r#type.as_str() {
            _ if event.skipped => Outcome::Skipped,
            "test:pass" => Outcome::Passed,
            _ => Outcome::Failed,
        };
        let error = event.error.filter(|_| outcome == Outcome::Failed && !event.inside);
        let output = error.as_ref().and_then(|error| error.stack.clone()).unwrap_or_default();
        let failures = error.map(|error| Failure {
            spot: self.spot(&output),
            text: error.text,
            expected: error.expected,
            actual: error.actual,
        });
        let took = event.took.and_then(|took| Duration::try_from_secs_f64(took / 1000.0).ok());
        let result = TestResult { took, output, failures: failures.into_iter().collect(), ..TestResult::new(outcome) };
        Told { file, names, line: event.line.and_then(|line| line.checked_sub(1)), result }
    }

    fn read_report(&self, text: &str, asked: &[Asked]) -> Result<Vec<Told>, String> {
        let report: Value = serde_json::from_str(text).map_err(|error| format!("the results cannot be read: {error}"))?;
        if self.runner == Runner::Mocha {
            return Ok(self.read_mocha(&report, asked));
        }
        let mut all = Vec::new();
        for file in report["testResults"].as_array().into_iter().flatten() {
            let path = PathBuf::from(file["name"].as_str().unwrap_or_default());
            let results = file["assertionResults"].as_array().map(Vec::as_slice).unwrap_or_default();
            for one in results {
                let groups = one["ancestorTitles"].as_array().into_iter().flatten().filter_map(Value::as_str);
                let names = groups.chain(one["title"].as_str()).filter(|name| !name.is_empty()).map(str::to_owned).collect();
                let messages = one["failureMessages"].as_array().into_iter().flatten().filter_map(Value::as_str);
                let line = one["location"]["line"].as_u64().and_then(|line| (line as usize).checked_sub(1));
                let outcome = match one["status"].as_str() {
                    Some("passed") => Outcome::Passed,
                    Some("failed") => Outcome::Failed,
                    _ => Outcome::Skipped,
                };
                let result = self.result(outcome, one["duration"].as_f64(), messages.map(|text| self.failure(text)).collect());
                all.push(Told { file: path.clone(), names, line, result });
            }
            if results.is_empty() && file["status"] == "failed" {
                let message = file["message"].as_str().unwrap_or("the file could not be loaded");
                for asked in asked.iter().filter(|asked| same_file(asked.file, &path)) {
                    let names = asked.test.key.split(BETWEEN).map(str::to_owned).collect();
                    let result = self.result(Outcome::Failed, None, vec![self.failure(message)]);
                    all.push(Told { file: path.clone(), names, line: None, result });
                }
            }
        }
        Ok(all)
    }

    fn read_mocha(&self, report: &Value, asked: &[Asked]) -> Vec<Told> {
        let mut all = Vec::new();
        for (list, outcome) in [("passes", Outcome::Passed), ("pending", Outcome::Skipped), ("failures", Outcome::Failed)] {
            for one in report[list].as_array().into_iter().flatten() {
                let (file, title) = (one["file"].as_str().unwrap_or_default(), one["title"].as_str().unwrap_or_default());
                let full = one["fullTitle"].as_str().unwrap_or(title);
                // It gives the names in one line, so look which test has the same line.
                let same = |asked: &&Asked| asked.test.key.replace(BETWEEN, " ") == full && same_file(asked.file, Path::new(file));
                let names = match asked.iter().find(same) {
                    Some(asked) => asked.test.key.split(BETWEEN).map(str::to_owned).collect(),
                    None => {
                        let fits = |asked: &&Asked| {
                            let pattern = Regex::new(&format!("^(?s:{})$", pattern(&asked.test.key, " ")));
                            asked.several.is_some() && pattern.is_ok_and(|pattern| pattern.is_match(full))
                        };
                        let Some(asked) = asked.iter().find(fits) else { continue };
                        // Groups with such parts cannot be told apart in one line; the test keeps its own title.
                        let groups = asked.test.key.rsplit_once(BETWEEN).map(|(groups, _)| groups);
                        groups.into_iter().flat_map(|groups| groups.split(BETWEEN)).chain([title]).map(str::to_owned).collect()
                    }
                };
                let error = &one["err"];
                let failures = (outcome == Outcome::Failed).then(|| {
                    let text = |name: &str| error[name].as_str().map(str::to_owned);
                    let stack = text("stack").unwrap_or_default();
                    let (expected, actual) = (text("expected"), text("actual"));
                    Failure { text: text("message").unwrap_or_default(), expected, actual, spot: self.spot(&stack) }
                });
                let result = self.result(outcome, one["duration"].as_f64(), failures.into_iter().collect());
                all.push(Told { file: file.into(), names, line: None, result });
            }
        }
        all
    }

    fn result(&self, outcome: Outcome, milliseconds: Option<f64>, failures: Vec<Failure>) -> TestResult {
        let took = milliseconds.and_then(|took| Duration::try_from_secs_f64(took / 1000.0).ok());
        TestResult { took, failures, ..TestResult::new(outcome) }
    }

    fn failure(&self, text: &str) -> Failure {
        let text = strip_colours(text);
        let value = |name: &str| text.lines().find_map(|line| line.trim_start().strip_prefix(name)).map(|value| value.trim().to_owned());
        Failure { expected: value("Expected:"), actual: value("Received:"), spot: self.spot(&text), text }
    }

    /// The first place of a stack that stands in the project itself.
    fn spot(&self, stack: &str) -> Option<Spot> {
        static PLACE: OnceLock<Regex> = OnceLock::new();
        let pattern = r"(?:file:///?)?((?:[A-Za-z]:)?[\\/][^():\n]+):(\d+):\d+";
        let place = PLACE.get_or_init(|| Regex::new(pattern).unwrap_or_else(|error| unreachable!("{error}")));
        let places = place.captures_iter(stack).filter_map(|found| {
            let file: PathBuf = PathBuf::from(unescape(&found[1])).components().collect();
            Some(Spot { file, line: found[2].parse::<usize>().ok()?.checked_sub(1)? })
        });
        let own = |spot: &Spot| spot.file.starts_with(&self.project) && !spot.file.iter().any(|part| part == "node_modules");
        places.into_iter().find(own)
    }

    pub fn debug(&self, wanted: &[Test]) -> Result<Configuration, String> {
        let asked = self.asked(wanted)?;
        let first = asked.first().ok_or("there are no tests here")?;
        if asked.iter().any(|asked| asked.file != first.file) {
            return Err("these tests stand in several files: debug those of one".to_owned());
        }
        let patterns = self.patterns(&asked);
        let one = format!("({})", patterns.join("|"));
        let mut fields = json!({
            "name": format!("Debug {}", first.test.name),
            "type": "node",
            "request": "launch",
            "cwd": self.folder,
            "console": "internalConsole",
            "skipFiles": ["<node_internals>/**", "**/node_modules/**"],
        });
        let path = first.file.to_string_lossy().replace('\\', "/");
        // Nothing may end a test because a person looks at it for a long time.
        match self.runner {
            Runner::Node => {
                // Without `--test` the file runs in the program itself.
                fields["runtimeArgs"] = patterns.iter().map(|pattern| format!("--test-name-pattern={pattern}")).collect();
                fields["program"] = json!(first.file);
            }
            Runner::Vitest => {
                fields["program"] = json!(self.script("vitest")?);
                fields["args"] = json!(["run", "-t", one, "--no-file-parallelism", "--test-timeout=0", "--hook-timeout=0", path]);
            }
            Runner::Jest => {
                fields["program"] = json!(self.script("jest")?);
                let time = "--testTimeout=86400000";
                fields["args"] = json!(["-t", one, "--runInBand", time, "--runTestsByPath", first.file]);
            }
            Runner::Mocha => {
                fields["program"] = json!(self.script("mocha")?);
                fields["args"] = json!(["--grep", one, "--timeout", "0", first.file]);
            }
        }
        configuration(fields)
    }
}

impl Runner {
    fn name(self) -> &'static str {
        match self {
            Self::Node => "Node.js",
            Self::Vitest => "Vitest",
            Self::Jest => "Jest",
            Self::Mocha => "Mocha",
        }
    }
}

fn is_script(file: &Path) -> bool {
    let kind = file.extension().unwrap_or_default().to_string_lossy();
    ["js", "mjs", "cjs", "jsx", "ts", "mts", "cts", "tsx"].contains(&&*kind)
}

/// Which runner has this file, and the folder where it works. The nearest package that names a runner decides.
fn runner_of(project: &Path, file: &Path, packages: &mut HashMap<PathBuf, Option<Runner>>) -> Option<(Runner, PathBuf)> {
    let name = file.file_name()?.to_string_lossy();
    let in_folder = |names: &[&str]| file.strip_prefix(project).is_ok_and(|below| below.iter().any(|part| names.iter().any(|name| part == *name)));
    let named = name.contains(".test.") || name.contains(".spec.") || in_folder(&["__tests__"]);
    let placed = named || in_folder(&["test", "tests", "spec"]) || name.starts_with("test") || name.contains("-test.") || name.contains("_test.");
    if !placed || name.ends_with(".d.ts") {
        return None;
    }
    let folders = || file.ancestors().skip(1).take_while(|folder| folder.starts_with(project));
    for folder in folders() {
        let runner = packages.entry(folder.to_path_buf()).or_insert_with(|| named_runner(&folder.join("package.json")));
        if let Some(runner) = *runner {
            return (named || runner == Runner::Mocha).then(|| (runner, folder.to_path_buf()));
        }
    }
    let uses_node = fs::read_to_string(file).is_ok_and(|text| text.contains("\"node:test\"") || text.contains("'node:test'"));
    let folder = folders().find(|folder| folder.join("package.json").is_file()).unwrap_or(project);
    uses_node.then(|| (Runner::Node, folder.to_path_buf()))
}

fn named_runner(package: &Path) -> Option<Runner> {
    let package: Value = serde_json::from_str(&fs::read_to_string(package).ok()?).ok()?;
    let has = |name: &str| ["devDependencies", "dependencies"].iter().any(|list| package[*list][name].is_string());
    [(Runner::Vitest, "vitest"), (Runner::Jest, "jest"), (Runner::Mocha, "mocha")].into_iter().find(|(_, name)| has(name)).map(|(runner, _)| runner)
}

/// A regular expression for a key, in the signs that Rust and JavaScript have in common.
fn pattern(key: &str, between: &str) -> String {
    let mut pattern = String::new();
    for c in key.chars() {
        match c {
            c if BETWEEN.contains(c) => pattern.push_str(between),
            UNKNOWN => pattern.push_str(".*"),
            '\n' => pattern.push_str("\\n"),
            '\\' | '^' | '$' | '.' | '|' | '?' | '*' | '+' | '(' | ')' | '[' | ']' | '{' | '}' => pattern.extend(['\\', c]),
            _ => pattern.push(c),
        }
    }
    pattern
}

fn url(file: &Path) -> String {
    let mut url = "file://".to_owned();
    let path = file.to_string_lossy().replace('\\', "/");
    if !path.starts_with('/') {
        url.push('/');
    }
    for byte in path.bytes() {
        match byte {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'/' | b':' | b'.' | b'-' | b'_' | b'~' => url.push(byte.into()),
            _ => url.push_str(&format!("%{byte:02X}")),
        }
    }
    url
}

/// Stacks of modules have addresses in place of paths.
fn unescape(path: &str) -> String {
    let mut bytes = Vec::new();
    let mut rest = path.as_bytes();
    while let Some((&first, after)) = rest.split_first() {
        let code = after.get(..2).filter(|_| first == b'%').and_then(|code| u8::from_str_radix(std::str::from_utf8(code).ok()?, 16).ok());
        bytes.push(code.unwrap_or(first));
        rest = if code.is_some() { &after[2..] } else { after };
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

fn strip_colours(text: &str) -> String {
    static COLOUR: OnceLock<Regex> = OnceLock::new();
    let colour = COLOUR.get_or_init(|| Regex::new("\x1b\\[[0-9;]*m").unwrap_or_else(|error| unreachable!("{error}")));
    colour.replace_all(text, "").into_owned()
}
