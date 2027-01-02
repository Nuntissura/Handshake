use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use handshake_code_editor_helper_process::{Program, Stream};
use handshake_code_editor_run_tasks::Configuration;
use regex::Regex;
use serde::Deserialize;
use serde_json::json;

use crate::context::{last_lines, path_with, Context, Event};
use crate::coverage::of_llvm;
use crate::rust_source::functions;
use crate::state::{Failure, Kind, Outcome, Spot, Test, TestResult, Tests};
use crate::suite::{configuration, folder_name};
use crate::Coverage;

/// The names of this many characters go into one start; Windows takes at most 32767.
const NAMES: usize = 20_000;
/// The name of a group that no target can have.
const DOCUMENTATION: &str = "documentation";

/// A workspace of Cargo, or a package that stands alone.
pub(crate) struct Cargo {
    pub id: String,
    folder: PathBuf,
    /// The folder where Cargo starts the paths in its messages.
    root: PathBuf,
    target: PathBuf,
    /// The libraries of the compiler, and next to them its tools.
    libraries: PathBuf,
    packages: HashMap<String, Package>,
    programs: Vec<TestProgram>,
}

struct Package {
    name: String,
    folder: PathBuf,
}

/// A program full of tests.
#[derive(Clone)]
struct TestProgram {
    file: PathBuf,
    /// The id of its group in the tree.
    group: String,
    package: String,
    folder: PathBuf,
    source: PathBuf,
}

#[derive(Deserialize)]
struct Metadata {
    packages: Vec<PackageData>,
    workspace_root: PathBuf,
    target_directory: PathBuf,
}

#[derive(Deserialize)]
struct PackageData {
    id: String,
    name: String,
    manifest_path: PathBuf,
    targets: Vec<Target>,
}

#[derive(Deserialize)]
struct Target {
    name: String,
    kind: Vec<String>,
    src_path: PathBuf,
    #[serde(default)]
    doctest: bool,
}

/// A line of `cargo test --no-run --message-format=json`.
#[derive(Deserialize)]
struct Artifact {
    package_id: String,
    target: Target,
    executable: Option<PathBuf>,
    profile: Profile,
}

#[derive(Deserialize)]
struct Profile {
    test: bool,
}

impl Cargo {
    pub fn new(folder: PathBuf) -> Self {
        Self {
            id: format!("cargo:{}", folder.display()),
            root: folder.clone(),
            folder,
            target: PathBuf::new(),
            libraries: PathBuf::new(),
            packages: HashMap::new(),
            programs: Vec::new(),
        }
    }

    pub async fn discover(&mut self, context: &Context, tests: &mut Tests) -> Result<(), String> {
        let rustc = context.tool("rustc")?;
        let asked = context.program(&rustc, &self.folder).args(["--print", "target-libdir"]);
        self.libraries = context.ask(&asked, &[]).await?.trim().into();
        let asked = self.cargo(context)?.args(["metadata", "--no-deps", "--format-version", "1"]);
        let text = context.ask(&asked, &[]).await?;
        let metadata: Metadata = serde_json::from_str(&text).map_err(|error| format!("cargo metadata: {error}"))?;
        (self.root, self.target) = (metadata.workspace_root, metadata.target_directory);
        let package = |data: &PackageData| Package {
            name: data.name.clone(),
            folder: data.manifest_path.parent().unwrap_or(&self.folder).to_path_buf(),
        };
        self.packages = metadata.packages.iter().map(|data| (data.id.clone(), package(data))).collect();

        tests.project(&self.id, format!("Cargo: {}", folder_name(&context.project, &self.folder)));
        self.programs = self.build(context, &[], None).await?;
        for program in &self.programs {
            let list = self.start(context, program)?.args(["--list", "--format", "terse"]);
            let names = context.ask(&list, &[]).await?;
            let spots = functions(&program.source);
            tests.group(&self.id, &program.package, None);
            let parent = format!("{}/{}", self.id, program.package);
            let group = tests.group(&parent, program.group.rsplit('/').next().unwrap_or_default(), None);
            for name in names.lines().filter_map(|line| line.strip_suffix(": test")) {
                add(tests, &group, name, spot_of(&spots, name));
            }
        }
        for data in metadata.packages.iter().filter(|data| data.targets.iter().any(has_examples)) {
            let asked = self.cargo(context)?.args(["test", "--doc", "-p", &data.name, "--", "--list", "--format", "terse"]);
            let names = context.ask(&asked, &[]).await?;
            for key in names.lines().filter_map(|line| line.strip_suffix(": test")) {
                let package = tests.group(&self.id, &data.name, None);
                let group = tests.group(&package, DOCUMENTATION, None);
                let (name, spot) = self.documented(key, &data.manifest_path);
                let id = format!("{group}/{name}");
                tests.add(Test { id, parent: Some(group), name, kind: Kind::Test, spot, key: key.to_owned() });
            }
        }
        Ok(())
    }

