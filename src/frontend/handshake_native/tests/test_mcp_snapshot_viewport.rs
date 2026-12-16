//! WP-KERNEL-012 MT-121 — the MCP navigation snapshot publishes VIEWPORT-RELATIVE bounds.
//! WP-KERNEL-012 MT-135 — and it publishes the memory-backed popups that are actually open.
//!
//! ## MT-135 (the second defect, fixed here)
//!
//! MT-121 sized the capture viewport, which fixed coordinates only. The capture pass still ran on a
//! brand-new `egui::Context` whose `egui::Memory` was empty, and popup open state lives in exactly
//! that memory — so a context menu the operator could see was absent from the published snapshot and
//! a model driving Argus could not see, target, or steer it. `refresh_mcp_snapshot` now projects the
//! live context's single open-popup entry (id + anchor position) into the capture context via
//! `accessibility::popup_projection`. The MT-121 known-gap witness below is inverted accordingly, and
//! the `mt135_*` tests add the positive bounds proof, the closed-menu negative proof, and the manual
//! self-consistency check.
//!
//! ## The defect these tests exist to keep out
//!
//! `HandshakeApp::refresh_mcp_snapshot` renders the model-vision capture pass on an ISOLATED
//! `egui::Context`. It used to run that pass with `egui::RawInput::default()`, whose `screen_rect` is
//! `None`; egui then substitutes a synthetic 10000x10000 viewport
//! (`egui-0.33.3/src/input_state/mod.rs:368`). Every `UiNodeBounds` published through `argus.inspect`
//! was therefore measured against a window that does not exist — a model asked whether a control is
//! clipped, overlapping, or off-pane got a confidently wrong answer, and any HBR-VIS geometry gate
//! built on those coordinates was a false-proof generator.
//!
//! ## Why these assertions cannot pass under the old behaviour (AC-121-2, anti-vacuity)
//!
//! Every assertion here is anchored to the DECLARED viewport that the snapshot itself publishes, and
//! the live-window case pins that viewport to the harness window size. Restore the unsized context and
//! the shell's right/bottom-docked chrome lays out near x=10000/y=10000, which is decisively outside a
//! 1400x900 window — `bounds_outside_declared_viewport` reports every escapee by id. There is no
//! configuration of the pre-fix code in which these tests are silently satisfied.

use egui_kittest::kittest::{NodeT, Queryable};
use egui_kittest::Harness;
use handshake_native::accessibility::{SnapshotViewport, UiTreeSnapshot, ViewportSource};
use handshake_native::app::{HandshakeApp, HealthDisplayState, SNAPSHOT_FALLBACK_VIEWPORT};
use handshake_native::backend_client::HealthInfo;
use handshake_native::manual_content_editors::{
    editors_manual_section, AGENT_TOOL_REFERENCE_HEADING,
};

/// The harness window size. Deliberately far below egui's 10000pt unsized default so an unsized
/// capture cannot accidentally satisfy containment.
const HARNESS_W: f32 = 1400.0;
const HARNESS_H: f32 = 900.0;

/// A real, always-mounted shell chrome control with a stable `author_id` — the named surface used for
/// the PT-121-3 published-vs-rendered comparison.
const THEME_TOGGLE_AUTHOR_ID: &str = "shell.chrome.theme-toggle";

/// A pane-header context-menu leaf. Reachable only through a pointer secondary click, so it lives in
/// `egui::Memory` on the LIVE context — the AC-121-4 witness surface.
const PANE_POP_OUT_AUTHOR_ID: &str = "ctx-menu.pane.pop_out";

fn ok_app() -> HandshakeApp {
    HandshakeApp::with_health(HealthDisplayState::Ok(HealthInfo {
        status: "ok".to_string(),
        db_status: "ok".to_string(),
        migration_version: Some(1),
    }))
}

/// The live shell driven through egui_kittest at a KNOWN window size. `Harness` sets
/// `RawInput::screen_rect` from `with_size`, so `HandshakeApp::frame_ctx` (captured on the first
/// `ui()` pass) carries a real, non-default viewport — the production-equivalent live-window case.
fn shell_harness<'a>() -> Harness<'a, HandshakeApp> {
    let mut harness = Harness::builder()
        .with_size(egui::vec2(HARNESS_W, HARNESS_H))
        .build_state(|ctx, app: &mut HandshakeApp| app.ui(ctx), ok_app());
    harness.run();
    harness
}

