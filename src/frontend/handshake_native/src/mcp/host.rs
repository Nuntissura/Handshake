//! The egui host of the MT-215 ports: what only egui and this application know.

use std::collections::{BTreeSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use action_port::{ActionHost, Reservations};
use eframe::egui;
use mcp_wire::argus::{RegisteredWindow, WindowSnapshotRegistry};
use mcp_wire::session::{McpSession, SwarmSafetyState};
use mcp_wire::tools::McpRequest;
use mcp_wire::diagnostics::{ArgusOperation, ArgusOutcome};
use mcp_wire::{BoxFuture, ExtensionDispatch, OwnerFacts, ReceiptFields, WireHost};

use crate::diagnostics::gui_events::{record_gui_observation, GuiDiagnosticOperation, GuiDiagnosticPhase};

use super::screenshot::divider_frame::{WitnessPass, WitnessSlot};
use super::screenshot::{ScreenshotError, ScreenshotResult};
use crate::backend_client::{ArgusActionReceiptClient, ArgusActionReceiptEnvelope};
use crate::local_account::AuthenticatedContext;
use handshake_app_state_workspace::Binding;
use handshake_backend_workspaces::Readback;

/// Marker type of the egui host.
#[derive(Clone, Copy, Debug, Default)]
pub struct EguiHost;

fn reservations_id() -> egui::Id {
    egui::Id::new("argus.action-effect-reservations")
}

impl ActionHost for EguiHost {
    type Frame = egui::Context;
    type Viewport = egui::ViewportId;
    type Event = egui::Event;

    const ROOT_VIEWPORT: egui::ViewportId = egui::ViewportId::ROOT;

    fn current_viewport(ctx: &egui::Context) -> egui::ViewportId {
        ctx.viewport_id()
    }

    fn frame_number(ctx: &egui::Context, viewport: egui::ViewportId) -> u64 {
        ctx.cumulative_frame_nr_for(viewport)
    }

    fn action_event(request: egui::accesskit::ActionRequest) -> egui::Event {
        egui::Event::AccessKitActionRequest(request)
    }

    fn frame_has_request(ctx: &egui::Context, request: &egui::accesskit::ActionRequest) -> bool {
        ctx.input(|input| {
            input.events.iter().any(|event| {
                matches!(event, egui::Event::AccessKitActionRequest(current) if current == request)
            })
        })
    }

    fn reservations(ctx: &egui::Context) -> Reservations<Self> {
        ctx.data(|data| data.get_temp::<Reservations<Self>>(reservations_id()).unwrap_or_default())
    }

    fn update_reservations<R>(ctx: &egui::Context, change: impl FnOnce(&mut Reservations<Self>) -> R) -> R {
        ctx.data_mut(|data| {
            let mut reservations = data.get_temp::<Reservations<Self>>(reservations_id()).unwrap_or_default();
            let result = change(&mut reservations);
            data.insert_temp(reservations_id(), reservations);
            result
        })
    }

    fn validate_value(author_id: &str, value: &str) -> Result<(), String> {
        if author_id.starts_with("settings-keybind-row-") {
            return handshake_code_editor_text_input::keymap_settings::KeymapSettings::chord_from_str(value)
                .map(|_| ())
                .map_err(|error| format!("expected a valid key chord: {error}"));
        }
        if author_id.starts_with("wiki.edit-area.") && value.len() > crate::graph::wiki_page_panel::OVERLAY_INPUT_CAP {
            return Err("expected a UTF-8 value at most 51200 bytes".to_owned());
        }
        Ok(())
    }
}

/// The admitted original of one workspace activation, as the wire port holds it.
pub struct EguiReadback(Readback);

/// The egui host's state of one window registry: the divider witness slot, which the frame loop drives.
#[derive(Default)]
pub struct EguiWindowState {
    pub(crate) witness: WitnessSlot,
    reported_duplicates: Mutex<VecDeque<(String, BTreeSet<String>)>>,
}

/// How many reported sets of duplicate author ids are remembered.
const MAX_REPORTED_DUPLICATE_SETS: usize = 32;

impl EguiWindowState {
    /// Call for each tree a window publishes. A set of duplicate author ids not reported before for that window writes
    /// one typed event. The tree is published unchanged; an action on a duplicated id is refused when it is asked for.
    pub(crate) fn report_duplicate_author_ids(&self, window_id: &str, counts: &std::collections::BTreeMap<String, usize>) {
        let duplicates: BTreeSet<_> = counts.keys().cloned().collect();
        if duplicates.is_empty() {
            return;
        }
        let mut reported = self.reported_duplicates.lock().unwrap_or_else(|error| error.into_inner());
        if reported.iter().any(|(window, set)| window == window_id && *set == duplicates) {
            return;
        }
        // Without a ring writer nothing was written: report it again on a later publication.
        if record_gui_observation(GuiDiagnosticOperation::ArgusDuplicateAuthorIds, GuiDiagnosticPhase::Failed) {
            if reported.len() == MAX_REPORTED_DUPLICATE_SETS {
                reported.pop_front();
            }
            reported.push_back((window_id.to_owned(), duplicates));
        }
    }

    pub(crate) fn is_active(&self) -> bool {
        self.witness.is_active()
    }

    pub(crate) fn begin_pass(
        &self,
        ctx: &egui::Context,
        handle: Option<&eframe::egui_wgpu::NativeCaptureHandle>,
    ) -> Option<WitnessPass> {
        self.witness.begin_pass(ctx, handle)
    }

    pub(crate) fn output(
        &self,
        ctx: &egui::Context,
        output: &mut egui::FullOutput,
        viewport: crate::accessibility::SnapshotViewport,
        discarded: bool,
        pass: WitnessPass,
    ) {
        self.witness.output(ctx, output, viewport, discarded, pass);
    }
}

/// The divider witness one connection has armed.
#[derive(Default)]
pub struct EguiExtension(Option<super::server::ConnectionDividerWitness>);

impl WireHost for EguiHost {
    type Account = AuthenticatedContext;
    type Readback = EguiReadback;
    type ReceiptClient = ArgusActionReceiptClient;
    type ReceiptEnvelope = ArgusActionReceiptEnvelope;
    type WindowState = EguiWindowState;
    type ExtensionState = EguiExtension;
    type DiagSession = crate::diagnostics::DiagSession;
    type Watcher = crate::diagnostics::PalmistryHandle;

    const EXTENSION_METHOD: Option<&'static str> = Some(super::server::DIVIDER_WITNESS_METHOD);

    fn account_is_active(account: &AuthenticatedContext) -> bool {
        account.is_active()
    }

    fn bind_readback(
        account: Arc<AuthenticatedContext>,
        workspace_id: String,
        operation_id: uuid::Uuid,
        generation: u64,
        backend: String,
    ) -> Option<EguiReadback> {
        Readback::new(Binding { account, workspace: workspace_id, operation: operation_id, generation }, backend).map(EguiReadback)
    }

    fn readback_matches_owner(readback: &EguiReadback, account: &Arc<AuthenticatedContext>, workspace_id: &str) -> bool {
        readback.0.belongs_to(account, workspace_id)
    }

    fn readback_matches_original(
        readback: &EguiReadback,
        account: &Arc<AuthenticatedContext>,
        workspace_id: &str,
        operation_id: uuid::Uuid,
        generation: u64,
        backend: &str,
    ) -> bool {
        let binding = Binding {
            account: account.clone(),
            workspace: workspace_id.to_owned(),
            operation: operation_id,
            generation,
        };
        readback.0.is_for(&binding, backend)
    }

    fn fetch_readback(readback: &EguiReadback) -> BoxFuture<'_, serde_json::Value> {
        Box::pin(readback.0.fetch())
    }

    fn seal_receipt(fields: ReceiptFields<'_>, secret: &[u8; 32]) -> Result<ArgusActionReceiptEnvelope, String> {
        let mut envelope = ArgusActionReceiptEnvelope {
            diagnostics_session_id: fields.diagnostics_session_id,
            action_id: fields.action_id.to_owned(),
            action: fields.action.to_owned(),
            connection_id: fields.connection_id.to_owned(),
            agent_id: fields.agent_id.to_owned(),
            agent_label: fields.agent_label.to_owned(),
            window_id: fields.window_id.to_owned(),
            author_id: fields.author_id.to_owned(),
            before_revision: fields.before_revision,
            after_revision: fields.after_revision,
            status: fields.status.to_owned(),
            proof: String::new(),
        };
        envelope.sign(secret).map_err(|error| error.to_string())?;
        Ok(envelope)
    }

    fn receipt_fields(envelope: &ArgusActionReceiptEnvelope) -> ReceiptFields<'_> {
        ReceiptFields {
            diagnostics_session_id: envelope.diagnostics_session_id,
            action_id: &envelope.action_id,
            action: &envelope.action,
            connection_id: &envelope.connection_id,
            agent_id: &envelope.agent_id,
            agent_label: &envelope.agent_label,
            window_id: &envelope.window_id,
            author_id: &envelope.author_id,
            before_revision: envelope.before_revision,
            after_revision: envelope.after_revision,
            status: &envelope.status,
        }
    }

    fn persist_receipt(
        client: ArgusActionReceiptClient,
        envelope: ArgusActionReceiptEnvelope,
    ) -> BoxFuture<'static, Result<String, String>> {
        Box::pin(async move {
            client.persist(&envelope).await
                .map(|record| record.event_ledger_event_id)
                .map_err(|error| error.to_string())
        })
    }

    fn reconcile_receipt(
        client: ArgusActionReceiptClient,
        envelope: ArgusActionReceiptEnvelope,
    ) -> BoxFuture<'static, Result<Option<String>, String>> {
        Box::pin(async move {
            client.reconcile(&envelope).await
                .map(|record| record.map(|record| record.event_ledger_event_id))
                .map_err(|error| error.to_string())
        })
    }

    fn same_receipt_authority(current: &ArgusActionReceiptClient, original: &ArgusActionReceiptClient) -> bool {
        current.has_same_active_authority(original)
    }

    fn observed(_: Option<&EguiWindowState>, operation: ArgusOperation, outcome: ArgusOutcome) {
        let submit = || record_gui_observation(
            match operation {
                ArgusOperation::Action => GuiDiagnosticOperation::ArgusAction,
                ArgusOperation::Snapshot => GuiDiagnosticOperation::ArgusSnapshot,
                ArgusOperation::Capture => GuiDiagnosticOperation::ArgusCapture,
            },
            match outcome {
                ArgusOutcome::Accepted => GuiDiagnosticPhase::Accepted,
                ArgusOutcome::Completed => GuiDiagnosticPhase::Completed,
                ArgusOutcome::Rejected => GuiDiagnosticPhase::Rejected,
                ArgusOutcome::Stale => GuiDiagnosticPhase::Stale,
                ArgusOutcome::Unavailable => GuiDiagnosticPhase::Unavailable,
                ArgusOutcome::Failed => GuiDiagnosticPhase::Failed,
            },
        );
        if operation != ArgusOperation::Snapshot {
            submit();
            return;
        }

        // Serialize snapshot submissions so a missing writer cannot suppress the next successful poll.
        static LAST_SUCCESS_SUBMITTED: Mutex<bool> = Mutex::new(false);
        let mut last = LAST_SUCCESS_SUBMITTED.lock().unwrap_or_else(|e| e.into_inner());
        let completed = outcome == ArgusOutcome::Completed;
        if completed && *last {
            return;
        }
        *last = submit() && completed;
    }

    fn capture_main_window() -> Result<ScreenshotResult, ScreenshotError> {
        super::screenshot::capture_handshake_window()
    }

    fn capture_window(window: &RegisteredWindow<Self>, _: &EguiWindowState) -> Result<ScreenshotResult, ScreenshotError> {
        super::screenshot::capture_registered_window(window)
    }

    fn forget_window(window: &RegisteredWindow<Self>, _: &EguiWindowState) {
        super::screenshot::clear_registered_window_handle(window);
    }

    fn install_output_plugin(registry: &WindowSnapshotRegistry<Self>, ctx: &egui::Context) {
        super::argus::install_output_plugin(registry, ctx);
    }

    fn request_repaint(ctx: &egui::Context, viewport: egui::ViewportId) {
        ctx.request_repaint_of(viewport);
    }

    fn has_operator_input(ctx: &egui::Context) -> bool {
        ctx.input(|input| input.events.iter().any(|event| matches!(event,
            egui::Event::Cut | egui::Event::Text(_) | egui::Event::Paste(_)
            | egui::Event::Ime(egui::ImeEvent::Commit(_)) | egui::Event::AccessKitActionRequest(_)
            | egui::Event::Key { pressed: true, .. } | egui::Event::PointerButton { .. }
            | egui::Event::PointerMoved(_) | egui::Event::MouseMoved(_) | egui::Event::MouseWheel { .. }
            | egui::Event::Touch { .. })))
    }

    fn push_events(ctx: &egui::Context, events: Vec<egui::Event>) {
        ctx.input_mut(|input| input.events.extend(events));
    }

    fn diagnostics_observation() -> (serde_json::Value, serde_json::Value) {
        let last_events = crate::diagnostics::snapshot_last_n(64)
            .into_iter()
            .filter(handshake_diag_ring::DiagEvent::is_survivable_ordinary)
            .collect::<Vec<_>>();
        (serde_json::json!(last_events), serde_json::json!(crate::diagnostics::dropped_count()))
    }

    fn owner_facts(
        session: &crate::diagnostics::DiagSession,
        watcher: &crate::diagnostics::PalmistryHandle,
    ) -> std::io::Result<OwnerFacts> {
        let signed = watcher.signed_ready().ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::NotConnected, "Owned watcher signed launch association is unavailable")
        })?;
        Ok(OwnerFacts {
            session_id: session.session_id.clone(),
            ring_path: session.ring_path.clone(),
            session_is_current: crate::diagnostics::process_session_id() == Some(session.session_id.as_str())
                && crate::diagnostics::has_ring_writer(),
            signed_session_id: signed.identity.session_id,
            signed_parent_pid: signed.identity.parent_pid,
            signed_watcher_pid: signed.identity.watcher_pid,
            watcher_child_pid: watcher.child_id(),
            signed_parent_creation_time_100ns: signed.identity.parent_os_creation_time_100ns,
            signed_process_instance_id: signed.identity.process_instance_id,
            signed_ring_version: signed.identity.ring_version,
            signed_record_size: signed.identity.record_size,
        })
    }

    fn extension_armed(state: &EguiExtension) -> bool {
        state.0.is_some()
    }

    fn extension_deadline(state: &EguiExtension) -> Option<Instant> {
        state.0.as_ref().map(|witness| witness.capture.deadline())
    }

    fn dispatch_extension<'a>(
        request: &'a McpRequest,
        session: &'a McpSession<Self>,
        safety: &'a SwarmSafetyState<Self>,
        state: &'a mut EguiExtension,
    ) -> BoxFuture<'a, std::io::Result<ExtensionDispatch>> {
        Box::pin(super::server::dispatch_divider_witness(request, session, safety, &mut state.0))
    }
}
