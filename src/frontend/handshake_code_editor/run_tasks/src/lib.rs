//! Tasks and launch configurations, as VS Code has them, without a screen.
//!
//! # Public interface
//!
//! - [`TasksFile::read`], [`LaunchFile::read`]: `.vscode/tasks.json` and `.vscode/launch.json` of a project folder.
//!   [`detect_tasks`]: what Cargo.toml, package.json and tsconfig.json offer, to be added with
//!   `tasks_file.add_found(..)`. [`run_file`], [`debug_file`]: the open file.
//! - [`Plan`]: a task with those it depends on. `plan.questions(..)` says what to ask the person, `plan.fill(..)` puts
//!   the answers and the [`Place`] of the person into it. For a [`Configuration`], [`questions`] and [`fill`] do this
//!   with its `fields`.
//! - [`TaskRunner`]: `start(plan, project)` gives a [`TaskRun`]; `run.read(|state| ..)` is what to draw: output, problems,
//!   phase. `run.ready().await` is for a `preLaunchTask`.
//! - [`CargoBuild`]: builds the program of a launch configuration that says `cargo` instead of `program`.
//! - [`ProblemReader`]: finds problems in text, with `task.matchers()`. Use it for a task that runs in a terminal.
//! - [`Shell`]: which shell runs command lines.
//!
//! # What always holds
//!
//! - Reading files and finding tasks starts nothing. A program starts only through [`TaskRunner`], and only when
//!   [`FolderTrust`] says that the person trusts the project folder.
//! - A program name is looked up on the PATH, never in the project. A project can name a program in it only by its path.
//! - Everything that a task started ends with it, and with Handshake. So a program of the Microsoft Store is never
//!   chosen here: its children escape this.
//! - Lines and columns start at 0, as in the editor.

mod cargo_build;
mod detect;
mod launch;
mod matcher;
mod run_file;
mod runner;
mod settings_file;
mod shell;
mod task;
mod variables;

pub use cargo_build::CargoBuild;
pub use detect::detect_tasks;
pub use handshake_code_editor_helper_process::FolderTrust;
pub use launch::{Compound, Configuration, LaunchFile};
pub use matcher::{Matcher, Problem, ProblemReader, Severity, Work};
pub use run_file::{debug_file, project_python, run_file};
pub use runner::{OutputLine, Plan, TaskEnd, TaskPhase, TaskRun, TaskRunner, TaskState};
pub use settings_file::{Choice, Input, InputKind};
pub use shell::{find_program, Quoting, Shell, Word};
pub use task::{Group, Show, Task, TasksFile};
pub use variables::{fill, questions, Answers, Place, Question};
