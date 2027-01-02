//! Tasks and launch configurations, as VS Code has them, without a screen.
//!
//! # Public interface
//!
//! - [`TasksFile::read`], [`LaunchFile::read`]: `.vscode/tasks.json` and `.vscode/launch.json` of a project folder.
//!   [`detect_tasks`]: what Cargo.toml, package.json and tsconfig.json offer, to be added with
//!   `tasks_file.add_found(..)`. [`detect_tool_tasks`]: the same for gulp, Grunt and Jake.
//! - [`run_file`], [`debug_file`]: the open file. For a file in C or C++ the configuration names the task of
//!   [`build_file`] as its `preLaunchTask`.
//! - [`Plan`]: a task with those it depends on. `plan.questions(..)` says what to ask the person, `plan.fill(..)` puts
//!   the answers and the [`Place`] of the person into it. It takes the answers twice, the second time with dots for the
//!   hidden ones: a run keeps and shows only that text. For a [`Configuration`], [`questions`] and [`fill`] do this
//!   with its `fields`.
//! - [`TaskRunner`]: `start(plan, project)` gives a [`TaskRun`]; `run.read(|state| ..)` is what to draw: output, problems,
//!   phase. `run.ready().await` is for a `preLaunchTask`.
//! - [`CargoBuild`]: builds the program of a launch configuration that says `cargo` instead of `program`.
//! - [`ProblemReader`]: finds problems in text, with `task.matchers()`. Use it for a task that runs in a terminal.
//! - [`Shell`]: which shell runs command lines. `task.command_line(&shell)` and [`terminal_input`] are for running
//!   something in a terminal instead.
//!
//! # What always holds
//!
//! - A program starts only through [`TaskRunner`] and [`detect_tool_tasks`], and only when [`FolderTrust`] says that the
//!   person trusts the project folder. Everything else only reads files.
//! - `handshake_dependencies` says where a program is, never in the project. A project can name a program in it only by
//!   its path.
//! - Everything that a task started ends with it, and with Handshake. So a program of the Microsoft Store is never
//!   chosen here: its children escape this.
//! - Lines and columns start at 0, as in the editor.

mod cargo_build;
mod detect;
mod detect_tools;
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
pub use detect_tools::detect_tool_tasks;
pub use handshake_code_editor_helper_process::{FolderTrust, Hidden};
pub use launch::{Compound, Configuration, LaunchFile};
pub use matcher::{Matcher, Problem, ProblemReader, Severity, Work};
pub use run_file::{build_file, debug_file, needs_static, project_python, run_file, terminal_input};
pub use runner::{OutputLine, Plan, TaskEnd, TaskPhase, TaskRun, TaskRunner, TaskState};
pub use settings_file::{Choice, Input, InputKind};
pub use shell::{Quoting, Shell, Word};
pub use task::{Group, Show, Task, TasksFile};
pub use variables::{fill, questions, Answers, Place, Question};
