//! When Handshake crashes, most programs that it started end with it. Some do not: the servers of the backend, and programs
//! from the Microsoft Store. The watcher program Palmistry survives the crash and writes down which programs it was told
//! about. At the next start this crate finds the ones that still run, so that the person can end them.
//!
//! # Public interface
//!
//! - [`watch`]: tells Palmistry about a program that may survive a crash. Servers of the backend are told already.
//! - [`left_running`]: what still runs from sessions that crashed, for a list at the start.
//! - [`LeftRunning::process`]: what to show: its path, its id and when it started. `process.end()` ends it.
//!
//! # What always holds
//!
//! - A program is known by its id and the moment it started together, so another one that got the same id is never taken
//!   for it.
//! - Nothing is ended here. Call `end()` only after the person chose this program.
//! - There is no second list: the record of Palmistry is the only one.

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

pub use handshake_code_editor_helper_process::RunningProcess;
use serde::Deserialize;

/// A program that Handshake started and that outlived it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeftRunning {
    pub process: RunningProcess,
    /// When Handshake crashed.
    pub crashed: SystemTime,
}

/// While this lives, Palmistry knows about the program.
#[derive(Debug)]
pub struct Watched {
    process: u32,
    id: u64,
}

/// The part of Palmistry's record of a crash that is needed here.
#[derive(Deserialize)]
struct Crash {
    #[serde(default)]
    children: Vec<Child>,
}

#[derive(Deserialize)]
struct Child {
    child_process_id: u32,
    creation_time_100ns: Option<u64>,
}

/// Call it right after starting a program that Windows does not end together with Handshake.
pub fn watch(process: &RunningProcess) -> Watched {
    let id = (u64::from(process.id) << 32) | (process.started & 0xFFFF_FFFF);
    // Palmistry also wants a file in which a program counts its progress. These programs have none, and then it only keeps
    // an eye on whether they run.
    let no_progress = std::env::temp_dir().join(format!("handshake-no-progress-{id:x}"));
    let note_after = Duration::from_secs(5);
    palmistry_launch::enqueue_palmistry_mcp_server(process.id, id, Some(process.started), no_progress, note_after);
    Watched { process: process.id, id }
}

impl Drop for Watched {
    fn drop(&mut self) {
        palmistry_launch::enqueue_palmistry_mcp_server_deregister(self.process, self.id, false);
    }
}

/// The programs of this Windows account that still run from sessions that crashed, the last crash first.
pub fn left_running() -> Vec<LeftRunning> {
    let mut found: HashMap<u32, LeftRunning> = HashMap::new();
    for entry in records().into_iter().flat_map(fs::read_dir).flatten().flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with("survivor-crash-") || !name.ends_with(".json") {
            continue;
        }
        // A record that cannot be read names nothing that could be recognised.
        let Some(crash) = fs::read(entry.path()).ok().and_then(|text| serde_json::from_slice::<Crash>(&text).ok()) else { continue };
        let Some(crashed) = entry.metadata().ok().and_then(|data| data.modified().ok()) else { continue };
        for child in crash.children {
            let process = RunningProcess::find(child.child_process_id);
            let same = process.filter(|process| Some(process.started) == child.creation_time_100ns);
            if let Some(process) = same {
                found.entry(process.id).or_insert(LeftRunning { process, crashed });
            }
        }
    }
    let mut all: Vec<_> = found.into_values().collect();
    all.sort_by(|a, b| b.crashed.cmp(&a.crashed).then(a.process.id.cmp(&b.process.id)));
    all
}

/// The folder where Palmistry writes its records.
fn records() -> Option<PathBuf> {
    let chosen = std::env::var_os("HANDSHAKE_PALMISTRY_SURVIVOR_DIR").map(PathBuf::from);
    chosen.or_else(|| Some(dirs::data_local_dir()?.join("handshake").join("palmistry").join("survivors")))
}
