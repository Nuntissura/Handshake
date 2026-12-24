//! Native context-menu API backed by the canonical egui component.

pub use handshake_context_menu_egui::{
    ContextMenu, ContextMenuItem, MenuItemKind, request_open, dismiss, is_open,
};

/// Offer the right-click menu of `response` to a model: `ShowContextMenu` on its node opens the popup a
/// right click opens. Called wherever a menu is shown, before it is shown.
pub fn offer_to_model(response: &egui::Response) {
    if response.enabled() && requested_by_model(&response.ctx, response.id) {
        request_open(&response.ctx, response.id, response.rect.left_bottom());
    }
}

/// True in the frame in which a model asked for the right-click menu of the node `node`. For a surface
/// that opens its menu itself, for example at the place of the thing asked for.
pub fn requested_by_model(ctx: &egui::Context, node: egui::Id) -> bool {
    ctx.accesskit_node_builder(node, |builder| {
        builder.add_action(egui::accesskit::Action::ShowContextMenu)
    });
    model_asked(ctx, node)
}

/// [`requested_by_model`] for a node whose `ShowContextMenu` is offered where the node is described.
pub fn model_asked(ctx: &egui::Context, node: egui::Id) -> bool {
    ctx.input(|input| {
        input
            .accesskit_action_requests(node, egui::accesskit::Action::ShowContextMenu)
            .next()
            .is_some()
    })
}
