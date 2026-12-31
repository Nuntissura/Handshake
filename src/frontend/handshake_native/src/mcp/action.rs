//! The egui host's action channel: the MT-215 action port bound to egui's frames.
//!
//! The queue, the revalidation against the live tree, the receipts and the completion tokens live in `action_port`,
//! shared with the Vulkan shell. What stays here is egui's own: [`EguiHost`] and the in-frame `SetValue` reader.

use egui::accesskit;

pub use super::host::EguiHost;
pub use action_port::{
    build_action_request, clamp_admission_budget, resolve_target, ActionError, ActionOutcome,
    ActionReceipt, ActionReceiptStatus, ClickCompletionUnavailable, UiAction,
    DEFAULT_ACTION_CAPACITY, MAX_ACTIONS_PER_BURST, MAX_CLICK_COMPLETION_AUTHOR_BYTES,
    MAX_CLICK_COMPLETION_SEMANTIC_BYTES, MIN_ACTIONS_PER_BURST, SWARM_ADMISSION_BUDGET_OPTIONS,
};
pub(crate) use action_port::{
    click_completion_unavailable_value, serialize_flexible_observer_click_target,
    serialize_observer_click_applied, serialize_observer_click_failure, serialize_observer_click_state,
    serialize_observer_click_target, serialize_persistent_observer_click_target,
    serialize_same_target_click_completion, serialize_set_value_completion,
    set_value_completion_author_id, ClickCompletionState,
};

#[cfg(test)]
use action_port::{
    parse_click_completion_token, parse_click_completion_unavailable, parse_set_value_completion,
    pending_click_completion, set_value_sha256, ACTION_LEASE_TIMEOUT,
    MAX_CLICK_COMPLETION_CONTEXT_BYTES, MAX_CLICK_COMPLETION_DETAIL_BYTES,
    MAX_CLICK_COMPLETION_ERROR_BYTES, MAX_CLICK_COMPLETION_TOKEN_BYTES,
    MAX_SET_VALUE_COMPLETION_TOKEN_BYTES,
};
#[cfg(test)]
use std::time::{Duration, Instant};

/// The action channel of the egui host.
pub type ActionChannel = action_port::ActionChannel<EguiHost>;

/// Read the last string-valued native `SetValue` request addressed to `widget_id` in this frame.
///
/// Callers attach `Action::SetValue` to the real widget node, then apply this value directly to that
/// widget's backing state. Requests for an unmounted/different node are never observed here, which is
/// the target-safety property the old global text injection could not provide.
pub fn accesskit_string_set_value(ui: &egui::Ui, widget_id: egui::Id) -> Option<String> {
    let mut replacement = None;
    ui.input(|input| {
        for request in input.accesskit_action_requests(widget_id, accesskit::Action::SetValue) {
            if let Some(accesskit::ActionData::Value(value)) = &request.data {
                replacement = Some(value.to_string());
            }
        }
    });
    replacement
}

/// Offer `SetValue` on a text field. A received value replaces `text` and marks the response changed,
/// so the caller treats it like typing. True when the text was replaced, for a field that is only taken
/// over when it loses the focus. Every field a person types into calls this, password fields aside.
pub fn accesskit_text_field(ui: &egui::Ui, response: &mut egui::Response, text: &mut String) -> bool {
    let node = response.id;
    accesskit_text_field_at(ui, node, response, text)
}