/// Every node whose published bounds ORIGIN falls outside the snapshot's own declared viewport,
/// rendered as a readable one-line report per escapee.
///
/// Containment is tested on the origin rather than the full rect because a legitimately clipped child
/// of a scroll area may extend past the visible edge while still being a correct viewport-relative
/// measurement. An UNSIZED capture fails this anyway: its widgets do not merely overhang the edge,
/// their origins are placed thousands of points beyond the window.
fn bounds_outside_declared_viewport(
    snapshot: &UiTreeSnapshot,
    viewport: &SnapshotViewport,
) -> Vec<String> {
    snapshot
        .iter_nodes()
        .filter_map(|node| node.bounds.map(|bounds| (node, bounds)))
        .filter(|(_, bounds)| !viewport.contains_origin(bounds))
        .map(|(node, bounds)| {
            format!(
                "  id={} role={} bounds=(x={:.3}, y={:.3}, w={:.3}, h={:.3})",
                node.id, node.role, bounds.x, bounds.y, bounds.w, bounds.h
            )
        })
        .collect()
}

/// The bounds the REAL rendered frame carries for `author_id`, read straight off the harness's live
/// AccessKit tree (the same tree the platform UIA adapter receives). This is the frame the operator
/// sees — not a second capture pass — so comparing it to the published snapshot is a true
/// published-vs-rendered check.
fn rendered_frame_bounds(
    harness: &Harness<'_, HandshakeApp>,
    author_id: &str,
) -> Option<egui::accesskit::Rect> {
    harness
        .root()
        .children_recursive()
        .find(|node| node.accesskit_node().author_id() == Some(author_id))
        // `raw_bounds` is the node's OWN untransformed rect — exactly the value
        // `accessibility::snapshot::leaf_node` reads via `accesskit::Node::bounds`, so the two sides of
        // this comparison are the same measurement taken from two different frames.
        .and_then(|node| node.accesskit_node().raw_bounds())
}

/// PT-121-1 — bounds published through the MCP snapshot lie inside the viewport the snapshot declares,
/// and that viewport is the LIVE window rather than egui's unsized default.
#[test]
fn mt121_published_bounds_lie_within_the_declared_live_viewport() {
    let mut harness = shell_harness();
    let snapshot = harness.state_mut().capture_mcp_snapshot_for_navigation();

    let viewport = snapshot.viewport.expect(
        "the MCP capture path always declares the viewport its bounds were laid out against",
    );
    assert_eq!(
        viewport.source,
        ViewportSource::LiveWindow,
        "a shell that has rendered a frame measures the live window, not a fallback: {viewport:?}"
    );
    assert_eq!(
        (viewport.w, viewport.h),
        (HARNESS_W, HARNESS_H),
        "the declared viewport is the live window size, not egui's 10000x10000 unsized default: {viewport:?}"
    );

    let escapees = bounds_outside_declared_viewport(&snapshot, &viewport);
    assert!(
        escapees.is_empty(),
        "{} of {} published nodes carry bounds outside the declared {}x{} viewport — the snapshot is \
describing a window that does not exist:\n{}",
        escapees.len(),
        snapshot.widget_count,
        viewport.w,
        viewport.h,
        escapees.join("\n")
    );
}

/// PT-121-3 — for one real, named surface, the bounds published to models MATCH the bounds in the
/// rendered frame. This is the assertion that would have caught the MT-119 PT-119-3 false positive
/// (an inspect-tree right edge of 2605px inside a 2560px window while the GPU frame showed the control
/// comfortably inside its pane).
#[test]
fn mt121_published_bounds_match_the_rendered_frame_for_a_real_surface() {
    let mut harness = shell_harness();
    let rendered = rendered_frame_bounds(&harness, THEME_TOGGLE_AUTHOR_ID)
        .expect("the theme toggle is mounted in the live rendered frame");

    let snapshot = harness.state_mut().capture_mcp_snapshot_for_navigation();
    let viewport = snapshot.viewport.expect("declared viewport");
    let node = snapshot
        .find_unique_by_author_id(THEME_TOGGLE_AUTHOR_ID)
        .expect("the theme toggle is uniquely addressable in the published snapshot");
    let published = node
        .bounds
        .expect("a mounted interactive control publishes bounds");

    assert!(
        viewport.contains_rect(&published),
        "published theme-toggle rect {published:?} must lie wholly inside the declared viewport \
{viewport:?}"
    );

    // Same window, same layout inputs, so the published rect must reproduce the rendered rect. The
    // tolerance covers egui's UI-grid rounding only, not a different layout.
    let tolerance = 1.0_f32;
    let rendered_x = rendered.x0 as f32;
    let rendered_y = rendered.y0 as f32;
    let rendered_w = (rendered.x1 - rendered.x0) as f32;
    let rendered_h = (rendered.y1 - rendered.y0) as f32;
    let deltas = [
        ("x", published.x, rendered_x),
        ("y", published.y, rendered_y),
        ("w", published.w, rendered_w),
        ("h", published.h, rendered_h),
    ];
    let mismatches: Vec<String> = deltas
        .iter()
        .filter(|(_, published, rendered)| (published - rendered).abs() > tolerance)
        .map(|(axis, published, rendered)| {
            format!("{axis}: published={published:.3} rendered={rendered:.3}")
        })
        .collect();
    assert!(
        mismatches.is_empty(),
        "published bounds must describe the rendered frame for '{THEME_TOGGLE_AUTHOR_ID}'.\n  \
published=(x={:.3}, y={:.3}, w={:.3}, h={:.3})\n  rendered=(x={rendered_x:.3}, y={rendered_y:.3}, \
w={rendered_w:.3}, h={rendered_h:.3})\n  mismatched: {}",
        published.x,
        published.y,
        published.w,
        published.h,
        mismatches.join(", ")
    );

    // Evidence line for the MT-121 before/after record (visible with --nocapture).
    println!(
        "MT-121 PT-121-3 viewport={:?} source={:?} published=(x={:.3}, y={:.3}, w={:.3}, h={:.3}) \
rendered=(x={rendered_x:.3}, y={rendered_y:.3}, w={rendered_w:.3}, h={rendered_h:.3})",
        (viewport.w, viewport.h),
        viewport.source,
        published.x,
        published.y,
        published.w,
        published.h
    );
}

