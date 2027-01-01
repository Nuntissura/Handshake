//! PROT-071 to PROT-074.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use handshake_account_checks::{act, backend, logged_in, ok, one_hour, runtime, session, time, Server, CHANNEL, KEY};
use handshake_app_state_session::{Action, SignInLifetime};
use handshake_backend_connection::{shared_client, AuthenticatedRequest, Authorize};
use serde_json::json;

/// PROT-071: the sign-in key goes only to the backend that issued it.
#[test]
fn the_key_goes_to_no_other_address() {
    let runtime = runtime();
    let stranger = Server::start(|_| ok(json!({})));
    let target = stranger.address.clone();
    let own = backend(
        || one_hour("ann"),
        move |_| {
            format!("HTTP/1.1 307 Temporary Redirect\r\nlocation: {target}/taken\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
        },
    );
    let (_sign_in, context) = logged_in(&runtime, &own.address);

    let direct = shared_client().get(format!("{}/direct", stranger.address));
    assert!(context.authorize(direct).is_err(), "another address must be refused");

    let moved = shared_client().get(format!("{}/moved", own.address));
    let request = AuthenticatedRequest::new(shared_client(), Some(context), moved);
    let response = runtime.block_on(request.send()).unwrap();
    assert_eq!(response.status().as_u16(), 307, "a redirect must come back as it is");

    let with_key = |requests: Vec<String>| requests.iter().filter(|request| request.contains(KEY)).count();
    assert_eq!(with_key(own.received()), 1, "the own backend must get the key");
    assert!(stranger.received().is_empty(), "the other address received something");
}

/// PROT-072: when the sign-in time is over, the app locks by itself, and it cannot lengthen that time.
#[test]
fn an_expired_sign_in_locks() {
    let runtime = runtime();
    let own = backend(
        || {
            let now = Utc::now();
            session("ann", now, 60, now + chrono::Duration::milliseconds(1500))
        },
        |_| ok(json!({})),
    );
    let (mut sign_in, context) = logged_in(&runtime, &own.address);
    assert!(context.is_active());
    let wake = sign_in.wake_after().expect("the host must know when to look again");
    assert!(wake <= Duration::from_millis(1500));

    std::thread::sleep(wake + Duration::from_millis(50));
    sign_in.update(true);
    assert!(sign_in.context().is_none(), "the sign-in must be gone");
    assert!(sign_in.error().is_some(), "the person must see why");
    let late = shared_client().get(format!("{}/late", own.address));
    assert!(context.authorize(late).is_err(), "a kept identity must be useless");
}

/// PROT-072: an answer that gives more time than was asked for, or that does not arrive, adds nothing.
#[test]
fn the_app_cannot_stretch_the_time() {
    let runtime = runtime();
    let issued = Utc::now();
    for lost in [false, true] {
        let own = backend(
            move || session("ann", issued, 60, issued + chrono::Duration::minutes(60)),
            move |_| {
                if lost {
                    return "HTTP/1.1 500 Internal Server Error\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".into();
                }
                ok(json!({
                    "schema_version": "hsk.session_lifetime@1",
                    "account_id": "account-ann",
                    "principal_id": "principal-ann",
                    "session_id": "session-ann",
                    "access_space_id": "space-ann",
                    "lifetime": {"mode": "fixed", "minutes": 120},
                    "issued_at": time(issued),
                    "expires_at": time(issued + chrono::Duration::minutes(600)),
                    "ended": false,
                }))
            },
        );
        let (mut sign_in, _) = logged_in(&runtime, &own.address);
        let job = sign_in.begin_lifetime(SignInLifetime::Minutes(120), &own.address).unwrap();
        runtime.block_on(handshake_backend_account::run(job));
        sign_in.update(true);
        assert!(own.received().iter().any(|request| request.starts_with("PUT ")), "the change was never asked for");
        assert!(sign_in.error().is_some(), "the change must not look saved");
        assert!(sign_in.wake_after().unwrap() <= Duration::from_secs(60 * 60), "the time became longer");
    }
}

/// PROT-073: work of one account ends with its sign-in and is not carried on by the next one.
#[test]
fn work_ends_with_its_account() {
    let runtime = runtime();
    let released = Arc::new(AtomicBool::new(false));
    let gate = released.clone();
    let people = Arc::new(AtomicBool::new(false));
    let second = people.clone();
    let own = backend(
        move || one_hour(if second.load(Ordering::SeqCst) { "bob" } else { "ann" }),
        move |request| {
            while request.starts_with("GET /slow ") && !gate.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(5));
            }
            ok(json!({"text": "of ann"}))
        },
    );
    let (mut sign_in, ann) = logged_in(&runtime, &own.address);
    let slow = shared_client().get(format!("{}/slow", own.address));
    let running = runtime.spawn(AuthenticatedRequest::new(shared_client(), Some(ann.clone()), slow).json());
    own.wait_for("GET /slow ");

    act(&mut sign_in, &runtime, &own.address, Action::LogOut);
    people.store(true, Ordering::SeqCst);
    sign_in.password = "a long password".to_owned();
    act(&mut sign_in, &runtime, &own.address, Action::LogIn);
    assert_eq!(sign_in.context().unwrap().account_id, "account-bob");
    released.store(true, Ordering::SeqCst);
    assert!(runtime.block_on(running).unwrap().is_err(), "the answer for ann must be thrown away");

    let next = shared_client().get(format!("{}/next", own.address));
    let next = AuthenticatedRequest::new(shared_client(), Some(ann), next);
    assert!(runtime.block_on(next.send()).is_err());
    assert!(!own.received().iter().any(|request| request.contains("/next ")), "ann's next step was still sent");
}

/// PROT-074: each change of account tells the host to start empty, and a late answer for the earlier account does not
/// touch the new one.
#[test]
fn nothing_of_the_earlier_account_arrives_late() {
    let runtime = runtime();
    let second = Arc::new(AtomicBool::new(false));
    let bob = second.clone();
    let own = backend(
        move || one_hour(if bob.load(Ordering::SeqCst) { "bob" } else { "ann" }),
        |_| "HTTP/1.1 401 Unauthorized\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".into(),
    );
    let (mut sign_in, _) = logged_in(&runtime, &own.address);
    assert!(sign_in.take_reset_requested());

    // The check of ann's session is on its way when she logs out.
    let late = sign_in.begin(Action::CheckSession, &own.address, CHANNEL.to_owned()).unwrap();
    act(&mut sign_in, &runtime, &own.address, Action::LogOut);
    assert!(sign_in.take_reset_requested());
    assert!(sign_in.context().is_none());

    second.store(true, Ordering::SeqCst);
    sign_in.password = "a long password".to_owned();
    act(&mut sign_in, &runtime, &own.address, Action::LogIn);
    assert!(sign_in.take_reset_requested());
    assert!(sign_in.password.is_empty());

    runtime.block_on(handshake_backend_account::run(late));
    sign_in.update(true);
    let current = sign_in.context().expect("bob stays signed in");
    assert!(current.is_active());
    assert_eq!(current.account_id, "account-bob");
    assert_eq!(sign_in.error(), None);
}
