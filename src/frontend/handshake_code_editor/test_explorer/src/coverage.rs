use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use handshake_code_editor_helper_process::{Program, Stream};

use crate::context::{last_lines, Context};
use crate::state::same_file;

/// Which lines the tests reached. Programs that end in a failure often tell nothing, so a test that failed may be missing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Coverage {
    /// Only files of the project.
    pub files: BTreeMap<PathBuf, FileCoverage>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileCoverage {
    /// How often each line ran. Lines start at 0; one without code is not in it.
    pub lines: BTreeMap<usize, u64>,
    /// Reached, and all. 0 of 0 when the runner does not count them.
    pub functions: (usize, usize),
    pub branches: (usize, usize),
}

impl Coverage {
    pub fn file(&self, file: &Path) -> Option<&FileCoverage> {
        self.files.get(file).or_else(|| self.files.iter().find(|(known, _)| same_file(known, file)).map(|(_, found)| found))
    }

    /// Reached lines, and all lines with code.
    pub fn lines(&self) -> (usize, usize) {
        self.files.values().map(FileCoverage::reached).fold((0, 0), |sum, file| (sum.0 + file.0, sum.1 + file.1))
    }

    pub(crate) fn add(&mut self, other: Self) {
        for (file, more) in other.files {
            let known = self.files.entry(file).or_default();
            for (line, count) in more.lines {
                *known.lines.entry(line).or_default() += count;
            }
            // Two reports about one file do not tell which functions they have in common.
            known.functions = known.functions.max(more.functions);
            known.branches = known.branches.max(more.branches);
        }
    }

    /// Reads the LCOV format, which all runners here can write. `folder` is where its relative paths start.
    pub(crate) fn from_lcov(text: &str, folder: &Path, project: &Path) -> Self {
        let mut all = Self::default();
        let mut current: Option<(PathBuf, FileCoverage)> = None;
        for line in text.lines() {
            let (name, value) = line.split_once(':').unwrap_or((line, ""));
            if name == "SF" {
                let file: PathBuf = folder.join(value.trim()).components().collect();
                current = Some((file, FileCoverage::default()));
                continue;
            }
            let Some((_, file)) = &mut current else { continue };
            let number = || value.trim().parse().unwrap_or(0);
            match name {
                "DA" => {
                    let mut parts = value.split(',').map(str::trim);
                    let (line, count) = (parts.next().and_then(|line| line.parse::<usize>().ok()), parts.next());
                    if let (Some(line), Some(count)) = (line.and_then(|line| line.checked_sub(1)), count) {
                        // Some tools write a count that is too large for them as a negative one.
                        *file.lines.entry(line).or_default() += count.parse().unwrap_or(0);
                    }
                }
                "FNH" => file.functions.0 = number(),
                "FNF" => file.functions.1 = number(),
                "BRH" => file.branches.0 = number(),
                "BRF" => file.branches.1 = number(),
                "end_of_record" => {
                    if let Some((path, file)) = current.take().filter(|(path, _)| path.starts_with(project)) {
                        all.add(Self { files: BTreeMap::from([(path, file)]) });
                    }
                }
                _ => {}
            }
        }
        all
    }
}

impl FileCoverage {
    /// Reached lines, and all lines with code.
    pub fn reached(&self) -> (usize, usize) {
        (self.lines.values().filter(|count| **count > 0).count(), self.lines.len())
    }

    /// The first line of the next block that no test reached. At the end it starts again at the top.
    pub fn next_missed(&self, line: usize) -> Option<usize> {
        let blocks = self.missed_blocks();
        blocks.iter().find(|start| **start > line).or(blocks.first()).copied()
    }

    pub fn previous_missed(&self, line: usize) -> Option<usize> {
        let blocks = self.missed_blocks();
        blocks.iter().rfind(|start| **start < line).or(blocks.last()).copied()
    }

    fn missed_blocks(&self) -> Vec<usize> {
        let mut blocks = Vec::new();
        let mut inside = false;
        for (line, count) in &self.lines {
            if *count == 0 && !inside {
                blocks.push(*line);
            }
            inside = *count == 0;
        }
        blocks
    }
}

/// Reads the counters that programs of Clang and Rust wrote into `profiles`. `tools` are the folders where the two tools
/// of LLVM may be; their version must fit the compiler.
pub(crate) async fn of_llvm(
    context: &Context,
    tools: &[PathBuf],
    profiles: &Path,
    programs: &[PathBuf],
) -> Result<Coverage, String> {
    let find = |name: &str| {
        let files = tools.iter().map(|folder| folder.join(format!("{name}{}", std::env::consts::EXE_SUFFIX)));
        files.into_iter().find(|file| file.is_file())
    };
    let (Some(merge), Some(export)) = (find("llvm-profdata"), find("llvm-cov")) else {
        return Err("coverage needs llvm-profdata and llvm-cov; for Rust: rustup component add llvm-tools".to_owned());
    };
    let files = fs::read_dir(profiles).map_err(|error| error.to_string())?.flatten().map(|file| file.path());
    let raw: Vec<_> = files.filter(|file| file.extension().is_some_and(|kind| kind == "profraw")).collect();
    if raw.is_empty() {
        return Err("the tests wrote no counters".to_owned());
    }
    let list = profiles.join("files.txt");
    let names: Vec<_> = raw.iter().map(|file| file.to_string_lossy()).collect();
    fs::write(&list, names.join("\n")).map_err(|error| error.to_string())?;
    let merged = profiles.join("all.profdata");
    let program = Program::for_project(merge, &context.project).args(["merge", "-sparse", "-f"]);
    context.ask(&program.args([&list]).args(["-o"]).args([&merged]), &[]).await?;
    let mut program = Program::for_project(export, &context.project).args(["export", "-format=lcov"]);
    program = program.args([format!("-instr-profile={}", merged.display())]);
    for (number, file) in programs.iter().enumerate() {
        program = if number == 0 { program.args([file]) } else { program.args(["-object"]).args([file]) };
    }
    let (mut text, mut errors) = (String::new(), String::new());
    let code = context
        .run(&program, &[], |stream, line| {
            let text = if stream == Stream::Stdout { &mut text } else { &mut errors };
            text.push_str(line);
            text.push('\n');
        })
        .await?;
    // It also complains about single functions that do not fit, and still gives the rest.
    if code != Some(0) && text.is_empty() {
        return Err(format!("llvm-cov failed: {}", last_lines(&errors)));
    }
    Ok(Coverage::from_lcov(&text, &context.project, &context.project))
}