/// AC-121-1 — with no live window viewport available, the capture uses the shell's DECLARED default
/// window size and says so. It must never silently fall through to egui's 10000x10000 default.
#[test]
fn mt121_headless_capture_declares_the_documented_fallback_viewport() {
    let mut app = ok_app();
    let snapshot = app.capture_mcp_snapshot_for_navigation();

    let viewport = snapshot
        .viewport
        .expect("a headless capture still declares its viewport");
    assert_eq!(
        viewport.source,
        ViewportSource::DeclaredFallback,
        "a capture with no live window must report the fallback honestly: {viewport:?}"
    );
    assert_eq!(
        (viewport.w, viewport.h),
        (SNAPSHOT_FALLBACK_VIEWPORT.x, SNAPSHOT_FALLBACK_VIEWPORT.y),
        "the fallback is the shell's own declared default window size"
    );
    assert!(
        viewport.w < 10_000.0 && viewport.h < 10_000.0,
        "the fallback is never egui's unsized 10000x10000 viewport: {viewport:?}"
    );

    let escapees = bounds_outside_declared_viewport(&snapshot, &viewport);
    assert!(
        escapees.is_empty(),
        "{} of {} published nodes escape the declared fallback {}x{} viewport:\n{}",
        escapees.len(),
        snapshot.widget_count,
        viewport.w,
        viewport.h,
        escapees.join("\n")
    );
}

/// AC-121-4 / AC-135-1 — an `egui::Memory`-backed pane context menu that is OPEN in the live window is
/// published to models.
///
/// ## History (why this test reads as an inversion)
///
/// MT-121 sized the capture viewport, which fixed COORDINATES only. `RawInput::screen_rect` feeds
/// `InputState`, not `Memory`: popup/context-menu open state lives in the LIVE context's `Memory`, and
/// the capture pass builds a brand-new `egui::Context` that starts with an empty one. Under MT-121 this
/// test therefore asserted the DEFECT — the pane menu was present in the rendered frame and absent from
/// the published snapshot — and it was left in the suite as a known-gap witness.
///
/// **WP-KERNEL-012 MT-135 repaired that defect** by projecting the live context's open-popup memory
/// state (id + anchor position) into the capture context in
/// `HandshakeApp::refresh_mcp_snapshot`, via `accessibility::popup_projection`. The assertion below is
/// the INVERSION: the menu must now be visible to the capture pass. It no longer documents the defect
/// as expected behaviour, and the test was renamed from
/// `mt121_memory_backed_context_menu_remains_invisible_to_the_sized_capture_pass` (MT-135 remediation
/// R-135-3) so the name matches what it asserts.
#[test]
fn mt135_memory_backed_context_menu_is_visible_to_the_sized_capture_pass() {
    let mut harness = shell_harness();
    harness.get_by_label("Pane header pane-a").click_secondary();
    harness.run();
    harness.run();

    let live_leaf_present = harness
        .root()
        .children_recursive()
        .any(|node| node.accesskit_node().author_id() == Some(PANE_POP_OUT_AUTHOR_ID));
    assert!(
        live_leaf_present,
        "precondition: the pointer-opened pane menu IS in the live rendered frame"
    );

    let snapshot = harness.state_mut().capture_mcp_snapshot_for_navigation();
    let viewport = snapshot.viewport.expect("declared viewport");
    assert_eq!(
        viewport.source,
        ViewportSource::LiveWindow,
        "the capture pass is sized from the live window: {viewport:?}"
    );
    assert!(
        snapshot.find_by_author_id(PANE_POP_OUT_AUTHOR_ID).is_some(),
        "AC-135-1: '{PANE_POP_OUT_AUTHOR_ID}' is open in the live rendered frame, so it MUST appear in \
the published MCP snapshot. If this fails, the MT-135 open-popup projection into the capture context \
has regressed and models are blind to context menus again."
    );
    println!(
        "MT-135 AC-135-1 sized capture viewport={:?} source={:?}; memory-backed leaf \
'{PANE_POP_OUT_AUTHOR_ID}' live=true published=true (fresh-context popup defect repaired by MT-135)",
        (viewport.w, viewport.h),
        viewport.source
    );
}