    fn cargo(&self, context: &Context) -> Result<Program, String> {
        Ok(context.program(&context.tool("cargo")?, &self.folder))
    }

    /// `src/lib.rs - parser::parse (line 12)`: a name without the line, which changes with every edit, and the place.
    fn documented(&self, key: &str, manifest: &Path) -> (String, Option<Spot>) {
        let (file, rest) = key.split_once(" - ").unwrap_or(("", key));
        let (name, line) = rest.rsplit_once("(line ").unwrap_or((rest, ""));
        let line = line.split(')').next().and_then(|line| line.parse::<usize>().ok()).and_then(|line| line.checked_sub(1));
        let file = self.file(file, manifest.parent().unwrap_or(&self.root));
        let name = if name.trim().is_empty() { file.file_name().unwrap_or_default().to_string_lossy().into_owned() } else { name.trim().to_owned() };
        let spot = line.map(|line| Spot { file, line });
        // One function may have several examples.
        (spot.as_ref().map_or(name.clone(), |spot| format!("{name}:{}", spot.line + 1)), spot)
    }

    /// Paths in messages start at the workspace, and some at the package.
    fn file(&self, text: &str, package: &Path) -> PathBuf {
        let file = [&self.root, package].into_iter().map(|folder| folder.join(text)).find(|file| file.is_file());
        file.unwrap_or_else(|| self.root.join(text)).components().collect()
    }

    /// The toolchain for `windows-gnu` comes without the library that writes the counters.
    fn has_counters(&self) -> bool {
        let mut files = fs::read_dir(&self.libraries).into_iter().flatten().flatten();
        files.any(|file| file.file_name().to_string_lossy().starts_with("libprofiler_builtins"))
    }

    /// Takes the same library from Clang, and its linker: the one of the toolchain makes programs with counters that
    /// Windows cannot start. That linker lacks only the two libraries of GCC, which the toolchain has. Returns the flags
    /// for rustc, and the PATH where it finds the linker.
    fn counters_of_clang(&self, context: &Context) -> Result<(Vec<String>, OsString), String> {
        let missing = "coverage for this Rust toolchain needs llvm-mingw, or another toolchain with llvm-tools";
        let clang = context.tool("clang").map_err(|_| missing.to_owned())?;
        let tools = clang.file.parent().ok_or(missing)?;
        let library = format!("lib/windows/libclang_rt.profile-{}.a", std::env::consts::ARCH);
        let versions = fs::read_dir(tools.with_file_name("lib").join("clang")).map_err(|_| missing.to_owned())?.flatten();
        let library = versions.map(|version| version.path().join(&library)).find(|file| file.is_file()).ok_or(missing)?;
        let gcc = self.target.join("coverage").join("handshake-libgcc");
        fs::create_dir_all(&gcc).map_err(|error| format!("{} cannot be made: {error}", gcc.display()))?;
        for name in ["libgcc.a", "libgcc_eh.a"] {
            fs::copy(self.libraries.join("self-contained").join(name), gcc.join(name)).map_err(|_| missing.to_owned())?;
        }
        let flags = vec![
            "-Zno-profiler-runtime".to_owned(),
            // Otherwise the linker leaves out the table that connects the counters with the lines.
            "-Clink-dead-code".to_owned(),
            format!("-Clink-arg=-L{}", gcc.display()),
            format!("-Clink-arg={}", library.display()),
        ];
        Ok((flags, path_with(&[tools.to_path_buf()], context.tool("cargo")?.path(&context.places))?))
    }

