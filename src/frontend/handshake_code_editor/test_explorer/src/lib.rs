//! The tests of a project, without a screen: a tree to draw, and runs of it.
//!
//! # Public interface
//!
//! - [`TestExplorer`]: one for each project folder. `refresh()` finds the tests, `run(..)` runs them, also with
//!   [`How::Coverage`], `cancel()` stops, `run_again()` and `run_failed()` repeat. `debug(..)` gives the launch
//!   configuration for some tests. `changes()` tells when to draw again.
//! - [`TestState`], through `explorer.read(|state| ..)`: everything a screen shows. `state.tests` is the tree,
//!   `state.outcome(id)` the mark of a test or group, `state.at(file, line)` the test at the cursor,
//!   `state.in_file(file)` the marks of a file, `state.failures()` what to go through with the keys for the next and the
//!   previous failure, `state.runs` the earlier runs.
//! - [`Coverage`]: how often each line ran, with the next and the previous line that did not.
//!
//! # Which tests
//!
//! Cargo (with the tests in documentation), pytest or unittest, the runner of Node.js, Vitest, Jest and Mocha, and CTest.
//! Each is asked in the form that it has for other programs. Only the tests of Cargo are read as text, because their form
//! for programs exists only in the nightly compiler.
//!
//! # What always holds
//!
//! - Finding tests runs code of the project, as running them does. So nothing happens in a folder that the person does
//!   not trust.
//! - `handshake_dependencies` says where Cargo, Python, Node.js and CTest are. Vitest, Jest and Mocha are those of the
//!   project.
//! - Everything a run started ends with it, and with Handshake.
//! - Lines start at 0, as in the editor.

mod cargo;
mod context;
mod coverage;
mod ctest;
mod explorer;
mod javascript;
mod javascript_source;
mod python;
mod rust_source;
mod state;
mod suite;

pub use coverage::{Coverage, FileCoverage};
pub use explorer::{How, TestExplorer};
pub use handshake_code_editor_helper_process::FolderTrust;
pub use handshake_dependencies::Places;
pub use state::{Failure, Kind, Outcome, Phase, Run, Spot, Test, TestId, TestResult, TestState, Tests};
