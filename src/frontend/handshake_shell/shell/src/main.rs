//! The product binary of the kernel-owned shell (WP-KERNEL-012 MT-214 S5, AC214-10, AC214-11).
//!
//! It opens the GPU device only under `device.gpu.shell` and the kernel issuer's binding, through
//! [`handshake_shell::run_product`]. Without the published capability registry beside it, it prints
//! one typed refusal line with the reason and what a person can do, and exits with [`ExitKind::NoDeviceAuthority`]: no device, window, ring or thread was made. Its root is an Operator window that takes the focus once at the Operator's launch and whose close ends the
//! process (WP012-SHELL-ROOT-WINDOW-20261127).
//!
//! Options (read only after the gate passed, so a refused start parses nothing): `--diag-ring <path>` is the version 2
//! diagnostics ring's file (without it the launcher's default path for the session is used). A `--diag-ring` with no path
//! after it, or another flag in its place, is a usage error (exit 2) before the Palmistry session starts.
//!
//! After the gate the binary prints its receipt, starts the Palmistry session (`handshake_shell::palmistry::start`: lease,
//! ring, signed launch, handshake marker), prints one `HSK_SHELL_PALMISTRY` state line, and runs the program with the
//! ring and the watcher. A refused start runs none of this. The watcher is watched from the first heartbeat on, so the
//! device open and the window creation before the loop starts are not watched; an ending that never reaches the
//! acknowledgement (no device, exit 4, a refused window, exit 5, a failed loop, a refused heartbeat, an unsettled close, a
//! panic) leaves the watcher untold, and it records the end as unexpected.

// A window of its own is enough: no console beside it. What it prints still goes to a file or pipe that it was given.
#![cfg_attr(windows, windows_subsystem = "windows")]

use std::process::ExitCode;

use handshake_shell::ExitKind;

#[cfg(windows)]
mod following;
#[cfg(windows)]
mod keeper;
#[cfg(windows)]
mod mounted;
#[cfg(windows)]
mod told;

fn main() -> ExitCode {
    run()
}

#[cfg(not(windows))]
fn run() -> ExitCode {
    eprintln!(
        "HSK_SHELL_END kind={} code={}",
        ExitKind::Unsupported.name(),
        ExitKind::Unsupported.code()
    );
    ExitCode::from(ExitKind::Unsupported.code())
}

#[cfg(windows)]
fn run() -> ExitCode {
    use handshake_shell::palmistry::{self, Started};
    use handshake_shell::{run_product, run_program, ProgramConfig};

    // Kept until the end: it handles the crashes of this process.
    let _crashes = handshake_shell_crash_dumps::attach();
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let outcome = run_product(|authority| -> Result<_, &'static str> {
        println!("{}", authority.receipt());
        // A window that is open already gets the files that this start was given.
        if handshake_code_arrivals::hand_over(&arguments) {
            return Ok(None);
        }
        // A `--diag-ring` without a path is a usage error before anything starts, never the next flag taken as a path.
        let ring_path = palmistry::diag_ring_argument(&arguments)?;
        // First: it gives this process the name of the computer that the backend gets too, before there are other threads.
        let backend = match handshake_shell_backend::Backend::open() {
            Ok(backend) => std::rc::Rc::new(backend),
            Err(message) => {
                told::cannot_start(&message);
                return Err("the window cannot start");
            }
        };
        let app = handshake_shell_app::App::start(backend.address().to_owned())
            .map_err(|_| "Windows gave no thread for the state of the app; close other programs and start again")?;
        let app = std::rc::Rc::new(app);
        mounted::connect(&backend, &app);
        let files = handshake_text_part::open_files()
            .map_err(|_| "Windows gave no thread for the open files; close other programs and start again")?;
        let terminals = handshake_terminal_part::Door::default();
        let owner = following::SharedOwner::default();
        let waker = following::Waker::default();
        let wake = waker.wake();
        let arrivals = handshake_code_arrivals::Arrivals::listen(&arguments, move || wake());
        let arrived = arrivals.take();
        let mounted = mounted::parts(&backend, &app, &files, &terminals, &owner, &waker).map_err(|problem| {
            eprintln!("{problem}");
            "the window cannot start"
        })?;
        // The Palmistry session: the lease, the version 2 ring, the signed launch and its handshake marker. A refusal at any
        // step is a degrade (no watcher), never a failed start.
        let note_links = mounted.note_links;
        let started = palmistry::start(ring_path);
        println!("{}", started.state_line());
        let Started {
            ring,
            watcher,
            watch,
            lease,
            ..
        } = started;
        let outcome = run_program(
            ProgramConfig {
                parts: mounted.parts,
                shortcuts: std::rc::Rc::clone(&mounted.pages.shortcuts),
                menus: mounted.menus,
                title: "Handshake".to_owned(),
                keeper: Box::new(following::Following {
                    keeper: mounted::at_start(&mounted.pages, &mounted.messages, Box::new(keeper::Keeper::new(std::rc::Rc::clone(&app))), !arrived.is_empty()),
                    backend: std::rc::Rc::clone(&backend),
                    app,
                    files,
                    terminals,
                    owner,
                    left: false,
                    arrivals,
                    arrived,
                    layout: None,
                    text_in_front: false,
                    project: None,
                    folders: Vec::new(),
                    waker,
                    watch,
                    watching: std::rc::Rc::clone(&mounted.pages.watching),
                    settings: mounted.pages.settings,
                    revision: None,
                    messages: mounted.messages,
                    languages: mounted.languages,
                    typing: mounted.typing,
                    notes_in_tree: handshake_notes_in_tree::NotesInTree::new(
                        mounted.file_views.signs.clone(),
                        handshake_note_part::FOLDER,
                    )
                    .with_media(Box::new(move || note_links.media())),
                    file_views: mounted.file_views,
                }),
                backend: Some(backend),
                ..ProgramConfig::operator_root(ring)
            },
            authority,
            Box::new(watcher),
        );
        // The lease is held until the program has returned.
        drop(lease);
        Ok(Some(outcome))
    });
    match outcome {
        Err(refusal) => {
            told::cannot_start(&refusal.line());
            ExitCode::from(ExitKind::NoDeviceAuthority.code())
        }
        Ok(Err(message)) => {
            eprintln!("usage: {message}");
            ExitCode::from(ExitKind::Usage.code())
        }
        Ok(Ok(None)) => ExitCode::SUCCESS,
        Ok(Ok(Some(outcome))) => {
            if let Some(state) = &outcome.unavailable {
                println!("{}", state.line());
                told::cannot_start(&state.text());
            }
            println!("{}", outcome.line());
            ExitCode::from(outcome.kind.code())
        }
    }
}