/// PT-135-2 / AC-135-3 — the projected context menu is not merely PRESENT, it is published with the
/// SAME bounds the rendered frame carries, and those bounds lie inside the declared viewport.
///
/// This is the assertion that keeps the projection honest against the MT-121 coordinate contract: a
/// projection that re-opened the popup without its stored anchor position, or that imported live
/// focus/scroll state and shifted layout, would put the menu somewhere the operator's window does not
/// show it — a worse falsehood than not publishing it at all.
#[test]
fn mt135_projected_context_menu_bounds_match_the_rendered_frame_inside_the_viewport() {
    let mut harness = shell_harness();
    harness.get_by_label("Pane header pane-a").click_secondary();
    harness.run();
    harness.run();

    let rendered = rendered_frame_bounds(&harness, PANE_POP_OUT_AUTHOR_ID)
        .expect("precondition: the pointer-opened pane menu leaf is in the live rendered frame");

    let snapshot = harness.state_mut().capture_mcp_snapshot_for_navigation();
    let viewport = snapshot.viewport.expect("declared viewport");
    let node = snapshot
        .find_unique_by_author_id(PANE_POP_OUT_AUTHOR_ID)
        .expect(
            "AC-135-1: the open pane menu leaf is uniquely addressable in the published snapshot",
        );
    let published = node
        .bounds
        .expect("a projected, mounted menu item publishes bounds");

    assert!(
        viewport.contains_rect(&published),
        "AC-135-3: published pane-menu rect {published:?} must lie wholly inside the declared viewport \
{viewport:?}"
    );

    let tolerance = 1.0_f32;
    let rendered_x = rendered.x0 as f32;
    let rendered_y = rendered.y0 as f32;
    let rendered_w = (rendered.x1 - rendered.x0) as f32;
    let rendered_h = (rendered.y1 - rendered.y0) as f32;
    let deltas = [
        ("x", published.x, rendered_x),
        ("y", published.y, rendered_y),
        ("w", published.w, rendered_w),
        ("h", published.h, rendered_h),
    ];
    let mismatches: Vec<String> = deltas
        .iter()
        .filter(|(_, published, rendered)| (published - rendered).abs() > tolerance)
        .map(|(axis, published, rendered)| {
            format!("{axis}: published={published:.3} rendered={rendered:.3}")
        })
        .collect();
    assert!(
        mismatches.is_empty(),
        "AC-135-3: published bounds must describe the rendered frame for \
'{PANE_POP_OUT_AUTHOR_ID}'.\n  published=(x={:.3}, y={:.3}, w={:.3}, h={:.3})\n  \
rendered=(x={rendered_x:.3}, y={rendered_y:.3}, w={rendered_w:.3}, h={rendered_h:.3})\n  \
mismatched: {}",
        published.x,
        published.y,
        published.w,
        published.h,
        mismatches.join(", ")
    );

    // The whole-tree containment guard must still hold with a menu projected into the capture pass —
    // the projection must not push any node outside the declared viewport (MT-121 regression guard).
    let escapees = bounds_outside_declared_viewport(&snapshot, &viewport);
    assert!(
        escapees.is_empty(),
        "AC-135-3: {} of {} published nodes escape the declared {}x{} viewport while a context menu is \
projected:\n{}",
        escapees.len(),
        snapshot.widget_count,
        viewport.w,
        viewport.h,
        escapees.join("\n")
    );

    println!(
        "MT-135 PT-135-2 viewport={:?} source={:?} published=(x={:.3}, y={:.3}, w={:.3}, h={:.3}) \
rendered=(x={rendered_x:.3}, y={rendered_y:.3}, w={rendered_w:.3}, h={rendered_h:.3})",
        (viewport.w, viewport.h),
        viewport.source,
        published.x,
        published.y,
        published.w,
        published.h
    );
}

