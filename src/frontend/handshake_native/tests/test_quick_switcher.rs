//! WP-KERNEL-011 MT-017 — Quick Switcher overlay, end-to-end through the REAL `HandshakeApp`.
//!
//! These tests drive the actual shell (not only the `quick_switcher` module unit tests) to prove the
//! MT-017 behavior with real kittest input — the same out-of-process path a swarm agent uses:
//!
//! - opening via the flag (the GO-menu / Ctrl+P seam) renders a centred always-on-top overlay with a
//!   Dialog root, a SearchBox/TextInput, and a ListBox in the live AccessKit tree;
//! - the search input receives focus automatically on open;
//! - typing a query fires a Loom-graph search and the returned hits render as ListBoxOption rows with
//!   the source-kind chip + title;
//! - Enter on the selection OPENS the hit's typed target (a tab on the active pane) and closes the
//!   switcher;
//! - Escape closes the switcher without navigating.
//!
//! ## Stub transport, no live backend
//!
//! The switcher's backend I/O goes through a [`LoomGraphSearchTransport`] seam. These tests inject an
//! in-memory `StubTransport` (canned hits + recents) and a real multi-thread tokio runtime handle so
//! the spawned async tasks actually run and deliver — proving the full open→search→render→open path
//! with NO live SurrealDB/handshake_core. The genuine SurrealDB path is exercised by the
//! `#[cfg(feature = "integration_tests")]` live test below when the operator provides the backend.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use egui_kittest::kittest::{NodeT, Queryable};
#[path = "native_gui_support/canonical_argus_driver.rs"]
mod canonical_argus_driver;
#[path = "native_gui_support/screenshot_harness.rs"]
mod screenshot_harness;
use handshake_native::app::{HandshakeApp, HealthDisplayState};
use handshake_native::backend_client::HealthInfo;
use handshake_native::pane_registry::PaneType;
use handshake_native::quick_switcher::{
    dispatch_target, resolve_open_target, LoomGraphSearchHit, LoomGraphSearchTransport,
    NavDispatchOutcome, NavEditorKind, QuickSwitcherTarget, SearchTransportError, ShellNavigator,
    SWITCHER_DIALOG_AUTHOR_ID, SWITCHER_LIST_AUTHOR_ID, SWITCHER_SEARCH_AUTHOR_ID,
};
use screenshot_harness::ScreenshotHarness as Harness;
use serde_json::{json, Value};

/// The crate-relative path to the EXTERNAL artifacts root (CX-212E), disk-agnostic. EVERY screenshot
/// this MT writes goes ONLY here (`Handshake_Artifacts/handshake-test/wp-kernel-012-mt-030/`), NEVER
/// repo-local (the CX-212E / CX-212E screenshot rule overrides any repo-local path a contract names).
fn external_artifact_dir(subdir: &str) -> PathBuf {
    Path::new("../../../../Handshake_Artifacts/handshake-test").join(subdir)
}

/// Assert NO repo-local artifact directory exists under the crate (CX-212E hygiene). Checks BOTH
/// `test_output/` and `tests/screenshots/`. Called by every screenshot test in this file.
fn assert_no_local_artifact_dir() {
    for local in [Path::new("test_output"), Path::new("tests/screenshots")] {
        assert!(
            !local.exists(),
            "CX-212E: no repo-local artifact dir may exist — artifacts go to the external \
             Handshake_Artifacts/handshake-test root only (found {})",
            local.display()
        );
    }
}

/// Serialize the `.wgpu()` screenshot test (the documented Windows-wgpu concurrent-device hazard).
static WGPU_SERIAL_GUARD: std::sync::Mutex<()> = std::sync::Mutex::new(());
fn wgpu_guard() -> std::sync::MutexGuard<'static, ()> {
    WGPU_SERIAL_GUARD.lock().unwrap_or_else(|p| p.into_inner())
}

fn ok_app() -> HandshakeApp {
    HandshakeApp::with_health(HealthDisplayState::Ok(HealthInfo {
        status: "ok".to_string(),
        db_status: "ok".to_string(),
        migration_version: Some(1),
    }))
}

/// The switcher's search box, disambiguated from the always-visible MT-022 bottom search rail input
/// and any other mounted text fields by the switcher's stable author_id.
fn switcher_search<'h>(harness: &'h Harness<'_, HandshakeApp>) -> egui_kittest::Node<'h> {
    harness
        .query_all_by_role(egui::accesskit::Role::TextInput)
        .find(|n| n.accesskit_node().author_id() == Some(SWITCHER_SEARCH_AUTHOR_ID))
        .expect("the switcher search TextInput")
}

/// A canned, in-memory transport: returns the same hits for any query, a fixed recents list, and
/// echoes the picked hit's key from `record_recent`. No network, deterministic.
struct StubTransport {
    hits: Vec<LoomGraphSearchHit>,
    recents: Vec<String>,
}

impl LoomGraphSearchTransport for StubTransport {
    fn search(
        &self,
        _ws: &str,
        _q: &str,
    ) -> Result<(Vec<LoomGraphSearchHit>, u64), SearchTransportError> {
        Ok((self.hits.clone(), 0))
    }
    fn list_recents(&self, _ws: &str) -> Result<Vec<String>, SearchTransportError> {
        Ok(self.recents.clone())
    }
    fn record_recent(
        &self,
        _ws: &str,
        hit: &LoomGraphSearchHit,
    ) -> Result<String, SearchTransportError> {
        Ok(format!("{}:{}", hit.source_kind, hit.ref_id))
    }
}

fn make_hit(source_kind: &str, ref_id: &str, title: &str, metadata: Value) -> LoomGraphSearchHit {
    LoomGraphSearchHit {
        result_kind: "knowledge_entity".to_owned(),
        source_kind: source_kind.to_owned(),
        ref_id: ref_id.to_owned(),
        title: title.to_owned(),
        excerpt: String::new(),
        block: Value::Null,
        score: 1.0,
        metadata,
    }
}

/// Build a kittest harness whose shell is wired with a stub transport + a real multi-thread runtime so
/// the switcher's async search/recents tasks actually run. The runtime is leaked (test-lifetime) so its
/// handle stays valid for the whole harness.
fn shell_harness_with_stub(stub: StubTransport) -> Harness<'static, HandshakeApp> {
    let rt = Box::leak(Box::new(
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("runtime"),
    ));
    let handle = rt.handle().clone();
    let transport: Arc<dyn LoomGraphSearchTransport> = Arc::new(stub);
    Harness::builder().build_state(move |ctx, a: &mut HandshakeApp| a.ui(ctx), {
        let mut app = ok_app();
        app.set_runtime_handle(handle.clone());
        app.set_quick_switcher_transport(transport.clone());
        app
    })
}

