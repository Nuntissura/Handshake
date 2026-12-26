//! The egui host's MCP sessions: `mcp_wire::session` bound to egui.

// The tests below read these through `use super::*`.

use std::sync::{Arc, Mutex, TryLockError};
use std::time::Duration;

use crate::accessibility::UiTreeSnapshot;
use crate::mcp::action::ActionChannel;
use crate::mcp::argus::ArgusMethod;
use crate::mcp::attribution::{agent_id_for_token, ActionLog};
use crate::mcp::host::EguiHost;
use crate::mcp::leases::{LeaseError, LeaseKind, LeaseRegistry, DEFAULT_LEASE_TIMEOUT};
use crate::mcp::screenshot::{ScreenshotError, ScreenshotResult};
use crate::mcp::tools::{dispatch_request, McpError, McpRequest, McpResponse, SessionToken};

#[cfg(test)]
use crate::mcp::tools::ERR_LEASE_TIMEOUT;

pub use mcp_wire::session::*;

pub type McpSession = mcp_wire::session::McpSession<EguiHost>;
pub type SwarmSafetyState = mcp_wire::session::SwarmSafetyState<EguiHost>;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accessibility::{UiTreeNode, UiTreeSnapshot};
    use crate::mcp::screenshot::screenshot_from_png;

    fn snap() -> UiTreeSnapshot {
        let button = UiTreeNode {
            id: "btn".to_owned(),
            author_id: Some("btn".to_owned()),
            node_id: 10,
            role: "Button".to_owned(),
            label: Some("Go".to_owned()),
            value: None,
            disabled: false,
            actions: vec!["Click".to_owned(), "Focus".to_owned()],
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
            children: vec![button],
        };
        UiTreeSnapshot {
            root,
            captured_at_utc: "0Z".to_owned(),
            viewport: None,
            widget_count: 2,
        }
    }

    fn req(method: &str, params: serde_json::Value, token: &str) -> McpRequest {
        McpRequest {
            id: serde_json::json!(1),
            method: method.to_owned(),
            params,
            session_token: token.to_owned(),
        }
    }

    fn no_capture() -> Result<ScreenshotResult, ScreenshotError> {
        Ok(screenshot_from_png(b"x", 1, 1))
    }

    #[test]
    fn click_through_session_enqueues_and_attributes() {
        let token = SessionToken::from_hex("secret");
        let state = SwarmSafetyState::new(
            token.clone(),
            Arc::new(Mutex::new(snap())),
            Arc::new(Mutex::new(ActionChannel::new())),
        );
        let session = state.session();
        let snapshot = snap();
        let mut channel = ActionChannel::new();

        let resp = session.dispatch(
            &req(
                "argus.click",
                serde_json::json!({ "target": "btn" }),
                "secret",
            ),
            &snapshot,
            &mut channel,
            no_capture,
        );
        assert_eq!(resp.to_json()["result"]["queued"], true);
        // MAJOR #2 / AC#2: the success result is stamped with the acting agent_id.
        assert_eq!(
            resp.to_json()["result"]["agent_id"],
            session.agent_id(),
            "the click result carries the acting agent_id"
        );
        assert_eq!(channel.pending(), 1, "action enqueued under the lease");

        // The action is attributed in the shared log with THIS session's agent_id.
        let entries = state.log().drain_log();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].agent_id, session.agent_id());
        assert_eq!(entries[0].op_name, "argus.click");
        assert_eq!(entries[0].target_key, "btn");
        assert_eq!(entries[0].node_id, 10);
        // The lease is released after dispatch (no resource left held).
        assert_eq!(state.leases().active_resource_count(), 0);
    }

    #[test]
    fn released_registry_lease_does_not_admit_same_target_before_render_ack() {
        let token = SessionToken::from_hex("secret");
        let state = SwarmSafetyState::new(
            token.clone(),
            Arc::new(Mutex::new(snap())),
            Arc::new(Mutex::new(ActionChannel::new())),
        );
        let session = state.session();
        let mut snapshot = snap();
        let target = &mut snapshot.root.children[0];
        target.id = "field".to_owned();
        target.author_id = Some("field".to_owned());
        target.role = "TextInput".to_owned();
        target.value = Some("before".to_owned());
        target.actions = vec!["SetValue".to_owned()];
        let mut channel = ActionChannel::new();

        let first = session.dispatch(
            &req(
                "argus.set_value",
                serde_json::json!({"target": "field", "value": "one"}),
                "secret",
            ),
            &snapshot,
            &mut channel,
            no_capture,
        );
        assert_eq!(first.to_json()["result"]["queued"], true);
        assert_eq!(state.leases().active_resource_count(), 0);

        let overlapping = session.dispatch(
            &req(
                "argus.set_value",
                serde_json::json!({"target": "field", "value": "two"}),
                "secret",
            ),
            &snapshot,
            &mut channel,
            no_capture,
        );
        assert_eq!(overlapping.to_json()["error"]["code"], ERR_LEASE_TIMEOUT);
        assert_eq!(channel.drain_revalidated_into_events(&snapshot).len(), 1);
        snapshot.root.children[0].value = Some("one".to_owned());
        channel.acknowledge_after_render(&snapshot);

        let after_ack = session.dispatch(
            &req(
                "argus.set_value",
                serde_json::json!({"target": "field", "value": "two"}),
                "secret",
            ),
            &snapshot,
            &mut channel,
            no_capture,
        );
        assert_eq!(after_ack.to_json()["result"]["queued"], true);
    }

    #[test]
    fn unauthorized_session_takes_no_lease_and_logs_nothing() {
        let token = SessionToken::from_hex("secret");
        let state = SwarmSafetyState::new(
            token,
            Arc::new(Mutex::new(snap())),
            Arc::new(Mutex::new(ActionChannel::new())),
        );
        let session = state.session();
        let snapshot = snap();
        let mut channel = ActionChannel::new();

        let resp = session.dispatch(
            &req(
                "click_widget",
                serde_json::json!({ "target": "btn" }),
                "WRONG",
            ),
            &snapshot,
            &mut channel,
            no_capture,
        );
        assert_eq!(resp.to_json()["error"]["code"], -32001);
        assert_eq!(
            channel.pending(),
            0,
            "no action enqueued for an unauthorized caller"
        );
        assert!(
            state.log().is_empty(),
            "no attribution for an unauthorized caller"
        );
        assert_eq!(state.leases().active_resource_count(), 0, "no lease taken");
    }

    #[test]
    fn contended_exclusive_lease_returns_lease_timeout() {
        let token = SessionToken::from_hex("secret");
        let state = SwarmSafetyState::new(
            token,
            Arc::new(Mutex::new(snap())),
            Arc::new(Mutex::new(ActionChannel::new())),
        );
        // Hold the "btn" exclusive lease out-of-band, then a session click on "btn" must time out.
        let _held = state
            .leases()
            .try_acquire("btn", LeaseKind::Exclusive, Duration::from_millis(10))
            .expect("hold btn lease");

        let session = state
            .session()
            .with_lease_timeout(Duration::from_millis(30));
        let snapshot = snap();
        let mut channel = ActionChannel::new();
        let resp = session.dispatch(
            &req(
                "click_widget",
                serde_json::json!({ "target": "btn" }),
                "secret",
            ),
            &snapshot,
            &mut channel,
            no_capture,
        );
        assert_eq!(
            resp.to_json()["error"]["code"],
            ERR_LEASE_TIMEOUT,
            "a contended widget lease yields a typed lease-timeout error"
        );
        assert_eq!(
            channel.pending(),
            0,
            "no action enqueued when the lease could not be acquired"
        );
    }

    #[test]
    fn list_widgets_takes_a_shared_lease_and_succeeds() {
        let token = SessionToken::from_hex("secret");
        let state = SwarmSafetyState::new(
            token,
            Arc::new(Mutex::new(snap())),
            Arc::new(Mutex::new(ActionChannel::new())),
        );
        let session = state.session();
        let snapshot = snap();
        let mut channel = ActionChannel::new();
        let resp = session.dispatch(
            &req("argus.inspect", serde_json::json!({}), "secret"),
            &snapshot,
            &mut channel,
            no_capture,
        );
        assert_eq!(resp.to_json()["result"]["widget_count"], 2);
        assert_eq!(
            state.leases().active_resource_count(),
            0,
            "shared read lease released after"
        );
    }
}