/// [`accesskit_text_field`] for a field whose addressed node is not the edit widget's own.
pub fn accesskit_text_field_at(
    ui: &egui::Ui,
    node: egui::Id,
    response: &mut egui::Response,
    text: &mut String,
) -> bool {
    if !response.enabled() {
        return false;
    }
    ui.ctx().accesskit_node_builder(node, |builder| builder.add_action(accesskit::Action::SetValue));
    let Some(value) = accesskit_string_set_value(ui, node) else {
        return false;
    };
    *text = value;
    response.mark_changed();
    ui.ctx().request_repaint();
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_click_transition_keeps_exact_ticket_and_present_identity_guards() {
        // The app reads the tree back at the end of the dispatch frame, after the handler ran (`HandshakeApp::update`),
        // and again in a later frame. Both orders give the same receipt.
        for dispatch_frame_pass in [false, true] {
        for (transition, opt_in, expected) in [
            ("disabled", true, ActionReceiptStatus::Applied),
            ("removed", true, ActionReceiptStatus::Applied),
            ("replacement", true, ActionReceiptStatus::Rejected),
            ("ambiguous", true, ActionReceiptStatus::Rejected),
            ("role", true, ActionReceiptStatus::Rejected),
            ("action", true, ActionReceiptStatus::Rejected),
            ("disabled", false, ActionReceiptStatus::Rejected),
            ("removed", false, ActionReceiptStatus::Rejected),
        ] {
            let snapshot = fixture_snapshot();
            let ctx = egui::Context::default();
            let mut channel = ActionChannel::new();
            channel.enqueue(&snapshot, "btn", UiAction::Click).unwrap();
            let events = channel.drain_revalidated_into_live_events(&snapshot, &ctx, egui::ViewportId::ROOT);
            let mut changed = snapshot.clone();
            match transition {
                "disabled" => changed.root.children[0].disabled = true,
                "removed" => { changed.root.children.remove(0); },
                "replacement" => changed.root.children[0].node_id += 1,
                "ambiguous" => {
                    let mut replacement = changed.root.children[0].clone();
                    replacement.node_id += 100;
                    changed.root.children.push(replacement);
                },
                "role" => changed.root.children[0].role = "TextInput".to_owned(),
                "action" => changed.root.children[0].actions.clear(),
                _ => unreachable!(),
            }
            let case = format!("{transition}, opt-in={opt_in}, dispatch-frame pass={dispatch_frame_pass}");
            let _ = ctx.run(egui::RawInput { events, ..Default::default() }, |ctx| {
                if opt_in { super::super::argus::acknowledge_action_effect_allow_target_transition(ctx, "btn"); }
                else { super::super::argus::acknowledge_action_effect(ctx, "btn"); }
                if dispatch_frame_pass {
                    channel.acknowledge_after_live_render(&changed, Some(ctx));
                    // Only a receipt that the later frame applies is still open; a refusal is given at once.
                    let waits = channel.receipts()[0].status == ActionReceiptStatus::Dispatched;
                    assert_eq!(waits, expected == ActionReceiptStatus::Applied, "{case}");
                }
            });
            let _ = ctx.run(egui::RawInput::default(), |ctx| {
                channel.acknowledge_after_live_render(&changed, Some(ctx));
            });
            assert_eq!(channel.receipts()[0].status, expected, "{case}");
        }
        }
        // Without any handler signal a target that is gone or disabled in the dispatch frame's own tree ends at once
        // as unverified, never as applied. A replaced target is still refused.
        for (transition, expected, reason) in [
            ("removed", ActionReceiptStatus::Indeterminate,
                "click target disappeared before its effect could be observed; no handler acknowledgement"),
            ("disabled", ActionReceiptStatus::Indeterminate,
                "click target was disabled before its effect could be observed; no handler acknowledgement"),
            ("replacement", ActionReceiptStatus::Rejected, "handler target disappeared or changed before acknowledgement"),
        ] {
            let snapshot = fixture_snapshot();
            let ctx = egui::Context::default();
            let mut channel = ActionChannel::new();
            channel.enqueue(&snapshot, "btn", UiAction::Click).unwrap();
            let events = channel.drain_revalidated_into_live_events(&snapshot, &ctx, egui::ViewportId::ROOT);
            let mut changed = snapshot.clone();
            match transition {
                "removed" => { changed.root.children.remove(0); },
                "disabled" => changed.root.children[0].disabled = true,
                _ => changed.root.children[0].node_id += 1,
            }
            let _ = ctx.run(egui::RawInput { events, ..Default::default() }, |ctx| {
                channel.acknowledge_after_live_render(&changed, Some(ctx));
            });
            let receipt = channel.receipts()[0].clone();
            assert_ne!(receipt.status, ActionReceiptStatus::Applied, "no signal, {transition}");
            assert_eq!(receipt.status, expected, "no signal, {transition}");
            assert_eq!(receipt.rejection.as_deref(), Some(reason), "no signal, {transition}");
        }
        for invalid_signal in ["before-dispatch", "wrong-context", "no-event", "wrong-event", "cancelled"] {
            let snapshot = fixture_snapshot();
            let ctx = egui::Context::default();
            let mut channel = ActionChannel::new();
            channel.enqueue(&snapshot, "btn", UiAction::Click).unwrap();
            if invalid_signal == "before-dispatch" {
                super::super::argus::acknowledge_action_effect_allow_target_transition(&ctx, "btn");
            }
            let mut events = channel.drain_revalidated_into_live_events(&snapshot, &ctx, egui::ViewportId::ROOT);
            if invalid_signal == "cancelled" {
                channel.in_flight[0].enqueued_at = Instant::now() - ACTION_LEASE_TIMEOUT;
                channel.expire_stale_actions();
            }
            if invalid_signal == "no-event" || invalid_signal == "before-dispatch" { events.clear(); }
            if invalid_signal == "wrong-event" {
                if let egui::Event::AccessKitActionRequest(request) = &mut events[0] {
                    request.target = egui::accesskit::NodeId(request.target.0 + 1);
                }
            }
            let other = egui::Context::default();
            let signal_ctx = if invalid_signal == "wrong-context" { &other } else { &ctx };
            let _ = signal_ctx.run(egui::RawInput { events, ..Default::default() }, |ctx| {
                super::super::argus::acknowledge_action_effect_allow_target_transition(ctx, "btn");
            });
            let _ = ctx.run(egui::RawInput::default(), |ctx| {
                channel.acknowledge_after_live_render(&snapshot, Some(ctx));
            });
            assert_ne!(channel.receipts()[0].status, ActionReceiptStatus::Applied, "{invalid_signal}");
        }
    }

    #[test]
    fn account_password_unacknowledged_receipt_never_retains_requested_value() {
        let mut snapshot = fixture_snapshot();
        let node = &mut snapshot.root.children[0];
        node.author_id = Some("account.password".to_owned());
        node.role = "PasswordInput".to_owned();
        node.actions = vec!["SetValue".to_owned()];
        node.value = None;
        let secret = "password-rejected-receipt-canary";
        let mut channel = ActionChannel::new();
        channel.enqueue(&snapshot, "account.password", UiAction::SetValue { text: secret.to_owned() }).unwrap();
        channel.drain_revalidated_into_events(&snapshot);
        channel.acknowledge_after_render(&snapshot);
        let receipts = channel.receipts();
        assert_eq!(receipts[0].status, ActionReceiptStatus::Rejected);
        assert_eq!(receipts[0].observed_value, None);
        assert!(!serde_json::to_string(&receipts).unwrap().contains(secret));
        assert!(!format!("{:?}", ActionError::InvalidValue {
            author_id: "account.password".to_owned(), value: secret.to_owned(), reason: secret.to_owned(),
        }).contains(secret));
    }

    #[test]
    fn handler_ack_requires_exact_live_context_and_later_completed_frame() {
        let mut snapshot = fixture_snapshot();
        snapshot.root.children[0].actions.push("ShowContextMenu".to_owned());
        for action in [UiAction::Click, UiAction::ShowContextMenu] {
        let ctx = egui::Context::default();
        let mut channel = ActionChannel::new();
        channel.enqueue(&snapshot, "btn", action).unwrap();
        let events = channel.drain_revalidated_into_live_events(&snapshot, &ctx, egui::ViewportId::ROOT);
        let mut input = egui::RawInput::default();
        input.events = events;
        let _ = ctx.run(input, |ctx| {
            super::super::argus::acknowledge_action_effect(ctx, "btn");
            channel.acknowledge_after_live_render(&snapshot, Some(ctx));
            assert_eq!(channel.receipts()[0].status, ActionReceiptStatus::Dispatched);
        });
        let capture = egui::Context::default();
        let mut capture_input = egui::RawInput::default();
        capture_input.events.push(egui::Event::AccessKitActionRequest(channel.in_flight[0].outcome.request.clone()));
        let _ = capture.run(capture_input, |ctx| {
            super::super::argus::acknowledge_action_effect(ctx, "btn");
            channel.acknowledge_after_live_render(&snapshot, Some(ctx));
            assert_eq!(channel.receipts()[0].status, ActionReceiptStatus::Dispatched);
        });
        channel.acknowledge_after_render(&snapshot);
        assert_eq!(channel.receipts()[0].status, ActionReceiptStatus::Dispatched);
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            channel.acknowledge_after_live_render(&snapshot, Some(ctx));
        });
        assert_eq!(channel.receipts()[0].status, ActionReceiptStatus::Applied);
        assert!(channel.handler_tickets.is_empty());
        }
    }

    #[test]
    fn unrelated_handler_ack_and_no_ack_never_complete_or_release_target() {
        let snapshot = fixture_snapshot();
        let ctx = egui::Context::default();
        let mut channel = ActionChannel::new();
        channel.enqueue(&snapshot, "btn", UiAction::Click).unwrap();
        channel.enqueue(&snapshot, "field", UiAction::Click).unwrap();
        let mut input = egui::RawInput::default();
        input.events = channel.drain_revalidated_into_live_events(&snapshot, &ctx, egui::ViewportId::ROOT);
        for event in &mut input.events {
            if let egui::Event::AccessKitActionRequest(request) = event {
                if request.target == accesskit::NodeId(10) {
                    request.data = Some(accesskit::ActionData::CustomAction(7));
                }
            }
        }
        let _ = ctx.run(input, |ctx| {
            super::super::argus::acknowledge_action_effect(ctx, "btn");
            super::super::argus::acknowledge_action_effect(ctx, "field");
            super::super::argus::acknowledge_action_effect(ctx, "unrelated");
        });
        let mut replay = egui::RawInput::default();
        replay.events.push(egui::Event::AccessKitActionRequest(channel.in_flight[0].outcome.request.clone()));
        let _ = ctx.run(replay, |ctx| {
            super::super::argus::acknowledge_action_effect(ctx, "btn");
            channel.acknowledge_after_live_render(&snapshot, Some(ctx));
        });
        assert_eq!(channel.receipts()[0].status, ActionReceiptStatus::Dispatched);
        assert_eq!(channel.receipts()[1].status, ActionReceiptStatus::Applied);
        assert!(matches!(channel.enqueue(&snapshot, "btn", UiAction::Click), Err(ActionError::TargetBusy { .. })));
        let mut other = ActionChannel::new();
        other.enqueue(&snapshot, "btn", UiAction::Click).unwrap();
        assert!(other.drain_revalidated_into_live_events(&snapshot, &ctx, egui::ViewportId::ROOT).is_empty());
        assert_eq!(other.receipts()[0].status, ActionReceiptStatus::Queued);
        drop(channel);
        // Both earlier ctx.run calls completed; this aged reservation releases immediately.
        assert_eq!(other.drain_revalidated_into_live_events(&snapshot, &ctx, egui::ViewportId::ROOT).len(), 1);
    }

    #[test]
    fn handler_ack_cannot_resurrect_expired_receipt_or_accept_removed_target() {
        let snapshot = fixture_snapshot();
        for scenario in ["removed", "drifted", "expired"] {
            let ctx = egui::Context::default();
            let mut channel = ActionChannel::new();
            channel.enqueue(&snapshot, "btn", UiAction::Click).unwrap();
            let mut input = egui::RawInput::default();
            input.events = channel.drain_revalidated_into_live_events(&snapshot, &ctx, egui::ViewportId::ROOT);
            let _ = ctx.run(input, |ctx| super::super::argus::acknowledge_action_effect(ctx, "btn"));
            let mut after = snapshot.clone();
            if scenario == "removed" {
                after.root.children.retain(|node| node.author_id.as_deref() != Some("btn"));
            } else if scenario == "drifted" {
                after.root.children[0].node_id += 1;
            }
            if scenario == "expired" {
                channel.in_flight[0].enqueued_at = Instant::now() - ACTION_LEASE_TIMEOUT;
            }
            let _ = ctx.run(egui::RawInput::default(), |ctx| channel.acknowledge_after_live_render(&after, Some(ctx)));
            let terminal = channel.receipts()[0].status.clone();
            assert_eq!(terminal, if scenario == "expired" { ActionReceiptStatus::Indeterminate } else { ActionReceiptStatus::Rejected });
            assert!(channel.handler_tickets.is_empty());
            channel.update_receipt(1, ActionReceiptStatus::Dispatched, None, None);
            assert_eq!(channel.receipts()[0].status, terminal);
        }
    }

    #[test]
    fn child_viewport_does_not_drain_root_queue_and_session_teardown_clears_ack() {
        let snapshot = fixture_snapshot();
        let ctx = egui::Context::default();
        let mut channel = ActionChannel::new();
        channel.enqueue(&snapshot, "btn", UiAction::Click).unwrap();
        assert!(channel.drain_revalidated_into_live_events(&snapshot, &ctx, egui::ViewportId::from_hash_of("child")).is_empty());
        assert_eq!(channel.receipts()[0].status, ActionReceiptStatus::Queued);
        let events = channel.drain_revalidated_into_live_events(&snapshot, &ctx, egui::ViewportId::ROOT);
        assert_eq!(events.len(), 1);
        channel.cancel_pending_actions();
        assert_eq!(channel.pending(), 0);
        assert!(channel.handler_tickets.is_empty());
        assert_eq!(channel.receipts()[0].status, ActionReceiptStatus::Indeterminate);
        let mut other = ActionChannel::new();
        other.enqueue(&snapshot, "btn", UiAction::Click).unwrap();
        assert!(other.drain_revalidated_into_live_events(&snapshot, &ctx, egui::ViewportId::ROOT).is_empty(),
            "same-frame re-admission is denied while the old identical input may still exist");
        let mut late_input = egui::RawInput::default();
        late_input.events = events;
        let _ = ctx.run(late_input, |ctx| super::super::argus::acknowledge_action_effect(ctx, "btn"));
        assert_eq!(channel.receipts()[0].status, ActionReceiptStatus::Indeterminate);
        assert_eq!(other.drain_revalidated_into_live_events(&snapshot, &ctx, egui::ViewportId::ROOT).len(), 1);
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            super::super::argus::acknowledge_action_effect(ctx, "btn");
            other.acknowledge_after_live_render(&snapshot, Some(ctx));
        });
        assert_eq!(other.receipts()[0].status, ActionReceiptStatus::Dispatched,
            "a subsequent same-target transaction never inherits the released signal");
    }
    use crate::accessibility::{UiNodeBounds, UiTreeNode, UiTreeSnapshot};

    /// Build a tiny snapshot with a clickable button, a focusable text input, and a disabled button —
    /// enough to exercise every resolution branch on a controlled input (no real shell render needed).
    fn fixture_snapshot() -> UiTreeSnapshot {
        let button = UiTreeNode {
            id: "btn".to_owned(),
            author_id: Some("btn".to_owned()),
            node_id: 10,
            role: "Button".to_owned(),
            label: Some("Go".to_owned()),
            value: None,
            disabled: false,
            actions: vec![
                "Click".to_owned(),
                "Focus".to_owned(),
                "SetValue".to_owned(),
            ],
            bounds: Some(UiNodeBounds {
                x: 0.0,
                y: 0.0,
                w: 10.0,
                h: 10.0,
            }),
            children: Vec::new(),
        };
        let input = UiTreeNode {
            id: "field".to_owned(),
            author_id: Some("field".to_owned()),
            node_id: 11,
            role: "TextInput".to_owned(),
            label: None,
            value: Some(String::new()),
            disabled: false,
            actions: vec![
                "Click".to_owned(),
                "Focus".to_owned(),
                "SetValue".to_owned(),
                "ReplaceSelectedText".to_owned(),
            ],
            bounds: None,
            children: Vec::new(),
        };
        let disabled = UiTreeNode {
            id: "off".to_owned(),
            author_id: Some("off".to_owned()),
            node_id: 12,
            role: "Button".to_owned(),
            label: None,
            value: None,
            disabled: true,
            actions: vec!["Click".to_owned()],
            bounds: None,
            children: Vec::new(),
        };
        let root = UiTreeNode {
            id: "node:1".to_owned(),
            author_id: None,
            node_id: 1,
            role: "Window".to_owned(),
            label: None,
            value: None,
            disabled: false,
            actions: Vec::new(),
            bounds: None,
            children: vec![button, input, disabled],
        };
        UiTreeSnapshot {
            root,
            captured_at_utc: "0.000000000Z".to_owned(),
            viewport: None,
            widget_count: 4,
        }
    }

    fn clickable_node(author_id: &str, node_id: u64, value: Option<String>) -> UiTreeNode {
        UiTreeNode {
            id: author_id.to_owned(),
            author_id: Some(author_id.to_owned()),
            node_id,
            role: "Button".to_owned(),
            label: Some(author_id.to_owned()),
            value,
            disabled: false,
            actions: vec!["Click".to_owned(), "Focus".to_owned()],
            bounds: None,
            children: Vec::new(),
        }
    }

    fn observer_node(author_id: &str, node_id: u64, value: String) -> UiTreeNode {
        UiTreeNode {
            id: author_id.to_owned(),
            author_id: Some(author_id.to_owned()),
            node_id,
            role: "Document".to_owned(),
            label: Some("completion observer".to_owned()),
            value: Some(value),
            disabled: false,
            actions: Vec::new(),
            bounds: None,
            children: Vec::new(),
        }
    }

    fn set_value_completion_snapshot(
        target: &str,
        current_value: &str,
        generation: u64,
    ) -> UiTreeSnapshot {
        let mut snapshot = fixture_snapshot();
        let input = &mut snapshot.root.children[1];
        input.id = target.to_owned();
        input.author_id = Some(target.to_owned());
        input.value = Some(current_value.to_owned());
        let observer_author = set_value_completion_author_id(target);
        let mut observer = observer_node(
            &observer_author,
            13,
            serialize_set_value_completion(target, generation, None)
                .expect("baseline SetValue completion serializes"),
        );
        observer.role = "Status".to_owned();
        snapshot.root.children.push(observer);
        snapshot.widget_count += 1;
        snapshot
    }

    fn publish_set_value_completion(
        snapshot: &mut UiTreeSnapshot,
        target: &str,
        generation: u64,
        value: &str,
    ) {
        top_level_node_mut(snapshot, target).value = Some(value.to_owned());
        let observer_author = set_value_completion_author_id(target);
        top_level_node_mut(snapshot, &observer_author).value = Some(
            serialize_set_value_completion(target, generation, Some(value))
                .expect("applied SetValue completion serializes"),
        );
    }

    #[test]
    fn set_value_completion_compacts_full_cap_and_escape_heavy_values() {
        let target = "wiki.edit-area.projection-a";
        for value in [
            "x".repeat(crate::graph::wiki_page_panel::OVERLAY_INPUT_CAP),
            "\\\"".repeat(4096),
        ] {
            let encoded = serialize_set_value_completion(target, 1, Some(&value))
                .expect("bounded completion covers the accepted value");
            assert!(encoded.len() <= MAX_SET_VALUE_COMPLETION_TOKEN_BYTES);
            let token = parse_set_value_completion(&encoded).expect("completion parses");
            assert_eq!(token.applied_byte_len, Some(value.len() as u64));
            assert_eq!(
                token.applied_sha256.as_deref(),
                Some(set_value_sha256(&value).as_str())
            );
            assert_eq!(
                token.applied_value, None,
                "large values use compact evidence"
            );
        }

        let short = "short exact value";
        let token = parse_set_value_completion(
            &serialize_set_value_completion(target, 2, Some(short)).unwrap(),
        )
        .unwrap();
        assert_eq!(token.applied_value.as_deref(), Some(short));
    }

    #[test]
    fn set_value_completion_rejects_malformed_unknown_and_incoherent_tokens() {
        let target = "wiki.edit-area.projection-a";
        let encoded = serialize_set_value_completion(target, 1, Some("exact")).unwrap();
        let mut unknown: serde_json::Value = serde_json::from_str(&encoded).unwrap();
        unknown["surprise"] = serde_json::json!(true);
        assert!(parse_set_value_completion(&unknown.to_string()).is_none());

        let mut wrong_hash: serde_json::Value = serde_json::from_str(&encoded).unwrap();
        wrong_hash["applied_sha256"] = serde_json::json!("0".repeat(64));
        assert!(parse_set_value_completion(&wrong_hash.to_string()).is_none());
        assert!(parse_set_value_completion("{not-json").is_none());
    }

    #[test]
    fn set_value_completion_requires_successor_generation_and_exact_live_identity() {
        let target = "wiki.edit-area.projection-a";
        let requested = "x".repeat(crate::graph::wiki_page_panel::OVERLAY_INPUT_CAP);
        let snapshot = set_value_completion_snapshot(target, "", 7);
        let mut channel = ActionChannel::new();
        let outcome = channel
            .enqueue(
                &snapshot,
                target,
                UiAction::SetValue {
                    text: requested.clone(),
                },
            )
            .unwrap();
        assert_eq!(channel.drain_revalidated_into_events(&snapshot).len(), 1);
        let mut applied = snapshot.clone();
        publish_set_value_completion(&mut applied, target, 8, &requested);
        channel.acknowledge_after_render(&applied);
        assert_eq!(
            terminal_receipt(&mut channel, outcome.receipt_id).status,
            ActionReceiptStatus::Applied
        );

        let snapshot = set_value_completion_snapshot(target, "", 7);
        let mut channel = ActionChannel::new();
        let outcome = channel
            .enqueue(
                &snapshot,
                target,
                UiAction::SetValue {
                    text: "generation-drift".to_owned(),
                },
            )
            .unwrap();
        channel.drain_revalidated_into_events(&snapshot);
        let mut drifted = snapshot.clone();
        publish_set_value_completion(&mut drifted, target, 9, "generation-drift");
        channel.acknowledge_after_render(&drifted);
        assert_eq!(
            terminal_receipt(&mut channel, outcome.receipt_id).status,
            ActionReceiptStatus::Indeterminate
        );

        let snapshot = set_value_completion_snapshot(target, "", 7);
        let mut channel = ActionChannel::new();
        let outcome = channel
            .enqueue(
                &snapshot,
                target,
                UiAction::SetValue {
                    text: "identity-drift".to_owned(),
                },
            )
            .unwrap();
        channel.drain_revalidated_into_events(&snapshot);
        let mut drifted = snapshot.clone();
        publish_set_value_completion(&mut drifted, target, 8, "identity-drift");
        top_level_node_mut(&mut drifted, target).node_id += 1;
        channel.acknowledge_after_render(&drifted);
        assert_eq!(
            terminal_receipt(&mut channel, outcome.receipt_id).status,
            ActionReceiptStatus::Rejected
        );
    }

    #[test]
    fn set_value_completion_generation_overflow_never_acknowledges() {
        let target = "wiki.edit-area.projection-a";
        let snapshot = set_value_completion_snapshot(target, "", u64::MAX);
        let mut channel = ActionChannel::new();
        let outcome = channel
            .enqueue(
                &snapshot,
                target,
                UiAction::SetValue {
                    text: "must-not-wrap".to_owned(),
                },
            )
            .unwrap();
        channel.drain_revalidated_into_events(&snapshot);
        let mut wrapped = snapshot.clone();
        publish_set_value_completion(&mut wrapped, target, 0, "must-not-wrap");
        channel.acknowledge_after_render(&wrapped);
        assert_eq!(
            terminal_receipt(&mut channel, outcome.receipt_id).status,
            ActionReceiptStatus::Indeterminate
        );
    }

    #[test]
    fn set_value_completion_rejects_over_cap_before_enqueue_without_mutation() {
        let target = "wiki.edit-area.projection-a";
        let snapshot = set_value_completion_snapshot(target, "unchanged", 12);
        let original = snapshot.clone();
        let mut channel = ActionChannel::new();
        let error = channel
            .enqueue(
                &snapshot,
                target,
                UiAction::SetValue {
                    text: "x".repeat(crate::graph::wiki_page_panel::OVERLAY_INPUT_CAP + 1),
                },
            )
            .unwrap_err();
        assert!(matches!(error, ActionError::InvalidValue { .. }));
        assert_eq!(channel.pending(), 0);
        assert_eq!(
            snapshot
                .find_unique_by_author_id(target)
                .and_then(|node| node.value.as_deref()),
            original
                .find_unique_by_author_id(target)
                .and_then(|node| node.value.as_deref()),
            "rejection cannot mutate the target value"
        );
        let observer = set_value_completion_author_id(target);
        assert_eq!(
            snapshot
                .find_unique_by_author_id(&observer)
                .and_then(|node| node.value.as_deref()),
            original
                .find_unique_by_author_id(&observer)
                .and_then(|node| node.value.as_deref()),
            "rejection cannot advance the completion generation"
        );
    }

    fn top_level_node_mut<'a>(
        snapshot: &'a mut UiTreeSnapshot,
        author_id: &str,
    ) -> &'a mut UiTreeNode {
        snapshot
            .root
            .children
            .iter_mut()
            .find(|node| node.author_id.as_deref() == Some(author_id))
            .expect("top-level fixture node exists")
    }

    fn terminal_receipt(channel: &mut ActionChannel, receipt_id: u64) -> ActionReceipt {
        channel
            .receipts()
            .into_iter()
            .find(|receipt| receipt.receipt_id == receipt_id)
            .expect("receipt exists")
    }

    #[test]
    fn resolves_click_to_stable_node_id() {
        let snap = fixture_snapshot();
        let id = resolve_target(&snap, "btn", &UiAction::Click).expect("btn resolves");
        assert_eq!(id, accesskit::NodeId(10));
    }

    #[test]
    fn unknown_target_is_rejected() {
        let snap = fixture_snapshot();
        let err = resolve_target(&snap, "nope", &UiAction::Click).unwrap_err();
        assert_eq!(
            err,
            ActionError::UnknownTarget {
                author_id: "nope".to_owned()
            }
        );
    }

    #[test]
    fn duplicate_author_id_is_rejected_before_enqueue_and_if_introduced_before_dispatch() {
        let mut duplicate = fixture_snapshot();
        let mut duplicate_button = duplicate.root.children[0].clone();
        duplicate_button.node_id = 99;
        duplicate.root.children.push(duplicate_button);
        assert_eq!(
            resolve_target(&duplicate, "btn", &UiAction::Click).unwrap_err(),
            ActionError::AmbiguousTarget {
                author_id: "btn".to_owned(),
                count: 2,
            }
        );

        let original = fixture_snapshot();
        let mut channel = ActionChannel::new();
        let outcome = channel
            .enqueue(&original, "btn", UiAction::Click)
            .expect("unique target enqueues");
        assert!(channel.drain_revalidated_into_events(&duplicate).is_empty());
        let receipt = terminal_receipt(&mut channel, outcome.receipt_id);
        assert_eq!(receipt.status, ActionReceiptStatus::Rejected);
        assert!(receipt
            .rejection
            .as_deref()
            .is_some_and(|reason| reason.contains("ambiguous")));
    }

    #[test]
    fn disabled_target_is_rejected() {
        let snap = fixture_snapshot();
        let err = resolve_target(&snap, "off", &UiAction::Click).unwrap_err();
        assert_eq!(
            err,
            ActionError::DisabledTarget {
                author_id: "off".to_owned()
            }
        );
    }

    #[test]
    fn unsupported_action_is_rejected() {
        let snap = fixture_snapshot();
        // The text input surfaces Focus but not Click... actually it has Click here; use a click on a
        // node that only supports Focus: synthesize by asking Click on a node lacking it.
        let mut snap = snap;
        // Strip Click from the input so a Click request is unsupported.
        if let Some(input) = snap.root.children.get_mut(1) {
            input.actions = vec!["Focus".to_owned()];
        }
        let err = resolve_target(&snap, "field", &UiAction::Click).unwrap_err();
        assert_eq!(
            err,
            ActionError::UnsupportedAction {
                author_id: "field".to_owned(),
                action: "Click".to_owned()
            }
        );
    }

    #[test]
    fn set_value_resolves_to_targeted_native_replacement() {
        let snap = fixture_snapshot();
        let action = UiAction::SetValue {
            text: "hello swarm".to_owned(),
        };
        let id = resolve_target(&snap, "field", &action).expect("field resolves via SetValue");
        assert_eq!(id, accesskit::NodeId(11));
        let outcome = build_action_request(id, &action);
        assert_eq!(outcome.request.action, accesskit::Action::SetValue);
        assert!(matches!(
            outcome.request.data,
            Some(accesskit::ActionData::Value(ref value)) if value.as_ref() == "hello swarm"
        ));
    }

    #[test]
    fn queue_is_bounded_and_reports_full() {
        let mut snap = fixture_snapshot();
        let mut second = snap.root.children[0].clone();
        second.id = "btn2".to_owned();
        second.author_id = Some("btn2".to_owned());
        second.node_id = 13;
        snap.root.children.push(second);
        let mut chan = ActionChannel::with_capacity(2);
        assert!(chan.enqueue(&snap, "btn", UiAction::Click).is_ok());
        assert!(chan.enqueue(&snap, "btn2", UiAction::Click).is_ok());
        assert!(chan.is_full());
        let err = chan.enqueue(&snap, "field", UiAction::Click).unwrap_err();
        assert_eq!(err, ActionError::QueueFull);
        assert_eq!(chan.pending(), 2);
    }

    #[test]
    fn drain_emits_one_targeted_event_per_action_and_respects_burst_cap() {
        let snap = fixture_snapshot();
        let mut chan = ActionChannel::new();
        chan.enqueue(
            &snap,
            "field",
            UiAction::SetValue {
                text: "abc".to_owned(),
            },
        )
        .expect("enqueue set_value");
        let events = chan.drain_into_events();
        assert_eq!(events.len(), 1);
        let egui::Event::AccessKitActionRequest(request) = &events[0] else {
            panic!("set value must remain one targeted AccessKit request");
        };
        assert_eq!(request.target, accesskit::NodeId(11));
        assert_eq!(request.action, accesskit::Action::SetValue);
        assert!(matches!(
            request.data.as_ref(),
            Some(accesskit::ActionData::Value(value)) if value.as_ref() == "abc"
        ));
        assert_eq!(chan.pending(), 0, "drained");

        // Burst cap: enqueue more than MAX_ACTIONS_PER_BURST clicks; one drain takes at most the cap.
        let mut chan = ActionChannel::new();
        let mut burst_snapshot = snap.clone();
        for index in 0..(MAX_ACTIONS_PER_BURST + 5) {
            let mut node = burst_snapshot.root.children[0].clone();
            let author_id = format!("burst-{index}");
            node.id.clone_from(&author_id);
            node.author_id = Some(author_id.clone());
            node.node_id = 100 + index as u64;
            burst_snapshot.root.children.push(node);
            chan.enqueue(&burst_snapshot, &author_id, UiAction::Click)
                .expect("enqueue click");
        }
        let drained = chan.drain_into_events();
        assert_eq!(
            drained.len(),
            MAX_ACTIONS_PER_BURST,
            "one drain bounded by burst cap"
        );
        assert_eq!(
            chan.pending(),
            5,
            "remainder stays queued for the next frame"
        );
    }

    #[test]
    fn revalidation_accepts_generation_refresh_but_rejects_node_identity_drift() {
        let snap = fixture_snapshot();
        let mut chan = ActionChannel::new();
        let outcome = chan
            .enqueue(
                &snap,
                "field",
                UiAction::SetValue {
                    text: "after".into(),
                },
            )
            .expect("queue field");
        let mut refreshed = snap.clone();
        refreshed.captured_at_utc = "1.000000000Z".to_owned();
        assert_eq!(
            chan.drain_revalidated_into_events(&refreshed).len(),
            1,
            "frame timestamp refresh alone is not target drift"
        );
        let receipt = chan
            .receipts()
            .into_iter()
            .find(|receipt| receipt.receipt_id == outcome.receipt_id)
            .unwrap();
        assert_eq!(receipt.status, ActionReceiptStatus::Dispatched);
        assert_eq!(receipt.expected_generation, refreshed.captured_at_utc);

        let mut chan = ActionChannel::new();
        let outcome = chan
            .enqueue(
                &snap,
                "field",
                UiAction::SetValue {
                    text: "after".into(),
                },
            )
            .expect("queue field for identity drift");
        let mut changed = refreshed;
        changed.root.children[1].node_id = 99;
        assert!(chan.drain_revalidated_into_events(&changed).is_empty());
        let receipt = chan
            .receipts()
            .into_iter()
            .find(|receipt| receipt.receipt_id == outcome.receipt_id)
            .unwrap();
        assert_eq!(receipt.status, ActionReceiptStatus::Rejected);
        assert!(receipt.rejection.unwrap().contains("NodeId changed"));

        let mut chan = ActionChannel::new();
        let outcome = chan
            .enqueue(
                &snap,
                "field",
                UiAction::SetValue {
                    text: "after".into(),
                },
            )
            .expect("queue field for value drift");
        let mut changed = snap.clone();
        changed.captured_at_utc = "2.000000000Z".to_owned();
        changed.root.children[1].value = Some("concurrent-writer".to_owned());
        assert!(chan.drain_revalidated_into_events(&changed).is_empty());
        let receipt = chan
            .receipts()
            .into_iter()
            .find(|receipt| receipt.receipt_id == outcome.receipt_id)
            .unwrap();
        assert_eq!(receipt.status, ActionReceiptStatus::Rejected);
        assert!(receipt.rejection.unwrap().contains("value changed"));
    }

    #[test]
    fn operator_input_priority_rejects_queued_model_mutation_before_dispatch() {
        let snap = fixture_snapshot();
        let mut chan = ActionChannel::new();
        let outcome = chan
            .enqueue(
                &snap,
                "field",
                UiAction::SetValue {
                    text: "model-write".to_owned(),
                },
            )
            .expect("queue model mutation");
        chan.reject_queued_for_operator_input();
        assert!(chan.drain_revalidated_into_events(&snap).is_empty());
        let receipt = chan
            .receipts()
            .into_iter()
            .find(|receipt| receipt.receipt_id == outcome.receipt_id)
            .expect("operator-priority receipt");
        assert_eq!(receipt.status, ActionReceiptStatus::Rejected);
        assert!(receipt
            .rejection
            .as_deref()
            .is_some_and(|reason| reason.contains("operator input took priority")));
    }

    #[test]
    fn receipt_projection_expires_an_overdue_action_without_another_dispatch_cycle() {
        let snap = fixture_snapshot();
        let mut channel = ActionChannel::new();
        let outcome = channel
            .enqueue(&snap, "btn", UiAction::Click)
            .expect("queue click");
        channel.queue.front_mut().unwrap().enqueued_at =
            Instant::now() - ACTION_LEASE_TIMEOUT - Duration::from_millis(1);

        let receipt = channel
            .receipts()
            .into_iter()
            .find(|receipt| receipt.receipt_id == outcome.receipt_id)
            .unwrap();
        assert_eq!(receipt.status, ActionReceiptStatus::Indeterminate);
        assert!(receipt
            .rejection
            .as_deref()
            .is_some_and(|reason| reason.contains("deadline elapsed")));
        assert!(channel.queue.is_empty());
    }

    #[test]
    fn queued_remainder_survives_snapshot_refresh_and_drains_on_second_frame() {
        let mut first_frame = fixture_snapshot();
        let action_count = MAX_ACTIONS_PER_BURST + 5;
        for index in 0..action_count {
            let mut node = first_frame.root.children[0].clone();
            let author_id = format!("two-frame-burst-{index}");
            node.id.clone_from(&author_id);
            node.author_id = Some(author_id);
            node.node_id = 200 + index as u64;
            first_frame.root.children.push(node);
        }
        first_frame.widget_count = first_frame.root.children.len() + 1;

        let mut channel = ActionChannel::new();
        let mut receipt_ids = Vec::new();
        for index in 0..action_count {
            let outcome = channel
                .enqueue(
                    &first_frame,
                    &format!("two-frame-burst-{index}"),
                    UiAction::Click,
                )
                .expect("queue distinct burst target");
            receipt_ids.push(outcome.receipt_id);
        }

        assert_eq!(
            channel.drain_revalidated_into_events(&first_frame).len(),
            MAX_ACTIONS_PER_BURST
        );
        let mut second_frame = first_frame.clone();
        second_frame.captured_at_utc = "1.000000000Z".to_owned();
        channel.acknowledge_after_render(&second_frame);
        assert_eq!(
            channel.pending(),
            5,
            "only the burst remainder stays queued"
        );

        assert_eq!(
            channel.drain_revalidated_into_events(&second_frame).len(),
            5,
            "unchanged targets queued behind the first-frame cap dispatch next frame"
        );
        for receipt_id in receipt_ids.into_iter().skip(MAX_ACTIONS_PER_BURST) {
            let receipt = channel
                .receipts()
                .into_iter()
                .find(|receipt| receipt.receipt_id == receipt_id)
                .expect("remainder receipt");
            assert_eq!(receipt.status, ActionReceiptStatus::Dispatched);
            assert_eq!(receipt.expected_generation, second_frame.captured_at_utc);
            assert!(receipt.rejection.is_none());
        }
    }

    #[test]
    fn same_target_serializes_until_observed_acknowledgement() {
        let mut snap = fixture_snapshot();
        let mut chan = ActionChannel::new();
        let first = chan
            .enqueue(&snap, "field", UiAction::SetValue { text: "one".into() })
            .unwrap();
        assert!(matches!(
            chan.enqueue(&snap, "field", UiAction::SetValue { text: "two".into() }),
            Err(ActionError::TargetBusy { .. })
        ));
        assert_eq!(chan.drain_revalidated_into_events(&snap).len(), 1);
        snap.root.children[1].value = Some("one".to_owned());
        chan.acknowledge_after_render(&snap);
        assert_eq!(
            chan.receipts()
                .into_iter()
                .find(|receipt| receipt.receipt_id == first.receipt_id)
                .unwrap()
                .status,
            ActionReceiptStatus::Indeterminate
        );
        assert!(chan
            .enqueue(&snap, "field", UiAction::SetValue { text: "two".into() })
            .is_ok());
    }

    #[test]
    fn same_target_click_completion_requires_exact_ready_to_applied_transition() {
        let mut snapshot = fixture_snapshot();
        snapshot.root.children[0].value = serialize_same_target_click_completion(
            "image-modal-open",
            "workspace-a/image-1",
            7,
            ClickCompletionState::Ready,
        );
        let mut channel = ActionChannel::new();
        let outcome = channel
            .enqueue(&snapshot, "btn", UiAction::Click)
            .expect("queue tokenized click");
        assert_eq!(channel.drain_revalidated_into_events(&snapshot).len(), 1);

        let mut applied = snapshot.clone();
        applied.root.children[0].value = serialize_same_target_click_completion(
            "image-modal-open",
            "workspace-a/image-1",
            8,
            ClickCompletionState::Applied,
        );
        channel.acknowledge_after_render(&applied);
        let receipt = terminal_receipt(&mut channel, outcome.receipt_id);
        assert_eq!(receipt.status, ActionReceiptStatus::Applied);
        assert!(receipt.rejection.is_none());

        let repeated = channel
            .enqueue(&applied, "btn", UiAction::Click)
            .expect("a settled Applied token is a valid repeated-click baseline");
        channel.drain_revalidated_into_events(&applied);
        let mut applied_again = applied;
        applied_again.root.children[0].value = serialize_same_target_click_completion(
            "image-modal-open",
            "workspace-a/image-1",
            9,
            ClickCompletionState::Applied,
        );
        channel.acknowledge_after_render(&applied_again);
        assert_eq!(
            terminal_receipt(&mut channel, repeated.receipt_id).status,
            ActionReceiptStatus::Applied,
            "Applied(N) -> Applied(N+1) supports persistent controls"
        );
    }

    #[test]
    fn same_target_pending_remains_dispatched_until_applied_or_timeout() {
        let mut snapshot = fixture_snapshot();
        snapshot.root.children[0].value = serialize_same_target_click_completion(
            "graph.relayout",
            "workspace-a/graph-main",
            11,
            ClickCompletionState::Ready,
        );
        let mut channel = ActionChannel::new();
        let outcome = channel
            .enqueue(&snapshot, "btn", UiAction::Click)
            .expect("queue multi-frame click");
        channel.drain_revalidated_into_events(&snapshot);

        let mut pending = snapshot.clone();
        pending.root.children[0].value = serialize_same_target_click_completion(
            "graph.relayout",
            "workspace-a/graph-main",
            12,
            ClickCompletionState::Pending,
        );
        channel.acknowledge_after_render(&pending);
        channel.acknowledge_after_render(&pending);
        let receipt = terminal_receipt(&mut channel, outcome.receipt_id);
        assert_eq!(receipt.status, ActionReceiptStatus::Dispatched);
        assert_eq!(channel.in_flight.len(), 1);

        let pending_for_timeout = pending.clone();
        let mut applied = pending;
        applied.root.children[0].value = serialize_same_target_click_completion(
            "graph.relayout",
            "workspace-a/graph-main",
            12,
            ClickCompletionState::Applied,
        );
        channel.acknowledge_after_render(&applied);
        assert_eq!(
            terminal_receipt(&mut channel, outcome.receipt_id).status,
            ActionReceiptStatus::Applied
        );
        assert!(channel.in_flight.is_empty());

        let mut channel = ActionChannel::new();
        let outcome = channel
            .enqueue(&snapshot, "btn", UiAction::Click)
            .expect("queue expiring multi-frame click");
        channel.drain_revalidated_into_events(&snapshot);
        channel.acknowledge_after_render(&pending_for_timeout);
        channel.in_flight[0].enqueued_at =
            Instant::now() - ACTION_LEASE_TIMEOUT - Duration::from_millis(1);
        let receipt = terminal_receipt(&mut channel, outcome.receipt_id);
        assert_eq!(receipt.status, ActionReceiptStatus::Indeterminate);
        assert!(receipt
            .rejection
            .as_deref()
            .is_some_and(|reason| reason.contains("deadline elapsed")));
    }

    #[test]
    fn same_target_token_drift_fails_closed_and_payload_click_can_apply() {
        let mut baseline = fixture_snapshot();
        baseline.root.children[0].value = serialize_same_target_click_completion(
            "image-modal-open",
            "workspace-a/image-1",
            3,
            ClickCompletionState::Ready,
        );
        for (label, post_value) in [
            (
                "generation jump",
                serialize_same_target_click_completion(
                    "image-modal-open",
                    "workspace-a/image-1",
                    5,
                    ClickCompletionState::Applied,
                ),
            ),
            (
                "context drift",
                serialize_same_target_click_completion(
                    "image-modal-open",
                    "workspace-b/image-1",
                    4,
                    ClickCompletionState::Applied,
                ),
            ),
            (
                "effect drift",
                serialize_same_target_click_completion(
                    "different-effect",
                    "workspace-a/image-1",
                    4,
                    ClickCompletionState::Applied,
                ),
            ),
            ("malformed", Some("{not-json".to_owned())),
        ] {
            let mut channel = ActionChannel::new();
            let outcome = channel
                .enqueue(&baseline, "btn", UiAction::Click)
                .expect("queue tokenized click");
            channel.drain_revalidated_into_events(&baseline);
            let mut post = baseline.clone();
            post.root.children[0].value = post_value;
            channel.acknowledge_after_render(&post);
            assert_eq!(
                terminal_receipt(&mut channel, outcome.receipt_id).status,
                ActionReceiptStatus::Indeterminate,
                "{label}"
            );
        }

        let mut channel = ActionChannel::new();
        let outcome = channel
            .enqueue(
                &baseline,
                "btn",
                UiAction::ClickWithPayload {
                    payload: "ignored".to_owned(),
                },
            )
            .expect("payload click remains dispatchable");
        channel.drain_revalidated_into_events(&baseline);
        let mut post = baseline;
        post.root.children[0].value = serialize_same_target_click_completion(
            "image-modal-open",
            "workspace-a/image-1",
            4,
            ClickCompletionState::Applied,
        );
        channel.acknowledge_after_render(&post);
        assert_eq!(
            terminal_receipt(&mut channel, outcome.receipt_id).status,
            ActionReceiptStatus::Applied,
            "ClickWithPayload uses the same exact ready-to-applied completion transition"
        );
    }

    #[test]
    fn observer_click_completion_binds_target_observer_value_and_shared_lease() {
        let context = "file:///workspace/main.cpp@2";
        let effect = "code-completion-accept";
        let observer_author = "code-editor.completion-observer";
        let semantic = "add_numbers|add_numbers(int,int)";
        let observer_ready = serialize_observer_click_state(
            effect,
            context,
            20,
            ClickCompletionState::Ready,
            None,
            None,
        )
        .unwrap();
        let target_value =
            serialize_observer_click_target(effect, context, 20, observer_author, semantic)
                .unwrap();
        let mut snapshot = fixture_snapshot();
        snapshot.root.children.push(clickable_node(
            "completion-item-a",
            30,
            Some(target_value.clone()),
        ));
        snapshot.root.children.push(clickable_node(
            "completion-item-b",
            31,
            Some(
                serialize_observer_click_target(
                    effect,
                    context,
                    20,
                    observer_author,
                    "subtract_numbers|subtract_numbers(int,int)",
                )
                .unwrap(),
            ),
        ));
        snapshot
            .root
            .children
            .push(observer_node(observer_author, 40, observer_ready));

        let mut channel = ActionChannel::new();
        let outcome = channel
            .enqueue(&snapshot, "completion-item-a", UiAction::Click)
            .expect("queue observer-backed target");
        assert_eq!(
            channel
                .enqueue(&snapshot, "completion-item-b", UiAction::Click)
                .unwrap_err(),
            ActionError::TargetBusy {
                author_id: observer_author.to_owned()
            }
        );
        channel.drain_revalidated_into_events(&snapshot);

        let mut pending = snapshot.clone();
        pending
            .root
            .children
            .retain(|node| node.author_id.as_deref() != Some("completion-item-a"));
        let observer = pending
            .root
            .children
            .iter_mut()
            .find(|node| node.author_id.as_deref() == Some(observer_author))
            .unwrap();
        observer.value = serialize_observer_click_state(
            effect,
            context,
            21,
            ClickCompletionState::Pending,
            Some("completion-item-a"),
            Some(semantic),
        );
        channel.acknowledge_after_render(&pending);
        assert_eq!(
            terminal_receipt(&mut channel, outcome.receipt_id).status,
            ActionReceiptStatus::Dispatched
        );

        let observer = pending
            .root
            .children
            .iter_mut()
            .find(|node| node.author_id.as_deref() == Some(observer_author))
            .unwrap();
        observer.value = serialize_observer_click_applied(
            effect,
            context,
            21,
            "completion-item-a",
            semantic,
            "{\"result\":\"accepted\"}",
        );
        channel.acknowledge_after_render(&pending);
        let receipt = terminal_receipt(&mut channel, outcome.receipt_id);
        assert_eq!(receipt.status, ActionReceiptStatus::Applied);
        assert!(receipt
            .observed_value
            .as_deref()
            .is_some_and(|value| value.contains("terminal_detail")));
    }

    #[test]
    fn unique_dispatched_click_attribution_excludes_operator_and_concurrent_actions() {
        let mut snapshot = fixture_snapshot();
        snapshot
            .root
            .children
            .push(clickable_node("other-button", 99, None));

        let operator_only = ActionChannel::new();
        assert_eq!(
            operator_only.unique_dispatched_click_author_id(),
            None,
            "operator UI activity has no model action-channel attribution"
        );

        let mut one = ActionChannel::new();
        one.enqueue(&snapshot, "btn", UiAction::Click).unwrap();
        one.drain_revalidated_into_events(&snapshot);
        assert_eq!(
            one.unique_dispatched_click_author_id().as_deref(),
            Some("btn")
        );

        let mut concurrent = ActionChannel::new();
        concurrent
            .enqueue(&snapshot, "btn", UiAction::Click)
            .unwrap();
        concurrent
            .enqueue(&snapshot, "other-button", UiAction::Click)
            .unwrap();
        concurrent.drain_revalidated_into_events(&snapshot);
        assert_eq!(
            concurrent.unique_dispatched_click_author_id(),
            None,
            "two concurrent dispatched clicks are ambiguous and cannot advance an app observer"
        );
    }

    #[test]
    fn unique_dispatched_activation_preserves_exact_payload_and_plain_click_behavior() {
        let mut snapshot = fixture_snapshot();
        snapshot
            .root
            .children
            .push(clickable_node("other-button", 99, None));

        let mut payload = ActionChannel::new();
        payload
            .enqueue(
                &snapshot,
                "btn",
                UiAction::ClickWithPayload {
                    payload: r#"{"kind":"slash_command","command_id":"code-ref"}"#.to_owned(),
                },
            )
            .unwrap();
        payload.drain_revalidated_into_events(&snapshot);
        assert_eq!(
            payload.unique_dispatched_activation(),
            Some((
                "btn".to_owned(),
                Some(r#"{"kind":"slash_command","command_id":"code-ref"}"#.to_owned()),
                None,
            ))
        );
        assert_eq!(
            payload.unique_dispatched_click_author_id(),
            None,
            "the MT-033 plain-click attribution seam remains payload-blind"
        );

        let mut plain = ActionChannel::new();
        plain.enqueue(&snapshot, "btn", UiAction::Click).unwrap();
        plain.drain_revalidated_into_events(&snapshot);
        assert_eq!(
            plain.unique_dispatched_activation(),
            Some(("btn".to_owned(), None, None))
        );
        assert_eq!(
            plain.unique_dispatched_click_author_id().as_deref(),
            Some("btn")
        );

        let mut concurrent = ActionChannel::new();
        concurrent
            .enqueue(&snapshot, "btn", UiAction::Click)
            .unwrap();
        concurrent
            .enqueue(
                &snapshot,
                "other-button",
                UiAction::ClickWithPayload {
                    payload: "{}".to_owned(),
                },
            )
            .unwrap();
        concurrent.drain_revalidated_into_events(&snapshot);
        assert_eq!(concurrent.unique_dispatched_activation(), None);
    }

    #[test]
    fn persistent_observer_requires_exact_stable_target_and_exact_observer_transition() {
        #[derive(Clone, Copy)]
        enum Drift {
            None,
            TargetDisappears,
            Node,
            Role,
            Action,
            RawDeclaration,
            Semantic,
            Generation,
        }

        let effect = "atelier-hslink-insert";
        let context = "workspace-a/doc-a";
        let observer_author = "mt033.argus-action-completion";
        let target_author = "atelier-item-item-a";
        let semantic = "item-a|media|doc-a|revision-4|hash-before";

        for drift in [
            Drift::None,
            Drift::TargetDisappears,
            Drift::Node,
            Drift::Role,
            Drift::Action,
            Drift::RawDeclaration,
            Drift::Semantic,
            Drift::Generation,
        ] {
            let declaration = serialize_persistent_observer_click_target(
                effect,
                context,
                4,
                observer_author,
                semantic,
            )
            .unwrap();
            let ready = serialize_observer_click_state(
                effect,
                context,
                4,
                ClickCompletionState::Ready,
                None,
                None,
            )
            .unwrap();
            let mut snapshot = fixture_snapshot();
            snapshot.root.children.push(clickable_node(
                target_author,
                300,
                Some(declaration.clone()),
            ));
            snapshot
                .root
                .children
                .push(observer_node(observer_author, 301, ready));

            let mut channel = ActionChannel::new();
            let outcome = channel
                .enqueue(&snapshot, target_author, UiAction::Click)
                .expect("queue persistent observer target");
            channel.drain_revalidated_into_events(&snapshot);
            let mut post = snapshot;
            if matches!(drift, Drift::TargetDisappears) {
                post.root
                    .children
                    .retain(|node| node.author_id.as_deref() != Some(target_author));
            } else {
                let target = post
                    .root
                    .children
                    .iter_mut()
                    .find(|node| node.author_id.as_deref() == Some(target_author))
                    .unwrap();
                target.value = serialize_persistent_observer_click_target(
                    effect,
                    context,
                    5,
                    observer_author,
                    semantic,
                );
                match drift {
                    Drift::Node => target.node_id += 1,
                    Drift::Role => target.role = "ListItem".to_owned(),
                    Drift::Action => target.actions.clear(),
                    Drift::RawDeclaration => {
                        target.value = serialize_persistent_observer_click_target(
                            effect,
                            context,
                            5,
                            observer_author,
                            "item-b|media|doc-a|revision-4|hash-before",
                        )
                    }
                    _ => {}
                }
            }
            let post_semantic = if matches!(drift, Drift::Semantic) {
                "item-b|media|doc-a|revision-4|hash-before"
            } else {
                semantic
            };
            let post_generation = if matches!(drift, Drift::Generation) {
                6
            } else {
                5
            };
            post.root
                .children
                .iter_mut()
                .find(|node| node.author_id.as_deref() == Some(observer_author))
                .unwrap()
                .value = serialize_observer_click_applied(
                effect,
                context,
                post_generation,
                target_author,
                post_semantic,
                "{\"ref_kind\":\"media\",\"ref_value\":\"item-a\",\"revision\":5}",
            );
            channel.acknowledge_after_render(&post);
            let status = terminal_receipt(&mut channel, outcome.receipt_id).status;
            assert_eq!(
                status,
                if matches!(drift, Drift::None) {
                    ActionReceiptStatus::Applied
                } else {
                    ActionReceiptStatus::Indeterminate
                }
            );
        }

        // The pre-existing transient declaration keeps the disappearance rule; a mounted target does
        // not silently inherit persistent semantics from the new opt-in mode.
        let declaration =
            serialize_observer_click_target(effect, context, 4, observer_author, semantic).unwrap();
        let ready = serialize_observer_click_state(
            effect,
            context,
            4,
            ClickCompletionState::Ready,
            None,
            None,
        )
        .unwrap();
        let mut snapshot = fixture_snapshot();
        snapshot
            .root
            .children
            .push(clickable_node(target_author, 310, Some(declaration)));
        snapshot
            .root
            .children
            .push(observer_node(observer_author, 311, ready));
        let mut channel = ActionChannel::new();
        let outcome = channel
            .enqueue(&snapshot, target_author, UiAction::Click)
            .unwrap();
        channel.drain_revalidated_into_events(&snapshot);
        snapshot
            .root
            .children
            .iter_mut()
            .find(|node| node.author_id.as_deref() == Some(observer_author))
            .unwrap()
            .value = serialize_observer_click_applied(
            effect,
            context,
            5,
            target_author,
            semantic,
            "{\"result\":\"applied\"}",
        );
        channel.acknowledge_after_render(&snapshot);
        assert_eq!(
            terminal_receipt(&mut channel, outcome.receipt_id).status,
            ActionReceiptStatus::Indeterminate
        );
    }

    #[test]
    fn flexible_observer_accepts_absent_target_with_exact_applied_observer() {
        let (effect, context, observer, target, semantic) = (
            "graph-open-node",
            "workspace-a/graph-global",
            "mt042.graph-open-completion",
            "graph.retry",
            "retry|workspace-a|generation-8",
        );
        let mut snapshot = fixture_snapshot();
        snapshot.root.children.push(clickable_node(
            target,
            400,
            serialize_flexible_observer_click_target(effect, context, 8, observer, semantic),
        ));
        snapshot.root.children.push(observer_node(
            observer,
            401,
            serialize_observer_click_state(
                effect,
                context,
                8,
                ClickCompletionState::Ready,
                None,
                None,
            )
            .unwrap(),
        ));
        let mut channel = ActionChannel::new();
        let outcome = channel.enqueue(&snapshot, target, UiAction::Click).unwrap();
        channel.drain_revalidated_into_events(&snapshot);
        snapshot
            .root
            .children
            .retain(|node| node.author_id.as_deref() != Some(target));
        snapshot
            .root
            .children
            .iter_mut()
            .find(|node| node.author_id.as_deref() == Some(observer))
            .unwrap()
            .value = serialize_observer_click_applied(
            effect,
            context,
            9,
            target,
            semantic,
            "{\"graph_recovered\":true}",
        );
        channel.acknowledge_after_render(&snapshot);
        assert_eq!(
            terminal_receipt(&mut channel, outcome.receipt_id).status,
            ActionReceiptStatus::Applied
        );
    }

    #[test]
    fn flexible_observer_keeps_waiting_while_exact_target_is_disabled_pending() {
        let (effect, context, observer, target, semantic) = (
            "canvas-placement-mutation",
            "workspace-a/canvas-a",
            "canvas.placement-mutation-completion",
            "canvas.placement.p-1.remove",
            "remove|workspace-a|canvas-a|p-1",
        );
        let mut snapshot = fixture_snapshot();
        snapshot.root.children.push(clickable_node(
            target,
            405,
            serialize_flexible_observer_click_target(effect, context, 8, observer, semantic),
        ));
        snapshot.root.children.push(observer_node(
            observer,
            406,
            serialize_observer_click_state(
                effect,
                context,
                8,
                ClickCompletionState::Ready,
                None,
                None,
            )
            .unwrap(),
        ));
        let mut channel = ActionChannel::new();
        let outcome = channel.enqueue(&snapshot, target, UiAction::Click).unwrap();
        channel.drain_revalidated_into_events(&snapshot);

        let pending_target = top_level_node_mut(&mut snapshot, target);
        pending_target.disabled = true;
        pending_target.actions.clear();
        pending_target.value =
            serialize_flexible_observer_click_target(effect, context, 9, observer, semantic);
        top_level_node_mut(&mut snapshot, observer).value = serialize_observer_click_state(
            effect,
            context,
            9,
            ClickCompletionState::Pending,
            Some(target),
            Some(semantic),
        );
        channel.acknowledge_after_render(&snapshot);
        let pending_receipt = channel
            .receipts()
            .into_iter()
            .find(|receipt| receipt.receipt_id == outcome.receipt_id)
            .unwrap();
        assert_eq!(pending_receipt.status, ActionReceiptStatus::Dispatched);
        assert_eq!(channel.pending(), 1);

        snapshot
            .root
            .children
            .retain(|node| node.author_id.as_deref() != Some(target));
        top_level_node_mut(&mut snapshot, observer).value = serialize_observer_click_applied(
            effect,
            context,
            9,
            target,
            semantic,
            "{\"placement_absent_after_refresh\":true}",
        );
        channel.acknowledge_after_render(&snapshot);
        assert_eq!(
            terminal_receipt(&mut channel, outcome.receipt_id).status,
            ActionReceiptStatus::Applied
        );
    }

    #[test]
    fn flexible_observer_accepts_exact_advanced_target_with_typed_failure() {
        let (effect, context, observer, target, semantic) = (
            "graph-open-node",
            "workspace-a/graph-global",
            "mt042.graph-open-completion",
            "graph.retry",
            "retry|workspace-a|generation-8",
        );
        let mut snapshot = fixture_snapshot();
        snapshot.root.children.push(clickable_node(
            target,
            410,
            serialize_flexible_observer_click_target(effect, context, 8, observer, semantic),
        ));
        snapshot.root.children.push(observer_node(
            observer,
            411,
            serialize_observer_click_state(
                effect,
                context,
                8,
                ClickCompletionState::Ready,
                None,
                None,
            )
            .unwrap(),
        ));
        let mut channel = ActionChannel::new();
        let outcome = channel.enqueue(&snapshot, target, UiAction::Click).unwrap();
        channel.drain_revalidated_into_events(&snapshot);
        top_level_node_mut(&mut snapshot, target).value =
            serialize_flexible_observer_click_target(effect, context, 9, observer, semantic);
        top_level_node_mut(&mut snapshot, observer).value = serialize_observer_click_failure(
            effect,
            context,
            9,
            target,
            semantic,
            "graph_retry_transport: database unavailable",
            Some("{\"recovery_request_generation\":9}"),
        );
        channel.acknowledge_after_render(&snapshot);
        let receipt = terminal_receipt(&mut channel, outcome.receipt_id);
        assert_eq!(receipt.status, ActionReceiptStatus::Rejected);
        assert_eq!(
            receipt.rejection.as_deref(),
            Some("graph_retry_transport: database unavailable")
        );
    }

    #[test]
    fn flexible_observer_rejects_terminal_state_target_presence_counterfactuals() {
        let (effect, context, observer, target, semantic) = (
            "graph-open-node",
            "workspace-a/graph-global",
            "mt042.graph-open-completion",
            "graph.retry",
            "retry|workspace-a|generation-8",
        );
        for (target_present, terminal_state) in [
            (true, ClickCompletionState::Applied),
            (false, ClickCompletionState::Failed),
        ] {
            let mut snapshot = fixture_snapshot();
            snapshot.root.children.push(clickable_node(
                target,
                415,
                serialize_flexible_observer_click_target(effect, context, 8, observer, semantic),
            ));
            snapshot.root.children.push(observer_node(
                observer,
                416,
                serialize_observer_click_state(
                    effect,
                    context,
                    8,
                    ClickCompletionState::Ready,
                    None,
                    None,
                )
                .unwrap(),
            ));
            let mut channel = ActionChannel::new();
            let outcome = channel.enqueue(&snapshot, target, UiAction::Click).unwrap();
            channel.drain_revalidated_into_events(&snapshot);
            if target_present {
                top_level_node_mut(&mut snapshot, target).value =
                    serialize_flexible_observer_click_target(
                        effect, context, 9, observer, semantic,
                    );
            } else {
                snapshot
                    .root
                    .children
                    .retain(|node| node.author_id.as_deref() != Some(target));
            }
            top_level_node_mut(&mut snapshot, observer).value = match terminal_state {
                ClickCompletionState::Applied => serialize_observer_click_applied(
                    effect,
                    context,
                    9,
                    target,
                    semantic,
                    "{\"graph_recovered\":true}",
                ),
                ClickCompletionState::Failed => serialize_observer_click_failure(
                    effect,
                    context,
                    9,
                    target,
                    semantic,
                    "graph_retry_transport: database unavailable",
                    Some("{\"recovery_request_generation\":9}"),
                ),
                _ => unreachable!(),
            };
            channel.acknowledge_after_render(&snapshot);
            assert_eq!(
                terminal_receipt(&mut channel, outcome.receipt_id).status,
                ActionReceiptStatus::Indeterminate,
                "target_present={target_present} terminal_state={terminal_state:?}"
            );
        }
    }

    #[test]
    fn flexible_observer_present_target_drift_matrix_fails_closed() {
        #[derive(Clone, Copy)]
        enum Drift {
            Node,
            Role,
            Action,
            Declaration,
        }
        let (effect, context, observer, target, semantic) = (
            "graph-open-node",
            "workspace-a/graph-global",
            "mt042.graph-open-completion",
            "graph.retry",
            "retry|workspace-a|generation-8",
        );
        for drift in [Drift::Node, Drift::Role, Drift::Action, Drift::Declaration] {
            let mut snapshot = fixture_snapshot();
            snapshot.root.children.push(clickable_node(
                target,
                420,
                serialize_flexible_observer_click_target(effect, context, 8, observer, semantic),
            ));
            snapshot.root.children.push(observer_node(
                observer,
                421,
                serialize_observer_click_state(
                    effect,
                    context,
                    8,
                    ClickCompletionState::Ready,
                    None,
                    None,
                )
                .unwrap(),
            ));
            let mut channel = ActionChannel::new();
            let outcome = channel.enqueue(&snapshot, target, UiAction::Click).unwrap();
            channel.drain_revalidated_into_events(&snapshot);
            let post_target = top_level_node_mut(&mut snapshot, target);
            post_target.value =
                serialize_flexible_observer_click_target(effect, context, 9, observer, semantic);
            match drift {
                Drift::Node => post_target.node_id += 1,
                Drift::Role => post_target.role = "ListItem".to_owned(),
                Drift::Action => post_target.actions.clear(),
                Drift::Declaration => {
                    post_target.value = serialize_flexible_observer_click_target(
                        effect,
                        context,
                        9,
                        observer,
                        "retry|workspace-b|generation-8",
                    )
                }
            }
            top_level_node_mut(&mut snapshot, observer).value = serialize_observer_click_applied(
                effect,
                context,
                9,
                target,
                semantic,
                "{\"graph_recovered\":true}",
            );
            channel.acknowledge_after_render(&snapshot);
            assert_eq!(
                terminal_receipt(&mut channel, outcome.receipt_id).status,
                ActionReceiptStatus::Indeterminate
            );
        }
    }

    #[test]
    fn flexible_observer_present_target_requires_declaration_generation_advance() {
        let (effect, context, observer, target, semantic) = (
            "graph-open-node",
            "workspace-a/graph-global",
            "mt042.graph-open-completion",
            "graph.retry",
            "retry|workspace-a|generation-8",
        );
        let mut snapshot = fixture_snapshot();
        snapshot.root.children.push(clickable_node(
            target,
            430,
            serialize_flexible_observer_click_target(effect, context, 8, observer, semantic),
        ));
        snapshot.root.children.push(observer_node(
            observer,
            431,
            serialize_observer_click_state(
                effect,
                context,
                8,
                ClickCompletionState::Ready,
                None,
                None,
            )
            .unwrap(),
        ));
        let mut channel = ActionChannel::new();
        let outcome = channel.enqueue(&snapshot, target, UiAction::Click).unwrap();
        channel.drain_revalidated_into_events(&snapshot);
        top_level_node_mut(&mut snapshot, observer).value = serialize_observer_click_applied(
            effect,
            context,
            9,
            target,
            semantic,
            "{\"graph_recovered\":true}",
        );
        channel.acknowledge_after_render(&snapshot);
        assert_eq!(
            terminal_receipt(&mut channel, outcome.receipt_id).status,
            ActionReceiptStatus::Indeterminate
        );
    }

    #[test]
    fn flexible_observer_identity_mismatch_is_indeterminate() {
        let (effect, context, observer, target, semantic) = (
            "graph-open-node",
            "workspace-a/graph-global",
            "mt042.graph-open-completion",
            "graph.retry",
            "retry|workspace-a|generation-8",
        );
        let mut snapshot = fixture_snapshot();
        snapshot.root.children.push(clickable_node(
            target,
            440,
            serialize_flexible_observer_click_target(effect, context, 8, observer, semantic),
        ));
        snapshot.root.children.push(observer_node(
            observer,
            441,
            serialize_observer_click_state(
                effect,
                context,
                8,
                ClickCompletionState::Ready,
                None,
                None,
            )
            .unwrap(),
        ));
        let mut channel = ActionChannel::new();
        let outcome = channel.enqueue(&snapshot, target, UiAction::Click).unwrap();
        channel.drain_revalidated_into_events(&snapshot);
        top_level_node_mut(&mut snapshot, target).value =
            serialize_flexible_observer_click_target(effect, context, 9, observer, semantic);
        let post_observer = top_level_node_mut(&mut snapshot, observer);
        post_observer.node_id += 1;
        post_observer.value = serialize_observer_click_applied(
            effect,
            context,
            9,
            target,
            semantic,
            "{\"graph_recovered\":true}",
        );
        channel.acknowledge_after_render(&snapshot);
        assert_eq!(
            terminal_receipt(&mut channel, outcome.receipt_id).status,
            ActionReceiptStatus::Indeterminate
        );
    }

    #[test]
    fn observer_target_modes_remain_mutually_exclusive_regressions() {
        let (effect, context, observer, semantic) = ("effect", "context", "observer", "semantic");
        let transient = serialize_observer_click_target(effect, context, 1, observer, semantic)
            .and_then(|value| parse_click_completion_token(&value))
            .unwrap();
        let persistent =
            serialize_persistent_observer_click_target(effect, context, 1, observer, semantic)
                .and_then(|value| parse_click_completion_token(&value))
                .unwrap();
        let flexible =
            serialize_flexible_observer_click_target(effect, context, 1, observer, semantic)
                .and_then(|value| parse_click_completion_token(&value))
                .unwrap();
        assert!(!transient.persistent_target && !transient.flexible_target);
        assert!(persistent.persistent_target && !persistent.flexible_target);
        assert!(!flexible.persistent_target && flexible.flexible_target);
        let mut illegal = flexible;
        illegal.persistent_target = true;
        assert!(!illegal.valid_observer_target_declaration());
    }

    fn assert_terminal_observer_baseline_advances(baseline: String) {
        let effect = "wiki-overlay-action";
        let context = "workspace-a/projection-a/pane-4/source-revision-a";
        let observer_author = "wiki.action-status.projection-a";
        let target_author = "wiki.cancel.projection-a";
        let semantic = "cancel|draft-8|source-revision-a";
        let declaration =
            serialize_observer_click_target(effect, context, 20, observer_author, semantic)
                .unwrap();
        let mut snapshot = fixture_snapshot();
        snapshot
            .root
            .children
            .push(clickable_node(target_author, 70, Some(declaration)));
        snapshot
            .root
            .children
            .push(observer_node(observer_author, 71, baseline));

        let mut channel = ActionChannel::new();
        let outcome = channel
            .enqueue(&snapshot, target_author, UiAction::Click)
            .expect("queue next action from durable terminal baseline");
        channel.drain_revalidated_into_events(&snapshot);

        let mut applied = snapshot;
        applied
            .root
            .children
            .retain(|node| node.author_id.as_deref() != Some(target_author));
        applied
            .root
            .children
            .iter_mut()
            .find(|node| node.author_id.as_deref() == Some(observer_author))
            .unwrap()
            .value = serialize_observer_click_applied(
            effect,
            context,
            21,
            target_author,
            semantic,
            "{\"action\":\"cancel\",\"action_generation\":21}",
        );
        channel.acknowledge_after_render(&applied);

        assert_eq!(
            terminal_receipt(&mut channel, outcome.receipt_id).status,
            ActionReceiptStatus::Applied
        );
    }

    #[test]
    fn observer_applied_baseline_can_advance_to_next_exact_applied_generation() {
        let baseline = serialize_observer_click_applied(
            "wiki-overlay-action",
            "workspace-a/projection-a/pane-4/source-revision-a",
            20,
            "wiki.edit.projection-a",
            "edit|draft-8|source-revision-a",
            "{\"action\":\"edit\",\"action_generation\":20}",
        )
        .unwrap();
        assert_terminal_observer_baseline_advances(baseline);
    }

    #[test]
    fn observer_failed_baseline_can_advance_to_next_exact_applied_generation() {
        let baseline = serialize_observer_click_failure(
            "wiki-overlay-action",
            "workspace-a/projection-a/pane-4/source-revision-a",
            20,
            "wiki.save.projection-a",
            "save|draft-8|source-revision-a",
            "wiki_save_transport: unavailable",
            Some("{\"action\":\"save\",\"action_generation\":20}"),
        )
        .unwrap();
        assert_terminal_observer_baseline_advances(baseline);
    }

    #[test]
    fn unchanged_durable_terminal_cannot_acknowledge_the_next_action() {
        let effect = "wiki-overlay-action";
        let context = "workspace-a/projection-a/pane-4/source-revision-a";
        let observer_author = "wiki.action-status.projection-a";
        let target_author = "wiki.cancel.projection-a";
        let semantic = "cancel|draft-8|source-revision-a";
        let baseline = serialize_observer_click_applied(
            effect,
            context,
            20,
            "wiki.edit.projection-a",
            "edit|draft-8|source-revision-a",
            "{\"action\":\"edit\",\"action_generation\":20}",
        )
        .unwrap();
        let declaration =
            serialize_observer_click_target(effect, context, 20, observer_author, semantic)
                .unwrap();
        let mut snapshot = fixture_snapshot();
        snapshot
            .root
            .children
            .push(clickable_node(target_author, 70, Some(declaration)));
        snapshot
            .root
            .children
            .push(observer_node(observer_author, 71, baseline));

        let mut channel = ActionChannel::new();
        let outcome = channel
            .enqueue(&snapshot, target_author, UiAction::Click)
            .unwrap();
        channel.drain_revalidated_into_events(&snapshot);
        snapshot
            .root
            .children
            .retain(|node| node.author_id.as_deref() != Some(target_author));
        channel.acknowledge_after_render(&snapshot);

        assert_eq!(
            terminal_receipt(&mut channel, outcome.receipt_id).status,
            ActionReceiptStatus::Indeterminate
        );
    }

    #[test]
    fn pending_observer_baseline_is_rejected_for_a_new_action_registration() {
        let effect = "wiki-overlay-action";
        let context = "workspace-a/projection-a/pane-4/source-revision-a";
        let observer_author = "wiki.action-status.projection-a";
        let target_author = "wiki.cancel.projection-a";
        let semantic = "cancel|draft-8|source-revision-a";
        let declaration =
            serialize_observer_click_target(effect, context, 20, observer_author, semantic)
                .unwrap();
        let pending = serialize_observer_click_state(
            effect,
            context,
            20,
            ClickCompletionState::Pending,
            Some("wiki.save.projection-a"),
            Some("save|draft-8|source-revision-a"),
        )
        .unwrap();
        let mut snapshot = fixture_snapshot();
        snapshot
            .root
            .children
            .push(clickable_node(target_author, 70, Some(declaration)));
        snapshot
            .root
            .children
            .push(observer_node(observer_author, 71, pending));
        let target = snapshot.find_by_author_id(target_author).unwrap();

        assert!(pending_click_completion(&snapshot, target, &UiAction::Click).is_none());
    }

    #[test]
    fn observer_failed_completion_is_a_causally_bound_rejected_receipt() {
        let effect = "wiki-overlay-action";
        let context = "workspace-a/projection-a/pane-4/source-revision-a";
        let observer_author = "wiki.action-status.projection-a";
        let target_author = "wiki.save.projection-a";
        let semantic = "save|draft-7|source-revision-a";
        let ready = serialize_observer_click_state(
            effect,
            context,
            12,
            ClickCompletionState::Ready,
            None,
            None,
        )
        .unwrap();
        let declaration =
            serialize_observer_click_target(effect, context, 12, observer_author, semantic)
                .unwrap();
        let mut snapshot = fixture_snapshot();
        snapshot
            .root
            .children
            .push(clickable_node(target_author, 70, Some(declaration)));
        snapshot
            .root
            .children
            .push(observer_node(observer_author, 71, ready));

        let mut channel = ActionChannel::new();
        let outcome = channel
            .enqueue(&snapshot, target_author, UiAction::Click)
            .expect("queue observer-backed wiki save");
        channel.drain_revalidated_into_events(&snapshot);

        let mut failed = snapshot;
        failed
            .root
            .children
            .retain(|node| node.author_id.as_deref() != Some(target_author));
        failed
            .root
            .children
            .iter_mut()
            .find(|node| node.author_id.as_deref() == Some(observer_author))
            .unwrap()
            .value = serialize_observer_click_failure(
            effect,
            context,
            13,
            target_author,
            semantic,
            "wiki_save_transport: database unavailable",
            Some("{\"action\":\"save\",\"action_generation\":13}"),
        );
        channel.acknowledge_after_render(&failed);

        let receipt = terminal_receipt(&mut channel, outcome.receipt_id);
        assert_eq!(receipt.status, ActionReceiptStatus::Rejected);
        assert_eq!(
            receipt.rejection.as_deref(),
            Some("wiki_save_transport: database unavailable")
        );
        assert_eq!(
            receipt.observed_value,
            failed
                .root
                .children
                .iter()
                .find(|node| node.author_id.as_deref() == Some(observer_author))
                .unwrap()
                .value
        );
    }

    #[test]
    fn observer_failure_cannot_reject_a_different_or_stale_request() {
        let effect = "wiki-overlay-action";
        let context = "workspace-a/projection-a/pane-4/source-revision-a";
        let observer_author = "wiki.action-status.projection-a";
        let target_author = "wiki.save.projection-a";
        let semantic = "save|draft-7|source-revision-a";
        let ready = serialize_observer_click_state(
            effect,
            context,
            20,
            ClickCompletionState::Ready,
            None,
            None,
        )
        .unwrap();
        let declaration =
            serialize_observer_click_target(effect, context, 20, observer_author, semantic)
                .unwrap();
        let base_snapshot = || {
            let mut snapshot = fixture_snapshot();
            snapshot.root.children.push(clickable_node(
                target_author,
                80,
                Some(declaration.clone()),
            ));
            snapshot
                .root
                .children
                .push(observer_node(observer_author, 81, ready.clone()));
            snapshot
        };

        for (label, failed_context, generation, failed_target, failed_semantic) in [
            (
                "workspace/context",
                "workspace-b/projection-a/pane-4/source-revision-a",
                21,
                target_author,
                semantic,
            ),
            ("generation", context, 20, target_author, semantic),
            ("target", context, 21, "wiki.cancel.projection-a", semantic),
            (
                "semantic",
                context,
                21,
                target_author,
                "save|different-draft|source-revision-a",
            ),
        ] {
            let snapshot = base_snapshot();
            let mut channel = ActionChannel::new();
            let outcome = channel
                .enqueue(&snapshot, target_author, UiAction::Click)
                .unwrap();
            channel.drain_revalidated_into_events(&snapshot);
            let mut failed = snapshot;
            failed
                .root
                .children
                .retain(|node| node.author_id.as_deref() != Some(target_author));
            failed
                .root
                .children
                .iter_mut()
                .find(|node| node.author_id.as_deref() == Some(observer_author))
                .unwrap()
                .value = serialize_observer_click_failure(
                effect,
                failed_context,
                generation,
                failed_target,
                failed_semantic,
                "wiki_save_conflict: stale source",
                Some("{\"action\":\"save\",\"action_generation\":21}"),
            );
            channel.acknowledge_after_render(&failed);
            assert_eq!(
                terminal_receipt(&mut channel, outcome.receipt_id).status,
                ActionReceiptStatus::Indeterminate,
                "{label} drift cannot reject the pending request"
            );
        }
    }

    #[test]
    fn observer_completion_identity_context_generation_and_semantic_drift_are_indeterminate() {
        let effect = "code-completion-accept";
        let context = "file:///workspace/main.cpp@2";
        let observer_author = "code-editor.completion-observer";
        let semantic = "add_numbers|add_numbers(int,int)";
        let ready = serialize_observer_click_state(
            effect,
            context,
            9,
            ClickCompletionState::Ready,
            None,
            None,
        )
        .unwrap();
        let declaration =
            serialize_observer_click_target(effect, context, 9, observer_author, semantic).unwrap();
        let base_snapshot = || {
            let mut snapshot = fixture_snapshot();
            snapshot.root.children.push(clickable_node(
                "completion-item",
                50,
                Some(declaration.clone()),
            ));
            snapshot
                .root
                .children
                .push(observer_node(observer_author, 60, ready.clone()));
            snapshot
        };

        for (label, post_effect, post_context, post_generation, post_target, post_semantic) in [
            ("effect", "wrong", context, 10, "completion-item", semantic),
            (
                "context",
                effect,
                "file:///other.cpp@2",
                10,
                "completion-item",
                semantic,
            ),
            (
                "generation",
                effect,
                context,
                11,
                "completion-item",
                semantic,
            ),
            ("target", effect, context, 10, "other-item", semantic),
            (
                "semantic",
                effect,
                context,
                10,
                "completion-item",
                "different",
            ),
        ] {
            let snapshot = base_snapshot();
            let mut channel = ActionChannel::new();
            let outcome = channel
                .enqueue(&snapshot, "completion-item", UiAction::Click)
                .unwrap();
            channel.drain_revalidated_into_events(&snapshot);
            let mut post = snapshot;
            post.root
                .children
                .retain(|node| node.author_id.as_deref() != Some("completion-item"));
            let observer = post
                .root
                .children
                .iter_mut()
                .find(|node| node.author_id.as_deref() == Some(observer_author))
                .unwrap();
            observer.value = serialize_observer_click_state(
                post_effect,
                post_context,
                post_generation,
                ClickCompletionState::Applied,
                Some(post_target),
                Some(post_semantic),
            );
            channel.acknowledge_after_render(&post);
            assert_eq!(
                terminal_receipt(&mut channel, outcome.receipt_id).status,
                ActionReceiptStatus::Indeterminate,
                "{label} drift"
            );
        }

        let snapshot = base_snapshot();
        let mut channel = ActionChannel::new();
        let outcome = channel
            .enqueue(&snapshot, "completion-item", UiAction::Click)
            .unwrap();
        let mut dispatch = snapshot.clone();
        dispatch
            .root
            .children
            .iter_mut()
            .find(|node| node.author_id.as_deref() == Some(observer_author))
            .unwrap()
            .role = "Group".to_owned();
        channel.drain_revalidated_into_events(&dispatch);
        let mut post = dispatch;
        post.root
            .children
            .retain(|node| node.author_id.as_deref() != Some("completion-item"));
        post.root
            .children
            .iter_mut()
            .find(|node| node.author_id.as_deref() == Some(observer_author))
            .unwrap()
            .value = serialize_observer_click_state(
            effect,
            context,
            10,
            ClickCompletionState::Applied,
            Some("completion-item"),
            Some(semantic),
        );
        channel.acknowledge_after_render(&post);
        assert_eq!(
            terminal_receipt(&mut channel, outcome.receipt_id).status,
            ActionReceiptStatus::Indeterminate,
            "observer dispatch identity drift must fail closed"
        );
    }

    #[test]
    fn reserved_token_parser_is_bounded_and_rejects_unknown_fields_without_claiming_applied() {
        let valid = serialize_same_target_click_completion(
            "image-modal-open",
            "workspace-a/image-1",
            1,
            ClickCompletionState::Ready,
        )
        .unwrap();
        let mut unknown: serde_json::Value = serde_json::from_str(&valid).unwrap();
        unknown["surprise"] = serde_json::json!(true);
        let unknown = unknown.to_string();
        assert!(parse_click_completion_token(&unknown).is_none());
        assert!(
            parse_click_completion_token(&"x".repeat(MAX_CLICK_COMPLETION_TOKEN_BYTES + 1))
                .is_none()
        );
        assert!(serialize_same_target_click_completion(
            "",
            "workspace-a/image-1",
            1,
            ClickCompletionState::Ready
        )
        .is_none());
        assert!(serialize_observer_click_state(
            "code-completion-accept",
            "context",
            1,
            ClickCompletionState::Pending,
            None,
            None,
        )
        .is_none());
        assert!(serialize_observer_click_failure(
            "wiki-overlay-action",
            "context",
            2,
            "wiki.save.projection-a",
            "save|draft-1",
            &"x".repeat(MAX_CLICK_COMPLETION_ERROR_BYTES + 1),
            None,
        )
        .is_none());
        assert!(serialize_observer_click_failure(
            "wiki-overlay-action",
            "context",
            2,
            "wiki.save.projection-a",
            "save|draft-1",
            "typed\ncontrol",
            None,
        )
        .is_none());
        assert!(serialize_observer_click_applied(
            "wiki-overlay-action",
            "context",
            2,
            "wiki.save.projection-a",
            "save|draft-1",
            &"x".repeat(MAX_CLICK_COMPLETION_DETAIL_BYTES + 1),
        )
        .is_none());
        let normal_observer = serialize_observer_click_state(
            "code-completion-accept",
            "context",
            2,
            ClickCompletionState::Applied,
            Some("completion-item"),
            Some("semantic"),
        )
        .unwrap();
        assert!(
            !normal_observer.contains("terminal_error"),
            "Ready/Pending/Applied serialization remains backward-compatible"
        );
        assert!(
            !normal_observer.contains("terminal_detail"),
            "legacy observer state cannot leak a prior terminal detail"
        );
        let mut ready_with_stale_detail: serde_json::Value = serde_json::from_str(
            &serialize_observer_click_state(
                "code-completion-accept",
                "context",
                3,
                ClickCompletionState::Ready,
                None,
                None,
            )
            .unwrap(),
        )
        .unwrap();
        ready_with_stale_detail["terminal_detail"] = serde_json::json!("stale-secret");
        let parsed = parse_click_completion_token(&ready_with_stale_detail.to_string()).unwrap();
        assert!(
            !parsed.valid_observer_state(),
            "Ready cannot carry stale terminal detail into a new request"
        );

        let mut snapshot = fixture_snapshot();
        snapshot.root.children[0].value = Some(unknown);
        let mut channel = ActionChannel::new();
        let outcome = channel
            .enqueue(&snapshot, "btn", UiAction::Click)
            .expect("a malformed opt-in token does not block the underlying generic click");
        channel.drain_revalidated_into_events(&snapshot);
        channel.acknowledge_after_render(&snapshot);
        assert_eq!(
            terminal_receipt(&mut channel, outcome.receipt_id).status,
            ActionReceiptStatus::Indeterminate,
            "malformed token never upgrades a generic click"
        );
    }

    #[test]
    fn no_op_click_is_indeterminate_and_releases_target_lease() {
        let snap = fixture_snapshot();
        let mut chan = ActionChannel::new();
        let outcome = chan.enqueue(&snap, "btn", UiAction::Click).unwrap();
        assert_eq!(chan.drain_revalidated_into_events(&snap).len(), 1);
        chan.acknowledge_after_render(&snap);
        let receipt = chan
            .receipts()
            .into_iter()
            .find(|receipt| receipt.receipt_id == outcome.receipt_id)
            .unwrap();
        assert_eq!(receipt.status, ActionReceiptStatus::Indeterminate);
        assert_eq!(chan.pending(), 0);
        assert!(chan.enqueue(&snap, "btn", UiAction::Click).is_ok());
    }

    #[test]
    fn disappeared_click_target_is_never_reported_applied() {
        let snap = fixture_snapshot();
        let mut chan = ActionChannel::new();
        let outcome = chan.enqueue(&snap, "btn", UiAction::Click).unwrap();
        assert_eq!(chan.drain_revalidated_into_events(&snap).len(), 1);
        let mut observed = snap.clone();
        observed
            .root
            .children
            .retain(|node| node.author_id.as_deref() != Some("btn"));
        chan.acknowledge_after_render(&observed);
        let receipt = chan
            .receipts()
            .into_iter()
            .find(|receipt| receipt.receipt_id == outcome.receipt_id)
            .unwrap();
        assert_eq!(receipt.status, ActionReceiptStatus::Indeterminate);
        assert_ne!(receipt.status, ActionReceiptStatus::Applied);
        assert_eq!(chan.pending(), 0);
    }

    #[test]
    fn generic_click_change_is_still_indeterminate_without_action_specific_predicate() {
        let snap = fixture_snapshot();
        let mut chan = ActionChannel::new();
        let outcome = chan.enqueue(&snap, "btn", UiAction::Click).unwrap();
        assert_eq!(chan.drain_revalidated_into_events(&snap).len(), 1);
        let mut observed = snap.clone();
        observed.root.children[0].value = Some("activated".to_owned());
        chan.acknowledge_after_render(&observed);
        let receipt = chan
            .receipts()
            .into_iter()
            .find(|receipt| receipt.receipt_id == outcome.receipt_id)
            .unwrap();
        assert_eq!(receipt.status, ActionReceiptStatus::Indeterminate);
        assert!(receipt
            .rejection
            .as_deref()
            .is_some_and(|reason| reason.contains("no action-specific completion predicate")));
    }

    #[test]
    fn already_equal_set_value_is_indeterminate_not_false_applied() {
        let mut snap = fixture_snapshot();
        snap.root.children[1].value = Some("already".to_owned());
        let mut chan = ActionChannel::new();
        let outcome = chan
            .enqueue(
                &snap,
                "field",
                UiAction::SetValue {
                    text: "already".to_owned(),
                },
            )
            .unwrap();
        assert_eq!(chan.drain_revalidated_into_events(&snap).len(), 1);
        chan.acknowledge_after_render(&snap);
        let receipt = chan
            .receipts()
            .into_iter()
            .find(|receipt| receipt.receipt_id == outcome.receipt_id)
            .unwrap();
        assert_eq!(receipt.status, ActionReceiptStatus::Indeterminate);
        assert_ne!(receipt.status, ActionReceiptStatus::Applied);
    }

    #[test]
    fn semantically_equal_normalized_set_value_is_indeterminate() {
        let mut snap = fixture_snapshot();
        snap.root.children[1].id = "settings-editor-word-wrap".to_owned();
        snap.root.children[1].author_id = Some("settings-editor-word-wrap".to_owned());
        snap.root.children[1].value = Some("On (viewport)".to_owned());
        let mut chan = ActionChannel::new();
        let outcome = chan
            .enqueue(
                &snap,
                "settings-editor-word-wrap",
                UiAction::SetValue {
                    text: "on".to_owned(),
                },
            )
            .unwrap();
        assert_eq!(chan.drain_revalidated_into_events(&snap).len(), 1);
        chan.acknowledge_after_render(&snap);
        let receipt = chan
            .receipts()
            .into_iter()
            .find(|receipt| receipt.receipt_id == outcome.receipt_id)
            .unwrap();
        assert_eq!(receipt.status, ActionReceiptStatus::Indeterminate);
        assert_ne!(receipt.status, ActionReceiptStatus::Applied);
    }

    #[test]
    fn reused_node_id_with_changed_role_cannot_acknowledge_set_value() {
        let snap = fixture_snapshot();
        let mut chan = ActionChannel::new();
        let outcome = chan
            .enqueue(
                &snap,
                "field",
                UiAction::SetValue {
                    text: "after".to_owned(),
                },
            )
            .unwrap();
        assert_eq!(chan.drain_revalidated_into_events(&snap).len(), 1);
        let mut observed = snap.clone();
        observed.root.children[1].role = "Slider".to_owned();
        observed.root.children[1].value = Some("after".to_owned());
        chan.acknowledge_after_render(&observed);
        let receipt = chan
            .receipts()
            .into_iter()
            .find(|receipt| receipt.receipt_id == outcome.receipt_id)
            .unwrap();
        assert_eq!(receipt.status, ActionReceiptStatus::Rejected);
        assert_ne!(receipt.status, ActionReceiptStatus::Applied);
    }

    #[test]
    fn same_role_same_node_replacement_reaching_value_is_indeterminate() {
        let snap = fixture_snapshot();
        let mut chan = ActionChannel::new();
        let outcome = chan
            .enqueue(
                &snap,
                "field",
                UiAction::SetValue {
                    text: "after".to_owned(),
                },
            )
            .unwrap();
        assert_eq!(chan.drain_revalidated_into_events(&snap).len(), 1);

        // A replacement control can reuse author_id, NodeId, role and supported actions while a
        // concurrent writer happens to publish the requested value. Snapshot identity/value alone
        // cannot causally attribute that mutation to Argus.
        let mut replacement = snap.clone();
        replacement.root.children[1].value = Some("after".to_owned());
        chan.acknowledge_after_render(&replacement);
        let receipt = chan
            .receipts()
            .into_iter()
            .find(|receipt| receipt.receipt_id == outcome.receipt_id)
            .unwrap();
        assert_eq!(receipt.status, ActionReceiptStatus::Indeterminate);
        assert!(receipt
            .rejection
            .as_deref()
            .is_some_and(|reason| reason.contains("no causal mutation token")));
    }

    #[test]
    fn expired_in_flight_action_releases_target_lease() {
        let snap = fixture_snapshot();
        let mut chan = ActionChannel::new();
        let first = chan
            .enqueue(
                &snap,
                "field",
                UiAction::SetValue {
                    text: "first".to_owned(),
                },
            )
            .unwrap();
        assert_eq!(chan.drain_revalidated_into_events(&snap).len(), 1);
        chan.in_flight[0].enqueued_at =
            Instant::now() - ACTION_LEASE_TIMEOUT - Duration::from_secs(1);
        assert!(chan
            .enqueue(
                &snap,
                "field",
                UiAction::SetValue {
                    text: "second".to_owned(),
                },
            )
            .is_ok());
        let expired = chan
            .receipts()
            .into_iter()
            .find(|receipt| receipt.receipt_id == first.receipt_id)
            .unwrap();
        assert_eq!(expired.status, ActionReceiptStatus::Indeterminate);
        assert!(expired
            .rejection
            .as_deref()
            .is_some_and(|reason| reason.contains("deadline elapsed")));
    }

    #[test]
    fn legacy_drain_never_claims_applied_without_post_render_observation() {
        let snap = fixture_snapshot();
        let mut chan = ActionChannel::new();
        let outcome = chan.enqueue(&snap, "btn", UiAction::Click).unwrap();
        assert_eq!(chan.drain_into_events().len(), 1);
        let receipt = chan
            .receipts()
            .into_iter()
            .find(|receipt| receipt.receipt_id == outcome.receipt_id)
            .unwrap();
        assert_eq!(receipt.status, ActionReceiptStatus::Indeterminate);
        assert_eq!(chan.pending(), 0);
    }

    #[test]
    fn native_and_replace_value_require_exact_post_render_readback() {
        for action in [
            UiAction::NativeSetValue {
                text: "expected".to_owned(),
            },
            UiAction::ReplaceSelectedText {
                text: "expected".to_owned(),
            },
        ] {
            let snap = fixture_snapshot();
            let mut chan = ActionChannel::new();
            let outcome = chan.enqueue(&snap, "field", action).unwrap();
            assert_eq!(chan.drain_revalidated_into_events(&snap).len(), 1);
            let mut observed = snap.clone();
            observed.root.children[1].value = Some("not-expected".to_owned());
            chan.acknowledge_after_render(&observed);
            let receipt = chan
                .receipts()
                .into_iter()
                .find(|receipt| receipt.receipt_id == outcome.receipt_id)
                .unwrap();
            assert_eq!(receipt.status, ActionReceiptStatus::Rejected);
            assert_eq!(chan.pending(), 0);
        }
    }

    #[test]
    fn simultaneous_same_target_mutations_admit_exactly_one_until_acknowledged() {
        use std::sync::{Arc, Barrier, Mutex};

        let snapshot = Arc::new(fixture_snapshot());
        let channel = Arc::new(Mutex::new(ActionChannel::new()));
        let barrier = Arc::new(Barrier::new(3));
        let workers = ["one", "two"].map(|text| {
            let snapshot = Arc::clone(&snapshot);
            let channel = Arc::clone(&channel);
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                barrier.wait();
                channel
                    .lock()
                    .unwrap()
                    .enqueue(
                        &snapshot,
                        "field",
                        UiAction::SetValue {
                            text: text.to_owned(),
                        },
                    )
                    .map(|_| ())
            })
        });
        barrier.wait();
        let results = workers.map(|worker| worker.join().expect("mutation worker"));
        assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
        assert_eq!(
            results
                .iter()
                .filter(|result| matches!(result, Err(ActionError::TargetBusy { .. })))
                .count(),
            1
        );
        assert_eq!(channel.lock().unwrap().pending(), 1);
    }

    #[test]
    fn settings_domains_reject_invalid_and_utf8_swatch_without_panicking() {
        let mut snap = fixture_snapshot();
        let node = &mut snap.root.children[1];
        node.id = "settings-editor-word-wrap".to_owned();
        node.author_id = Some("settings-editor-word-wrap".to_owned());
        let mut chan = ActionChannel::new();
        assert!(matches!(
            chan.enqueue(
                &snap,
                "settings-editor-word-wrap",
                UiAction::SetValue {
                    text: "diagonal".into()
                }
            ),
            Err(ActionError::InvalidValue { .. })
        ));
        snap.root.children[1].id = "settings-syntax-swatch-keyword".to_owned();
        snap.root.children[1].author_id = Some("settings-syntax-swatch-keyword".to_owned());
        assert!(matches!(
            chan.enqueue(
                &snap,
                "settings-syntax-swatch-keyword",
                UiAction::SetValue {
                    text: "#aéabc".into()
                }
            ),
            Err(ActionError::InvalidValue { .. })
        ));
        snap.root.children[1].id = "settings-keybind-row-open_find".to_owned();
        snap.root.children[1].author_id = Some("settings-keybind-row-open_find".to_owned());
        assert!(matches!(
            chan.enqueue(
                &snap,
                "settings-keybind-row-open_find",
                UiAction::SetValue {
                    text: "Ctrl+DefinitelyNotAKey".into()
                }
            ),
            Err(ActionError::InvalidValue { .. })
        ));
    }

    // ══════════════════════════════════════════════════════════════════════════════════════════════
    // MT-113 — an over-budget author_id can no longer fail SILENTLY (AC-113-3, AC-113-4)
    // ══════════════════════════════════════════════════════════════════════════════════════════════

    /// AC-113-3, half one: composing a token around an author-id-shaped field that overruns its budget
    /// is an AUTHORING defect, and it is now LOUD in debug builds instead of returning a quiet `None`.
    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "over its 256-byte budget")]
    fn mt113_over_budget_pending_target_is_loud_at_authoring_time() {
        let oversized = "x".repeat(MAX_CLICK_COMPLETION_AUTHOR_BYTES + 1);
        let _ = serialize_observer_click_state(
            "find-in-files.bookmark-persist",
            "find-in-files.bookmark:ws-1",
            1,
            ClickCompletionState::Pending,
            Some(&oversized),
            Some("remove|bookmark-1"),
        );
    }

    /// AC-113-3, same rule for the observer's own id.
    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "over its 256-byte budget")]
    fn mt113_over_budget_observer_author_id_is_loud_at_authoring_time() {
        let oversized = "x".repeat(MAX_CLICK_COMPLETION_AUTHOR_BYTES + 1);
        let _ = serialize_flexible_observer_click_target(
            "find-in-files.bookmark-persist",
            "find-in-files.bookmark:ws-1",
            1,
            &oversized,
            "remove|bookmark-1",
        );
    }

    /// AC-113-3, half two: when a completion token genuinely cannot be composed, the product publishes
    /// the TYPED unavailable marker and the canonical receipt NAMES the exact field, size and budget.
    /// Before MT-113 this surfaced as an absent value and a generic "malformed" rejection that told an
    /// operator or a model nothing about why the control could never terminalise.
    #[test]
    fn mt113_completion_unavailable_marker_names_the_failure_at_the_proof_surface() {
        let (effect, context, observer, target, semantic) = (
            "find-in-files.bookmark-persist",
            "find-in-files.bookmark:ws-1",
            "find-in-files.bookmark-completion",
            "find-in-files.bookmark-remove.deadbeef",
            "remove|bookmark-1",
        );
        let marker = click_completion_unavailable_value(
            effect,
            context,
            4,
            "pending_target",
            304,
            MAX_CLICK_COMPLETION_AUTHOR_BYTES,
        )
        .expect("the unavailable marker is itself bounded and always serializes");

        // It can NEVER be mistaken for an acknowledgement.
        assert!(
            parse_click_completion_token(&marker).is_none(),
            "the unavailable marker must not parse as a completion token"
        );
        let parsed = parse_click_completion_unavailable(&marker).expect("marker round-trips");
        assert_eq!(parsed.field, "pending_target");
        assert_eq!(parsed.bytes, 304);
        assert_eq!(parsed.budget, MAX_CLICK_COMPLETION_AUTHOR_BYTES);
        assert!(
            parse_click_completion_unavailable(
                &serialize_observer_click_state(
                    effect,
                    context,
                    4,
                    ClickCompletionState::Ready,
                    None,
                    None
                )
                .unwrap()
            )
            .is_none(),
            "a real token must never parse as an unavailable marker"
        );

        let mut snapshot = fixture_snapshot();
        snapshot.root.children.push(clickable_node(
            target,
            400,
            serialize_flexible_observer_click_target(effect, context, 3, observer, semantic),
        ));
        snapshot.root.children.push(observer_node(
            observer,
            401,
            serialize_observer_click_state(
                effect,
                context,
                3,
                ClickCompletionState::Ready,
                None,
                None,
            )
            .unwrap(),
        ));
        let mut channel = ActionChannel::new();
        let outcome = channel
            .enqueue(&snapshot, target, UiAction::Click)
            .expect("queue observer-backed bookmark Remove");
        channel.drain_revalidated_into_events(&snapshot);
        snapshot
            .root
            .children
            .retain(|node| node.author_id.as_deref() != Some(target));
        top_level_node_mut(&mut snapshot, observer).value = Some(marker);
        channel.acknowledge_after_render(&snapshot);

        let receipt = terminal_receipt(&mut channel, outcome.receipt_id);
        assert_eq!(
            receipt.status,
            ActionReceiptStatus::Indeterminate,
            "an unavailable token still fails CLOSED - it never becomes Applied"
        );
        let rejection = receipt
            .rejection
            .expect("an indeterminate receipt must carry a reason");
        for expected in [
            "completion token unavailable",
            "pending_target",
            "304",
            "256",
        ] {
            assert!(
                rejection.contains(expected),
                "the receipt must name {expected}; got {rejection}"
            );
        }
    }

    /// AC-113-4: the `pending_target` (256 B) versus `context` (512 B) asymmetry can no longer make a
    /// synchronous control and its asynchronous sibling diverge, because composition is bounded to the
    /// STRICTER budget. An id at exactly the author budget is legal in BOTH fields; one byte more is
    /// legal in neither (the author field asserts, the context field cannot receive an id at all
    /// because nothing composes one that long any more).
    #[test]
    fn mt113_author_budget_is_the_stricter_of_the_two_so_siblings_cannot_diverge() {
        const {
            assert!(
                MAX_CLICK_COMPLETION_AUTHOR_BYTES <= MAX_CLICK_COMPLETION_CONTEXT_BYTES,
                "the author budget must remain the stricter of the two"
            );
        }
        let at_budget = "a".repeat(MAX_CLICK_COMPLETION_AUTHOR_BYTES);
        assert!(
            serialize_observer_click_state(
                "find-in-files.bookmark-persist",
                "find-in-files.bookmark:ws-1",
                1,
                ClickCompletionState::Pending,
                Some(&at_budget),
                Some("remove|bookmark-1"),
            )
            .is_some(),
            "an id at exactly the author budget must be a legal pending_target"
        );
        assert!(
            serialize_same_target_click_completion(
                "find-in-files.bookmark-restore",
                &at_budget,
                1,
                ClickCompletionState::Applied,
            )
            .is_some(),
            "the SAME id must be legal as the synchronous sibling's context"
        );
        assert_eq!(
            crate::find_in_files::MAX_COMPLETION_TARGET_AUTHOR_BYTES,
            MAX_CLICK_COMPLETION_AUTHOR_BYTES,
            "the product composer must bind to the canonical contract constant, not a copy"
        );
    }
}