/// A backend for the switcher's three requests. Like the real one it refuses every request without the
/// headers of the account session. Returns its base URL and the start lines of the answered requests.
fn start_switcher_server(hit: Value) -> (String, Arc<Mutex<Vec<String>>>) {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind the test backend");
    let base_url = format!("http://{}", listener.local_addr().expect("address"));
    let answered = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&answered);
    std::thread::spawn(move || {
        let session = format!("x-hsk-session-token: {}", "a".repeat(64));
        let channel = format!("x-hsk-channel-binding-token: {}", "b".repeat(64));
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut request = Vec::new();
            let mut chunk = [0u8; 4096];
            let head = loop {
                match stream.read(&mut chunk) {
                    Ok(0) | Err(_) => break None,
                    Ok(read) => request.extend_from_slice(&chunk[..read]),
                }
                let text = String::from_utf8_lossy(&request).into_owned();
                let Some((head, body)) = text.split_once("\r\n\r\n") else { continue };
                let head = head.to_ascii_lowercase();
                let length = head
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length: ")?.parse::<usize>().ok())
                    .unwrap_or(0);
                if body.len() >= length {
                    break Some(head);
                }
            };
            let Some(head) = head else { continue };
            let start_line = head.lines().next().unwrap_or_default().to_owned();
            let key = format!(
                "{}:{}",
                hit["source_kind"].as_str().expect("source_kind"),
                hit["ref_id"].as_str().expect("ref_id")
            );
            let (status, body) = if !head.contains(&session) || !head.contains(&channel) {
                ("403 Forbidden", json!({"error": "account_session_required"}))
            } else if start_line.contains("/loom/graph-search?") {
                ("200 OK", json!([hit]))
            } else if start_line.starts_with("post ") && start_line.contains("/quick-switcher/recents") {
                ("200 OK", json!({"hit_key": key}))
            } else if start_line.contains("/quick-switcher/recents") {
                ("200 OK", json!([{"hit_key": "micro_task:MT-1"}]))
            } else {
                ("404 Not Found", json!({}))
            };
            if status == "200 OK" {
                log.lock().unwrap().push(start_line);
            }
            let body = body.to_string();
            let _ = write!(
                stream,
                "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    (base_url, answered)
}

/// The account that the test backend accepts.
fn test_account(base_url: &str) -> Arc<handshake_native::local_account::AuthenticatedContext> {
    let context: handshake_native::local_account::AuthenticatedContext = serde_json::from_value(json!({
        "account_id": "switcher-account",
        "principal_id": "switcher-principal",
        "session_id": "switcher-session",
        "access_space_id": "switcher-space",
        "session_token": "a".repeat(64),
    }))
    .expect("test account");
    Arc::new(context.bind(base_url, "b".repeat(64)).expect("the account belongs to this backend"))
}

/// Step single frames in a loop (with short sleeps to cross the 150ms debounce and let spawned tasks
/// deliver) until `pred` holds or a timeout elapses. Uses `step` (one frame) NOT `run` because the open
/// switcher requests a continuous repaint while loading/debouncing, which would make `run` (loop-until-
/// idle) exceed its step cap. Returns whether `pred` held.
fn step_until(
    harness: &mut Harness<'_, HandshakeApp>,
    pred: impl Fn(&HandshakeApp) -> bool,
) -> bool {
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        harness.step();
        if pred(harness.state()) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    harness.step();
    pred(harness.state())
}

/// Collect every live AccessKit node carrying an author_id: (author_id, role, label).
fn live_author_nodes(harness: &Harness<'_, HandshakeApp>) -> Vec<(String, String, Option<String>)> {
    let mut found = Vec::new();
    for node in harness.root().children_recursive() {
        let ak = node.accesskit_node();
        if let Some(author_id) = ak.author_id() {
            found.push((author_id.to_owned(), format!("{:?}", ak.role()), ak.label()));
        }
    }
    found
}

// ── Opening renders the Dialog/SearchBox/ListBox; empty query shows no rows ───────────────────────────

#[test]
fn opening_switcher_renders_dialog_searchbox_listbox() {
    let mut harness = shell_harness_with_stub(StubTransport {
        hits: vec![],
        recents: vec![],
    });
    harness.run();
    let before = live_author_nodes(&harness);
    assert!(
        !before
            .iter()
            .any(|(a, _, _)| a == SWITCHER_DIALOG_AUTHOR_ID),
        "switcher dialog absent while closed: {before:?}"
    );

    harness.state_mut().open_quick_switcher();
    harness.run();
    harness.run();

    let nodes = live_author_nodes(&harness);
    let dialog = nodes
        .iter()
        .find(|(a, _, _)| a == SWITCHER_DIALOG_AUTHOR_ID)
        .unwrap_or_else(|| panic!("switcher dialog missing: {nodes:?}"));
    assert_eq!(dialog.1, "Dialog", "switcher root role is Dialog");

    let search = nodes
        .iter()
        .find(|(a, _, _)| a == SWITCHER_SEARCH_AUTHOR_ID)
        .unwrap_or_else(|| panic!("switcher search box missing: {nodes:?}"));
    assert_eq!(search.1, "TextInput", "switcher search role is TextInput");

    let list = nodes
        .iter()
        .find(|(a, _, _)| a == SWITCHER_LIST_AUTHOR_ID)
        .unwrap_or_else(|| panic!("switcher list missing: {nodes:?}"));
    assert_eq!(list.1, "ListBox", "switcher list role is ListBox");

    // Empty query => no result rows.
    assert!(
        !nodes
            .iter()
            .any(|(a, _, _)| a.starts_with("quick-switcher.option.")),
        "no result rows for an empty query: {nodes:?}"
    );
}

// ── The search input is focused automatically on open ────────────────────────────────────────────────

#[test]
fn search_input_is_focused_on_open() {
    let mut harness = shell_harness_with_stub(StubTransport {
        hits: vec![],
        recents: vec![],
    });
    harness.run();
    harness.state_mut().open_quick_switcher();
    harness.run();
    harness.run();

    let search = switcher_search(&harness);
    assert!(
        search.is_focused(),
        "the search input has keyboard focus on open"
    );
}

// ── Typing a query fires the graph-search; the returned hits render as ListBoxOption rows ─────────────

#[test]
fn typing_fires_graph_search_and_renders_hits() {
    let stub = StubTransport {
        hits: vec![
            make_hit(
                "document",
                "KRD-101",
                "Design Doc",
                json!({ "rich_document_id": "KRD-101" }),
            ),
            make_hit(
                "work_packet",
                "WP-9",
                "Work Packet Nine",
                json!({ "work_packet_id": "WP-9" }),
            ),
        ],
        recents: vec![],
    };
    let mut harness = shell_harness_with_stub(stub);
    harness.run();
    harness.state_mut().open_quick_switcher();
    harness.run();
    harness.run();

    // Type into the focused search box (the genuine keyboard path).
    switcher_search(&harness).type_text("design");

    // Pump single frames + wall-clock past the 150ms debounce until the search delivers and rows render.
    let rendered = step_until(&mut harness, |app| {
        !app.quick_switcher_search_results().is_empty()
    });
    assert!(rendered, "graph-search delivered hits within the timeout");
    harness.step();
    harness.step();

    let nodes = live_author_nodes(&harness);
    let rows: Vec<(&str, Option<&str>)> = nodes
        .iter()
        .filter(|(a, _, _)| a.starts_with("quick-switcher.option."))
        .map(|(a, _, label)| (a.as_str(), label.as_deref()))
        .collect();

    assert!(
        rows.iter()
            .any(|(a, label)| *a == "quick-switcher.option.document.krd-101"
                && *label == Some("Design Doc")),
        "Design Doc document row rendered: {rows:?}"
    );
    assert!(
        rows.iter()
            .any(|(a, _)| *a == "quick-switcher.option.work_packet.wp-9"),
        "WP-9 work-packet row rendered: {rows:?}"
    );
}

#[test]
fn mt070_mounted_quick_switcher_localhost_argus_navigates_with_fresh_post_state() {
    use canonical_argus_driver::{json_has_author_id, CanonicalArgusDriver};

    let mut harness = shell_harness_with_stub(StubTransport {
        hits: vec![make_hit(
            "document",
            "KRD-ARGUS",
            "Argus Design Doc",
            json!({ "rich_document_id": "KRD-ARGUS" }),
        )],
        recents: vec![],
    });
    harness.run();
    harness
        .state_mut()
        .set_active_project_id_for_test("workspace-argus");
    let matrix_scenario = std::env::var("HANDSHAKE_ARGUS_MATRIX_SCENARIO_ID").ok();
    if matrix_scenario.as_deref() == Some("wiki_projection_host") {
        let ctx = harness.ctx.clone();
        assert!(harness
            .state_mut()
            .dispatch_palette_action_for_test_with_ctx(
                &ctx,
                handshake_native::command_registry::CMD_VIEW_WIKI_PROJECTION,
            ));
        assert!(
            harness
                .state()
                .quick_switcher_nav_status()
                .is_some_and(|status| status.contains("No active wiki projection")),
            "the unbound wiki route opens truthful discovery instead of a fake projection"
        );
    } else {
        harness.state_mut().open_quick_switcher();
    }
    harness.run_steps(2);
    switcher_search(&harness).type_text("argus");
    assert!(step_until(&mut harness, |app| !app
        .quick_switcher_search_results()
        .is_empty()));
    harness.run_steps(2);

    let target = "quick-switcher.option.document.krd-argus";
    if matrix_scenario.is_some() {
        let _ = harness.render_proof_frame(
            "MT-108 Quick Switcher matrix requires a material pre-action frame",
        );
    }
    let mut argus = CanonicalArgusDriver::bind(harness.state(), "mt070-quick-switcher");
    let before = argus.inspect(&mut harness);
    assert!(json_has_author_id(&before, target));
    let observation = argus.click_from_snapshot_and_reinspect(&mut harness, target, before);
    assert!(matches!(
        observation.receipt_status.as_str(),
        "applied" | "indeterminate"
    ));
    // Bind the post-action state to the AUTHORITATIVE TERMINAL snapshot. `finish()` requires every
    // canonical action to be rebound that way (canonical_argus_driver.rs:1057-1060), and only the
    // predicate family calls `reinspect_latest_terminal`, which is what sets `terminal_refreshed`.
    // A bare `argus.inspect(..)` reads a tree WITHOUT rebinding the action to it, so the driver
    // correctly refused to certify the run.
    //
    // Same three conditions as before — switcher closed, the KRD-ARGUS wiki tab open, and the
    // dialog gone from the tree — now evaluated against a freshly re-inspected tree and recorded as
    // a named predicate on the trace row. Strictly stronger than asserting them separately.
    argus.assert_latest_terminal_predicate_with_app_evidence(
        &mut harness,
        "mt070.quick-switcher.document-opened-and-dialog-dismissed",
        serde_json::json!({
            "clicked_target": target,
            "expected_content_id": "KRD-ARGUS",
            "dialog_author_id": SWITCHER_DIALOG_AUTHOR_ID,
        }),
        |after, app| {
            !app.quick_switcher_open()
                && app.tab_bar_states().values().any(|bar| {
                    bar.tabs.iter().any(|tab| {
                        tab.content_id.as_deref() == Some("KRD-ARGUS")
                            && tab.pane_type == PaneType::LoomWikiPage
                    })
                })
                && !json_has_author_id(after, SWITCHER_DIALOG_AUTHOR_ID)
        },
    );
    if matrix_scenario.is_some() {
        let _ = harness.render_proof_frame(
            "MT-108 Quick Switcher matrix requires a material post-action frame",
        );
    }
    argus.finish();
}

// ── Enter on the selection OPENS the hit's typed target (a tab on the active pane) + closes ───────────

/// Through the real client and a backend that asks for the account session: without a login the switcher
/// says in plain words what to do, after it the search finds and Enter opens.
#[test]
fn enter_opens_hit_target_and_closes() {
    let (base_url, answered) = start_switcher_server(json!({
        "result_kind": "knowledge_entity",
        "source_kind": "work_packet",
        "ref_id": "WP-KERNEL-011",
        "title": "WorkSurface Shell",
        "metadata": { "work_packet_id": "WP-KERNEL-011" },
    }));
    let mut harness = shell_harness_with_stub(StubTransport { hits: vec![], recents: vec![] });
    let rt = Box::leak(Box::new(tokio::runtime::Runtime::new().expect("runtime")));
    harness.state_mut().set_backend_base_url_for_test(&base_url, rt.handle().clone());
    harness.step();
    assert!(
        harness.state().active_pane().is_none(),
        "no active pane before"
    );

    harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::P);
    harness.step();
    harness.step();
    switcher_search(&harness).type_text("shell");
    let deadline = Instant::now() + Duration::from_secs(10);
    let sentence = "Search needs your account. Log in again, then repeat the search.";
    while harness.query_by_label(sentence).is_none() {
        assert!(Instant::now() < deadline, "the refused search says what to do");
        harness.step();
        std::thread::sleep(Duration::from_millis(20));
    }
    harness.key_press(egui::Key::Escape);
    harness.step();
    harness.step();
    assert!(!harness.state().quick_switcher_open());

    harness
        .state_mut()
        .bind_initial_account(test_account(&base_url))
        .expect("the login is bound");
    harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::P);
    let recents = step_until(&mut harness, |app| {
        app.quick_switcher_recents().first().map(String::as_str) == Some("micro_task:MT-1")
    });
    assert!(recents, "the recently opened items arrive");

    switcher_search(&harness).type_text("shell");
    // Cross the debounce + let the delivery arrive so the single row is selectable (step, not run,
    // because the open switcher repaints continuously while loading/debouncing).
    let rendered = step_until(&mut harness, |app| {
        !app.quick_switcher_search_results().is_empty()
    });
    assert!(rendered, "graph-search delivered the work-packet hit");
    harness.step();
    harness.step();

    // Press Enter — opens the selected hit's target (a Kernel DCC tab) and closes the switcher.
    harness.key_press(egui::Key::Enter);
    harness.step();
    harness.step();

    assert!(
        !harness.state().quick_switcher_open(),
        "Enter on a hit closed the switcher"
    );
    // The work-packet target opened a Kernel DCC tab on the active pane.
    let active = harness
        .state()
        .active_pane()
        .map(|p| p.to_string())
        .expect("active pane set after open");
    let bar = harness
        .state()
        .tab_bar_states()
        .get(active.as_str())
        .expect("active pane tab bar");
    let opened = bar.active().expect("an active tab");
    assert_eq!(
        opened.pane_type,
        PaneType::KernelDcc,
        "work-packet hit opened a Kernel DCC tab"
    );
    assert_eq!(
        opened.content_id.as_deref(),
        Some("WP:WP-KERNEL-011"),
        "the Kernel DCC tab focuses the picked work packet"
    );
    // The recent was recorded (optimistic local update from record_recent).
    assert_eq!(
        harness
            .state()
            .quick_switcher_recents()
            .first()
            .map(|s| s.as_str()),
        Some("work_packet:WP-KERNEL-011"),
        "the open recorded the durable recent key"
    );
    let stored = step_until(&mut harness, |_| {
        answered.lock().unwrap().iter().any(|request| request.starts_with("post "))
    });
    assert!(stored, "the backend was asked to keep the opened item");
    assert_eq!(harness.state().quick_switcher_recents_error(), None);
}