/// PT-135-3 / AC-135-5 — NEGATIVE PROOF. A context menu that is CLOSED must stay absent from the
/// snapshot.
///
/// Two closed states are checked, because they fail differently:
/// 1. never opened — a projection that unconditionally forced menus open would publish it here;
/// 2. opened and then dismissed with Escape — a projection that latched the open state, or that copied
///    a stale `egui::Memory` entry, would keep publishing a menu the operator already dismissed and
///    models would act on a surface that is not on screen.
#[test]
fn mt135_closed_context_menu_is_absent_from_the_published_snapshot() {
    let mut harness = shell_harness();

    let never_opened = harness.state_mut().capture_mcp_snapshot_for_navigation();
    assert!(
        never_opened
            .find_by_author_id(PANE_POP_OUT_AUTHOR_ID)
            .is_none(),
        "AC-135-5: a context menu that was never opened must not appear in the published snapshot"
    );

    harness.get_by_label("Pane header pane-a").click_secondary();
    harness.run();
    harness.run();
    let while_open = harness.state_mut().capture_mcp_snapshot_for_navigation();
    assert!(
        while_open
            .find_by_author_id(PANE_POP_OUT_AUTHOR_ID)
            .is_some(),
        "precondition for the dismissal half of this proof: the OPEN menu is published"
    );

    harness.key_press(egui::Key::Escape);
    harness.run();
    harness.run();

    let live_leaf_present = harness
        .root()
        .children_recursive()
        .any(|node| node.accesskit_node().author_id() == Some(PANE_POP_OUT_AUTHOR_ID));
    assert!(
        !live_leaf_present,
        "precondition: Escape dismissed the menu in the LIVE rendered frame"
    );

    let after_dismiss = harness.state_mut().capture_mcp_snapshot_for_navigation();
    assert!(
        after_dismiss
            .find_by_author_id(PANE_POP_OUT_AUTHOR_ID)
            .is_none(),
        "AC-135-5: a dismissed context menu must disappear from the published snapshot — the \
projection must track the live open/closed state, not latch it"
    );
    println!(
        "MT-135 PT-135-3 '{PANE_POP_OUT_AUTHOR_ID}' published: never_opened=false while_open=true \
after_escape=false"
    );
}

/// MT-135 UserManual self-consistency — the in-product Agent Tool Reference must describe the
/// capture pass's REAL context-menu visibility, proven in the same test run rather than asserted
/// against prose alone.
///
/// The manual previously told models that "pointer-opened context menus and other egui::Memory-backed
/// popups ... remain absent from the capture pass". That sentence was true under MT-121 and is false
/// now; a manual that keeps it would send models looking for a capture gap that no longer exists. This
/// test drives the live shell to establish the runtime truth (menu open => published, dismissed =>
/// absent) and only then checks that the manual states that same truth.
#[test]
fn mt135_manual_agent_tool_reference_matches_capture_pass_truth() {
    // 1. Runtime truth, taken from the live shell.
    let mut harness = shell_harness();
    harness.get_by_label("Pane header pane-a").click_secondary();
    harness.run();
    harness.run();
    let open_menu_is_published = harness
        .state_mut()
        .capture_mcp_snapshot_for_navigation()
        .find_by_author_id(PANE_POP_OUT_AUTHOR_ID)
        .is_some();
    harness.key_press(egui::Key::Escape);
    harness.run();
    harness.run();
    let closed_menu_is_published = harness
        .state_mut()
        .capture_mcp_snapshot_for_navigation()
        .find_by_author_id(PANE_POP_OUT_AUTHOR_ID)
        .is_some();
    assert!(
        open_menu_is_published && !closed_menu_is_published,
        "code truth for this test: open menu published={open_menu_is_published}, \
closed menu published={closed_menu_is_published}"
    );

    // 2. The manual entry a no-context model reads must state that same truth.
    let section = editors_manual_section();
    let body = section
        .topics
        .iter()
        .find(|topic| topic.heading == AGENT_TOOL_REFERENCE_HEADING)
        .map(|topic| topic.body.clone())
        .expect("the editors manual section carries the Agent Tool Reference topic");

    assert!(
        !body.contains("remain absent from the capture pass"),
        "the manual still documents the MT-121-era defect (context menus absent from the capture \
pass) while the runtime publishes them — a no-context model would be told to expect a gap that no \
longer exists"
    );
    for required in [
        "ctx-menu.surface.",
        "argus.click",
        "MT-135",
        "CLOSED or dismissed menu is absent",
    ] {
        assert!(
            body.contains(required),
            "the Agent Tool Reference must state '{required}' so a no-context model knows how to \
address an open menu and how to read its absence"
        );
    }
}