    /// Builds the test programs of these packages; none means all. With `coverage`, a folder for the counters, they are
    /// built apart, so that the next usual build does not have to start from nothing.
    async fn build(&self, context: &Context, packages: &[&str], coverage: Option<&Path>) -> Result<Vec<TestProgram>, String> {
        let mut program = self.cargo(context)?.args(["test", "--no-run", "--message-format=json-render-diagnostics"]);
        if packages.is_empty() {
            program = program.args(["--workspace"]);
        }
        for package in packages {
            program = program.args(["-p", package]);
        }
        if let Some(profiles) = coverage {
            let mut flags = vec!["-Cinstrument-coverage".to_owned()];
            if !self.has_counters() {
                let (more, path) = self.counters_of_clang(context)?;
                flags.extend(more);
                // Only this makes the released compiler accept `-Zno-profiler-runtime`.
                program = program.env("RUSTC_BOOTSTRAP", "1").env("PATH", path);
            }
            program = program
                .args(["--config".to_owned(), format!("target.'cfg(all())'.rustflags={}", json!(flags)), "--target-dir".to_owned()])
                .args([self.target.join("coverage")])
                // Programs that run during the build have counters too.
                .env("LLVM_PROFILE_FILE", profiles.join("build-%p-%m.tmp"));
        }
        let mut programs = Vec::new();
        let mut errors = String::new();
        let code = context
            .run(&program, &[], |stream, line| {
                if stream == Stream::Stderr {
                    context.output(line);
                    errors.push_str(line);
                    errors.push('\n');
                } else if let Some(found) = self.built(line) {
                    programs.push(found);
                }
            })
            .await?;
        if code != Some(0) {
            return Err(format!("the tests could not be built: {}", last_lines(&errors)));
        }
        programs.sort_by(|one, other| one.group.cmp(&other.group));
        Ok(programs)
    }

    fn built(&self, line: &str) -> Option<TestProgram> {
        let artifact: Artifact = serde_json::from_str(line).ok()?;
        let file = artifact.executable.filter(|_| artifact.profile.test)?;
        let package = self.packages.get(&artifact.package_id)?;
        let kind = artifact.target.kind.first().map_or("", String::as_str);
        let kind = if ["bin", "test", "example", "bench"].contains(&kind) { kind } else { "lib" };
        Some(TestProgram {
            file,
            group: format!("{}/{}/{kind} {}", self.id, package.name, artifact.target.name),
            package: package.name.clone(),
            folder: package.folder.clone(),
            source: artifact.target.src_path,
        })
    }

    /// Starts a test program as Cargo does it.
    fn start(&self, context: &Context, test: &TestProgram) -> Result<Program, String> {
        let mut program = Program::for_project(&test.file, &context.project);
        program.folder = test.folder.clone();
        Ok(program
            .env("PATH", self.path(context, test)?)
            .env("CARGO_MANIFEST_DIR", &test.folder)
            .env("CARGO_PKG_NAME", &test.package))
    }

    /// Libraries that are loaded at the start stand beside the program and with the compiler.
    fn path(&self, context: &Context, test: &TestProgram) -> Result<OsString, String> {
        let beside = test.file.parent().unwrap_or(&self.target);
        let above = beside.parent().unwrap_or(beside);
        let folders = [beside.to_path_buf(), above.to_path_buf(), self.libraries.clone()];
        path_with(&folders, context.tool("cargo")?.path(&context.places))
    }