// ── Escape closes the switcher without navigating ────────────────────────────────────────────────────

#[test]
fn escape_closes_without_navigating() {
    let mut harness = shell_harness_with_stub(StubTransport {
        hits: vec![make_hit("symbol", "sym-1", "Symbol One", Value::Null)],
        recents: vec![],
    });
    harness.run();
    harness.state_mut().open_quick_switcher();
    harness.run();
    harness.run();
    assert!(
        harness.state().quick_switcher_open(),
        "switcher open before Escape"
    );

    harness.key_press(egui::Key::Escape);
    harness.run();
    harness.run();

    assert!(
        !harness.state().quick_switcher_open(),
        "Escape closed the switcher"
    );
    assert!(
        harness.state().active_pane().is_none(),
        "Escape did not change the active pane"
    );
    assert!(
        harness.state().quick_switcher_recents().is_empty(),
        "Escape recorded no recent"
    );
    let nodes = live_author_nodes(&harness);
    assert!(
        !nodes.iter().any(|(a, _, _)| a == SWITCHER_DIALOG_AUTHOR_ID),
        "switcher dialog gone after Escape: {nodes:?}"
    );
}

// ── The Close button closes the switcher ─────────────────────────────────────────────────────────────

#[test]
fn close_button_closes_switcher() {
    let mut harness = shell_harness_with_stub(StubTransport {
        hits: vec![],
        recents: vec![],
    });
    harness.run();
    harness.state_mut().open_quick_switcher();
    harness.run();
    harness.run();

    harness.get_by_label("Close").click();
    harness.run();
    harness.run();

    assert!(
        !harness.state().quick_switcher_open(),
        "Close button closed the switcher"
    );
}

