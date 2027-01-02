use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use handshake_code_editor_helper_process::{Program, Stream};
use handshake_code_editor_run_tasks::{project_python, Configuration};
use serde::Deserialize;
use serde_json::json;

use crate::context::{below, last_lines, Context, Event};
use crate::state::{Failure, Kind, Outcome, Spot, Test, TestResult, Tests};
use crate::suite::{configuration, folder_name};
use crate::Coverage;

/// Asks pytest, or unittest when the Python of the project has no pytest.
const SCRIPT: &str = include_str!("tests.py");

pub(crate) struct Python {
    pub id: String,
    project: PathBuf,
    files: Vec<PathBuf>,
}

/// A line of the script.
#[derive(Deserialize)]
#[serde(tag = "event", rename_all = "lowercase")]
enum Line {
    Test { key: String, file: PathBuf, line: Option<usize> },
    Problem { text: String },
    Start { key: String },
    End { key: String, outcome: String, took: f64, failures: Vec<Found>, output: String },
}

#[derive(Deserialize)]
struct Found {
    text: String,
    spot: Option<Place>,
}

#[derive(Deserialize)]
struct Place {
    file: PathBuf,
    line: usize,
}

impl Python {
    /// `None` when the project has no files with such names.
    pub fn new(project: &Path, files: &[PathBuf]) -> Option<Self> {
        let files: Vec<_> = files.iter().filter(|file| is_test(file)).cloned().collect();
        (!files.is_empty()).then(|| Self { id: "python".to_owned(), project: project.to_path_buf(), files })
    }

    pub fn has(&self, file: &Path) -> bool {
        file.starts_with(&self.project) && is_test(file)
    }

    fn program(&self, context: &Context) -> Result<Program, String> {
        let located = context.tool("python");
        let Some(own) = project_python(&self.project) else { return Ok(context.program(&located?, &self.project)) };
        // A Python of the project stands inside it, and runs only because the person trusts the project.
        Ok(Program::for_project(own, &self.project))
    }

    async fn script(
        &self,
        context: &Context,
        keys: Option<Vec<&str>>,
        coverage: Option<&Path>,
        mut tell: impl FnMut(Line) + Send,
    ) -> Result<(), String> {
        // A file that appeared after the last search counts too.
        let files: Vec<_> = self.files.iter().filter(|file| file.is_file()).collect();
        let files: Vec<_> = match &keys {
            Some(keys) => {
                let wanted: HashSet<&str> = keys.iter().filter_map(|key| key.split("::").next()).collect();
                files.into_iter().filter(|file| wanted.contains(&*file.to_string_lossy())).collect()
            }
            None => files,
        };
        let request = json!({ "files": files, "keys": keys, "coverage": coverage }).to_string();
        let mut errors = String::new();
        let code = context
            .run(&self.program(context)?.args(["-c", SCRIPT]), request.as_bytes(), |stream, line| {
                match serde_json::from_str(line) {
                    Ok(line) if stream == Stream::Stdout => tell(line),
                    _ => {
                        context.output(line);
                        errors.push_str(line);
                        errors.push('\n');
                    }
                }
            })
            .await?;
        if code == Some(0) { Ok(()) } else { Err(format!("Python: {}", last_lines(&errors))) }
    }

    pub async fn discover(&mut self, context: &Context, tests: &mut Tests) -> Result<(), String> {
        let (mut found, mut problems) = (Vec::new(), Vec::new());
        self.script(context, None, None, |line| match line {
            Line::Test { key, file, line } => found.push((key, file, line)),
            Line::Problem { text } => problems.push(text),
            _ => {}
        })
        .await?;
        tests.project(&self.id, format!("Python: {}", folder_name(&self.project, &self.project)));
        for (key, file, line) in found {
            // The values in brackets can hold anything, also `::`.
            let (name, values) = key.split_at(key.find('[').unwrap_or(key.len()));
            let mut parts: Vec<&str> = name.split("::").collect();
            let test_file = PathBuf::from(parts.remove(0));
            let Some(function) = parts.pop() else { continue };
            let spot = line.map(|line| Spot { file, line });
            let start = Some(Spot { file: test_file.clone(), line: 0 });
            let mut parent = tests.group(&self.id, &below(&self.project, &test_file), start);
            for class in parts {
                parent = tests.group(&parent, class, None);
            }
            let id = format!("{parent}/{function}");
            let test = |id, parent, name: &str, key: &str| Test {
                id,
                parent: Some(parent),
                name: name.to_owned(),
                kind: Kind::Test,
                spot: spot.clone(),
                key: key.to_owned(),
            };
            // pytest takes the name without values for all of them.
            tests.add(test(id.clone(), parent, function, name));
            if !values.is_empty() {
                tests.add(test(format!("{id}/{values}"), id, values, &key));
            }
        }
        if problems.is_empty() { Ok(()) } else { Err(problems.join("\n")) }
    }

