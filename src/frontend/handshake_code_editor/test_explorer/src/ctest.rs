use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use handshake_code_editor_helper_process::{Program, Stream};
use handshake_code_editor_run_tasks::{needs_static, Configuration};
use ignore::WalkBuilder;
use regex::Regex;
use serde::Deserialize;
use serde_json::{json, Map, Value};

use crate::context::{last_lines, Context, Event};
use crate::coverage::of_llvm;
use crate::state::{Failure, Kind, Outcome, Spot, Test, TestResult, Tests};
use crate::suite::{configuration, folder_name};
use crate::Coverage;

/// The build folder for coverage, inside the usual one.
const COUNTING: &str = "handshake-coverage";

const NO_BUILD: &str = "the build folder is gone: look for the tests again";

/// A project of CMake with tests.
pub(crate) struct CTest {
    pub id: String,
    folder: PathBuf,
}

/// A folder in which CMake has prepared a build.
struct Build {
    folder: PathBuf,
    /// What CMake keeps about it, such as `CMAKE_CXX_COMPILER`.
    cache: HashMap<String, String>,
}

/// The answer of `ctest --show-only=json-v1`.
#[derive(Deserialize)]
struct Shown {
    tests: Vec<ShownTest>,
    #[serde(rename = "backtraceGraph")]
    places: Places,
}

#[derive(Deserialize)]
struct ShownTest {
    name: String,
    /// Missing when its program has not been built.
    #[serde(default)]
    command: Vec<String>,
    #[serde(default)]
    properties: Vec<Property>,
    backtrace: Option<usize>,
}

#[derive(Deserialize)]
struct Property {
    name: String,
    value: Value,
}

#[derive(Deserialize)]
struct Places {
    nodes: Vec<Node>,
    files: Vec<PathBuf>,
}

#[derive(Deserialize)]
struct Node {
    file: usize,
    line: Option<usize>,
}

impl Build {
    fn read(folder: &Path) -> Option<Self> {
        let text = fs::read_to_string(folder.join("CMakeCache.txt")).ok()?;
        // `CMAKE_CXX_COMPILER:FILEPATH=C:/clang++.exe`
        let entry = |line: &str| {
            let (name, value) = line.split_once('=')?;
            Some((name.split(':').next()?.to_owned(), value.to_owned()))
        };
        let lines = text.lines().filter(|line| !line.starts_with(['#', '/']));
        Some(Self { folder: folder.to_path_buf(), cache: lines.filter_map(entry).collect() })
    }

    fn get(&self, name: &str) -> &str {
        self.cache.get(name).map_or("", String::as_str)
    }

    /// Some generators keep several kinds of programs in one folder.
    fn kind(&self) -> Option<&str> {
        let mut kinds = self.get("CMAKE_CONFIGURATION_TYPES").split(';').filter(|kind| !kind.is_empty());
        let first = kinds.clone().next();
        kinds.find(|kind| *kind == "Debug").or(first)
    }
}

impl CTest {
    /// `None` when nothing in the folder says that it has tests.
    pub fn new(folder: PathBuf) -> Option<Self> {
        let files = WalkBuilder::new(&folder).require_git(false).build().flatten().map(ignore::DirEntry::into_path);
        let mut files = files.filter(|file| file.file_name().is_some_and(|name| name == "CMakeLists.txt"));
        let has_tests = files.any(|file| {
            let text = fs::read_to_string(file).unwrap_or_default().to_lowercase();
            text.contains("enable_testing") || text.contains("include(ctest)")
        });
        has_tests.then(|| Self { id: format!("ctest:{}:", folder.display()), folder })
    }

    pub fn has(&self, file: &Path) -> bool {
        let is_cmake = file.extension().is_some_and(|kind| kind == "cmake") || file.file_name().is_some_and(|name| name == "CMakeLists.txt");
        is_cmake && file.starts_with(&self.folder)
    }