// ── Re-open bumps the open generation (transient state reset) ─────────────────────────────────────────

#[test]
fn reopen_bumps_open_generation() {
    let mut harness = shell_harness_with_stub(StubTransport {
        hits: vec![],
        recents: vec![],
    });
    harness.run();

    harness.state_mut().open_quick_switcher();
    harness.run();
    let first = harness.state().quick_switcher_open_count();
    harness.key_press(egui::Key::Escape);
    harness.run();
    harness.run();

    harness.state_mut().open_quick_switcher();
    harness.run();
    assert!(
        harness.state().quick_switcher_open_count() > first,
        "re-open bumped the open generation"
    );
}

// ── HBR-QUIET: the jump does NOT block on the recents `POST` (it runs off the UI thread) ─────────────
//
// This is the MT-017 redo regression guard. The earlier code called `record_recent` SYNCHRONOUSLY with
// `block_on` on the egui frame thread, freezing the UI for the full network round-trip. A `BlockingPost`
// transport gates `record_recent` on a channel the test does NOT release until AFTER it has asserted the
// jump landed (the tab opened + the switcher closed). Because the frame returns while the POST is still
// parked, the proof is: (1) the switcher closed and the target tab opened, and (2) the POST was observed
// dispatched (`post_started`) but had NOT yet returned (`post_finished == false`) at that point — i.e.
// the frame did not await the POST. We then release the POST and confirm it completes + reconciles.

struct BlockingPost {
    hits: Vec<LoomGraphSearchHit>,
    /// Set true the instant `record_recent` is entered (proves the POST was dispatched off-thread).
    post_started: Arc<AtomicBool>,
    /// Set true only after `record_recent` is allowed to return (proves the frame did not await it).
    post_finished: Arc<AtomicBool>,
    /// `record_recent` blocks on this until the test releases it, simulating a slow network round-trip.
    release: Mutex<Receiver<()>>,
    /// The durable recents the backend would return on a subsequent `GET recents` — a recorded POST
    /// prepends its key here, so `list_recents` reflects committed state (realistic backend behavior).
    recorded: Arc<Mutex<Vec<String>>>,
}

impl LoomGraphSearchTransport for BlockingPost {
    fn search(
        &self,
        _ws: &str,
        _q: &str,
    ) -> Result<(Vec<LoomGraphSearchHit>, u64), SearchTransportError> {
        Ok((self.hits.clone(), 0))
    }
    fn list_recents(&self, _ws: &str) -> Result<Vec<String>, SearchTransportError> {
        Ok(self.recorded.lock().unwrap().clone())
    }
    fn record_recent(
        &self,
        _ws: &str,
        hit: &LoomGraphSearchHit,
    ) -> Result<String, SearchTransportError> {
        self.post_started.store(true, Ordering::SeqCst);
        // Park here until the test releases the round-trip. If the egui frame thread were awaiting this
        // (the old block_on bug), the harness `step()` that triggers the jump would deadlock and the
        // test would hang instead of asserting — so completing the jump assertions IS the proof.
        let _ = self.release.lock().unwrap().recv();
        let key = format!("{}:{}", hit.source_kind, hit.ref_id);
        // Commit to the durable store so a later `GET recents` returns it (backend-realistic).
        {
            let mut store = self.recorded.lock().unwrap();
            store.retain(|k| k != &key);
            store.insert(0, key.clone());
        }
        self.post_finished.store(true, Ordering::SeqCst);
        Ok(key)
    }
}

