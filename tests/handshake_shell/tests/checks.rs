//! The protections and acceptance criteria of MT-214, in one build. Each check names the protections it is for.
//!
//! What needs the shell program starts `shell_host` on a hidden desktop: it never shows on the Operator's screen and
//! never takes the focus, the mouse or the keyboard.

#[path = "checks/host.rs"]
mod host;
#[path = "checks/models.rs"]
mod models;
#[path = "checks/typing.rs"]
mod typing;
#[path = "checks/watcher.rs"]
mod watcher;

use host::{Host, SECRET};

/// AC214-2, 3, 4, 7, 8, 11; PROT-041, 042, 043, 044, 082: one start of the shell shows them all.
#[test]
fn the_shell_runs_reads_idles_freezes_and_closes() {
    let run = Host::start("full", &[]).finish(120);
    println!("{}", run.output);
    let mut wrong = run.problems(0);
    for (place, bytes) in run.everything_written() {
        if host::holds(&bytes, SECRET) {
            wrong.push(format!("what was typed is in {place}"));
        }
    }
    wrong.extend(watcher::freeze_record_is_kept(&run));
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// AC214-2, 5, 6; PROT-054, 055, 056, 060 (in a real loop), 061, 082.
#[test]
fn only_the_person_moves_their_window_their_clipboard_and_their_text() {
    let run = Host::start("rules", &[]).finish(60);
    let wrong = run.problems(0);
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// MT-222's permission in the real program: without it no device opens; once it ends, no new window gets a claim and no
/// lost device is replaced, and the window that has one goes on and settles. Every clean run checks that it is let go
/// when the shutdown begins.
#[test]
fn a_revoked_permission_stops_new_graphics_work() {
    let (refused, revoked) = (Host::start("refused", &[]), Host::start("revoked", &[]));
    let mut wrong = refused.finish(60).problems(7);
    wrong.extend(revoked.finish(60).problems(4));
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// AC214-9; PROT-047: one lost device is replaced in every window. Devices that are all lost end the program, bounded.
#[test]
fn lost_and_missing_devices_recover_or_end_readably() {
    let once = Host::start("lose", &[("HSK_LOSE_AT", "20"), ("HSK_LOSSES", "1"), ("HSK_SLOW_DEVICE", "1500")]).finish(330);
    let mut wrong = once.problems(0);
    // Two windows are moved. The third one was opened meanwhile and waited. What was typed meanwhile arrived afterwards.
    let facts = [
        "device_losses: 1,", "device_rebinds: 1,", "windows_rebound: 2,", "windows_unrecovered: 0,", "claims_settled: 3,",
        "plan_refused: 0,", "plan_done: true,", "settled: true",
        "SAYS Handshake, graphics are restarting | Handshake, graphics are restarting", "SAYS hsk check root | hsk check root",
    ];
    for fact in facts {
        if !once.output.contains(fact) {
            wrong.push(format!("one loss: no {fact} in {}", once.output));
        }
    }
    for none in ["inputs_kept: 0,", "inputs_typed: 0,"] {
        if once.output.contains(none) {
            wrong.push(format!("one loss: {none}"));
        }
    }
    // The program opens its first device on the window's thread, before there is a window.
    let step = |line: &str| line.split("thread=").nth(1).and_then(|rest| rest.split(' ').next()).map(str::to_owned);
    let window = once.output.lines().find(|line| line.contains("vkCreateInstance")).and_then(step);
    let elsewhere = |line: Option<&str>| window.is_some() && line.and_then(step).is_some_and(|thread| Some(thread) != window);
    // The calls that can take long are not the window thread's, so the window answers meanwhile.
    let recovery = once.output.split("vkCreateInstance").nth(2);
    for call in ["vkCreateDevice", "vkCreateSwapchainKHR"] {
        let first = recovery.and_then(|after| after.lines().find(|line| line.contains(call)));
        if !elsewhere(first) {
            wrong.push(format!("recovery: {call} on the window's thread, or not at all: {first:?}"));
        }
    }
    // The first swapchain of the program as well.
    let first = once.output.lines().find(|line| line.contains("vkCreateSwapchainKHR"));
    if !elsewhere(first) {
        wrong.push(format!("start: the first swapchain on the window's thread, or not at all: {first:?}"));
    }
    let always = Host::start("lose", &[("HSK_LOSE_AT", "1"), ("HSK_LOSSES", "1000")]).finish(330);
    wrong.extend(always.problems(4));
    let nowhere = always.dir.join("no-driver.json").display().to_string();
    let missing = Host::start("lose", &[("VK_DRIVER_FILES", &nowhere), ("VK_ICD_FILENAMES", &nowhere)]).finish(330);
    wrong.extend(missing.problems(4).into_iter().filter(|problem| !problem.contains("timed out: a window")));
    for (run, reason) in [(&always, "device.repeated_loss"), (&missing, "HSK_SHELL_UNAVAILABLE")] {
        if !run.output.contains(reason) || !run.output.contains("fallback_renderer=none") {
            wrong.push(format!("no readable state with {reason}: {}", run.output));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}