/// AC-121-1 — a repeated headless capture keeps reporting `DeclaredFallback`. The capture pass must not
/// adopt its own throwaway context as the "live" frame context and then re-publish that fallback as if
/// it had been measured from a window.
#[test]
fn mt121_repeat_headless_capture_does_not_launder_the_fallback_into_a_live_claim() {
    let mut app = ok_app();
    let _first = app.capture_mcp_snapshot_for_navigation();
    let second = app.capture_mcp_snapshot_for_navigation();

    let viewport = second.viewport.expect("declared viewport");
    assert_eq!(
        viewport.source,
        ViewportSource::DeclaredFallback,
        "the snapshot context is not a window and must never be reported as one: {viewport:?}"
    );
}

/// `(author_id, role)` -> occurrence count, read off the harness's LIVE AccessKit tree: the frame the
/// operator sees, not a second capture pass.
fn rendered_frame_identity(
    harness: &Harness<'_, HandshakeApp>,
) -> std::collections::BTreeMap<(String, String), usize> {
    let mut identity = std::collections::BTreeMap::new();
    for node in harness.root().children_recursive() {
        let accesskit = node.accesskit_node();
        if let Some(author_id) = accesskit.author_id() {
            *identity
                .entry((author_id.to_owned(), format!("{:?}", accesskit.role())))
                .or_insert(0) += 1;
        }
    }
    identity
}

/// True for a published-only Argus completion OBSERVER declaration: a node the snapshot path appends
/// after collecting the capture pass's AccessKit tree (`HandshakeApp::project_mt0xx_*_completion`),
/// never a widget of any frame. Recognised by its construction, not by a list of ids: a direct child
/// of the snapshot root, role `Status`, no bounds, no children, and a `node_id` derived from its own
/// author_id (`egui::Id::new(author_id).value()`).
fn is_published_only_observer(node: &handshake_native::accessibility::UiTreeNode) -> bool {
    node.role == "Status"
        && node.bounds.is_none()
        && node.children.is_empty()
        && node
            .author_id
            .as_deref()
            .is_some_and(|author_id| node.node_id == egui::Id::new(author_id).value())
}

/// `(author_id, role)` -> occurrence count of the published MCP snapshot. `UiTreeNode::role` is the
/// same `{:?}` rendering of the AccessKit role (`accessibility::snapshot::leaf_node`).
///
/// A direct child of the snapshot root that has the published-only observer construction
/// ([`is_published_only_observer`]) AND has no counterpart anywhere in the live rendered frame is an
/// appended observer declaration rather than a widget; it is left out of the multiset and returned
/// separately. A node of that shape that IS rendered (for example an always-mounted status widget) is
/// compared like every other node.
fn published_identity(
    snapshot: &UiTreeSnapshot,
    rendered: &std::collections::BTreeMap<(String, String), usize>,
) -> (
    std::collections::BTreeMap<(String, String), usize>,
    Vec<String>,
) {
    let observers: Vec<String> = snapshot
        .root
        .children
        .iter()
        .filter(|node| is_published_only_observer(node))
        .filter_map(|node| node.author_id.clone())
        .filter(|author_id| !rendered.keys().any(|(id, _)| id == author_id))
        .collect();
    let mut identity = std::collections::BTreeMap::new();
    for node in snapshot.iter_nodes() {
        let Some(author_id) = node.author_id.as_ref() else {
            continue;
        };
        if is_published_only_observer(node) && observers.contains(author_id) {
            continue;
        }
        *identity
            .entry((author_id.clone(), node.role.clone()))
            .or_insert(0) += 1;
    }
    (identity, observers)
}

/// Human-readable difference between two identity multisets (empty when equal).
fn identity_difference(
    published: &std::collections::BTreeMap<(String, String), usize>,
    rendered: &std::collections::BTreeMap<(String, String), usize>,
) -> Vec<String> {
    let keys: std::collections::BTreeSet<&(String, String)> =
        published.keys().chain(rendered.keys()).collect();
    keys.into_iter()
        .filter_map(|key| {
            let p = published.get(key).copied().unwrap_or(0);
            let r = rendered.get(key).copied().unwrap_or(0);
            (p != r).then(|| format!("  {} role={} published={p} rendered={r}", key.0, key.1))
        })
        .collect()
}