#[test]
fn jump_does_not_block_on_recents_post() {
    let (tx, rx): (Sender<()>, Receiver<()>) = std::sync::mpsc::channel();
    let post_started = Arc::new(AtomicBool::new(false));
    let post_finished = Arc::new(AtomicBool::new(false));
    let stub = BlockingPost {
        hits: vec![make_hit(
            "work_packet",
            "WP-KERNEL-011",
            "WorkSurface Shell",
            json!({ "work_packet_id": "WP-KERNEL-011" }),
        )],
        post_started: post_started.clone(),
        post_finished: post_finished.clone(),
        release: Mutex::new(rx),
        recorded: Arc::new(Mutex::new(vec![])),
    };

    // Build the harness with a real multi-thread runtime so the spawned POST actually runs (and parks).
    let rt = Box::leak(Box::new(
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("runtime"),
    ));
    let handle = rt.handle().clone();
    let transport: Arc<dyn LoomGraphSearchTransport> = Arc::new(stub);
    let mut harness = Harness::builder().build_state(move |ctx, a: &mut HandshakeApp| a.ui(ctx), {
        let mut app = ok_app();
        app.set_runtime_handle(handle.clone());
        app.set_quick_switcher_transport(transport.clone());
        app
    });

    harness.run();
    harness.state_mut().open_quick_switcher();
    harness.run();
    harness.run();

    switcher_search(&harness).type_text("shell");
    let rendered = step_until(&mut harness, |app| {
        !app.quick_switcher_search_results().is_empty()
    });
    assert!(rendered, "graph-search delivered the work-packet hit");
    harness.step();
    harness.step();

    // Press Enter — this dispatches the POST off-thread and performs the jump on THIS frame.
    harness.key_press(egui::Key::Enter);
    // If the POST were synchronous (block_on on the frame thread), this step() would deadlock on the
    // parked channel. It returns => the frame did not await the POST.
    harness.step();
    harness.step();

    // The jump landed: the switcher closed and the work-packet tab opened on the active pane.
    assert!(
        !harness.state().quick_switcher_open(),
        "Enter on a hit closed the switcher even though the recents POST is still parked"
    );
    let active = harness
        .state()
        .active_pane()
        .map(|p| p.to_string())
        .expect("active pane set after the jump");
    let bar = harness
        .state()
        .tab_bar_states()
        .get(active.as_str())
        .expect("active pane tab bar");
    let opened = bar.active().expect("an active tab opened by the jump");
    assert_eq!(
        opened.pane_type,
        PaneType::KernelDcc,
        "work-packet hit opened a Kernel DCC tab"
    );
    assert_eq!(opened.content_id.as_deref(), Some("WP:WP-KERNEL-011"));

    // The optimistic local recents prepend is immediate (no wait for the POST).
    assert_eq!(
        harness
            .state()
            .quick_switcher_recents()
            .first()
            .map(|s| s.as_str()),
        Some("work_packet:WP-KERNEL-011"),
        "the jump optimistically prepended the recent without awaiting the POST"
    );

    // The proof of non-blocking: the POST was dispatched but had NOT returned while the jump completed.
    assert!(
        post_started.load(Ordering::SeqCst),
        "the recents POST was dispatched off-thread"
    );
    assert!(
        !post_finished.load(Ordering::SeqCst),
        "the recents POST had NOT returned when the jump completed — the frame did not await it"
    );

    // Release the parked POST; it now completes + the next open drains the confirmed key (no crash).
    tx.send(()).expect("release the parked POST");
    let finished = {
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && !post_finished.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(10));
        }
        post_finished.load(Ordering::SeqCst)
    };
    assert!(finished, "the released POST completed off-thread");

    // Re-open: the fresh `GET recents` load (now reflecting the committed POST) delivers the confirmed
    // key to the front. step_until tolerates the async delivery latency.
    harness.state_mut().open_quick_switcher();
    let reconciled = step_until(&mut harness, |app| {
        app.quick_switcher_recents().first().map(|s| s.as_str())
            == Some("work_packet:WP-KERNEL-011")
    });
    assert!(
        reconciled,
        "the backend-confirmed recents key reconciled to the front after the POST completed; got {:?}",
        harness.state().quick_switcher_recents()
    );
    assert!(
        harness.state().quick_switcher_recents_error().is_none(),
        "a successful POST left no recents error"
    );
}

// =============================================================================
// Live SurrealDB integration test (MT-017 PT2) — mirrors the MT-009 layout
// live test. Gated behind `integration_tests`; needs handshake_core + managed
// SurrealDB on 127.0.0.1:37501 and an existing workspace id.
// =============================================================================
//
// Run with:
//   cargo test --features integration_tests --test test_quick_switcher live_backend_ -- --ignored --nocapture
//
// HSK_LIVE_WORKSPACE_ID must name a workspace with at least one searchable graph entity matching
// HSK_LIVE_QUICK_SWITCHER_QUERY (default "a"). This exercises the REAL LoomGraphSearchClient against
// the real graph-search + quick-switcher/recents endpoints over SurrealDB.
#[cfg(feature = "integration_tests")]
#[test]
#[ignore = "needs managed-surrealdb + handshake_core on 127.0.0.1:37501 and HSK_LIVE_WORKSPACE_ID"]
fn live_backend_quick_switcher_searches_real_graph() {
    use handshake_native::quick_switcher::{
        ordered_results, LoomGraphSearchClient, LoomGraphSearchTransport,
    };

    let workspace_id = std::env::var("HSK_LIVE_WORKSPACE_ID")
        .expect("set HSK_LIVE_WORKSPACE_ID to an existing workspace id");
    let query = std::env::var("HSK_LIVE_QUICK_SWITCHER_QUERY").unwrap_or_else(|_| "a".to_owned());

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .expect("runtime");
    let client = LoomGraphSearchClient::production(rt.handle().clone());

    // GET graph-search against the real backend.
    let (hits, _) = client
        .search(&workspace_id, &query)
        .expect("graph-search against live backend");
    println!("live graph-search returned {} hit(s)", hits.len());

    // GET recents against the real backend.
    let recents = client
        .list_recents(&workspace_id)
        .expect("recents GET against live backend");
    println!("live recents: {recents:?}");

    // ordered_results applies recents-first ordering over the live hits without panicking.
    let ordered = ordered_results(&hits, &recents);
    assert_eq!(ordered.len(), hits.len(), "ordering preserves the hit set");

    // If there is at least one hit, POST a recent for it and confirm the returned key round-trips.
    if let Some(first) = hits.first() {
        let key = client
            .record_recent(&workspace_id, first)
            .expect("recents POST against live backend");
        assert_eq!(
            key,
            format!("{}:{}", first.source_kind, first.ref_id),
            "POST recents returns the expected hit_key"
        );
    }
}

// =============================================================================
// MT-030 — ShellNavigator bus + typed editor-pane seam (the integration core).
//
// MT-017 shipped the overlay + search + `open_target_for_hit`; MT-030 extracts
// navigation into the reusable `ShellNavigator` trait the E5 (MT-031+) / E11
// (MT-069) MTs drive, and makes the editor-pane targets an HONEST typed seam
// (`EditorPaneNotMounted`) instead of a silent no-op / faked open. These tests
// prove: (PT-3) resolve_open_target maps all 9 source_kinds; (PT-5) dispatch
// through a MOCK ShellNavigator routes each target to the right method with the
// right id; the editor-pane seam returns the typed not-mounted status end-to-end
// through the real shell; and the AccessKit snapshot screenshot.
// =============================================================================

/// A recording mock [`ShellNavigator`]: every method appends `(method, id, wp?)` to a shared log and
/// returns `Opened` for the mounted arms / `EditorPaneNotMounted` for the editor arms — so a test can
/// assert WHICH navigator method `dispatch_target` invoked and with WHICH id (PT-5: navigation dispatch),
/// with no shell/pane state involved (pure interface proof).
#[derive(Default)]
struct MockNavigator {
    calls: Vec<(String, String, Option<String>)>,
}