    pub async fn run(&self, context: &Context, wanted: &[Test], all: bool, coverage: bool) -> Result<Option<Coverage>, String> {
        let (documented, usual): (Vec<&Test>, Vec<&Test>) = wanted.iter().partition(|test| self.package_of(test).1 == DOCUMENTATION);
        let profiles = coverage.then(tempfile::tempdir).transpose().map_err(|error| error.to_string())?;
        let mut ran = Vec::new();
        if !usual.is_empty() {
            let packages: HashSet<&str> = usual.iter().map(|test| self.package_of(test).0).collect();
            let packages: Vec<&str> = packages.into_iter().filter(|_| !all).collect();
            let programs = self.build(context, &packages, profiles.as_ref().map(tempfile::TempDir::path)).await?;
            for program in programs {
                let mine: Vec<&Test> = usual.iter().filter(|test| is_below(test, &program.group)).copied().collect();
                if mine.is_empty() {
                    continue;
                }
                let whole = self.programs.iter().any(|known| known.group == program.group) && all;
                for part in parts(&mine, whole) {
                    let mut start = self.start(context, &program)?;
                    if !whole {
                        start = start.args(["--exact"]).args(part.iter().map(|test| &test.key));
                        if wanted.len() == 1 {
                            // Who asks for one test that is usually left out wants to see it run.
                            start = start.args(["--include-ignored"]);
                        }
                    }
                    if let Some(profiles) = &profiles {
                        start = start.env("LLVM_PROFILE_FILE", profiles.path().join("%p-%m.profraw"));
                    }
                    let failed = self.follow(context, &start, part, &program.folder).await?;
                    if coverage && !failed.is_empty() && failed.len() < part.len() {
                        // On Windows a test program in which something failed ends without writing its counters. So the
                        // others run once more, only for these.
                        let mut again = if whole { start.args(["--exact"]) } else { start };
                        for name in &failed {
                            again = again.args(["--skip", name]);
                        }
                        context.run(&again, &[], |_, _| {}).await?;
                    }
                }
                ran.push(program.file);
            }
        }
        let packages: HashSet<&str> = documented.iter().map(|test| self.package_of(test).0).collect();
        for package in packages {
            let mine: Vec<&Test> = documented.iter().filter(|test| self.package_of(test).0 == package).copied().collect();
            let folder = self.packages.values().find(|known| known.name == package).map_or(&self.root, |known| &known.folder);
            // These names have spaces, and rustdoc splits what it gets at each one. So a word of the name must do, and
            // what else has this word runs too, without a result here.
            let words: HashSet<&str> = mine.iter().filter_map(|test| word_of(&test.key)).collect();
            let start = self.cargo(context)?.args(["test", "--doc", "-p", package, "--"]);
            self.follow(context, &start.args(words.into_iter().filter(|_| !all)), &mine, folder).await?;
        }
        let Some(profiles) = profiles.filter(|_| !ran.is_empty()) else { return Ok(None) };
        // The tools of LLVM stand beside the libraries of the compiler, when they are installed.
        let mut tools = vec![self.libraries.with_file_name("bin")];
        // Who wrote the counters can read them too.
        let others = if self.has_counters() { ["llvm-cov", "clang"] } else { ["clang", "llvm-cov"] };
        tools.extend(others.iter().filter_map(|name| Some(context.tool(name).ok()?.file.parent()?.to_path_buf())));
        of_llvm(context, &tools, profiles.path(), &ran).await.map(Some)
    }

