use std::path::{Path, PathBuf};

use handshake_code_editor_run_tasks::Configuration;
use ignore::WalkBuilder;
use serde_json::Value;

use crate::cargo::Cargo;
use crate::context::Context;
use crate::ctest::CTest;
use crate::javascript::JavaScript;
use crate::python::Python;
use crate::state::{Test, Tests};
use crate::Coverage;

/// What one runner knows of one folder.
pub(crate) enum Suite {
    Cargo(Cargo),
    Python(Python),
    JavaScript(JavaScript),
    CTest(CTest),
}

impl Suite {
    /// The suites of a project folder. Only files are read for this.
    pub fn all(project: &Path) -> Vec<Self> {
        let files = files(project);
        let cargo = topmost(&files, "Cargo.toml").into_iter().map(|folder| Self::Cargo(Cargo::new(folder)));
        let python = Python::new(project, &files).map(Self::Python);
        let javascript = JavaScript::all(project, &files).into_iter().map(Self::JavaScript);
        let ctest = topmost(&files, "CMakeLists.txt").into_iter().filter_map(CTest::new).map(Self::CTest);
        cargo.chain(python).chain(javascript).chain(ctest).collect()
    }

    pub fn id(&self) -> &str {
        match self {
            Self::Cargo(suite) => &suite.id,
            Self::Python(suite) => &suite.id,
            Self::JavaScript(suite) => &suite.id,
            Self::CTest(suite) => &suite.id,
        }
    }

    pub async fn discover(&mut self, context: &Context, tests: &mut Tests) -> Result<(), String> {
        match self {
            Self::Cargo(suite) => suite.discover(context, tests).await,
            Self::Python(suite) => suite.discover(context, tests).await,
            Self::JavaScript(suite) => suite.discover(context, tests),
            Self::CTest(suite) => suite.discover(context, tests).await,
        }
    }

    /// `all` when `wanted` is everything it has.
    pub async fn run(&self, context: &Context, wanted: &[Test], all: bool, coverage: bool) -> Result<Option<Coverage>, String> {
        match self {
            Self::Cargo(suite) => suite.run(context, wanted, all, coverage).await,
            Self::Python(suite) => suite.run(context, wanted, coverage).await,
            Self::JavaScript(suite) => suite.run(context, wanted, coverage).await,
            Self::CTest(suite) => suite.run(context, wanted, all, coverage).await,
        }
    }

    pub async fn debug(&self, context: &Context, wanted: &[Test]) -> Result<Configuration, String> {
        match self {
            Self::Cargo(suite) => suite.debug(context, wanted).await,
            Self::Python(suite) => suite.debug(context, wanted),
            Self::JavaScript(suite) => suite.debug(wanted),
            Self::CTest(suite) => suite.debug(context, wanted).await,
        }
    }

    /// A file was saved. Returns whether its tests must be found again; otherwise their places are right now.
    pub fn saved(&mut self, file: &Path, tests: &mut Tests) -> bool {
        match self {
            Self::Cargo(suite) => suite.saved(file, tests),
            Self::Python(suite) => suite.has(file),
            Self::JavaScript(suite) => suite.has(file),
            Self::CTest(suite) => suite.has(file),
        }
    }
}

/// The files of a project, without those that Git leaves out.
fn files(project: &Path) -> Vec<PathBuf> {
    let skip = ["node_modules", "target", "__pycache__", "venv", "dist"];
    let walk = WalkBuilder::new(project)
        .require_git(false)
        .filter_entry(move |entry| !skip.iter().any(|name| entry.file_name() == *name))
        .build();
    let files = walk.flatten().filter(|entry| entry.file_type().is_some_and(|kind| kind.is_file()));
    let mut files: Vec<_> = files.map(ignore::DirEntry::into_path).collect();
    files.sort();
    files
}

/// The folders with this file that do not stand in another folder with it: one workspace has many such files.
fn topmost(files: &[PathBuf], name: &str) -> Vec<PathBuf> {
    let mut folders: Vec<PathBuf> = files
        .iter()
        .filter(|file| file.file_name().is_some_and(|found| found == name))
        .filter_map(|file| Some(file.parent()?.to_path_buf()))
        .collect();
    folders.sort_by_key(|folder| folder.components().count());
    let mut top: Vec<PathBuf> = Vec::new();
    for folder in folders {
        if !top.iter().any(|above| folder.starts_with(above)) {
            top.push(folder);
        }
    }
    top
}

pub(crate) fn configuration(fields: Value) -> Result<Configuration, String> {
    Configuration::from_fields(fields.as_object().cloned().unwrap_or_default())
}

/// How a person knows the folder: its place in the project, or the name of the project.
pub(crate) fn folder_name(project: &Path, folder: &Path) -> String {
    let below = crate::context::below(project, folder);
    if below.is_empty() { project.file_name().unwrap_or_default().to_string_lossy().into_owned() } else { below }
}