    pub async fn run(&self, context: &Context, wanted: &[Test], coverage: bool) -> Result<Option<Coverage>, String> {
        let report = coverage.then(tempfile::tempdir).transpose().map_err(|error| error.to_string())?;
        let report = report.as_ref().map(|folder| folder.path().join("lcov.info"));
        let ids: HashMap<&str, &str> = wanted.iter().map(|test| (test.key.as_str(), test.id.as_str())).collect();
        // One with other values: the test itself is known, and the values stand below it.
        let id = |key: &str| {
            let of_values = || {
                let (name, values) = key.split_at(key.find('[')?);
                Some(format!("{}/{values}", ids.get(name)?))
            };
            ids.get(key).map(|id| (*id).to_owned()).or_else(of_values)
        };
        let mut ended: HashMap<String, Outcome> = HashMap::new();
        let mut problems = Vec::new();
        let keys = wanted.iter().map(|test| test.key.as_str()).collect();
        let result = self
            .script(context, Some(keys), report.as_deref(), |line| match line {
                Line::Start { key } => {
                    if let Some(id) = id(&key) {
                        (context.tell)(Event::Started(id));
                    }
                }
                Line::End { key, outcome, took, failures, output } => {
                    let Some(id) = id(&key) else { return };
                    let outcome = match outcome.as_str() {
                        "passed" => Outcome::Passed,
                        "skipped" => Outcome::Skipped,
                        _ => Outcome::Failed,
                    };
                    let failures = failures.into_iter().map(|failure| Failure {
                        text: failure.text,
                        spot: failure.spot.map(|place| Spot { file: place.file, line: place.line }),
                        ..Failure::default()
                    });
                    let took = Duration::try_from_secs_f64(took).ok();
                    let result = TestResult { took, failures: failures.collect(), output, ..TestResult::new(outcome) };
                    ended.insert(id.clone(), outcome);
                    (context.tell)(Event::Ended(id, result));
                }
                Line::Problem { text } => problems.push(text),
                Line::Test { .. } => {}
            })
            .await;
        for test in wanted.iter().filter(|test| !ended.contains_key(&test.id)) {
            // A test with values has the result of all of them.
            let start = format!("{}/", test.id);
            let of_values: Vec<_> = ended.iter().filter(|(id, _)| id.starts_with(&start)).map(|(_, outcome)| *outcome).collect();
            if let Some(outcome) = worst(&of_values) {
                (context.tell)(Event::Ended(test.id.clone(), TestResult::new(outcome)));
            }
        }
        result?;
        if !problems.is_empty() {
            return Err(problems.join("\n"));
        }
        let Some(report) = report else { return Ok(None) };
        let text = fs::read_to_string(report).map_err(|error| format!("coverage was not written: {error}"))?;
        Ok(Some(Coverage::from_lcov(&text, &self.project, &self.project)))
    }

    pub fn debug(&self, context: &Context, wanted: &[Test]) -> Result<Configuration, String> {
        let program = self.program(context)?;
        let keys: Vec<_> = wanted.iter().map(|test| &test.key).collect();
        let files: HashSet<_> = keys.iter().filter_map(|key| key.split("::").next()).collect();
        let request = json!({ "files": files, "keys": keys, "coverage": null }).to_string();
        configuration(json!({
            "name": format!("Debug {}", wanted[0].name),
            "type": "debugpy",
            "request": "launch",
            "python": program.path,
            "code": format!("{}{}", starts_with(&request), SCRIPT),
            "cwd": self.project,
            // With `false` a person could also step through pytest itself.
            "justMyCode": true,
            "console": "internalConsole",
        }))
    }
}

/// The script reads its request from stdin, which a debugger does not pass on.
fn starts_with(request: &str) -> String {
    let text = serde_json::Value::from(request);
    format!("import io, sys\nsys.stdin = io.TextIOWrapper(io.BytesIO({text}.encode()))\n")
}

pub(crate) fn worst(outcomes: &[Outcome]) -> Option<Outcome> {
    [Outcome::Failed, Outcome::Passed, Outcome::Skipped].into_iter().find(|outcome| outcomes.contains(outcome))
}

/// The names that pytest looks for, and unittest.
fn is_test(file: &Path) -> bool {
    let name = file.file_stem().unwrap_or_default().to_string_lossy();
    file.extension() == Some(OsStr::new("py")) && (name.starts_with("test") || name.ends_with("_test"))
}
