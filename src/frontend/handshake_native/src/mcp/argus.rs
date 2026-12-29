//! The egui host's Argus window registry: `mcp_wire::argus` bound to egui.
//!
//! Method names, the registry, capture tickets and snapshot demand are shared with the Vulkan shell. What stays here is
//! egui's own: the effect tickets as widgets acknowledge them, and the output plugin that publishes detached viewports.

use std::sync::{atomic::Ordering, Arc};
use std::time::Instant;

use crate::mcp::host::EguiHost;
pub use mcp_wire::argus::{
    ArgusMethod, ArgusWindowListing, ACTION_RECEIPT_DURABILITY_TIMEOUT, ACTION_RECEIPT_TIMEOUT,
    ACTION_RECEIPT_TRANSPORT_MARGIN, ACTION_RECEIPT_TRANSPORT_TIMEOUT, ARGUS_CLICK_METHOD,
    ARGUS_INSPECT_METHOD, ARGUS_LIST_WINDOWS_METHOD, ARGUS_SCREENSHOT_METHOD, ARGUS_SET_VALUE_METHOD,
    ARGUS_SHOW_CONTEXT_MENU_METHOD, LEGACY_CLICK_METHOD, LEGACY_INSPECT_METHOD,
    LEGACY_SCREENSHOT_METHOD, LEGACY_SET_VALUE_METHOD, MAIN_WINDOW_ID,
};

pub type ArgusWindowDescriptor = mcp_wire::argus::ArgusWindowDescriptor<EguiHost>;
pub type WindowSnapshotRegistry = mcp_wire::argus::WindowSnapshotRegistry<EguiHost>;
pub(crate) type RegisteredWindow = mcp_wire::argus::RegisteredWindow<EguiHost>;
pub(crate) type WindowCaptureTicket = mcp_wire::argus::WindowCaptureTicket<EguiHost>;

#[cfg(test)]
use mcp_wire::argus::{SNAPSHOT_PASSES_PER_SECOND, SNAPSHOT_PASS_SPACING};
#[cfg(test)]
use std::{sync::Mutex, time::Duration};
#[cfg(test)]
type SnapshotDemand = mcp_wire::argus::SnapshotDemand<EguiHost>;

/// Admit only the actual root raw-input viewport. Unknown/child viewports never acquire a root
/// reservation or receive an injected event through this bridge.
pub(crate) fn register_action_effect(
    ctx: &egui::Context,
    viewport: egui::ViewportId,
    receipt_id: u64,
    author_id: &str,
    request: &egui::accesskit::ActionRequest,
    deadline: Instant,
) -> Option<Arc<action_port::ActionEffectTicket<EguiHost>>> {
    action_port::register_action_effect::<EguiHost>(ctx, viewport, receipt_id, author_id, request, deadline)
}

/// Signal the exact dispatched request only after the named production handler applies its effect.
/// A signal remains nonterminal until the channel observes a later completed live frame.
pub fn acknowledge_action_effect(ctx: &egui::Context, author_id: &str) {
    action_port::acknowledge_action_effect::<EguiHost>(ctx, author_id);
}

/// Opt in only after a click's applied host effect intentionally disables or removes its control.
pub(crate) fn acknowledge_action_effect_allow_target_transition(ctx: &egui::Context, author_id: &str) {
    action_port::acknowledge_action_effect_allow_target_transition::<EguiHost>(ctx, author_id);
}

/// A secret input has no observable value: its handler proves the mutation by the exact value it now owns.
pub(crate) fn acknowledge_secret_set_value(
    ctx: &egui::Context, author_id: &str, widget_id: egui::Id, owned_value: &str,
) {
    action_port::acknowledge_secret_set_value::<EguiHost>(ctx, author_id, widget_id.value(), owned_value);
}

/// Install the output plugin once per context.
pub(crate) fn install_output_plugin(windows: &WindowSnapshotRegistry, ctx: &egui::Context) {
    let key = egui::Id::new("argus.registered-window-output-installed");
    let install = ctx.data_mut(|d| { if d.get_temp::<bool>(key).unwrap_or(false) { false } else { d.insert_temp(key, true); true } });
    if install { ctx.add_plugin(ArgusOutputPlugin { windows: windows.clone(), passes: Vec::new() }); }
}