    /// The name of the package, and of the group below it.
    fn package_of<'a>(&self, test: &'a Test) -> (&'a str, &'a str) {
        let mut parts = test.id[self.id.len() + 1..].splitn(3, '/');
        (parts.next().unwrap_or_default(), parts.next().unwrap_or_default())
    }

    /// Runs a program and reads what it says about its tests. Returns the keys of those that failed.
    async fn follow(
        &self,
        context: &Context,
        program: &Program,
        wanted: &[&Test],
        folder: &Path,
    ) -> Result<Vec<String>, String> {
        let ids: HashMap<&str, &str> = wanted.iter().map(|test| (test.key.as_str(), test.id.as_str())).collect();
        let mut ended: HashSet<&str> = HashSet::new();
        let mut failed: HashMap<&str, String> = HashMap::new();
        let mut inside: Option<&str> = None;
        let mut errors = String::new();
        wanted.iter().for_each(|test| (context.tell)(Event::Started(test.id.clone())));
        let code = context
            .run(program, &[], |stream, line| {
                context.output(line);
                if stream == Stream::Stderr {
                    errors.push_str(line);
                    errors.push('\n');
                    return;
                }
                if let Some(name) = line.strip_prefix("---- ").and_then(|line| line.strip_suffix(" ----")) {
                    let name = name.trim_end_matches(" stdout").trim_end_matches(" stderr");
                    inside = ids.get(name).copied();
                } else if line == "failures:" || line.starts_with("test result: ") {
                    inside = None;
                } else if let Some(id) = inside {
                    let text = failed.entry(id).or_default();
                    text.push_str(line);
                    text.push('\n');
                } else if let Some((id, outcome)) = result_line(line, &ids) {
                    ended.insert(id);
                    (context.tell)(Event::Ended(id.to_owned(), TestResult::new(outcome)));
                    if outcome == Outcome::Failed {
                        failed.entry(id).or_default();
                    }
                }
            })
            .await?;
        let mut bad: HashSet<&str> = failed.keys().copied().collect();
        for (id, output) in failed {
            let result = TestResult { failures: vec![self.failure(&output, folder)], output, ..TestResult::new(Outcome::Failed) };
            (context.tell)(Event::Ended(id.to_owned(), result));
        }
        if code != Some(0) {
            // A test that ends the whole program leaves the others without a result.
            let code = code.map_or("nothing".to_owned(), |code| code.to_string());
            for test in wanted.iter().filter(|test| !ended.contains(test.id.as_str())) {
                let text = format!("the program ended with {code} before this test did: {}", last_lines(&errors));
                (context.tell)(Event::Ended(test.id.clone(), TestResult::failed(text)));
                bad.insert(&test.id);
            }
        }
        Ok(wanted.iter().filter(|test| bad.contains(test.id.as_str())).map(|test| test.key.clone()).collect())
    }

    /// `thread 'a' (12) panicked at src\lib.rs:5:9:`, and the message in the next lines.
    fn failure(&self, output: &str, folder: &Path) -> Failure {
        static PANIC: OnceLock<Regex> = OnceLock::new();
        let panic = PANIC.get_or_init(|| Regex::new(r"panicked at (.+?):(\d+):\d+:\n").unwrap_or_else(|error| unreachable!("{error}")));
        let Some(found) = panic.captures(output) else {
            return Failure { text: output.trim().to_owned(), ..Failure::default() };
        };
        let start = found.get(0).map_or(0, |whole| whole.end());
        let ends = ["\nnote: ", "\nstack backtrace:"].iter().filter_map(|end| output[start..].find(end));
        let text = &output[start..start + ends.min().unwrap_or(output.len() - start)];
        let side = |name: &str| text.lines().find_map(|line| line.trim_start().strip_prefix(name)).map(|value| value.trim().to_owned());
        let line = found[2].parse::<usize>().ok().and_then(|line| line.checked_sub(1));
        Failure {
            text: text.trim().to_owned(),
            actual: side("left: "),
            expected: side("right: "),
            spot: line.map(|line| Spot { file: self.file(&found[1], folder), line }),
        }
    }

    pub async fn debug(&self, context: &Context, wanted: &[Test]) -> Result<Configuration, String> {
        let first = &wanted[0];
        let (package, group) = self.package_of(first);
        if group == DOCUMENTATION {
            return Err("a test in documentation cannot be debugged".to_owned());
        }
        let programs = self.build(context, &[package], None).await?;
        let program = programs.iter().find(|program| is_below(first, &program.group)).ok_or("the test program is gone")?;
        if !wanted.iter().all(|test| is_below(test, &program.group)) {
            return Err("these tests stand in several programs: debug those of one".to_owned());
        }
        let options = ["--exact", "--nocapture", "--test-threads=1"];
        let args: Vec<&str> = wanted.iter().map(|test| test.key.as_str()).chain(options).collect();
        configuration(json!({
            "name": format!("Debug {}", first.name),
            "type": "lldb",
            "request": "launch",
            "program": program.file,
            "args": args,
            "cwd": program.folder,
            "env": { "PATH": self.path(context, program)?.to_string_lossy(), "CARGO_MANIFEST_DIR": program.folder },
            "sourceLanguages": ["rust"],
        }))
    }

    pub fn saved(&mut self, file: &Path, tests: &mut Tests) -> bool {
        let is_manifest = file.file_name().is_some_and(|name| name == "Cargo.toml");
        if !file.starts_with(&self.folder) || is_manifest || file.extension().is_none_or(|kind| kind != "rs") {
            return is_manifest && file.starts_with(&self.folder);
        }
        for program in self.programs.iter().filter(|program| file.starts_with(&program.folder)) {
            let spots = functions(&program.source);
            tests.place_again(|test| is_below(test, &program.group).then(|| spot_of(&spots, &test.key)));
        }
        false
    }
}

