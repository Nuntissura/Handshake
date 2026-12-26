//! The MCP tools live in `mcp_wire::tools`, shared with the Vulkan shell.

pub use mcp_wire::tools::{
    dispatch_request, McpError, McpRequest, McpResponse, McpToolError, SessionToken,
    ERR_ACTION_QUEUE_FULL, ERR_INVALID_PARAMS, ERR_LEASE_TIMEOUT, ERR_METHOD_NOT_FOUND,
    ERR_RATE_LIMITED, ERR_TOOL_FAILED, ERR_UNAUTHORIZED,
};

#[cfg(test)]
use crate::mcp::{
    action::ActionChannel,
    screenshot::{ScreenshotError, ScreenshotResult},
};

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

    fn ok_capture() -> Result<ScreenshotResult, ScreenshotError> {
        Ok(screenshot_from_png(b"foobar", 4, 3))
    }

    #[test]
    fn constant_time_token_matches_and_rejects() {
        let t = SessionToken::from_hex("deadbeef");
        assert!(t.matches("deadbeef"));
        assert!(!t.matches("deadbee0"));
        assert!(!t.matches("deadbee")); // too short
        assert!(!t.matches("deadbeeff")); // too long
        assert!(!t.matches(""));
    }

    #[test]
    fn generated_token_is_64_hex_chars_and_self_matches() {
        let t = SessionToken::generate();
        assert_eq!(t.as_hex().len(), 64);
        assert!(t.as_hex().bytes().all(|b| b.is_ascii_hexdigit()));
        assert!(t.matches(t.as_hex()));
    }

    #[test]
    fn unauthorized_request_is_rejected_with_minus_32001() {
        let token = SessionToken::from_hex("secret");
        let mut chan = ActionChannel::new();
        let r = dispatch_request(
            &req("list_widgets", serde_json::json!({}), "wrong"),
            &token,
            &snap(),
            &mut chan,
            ok_capture,
        );
        assert!(r.is_error_code(ERR_UNAUTHORIZED));
        let v = r.to_json();
        assert_eq!(v["error"]["code"], -32001);
        assert_eq!(v["error"]["message"], "Unauthorized");
    }

    #[test]
    fn list_widgets_returns_snapshot_json() {
        let token = SessionToken::from_hex("secret");
        let mut chan = ActionChannel::new();
        let r = dispatch_request(
            &req("list_widgets", serde_json::json!({}), "secret"),
            &token,
            &snap(),
            &mut chan,
            ok_capture,
        );
        let v = r.to_json();
        assert_eq!(v["result"]["widget_count"], 2);
        assert_eq!(v["result"]["root"]["role"], "Window");
    }

    #[test]
    fn click_widget_enqueues_and_reports_node_id() {
        let token = SessionToken::from_hex("secret");
        let mut chan = ActionChannel::new();
        let r = dispatch_request(
            &req(
                "click_widget",
                serde_json::json!({"target": "btn"}),
                "secret",
            ),
            &token,
            &snap(),
            &mut chan,
            ok_capture,
        );
        let v = r.to_json();
        assert_eq!(v["result"]["queued"], true);
        assert_eq!(v["result"]["action"], "Click");
        assert_eq!(v["result"]["node_id"], 10);
        assert_eq!(chan.pending(), 1);
    }

    #[test]
    fn inspect_exposes_post_render_action_receipts() {
        let token = SessionToken::from_hex("secret");
        let snapshot = snap();
        let mut chan = ActionChannel::new();
        let queued = dispatch_request(
            &req(
                "argus.click",
                serde_json::json!({"target": "btn"}),
                "secret",
            ),
            &token,
            &snapshot,
            &mut chan,
            ok_capture,
        );
        let receipt_id = queued.to_json()["result"]["receipt_id"].as_u64().unwrap();
        assert_eq!(chan.drain_revalidated_into_events(&snapshot).len(), 1);
        chan.acknowledge_after_render(&snapshot);
        let inspected = dispatch_request(
            &req("argus.inspect", serde_json::json!({}), "secret"),
            &token,
            &snapshot,
            &mut chan,
            ok_capture,
        )
        .to_json();
        let receipt = inspected["result"]["action_receipts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|receipt| receipt["receipt_id"].as_u64() == Some(receipt_id))
            .unwrap();
        assert_eq!(receipt["status"], "indeterminate");
    }

    #[test]
    fn inspect_exposes_timestamp_refreshed_dispatch_receipt_to_the_caller() {
        let token = SessionToken::from_hex("secret");
        let snapshot = snap();
        let mut channel = ActionChannel::new();
        let queued = dispatch_request(
            &req(
                "argus.click",
                serde_json::json!({"target": "btn"}),
                "secret",
            ),
            &token,
            &snapshot,
            &mut channel,
            ok_capture,
        );
        let receipt_id = queued.to_json()["result"]["receipt_id"].as_u64().unwrap();
        let mut newer_snapshot = snapshot.clone();
        newer_snapshot.captured_at_utc = "1Z".to_owned();
        assert_eq!(
            channel.drain_revalidated_into_events(&newer_snapshot).len(),
            1,
            "a frame timestamp refresh alone does not invalidate an unchanged target",
        );
        let inspected = dispatch_request(
            &req("argus.inspect", serde_json::json!({}), "secret"),
            &token,
            &newer_snapshot,
            &mut channel,
            ok_capture,
        )
        .to_json();
        let receipt = inspected["result"]["action_receipts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|receipt| receipt["receipt_id"].as_u64() == Some(receipt_id))
            .unwrap();
        assert_eq!(receipt["status"], "dispatched");
        assert_eq!(
            receipt["expected_generation"],
            newer_snapshot.captured_at_utc
        );
        assert!(receipt["rejection"].is_null());
    }

    #[test]
    fn invalid_target_domain_is_rejected_before_it_can_report_queued() {
        let token = SessionToken::from_hex("secret");
        let mut snapshot = snap();
        let target = &mut snapshot.root.children[0];
        target.id = "settings-editor-word-wrap".to_owned();
        target.author_id = Some("settings-editor-word-wrap".to_owned());
        target.role = "ComboBox".to_owned();
        target.actions = vec!["SetValue".to_owned()];
        let mut channel = ActionChannel::new();
        let response = dispatch_request(
            &req(
                "argus.set_value",
                serde_json::json!({
                    "target": "settings-editor-word-wrap",
                    "value": "diagonal"
                }),
                "secret",
            ),
            &token,
            &snapshot,
            &mut channel,
            ok_capture,
        )
        .to_json();
        assert_eq!(response["error"]["code"], ERR_INVALID_PARAMS);
        assert!(response["error"]["message"]
            .as_str()
            .unwrap()
            .contains("expected off, on, or bounded"));
        assert_eq!(channel.pending(), 0);
        assert!(channel.receipts().is_empty());
    }

    #[test]
    fn click_widget_payload_enqueues_action_data_value() {
        let token = SessionToken::from_hex("secret");
        let mut chan = ActionChannel::new();
        let payload = serde_json::json!({"field":"title","direction":"asc"});
        let r = dispatch_request(
            &req(
                "click_widget",
                serde_json::json!({"target": "btn", "payload": payload}),
                "secret",
            ),
            &token,
            &snap(),
            &mut chan,
            ok_capture,
        );
        assert_eq!(r.to_json()["result"]["queued"], true);
        let events = chan.drain_into_events();
        match &events[0] {
            egui::Event::AccessKitActionRequest(request) => {
                assert_eq!(request.action, egui::accesskit::Action::Click);
                assert_eq!(request.target, egui::accesskit::NodeId(10));
                let Some(egui::accesskit::ActionData::Value(value)) = &request.data else {
                    panic!("payload click should carry ActionData::Value");
                };
                let parsed: serde_json::Value =
                    serde_json::from_str(value).expect("payload remains JSON");
                assert_eq!(
                    parsed,
                    serde_json::json!({"field":"title","direction":"asc"})
                );
            }
            other => panic!("expected AccessKitActionRequest, got {other:?}"),
        }
    }

    #[test]
    fn click_unknown_target_is_tool_failure() {
        let token = SessionToken::from_hex("secret");
        let mut chan = ActionChannel::new();
        let r = dispatch_request(
            &req(
                "click_widget",
                serde_json::json!({"target": "ghost"}),
                "secret",
            ),
            &token,
            &snap(),
            &mut chan,
            ok_capture,
        );
        assert!(r.is_error_code(ERR_TOOL_FAILED));
    }

    #[test]
    fn set_value_requires_value_param() {
        let token = SessionToken::from_hex("secret");
        let mut chan = ActionChannel::new();
        let r = dispatch_request(
            &req("set_value", serde_json::json!({"target": "btn"}), "secret"),
            &token,
            &snap(),
            &mut chan,
            ok_capture,
        );
        assert!(r.is_error_code(ERR_INVALID_PARAMS));
    }

    #[test]
    fn screenshot_returns_visual_capture_shape() {
        let token = SessionToken::from_hex("secret");
        let mut chan = ActionChannel::new();
        let r = dispatch_request(
            &req("screenshot", serde_json::json!({}), "secret"),
            &token,
            &snap(),
            &mut chan,
            ok_capture,
        );
        let v = r.to_json();
        assert_eq!(v["result"]["png_base64"], "Zm9vYmFy");
        assert_eq!(v["result"]["width"], 4);
        assert_eq!(v["result"]["height"], 3);
    }

    #[test]
    fn unknown_method_is_minus_32601() {
        let token = SessionToken::from_hex("secret");
        let mut chan = ActionChannel::new();
        let r = dispatch_request(
            &req("nope", serde_json::json!({}), "secret"),
            &token,
            &snap(),
            &mut chan,
            ok_capture,
        );
        assert!(r.is_error_code(ERR_METHOD_NOT_FOUND));
    }

    #[test]
    fn request_envelope_parses_from_json() {
        let raw = serde_json::json!({
            "jsonrpc": "2.0", "id": 7, "method": "click_widget",
            "params": {"target": "btn"}, "session_token": "secret"
        });
        let parsed = McpRequest::from_json(&raw).expect("valid envelope");
        assert_eq!(parsed.method, "click_widget");
        assert_eq!(parsed.session_token, "secret");
        assert_eq!(parsed.id, serde_json::json!(7));
    }

    #[test]
    fn bad_jsonrpc_version_is_rejected() {
        let raw = serde_json::json!({ "jsonrpc": "1.0", "method": "x", "id": 1 });
        assert!(McpRequest::from_json(&raw).is_err());
    }
}
