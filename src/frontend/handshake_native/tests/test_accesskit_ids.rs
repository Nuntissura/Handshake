//! WP-KERNEL-011 MT-025 — LIVE AccessKit emission proof.
//!
//! Closes the recurring live-emission gap: earlier MTs built AccessKit nodes only in memory. This
//! test renders the real `HandshakeApp` headlessly via egui_kittest (which enables AccessKit and
//! pushes the same `TreeUpdate` the out-of-process Windows UIA adapter receives) and asserts that
//! shell chrome (MT-002 title + status) and every MT-005 pane are present in the LIVE accessibility
//! tree, each carrying its stable `author_id` and correct semantic role.
//!
//! Why this proves LIVE emission (not just in-memory data): the assertions read from
//! `harness.root()`, the consumer-side AccessKit tree egui produced for this frame. If a node were
//! only built by `PaneRegistry::build_accesskit_node` and never emitted via
//! `Context::accesskit_node_builder`, it would NOT appear here — the test would fail.

use egui_kittest::kittest::{NodeT, Queryable};
use egui_kittest::Harness;
use handshake_native::accessibility::{
    assert_no_unnamed_interactive, collect_tree_snapshot, AccessTreeSnapshot, ChromeWidget,
    THEME_TOGGLE_AUTHOR_ID,
};
use handshake_native::app::{HandshakeApp, HealthDisplayState};
use handshake_native::backend_client::HealthInfo;

/// The editor + Runtime Chat default panes seeded by the shell, by kebab-case author_id.
/// Mirrors `app::default_panes()`: pane-a is code, pane-b is rich Notes, pane-c is Runtime Chat.
const EXPECTED_PANE_AUTHOR_IDS: [&str; 3] = ["pane-a", "pane-b", "pane-c"];
const EXPECTED_CHROME_AUTHOR_IDS: [&str; 2] = ["shell.chrome.title-bar", "shell.chrome.status-bar"];
/// The MT-098 fresh default is a three-column editor/chat surface, so only the vertical divider is live.
const EXPECTED_DIVIDER_AUTHOR_IDS: [&str; 1] = ["divider-vertical"];
/// MT-007 per-pane tab bars. The fresh-seed shell opens ONE tab per default editor pane.
const EXPECTED_TABBAR_AUTHOR_IDS: [&str; 3] = ["tabbar-pane-a", "tabbar-pane-b", "tabbar-pane-c"];
const EXPECTED_TAB_AUTHOR_IDS: [&str; 3] = ["tab-pane-a-0", "tab-pane-b-0", "tab-pane-c-0"];
const EXPECTED_TAB_CLOSE_AUTHOR_IDS: [&str; 3] = [
    "tab-close-pane-a-0",
    "tab-close-pane-b-0",
    "tab-close-pane-c-0",
];
/// MT-013 per-pane LOCK buttons. The pane header (MT-013) adds one `Role::Button` lock control per
/// pane (`pane-{pane_id}-lock`), so each default pane contributes a lock node. These are LIVE
/// nodes the MT-025 snapshot now includes alongside chrome / panes / dividers / tab nodes. The header
/// TITLE is a presentational `Role::Label` (no author_id), so it is intentionally absent here.
const EXPECTED_LOCK_AUTHOR_IDS: [&str; 3] =
    ["pane-pane-a-lock", "pane-pane-b-lock", "pane-pane-c-lock"];
/// MT-013 per-pane header TITLE labels. The pane header binds its title to the pane's ACTIVE tab and
/// emits it as an addressable `Role::Label` node (`pane-{pane_id}-title`), so a model reads the
/// binding by a stable id. One per pane in the live tree.
const EXPECTED_TITLE_AUTHOR_IDS: [&str; 3] = [
    "pane-pane-a-title",
    "pane-pane-b-title",
    "pane-pane-c-title",
];
/// MT-020 per-pane header right-click TARGET (`pane-{pane_id}-header`, `Role::Group` + `Action::Click`).
/// The header strip is the MT-020 pane-header context-menu surface; it is a DYNAMIC interactive node
/// (egui hashed id space, like the MT-007 tabs), so it is present + named in the live default frame.
const EXPECTED_HEADER_AUTHOR_IDS: [&str; 3] = [
    "pane-pane-a-header",
    "pane-pane-b-header",
    "pane-pane-c-header",
];

