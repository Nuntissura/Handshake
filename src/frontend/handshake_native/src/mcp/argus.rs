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