    /// As CMake Tools of VS Code does when a project has no build yet: in its folder `build`. Without a compiler of its own
    /// choice, CMake takes the one of this computer.
    async fn prepare(&self, context: &Context) -> Result<Build, String> {
        if ["CMakePresets.json", "CMakeUserPresets.json"].iter().any(|name| self.folder.join(name).is_file()) {
            return Err("this project has presets: run `cmake --preset <name>` once, with the one you want".to_owned());
        }
        let folder = self.folder.join("build");
        let mut program = context.program(&context.tool("cmake")?, &self.folder).args(["-S", ".", "-B", "build", "-DCMAKE_BUILD_TYPE=Debug"]);
        if let (Ok(ninja), Ok(c), Ok(cpp)) = (context.tool("ninja"), context.tool("clang"), context.tool("clang++")) {
            let slashes = |file: &Path| file.to_string_lossy().replace('\\', "/");
            program = program.args(["-G", "Ninja"]);
            for (name, file) in [("CMAKE_MAKE_PROGRAM", &ninja.file), ("CMAKE_C_COMPILER", &c.file), ("CMAKE_CXX_COMPILER", &cpp.file)] {
                program = program.args([format!("-D{name}={}", slashes(file))]);
            }
            if needs_static(&cpp) {
                program = program.args(["-DCMAKE_EXE_LINKER_FLAGS=-static"]);
            }
        }
        self.run_shown(context, &program, "CMake could not prepare the build").await?;
        Build::read(&folder).ok_or_else(|| "CMake did not prepare the build".to_owned())
    }

    /// The build folder that was used last. Git leaves such folders out, so look for the file itself.
    fn build(&self) -> Option<Build> {
        let walk = WalkBuilder::new(&self.folder)
            .standard_filters(false)
            .filter_entry(|entry| entry.file_name() != COUNTING)
            .max_depth(Some(4))
            .build()
            .flatten();
        let caches = walk.filter(|entry| entry.file_name() == "CMakeCache.txt");
        let mut builds: Vec<_> = caches
            .filter_map(|entry| Some((entry.metadata().ok()?.modified().ok()?, Build::read(entry.path().parent()?)?)))
            .filter(|(_, build)| crate::state::same_file(Path::new(build.get("CMAKE_HOME_DIRECTORY")), &self.folder))
            .collect();
        builds.sort_by_key(|(time, _)| *time);
        builds.pop().map(|(_, build)| build)
    }

    fn tool(&self, context: &Context, name: &str, build: &Build) -> Result<Program, String> {
        Ok(context.program(&context.tool(name)?, &build.folder))
    }

    async fn compile(&self, context: &Context, build: &Build) -> Result<(), String> {
        let mut program = self.tool(context, "cmake", build)?.args(["--build", ".", "--parallel"]);
        if let Some(kind) = build.kind() {
            program = program.args(["--config", kind]);
        }
        self.run_shown(context, &program, "the tests could not be built").await
    }

    async fn run_shown(&self, context: &Context, program: &Program, failure: &str) -> Result<(), String> {
        let mut text = String::new();
        let show = |_: Stream, line: &str| {
            context.output(line);
            text.push_str(line);
            text.push('\n');
        };
        match context.run(program, &[], show).await? {
            Some(0) => Ok(()),
            _ => Err(format!("{failure}: {}", last_lines(&text))),
        }
    }

    fn ctest(&self, context: &Context, build: &Build) -> Result<Program, String> {
        let program = self.tool(context, "ctest", build)?;
        Ok(match build.kind() {
            Some(kind) => program.args(["-C", kind]),
            None => program,
        })
    }

    async fn show(&self, context: &Context, build: &Build) -> Result<Shown, String> {
        let text = context.ask(&self.ctest(context, build)?.args(["--show-only=json-v1"]), &[]).await?;
        serde_json::from_str(&text).map_err(|error| format!("the answer of CTest cannot be read: {error}"))
    }

    pub async fn discover(&mut self, context: &Context, tests: &mut Tests) -> Result<(), String> {
        let build = match self.build() {
            Some(build) => build,
            None => self.prepare(context).await?,
        };
        // Some projects ask their test programs which tests they have.
        self.compile(context, &build).await?;
        let shown = self.show(context, &build).await?;
        tests.project(&self.id, format!("CTest: {}", folder_name(&context.project, &self.folder)));
        for test in shown.tests {
            let place = test.backtrace.and_then(|place| shown.places.nodes.get(place));
            let spot = place.and_then(|place| {
                let file = shown.places.files.get(place.file)?.components().collect();
                Some(Spot { file, line: place.line?.checked_sub(1)? })
            });
            let id = format!("{}/{}", self.id, test.name);
            let (name, key) = (test.name.clone(), test.name);
            tests.add(Test { id, parent: Some(self.id.clone()), name, kind: Kind::Test, spot, key });
        }
        Ok(())
    }