impl ShellNavigator for MockNavigator {
    fn open_document(&mut self, document_id: &str) -> NavDispatchOutcome {
        self.calls
            .push(("open_document".into(), document_id.into(), None));
        NavDispatchOutcome::EditorPaneNotMounted {
            editor: NavEditorKind::RichText,
        }
    }
    fn open_loom_block(&mut self, block_id: &str) -> NavDispatchOutcome {
        self.calls
            .push(("open_loom_block".into(), block_id.into(), None));
        NavDispatchOutcome::Opened {
            surface: "Loom Block".into(),
        }
    }
    fn open_block_collection_view(&mut self, view_block_id: &str) -> NavDispatchOutcome {
        self.calls.push((
            "open_block_collection_view".into(),
            view_block_id.into(),
            None,
        ));
        NavDispatchOutcome::Opened {
            surface: "Block Collections".into(),
        }
    }
    fn open_code_symbol(&mut self, symbol_entity_id: &str) -> NavDispatchOutcome {
        self.calls
            .push(("open_code_symbol".into(), symbol_entity_id.into(), None));
        NavDispatchOutcome::EditorPaneNotMounted {
            editor: NavEditorKind::Code,
        }
    }
    fn open_work_packet(&mut self, wp_id: &str) -> NavDispatchOutcome {
        self.calls
            .push(("open_work_packet".into(), wp_id.into(), None));
        NavDispatchOutcome::Opened {
            surface: "Kernel DCC".into(),
        }
    }
    fn open_micro_task(&mut self, mt_id: &str, wp_id: Option<&str>) -> NavDispatchOutcome {
        self.calls.push((
            "open_micro_task".into(),
            mt_id.into(),
            wp_id.map(|s| s.to_owned()),
        ));
        NavDispatchOutcome::Opened {
            surface: "Kernel DCC".into(),
        }
    }
    fn open_user_manual_page(&mut self, slug: &str) -> NavDispatchOutcome {
        self.calls
            .push(("open_user_manual_page".into(), slug.into(), None));
        NavDispatchOutcome::Opened {
            surface: "User Manual".into(),
        }
    }
    fn open_wiki_page(&mut self, projection_id: &str) -> NavDispatchOutcome {
        self.calls
            .push(("open_wiki_page".into(), projection_id.into(), None));
        NavDispatchOutcome::Opened {
            surface: "Loom Wiki Page".into(),
        }
    }
}

// ── PT-3: resolve_open_target maps all 9 source_kinds (the contract-named symbol) ──────────────────────

#[test]
fn quick_switcher_resolve_open_target() {
    // loom_block with no document_id -> LoomBlock{ref_id}.
    let blk = make_hit("loom_block", "BLK-1", "Block One", Value::Null);
    assert_eq!(
        resolve_open_target(&blk),
        QuickSwitcherTarget::LoomBlock {
            block_id: "BLK-1".into()
        }
    );
    let mut view = make_hit(
        "loom_block",
        "VIEW-1",
        "Table View",
        json!({ "content_type": "view_def" }),
    );
    view.block = json!({ "content_type": "view_def" });
    assert_eq!(
        resolve_open_target(&view),
        QuickSwitcherTarget::BlockCollectionView {
            view_block_id: "VIEW-1".into()
        }
    );
    // loom_block with metadata.rich_document_id=KRD-1 -> Document{KRD-1}.
    let blk_doc = make_hit(
        "loom_block",
        "BLK-2",
        "Block Two",
        json!({ "rich_document_id": "KRD-1" }),
    );
    assert_eq!(
        resolve_open_target(&blk_doc),
        QuickSwitcherTarget::Document {
            document_id: "KRD-1".into()
        }
    );
    // symbol -> CodeSymbol{ref_id}.
    let sym = make_hit("symbol", "SYM-1", "Symbol", Value::Null);
    assert_eq!(
        resolve_open_target(&sym),
        QuickSwitcherTarget::CodeSymbol {
            symbol_entity_id: "SYM-1".into()
        }
    );
    // wiki_page -> WikiPage{ref_id}.
    let wiki = make_hit("wiki_page", "WP-1", "Wiki", Value::Null);
    assert_eq!(
        resolve_open_target(&wiki),
        QuickSwitcherTarget::WikiPage {
            projection_id: "WP-1".into()
        }
    );
    // document with KRD ref_id -> Document.
    let doc = make_hit("document", "KRD-9", "Doc", Value::Null);
    assert_eq!(
        resolve_open_target(&doc),
        QuickSwitcherTarget::Document {
            document_id: "KRD-9".into()
        }
    );
    // file / tag_hub -> LoomBlock.
    assert_eq!(
        resolve_open_target(&make_hit("file", "F-1", "File", Value::Null)),
        QuickSwitcherTarget::LoomBlock {
            block_id: "F-1".into()
        }
    );
    assert_eq!(
        resolve_open_target(&make_hit("tag_hub", "T-1", "Tag", Value::Null)),
        QuickSwitcherTarget::LoomBlock {
            block_id: "T-1".into()
        }
    );
    // work_packet -> WorkPacket; micro_task -> MicroTask.
    assert_eq!(
        resolve_open_target(&make_hit(
            "work_packet",
            "WP-KERNEL-011",
            "WP",
            json!({ "work_packet_id": "WP-KERNEL-011" })
        )),
        QuickSwitcherTarget::WorkPacket {
            wp_id: "WP-KERNEL-011".into()
        }
    );
    assert_eq!(
        resolve_open_target(&make_hit(
            "micro_task",
            "MT-030",
            "MT",
            json!({ "entity_key": "WP-KERNEL-012/MT-030" })
        )),
        QuickSwitcherTarget::MicroTask {
            mt_id: "MT-030".into(),
            wp_id: Some("WP-KERNEL-012".into())
        }
    );
    // unknown source_kind -> Unsupported (the catch-all arm, RISK-4/MC-4).
    assert_eq!(
        resolve_open_target(&make_hit("totally_unknown_kind", "x", "X", Value::Null)),
        QuickSwitcherTarget::Unsupported
    );
}

// ── PT-5: dispatch_target routes each target to the right ShellNavigator method + id ───────────────────

