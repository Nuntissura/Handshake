//! For the Windows installer: the same as the app does. Except for `setup` and `describe` it writes one JSON object on each
//! line.
//!
//! ```text
//! handshake-dependencies setup    asks the person in a window, shows the progress there, and fetches; for after the installation
//! handshake-dependencies describe the whole list as text, with purpose, source, licence and checksum
//! handshake-dependencies list     what the first installation fetches, what is here, and the sizes
//! handshake-dependencies install  fetches what is missing; called again it goes on where it stopped
//! handshake-dependencies check    compares every byte of what was installed
//! handshake-dependencies remove   deletes what Handshake placed, and nothing of the person
//! handshake-dependencies use-own <id>   uses the copy that `list` found on this computer, when the person wants that
//!   --folder <path>               another folder than the one of this person; stands last
//! ```
//!
//! It ends with 0 when all is well, with 2 when something is missing or left (the app works without it and goes on later),
//! and with 1 when it was called wrongly.

// An installer that starts a program with a console shows its window.
#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
mod window;

use std::cell::Cell;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use handshake_dependencies::{
    check, choose_own, default_folder, install_all, item, on_this_computer, remove_all, states, to_do, Item, Places,
    State, LIST,
};
use serde_json::{json, Value};

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    let command = args.next().and_then(|command| command.into_string().ok()).unwrap_or_default();
    let id = if command == "use-own" { args.next().and_then(|id| id.into_string().ok()) } else { None };
    let folder = match (args.next(), args.next(), args.next()) {
        (None, ..) => default_folder(),
        (Some(name), Some(folder), None) if name == "--folder" => Some(PathBuf::from(folder)),
        _ => None,
    };
    let Some(folder) = folder.filter(|folder| folder.is_absolute()) else {
        say(json!({ "error": "the folder must be an absolute path" }));
        return ExitCode::FAILURE;
    };
    let well = match command.as_str() {
        #[cfg(windows)]
        "setup" => window::show(&folder, &places(&folder)),
        "describe" => describe(),
        "list" => list(&folder),
        "install" => install(&folder),
        "check" => check_all(&folder),
        "remove" => remove(&folder),
        "use-own" => use_own(&id.unwrap_or_default(), &folder),
        _ => {
            say(json!({ "error": "use setup, describe, list, install, check, remove or use-own" }));
            return ExitCode::FAILURE;
        }
    };
    if well { ExitCode::SUCCESS } else { ExitCode::from(2) }
}

/// Without a reader of the output the work still goes on.
fn say(line: Value) {
    let _ = writeln!(std::io::stdout(), "{line}");
}

fn places(folder: &Path) -> Places {
    Places { folder: Some(folder.to_owned()), ..Places::of_this_computer(Vec::new()) }
}

fn describe() -> bool {
    let mut out = std::io::stdout();
    let first = "The programs of others that Handshake uses. Those of the first installation are offered after Handshake is\n\
                 installed, the others only when you ask for them. You can look at them and change them in Handshake, under\n\
                 Settings > Notes > Dependencies.";
    let mut written = writeln!(out, "{first}");
    for item in LIST.iter() {
        let when = if item.first_install { "first installation" } else { "on request" };
        let Item { name, version, purpose, licence, home, .. } = item;
        written = written.and(writeln!(out, "\n{name} {version} ({when})\n  {purpose}\n  Licence: {licence}\n  Maker: {home}"));
        for download in &item.downloads {
            let sum = if download.sha256.is_empty() { "not fixed yet, so it is not fetched" } else { &download.sha256 };
            written = written.and(writeln!(out, "  Source: {}\n  Bytes: {}\n  SHA-256: {sum}", download.url, download.bytes));
        }
    }
    written.is_ok()
}

fn list(folder: &Path) -> bool {
    let (places, to_do) = (places(folder), to_do(folder));
    for (item, state) in LIST.iter().zip(states(&places)) {
        let fetch = to_do.iter().any(|order| order.item().id == item.id);
        let own = on_this_computer(&item.id, &places);
        say(json!({ "item": item, "bytes": item.bytes(), "state": state, "fetch": fetch, "already_on_this_computer": own }));
    }
    let bytes: u64 = to_do.iter().map(|order| order.item().bytes()).sum();
    say(json!({ "fetch_items": to_do.len(), "fetch_bytes": bytes }));
    to_do.is_empty()
}

fn install(folder: &Path) -> bool {
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(error) => {
            say(json!({ "error": error.to_string() }));
            return false;
        }
    };
    let to_do = to_do(folder);
    let all: u64 = to_do.iter().map(|order| order.item().bytes()).sum();
    let (said, id, before, now) = (Cell::new(0), Cell::new(String::new()), Cell::new(0), Cell::new(0));
    let done = runtime.block_on(install_all(&to_do, folder, |progress| {
        let current = id.take();
        if current != progress.id {
            before.set(before.get() + now.get());
        }
        id.set(progress.id.to_owned());
        now.set(progress.bytes);
        // One line for each MiB is enough for a bar.
        let sum = before.get() + now.get();
        if sum >> 20 != said.get() {
            said.set(sum >> 20);
            say(json!({ "id": progress.id, "bytes": progress.bytes, "of": progress.of, "sum": sum, "all": all }));
        }
    }));
    let mut well = true;
    for (id, result) in done {
        match result {
            Ok(installed) => say(json!({ "id": id, "installed": installed.version })),
            Err(error) => {
                well = false;
                say(json!({ "id": id, "error": error.to_string() }));
            }
        }
    }
    well
}

fn check_all(folder: &Path) -> bool {
    let places = places(folder);
    let mut well = true;
    for state in LIST.iter().filter_map(|item| check(&item.id, &places)) {
        let fetched = item(state.id).is_some_and(Item::can_be_fetched);
        well &= state.state == State::Present || !state.expected || !fetched;
        say(json!(state));
    }
    well
}

fn use_own(id: &str, folder: &Path) -> bool {
    let chosen = match on_this_computer(id, &places(folder)) {
        Some(file) => choose_own(id, &file, folder).map_err(|error| error.to_string()),
        None => Err("there is none on this computer".to_owned()),
    };
    if let Err(error) = &chosen {
        say(json!({ "id": id, "error": error }));
    }
    chosen.is_ok()
}

fn remove(folder: &Path) -> bool {
    let left = remove_all(folder);
    for (id, error) in &left {
        say(json!({ "id": id, "error": error.to_string() }));
    }
    left.is_empty()
}