    pub async fn run(&self, context: &Context, wanted: &[Test], all: bool, coverage: bool) -> Result<Option<Coverage>, String> {
        let temporary = tempfile::tempdir().map_err(|error| error.to_string())?;
        let build = self.build().ok_or(NO_BUILD)?;
        let build = if coverage { self.prepare_coverage(context, &build).await? } else { build };
        self.compile(context, &build).await?;
        let results = temporary.path().join("results.xml");
        let mut program = self.ctest(context, &build)?.args(["--output-on-failure", "--no-tests=error", "--output-junit"]).args([&results]);
        if !all {
            let names: Vec<_> = wanted.iter().map(|test| pattern(&test.key)).collect();
            let names = format!("^({})$", names.join("|"));
            if names.len() > 20_000 {
                return Err("these are too many tests for one start: run all of them".to_owned());
            }
            program = program.args(["-R".to_owned(), names]);
        }
        if coverage {
            program = program.env("LLVM_PROFILE_FILE", temporary.path().join("%p-%m.profraw"));
        }
        let ids: HashMap<&str, &str> = wanted.iter().map(|test| (test.key.as_str(), test.id.as_str())).collect();
        let mut output = String::new();
        context
            .run(&program, &[], |_, line| {
                context.output(line);
                output.push_str(line);
                output.push('\n');
                // `    Start  3: name`
                let started = line.trim_start().strip_prefix("Start ").and_then(|line| line.split_once(": "));
                if let Some(id) = started.and_then(|(_, name)| ids.get(name)) {
                    (context.tell)(Event::Started((*id).to_owned()));
                }
            })
            .await?;
        let text = fs::read_to_string(&results).map_err(|_| format!("CTest gave no results: {}", last_lines(&output)))?;
        for (name, result) in self.read_results(&text, &build)? {
            if let Some(id) = ids.get(name.as_str()) {
                (context.tell)(Event::Ended((*id).to_owned(), result));
            }
        }
        if !coverage {
            return Ok(None);
        }
        let shown = self.show(context, &build).await?;
        let programs: HashSet<PathBuf> = shown.tests.iter().filter_map(|test| test.command.first()).map(PathBuf::from).collect();
        let mut programs: Vec<_> = programs.into_iter().filter(|file| file.starts_with(&build.folder) && file.is_file()).collect();
        programs.sort();
        let compiler = self.compiler(&build)?;
        let tools: Vec<_> = compiler.parent().map(Path::to_path_buf).into_iter().collect();
        of_llvm(context, &tools, temporary.path(), &programs).await.map(Some)
    }

    fn read_results(&self, text: &str, build: &Build) -> Result<Vec<(String, TestResult)>, String> {
        let document = roxmltree::Document::parse(text).map_err(|error| format!("the results of CTest cannot be read: {error}"))?;
        let mut all = Vec::new();
        for case in document.descendants().filter(|node| node.has_tag_name("testcase")) {
            let child = |name: &str| case.children().find(|node| node.has_tag_name(name));
            let output = child("system-out").and_then(|node| node.text()).unwrap_or_default().trim().to_owned();
            let outcome = match case.attribute("status") {
                Some("run") => Outcome::Passed,
                Some("fail") => Outcome::Failed,
                _ => Outcome::Skipped,
            };
            let failures = (outcome == Outcome::Failed).then(|| {
                let reason = child("failure").and_then(|node| node.attribute("message")).filter(|text| !text.is_empty());
                let (spot, message) = self.place(&output, build).unzip();
                Failure { text: message.or(reason.map(str::to_owned)).unwrap_or_else(|| last_lines(&output)), spot, ..Failure::default() }
            });
            let took = case.attribute("time").and_then(|time| time.parse().ok()).and_then(|time| Duration::try_from_secs_f64(time).ok());
            let result = TestResult { took, failures: failures.into_iter().collect(), output, ..TestResult::new(outcome) };
            all.push((case.attribute("name").unwrap_or_default().to_owned(), result));
        }
        Ok(all)
    }