#[test]
fn dispatch_target_routes_every_target_to_the_right_method() {
    let cases: Vec<(QuickSwitcherTarget, &str, &str, Option<&str>, bool)> = vec![
        (
            QuickSwitcherTarget::Document {
                document_id: "KRD-7".into(),
            },
            "open_document",
            "KRD-7",
            None,
            false, // editor-pane seam: not "opened"
        ),
        (
            QuickSwitcherTarget::LoomBlock {
                block_id: "BLK-9".into(),
            },
            "open_loom_block",
            "BLK-9",
            None,
            true,
        ),
        (
            QuickSwitcherTarget::BlockCollectionView {
                view_block_id: "VIEW-9".into(),
            },
            "open_block_collection_view",
            "VIEW-9",
            None,
            true,
        ),
        (
            QuickSwitcherTarget::CodeSymbol {
                symbol_entity_id: "SYM-3".into(),
            },
            "open_code_symbol",
            "SYM-3",
            None,
            false, // editor-pane seam
        ),
        (
            QuickSwitcherTarget::WorkPacket {
                wp_id: "WP-7".into(),
            },
            "open_work_packet",
            "WP-7",
            None,
            true,
        ),
        (
            QuickSwitcherTarget::MicroTask {
                mt_id: "MT-5".into(),
                wp_id: Some("WP-3".into()),
            },
            "open_micro_task",
            "MT-5",
            Some("WP-3"),
            true,
        ),
        (
            QuickSwitcherTarget::UserManual {
                slug: "getting-started".into(),
            },
            "open_user_manual_page",
            "getting-started",
            None,
            true,
        ),
        (
            QuickSwitcherTarget::WikiPage {
                projection_id: "PROJ-2".into(),
            },
            "open_wiki_page",
            "PROJ-2",
            None,
            true,
        ),
    ];

    for (target, expected_method, expected_id, expected_wp, expected_opened) in cases {
        let mut nav = MockNavigator::default();
        let outcome = dispatch_target(&mut nav, &target);
        assert_eq!(
            nav.calls.len(),
            1,
            "exactly one navigator method invoked for {target:?}"
        );
        let (method, id, wp) = &nav.calls[0];
        assert_eq!(method, expected_method, "method for {target:?}");
        assert_eq!(id, expected_id, "id for {target:?}");
        assert_eq!(wp.as_deref(), expected_wp, "wp_id for {target:?}");
        assert_eq!(outcome.opened(), expected_opened, "opened() for {target:?}");
    }

    // Unsupported never reaches a navigator method (a disabled row): no call, typed Unsupported outcome.
    let mut nav = MockNavigator::default();
    let outcome = dispatch_target(&mut nav, &QuickSwitcherTarget::Unsupported);
    assert!(
        nav.calls.is_empty(),
        "Unsupported dispatches no navigator method"
    );
    assert_eq!(outcome, NavDispatchOutcome::Unsupported);
}

// ── A document hit OPENS the now-mounted rich-text editor END-TO-END through the real shell ───────────
//
// WP-KERNEL-012 MT-079 (E11 host-mount, AC-079-4) UPDATED the pre-mount contract: selecting a
// `document` (KRD-) hit resolves to `Document`, which dispatches to the shell's `open_document` arm.
// The rich-text/Notes editor pane is now MOUNTED (`PaneType::LoomWikiPage` -> `RichEditorPaneMount`), so
// the arm OPENS + focuses the real Notes editor tab (carrying the document content id) through the SAME
// `open_navigator_tab` primitive every other arm uses — the `EditorPaneNotMounted` seam this hit
// surfaced BEFORE the host-mount is RETIRED (no nav-status seam, no faked open). The switcher closes.

#[test]
fn document_hit_opens_mounted_rich_editor_tab() {
    let stub = StubTransport {
        hits: vec![make_hit(
            "document",
            "KRD-501",
            "Design Doc",
            json!({ "rich_document_id": "KRD-501" }),
        )],
        recents: vec![],
    };
    let mut harness = shell_harness_with_stub(stub);
    harness.run();
    assert!(
        harness.state().active_pane().is_none(),
        "no active pane before"
    );

    harness.state_mut().open_quick_switcher();
    harness.run();
    harness.run();

    switcher_search(&harness).type_text("design");
    let rendered = step_until(&mut harness, |app| {
        !app.quick_switcher_search_results().is_empty()
    });
    assert!(rendered, "graph-search delivered the document hit");
    harness.step();
    harness.step();

    harness.key_press(egui::Key::Enter);
    harness.step();
    harness.step();

    // The switcher closed (the jump was attempted) ...
    assert!(
        !harness.state().quick_switcher_open(),
        "Enter on the document hit closed the switcher"
    );
    // ... and because the rich-text/Notes editor pane is now MOUNTED, the `open_document` arm OPENED it:
    // an Opened outcome means NO not-mounted seam status is surfaced (the seam is retired for this hit).
    assert_eq!(
        harness.state().quick_switcher_nav_status(),
        None,
        "AC-079-4: the document hit OPENED the mounted Notes editor (no editor-pane-not-mounted seam)"
    );
    // ... and a REAL Notes/rich editor tab was opened for the document on the active pane, carrying the
    // document content id (the mounted-arm end-to-end open, not a faked placeholder). The Notes editor
    // mounts under `PaneType::LoomWikiPage`.
    let opened_doc_tab = harness
        .state()
        .tab_bar_states()
        .values()
        .flat_map(|bar| bar.tabs.iter())
        .any(|t| {
            t.pane_type == PaneType::LoomWikiPage && t.content_id.as_deref() == Some("KRD-501")
        });
    assert!(
        opened_doc_tab,
        "AC-079-4: the document hit opened a real LoomWikiPage (Notes editor) tab carrying KRD-501"
    );
    assert!(
        harness.state().active_pane().is_some(),
        "opening the mounted editor focused a pane (the tab-open primitive activates + focuses)"
    );
}

// ── A wiki_page hit opens the dedicated wiki-projection pane, not the rich-document editor ────────────

#[test]
fn wiki_page_hit_opens_dedicated_wiki_page_pane() {
    use handshake_native::editor_pane_factories::{placeholder_pane_type, WIKI_PAGE_PANE_LABEL};

    let stub = StubTransport {
        hits: vec![make_hit(
            "wiki_page",
            "PROJ-2",
            "Projection Two",
            Value::Null,
        )],
        recents: vec![],
    };
    let mut harness = shell_harness_with_stub(stub);
    harness.run();
    harness.state_mut().open_quick_switcher();
    harness.run();
    harness.run();

    switcher_search(&harness).type_text("projection");
    let rendered = step_until(&mut harness, |app| {
        !app.quick_switcher_search_results().is_empty()
    });
    assert!(rendered, "graph-search delivered the wiki_page hit");
    harness.step();
    harness.step();

    harness.key_press(egui::Key::Enter);
    harness.step();
    harness.step();

    assert!(
        !harness.state().quick_switcher_open(),
        "Enter on the wiki_page hit closed the switcher"
    );
    assert_eq!(
        harness.state().quick_switcher_nav_status(),
        None,
        "MT-025 host route: wiki_page opens a mounted pane without surfacing a nav-status seam"
    );

    let wiki_pane = placeholder_pane_type(WIKI_PAGE_PANE_LABEL);
    let mut saw_dedicated_wiki_tab = false;
    let mut saw_rich_doc_projection_tab = false;
    for tab in harness
        .state()
        .tab_bar_states()
        .values()
        .flat_map(|bar| bar.tabs.iter())
    {
        if tab.pane_type == wiki_pane && tab.content_id.as_deref() == Some("PROJ-2") {
            saw_dedicated_wiki_tab = true;
        }
        if tab.pane_type == PaneType::LoomWikiPage && tab.content_id.as_deref() == Some("PROJ-2") {
            saw_rich_doc_projection_tab = true;
        }
    }
    assert!(
        saw_dedicated_wiki_tab,
        "MT-025 host route: wiki_page hit opens Placeholder(\"Wiki Page\") carrying projection id PROJ-2"
    );
    assert!(
        !saw_rich_doc_projection_tab,
        "MT-025 host route: wiki projection id must not be fed to the LoomWikiPage rich-document loader"
    );
}

