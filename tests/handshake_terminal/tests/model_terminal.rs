//! Watching the terminal of a model, taking it over and giving it back: only with the right, and only when recorded.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use handshake_account_checks::{backend, logged_in, ok, one_hour, runtime, Server};
use handshake_terminal_handover::{Handover, Hands, Holder, Phase, Refusal, Request, Rights};
use handshake_terminal_screen::Options;
use handshake_terminal_session::{Backend, ModelTerminal, ModelTerminalInfo};
use serde_json::{json, Value};

const ALL: Rights = Rights { watch: true, take_over: true };

fn hands(holder: Holder, turn: u64) -> Hands {
    Hands { holder, turn, record: Some(format!("record-{turn}")) }
}

#[test]
fn without_the_right_nobody_watches_or_takes_over() {
    let none = Rights::default();
    assert_eq!(Handover::watch(none, hands(Holder::Model, 1)).unwrap_err(), Refusal::NoRightToWatch);
    let mut watcher = Handover::watch(Rights { watch: true, take_over: false }, hands(Holder::Model, 1)).unwrap();
    assert_eq!(watcher.take_over(), Err(Refusal::NoRightToTakeOver));
    assert_eq!(watcher.may_type(), None);
    // Also not when the backend says so by mistake.
    assert_eq!(watcher.observe(hands(Holder::You, 2)), Some(Request::GiveBack { turn: 2 }));
    assert_eq!(watcher.may_type(), None);
}

#[test]
fn an_unrecorded_takeover_is_given_back() {
    let mut handover = Handover::watch(ALL, hands(Holder::Model, 1)).unwrap();
    assert_eq!(handover.take_over(), Ok(Request::TakeOver { turn: 1 }));
    assert_eq!(handover.may_type(), None);
    let unrecorded = Hands { holder: Holder::You, turn: 2, record: None };
    assert_eq!(handover.answered(unrecorded), Some(Request::GiveBack { turn: 2 }));
    assert_eq!(handover.may_type(), None);
}

#[test]
fn a_withdrawn_right_ends_the_turn() {
    let mut handover = Handover::watch(ALL, hands(Holder::Model, 1)).unwrap();
    handover.take_over().unwrap();
    assert_eq!(handover.answered(hands(Holder::You, 2)), None);
    assert_eq!(handover.may_type(), Some(2));
    let watch_only = Rights { watch: true, take_over: false };
    assert_eq!(handover.set_rights(watch_only), Some(Request::GiveBack { turn: 2 }));
    assert_eq!(handover.may_type(), None);
    assert_eq!(handover.answered(hands(Holder::Model, 3)), None);
    assert_eq!(handover.phase(), Phase::Watching);
}

/// A backend with one terminal of a model. It counts turns as the real one has to.
fn model_backend() -> Server {
    let held = Arc::new(Mutex::new((false, 1u64)));
    backend(
        || one_hour("a"),
        move |request| {
            let mut held = held.lock().unwrap();
            if request.contains("/take-over ") {
                *held = (true, held.1 + 1);
            } else if request.contains("/give-back ") {
                *held = (false, held.1 + 1);
            }
            let state: Value = json!({
                "holder": if held.0 { "you" } else { "model" }, "turn": held.1, "record": format!("record-{}", held.1),
            });
            drop(held);
            if request.contains("/output?") {
                std::thread::sleep(Duration::from_millis(50));
            }
            ok(json!({
                "data": "", "next": 0, "skipped": false, "exit_code": null, "busy": false, "rows": 24, "cols": 80,
                "hands": state, "rights": {"watch": true, "take_over": true},
            }))
        },
    )
}

fn wait_for(terminal: &ModelTerminal, phase: Phase) {
    for _ in 0..500 {
        if terminal.phase() == phase {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("the terminal never became {phase:?}");
}

#[test]
fn typing_reaches_the_backend_only_in_an_own_turn_and_closing_gives_back() {
    let (runtime, server) = (runtime(), model_backend());
    let (_sign_in, account) = logged_in(&runtime, &server.address);
    let info = ModelTerminalInfo {
        terminal_id: "one".to_owned(),
        title: "build".to_owned(),
        model: "model".to_owned(),
        rows: 24,
        cols: 80,
        rights: ALL,
        hands: hands(Holder::Model, 1),
        exit_code: None,
    };
    let screen = Options { rows: 24, columns: 80, scrollback: 100, appearance: Default::default() };
    let reach = Backend::new(server.address.clone(), account);
    let terminal =
        ModelTerminal::watch(runtime.handle(), reach, "space", &info, screen, Arc::new(|| {})).expect("may watch");
    assert!(!terminal.send("before"));
    terminal.take_over().unwrap();
    wait_for(&terminal, Phase::Holding);
    assert!(terminal.send("during"));
    server.wait_for("during");
    terminal.give_back();
    assert!(!terminal.send("after"));
    wait_for(&terminal, Phase::Watching);
    terminal.take_over().unwrap();
    wait_for(&terminal, Phase::Holding);
    runtime.block_on(terminal.close()).unwrap();

    let received = server.received();
    let count = |part: &str| received.iter().filter(|request| request.contains(part)).count();
    assert_eq!((count("/take-over "), count("/give-back "), count("/input ")), (2, 2, 1));
    let input = received.iter().find(|request| request.contains("/input ")).unwrap();
    assert!(input.contains("\"turn\":2") && input.contains("during"));
}