    /// `a.cpp:12: Failure` and `a.cpp(12): error: ..`, or `Assertion failed: x, file a.c, line 12`.
    fn place(&self, output: &str, build: &Build) -> Option<(Spot, String)> {
        static PLACE: OnceLock<Regex> = OnceLock::new();
        let pattern = r"(?m)^.*?((?:[A-Za-z]:)?[^\s:,()][^:,()\n]*\.[A-Za-z+]+)(?:[:(]|, line )(\d+).*$";
        let place = PLACE.get_or_init(|| Regex::new(pattern).unwrap_or_else(|error| unreachable!("{error}")));
        place.captures_iter(output).find_map(|found| {
            let name = found[1].trim().trim_start_matches("file ");
            let file = [&self.folder, &build.folder].into_iter().map(|folder| folder.join(name)).find(|file| file.is_file())?;
            let line = found[2].parse::<usize>().ok()?.checked_sub(1)?;
            // With these forms the message goes on below.
            let start = found.get(0)?.start();
            Some((Spot { file: file.components().collect(), line }, output[start..].lines().take(5).collect::<Vec<_>>().join("\n")))
        })
    }

    fn compiler(&self, build: &Build) -> Result<PathBuf, String> {
        let known = ["CMAKE_CXX_COMPILER", "CMAKE_C_COMPILER"].map(|name| PathBuf::from(build.get(name)));
        let is_clang = |file: &PathBuf| {
            let name = file.file_stem().unwrap_or_default().to_string_lossy();
            name.contains("clang") && !name.contains("clang-cl")
        };
        known.into_iter().find(is_clang).ok_or_else(|| "coverage for C and C++ needs a build with clang".to_owned())
    }

    /// A build folder of its own, for programs that count. The usual build stays as it is.
    async fn prepare_coverage(&self, context: &Context, usual: &Build) -> Result<Build, String> {
        self.compiler(usual)?;
        let folder = usual.folder.join(COUNTING);
        let count = "-fprofile-instr-generate -fcoverage-mapping";
        let mut program = self.tool(context, "cmake", usual)?.args(["-S"]).args([&self.folder]).args(["-B"]).args([&folder]);
        program = program.args(["-G", usual.get("CMAKE_GENERATOR"), "-DCMAKE_BUILD_TYPE=Debug"]);
        for name in ["CMAKE_C_COMPILER", "CMAKE_CXX_COMPILER", "CMAKE_MAKE_PROGRAM", "CMAKE_TOOLCHAIN_FILE", "CMAKE_PREFIX_PATH"] {
            if !usual.get(name).is_empty() {
                program = program.args([format!("-D{name}={}", usual.get(name))]);
            }
        }
        for name in ["CMAKE_C_FLAGS", "CMAKE_CXX_FLAGS"] {
            program = program.args([format!("-D{name}={} {count}", usual.get(name))]);
        }
        program = program.args([format!("-DCMAKE_EXE_LINKER_FLAGS={}", usual.get("CMAKE_EXE_LINKER_FLAGS"))]);
        self.run_shown(context, &program, "the build for coverage could not be prepared").await?;
        Build::read(&folder).ok_or_else(|| "the build for coverage was not prepared".to_owned())
    }

    pub async fn debug(&self, context: &Context, wanted: &[Test]) -> Result<Configuration, String> {
        let [test] = wanted else { return Err("each test of CTest is a program of its own: debug one".to_owned()) };
        let build = self.build().ok_or(NO_BUILD)?;
        self.compile(context, &build).await?;
        let shown = self.show(context, &build).await?;
        let found = shown.tests.iter().find(|found| found.name == test.key).ok_or("this test is gone")?;
        let (program, args) = found.command.split_first().ok_or("the program of this test has not been built")?;
        let property = |name: &str| found.properties.iter().find(|property| property.name == name).map(|property| &property.value);
        let environment = property("ENVIRONMENT").and_then(Value::as_array).into_iter().flatten();
        let environment: Map<String, Value> = environment
            .filter_map(|entry| entry.as_str()?.split_once('='))
            .map(|(name, value)| (name.to_owned(), value.into()))
            .collect();
        configuration(json!({
            "name": format!("Debug {}", test.name),
            "type": "lldb",
            "request": "launch",
            "program": program,
            "args": args,
            "cwd": property("WORKING_DIRECTORY").and_then(Value::as_str).map_or(build.folder, PathBuf::from),
            "env": environment,
        }))
    }
}

/// A regular expression of CMake for exactly this name.
fn pattern(name: &str) -> String {
    let mut pattern = String::new();
    for c in name.chars() {
        if r"\^$.[]()*+?|".contains(c) {
            pattern.push('\\');
        }
        pattern.push(c);
    }
    pattern
}