pub struct ArgusOutputPlugin {
    windows: WindowSnapshotRegistry,
    passes: Vec<(egui::ViewportId, Option<(egui::Context, crate::accessibility::SnapshotViewport, bool)>)>,
}

impl egui::Plugin for ArgusOutputPlugin {
    fn debug_name(&self) -> &'static str { "argus-registered-window-output" }
    fn input_hook(&mut self, input: &mut egui::RawInput) { self.passes.push((input.viewport_id, None)); }
    fn on_end_pass(&mut self, ctx: &egui::Context) {
        if let Some((viewport, context)) = self.passes.last_mut() {
            if *viewport == ctx.viewport_id() {
                let rect = ctx.input(|input| input.viewport_rect());
                if rect.is_finite() && rect.width() > 0.0 && rect.height() > 0.0 {
                    *context = Some((ctx.clone(), crate::accessibility::SnapshotViewport {
                        x: rect.min.x, y: rect.min.y, w: rect.width(), h: rect.height(), source: crate::accessibility::ViewportSource::LiveWindow,
                    }, ctx.will_discard()));
                }
            }
        }
    }
    fn output_hook(&mut self, output: &mut egui::FullOutput) {
        let Some((viewport, Some((ctx, measured_viewport, discarded)))) = self.passes.pop() else { return; };
        if viewport == egui::ViewportId::ROOT {
            if let Some(pass) = super::screenshot::divider_frame::WitnessPass::take(&ctx) {
                self.windows.divider_witness.output(&ctx, output, measured_viewport, discarded, pass);
            }
            return;
        }
        let Some(window) = self.windows.by_viewport(viewport) else { return; };
        if !window.live.load(Ordering::Acquire) { return; }
        let Some(update) = output.platform_output.accesskit_update.as_ref() else { return; };
        let snapshot = crate::accessibility::collect_ui_tree_snapshot_with_viewport(update, Some(measured_viewport));
        let duplicates = semantic_snapshot::presented_duplicates(update, &[]);
        self.windows.divider_witness.report_duplicate_author_ids(&window.descriptor.window_id, &duplicates);
        let mut slot = window.snapshot.lock().unwrap_or_else(|e| e.into_inner());
        let mut channel = window.channel.lock().unwrap_or_else(|e| e.into_inner());
        channel.publish_duplicate_ids(duplicates);
        channel.acknowledge_after_surface_render(&snapshot, &ctx, window.descriptor.viewport_id, window.epoch);
        *slot = snapshot;
        if !self.windows.publish_revision(&window) { channel.cancel_pending_actions(); }
        drop(channel);
        drop(slot);
        if self.windows.has_pending_actions(&window.descriptor.window_id) { ctx.request_repaint_of(viewport); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn receipt_transport_budget_exceeds_wait_and_durability_with_margin() {
        assert!(
            ACTION_RECEIPT_TRANSPORT_TIMEOUT
                > ACTION_RECEIPT_TIMEOUT
                    + ACTION_RECEIPT_DURABILITY_TIMEOUT
                    + ACTION_RECEIPT_TRANSPORT_MARGIN
        );
    }

    #[test]
    fn canonical_and_legacy_names_normalize_to_the_same_operations() {
        for (canonical, legacy, expected) in [
            (
                ARGUS_INSPECT_METHOD,
                LEGACY_INSPECT_METHOD,
                ArgusMethod::Inspect,
            ),
            (ARGUS_CLICK_METHOD, LEGACY_CLICK_METHOD, ArgusMethod::Click),
            (
                ARGUS_SET_VALUE_METHOD,
                LEGACY_SET_VALUE_METHOD,
                ArgusMethod::SetValue,
            ),
            (
                ARGUS_SCREENSHOT_METHOD,
                LEGACY_SCREENSHOT_METHOD,
                ArgusMethod::Screenshot,
            ),
        ] {
            assert_eq!(ArgusMethod::from_wire_name(canonical), Some(expected));
            assert_eq!(ArgusMethod::from_wire_name(legacy), Some(expected));
            assert_eq!(expected.canonical_name(), canonical);
        }
        assert_eq!(ArgusMethod::from_wire_name("argus.unknown"), None);
    }

    #[test]
    fn snapshot_pass_runs_only_on_demand_and_at_most_five_times_a_second() {
        let demand = SnapshotDemand::default();
        let now = Instant::now();
        assert_eq!(demand.wait_for_pass(now, false, false), None, "no client, no pass");

        demand.requested.store(1, Ordering::Release);
        assert_eq!(demand.wait_for_pass(now, false, false), Some(Duration::ZERO), "a first request does not wait");
        demand.passes.lock().unwrap().extend([now; SNAPSHOT_PASSES_PER_SECOND]);
        assert_eq!(demand.wait_for_pass(now, false, false), Some(SNAPSHOT_PASS_SPACING));
        assert_eq!(demand.wait_for_pass(now, true, true), Some(Duration::ZERO), "a queued action needs a current tree");
        assert_eq!(demand.wait_for_pass(now + SNAPSHOT_PASS_SPACING, false, true), Some(Duration::ZERO));

        demand.served.store(1, Ordering::Release);
        assert_eq!(demand.wait_for_pass(now, false, false), None, "an answered request asks for nothing more");
    }

    fn capture_registry() -> WindowSnapshotRegistry {
        let snapshot = crate::accessibility::UiTreeSnapshot {
            root: crate::accessibility::UiTreeNode {
                id: "root".into(), author_id: None, node_id: 1, role: "Window".into(),
                label: None, value: None, disabled: false, actions: Vec::new(),
                bounds: None, children: Vec::new(),
            },
            captured_at_utc: "0Z".into(), viewport: None, widget_count: 1,
        };
        let registry = WindowSnapshotRegistry::new(Arc::new(Mutex::new(snapshot)),
            Arc::new(Mutex::new(super::super::action::ActionChannel::new())));
        registry.note_root_publication_locked(None);
        registry
    }

    #[test]
    fn capture_ticket_allows_next_publication_but_rejects_initial_stale_revision() {
        let registry = capture_registry();
        let window = registry.get(MAIN_WINDOW_ID).unwrap();
        let before = window.revision();
        let ticket = registry.admit_capture(&window, before).unwrap();
        registry.note_root_publication_locked(None);
        assert_eq!(ticket.validate().unwrap(), before + 1);
        assert!(registry.admit_capture(&window, before).is_err());
    }

    #[test]
    fn capture_ticket_rejects_closing_and_reregistered_instances() {
        let registry = capture_registry();
        let root = registry.get(MAIN_WINDOW_ID).unwrap();
        let root_ticket = registry.admit_capture(&root, root.revision()).unwrap();
        registry.begin_close(MAIN_WINDOW_ID);
        assert!(root_ticket.validate().is_err());

        let descriptor = ArgusWindowDescriptor {
            window_id: "child".into(), viewport_id: egui::ViewportId::from_hash_of("child"),
            title: "Child".into(),
        };
        registry.register(descriptor.clone()).unwrap();
        let child = registry.get("child").unwrap();
        registry.publish_revision(&child);
        let ticket = registry.admit_capture(&child, child.revision()).unwrap();
        registry.unregister("child");
        registry.register(descriptor).unwrap();
        let replacement = registry.get("child").unwrap();
        registry.publish_revision(&replacement);
        assert_ne!(child.epoch, replacement.epoch);
        assert!(ticket.validate().is_err());
        assert!(registry.admit_capture(&replacement, replacement.revision()).is_ok());
    }

    #[test]
    fn privacy_retirement_blocks_old_publication_and_cannot_be_revived_by_republish() {
        let registry = capture_registry();
        let window = registry.get(MAIN_WINDOW_ID).unwrap();
        let old_revision = window.revision();
        let ticket = registry.admit_capture(&window, old_revision).unwrap();
        registry.retire_capture_context();
        assert!(window.live.load(Ordering::Acquire), "privacy retirement is distinct from window closure");
        assert!(registry.admit_capture(&window, old_revision).is_err(),
            "a fresh generation cannot admit the previous private publication");
        registry.note_root_publication_locked(None);
        let current = registry.get(MAIN_WINDOW_ID).unwrap();
        assert!(Arc::ptr_eq(&current.live, &window.live));
        assert!(ticket.validate().is_err(), "same-instance republish must not revive the retired ticket");
        assert!(registry.admit_capture(&current, current.revision()).is_ok());
    }


    #[test]
    fn capture_ticket_observes_shared_account_revocation_without_ui_reset() {
        let registry = capture_registry();
        let account = crate::local_account::mock_account_context("http://127.0.0.1:9911");
        registry.bind_capture_owner(Some(account.clone()), "workspace");
        registry.note_root_publication_locked(None);
        let window = registry.get(MAIN_WINDOW_ID).unwrap();
        let ticket = registry.admit_capture(&window, window.revision()).unwrap();
        account.invalidate();
        registry.note_root_publication_locked(None);
        assert!(ticket.validate().is_err(), "the actual shared account guard invalidates an in-flight capture");
        assert!(registry.admit_capture(&window, window.revision()).is_err(),
            "ordinary republishing cannot authorize a revoked account");
    }

    #[test]
    fn workspace_owner_change_unpublishes_and_retires_same_window_capture() {
        let registry = capture_registry();
        let account = crate::local_account::mock_account_context("http://127.0.0.1:9911");
        registry.bind_capture_owner(Some(account.clone()), "workspace-a");
        registry.note_root_publication_locked(None);
        let window = registry.get(MAIN_WINDOW_ID).unwrap();
        let ticket = registry.admit_capture(&window, window.revision()).unwrap();
        registry.bind_capture_owner(Some(account), "workspace-b");
        assert!(registry.admit_capture(&window, window.revision()).is_err());
        registry.note_root_publication_locked(None);
        assert!(ticket.validate().is_err(), "same-window republish cannot cross the real workspace owner");
        assert!(registry.admit_capture(&window, window.revision()).is_ok());
    }


    #[test]
    fn account_guard_replacement_retires_unrevoked_same_identity_ticket() {
        let registry = capture_registry();
        let first = crate::local_account::mock_account_context("http://127.0.0.1:9911");
        registry.bind_capture_owner(Some(first.clone()), "workspace");
        registry.note_root_publication_locked(None);
        let window = registry.get(MAIN_WINDOW_ID).unwrap();
        let ticket = registry.admit_capture(&window, window.revision()).unwrap();
        let replacement = crate::local_account::mock_account_context("http://127.0.0.1:9911");
        assert_eq!(first.account_id, replacement.account_id);
        registry.bind_capture_owner(Some(replacement), "workspace");
        registry.note_root_publication_locked(None);
        assert!(first.is_active(), "the old guard need not be revoked for owner replacement to retire it");
        assert!(ticket.validate().is_err());
        assert!(registry.admit_capture(&window, window.revision()).is_ok());
    }

    #[tokio::test]
    async fn activation_readback_requires_admitted_owner_and_retires_original_tickets() {
        let registry = capture_registry();
        let window = registry.get(MAIN_WINDOW_ID).unwrap();
        let ticket = registry.admit_workspace_activation_readback(&window, window.revision()).unwrap();
        assert_eq!(ticket.fetch().await["status"], "unavailable");
        let account = crate::local_account::mock_account_context("http://127.0.0.1:9911");
        let operation = uuid::Uuid::new_v4();
        assert!(!registry.bind_workspace_activation_readback(account.clone(), "workspace", operation, 1,
            "http://127.0.0.1:9911"));
        registry.bind_capture_owner(Some(account.clone()), "workspace");
        registry.note_root_publication_locked(None);
        assert!(!registry.bind_workspace_activation_readback(account.clone(), "other-workspace", operation, 1,
            "http://127.0.0.1:9911"));
        assert!(!registry.bind_workspace_activation_readback(account.clone(), "workspace", uuid::Uuid::nil(), 1,
            "http://127.0.0.1:9911"));
        assert!(registry.bind_workspace_activation_readback(account.clone(), "workspace", operation, 1,
            "http://127.0.0.1:9911"));
        let ticket = registry.admit_workspace_activation_readback(&window, window.revision()).unwrap();
        assert!(ticket.is_current());
        assert!(registry.bind_workspace_activation_readback(account.clone(), "workspace", operation, 1,
            "http://127.0.0.1:9911"));
        assert!(ticket.is_current(), "rebinding the identical original does not invalidate a live read");
        registry.note_root_publication_locked(None);
        assert!(ticket.is_current(), "ordinary frames preserve the exact original read authority");
        registry.clear_workspace_activation_readback();
        assert_eq!(ticket.fetch().await["status"], "stale");
        assert!(registry.bind_workspace_activation_readback(account.clone(), "workspace", operation, 1,
            "http://127.0.0.1:9911"));
        assert!(!ticket.is_current(), "clear then rebind cannot revive the previous ticket");
        let replaced = registry.admit_workspace_activation_readback(&window, window.revision()).unwrap();
        assert!(registry.bind_workspace_activation_readback(account.clone(), "workspace", uuid::Uuid::new_v4(), 2,
            "http://127.0.0.1:9911"));
        assert!(!replaced.is_current(), "a new original cannot revive an in-flight read");
        let reset = registry.admit_workspace_activation_readback(&window, window.revision()).unwrap();
        registry.retire_capture_context();
        registry.note_root_publication_locked(None);
        assert!(!reset.is_current());
        assert!(registry.capture_context.lock().unwrap().activation_readback.is_none());
        assert!(registry.bind_workspace_activation_readback(account.clone(), "workspace", operation, 3,
            "http://127.0.0.1:9911"));
        let revoked = registry.admit_workspace_activation_readback(&window, window.revision()).unwrap();
        account.invalidate();
        assert_eq!(revoked.fetch().await["status"], "stale");
    }

    #[test]
    fn activation_readback_rejects_same_id_new_guard_workspace_and_closing_window() {
        let registry = capture_registry();
        let first = crate::local_account::mock_account_context("http://127.0.0.1:9911");
        registry.bind_capture_owner(Some(first.clone()), "workspace");
        registry.note_root_publication_locked(None);
        let window = registry.get(MAIN_WINDOW_ID).unwrap();
        assert!(registry.bind_workspace_activation_readback(first.clone(), "workspace", uuid::Uuid::new_v4(), 1,
            "http://127.0.0.1:9911"));
        let ticket = registry.admit_workspace_activation_readback(&window, window.revision()).unwrap();
        let replacement = crate::local_account::mock_account_context("http://127.0.0.1:9911");
        assert_eq!(first.account_id, replacement.account_id);
        registry.bind_capture_owner(Some(replacement.clone()), "workspace");
        registry.note_root_publication_locked(None);
        assert!(!ticket.is_current());
        assert!(registry.bind_workspace_activation_readback(replacement.clone(), "workspace", uuid::Uuid::new_v4(), 2,
            "http://127.0.0.1:9911"));
        let ticket = registry.admit_workspace_activation_readback(&window, window.revision()).unwrap();
        registry.bind_capture_owner(Some(replacement.clone()), "workspace-2");
        registry.note_root_publication_locked(None);
        assert!(!ticket.is_current());
        assert!(registry.bind_workspace_activation_readback(replacement, "workspace-2", uuid::Uuid::new_v4(), 3,
            "http://127.0.0.1:9911"));
        let ticket = registry.admit_workspace_activation_readback(&window, window.revision()).unwrap();
        registry.begin_close(MAIN_WINDOW_ID);
        assert!(!ticket.is_current());
    }

    async fn serve_readback_reply(
        listener: tokio::net::TcpListener, operation: uuid::Uuid, body: String,
        received: tokio::sync::oneshot::Sender<()>, release: tokio::sync::oneshot::Receiver<()>,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (mut stream, _) = tokio::time::timeout(Duration::from_secs(2), listener.accept()).await.unwrap().unwrap();
        let mut request = Vec::new();
        tokio::time::timeout(Duration::from_secs(2), async {
            while !request.ends_with(b"\r\n\r\n") {
                assert!(request.len() < 8192);
                let byte = stream.read_u8().await.unwrap();
                request.push(byte);
            }
        }).await.unwrap();
        let request = String::from_utf8(request).unwrap();
        assert!(request.starts_with(&format!("GET /authority/workspaces/workspace/activation/{operation} HTTP/1.1\r\n")));
        assert!(request.contains(&format!("x-hsk-session-token: {}\r\n", "a".repeat(64))));
        assert!(request.contains(&format!("x-hsk-channel-binding-token: {}\r\n", "b".repeat(64))));
        received.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(2), release).await.unwrap().unwrap();
        let response = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
        tokio::time::timeout(Duration::from_secs(2), stream.write_all(response.as_bytes())).await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn activation_readback_fetches_original_once_and_revalidates_after_await() {
        for (retire_while_pending, mismatched_original) in [(false, false), (true, false), (false, true)] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let account = crate::local_account::mock_account_context(&base);
            let registry = capture_registry();
            registry.bind_capture_owner(Some(account.clone()), "workspace");
            registry.note_root_publication_locked(None);
            let operation = uuid::Uuid::new_v4();
            assert!(registry.bind_workspace_activation_readback(account.clone(), "workspace", operation, 7, &base));
            let window = registry.get(MAIN_WINDOW_ID).unwrap();
            let ticket = registry.admit_workspace_activation_readback(&window, window.revision()).unwrap();
            let body = serde_json::json!({"schema_id":"hsk.workspace_activation.observation@1",
                "operation_id":if mismatched_original { uuid::Uuid::new_v4() } else { operation },"owner_account_id":account.account_id,
                "actor_principal_id":account.principal_id,"authenticated_session_id":account.session_id,
                "access_space_id":account.access_space_id,"workspace_id":"workspace",
                "readiness":{"status":"unavailable"},"outcome":{"status":"unresolved"}}).to_string();
            let (received_tx, received_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = tokio::sync::oneshot::channel();
            let server = tokio::spawn(serve_readback_reply(listener, operation, body, received_tx, release_rx));
            let fetch = tokio::spawn(async move { ticket.fetch().await });
            tokio::time::timeout(Duration::from_secs(2), received_rx).await.unwrap().unwrap();
            let concurrent = registry.admit_workspace_activation_readback(&window, window.revision()).unwrap();
            assert_eq!(concurrent.fetch().await["status"], "busy");
            if retire_while_pending { registry.retire_capture_context(); }
            release_tx.send(()).unwrap();
            let value = tokio::time::timeout(Duration::from_secs(2), fetch).await.unwrap().unwrap();
            if retire_while_pending {
                assert_eq!(value, serde_json::json!({"status":"stale"}));
            } else if mismatched_original {
                assert_eq!(value["status"], "error");
                assert_eq!(value["reason"], "invalid_observation");
                assert!(value.get("expected").is_none() && value.get("observation").is_none());
            } else {
                assert_eq!(value["status"], "observed");
                assert_eq!(value["source"], "fresh_canonical_get");
                assert_eq!(value["cached"], false);
                assert_eq!(value["expected"]["operation_id"], operation.to_string());
                assert_eq!(value["observation"]["outcome"]["status"], "unresolved",
                    "a canonical read must not project applied success");
            }
            let encoded = value.to_string();
            assert!(!encoded.contains(&"a".repeat(64)) && !encoded.contains(&"b".repeat(64)));
            tokio::time::timeout(Duration::from_secs(2), server).await.unwrap().unwrap();
        }
    }

}
