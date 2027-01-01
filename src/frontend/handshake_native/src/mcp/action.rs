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