// ── A loom_block hit DOES open a real Loom Block tab through the bus (the mounted-arm end-to-end) ──────

#[test]
fn loom_block_hit_opens_real_tab_through_the_bus() {
    let stub = StubTransport {
        hits: vec![make_hit("loom_block", "BLK-77", "Block 77", Value::Null)],
        recents: vec![],
    };
    let mut harness = shell_harness_with_stub(stub);
    harness.run();
    harness.state_mut().open_quick_switcher();
    harness.run();
    harness.run();

    switcher_search(&harness).type_text("block");
    let rendered = step_until(&mut harness, |app| {
        !app.quick_switcher_search_results().is_empty()
    });
    assert!(rendered, "graph-search delivered the loom_block hit");
    harness.step();
    harness.step();

    harness.key_press(egui::Key::Enter);
    harness.step();
    harness.step();

    assert!(
        !harness.state().quick_switcher_open(),
        "Enter closed the switcher"
    );
    // The mounted arm: a real Loom Block tab opened; nav status is cleared on a successful open.
    assert!(
        harness.state().quick_switcher_nav_status().is_none(),
        "a successful open leaves no nav status"
    );
    // ... and because the nav-status segment is a no-op when cleared, NO `quick-switcher.nav-status`
    // AccessKit node is emitted on a successful open (the seam segment never lingers / pollutes chrome).
    harness.run();
    assert!(
        !live_author_nodes(&harness)
            .iter()
            .any(|(a, _, _)| a == "quick-switcher.nav-status"),
        "a successful open emits NO nav-status node (the segment is no-op when cleared)"
    );
    let active = harness
        .state()
        .active_pane()
        .map(|p| p.to_string())
        .expect("active pane set after the loom_block open");
    let bar = harness
        .state()
        .tab_bar_states()
        .get(active.as_str())
        .expect("active pane tab bar");
    let opened = bar.active().expect("an active tab opened by the jump");
    assert_eq!(
        opened.pane_type,
        PaneType::LoomBlock,
        "loom_block hit opened a Loom Block tab"
    );
    assert_eq!(opened.content_id.as_deref(), Some("BLK-77"));
}

// ── PT-4 (VIS): AccessKit snapshot screenshot of the open switcher with injected results ───────────────
//
// Renders the open quick switcher (4 hits: loom_block, document, symbol, work_packet) and asserts the
// AccessKit tree contains the three fixed container ids + at least one result row, and the loom_block
// row is NOT disabled. Writes the PNG ONLY to the EXTERNAL artifact root (CX-212E);
// `assert_no_local_artifact_dir()` fails the run on any repo-local artifact dir.

#[test]
fn quick_switcher_accesskit_snapshot_and_screenshot() {
    let _g = wgpu_guard();
    let stub = StubTransport {
        hits: vec![
            make_hit("loom_block", "BLK-1", "Block One", Value::Null),
            make_hit(
                "document",
                "KRD-1",
                "Design Doc",
                json!({ "rich_document_id": "KRD-1" }),
            ),
            make_hit("symbol", "SYM-1", "fn_main", Value::Null),
            make_hit(
                "work_packet",
                "WP-7",
                "Packet Seven",
                json!({ "work_packet_id": "WP-7" }),
            ),
        ],
        recents: vec![],
    };

    // Build the harness with wgpu (for render) + a real runtime so search delivers.
    let rt = Box::leak(Box::new(
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("runtime"),
    ));
    let handle = rt.handle().clone();
    let transport: Arc<dyn LoomGraphSearchTransport> = Arc::new(stub);
    let mut harness = Harness::builder()
        .with_size(egui::vec2(1100.0, 760.0))
        .wgpu()
        .build_state(move |ctx, a: &mut HandshakeApp| a.ui(ctx), {
            let mut app = ok_app();
            app.set_runtime_handle(handle.clone());
            app.set_quick_switcher_transport(transport.clone());
            app
        });

    harness.run();
    harness.state_mut().open_quick_switcher();
    harness.run();
    harness.run();
    switcher_search(&harness).type_text("e");
    let rendered = step_until(&mut harness, |app| {
        !app.quick_switcher_search_results().is_empty()
    });
    assert!(rendered, "graph-search delivered the injected hits");
    harness.step();
    harness.step();

    // AccessKit assertions: the three fixed container nodes + at least one result row are present.
    let nodes = live_author_nodes(&harness);
    for required in [
        SWITCHER_DIALOG_AUTHOR_ID,
        SWITCHER_SEARCH_AUTHOR_ID,
        SWITCHER_LIST_AUTHOR_ID,
    ] {
        assert!(
            nodes.iter().any(|(a, _, _)| a == required),
            "AccessKit tree contains {required}: {nodes:?}"
        );
    }
    assert!(
        nodes
            .iter()
            .any(|(a, _, _)| a.starts_with("quick-switcher.option.")),
        "at least one result row present: {nodes:?}"
    );
    // The loom_block row resolves to an ENABLED target; assert its row is present + not disabled.
    let blk_row = harness
        .query_all_by_role(egui::accesskit::Role::ListBoxOption)
        .find(|n| n.accesskit_node().author_id() == Some("quick-switcher.option.loom_block.blk-1"))
        .expect("the loom_block result row");
    assert!(
        !blk_row.accesskit_node().is_disabled(),
        "the loom_block row is enabled (a mounted target)"
    );

    match harness.render() {
        Ok(image) => {
            let (w, h) = (image.width(), image.height());
            assert!(w > 0 && h > 0, "rendered image must be non-empty");
            let raw = image.as_raw();
            let mut distinct: std::collections::HashSet<[u8; 4]> = std::collections::HashSet::new();
            let mut i = 0usize;
            while i + 4 <= raw.len() {
                let px = [raw[i], raw[i + 1], raw[i + 2], raw[i + 3]];
                if px[3] != 0 {
                    distinct.insert(px);
                }
                i += 64;
            }
            assert!(
                distinct.len() >= 2,
                "the overlay (dim backdrop + card surface) yields >= 2 colours, got {}",
                distinct.len()
            );
            let ext_dir = external_artifact_dir("wp-kernel-012-mt-030");
            let _ = std::fs::create_dir_all(&ext_dir);
            let png = ext_dir.join("MT-030-quick-switcher.png");
            let saved = image.save(&png).is_ok();
            println!(
                "PT-4: {w}x{h} quick-switcher screenshot, {} distinct colours, saved={saved} ({})",
                distinct.len(),
                png.display()
            );
        }
        Err(e) => {
            println!(
                "BLOCKER(non-fatal): quick-switcher screenshot render unavailable (no wgpu adapter): \
                 {e}. The AccessKit assertions above passed; the PNG is a GPU-host item."
            );
        }
    }
    assert_no_local_artifact_dir();
}