/// MT-121 FAIL_V4 B1 (AC-121-3) — the published tree IDENTITY is the live frame's identity.
///
/// Sizing the capture pass changed the published author_id set relative to the pre-fix 10000pt tree:
/// at 1400x900 the rich-editor toolbar's width-responsive overflow
/// (`rich_editor/formatting/toolbar.rs`) collapses 11 `toolbar-btn-*` buttons into
/// `toolbar-btn-overflow`, exactly as the real window does. That delta is the CORRECT result - the
/// pre-fix tree described controls the operator's window does not show. The contract this guard
/// enforces is therefore "published identity == the live rendered frame's identity", not "published
/// identity == the pre-fix tree": every `(author_id, role)` pair, with its multiplicity, must be
/// identical on both sides. Restoring the unsized capture puts the 11 collapsed buttons back into the
/// published tree while the live frame still shows the overflow control, and this test fails.
///
/// Scope of the comparison: the snapshot's AccessKit-derived tree. The snapshot path also appends
/// published-only Argus completion observer declarations (`mt033.argus-action-completion` and
/// siblings) that belong to no rendered frame by design; a root-level node with exactly that
/// construction ([`is_published_only_observer`]) that has no rendered counterpart is excluded and
/// listed in the output. The class is bounds-less root-level `Status` nodes only, so it cannot hide a
/// laid-out control such as the toolbar buttons this guard is about.
#[test]
fn mt121_published_author_id_role_set_equals_the_live_rendered_frame() {
    let mut harness = shell_harness();
    let rendered = rendered_frame_identity(&harness);
    let snapshot = harness.state_mut().capture_mcp_snapshot_for_navigation();
    let (published, observers) = published_identity(&snapshot, &rendered);

    // Non-vacuity: the live frame really is the responsive (collapsed) toolbar state this guard is
    // about, and both sides carry a realistic population of stable ids.
    assert!(
        rendered.keys().any(|(id, _)| id == "toolbar-btn-overflow"),
        "precondition: at {HARNESS_W}x{HARNESS_H} the live rich-editor toolbar shows its overflow control"
    );
    assert!(
        rendered.len() >= 100 && published.len() >= 100,
        "precondition: both trees carry the shell's stable ids (rendered={}, published={})",
        rendered.len(),
        published.len()
    );

    let difference = identity_difference(&published, &rendered);
    assert!(
        difference.is_empty(),
        "the published (author_id, role) multiset must equal the live rendered frame's; {} \
differences:\n{}",
        difference.len(),
        difference.join("\n")
    );
    println!(
        "MT-121 B1 identity: rendered_pairs={} published_pairs={} differences=0 \
(toolbar-btn-overflow present on both sides); published-only observers excluded ({}): {observers:?}",
        rendered.len(),
        published.len(),
        observers.len()
    );
}

/// Every author_id that occurs exactly once in BOTH the live rendered frame and the published
/// snapshot and carries bounds on both sides, with the larger axis delta and a readable report.
fn published_vs_rendered_bounds(
    harness: &Harness<'_, HandshakeApp>,
    snapshot: &UiTreeSnapshot,
) -> Vec<(String, f32, String)> {
    let mut rendered: std::collections::HashMap<String, Vec<egui::accesskit::Rect>> =
        std::collections::HashMap::new();
    for node in harness.root().children_recursive() {
        let accesskit = node.accesskit_node();
        if let (Some(author_id), Some(bounds)) = (accesskit.author_id(), accesskit.raw_bounds()) {
            rendered
                .entry(author_id.to_owned())
                .or_default()
                .push(bounds);
        }
    }
    let mut compared = Vec::new();
    for node in snapshot.iter_nodes() {
        let (Some(author_id), Some(published)) = (node.author_id.as_ref(), node.bounds) else {
            continue;
        };
        if snapshot.author_id_match_count(author_id) != 1 {
            continue;
        }
        let Some([r]) = rendered.get(author_id).map(Vec::as_slice) else {
            continue;
        };
        let (rx, ry, rw, rh) = (
            r.x0 as f32,
            r.y0 as f32,
            (r.x1 - r.x0) as f32,
            (r.y1 - r.y0) as f32,
        );
        let delta = [
            (published.x - rx).abs(),
            (published.y - ry).abs(),
            (published.w - rw).abs(),
            (published.h - rh).abs(),
        ]
        .into_iter()
        .fold(0.0_f32, f32::max);
        compared.push((
            author_id.clone(),
            delta,
            format!(
                "  {author_id} max_delta={delta:.3} published=(x={:.3}, y={:.3}, w={:.3}, h={:.3}) \
rendered=(x={rx:.3}, y={ry:.3}, w={rw:.3}, h={rh:.3})",
                published.x, published.y, published.w, published.h
            ),
        ));
    }
    compared
}