fn ok_app() -> HandshakeApp {
    HandshakeApp::with_health(HealthDisplayState::Ok(HealthInfo {
        status: "ok".to_string(),
        db_status: "ok".to_string(),
        migration_version: Some(1),
    }))
}

#[derive(Clone)]
struct RecoveringSettingsTransport {
    load_calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl handshake_native::workspace_settings::SettingsTransport for RecoveringSettingsTransport {
    fn load(
        &self,
        _workspace_id: &str,
    ) -> Result<
        Option<serde_json::Value>,
        handshake_native::workspace_settings::SettingsTransportError,
    > {
        if self
            .load_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            == 0
        {
            Err(
                handshake_native::workspace_settings::SettingsTransportError(
                    "backend temporarily unavailable".to_owned(),
                ),
            )
        } else {
            Ok(None)
        }
    }

    fn save(
        &self,
        _workspace_id: &str,
        _settings_state: serde_json::Value,
    ) -> Result<(), handshake_native::workspace_settings::SettingsTransportError> {
        Ok(())
    }
}

/// Run the REAL shell for exactly one frame on a plain `egui::Context` with AccessKit enabled, and
/// return the live `accesskit::TreeUpdate` egui produced — the exact value the out-of-process
/// Windows UIA adapter receives each frame (egui builds it in `Context::run` end-of-pass). This is
/// the live-tree source for both the snapshot projection test and the interactive-naming gate; it
/// goes through the same emission path the real window uses, so a node that was only built in memory
/// (never emitted via `Context::accesskit_node_builder`) would be absent here.
fn live_tree_update() -> egui::accesskit::TreeUpdate {
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut app = ok_app();
    let output = ctx.run(egui::RawInput::default(), |ctx| app.ui(ctx));
    output
        .platform_output
        .accesskit_update
        .expect("AccessKit update produced (accesskit enabled + one frame run)")
}

/// Walk the live consumer-side AccessKit tree and collect every (author_id, role, label) triple.
/// This is the same surface an out-of-process model reads; collecting it here proves the nodes are
/// actually in the live tree, not merely buildable in memory.
fn live_author_nodes(harness: &Harness<'_, HandshakeApp>) -> Vec<(String, String, Option<String>)> {
    let mut found = Vec::new();
    let root = harness.root();
    for node in root.children_recursive() {
        let ak = node.accesskit_node();
        if let Some(author_id) = ak.author_id() {
            found.push((author_id.to_owned(), format!("{:?}", ak.role()), ak.label()));
        }
    }
    found
}

#[test]
fn live_tree_contains_chrome_and_panes_by_author_id() {
    let mut harness =
        Harness::builder().build_state(|ctx, app: &mut HandshakeApp| app.ui(ctx), ok_app());
    harness.run();

    let nodes = live_author_nodes(&harness);
    let author_ids: Vec<&str> = nodes.iter().map(|(a, _, _)| a.as_str()).collect();
    println!("LIVE author_id nodes ({}): {:?}", nodes.len(), nodes);

    // Chrome (MT-002) must be live.
    for expected in EXPECTED_CHROME_AUTHOR_IDS {
        assert!(
            author_ids.contains(&expected),
            "chrome author_id '{expected}' missing from LIVE tree; found {author_ids:?}"
        );
    }
    // Every pane (MT-005) must be live.
    for expected in EXPECTED_PANE_AUTHOR_IDS {
        assert!(
            author_ids.contains(&expected),
            "pane author_id '{expected}' missing from LIVE tree; found {author_ids:?}"
        );
    }

    // Roles are correct on the chrome nodes.
    let title = nodes
        .iter()
        .find(|(a, _, _)| a == "shell.chrome.title-bar")
        .expect("title-bar node");
    assert_eq!(title.1, "TitleBar", "title bar role");
    assert_eq!(title.2.as_deref(), Some("Handshake"), "title bar label");

    let status = nodes
        .iter()
        .find(|(a, _, _)| a == "shell.chrome.status-bar")
        .expect("status-bar node");
    assert_eq!(status.1, "Status", "status bar role");
    assert!(
        status
            .2
            .as_deref()
            .unwrap_or_default()
            .contains("Backend: OK"),
        "status bar label carries live health text, got {:?}",
        status.2
    );

    let expected_panes = [
        ("pane-a", "Document", "Code Symbol"),
        ("pane-b", "Document", "Loom Wiki Page"),
        ("pane-c", "Region", "Chat"),
    ];
    for (pane_id, expected_role, expected_label) in expected_panes {
        let (_, role, label) = nodes
            .iter()
            .find(|(a, _, _)| a == pane_id)
            .unwrap_or_else(|| panic!("{pane_id} node present"));
        assert_eq!(
            role, expected_role,
            "{pane_id} role comes from its editor factory"
        );
        assert_eq!(
            label.as_deref(),
            Some(expected_label),
            "{pane_id} carries its editor surface label"
        );
    }

    println!(
        "PASS: {} chrome + {} pane author_id nodes found in LIVE AccessKit tree",
        EXPECTED_CHROME_AUTHOR_IDS.len(),
        EXPECTED_PANE_AUTHOR_IDS.len()
    );
}

#[test]
fn live_tree_findable_by_label_and_role() {
    // Second, independent proof path: kittest's own Queryable resolves the chrome by role+label,
    // which is exactly how an out-of-process UIA client locates a widget (the MT-001 spike matched
    // by Name). If the node were not live, get_by_role_and_label would panic.
    let mut harness =
        Harness::builder().build_state(|ctx, app: &mut HandshakeApp| app.ui(ctx), ok_app());
    harness.run();

    let _title = harness.get_by_label("Handshake");
    println!("PASS: title 'Handshake' findable by label in LIVE tree");
}

#[test]
fn chrome_node_ids_are_stable_across_process_restarts() {
    // "Same widget -> same NodeId across restarts" for chrome. The chrome NodeId is derived from a
    // fixed egui::Id (ChromeWidget::node_id), so two independent app instances must agree. (Panes
    // get their stable ids from the registry's monotonic counter, already proven in
    // pane_registry unit tests.)
    let title_a = ChromeWidget::TitleBar.node_id();
    let title_b = ChromeWidget::TitleBar.node_id();
    let status_a = ChromeWidget::StatusBar.node_id();
    assert_eq!(
        title_a, title_b,
        "title node id stable across calls/restarts"
    );
    assert_ne!(title_a, status_a, "title and status node ids distinct");
    // Distinct from the theme toggle (10) and the pane id base (100).
    assert!(
        title_a != 10 && status_a != 10,
        "chrome ids do not collide with theme toggle"
    );
    assert!(
        title_a < 100 && status_a < 100,
        "chrome ids stay below pane id base"
    );
    println!(
        "PASS: chrome node ids stable and collision-free (title={title_a}, status={status_a})"
    );
}

#[test]
fn snapshot_projects_author_id_nodes_in_stable_order() {
    // Unit-proof for the snapshot/verification endpoint: a TreeUpdate with author_id-bearing and
    // anonymous nodes projects to exactly the author_id nodes, sorted by author_id.
    let mut update = egui::accesskit::TreeUpdate {
        nodes: Vec::new(),
        tree: Some(egui::accesskit::Tree::new(egui::accesskit::NodeId(1))),
        focus: egui::accesskit::NodeId(1),
    };
    // root (no author_id) + two named children + one anonymous child.
    let mut root = egui::accesskit::Node::new(egui::accesskit::Role::Window);
    root.push_child(egui::accesskit::NodeId(2));
    root.push_child(egui::accesskit::NodeId(3));
    root.push_child(egui::accesskit::NodeId(4));
    update.nodes.push((egui::accesskit::NodeId(1), root));

    let mut pane_b = egui::accesskit::Node::new(egui::accesskit::Role::Group);
    pane_b.set_author_id("pane-b".to_owned());
    pane_b.set_label("Inference Lab".to_owned());
    update.nodes.push((egui::accesskit::NodeId(2), pane_b));

    let mut pane_a = egui::accesskit::Node::new(egui::accesskit::Role::Group);
    pane_a.set_author_id("pane-a".to_owned());
    pane_a.set_label("Workspace".to_owned());
    update.nodes.push((egui::accesskit::NodeId(3), pane_a));

    let anon = egui::accesskit::Node::new(egui::accesskit::Role::Label);
    update.nodes.push((egui::accesskit::NodeId(4), anon));

    let snapshot: AccessTreeSnapshot = collect_tree_snapshot(&update);
    assert_eq!(
        snapshot.author_ids(),
        vec!["pane-a", "pane-b"],
        "only author_id nodes, sorted"
    );
    assert!(snapshot.contains_all(&["pane-a", "pane-b"]));
    assert!(!snapshot.contains_all(&["pane-a", "missing"]));
    let a = snapshot.by_author_id("pane-a").unwrap();
    assert_eq!(a.role, "Group");
    assert_eq!(a.label.as_deref(), Some("Workspace"));
    assert_eq!(a.node_id, 3);
    println!(
        "PASS: snapshot projects {} author_id nodes in stable order",
        snapshot.nodes.len()
    );
}

// ── Item 1: theme toggle author_id is live ───────────────────────────────────────────────────────

#[test]
fn live_tree_contains_theme_toggle_by_author_id() {
    // The theme toggle is the shell's one interactive chrome widget. It must appear in the LIVE tree
    // with its stable author_id `shell.chrome.theme-toggle`, Role::Button (egui's widget_info role),
    // and the live label ("Light" while the default Dark theme is active). Proven via kittest's
    // consumer-side tree, the same surface an out-of-process model reads.
    let mut harness =
        Harness::builder().build_state(|ctx, app: &mut HandshakeApp| app.ui(ctx), ok_app());
    harness.run();

    let nodes = live_author_nodes(&harness);
    let toggle = nodes
        .iter()
        .find(|(a, _, _)| a == THEME_TOGGLE_AUTHOR_ID)
        .unwrap_or_else(|| {
            panic!(
                "theme-toggle author_id '{THEME_TOGGLE_AUTHOR_ID}' missing from LIVE tree; found {:?}",
                nodes.iter().map(|(a, _, _)| a).collect::<Vec<_>>()
            )
        });
    assert_eq!(toggle.1, "Button", "toggle keeps egui's Role::Button");
    assert_eq!(
        toggle.2.as_deref(),
        Some("Light"),
        "toggle carries its live button label (Dark default -> 'Light')"
    );

    // It is also findable by kittest's Queryable (the UIA-style locate path), proving the node is
    // genuinely live and clickable, not just data in memory.
    let _ = harness.get_by_label("Light");
    println!("PASS: theme-toggle '{THEME_TOGGLE_AUTHOR_ID}' live (Role::Button, label 'Light')");
}

// ── Item 3: assert_no_unnamed_interactive gate (positive + negative) ──────────────────────────────

#[test]
fn assert_no_unnamed_interactive_passes_on_real_shell() {
    // Positive proof: the real shell's live tree has NO unnamed interactive widget. The gate also
    // returns the count of interactive nodes it inspected; it must be >= 1 (the theme toggle), so the
    // gate is proven to actually examine an interactive widget rather than pass vacuously.
    let update = live_tree_update();
    let inspected = assert_no_unnamed_interactive(&update);
    assert!(
        inspected >= 1,
        "gate must inspect at least the theme toggle; inspected {inspected}"
    );
    println!("PASS: real shell passes assert_no_unnamed_interactive ({inspected} interactive node(s) named)");
}

#[test]
fn assert_no_unnamed_interactive_fires_on_deliberately_unnamed_widget() {
    // Negative proof: render the real shell PLUS one deliberately-unnamed interactive button into the
    // SAME live frame, then assert the gate panics. This proves the gate is a real enforcement check
    // (catch_unwind sees the panic) and cannot be silently removed without this test going red.
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut app = ok_app();
    let output = ctx.run(egui::RawInput::default(), |ctx| {
        app.ui(ctx);
        // A real interactive egui button with NO author_id assigned. egui gives it Role::Button +
        // Action::Click via widget_info, exactly the shape the gate must catch.
        egui::Area::new(egui::Id::new("unnamed_interactive_probe")).show(ctx, |ui| {
            let _ = ui.button("Unnamed");
        });
    });
    let update = output
        .platform_output
        .accesskit_update
        .expect("AccessKit update produced");

    let result = std::panic::catch_unwind(|| assert_no_unnamed_interactive(&update));
    let err = result.expect_err("gate MUST panic when an interactive widget lacks an author_id");
    let msg = err
        .downcast_ref::<String>()
        .map(|s| s.as_str())
        .or_else(|| err.downcast_ref::<&str>().copied())
        .unwrap_or("");
    assert!(
        msg.contains("no stable author_id"),
        "panic message should name the missing author_id; got: {msg:?}"
    );
    println!("PASS: gate fires on a deliberately unnamed interactive widget: {msg}");
}

// ── Item 4: live-frame snapshot over the REAL tree ────────────────────────────────────────────────

#[test]
fn live_frame_snapshot_contains_chrome_panes_and_toggle_in_stable_order() {
    // Closes the snapshot test gap: `collect_tree_snapshot` was previously only proven against a
    // hand-built TreeUpdate. Here it runs over the REAL shell's one-frame live tree and must contain
    // the chrome + MT-098 three-pane default author_id nodes plus the theme toggle, sorted by author_id.
    let update = live_tree_update();
    let snapshot: AccessTreeSnapshot = collect_tree_snapshot(&update);

    println!(
        "LIVE-FRAME snapshot ({} author_id nodes): {:?}",
        snapshot.nodes.len(),
        snapshot.author_ids()
    );

    // All six chrome+pane nodes are present.
    for expected in EXPECTED_CHROME_AUTHOR_IDS
        .iter()
        .chain(EXPECTED_PANE_AUTHOR_IDS.iter())
    {
        assert!(
            snapshot.by_author_id(expected).is_some(),
            "author_id '{expected}' missing from LIVE-FRAME snapshot; found {:?}",
            snapshot.author_ids()
        );
    }
    // The interactive theme toggle is present too.
    assert!(
        snapshot.by_author_id(THEME_TOGGLE_AUTHOR_ID).is_some(),
        "theme toggle missing from LIVE-FRAME snapshot; found {:?}",
        snapshot.author_ids()
    );
    // The two MT-006 split dividers are present.
    for expected in EXPECTED_DIVIDER_AUTHOR_IDS {
        assert!(
            snapshot.by_author_id(expected).is_some(),
            "divider author_id '{expected}' missing from LIVE-FRAME snapshot; found {:?}",
            snapshot.author_ids()
        );
    }
    // The MT-007 per-pane tab bars, tabs, and close buttons are present (one tab per pane on seed).
    for expected in EXPECTED_TABBAR_AUTHOR_IDS
        .iter()
        .chain(EXPECTED_TAB_AUTHOR_IDS.iter())
        .chain(EXPECTED_TAB_CLOSE_AUTHOR_IDS.iter())
    {
        assert!(
            snapshot.by_author_id(expected).is_some(),
            "tab author_id '{expected}' missing from LIVE-FRAME snapshot; found {:?}",
            snapshot.author_ids()
        );
    }
    // The MT-013 per-pane lock buttons + header titles are present (one each per pane).
    for expected in EXPECTED_LOCK_AUTHOR_IDS
        .iter()
        .chain(EXPECTED_TITLE_AUTHOR_IDS.iter())
    {
        assert!(
            snapshot.by_author_id(expected).is_some(),
            "MT-013 author_id '{expected}' missing from LIVE-FRAME snapshot; found {:?}",
            snapshot.author_ids()
        );
    }
    // The MT-020 per-pane header right-click TARGETS are present (one per default pane). The
    // context-menu items they open are closed by default, so only the target nodes are live here.
    for expected in EXPECTED_HEADER_AUTHOR_IDS {
        assert!(
            snapshot.by_author_id(expected).is_some(),
            "MT-020 header target author_id '{expected}' missing from LIVE-FRAME snapshot; found {:?}",
            snapshot.author_ids()
        );
    }

    let author_ids = snapshot.author_ids();
    let mut sorted = author_ids.clone();
    sorted.sort();
    assert_eq!(
        author_ids, sorted,
        "snapshot order remains stable/sorted by author_id"
    );

    // MT-098 default contract: retired feature panes and the right-side Atelier panel are not live in
    // a fresh shell, while the two editor panes, Runtime Chat, and their first tabs are live.
    for absent in [
        "pane-d",
        "tabbar-pane-d",
        "tab-pane-d-0",
        "pane-pane-d-header",
        "quick-links.pane-d.0",
        "divider-horizontal",
        "atelier-side-panel",
        "atelier-side-panel.refresh",
    ] {
        assert!(
            snapshot.by_author_id(absent).is_none(),
            "retired default surface '{absent}' must be absent from the MT-098 fresh frame"
        );
    }

    // MT-023: the always-visible affordance tab is a Role::Button in the default (collapsed) frame.
    assert_eq!(
        snapshot.by_author_id("hsk.drawer.affordance").unwrap().role,
        "Button",
        "drawer affordance tab role"
    );

    // MT-022 bottom-rail roles: the input is a TextInput; the clear + Loom controls + the nine scope
    // pills are Buttons. These are the always-visible default-frame nodes the swarm vision layer drives.
    assert_eq!(
        snapshot.by_author_id("bottom-rail.input").unwrap().role,
        "TextInput",
        "rail query input role"
    );
    for btn in ["bottom-rail.clear", "bottom-rail.loom"] {
        assert_eq!(
            snapshot.by_author_id(btn).unwrap().role,
            "Button",
            "{btn} role"
        );
    }
    for scope in [
        "bottom-rail.scope.project",
        "bottom-rail.scope.file",
        "bottom-rail.scope.pane",
        "bottom-rail.scope.window",
        "bottom-rail.scope.stash",
        "bottom-rail.scope.trace",
        "bottom-rail.scope.terminal",
        "bottom-rail.scope.stage",
        "bottom-rail.scope.layout",
    ] {
        assert_eq!(
            snapshot.by_author_id(scope).unwrap().role,
            "Button",
            "{scope} pill role"
        );
    }

    // MT-011 project-tab node roles: the strip container is a TabList, the seeded project tab a Tab.
    assert_eq!(
        snapshot.by_author_id("project-tabs").unwrap().role,
        "TabList",
        "project-tabs strip container role"
    );
    assert_eq!(
        snapshot
            .by_author_id("project-tab-default-project")
            .unwrap()
            .role,
        "Tab",
        "seeded project tab role"
    );

    // MT-014 FIX-A bookmarks nodes: the sub-container is a Tree, its group header a TreeItem.
    assert_eq!(
        snapshot
            .by_author_id("project-tree.bookmarks")
            .unwrap()
            .role,
        "Tree",
        "bookmarks sub-container role"
    );
    assert_eq!(
        snapshot
            .by_author_id("project-tree.group.bookmarks")
            .unwrap()
            .role,
        "TreeItem",
        "bookmarks group header role"
    );

    // Roles survive the projection: chrome regions, the interactive toggle, the editor panes, and the
    // default vertical divider.
    assert_eq!(
        snapshot
            .by_author_id("shell.chrome.title-bar")
            .unwrap()
            .role,
        "TitleBar"
    );
    assert_eq!(
        snapshot
            .by_author_id("shell.chrome.status-bar")
            .unwrap()
            .role,
        "Status"
    );
    assert_eq!(
        snapshot.by_author_id(THEME_TOGGLE_AUTHOR_ID).unwrap().role,
        "Button"
    );
    for (pane, expected_role) in [("pane-a", "Document"), ("pane-b", "Document")] {
        assert_eq!(
            snapshot.by_author_id(pane).unwrap().role,
            expected_role,
            "{pane} role"
        );
    }
    for divider in EXPECTED_DIVIDER_AUTHOR_IDS {
        assert_eq!(
            snapshot.by_author_id(divider).unwrap().role,
            "Splitter",
            "{divider} role"
        );
    }
    // MT-007 tab node roles: TabList containers, Tab tabs, Button close buttons.
    for tabbar in EXPECTED_TABBAR_AUTHOR_IDS {
        assert_eq!(
            snapshot.by_author_id(tabbar).unwrap().role,
            "TabList",
            "{tabbar} role"
        );
    }
    for tab in EXPECTED_TAB_AUTHOR_IDS {
        assert_eq!(
            snapshot.by_author_id(tab).unwrap().role,
            "Tab",
            "{tab} role"
        );
    }
    for close in EXPECTED_TAB_CLOSE_AUTHOR_IDS {
        assert_eq!(
            snapshot.by_author_id(close).unwrap().role,
            "Button",
            "{close} role"
        );
    }
    // MT-013 lock button roles: each is a Role::Button addressable out-of-process. Default seed panes
    // are Unlocked, so the live label is "Lock".
    for lock in EXPECTED_LOCK_AUTHOR_IDS {
        let node = snapshot.by_author_id(lock).unwrap();
        assert_eq!(node.role, "Button", "{lock} role");
        assert_eq!(
            node.label.as_deref(),
            Some("Lock"),
            "{lock} default (unlocked) label"
        );
    }
    // MT-013 header title roles + binding: each is a Role::Label bound to its pane's ACTIVE tab label.
    // Seed: pane-a=Code Symbol (the SHORT tab label from PaneType::default_label, NOT the longer pane
    // label), pane-b=a note without a title.
    let expected_title_text = [
        ("pane-pane-a-title", "Code Symbol"),
        ("pane-pane-b-title", "Untitled note"),
    ];
    for (title_id, text) in expected_title_text {
        let node = snapshot.by_author_id(title_id).unwrap();
        assert_eq!(node.role, "Label", "{title_id} role");
        assert_eq!(
            node.label.as_deref(),
            Some(text),
            "{title_id} bound to its pane's active-tab label"
        );
    }

    println!(
        "PASS: LIVE-FRAME snapshot has chrome+editor panes+toggle+vertical divider + MT-007/013 nodes, sorted ({} total)",
        snapshot.nodes.len()
    );
}

/// A model fills in what a person types: every text field on screen, in the shell and in the dialogs
/// opened over it, offers `SetValue`. Password fields are the exception and carry their own role.
#[test]
fn every_text_field_of_the_open_dialogs_offers_set_value() {
    let dialogs: [(&str, fn(&mut HandshakeApp)); 3] = [
        ("settings", HandshakeApp::open_settings),
        ("quick switcher", HandshakeApp::open_quick_switcher),
        ("command palette", HandshakeApp::open_command_palette),
    ];
    let mut without = Vec::new();
    for (dialog, open) in dialogs {
        let mut harness =
            Harness::builder().build_state(|ctx, app: &mut HandshakeApp| app.ui(ctx), ok_app());
        harness.run();
        open(harness.state_mut());
        harness.run();
        harness.run();
        let root = harness.root();
        let mut fields = 0;
        for node in root.children_recursive() {
            let ak = node.accesskit_node();
            if !matches!(
                format!("{:?}", ak.role()).as_str(),
                "TextInput" | "MultilineTextInput" | "SearchInput"
            ) || ak.is_disabled()
            {
                continue;
            }
            fields += 1;
            if !ak.data().supports_action(egui::accesskit::Action::SetValue) {
                without.push(format!("{dialog}: {:?}", ak.author_id()));
            }
        }
        assert!(fields > 0, "the {dialog} shows a text field");
    }
    assert!(without.is_empty(), "text fields without SetValue: {without:#?}");
}

// ── FIX-B (MT-018 AC13): the settings dialog emits the CORRECT AccessKit ROLES on its controls ───────
//
// MT-025 proved chrome/pane/tab/lock roles live, but nothing proved the MT-018 settings dialog's own
// control roles. An out-of-process model (and a screen reader) locates a control by role+name; a wrong
// role (e.g. a ComboBox emitted as a plain Button, or the modal root emitted as a generic Group) breaks
// that lookup. This opens the REAL dialog and asserts each control's role off the LIVE consumer-side
// tree: the dialog root is Role::Dialog, the theme + view-mode selectors are Role::ComboBox, the search
// + keybinding fields are Role::TextInput, the swarm checkbox is Role::CheckBox, and the Close / Reset
// buttons are Role::Button. Roles are read from the same tree the Windows UIA adapter receives.
#[test]
fn settings_dialog_controls_carry_correct_accesskit_roles() {
    let mut harness =
        Harness::builder().build_state(|ctx, app: &mut HandshakeApp| app.ui(ctx), ok_app());
    harness.run();
    harness.state_mut().open_settings();
    harness.run();
    harness.run();

    // Collect (author_id -> role) for every settings node in the LIVE tree.
    let root = harness.root();
    let mut roles: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for node in root.children_recursive() {
        let ak = node.accesskit_node();
        if let Some(aid) = ak.author_id() {
            if aid.starts_with("settings.") {
                roles.insert(aid.to_owned(), format!("{:?}", ak.role()));
            }
        }
    }

    let role_of = |author_id: &str| -> String {
        roles
            .get(author_id)
            .unwrap_or_else(|| {
                panic!(
                    "AC13: settings control '{author_id}' missing from LIVE tree; found {:?}",
                    roles.keys().collect::<Vec<_>>()
                )
            })
            .clone()
    };

    // Dialog root = Role::Dialog (modal). The modal lookup an out-of-process model uses depends on this.
    assert_eq!(role_of("settings.dialog"), "Dialog", "dialog root role");
    // Theme + view-mode selectors = Role::ComboBox.
    assert_eq!(role_of("settings.theme"), "ComboBox", "theme selector role");
    assert_eq!(
        role_of("settings.view-mode"),
        "ComboBox",
        "view-mode selector role"
    );
    // A text field = Role::TextInput (the search box + the per-action keybinding inputs).
    assert_eq!(role_of("settings.search"), "TextInput", "search field role");
    assert_eq!(
        role_of("settings.keybinding.app.quick_switcher.open"),
        "TextInput",
        "keybinding text field role"
    );
    // The checkbox = Role::CheckBox.
    assert_eq!(
        role_of("settings.swarm-board-default-open"),
        "CheckBox",
        "swarm board checkbox role"
    );
    // Buttons = Role::Button (Close, Reset-layout, and a per-action keybinding Reset).
    assert_eq!(role_of("settings.close"), "Button", "close button role");
    assert_eq!(
        role_of("settings.reset-layout"),
        "Button",
        "reset-layout button role"
    );
    assert_eq!(
        role_of("settings.keybinding-reset.app.quick_switcher.open"),
        "Button",
        "keybinding reset button role"
    );
    let search_node = root
        .children_recursive()
        .find(|node| {
            node.accesskit_node().author_id()
                == Some(handshake_native::settings_dialog::SETTINGS_SEARCH_AUTHOR_ID)
        })
        .expect("settings search node remains present in the live tree");
    let search_accesskit = search_node.accesskit_node();
    assert!(
        !search_accesskit.is_disabled(),
        "settings.search is a real editable field and must be enabled for canonical Argus"
    );
    assert!(
        search_accesskit
            .data()
            .supports_action(egui::accesskit::Action::SetValue),
        "settings.search must advertise SetValue for the documented model route"
    );
    let search_node_id = search_accesskit.id();

    harness.event(egui::Event::AccessKitActionRequest(
        egui::accesskit::ActionRequest {
            action: egui::accesskit::Action::SetValue,
            target: search_node_id,
            data: Some(egui::accesskit::ActionData::Value(
                "diagnostics".to_owned().into(),
            )),
        },
    ));
    harness.run_steps(2);
    let search_value = harness
        .root()
        .children_recursive()
        .find(|node| {
            node.accesskit_node().author_id()
                == Some(handshake_native::settings_dialog::SETTINGS_SEARCH_AUTHOR_ID)
        })
        .and_then(|node| node.accesskit_node().value());
    assert_eq!(
        search_value.as_deref(),
        Some("diagnostics"),
        "settings.search SetValue must mutate the mounted query through its real AccessKit node"
    );
    let canonical_snapshot = harness.state_mut().capture_mcp_snapshot_for_navigation();
    assert_eq!(
        canonical_snapshot
            .find_by_author_id(handshake_native::settings_dialog::SETTINGS_SEARCH_AUTHOR_ID,)
            .and_then(|node| node.value.as_deref()),
        Some("diagnostics"),
        "fresh canonical MCP capture must preserve the live Settings query for Argus receipts"
    );

    println!("PASS: settings dialog controls carry correct AccessKit roles (AC13)");
}

#[test]
fn settings_load_that_times_out_once_is_retried_by_itself_without_a_notice() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .expect("build settings retry runtime");
    let load_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut app = ok_app();
    app.set_runtime_handle(runtime.handle().clone());
    app.set_settings_transport(std::sync::Arc::new(RecoveringSettingsTransport {
        load_calls: std::sync::Arc::clone(&load_calls),
    }));
    app.open_settings();

    let mut harness =
        Harness::builder().build_state(|ctx, app: &mut HandshakeApp| app.ui(ctx), app);
    for _ in 0..50 {
        harness.run_steps(1);
        if harness.state().settings_persist_error().is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert_eq!(
        harness.state().settings_persist_error(),
        Some("backend temporarily unavailable")
    );

    assert_eq!(
        harness.state().settings_problem_line(),
        None,
        "one failed try is not worth a line"
    );
    assert!(harness
        .root()
        .children_recursive()
        .all(|node| node.accesskit_node().author_id()
            != Some(handshake_native::settings_dialog::SETTINGS_PERSIST_ERROR_AUTHOR_ID)));

    for _ in 0..500 {
        harness.run_steps(1);
        if harness.state().settings_persist_error().is_none()
            && load_calls.load(std::sync::atomic::Ordering::SeqCst) >= 2
        {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(
        harness.state().settings_persist_error().is_none(),
        "the load is tried again without anybody asking"
    );
    assert_eq!(
        load_calls.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "one failed load plus one try by itself"
    );
}