/// `parse` of `src/lib.rs - parse (line 12)`, or the file when it has no name.
fn word_of(key: &str) -> Option<&str> {
    let (file, name) = key.split_once(" - ")?;
    name.split_whitespace().next().filter(|word| *word != "(line").or(Some(file))
}

/// Whether the documentation of this library has code in it. Asking Cargo builds it, so look first.
fn has_examples(target: &Target) -> bool {
    let is_library = target.doctest && target.kind.iter().any(|kind| kind.contains("lib") || kind == "proc-macro");
    let folder = target.src_path.parent().filter(|_| is_library);
    folder.is_some_and(|folder| {
        let files = ignore::Walk::new(folder).flatten().map(ignore::DirEntry::into_path);
        let mut sources = files.filter(|file| file.extension().is_some_and(|kind| kind == "rs"));
        sources.any(|file| {
            let text = fs::read_to_string(file).unwrap_or_default();
            text.lines().map(str::trim_start).any(|line| {
                let documented = line.strip_prefix("///").or(line.strip_prefix("//!"));
                documented.is_some_and(|line| line.trim_start().starts_with("```"))
            })
        })
    })
}

/// Adds `parser::tests::empty` below its modules.
fn add(tests: &mut Tests, group: &str, key: &str, spot: Option<Spot>) {
    let (modules, name) = key.rsplit_once("::").unwrap_or(("", key));
    let parent = modules.split("::").filter(|module| !module.is_empty()).fold(group.to_owned(), |parent, module| tests.group(&parent, module, None));
    let id = format!("{parent}/{name}");
    tests.add(Test { id, parent: Some(parent), name: name.to_owned(), kind: Kind::Test, spot, key: key.to_owned() });
}

/// A macro may make a module with a case for each value out of one function: then that function is the place.
fn spot_of(spots: &HashMap<String, Spot>, name: &str) -> Option<Spot> {
    spots.get(name).or_else(|| spots.get(name.rsplit_once("::")?.0)).cloned()
}

fn is_below(test: &Test, group: &str) -> bool {
    test.id.strip_prefix(group).is_some_and(|rest| rest.starts_with('/'))
}

/// `test parser::empty ... ok`, or `test fails - should panic ... ok`.
fn result_line<'a>(line: &str, ids: &HashMap<&str, &'a str>) -> Option<(&'a str, Outcome)> {
    let (name, outcome) = line.strip_prefix("test ")?.split_once(" ... ")?;
    let id = ids.get(name).or_else(|| ids.get(name.rsplit_once(" - ")?.0))?;
    let outcome = match outcome.split([' ', ',']).next()? {
        "ok" => Outcome::Passed,
        "FAILED" => Outcome::Failed,
        "ignored" => Outcome::Skipped,
        _ => return None,
    };
    Some((id, outcome))
}

fn parts<'a>(tests: &'a [&'a Test], whole: bool) -> Vec<&'a [&'a Test]> {
    if whole {
        return vec![tests];
    }
    let (mut parts, mut start, mut length) = (Vec::new(), 0, 0);
    for (at, test) in tests.iter().enumerate() {
        length += test.key.len() + 3;
        if length > NAMES && at > start {
            parts.push(&tests[start..at]);
            (start, length) = (at, test.key.len() + 3);
        }
    }
    parts.push(&tests[start..]);
    parts
}