/// MT-121 FAIL_V4 B2 (AC-121-4/5) — EVERY published bound matches the live rendered frame within 1pt,
/// at the given display scale.
///
/// Before the layout-memory projection (`accessibility::layout_projection`) the capture pass ran with
/// an empty `egui::Memory` and no display scale: the bottom-right anchored stash affordance
/// (`hsk.drawer.affordance`, an `egui::Area` whose anchor needs its remembered size) was published
/// 541pt from where it rendered, the Handpick header controls (`handpick.*`, inside a panel whose
/// height is remembered state) 9pt off, and at 1.25 the pixel grid drifted further. This guard
/// compares all ids, not one named control, so it fails if ANY published geometry leaves the frame.
fn assert_all_published_bounds_match_the_rendered_frame(pixels_per_point: f32) {
    let mut harness = Harness::builder()
        .with_size(egui::vec2(HARNESS_W, HARNESS_H))
        .with_pixels_per_point(pixels_per_point)
        .build_state(|ctx, app: &mut HandshakeApp| app.ui(ctx), ok_app());
    harness.run();
    let snapshot = harness.state_mut().capture_mcp_snapshot_for_navigation();
    let viewport = snapshot.viewport.expect("declared viewport");
    assert_eq!(viewport.source, ViewportSource::LiveWindow);

    let compared = published_vs_rendered_bounds(&harness, &snapshot);
    // Non-vacuity: the comparison covers the shell's population of stable ids, including the two
    // surfaces the validator measured off-frame.
    assert!(
        compared.len() >= 100,
        "only {} ids were comparable; the guard must cover the shell's stable ids",
        compared.len()
    );
    for required in [
        "hsk.drawer.affordance",
        "handpick.scopes",
        "handpick.notes.open",
    ] {
        assert!(
            compared.iter().any(|(id, _, _)| id == required),
            "'{required}' must be part of the published-vs-rendered comparison"
        );
    }

    let tolerance = 1.0_f32;
    let mut off: Vec<&(String, f32, String)> = compared
        .iter()
        .filter(|(_, delta, _)| *delta > tolerance)
        .collect();
    off.sort_by(|a, b| b.1.total_cmp(&a.1));
    assert!(
        off.is_empty(),
        "at pixels_per_point={pixels_per_point}, {} of {} published bounds are more than {tolerance}pt \
from the live rendered frame:\n{}",
        off.len(),
        compared.len(),
        off.iter().map(|(_, _, line)| line.as_str()).collect::<Vec<_>>().join("\n")
    );
    let worst = compared
        .iter()
        .map(|(_, delta, _)| *delta)
        .fold(0.0_f32, f32::max);
    println!(
        "MT-121 B2 ppp={pixels_per_point}: compared={} over_1pt=0 worst_delta={worst:.3}",
        compared.len()
    );
}

#[test]
fn mt121_all_published_bounds_match_the_rendered_frame_at_scale_1_0() {
    assert_all_published_bounds_match_the_rendered_frame(1.0);
}

#[test]
fn mt121_all_published_bounds_match_the_rendered_frame_at_scale_1_25() {
    assert_all_published_bounds_match_the_rendered_frame(1.25);
}

#[test]
fn mt121_all_published_bounds_match_the_rendered_frame_at_scale_1_5() {
    assert_all_published_bounds_match_the_rendered_frame(1.5);
}

/// MT-121 FAIL_V4 B1/B2 (AC-121-5) — the Agent Tool Reference COORDINATE CONTRACT states only what the
/// guards above prove. It must not claim pixel-for-pixel comparability with an `argus.screenshot`
/// frame (the screenshot is physical pixels; the proof is published-vs-rendered AccessKit bounds in
/// points), it must name the projected live inputs and the proven scales, and it must tell a
/// no-context model that width-responsive controls such as the rich-editor toolbar collapse into
/// `toolbar-btn-overflow` at real window sizes.
#[test]
fn mt121_manual_coordinate_contract_states_only_proven_claims() {
    let section = editors_manual_section();
    let body = section
        .topics
        .iter()
        .find(|topic| topic.heading == AGENT_TOOL_REFERENCE_HEADING)
        .map(|topic| topic.body.clone())
        .expect("the editors manual section carries the Agent Tool Reference topic");

    assert!(
        !body.contains("directly comparable to an argus.screenshot frame"),
        "the manual must not claim screenshot comparability that no proof establishes"
    );
    for required in [
        "COORDINATE CONTRACT (MT-121)",
        "pixels_per_point",
        "layout memory",
        "within 1 point",
        "1.0 and 1.25",
        "toolbar-btn-overflow",
        "toolbar-overflow-",
        "re-inspect",
    ] {
        assert!(
            body.contains(required),
            "the MT-121 coordinate contract must state '{required}'"
        );
    }
}
