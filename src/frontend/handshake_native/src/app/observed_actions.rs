//! The egui side of observed actions: it reads the live panes, tabs and editors and hands what it sees to the
//! operation machines in `handshake_app_state_operations`, then puts their declarations and verdicts into the
//! tree a model reads. It never decides whether an action runs for a person.

use std::time::Instant;

pub(super) use handshake_app_state_operations::graph_action::DispatchGate;
pub(super) use handshake_app_state_operations::{
    ckc_module, find_result_open, host_mount, locus_open, pin_removal, quick_switcher, search_result_open,
};

use handshake_app_state_operations::cross_reference::{symbol_matches, CrossReference};
use handshake_app_state_operations::find_result_open::FindResultOpen;
use handshake_app_state_operations::flight_recorder_open::FlightRecorderOpen;
use handshake_app_state_operations::graph_action::GraphAction;
use handshake_app_state_operations::host_mount::HostMount;
use handshake_app_state_operations::interop_action::{
    Expectation as InteropStep, InteropAction, SaveReadback, RICH_SAVE_TARGET,
};
use handshake_app_state_operations::locus_open::LocusOpen;
use handshake_app_state_operations::memory_proposal_flow::{
    structured_field, Expectation as ProposalStep, MemoryProposalFlow, SelectionState, PALETTE_ROW_TARGET,
    SELECT_ALL_TARGET,
};
use handshake_app_state_operations::memory_swarm_flow::{
    Expectation as SwarmStep, MemorySwarmFlow, PackState, RELEVANT_MEMORY_MENU_TARGET,
};
use handshake_app_state_operations::observed::{
    disable_node, push_status, set_node_value, Channel, TargetMode, OBSERVATION_WINDOW,
};
use handshake_app_state_operations::pin_removal::PinRemoval;
use handshake_app_state_operations::search_result_open::SearchResultOpen;
use handshake_app_state_operations::stage_action::StageAction;
use handshake_app_state_operations::unified_undo::UnifiedUndo;

use super::*;
use crate::accessibility::UiTreeSnapshot;
use crate::backend_client::SidebarMutationReceipt;
use crate::interop::SharedSelection;

/// The unified undo state, as a model reads it.
pub(super) const UNDO_STATE_AUTHOR_ID: &str = "mt035.undo-state";
/// The shared selection, as a model reads it.
const SHARED_SELECTION_STATE_AUTHOR_ID: &str = "mt064.shared-selection-state";

/// The state of the undo stacks before a dispatched undo.
#[derive(Debug, Clone)]
pub(super) struct UndoBaseline {
    pub(super) transition_generation: u64,
    pub(super) pane_id: Option<PaneId>,
    pub(super) local_count: usize,
    pub(super) cross_count: usize,
    pub(super) pending: Option<crate::undo_stack::PendingCrossPaneObservation>,
}

/// Every operation a model can have running in this window, with what the host noted down for it.
pub(super) struct ObservedActions {
    pub(super) stage_action: StageAction,
    pub(super) cross_reference: CrossReference,
    /// The symbol resolved for the pending code chip, kept until its panel has painted the line.
    pub(super) resolved_code_ref: Option<crate::interop::cross_ref::CodeRef>,
    pub(super) unified_undo: UnifiedUndo<UndoBaseline>,
    pub(super) flight_recorder_open: FlightRecorderOpen,
    pub(super) host_mount: HostMount,
    pub(super) switcher_open: quick_switcher::Open,
    pub(super) switcher_search: quick_switcher::Search,
    pub(super) ckc_module: ckc_module::Select,
    pub(super) graph_action: GraphAction,
    pub(super) pin_removal: PinRemoval<SidebarMutationReceipt>,
    pub(super) memory_proposal_flow: MemoryProposalFlow,
    /// The shared selection and the proposal of the previous snapshot: an action must move off them.
    pub(super) prior_selection: String,
    pub(super) prior_proposal_operation_id: String,
    pub(super) memory_swarm_flow: MemorySwarmFlow,
    /// The memory pack of the previous snapshot, the one the model read before it asked for a refresh.
    pub(super) prior_memory_pack: PackState,
    pub(super) search_result_open: SearchResultOpen,
    pub(super) routed_search_result: Option<search_result_open::Routed>,
    pub(super) find_result_open: FindResultOpen,
    pub(super) routed_find_result: Option<find_result_open::Routed>,
    pub(super) locus_open: LocusOpen,
    pub(super) routed_locus: Option<locus_open::Routed>,
    pub(super) interop_action: InteropAction,
    /// The saved version, read again from the database. Filled only while a model's save is pending.
    pub(super) save_readback: Arc<Mutex<Option<SaveReadback>>>,
}

impl Default for ObservedActions {
    fn default() -> Self {
        Self {
            stage_action: Default::default(),
            cross_reference: Default::default(),
            resolved_code_ref: None,
            unified_undo: Default::default(),
            flight_recorder_open: Default::default(),
            host_mount: Default::default(),
            switcher_open: Default::default(),
            switcher_search: Default::default(),
            ckc_module: Default::default(),
            graph_action: Default::default(),
            pin_removal: Default::default(),
            memory_proposal_flow: Default::default(),
            prior_selection: SelectionState::default().value(),
            prior_proposal_operation_id: "none".to_owned(),
            memory_swarm_flow: Default::default(),
            prior_memory_pack: Default::default(),
            search_result_open: Default::default(),
            routed_search_result: None,
            find_result_open: Default::default(),
            routed_find_result: None,
            locus_open: Default::default(),
            routed_locus: None,
            interop_action: Default::default(),
            save_readback: Default::default(),
        }
    }
}

fn publish(snapshot: &mut UiTreeSnapshot, channel: &Channel, value: Option<String>) {
    channel.publish(snapshot, egui::Id::new(channel.observer).value(), value);
}

fn snapshot_value<'a>(snapshot: &'a UiTreeSnapshot, author_id: &str) -> Option<&'a str> {
    snapshot.find_by_author_id(author_id)?.value.as_deref()
}

/// Every interop control stays after its click, except the journal's event chip: the event's tab may cover it.
fn interop_target_mode(author_id: &str) -> TargetMode {
    if author_id == crate::graph::daily_journal_panel::DAILY_JOURNAL_CALENDAR_EVENT_CHIP_AUTHOR_ID {
        TargetMode::Flexible
    } else {
        TargetMode::Persistent
    }
}

fn graph_target_mode(author_id: &str) -> TargetMode {
    if author_id == crate::graph::graph_view::RETRY_AUTHOR_ID {
        TargetMode::Flexible
    } else if author_id.starts_with("graph.node.") {
        TargetMode::Transient
    } else {
        TargetMode::Persistent
    }
}

pub(super) fn routed_locus_ref(locus: &crate::interop::locus_interop::LocusRef) -> locus_open::Routed {
    use crate::interop::locus_interop::LocusRefKind;
    let (target_kind, content_id) = match locus.kind {
        LocusRefKind::WorkPacket => ("work_packet", format!("WP:{}", locus.id)),
        LocusRefKind::Microtask => ("microtask", format!("MT::{}", locus.id)),
    };
    locus_open::Routed {
        target_kind,
        target_id: locus.id.clone(),
        content_id,
        pane_type_label: PaneType::KernelDcc.label(),
    }
}

fn routed_locus_chip(author_id: &str) -> Option<locus_open::Routed> {
    let uri = crate::rich_editor::wikilinks::inline_view::locus_ref_uri_from_chip_author_id(author_id)?;
    Some(routed_locus_ref(&crate::interop::locus_interop::parse_locus_ref(&uri)?))
}

fn selection_state(selection: &SharedSelection) -> SelectionState {
    match selection {
        SharedSelection::TextRange { pane_id, surface, start, end, text } => SelectionState {
            pane_id: Some(pane_id.to_string()),
            surface: Some(format!("{surface:?}")),
            start: Some(*start),
            end: Some(*end),
            text_len: Some(text.len()),
            content_hash: Some(crate::fems::memory_proposal::content_hash_of_selection(text)),
        },
        SharedSelection::BlockRef { pane_id, block_id } => SelectionState {
            pane_id: Some(pane_id.to_string()),
            surface: Some(format!("block:{block_id}")),
            ..Default::default()
        },
        SharedSelection::NodeRef { pane_id, surface, node_id } => SelectionState {
            pane_id: Some(pane_id.to_string()),
            surface: Some(format!("{surface:?}:{node_id}")),
            ..Default::default()
        },
        SharedSelection::None => SelectionState::default(),
    }
}

impl HandshakeApp {
    /// The one click a model has dispatched and that is not finished: target, payload and declared meaning.
    pub(super) fn dispatched_activation(&self) -> Option<(String, Option<String>, Option<String>)> {
        let channel = self.mcp_action_channel.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        channel.unique_dispatched_activation()
    }

    pub(super) fn stage_content_hash(content: &serde_json::Value) -> String {
        use sha2::Digest as _;
        let bytes = serde_json::to_vec(content).unwrap_or_default();
        format!("{:x}", sha2::Sha256::digest(bytes))
    }

    pub(super) fn dispatched_target(&self) -> Option<String> {
        self.mcp_action_channel
            .lock()
            .map(|channel| channel.unique_dispatched_click_author_id())
            .unwrap_or_else(|poisoned| poisoned.into_inner().unique_dispatched_click_author_id())
    }

    pub(super) fn stage_item_semantic(&self, target: &str) -> String {
        let rich = self.active_rich_state();
        let (document_id, revision, content_hash) = rich
            .lock()
            .map(|state| {
                let content = state.current_content_json();
                (
                    state.active_document_id().unwrap_or("unbound").to_owned(),
                    state.doc_revision(),
                    Self::stage_content_hash(&content),
                )
            })
            .unwrap_or_else(|_| ("contended".to_owned(), 0, "contended".to_owned()));
        serde_json::json!({
            "action": "insert-atelier-hslink",
            "target": target,
            "document_id": document_id,
            "before_revision": revision,
            "before_content_hash": content_hash,
        })
        .to_string()
    }

    pub(super) fn stage_route_semantic(&self, target: &str) -> String {
        let rich = self.active_rich_state();
        let (document_id, selected_text) = rich
            .lock()
            .map(|state| {
                (
                    state.active_document_id().unwrap_or("unbound").to_owned(),
                    state
                        .selected_text()
                        .map(|(_, _, _, text)| text)
                        .unwrap_or_default(),
                )
            })
            .unwrap_or_else(|_| ("contended".to_owned(), String::new()));
        serde_json::json!({
            "action": "route-to-stage",
            "target": target,
            "document_id": document_id,
            "selection": selected_text,
        })
        .to_string()
    }

    pub(super) fn project_stage_action(&self, snapshot: &mut UiTreeSnapshot) {
        // Every top-level menu confirms its own opening; without its token a click could only ever
        // terminate `indeterminate`. EDIT carries the MT-035 token instead.
        for author_id in crate::top_menu_bar::MENU_DEFINITIONS
            .into_iter()
            .filter(|menu| *menu != crate::top_menu_bar::MenuId::Edit)
            .map(crate::top_menu_bar::MenuId::author_id)
            .chain([crate::top_menu_bar::ATELIER_MENU_AUTHOR_ID])
        {
            if let Some(value) = self.observed.stage_action.menu_token(author_id) {
                set_node_value(snapshot, author_id, &value);
            }
        }

        let mut declarations = Vec::new();
        for node in snapshot.iter_nodes() {
            let Some(author_id) = node.author_id.as_deref() else {
                continue;
            };
            let semantic = match author_id {
                "menu.view.toggle-atelier" => Some(
                    serde_json::json!({
                        "action": "toggle-atelier-panel",
                        "target": author_id,
                        "expected_panel": crate::atelier_side_panel::PANEL_AUTHOR_ID,
                    })
                    .to_string(),
                ),
                "menu.editors.route-to-stage" | "command-palette.option.hs-stage-palette-route" => {
                    Some(self.stage_route_semantic(author_id))
                }
                // MT-064 V5 adds `menu.go.command-palette` to the SAME observer declaration the
                // OPERATOR entry already uses; both open the one command palette.
                "menu.operator.command-palette" | "menu.go.command-palette" => Some(
                    serde_json::json!({
                        "action": "open-command-palette",
                        "target": author_id,
                        "expected_dialog": crate::command_palette::PALETTE_DIALOG_AUTHOR_ID,
                    })
                    .to_string(),
                ),
                _ if author_id.starts_with("atelier-item-") => {
                    Some(self.stage_item_semantic(author_id))
                }
                _ => None,
            };
            if let Some(semantic) = semantic {
                if let Some(value) = self.observed.stage_action.declaration(
                    author_id,
                    &semantic,
                    author_id.starts_with("atelier-item-"),
                ) {
                    declarations.push((author_id.to_owned(), value));
                }
            }
        }
        for (author_id, value) in declarations {
            set_node_value(snapshot, &author_id, &value);
        }

        publish(snapshot, &StageAction::CHANNEL, self.observed.stage_action.observer_value());
    }

    pub(super) fn reference_semantic(
        author_id: &str,
        code_symbol_search_generation: u64,
        node_value: Option<&str>,
    ) -> Option<String> {
        if author_id.strip_prefix("ctx-menu.")
            == Some(crate::code_editor::CODE_EDITOR_CTX_COPY_NOTE_REF_AUTHOR_ID)
        {
            return Some(
                serde_json::json!({
                    "action": "copy-code-as-note-reference",
                    "target": author_id,
                })
                .to_string(),
            );
        }
        if author_id == "editor.rich.insert-slash-command" {
            return Some(
                serde_json::json!({
                    "action": "open-code-symbol-search",
                    "command_id": "code-ref",
                    "dialog_generation_before": code_symbol_search_generation,
                    "target": author_id,
                })
                .to_string(),
            );
        }
        if let Some(symbol_entity_id) = author_id.strip_prefix("code-ref-chip-") {
            if !symbol_entity_id.is_empty() {
                return Some(
                    serde_json::json!({
                        "action": "reveal-code-symbol",
                        "symbol_entity_id": symbol_entity_id,
                        "target": author_id,
                    })
                    .to_string(),
                );
            }
        }
        if let Some(document_id) = author_id.strip_prefix("note-ref-") {
            if !document_id.is_empty()
                && author_id != crate::code_editor::note_refs_panel::OPEN_PENDING_AUTHOR_ID
            {
                return Some(
                    serde_json::json!({
                        "action": "reveal-rich-document",
                        "document_id": document_id,
                        "target": author_id,
                    })
                    .to_string(),
                );
            }
        }
        if author_id.starts_with(crate::code_editor::CODE_EDITOR_DIAGNOSTIC_NOTE_REF_AUTHOR_PREFIX)
        {
            let document_id = node_value.filter(|value| !value.is_empty())?;
            return Some(
                serde_json::json!({
                    "action": "reveal-diagnostic-related-note",
                    "document_id": document_id,
                    "target": author_id,
                })
                .to_string(),
            );
        }
        None
    }

    pub(super) fn reference_payload_matches_target(author_id: &str, payload: Option<&str>) -> bool {
        if author_id != "editor.rich.insert-slash-command" {
            return payload.is_none();
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(payload.unwrap_or_default())
        else {
            return false;
        };
        value.as_object().is_some_and(|object| {
            object.len() == 2
                && object.get("kind").and_then(serde_json::Value::as_str) == Some("slash_command")
                && object.get("command_id").and_then(serde_json::Value::as_str) == Some("code-ref")
        })
    }

    pub(super) fn reconcile_cross_reference(
        &mut self,
        snapshot: &UiTreeSnapshot,
    ) {
        if !self.observed.cross_reference.is_pending()
        {
            let activation = self.dispatched_activation();
            if let Some((author_id, payload, semantic)) = activation {
                if (Self::reference_semantic(&author_id, 0, None).is_some()
                    || author_id.starts_with(
                        crate::code_editor::CODE_EDITOR_DIAGNOSTIC_NOTE_REF_AUTHOR_PREFIX,
                    ))
                    && Self::reference_payload_matches_target(&author_id, payload.as_deref())
                {
                    if let Some(semantic) = semantic {
                        self.observed.cross_reference
                            .begin(Instant::now(), author_id, semantic);
                        self.observed.resolved_code_ref = None;
                    }
                }
            }
        }

        if !self.observed.cross_reference.is_pending()
        {
            return;
        }
        let Some(target) = self
            .observed.cross_reference.target()
            .map(ToOwned::to_owned)
        else {
            return;
        };
        if target.strip_prefix("ctx-menu.")
            == Some(crate::code_editor::CODE_EDITOR_CTX_COPY_NOTE_REF_AUTHOR_ID)
        {
            let panel = self.active_mounted_code_panel();
            let Some(expected_reference) = panel.note_reference_for_cursor() else {
                return;
            };
            let clipboard_reference = self.undo_live_context().and_then(|ctx| {
                let bus = crate::interop::InteractionBus::get_or_init(&ctx);
                crate::interop::InteractionBus::with_try_lock(&bus, |bus| bus.clipboard_read_text())
                    .flatten()
            });
            let menu_closed = snapshot.iter_nodes().all(|node| {
                !node
                    .author_id
                    .as_deref()
                    .is_some_and(|id| id.starts_with("ctx-menu."))
            });
            if clipboard_reference.as_deref() == Some(expected_reference.as_str()) && menu_closed {
                self.observed.cross_reference.complete_applied(
                    serde_json::json!({
                        "clipboard_reference": clipboard_reference,
                        "expected_reference": expected_reference,
                        "context_menu_closed": true,
                    })
                    .to_string(),
                );
            }
            return;
        }
        if target == "editor.rich.insert-slash-command" {
            let baseline_generation = self
                .observed.cross_reference.semantic()
                .and_then(|semantic| serde_json::from_str::<serde_json::Value>(semantic).ok())
                .and_then(|semantic| semantic["dialog_generation_before"].as_u64());
            let current_generation = self
                .active_rich_state()
                .lock()
                .map(|state| state.code_symbol_search_generation)
                .unwrap_or_default();
            if baseline_generation.is_some_and(|baseline| current_generation > baseline)
                && snapshot.find_by_author_id("code-symbol-search").is_some()
            {
                self.observed.cross_reference.complete_applied(
                    serde_json::json!({
                        "command_id": "code-ref",
                        "visible_dialog": "code-symbol-search",
                        "dialog_generation_before": baseline_generation,
                        "dialog_generation_after": current_generation,
                    })
                    .to_string(),
                );
            }
            return;
        }
        if let Some(document_id) = target.strip_prefix("note-ref-") {
            if let Some((pane_id, active_document_id)) = self.active_rich_document_binding() {
                if active_document_id == document_id {
                    let rich = self.active_rich_state();
                    let revision = rich
                        .lock()
                        .map(|state| state.doc_revision())
                        .unwrap_or_default();
                    self.observed.cross_reference.complete_applied(
                        serde_json::json!({
                            "active_document_id": active_document_id,
                            "rich_document_id": active_document_id,
                            "active_pane_id": pane_id,
                            "rich_document_revision": revision,
                        })
                        .to_string(),
                    );
                }
            }
            return;
        }
        if target.starts_with(crate::code_editor::CODE_EDITOR_DIAGNOSTIC_NOTE_REF_AUTHOR_PREFIX) {
            let document_id = self
                .observed.cross_reference.semantic()
                .and_then(|semantic| serde_json::from_str::<serde_json::Value>(semantic).ok())
                .filter(|semantic| {
                    semantic["action"].as_str() == Some("reveal-diagnostic-related-note")
                        && semantic["target"].as_str() == Some(target.as_str())
                })
                .and_then(|semantic| semantic["document_id"].as_str().map(ToOwned::to_owned));
            let Some(document_id) = document_id else {
                return;
            };
            let rich_document_author_id = format!("rich-editor.document.{document_id}");
            let exact_document_mounted = snapshot
                .find_by_author_id(&rich_document_author_id)
                .is_some_and(|node| node.value.as_deref() == Some(document_id.as_str()));
            let rich_text_mounted = snapshot.find_by_author_id("editor.rich.text").is_some();
            if let Some((pane_id, active_document_id)) = self.active_rich_document_binding() {
                if active_document_id == document_id && exact_document_mounted && rich_text_mounted
                {
                    let rich = self.active_rich_state();
                    let revision = rich
                        .lock()
                        .map(|state| state.doc_revision())
                        .unwrap_or_default();
                    self.observed.cross_reference.complete_applied(
                        serde_json::json!({
                            "active_document_id": active_document_id,
                            "rich_document_author_id": rich_document_author_id,
                            "active_pane_id": pane_id,
                            "rich_document_revision": revision,
                            "rich_text_author_id": "editor.rich.text",
                        })
                        .to_string(),
                    );
                }
            }
            return;
        }
        if let Some(symbol_entity_id) = target.strip_prefix("code-ref-chip-") {
            let Some(code_ref) = self.observed.resolved_code_ref.as_ref() else {
                return;
            };
            if !symbol_matches(symbol_entity_id, &code_ref.symbol_entity_id, &code_ref.symbol_key) {
                return;
            }
            let panel = self.active_mounted_code_panel();
            let actual_path = panel.file_path().replace('\\', "/");
            let expected_path = code_ref.file_path.replace('\\', "/");
            let path_matches =
                actual_path == expected_path || actual_path.ends_with(&format!("/{expected_path}"));
            let visible = panel.last_visible_buffer_range();
            let expected_line = code_ref.line_start as usize;
            if path_matches && panel.is_buffer_line_painted(expected_line) {
                self.observed.cross_reference.complete_applied(
                    serde_json::json!({
                        "symbol_entity_id": code_ref.symbol_entity_id,
                        "source_id": code_ref.source_id,
                        "file_path": actual_path,
                        "line_start": expected_line,
                        "visible_line_start": visible.start,
                        "visible_line_end_exclusive": visible.end,
                    })
                    .to_string(),
                );
            }
        }
    }

    pub(super) fn project_cross_reference(
        &mut self,
        snapshot: &mut UiTreeSnapshot,
    ) {
        self.reconcile_cross_reference(snapshot);
        let code_symbol_search_generation = self
            .active_rich_state()
            .lock()
            .map(|state| state.code_symbol_search_generation)
            .unwrap_or_default();
        let declarations = snapshot
            .iter_nodes()
            .filter_map(|node| {
                let author_id = node.author_id.as_deref()?;
                let semantic = Self::reference_semantic(
                    author_id,
                    code_symbol_search_generation,
                    node.value.as_deref(),
                )?;
                let persistent = author_id.strip_prefix("ctx-menu.")
                    != Some(crate::code_editor::CODE_EDITOR_CTX_COPY_NOTE_REF_AUTHOR_ID);
                self.observed.cross_reference
                    // The split editor intentionally keeps both rich and code panes mounted. A
                    // code chip or NoteRefs row can therefore remain AccessKit-visible after the
                    // other pane becomes active; bind its exact stable node/declaration across the
                    // generation transition instead of falsely requiring disappearance.
                    .declaration(author_id, &semantic, persistent)
                    .map(|value| (author_id.to_owned(), value))
            })
            .collect::<Vec<_>>();
        for (author_id, value) in declarations {
            set_node_value(snapshot, &author_id, &value);
        }
        publish(snapshot, &CrossReference::CHANNEL, self.observed.cross_reference.observer_value());
    }

    pub(super) fn graph_open_semantic(&self, author_id: &str) -> Option<(String, String)> {
        let graph = self.editor_mounts.secondary.graph_view.lock().ok()?;
        let node = graph
            .nodes
            .iter()
            .find(|node| crate::graph::graph_view::node_author_id(&node.block_id) == author_id)?;
        let raw_block_id = node.block_id.clone();
        let semantic = serde_json::json!({
            "action": "graph.open-node",
            "target_author_id": author_id,
            "raw_block_id": raw_block_id,
            "content_type": node.content_type,
            "workspace_id": graph.workspace_id,
            "graph_request_generation": self.graph_request_generation,
            "source_pane_id": self.active_pane.as_ref().map(ToString::to_string),
        })
        .to_string();
        Some((raw_block_id, semantic))
    }

    pub(super) fn graph_action_semantic(&self, author_id: &str) -> Option<(Option<String>, String)> {
        if let Some((raw_block_id, semantic)) = self.graph_open_semantic(author_id) {
            return Some((Some(raw_block_id), semantic));
        }
        match author_id {
            "graph.add-edge" | "graph.remove-edge" => {
                let graph = self.editor_mounts.secondary.graph_view.lock().ok()?;
                let edges = graph
                    .edges
                    .iter()
                    .map(|edge| {
                        serde_json::json!({
                            "edge_id": edge.edge_id,
                            "source_id": edge.source,
                            "target_id": edge.target,
                        })
                    })
                    .collect::<Vec<_>>();
                Some((
                    None,
                    serde_json::json!({
                        "action": author_id,
                        "workspace_id": graph.workspace_id,
                        "graph_request_generation": self.graph_request_generation,
                        "edges_before": edges,
                    })
                    .to_string(),
                ))
            }
            "canvas.place-block" | "canvas.remove-placement" => {
                let board = self.editor_mounts.secondary.canvas_board.lock().ok()?;
                let placements = board
                    .placements
                    .iter()
                    .map(|placement| {
                        serde_json::json!({
                            "placement_id": placement.placement_id,
                            "block_id": placement.placed_block_id,
                            "x": placement.x,
                            "y": placement.y,
                        })
                    })
                    .collect::<Vec<_>>();
                Some((
                    None,
                    serde_json::json!({
                        "action": author_id,
                        "workspace_id": board.workspace_id,
                        "canvas_block_id": board.canvas_block_id,
                        "canvas_request_generation": self.canvas_request_generation,
                        "canvas_request_sequence": self.canvas_request_sequence,
                        "placements_before": placements,
                    })
                    .to_string(),
                ))
            }
            "collection.kanban-move" => {
                let view = self.editor_mounts.secondary.collection_view.lock().ok()?;
                let lanes = view
                    .results
                    .as_ref()
                    .map(|results| {
                        results
                            .groups
                            .iter()
                            .map(|lane| {
                                serde_json::json!({
                                    "lane": lane.key,
                                    "members": lane.blocks.iter().map(|block| &block.block_id).collect::<Vec<_>>(),
                                })
                            })
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                Some((
                    None,
                    serde_json::json!({
                        "action": author_id,
                        "workspace_id": view.workspace_id,
                        "view_block_id": view.view_block_id,
                        "collection_load_generation": self
                            .editor_mounts
                            .secondary
                            .collection_load_generation
                            .load(std::sync::atomic::Ordering::Acquire),
                        "lanes_before": lanes,
                    })
                    .to_string(),
                ))
            }
            crate::graph::graph_view::RETRY_AUTHOR_ID => {
                let graph = self.editor_mounts.secondary.graph_view.lock().ok()?;
                graph.error.as_ref()?;
                Some((
                    None,
                    serde_json::json!({
                        "action": author_id,
                        "workspace_id": graph.workspace_id,
                        "graph_request_generation": self.graph_request_generation,
                        "error_before": graph.error,
                    })
                    .to_string(),
                ))
            }
            _ => None,
        }
    }

    pub(super) fn begin_dispatched_action(&mut self, expected_author_id: &str) -> DispatchGate {
        if self.observed.graph_action.is_pending()
        {
            return DispatchGate::NoModelActivation;
        }
        let activation = self.dispatched_activation();
        let Some((author_id, payload, declared_semantic)) = activation else {
            return DispatchGate::NoModelActivation;
        };
        if author_id != expected_author_id {
            return DispatchGate::NoModelActivation;
        }
        let expected_semantic_action = if author_id.starts_with("graph.node.") {
            "graph.open-node"
        } else {
            author_id.as_str()
        };
        let Some(declared_semantic) = declared_semantic.filter(|semantic| {
            serde_json::from_str::<serde_json::Value>(semantic)
                .ok()
                .is_some_and(|value| {
                    value["action"].as_str() == Some(expected_semantic_action)
                        && (!author_id.starts_with("graph.node.")
                            || value["target_author_id"].as_str() == Some(author_id.as_str()))
                })
        }) else {
            return DispatchGate::RejectedStale;
        };
        let Some((raw_block_id, current_semantic)) = self.graph_action_semantic(&author_id) else {
            self.observed.graph_action.begin(Instant::now(), author_id,
                None,
                payload,
                declared_semantic.clone(),
            );
            self.observed.graph_action.complete_failed(
                "MT-042 action context disappeared between inspect and dispatch".to_owned(),
                serde_json::json!({
                    "declared_semantic": declared_semantic,
                    "current_semantic": null,
                })
                .to_string(),
            );
            return DispatchGate::RejectedStale;
        };
        if declared_semantic != current_semantic {
            self.observed.graph_action.begin(Instant::now(), author_id,
                raw_block_id,
                payload,
                declared_semantic.clone(),
            );
            self.observed.graph_action.complete_failed(
                "stale MT-042 action context changed between inspect and dispatch".to_owned(),
                serde_json::json!({
                    "declared_semantic": declared_semantic,
                    "current_semantic": current_semantic,
                })
                .to_string(),
            );
            return DispatchGate::RejectedStale;
        }
        self.observed.graph_action
            .begin(Instant::now(), author_id, raw_block_id, payload, declared_semantic);
        DispatchGate::Accepted
    }

    pub(super) fn reconcile_graph_open(&mut self) {
        if !self.observed.graph_action.is_pending()
        {
            let activation = self.dispatched_activation();
            if let Some((author_id, payload, declared_semantic)) = activation {
                if let Some((raw_block_id, current_semantic)) =
                    self.graph_action_semantic(&author_id)
                {
                    let Some(declared_semantic) = declared_semantic.filter(|semantic| {
                        serde_json::from_str::<serde_json::Value>(semantic)
                            .ok()
                            .is_some_and(|value| {
                                value["action"].as_str() == Some(author_id.as_str())
                            })
                    }) else {
                        return;
                    };
                    self.observed.graph_action.begin(Instant::now(), author_id,
                        raw_block_id,
                        payload,
                        declared_semantic.clone(),
                    );
                    if declared_semantic != current_semantic {
                        self.observed.graph_action.complete_failed(
                            "stale MT-042 action context changed between inspect and dispatch"
                                .to_owned(),
                            serde_json::json!({
                                "declared_semantic": declared_semantic,
                                "current_semantic": current_semantic,
                            })
                            .to_string(),
                        );
                    }
                }
            } else {
                self.observed.graph_action.settle_for_next_action();
            }
        }

        if !self.observed.graph_action.is_pending()
        {
            return;
        }
        let Some(author_id) = self
            .observed.graph_action.target()
            .map(ToOwned::to_owned)
        else {
            return;
        };
        if author_id != crate::graph::graph_view::RETRY_AUTHOR_ID
            && !author_id.starts_with("graph.node.")
        {
            self.reconcile_mutation(&author_id);
            return;
        }
        if author_id == crate::graph::graph_view::RETRY_AUTHOR_ID {
            let graph = self.editor_mounts.secondary.graph_view.lock();
            let Ok(graph) = graph else { return };
            let baseline = self
                .observed.graph_action.semantic()
                .and_then(|value| serde_json::from_str::<serde_json::Value>(value).ok())
                .and_then(|value| value["graph_request_generation"].as_u64())
                .unwrap_or_default();
            if self.graph_request_generation <= baseline || graph.loading {
                return;
            }
            let detail = serde_json::json!({
                "workspace_id": graph.workspace_id,
                "request_generation_before": baseline,
                "request_generation_after": self.graph_request_generation,
                "node_count": graph.nodes.len(),
                "terminal_error": graph.error,
            })
            .to_string();
            if let Some(error) = graph.error.clone() {
                drop(graph);
                self.observed.graph_action
                    .complete_failed(error, detail);
            } else {
                drop(graph);
                self.observed.graph_action.complete_applied(detail);
            }
            return;
        }
        let Some(raw_block_id) = self
            .observed.graph_action.progress.raw_block_id
            .as_deref()
            .map(ToOwned::to_owned)
        else {
            return;
        };
        let semantic = self
            .observed.graph_action.semantic()
            .and_then(|value| serde_json::from_str::<serde_json::Value>(value).ok());
        let expected_workspace = semantic
            .as_ref()
            .and_then(|value| value["workspace_id"].as_str())
            .unwrap_or_default();
        let expected_graph_generation = semantic
            .as_ref()
            .and_then(|value| value["graph_request_generation"].as_u64())
            .unwrap_or_default();
        let expected_pane_id = semantic
            .as_ref()
            .and_then(|value| value["source_pane_id"].as_str())
            .unwrap_or_default();
        if self.active_project_id != expected_workspace
            || self.graph_request_generation != expected_graph_generation
        {
            self.observed.graph_action.complete_failed(
                "graph open context changed before the exact document load terminalized".to_owned(),
                serde_json::json!({
                    "requested_raw_block_id": raw_block_id,
                    "expected_workspace_id": expected_workspace,
                    "current_workspace_id": self.active_project_id,
                    "expected_graph_request_generation": expected_graph_generation,
                    "current_graph_request_generation": self.graph_request_generation,
                })
                .to_string(),
            );
            return;
        }
        let content_type = semantic
            .as_ref()
            .and_then(|value| value["content_type"].as_str())
            .unwrap_or_default();
        if content_type != "note" {
            let active_pane_id = self.active_pane.as_ref().map(ToString::to_string);
            let exact_tab_open = self
                .tab_bar_states
                .get(&PaneId::from(expected_pane_id))
                .and_then(|bar| bar.active())
                .is_some_and(|tab| {
                    tab.pane_type == PaneType::LoomBlock
                        && tab.content_id.as_deref() == Some(raw_block_id.as_str())
                });
            if active_pane_id.as_deref() == Some(expected_pane_id) && exact_tab_open {
                self.observed.graph_action.complete_applied(
                    serde_json::json!({
                        "requested_raw_block_id": raw_block_id,
                        "opened_content_id": raw_block_id,
                        "active_pane_id": expected_pane_id,
                        "pane_type": "LoomBlock",
                        "graph_request_generation": expected_graph_generation,
                        "action_generation": self.observed.graph_action.generation(),
                    })
                    .to_string(),
                );
            } else {
                self.observed.graph_action.complete_failed(
                    "graph open did not mount the exact LoomBlock target in the source pane"
                        .to_owned(),
                    serde_json::json!({
                        "requested_raw_block_id": raw_block_id,
                        "expected_pane_id": expected_pane_id,
                        "active_pane_id": active_pane_id,
                        "exact_tab_open": exact_tab_open,
                    })
                    .to_string(),
                );
            }
            return;
        }
        let Some((pane_id, active_document_id)) = self.active_rich_document_binding() else {
            self.observed.graph_action.complete_failed(
                "graph open did not produce an active rich-document binding".to_owned(),
                serde_json::json!({
                    "requested_raw_block_id": raw_block_id,
                    "expected_pane_id": expected_pane_id,
                })
                .to_string(),
            );
            return;
        };
        if active_document_id != raw_block_id || pane_id != expected_pane_id {
            self.observed.graph_action.complete_failed(
                "graph open navigated to a different pane or document".to_owned(),
                serde_json::json!({
                    "requested_raw_block_id": raw_block_id,
                    "opened_rich_document_id": active_document_id,
                    "expected_pane_id": expected_pane_id,
                    "active_pane_id": pane_id,
                })
                .to_string(),
            );
            return;
        }
        let view_key = (pane_id.clone(), raw_block_id.clone());
        let Some(load) = self.note_loads.load(&view_key).cloned() else {
            return;
        };
        let observed_generation = load
            .loading_generation
            .or(load.completed_generation)
            .or_else(|| load.failure.as_ref().map(|failure| failure.generation));
        let Some(expected_load_generation) = self.observed.graph_action.progress.rich_load_generation
        else {
            self.observed.graph_action.complete_failed(
                "exact graph-open load generation was never bound".to_owned(),
                serde_json::json!({
                    "requested_raw_block_id": raw_block_id,
                    "observed_rich_load_generation": observed_generation,
                })
                .to_string(),
            );
            return;
        };
        if observed_generation != Some(expected_load_generation) {
            self.observed.graph_action.complete_failed(
                "rich document load generation changed before graph-open completion".to_owned(),
                serde_json::json!({
                    "requested_raw_block_id": raw_block_id,
                    "expected_rich_load_generation": expected_load_generation,
                    "observed_rich_load_generation": observed_generation,
                })
                .to_string(),
            );
            return;
        }
        if let Some(failure) = load.failure.as_ref() {
            if failure.document_id == raw_block_id && failure.generation == expected_load_generation
            {
                self.observed.graph_action.complete_failed(
                    failure.message.clone(),
                    serde_json::json!({
                        "requested_raw_block_id": raw_block_id,
                        "opened_rich_document_id": active_document_id,
                        "active_pane_id": pane_id,
                        "rich_document_load_generation": expected_load_generation,
                        "graph_request_generation": expected_graph_generation,
                    })
                    .to_string(),
                );
            }
            return;
        }
        let Some(loaded_version) = load.loaded_version else {
            return;
        };
        if load.loading_generation.is_some()
            || load.completed_generation != Some(expected_load_generation)
            || !self
                .editor_mounts
                .rich_documents
                .is_view_ready(&raw_block_id, &pane_id)
        {
            return;
        }
        let rich_state = self
            .editor_mounts
            .rich_documents
            .state_for_view(Some(&raw_block_id), &pane_id);
        let document_revision = rich_state
            .lock()
            .map(|state| state.doc_revision())
            .unwrap_or_default();
        self.observed.graph_action.complete_applied(
            serde_json::json!({
                "requested_raw_block_id": raw_block_id,
                "opened_rich_document_id": active_document_id,
                "active_pane_id": pane_id,
                "rich_document_load_revision": loaded_version,
                "rich_document_load_generation": expected_load_generation,
                "rich_document_model_revision": document_revision,
                "graph_request_generation": expected_graph_generation,
                "action_generation": self.observed.graph_action.generation(),
            })
            .to_string(),
        );
    }

    pub(super) fn reconcile_mutation(&mut self, author_id: &str) {
        let semantic = self
            .observed.graph_action.semantic()
            .and_then(|value| serde_json::from_str::<serde_json::Value>(value).ok());
        let payload = self
            .observed.graph_action.progress.pending_payload
            .as_deref()
            .and_then(|value| serde_json::from_str::<serde_json::Value>(value).ok());
        let (Some(semantic), Some(payload)) = (semantic, payload) else {
            self.observed.graph_action.complete_failed(
                "malformed or missing parameterized knowledge-action payload".to_owned(),
                serde_json::json!({
                    "target_author_id": author_id,
                    "payload": self.observed.graph_action.progress.pending_payload,
                })
                .to_string(),
            );
            return;
        };
        let expected_workspace = semantic["workspace_id"].as_str().unwrap_or_default();
        if expected_workspace != self.active_project_id {
            self.observed.graph_action.complete_failed(
                "knowledge-action workspace changed before completion".to_owned(),
                serde_json::json!({
                    "target_author_id": author_id,
                    "expected_workspace_id": expected_workspace,
                    "current_workspace_id": self.active_project_id,
                })
                .to_string(),
            );
            return;
        }
        let payload_error = match author_id {
            "graph.add-edge" => (payload["source_id"].as_str().unwrap_or_default().is_empty()
                || payload["target_id"].as_str().unwrap_or_default().is_empty())
            .then_some("graph.add-edge requires non-empty source_id and target_id"),
            "graph.remove-edge" => {
                let edge_id = payload["edge_id"].as_str().unwrap_or_default();
                (edge_id.is_empty()
                    || !semantic["edges_before"]
                        .as_array()
                        .is_some_and(|edges| edges.iter().any(|edge| edge["edge_id"] == edge_id)))
                .then_some("graph.remove-edge requires an edge in the declared baseline")
            }
            "canvas.place-block" => (payload["block_id"].as_str().unwrap_or_default().is_empty()
                || payload["x"].as_f64().is_none()
                || payload["y"].as_f64().is_none())
            .then_some("canvas.place-block requires block_id, x, and y"),
            "canvas.remove-placement" => {
                let placement_id = payload["placement_id"].as_str().unwrap_or_default();
                (placement_id.is_empty()
                    || !semantic["placements_before"]
                        .as_array()
                        .is_some_and(|placements| {
                            placements
                                .iter()
                                .any(|placement| placement["placement_id"] == placement_id)
                        }))
                .then_some("canvas.remove-placement requires a placement in the declared baseline")
            }
            "collection.kanban-move" => {
                let block_id = payload["block_id"].as_str().unwrap_or_default();
                let from_lane = payload["from_lane"].as_str().unwrap_or_default();
                let to_lane = payload["to_lane"].as_str().unwrap_or_default();
                let baseline_has_source =
                    semantic["lanes_before"].as_array().is_some_and(|lanes| {
                        lanes.iter().any(|lane| {
                            lane["lane"] == from_lane
                                && lane["members"].as_array().is_some_and(|members| {
                                    members.iter().any(|member| member == block_id)
                                })
                        })
                    });
                (block_id.is_empty()
                    || from_lane.is_empty()
                    || to_lane.is_empty()
                    || from_lane == to_lane
                    || !baseline_has_source)
                    .then_some(
                        "collection.kanban-move payload does not match the declared source lane",
                    )
            }
            _ => Some("unsupported MT-042 parameterized action"),
        };
        if let Some(error) = payload_error {
            self.observed.graph_action.complete_failed(
                error.to_owned(),
                serde_json::json!({
                    "target_author_id": author_id,
                    "payload": payload,
                    "declared_semantic": semantic,
                })
                .to_string(),
            );
            return;
        }
        if self.observed.graph_action.progress.operation_generation
            != Some(self.observed.graph_action.generation())
        {
            self.observed.graph_action.complete_failed(
                "validated model action did not launch an operation".to_owned(),
                serde_json::json!({
                    "target_author_id": author_id,
                    "action_generation": self.observed.graph_action.generation(),
                    "operation_generation": self.observed.graph_action.progress.operation_generation,
                })
                .to_string(),
            );
            return;
        }
        match self.observed.graph_action.progress.operation_outcome.as_ref() {
            Some(Ok(())) => {}
            Some(Err(error)) => {
                self.observed.graph_action.complete_failed(
                    error.clone(),
                    serde_json::json!({
                        "target_author_id": author_id,
                        "operation_generation": self.observed.graph_action.progress.operation_generation,
                        "operation_cell_identity": self.observed.graph_action.progress.operation_cell_identity,
                        "payload": payload,
                    })
                    .to_string(),
                );
                return;
            }
            None => return,
        }
        match author_id {
            "graph.add-edge" => {
                let source_id = payload["source_id"].as_str().unwrap_or_default();
                let target_id = payload["target_id"].as_str().unwrap_or_default();
                if source_id.is_empty() || target_id.is_empty() {
                    self.observed.graph_action.complete_failed(
                        "graph.add-edge requires non-empty source_id and target_id".to_owned(),
                        payload.to_string(),
                    );
                    return;
                }
                let baseline_generation = semantic["graph_request_generation"]
                    .as_u64()
                    .unwrap_or_default();
                let Some(created_edge_id) = self
                    .observed.graph_action.progress.operation_result_identity
                    .clone()
                else {
                    self.observed.graph_action.complete_failed(
                        "graph edge create returned no backend-minted edge identity".to_owned(),
                        payload.to_string(),
                    );
                    return;
                };
                let baseline_edge_ids = semantic["edges_before"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|edge| edge["edge_id"].as_str())
                    .map(ToOwned::to_owned)
                    .collect::<Vec<_>>();
                if baseline_edge_ids
                    .iter()
                    .any(|edge_id| edge_id == &created_edge_id)
                {
                    self.observed.graph_action.complete_failed(
                        "backend edge receipt reused an identity already present in the declared baseline"
                            .to_owned(),
                        serde_json::json!({
                            "backend_minted_edge_id": created_edge_id,
                            "baseline_edge_ids": baseline_edge_ids,
                        })
                        .to_string(),
                    );
                    return;
                }
                let graph = self.editor_mounts.secondary.graph_view.lock();
                let Ok(graph) = graph else { return };
                if let Some(error) = graph.error.clone() {
                    drop(graph);
                    self.observed.graph_action
                        .complete_failed(error, payload.to_string());
                    return;
                }
                if graph.workspace_id != expected_workspace
                    || graph.loading
                    || self.graph_request_generation <= baseline_generation
                {
                    return;
                }
                let created = graph.edges.iter().find(|edge| {
                    edge.edge_id.as_deref() == Some(created_edge_id.as_str())
                        && edge.source == source_id
                        && edge.target == target_id
                });
                let Some(created) = created else {
                    drop(graph);
                    self.observed.graph_action.complete_failed(
                        "authoritative graph refresh omitted the exact created edge".to_owned(),
                        serde_json::json!({
                            "backend_minted_edge_id": created_edge_id,
                            "source_id": source_id,
                            "target_id": target_id,
                        })
                        .to_string(),
                    );
                    return;
                };
                let detail = serde_json::json!({
                    "workspace_id": expected_workspace,
                    "source_id": source_id,
                    "target_id": target_id,
                    "backend_minted_edge_id": created.edge_id,
                    "baseline_edge_ids": baseline_edge_ids,
                    "backend_minted_edge_absent_from_baseline": true,
                    "request_generation_before": baseline_generation,
                    "request_generation_after": self.graph_request_generation,
                })
                .to_string();
                drop(graph);
                self.observed.graph_action.complete_applied(detail);
            }
            "graph.remove-edge" => {
                let edge_id = payload["edge_id"].as_str().unwrap_or_default();
                let baseline_generation = semantic["graph_request_generation"]
                    .as_u64()
                    .unwrap_or_default();
                let existed_before = semantic["edges_before"]
                    .as_array()
                    .is_some_and(|edges| edges.iter().any(|edge| edge["edge_id"] == edge_id));
                if edge_id.is_empty() || !existed_before {
                    self.observed.graph_action.complete_failed(
                        "graph.remove-edge requires an edge present in the declared baseline"
                            .to_owned(),
                        payload.to_string(),
                    );
                    return;
                }
                let graph = self.editor_mounts.secondary.graph_view.lock();
                let Ok(graph) = graph else { return };
                if let Some(error) = graph.error.clone() {
                    drop(graph);
                    self.observed.graph_action
                        .complete_failed(error, payload.to_string());
                    return;
                }
                if graph.workspace_id != expected_workspace
                    || graph.loading
                    || self.graph_request_generation <= baseline_generation
                {
                    return;
                }
                if graph
                    .edges
                    .iter()
                    .any(|edge| edge.edge_id.as_deref() == Some(edge_id))
                {
                    drop(graph);
                    self.observed.graph_action.complete_failed(
                        "authoritative graph refresh still contains the removed edge".to_owned(),
                        payload.to_string(),
                    );
                    return;
                }
                let detail = serde_json::json!({
                    "workspace_id": expected_workspace,
                    "removed_edge_id": edge_id,
                    "request_generation_before": baseline_generation,
                    "request_generation_after": self.graph_request_generation,
                })
                .to_string();
                drop(graph);
                self.observed.graph_action.complete_applied(detail);
            }
            "canvas.place-block" => {
                let block_id = payload["block_id"].as_str().unwrap_or_default();
                let x = payload["x"].as_f64();
                let y = payload["y"].as_f64();
                if block_id.is_empty() || x.is_none() || y.is_none() {
                    self.observed.graph_action.complete_failed(
                        "canvas.place-block requires block_id, x, and y".to_owned(),
                        payload.to_string(),
                    );
                    return;
                }
                let baseline_ids = semantic["placements_before"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|placement| placement["placement_id"].as_str())
                    .collect::<std::collections::HashSet<_>>();
                let baseline_generation = semantic["canvas_request_generation"]
                    .as_u64()
                    .unwrap_or_default();
                let baseline_sequence = semantic["canvas_request_sequence"]
                    .as_u64()
                    .unwrap_or_default();
                let board = self.editor_mounts.secondary.canvas_board.lock();
                let Ok(board) = board else { return };
                if let Some(error) = board.error.clone() {
                    drop(board);
                    self.observed.graph_action
                        .complete_failed(error, payload.to_string());
                    return;
                }
                if board.workspace_id != expected_workspace
                    || board.canvas_block_id
                        != semantic["canvas_block_id"].as_str().unwrap_or_default()
                    || self.canvas_request_generation != baseline_generation
                    || board.loading
                    || self.canvas_request_sequence <= baseline_sequence
                {
                    return;
                }
                let Some(exact_placement_id) = self
                    .observed.graph_action.progress.operation_result_identity
                    .as_deref()
                else {
                    return;
                };
                let placed = board.placements.iter().find(|placement| {
                    placement.placement_id == exact_placement_id
                        && placement.placed_block_id == block_id
                        && (f64::from(placement.x) - x.unwrap()).abs() < 0.1
                        && (f64::from(placement.y) - y.unwrap()).abs() < 0.1
                        && !baseline_ids.contains(placement.placement_id.as_str())
                });
                let Some(placed) = placed else { return };
                let detail = serde_json::json!({
                    "workspace_id": expected_workspace,
                    "canvas_block_id": board.canvas_block_id,
                    "placed_block_id": block_id,
                    "backend_minted_placement_id": exact_placement_id,
                    "x": placed.x,
                    "y": placed.y,
                    "request_generation": baseline_generation,
                    "request_sequence_before": baseline_sequence,
                    "request_sequence_after": self.canvas_request_sequence,
                })
                .to_string();
                drop(board);
                self.observed.graph_action.complete_applied(detail);
            }
            "canvas.remove-placement" => {
                let placement_id = payload["placement_id"].as_str().unwrap_or_default();
                let existed_before =
                    semantic["placements_before"]
                        .as_array()
                        .is_some_and(|placements| {
                            placements
                                .iter()
                                .any(|placement| placement["placement_id"] == placement_id)
                        });
                if placement_id.is_empty() || !existed_before {
                    self.observed.graph_action.complete_failed(
                        "canvas.remove-placement requires a placement in the declared baseline"
                            .to_owned(),
                        payload.to_string(),
                    );
                    return;
                }
                let baseline_generation = semantic["canvas_request_generation"]
                    .as_u64()
                    .unwrap_or_default();
                let baseline_sequence = semantic["canvas_request_sequence"]
                    .as_u64()
                    .unwrap_or_default();
                let board = self.editor_mounts.secondary.canvas_board.lock();
                let Ok(board) = board else { return };
                if let Some(error) = board.error.clone() {
                    drop(board);
                    self.observed.graph_action
                        .complete_failed(error, payload.to_string());
                    return;
                }
                if board.workspace_id != expected_workspace
                    || board.canvas_block_id
                        != semantic["canvas_block_id"].as_str().unwrap_or_default()
                    || self.canvas_request_generation != baseline_generation
                    || board.loading
                    || self.canvas_request_sequence <= baseline_sequence
                {
                    return;
                }
                if board
                    .placements
                    .iter()
                    .any(|placement| placement.placement_id == placement_id)
                {
                    drop(board);
                    self.observed.graph_action.complete_failed(
                        "authoritative canvas refresh still contains the removed placement"
                            .to_owned(),
                        payload.to_string(),
                    );
                    return;
                }
                let detail = serde_json::json!({
                    "workspace_id": expected_workspace,
                    "canvas_block_id": board.canvas_block_id,
                    "removed_placement_id": placement_id,
                    "request_generation": baseline_generation,
                    "request_sequence_before": baseline_sequence,
                    "request_sequence_after": self.canvas_request_sequence,
                })
                .to_string();
                drop(board);
                self.observed.graph_action.complete_applied(detail);
            }
            "collection.kanban-move" => {
                let block_id = payload["block_id"].as_str().unwrap_or_default();
                let from_lane = payload["from_lane"].as_str().unwrap_or_default();
                let to_lane = payload["to_lane"].as_str().unwrap_or_default();
                let baseline_has_source =
                    semantic["lanes_before"].as_array().is_some_and(|lanes| {
                        lanes.iter().any(|lane| {
                            lane["lane"] == from_lane
                                && lane["members"].as_array().is_some_and(|members| {
                                    members.iter().any(|member| member == block_id)
                                })
                        })
                    });
                if block_id.is_empty()
                    || from_lane.is_empty()
                    || to_lane.is_empty()
                    || from_lane == to_lane
                    || !baseline_has_source
                {
                    self.observed.graph_action.complete_failed(
                        "collection.kanban-move payload does not match the declared source lane"
                            .to_owned(),
                        payload.to_string(),
                    );
                    return;
                }
                let baseline_generation = semantic["collection_load_generation"]
                    .as_u64()
                    .unwrap_or_default();
                let current_generation = self
                    .editor_mounts
                    .secondary
                    .collection_load_generation
                    .load(std::sync::atomic::Ordering::Acquire);
                let view = self.editor_mounts.secondary.collection_view.lock();
                let Ok(view) = view else { return };
                if let Some(error) = view.error.clone() {
                    drop(view);
                    self.observed.graph_action
                        .complete_failed(error, payload.to_string());
                    return;
                }
                if view.workspace_id != expected_workspace
                    || view.view_block_id != semantic["view_block_id"].as_str().unwrap_or_default()
                    || view.loading
                    || view.in_flight
                    || current_generation <= baseline_generation
                {
                    return;
                }
                let Some(results) = view.results.as_ref() else {
                    drop(view);
                    self.observed.graph_action.complete_failed(
                        "authoritative collection refresh returned no grouped results".to_owned(),
                        payload.to_string(),
                    );
                    return;
                };
                let in_target = results.groups.iter().any(|lane| {
                    lane.key == to_lane
                        && lane.blocks.iter().any(|block| block.block_id == block_id)
                });
                let in_source = results.groups.iter().any(|lane| {
                    lane.key == from_lane
                        && lane.blocks.iter().any(|block| block.block_id == block_id)
                });
                if !in_target || in_source {
                    drop(view);
                    self.observed.graph_action.complete_failed(
                        "authoritative collection refresh did not apply the exact lane move"
                            .to_owned(),
                        payload.to_string(),
                    );
                    return;
                }
                let detail = serde_json::json!({
                    "workspace_id": expected_workspace,
                    "view_block_id": view.view_block_id,
                    "block_id": block_id,
                    "from_lane": from_lane,
                    "to_lane": to_lane,
                    "request_generation_before": baseline_generation,
                    "request_generation_after": current_generation,
                })
                .to_string();
                drop(view);
                self.observed.graph_action.complete_applied(detail);
            }
            _ => {}
        }
    }

    pub(super) fn project_graph_open(
        &mut self,
        snapshot: &mut UiTreeSnapshot,
    ) {
        self.reconcile_graph_open();
        let declarations = snapshot
            .iter_nodes()
            .filter_map(|node| {
                let author_id = node.author_id.as_deref()?;
                let (_, semantic) = self.graph_action_semantic(author_id)?;
                self.observed.graph_action
                    .declaration(author_id, &semantic, graph_target_mode(author_id))
                    .map(|value| (author_id.to_owned(), value))
            })
            .collect::<Vec<_>>();
        for (author_id, value) in declarations {
            set_node_value(snapshot, &author_id, &value);
        }
        publish(snapshot, &GraphAction::CHANNEL, self.observed.graph_action.observer_value());
    }

    // ── WP-KERNEL-012 MT-024 V4: authoritative mounted pin-removal completion ────────────────────────

    /// The `(workspace_id, block_id)` a mounted `sidebar.pin.{id}.remove` control currently addresses.
    /// Derived from the live mounted panel, so a control that is no longer backed by a real pinned row
    /// produces no declaration and therefore cannot be steered into an unbacked completion.
    pub(super) fn sidebar_pin_removal_target(&self, author_id: &str) -> Option<(String, String)> {
        let panel = self.editor_mounts.secondary.sidebar_panel.lock().ok()?;
        let workspace_id = panel.workspace_id.clone();
        if workspace_id.is_empty() {
            return None;
        }
        let block = panel.pins.iter().find(|block| {
            crate::graph::sidebar_panel::pin_remove_author_id(&block.block_id) == author_id
        })?;
        Some((workspace_id, block.block_id.clone()))
    }

    /// Bind a mounted `SidebarEvent::RemovePin` to the durable MT-024 observer. Called from the host
    /// event pump so an operator-driven removal is equally observable; the projection reconcile below
    /// covers the Argus dispatch ordering.
    pub(super) fn begin_sidebar_pin_removal(&mut self, workspace_id: &str, block_id: &str) {
        let target = crate::graph::sidebar_panel::pin_remove_author_id(block_id);
        let semantic = pin_removal::semantic(workspace_id, block_id, &target);
        self.observed.pin_removal.begin(Instant::now(), target,
            workspace_id.to_owned(),
            block_id.to_owned(),
            semantic,
        );
    }

    /// Collapse a backend-authored message into a single control-character-free line no longer than
    /// `max_bytes`. The click-completion token rejects control characters and caps its error/detail
    /// fields, so an unbounded or multi-line backend body would otherwise make the whole terminal
    /// token unserializable and silently degrade the receipt back to `Indeterminate`.
    pub(super) fn bounded_text(value: &str, max_bytes: usize) -> String {
        let sanitized = value
            .chars()
            .map(|character| {
                if character.is_control() {
                    ' '
                } else {
                    character
                }
            })
            .collect::<String>();
        let trimmed = sanitized.trim();
        if trimmed.is_empty() {
            return "unspecified sidebar mutation failure".to_owned();
        }
        if trimmed.len() <= max_bytes {
            return trimmed.to_owned();
        }
        let mut cut = max_bytes.saturating_sub(1);
        while cut > 0 && !trimmed.is_char_boundary(cut) {
            cut -= 1;
        }
        format!("{}…", &trimmed[..cut])
    }

    /// Bounded terminal proof detail for one pin removal: the backend's authoritative operation
    /// receipt plus the authoritative refreshed-pin evidence. Stays inside the click-completion
    /// `terminal_detail` byte budget because only counts (not the whole refreshed list) are carried.
    pub(super) fn sidebar_pin_removal_detail(
        completion: &PinRemoval<SidebarMutationReceipt>,
        refreshed_pin_count: Option<usize>,
        refreshed_contains_block: Option<bool>,
        refresh_error: Option<&str>,
    ) -> String {
        // The backend-authored strings inside the receipt are bounded here so the whole terminal
        // token always fits the click-completion detail budget.
        let mut receipt = completion.receipt().cloned();
        if let Some(receipt) = receipt.as_mut() {
            receipt.failure = receipt
                .failure
                .as_deref()
                .map(|failure| Self::bounded_text(failure, 320));
            receipt.event_ledger_lookup =
                Self::bounded_text(&receipt.event_ledger_lookup, 160);
        }
        serde_json::json!({
            "schema_id": "hsk.wp_kernel_012.mt_024.pin_removal_terminal_detail@1",
            "target_author_id": completion.target(),
            "workspace_id": completion.workspace_id(),
            "block_id": completion.block_id(),
            "operation_receipt": receipt,
            "authoritative_refreshed_pin_count": refreshed_pin_count,
            "authoritative_refresh_contains_block": refreshed_contains_block,
            "authoritative_refresh_error": refresh_error
                .map(|error| Self::bounded_text(error, 320)),
        })
        .to_string()
    }

    /// Advance the durable observer for an Argus-dispatched Remove control before the same captured
    /// snapshot is acknowledged. Without this the first post-dispatch snapshot would still show the
    /// observer at its pre-click generation and the ActionChannel would terminalize the receipt as
    /// `Indeterminate` — the exact MT-024 FAIL_V4 defect.
    pub(super) fn reconcile_sidebar_pin_removal(&mut self) {
        if self.observed.pin_removal.is_pending() {
            return;
        }
        let activation = self.dispatched_activation();
        // NOTE: a terminal (Applied/Failed) observer is deliberately NOT reset here. The durable
        // terminal token — including the authoritative operation receipt in `terminal_detail` — must
        // stay inspectable after the ActionChannel has acknowledged the receipt, so an external
        // verifier can re-read the exact proof. A later removal advances it in place: the terminal
        // state is a valid, non-Pending baseline at the same generation the controls declare.
        let Some((author_id, _payload, declared_semantic)) = activation else {
            return;
        };
        let Some((workspace_id, block_id)) = self.sidebar_pin_removal_target(&author_id)
        else {
            return;
        };
        let current_semantic =
            pin_removal::semantic(&workspace_id, &block_id, &author_id);
        let Some(declared_semantic) = declared_semantic.filter(|semantic| {
            serde_json::from_str::<serde_json::Value>(semantic)
                .ok()
                .is_some_and(|value| {
                    value["action"].as_str() == Some("sidebar.remove-pin")
                        && value["target_author_id"].as_str() == Some(author_id.as_str())
                })
        }) else {
            return;
        };
        self.observed.pin_removal.begin(Instant::now(), author_id,
            workspace_id,
            block_id,
            declared_semantic.clone(),
        );
        if declared_semantic != current_semantic {
            self.observed.pin_removal.complete_failed(
                "stale MT-024 sidebar pin-removal context changed between inspect and dispatch"
                    .to_owned(),
                serde_json::json!({
                    "declared_semantic": declared_semantic,
                    "current_semantic": current_semantic,
                })
                .to_string(),
            );
        }
    }

    pub(super) fn project_sidebar_pin_removal(
        &mut self,
        snapshot: &mut UiTreeSnapshot,
    ) {
        self.reconcile_sidebar_pin_removal();
        let declarations = snapshot
            .iter_nodes()
            .filter_map(|node| {
                let author_id = node.author_id.as_deref()?;
                let (workspace_id, block_id) = self.sidebar_pin_removal_target(author_id)?;
                let semantic =
                    pin_removal::semantic(&workspace_id, &block_id, author_id);
                self.observed.pin_removal
                    .declaration(author_id, &semantic)
                    .map(|value| (author_id.to_owned(), value))
            })
            .collect::<Vec<_>>();
        for (author_id, value) in declarations {
            set_node_value(snapshot, &author_id, &value);
            if self.observed.pin_removal.is_pending() {
                disable_node(snapshot, &author_id);
            }
        }
        publish(snapshot, &PinRemoval::<SidebarMutationReceipt>::CHANNEL, self.observed.pin_removal.observer_value());
    }

    // ── WP-KERNEL-012 MT-064 V5: canonical proposal-flow completion ─────────────────────────────

    /// The class a `fems-class-{class}` radio addresses, or `None` for any other author id.
    pub(super) fn proposal_class_for_author_id(
        author_id: &str,
    ) -> Option<crate::fems::memory_proposal::MemoryClass> {
        crate::fems::memory_proposal::MemoryClass::ORDER
            .into_iter()
            .find(|class| crate::fems::memory_proposal::fems_class_author_id(*class) == author_id)
    }

    /// The LIVE shared-selection state. Read from the live frame context's interaction bus, never
    /// from the throwaway snapshot-capture context (which owns no bus state).
    pub(super) fn live_selection_state(&self) -> SelectionState {
        let Some(ctx) = self.undo_live_context() else {
            return SelectionState::default();
        };
        let bus = crate::interop::InteractionBus::get_or_init(&ctx);
        crate::interop::InteractionBus::with_try_lock(&bus, |bus| {
            selection_state(bus.shared_selection())
        })
        .unwrap_or_default()
    }

    /// The current proposal operation identity (`none` when no proposal dialog/operation is open).
    pub(super) fn proposal_current_operation_id(&self) -> String {
        self.memory_proposal_operation
            .as_ref()
            .map(|operation| operation.operation_id.clone())
            .unwrap_or_else(|| "none".to_owned())
    }

    /// The exact pre-dispatch semantic an MT-064 proposal-flow control declares. Derived ONLY from
    /// state that is stable across the dispatch (pane/document identity, the requested class, the
    /// operation identity), so the declaration an Argus client inspects is byte-identical to the one
    /// the host binds when the click is dispatched.
    pub(super) fn proposal_semantic(&self, author_id: &str) -> Option<String> {
        match author_id {
            SELECT_ALL_TARGET => {
                let pane_id = self.active_pane.clone()?;
                let workspace_id = self.active_project_id.clone();
                let source = self.authoritative_text_source_for_pane(&pane_id, &workspace_id)?;
                let content = source.document_content?;
                Some(
                    serde_json::json!({
                        "action": "editor-select-all",
                        "target": author_id,
                        "pane_id": pane_id.to_string(),
                        "workspace_id": workspace_id,
                        "document_id": source.document_id,
                        "document_len": content.len(),
                        "document_content_hash":
                            crate::fems::memory_proposal::content_hash_of_selection(&content),
                        "expected_selection_state": SHARED_SELECTION_STATE_AUTHOR_ID,
                    })
                    .to_string(),
                )
            }
            PALETTE_ROW_TARGET => Some(
                serde_json::json!({
                    "action": "open-propose-to-memory-dialog",
                    "target": author_id,
                    "command_id": crate::fems::memory_proposal::FEMS_PROPOSE_COMMAND_ID,
                    "expected_dialog": crate::fems::memory_proposal::FEMS_PROPOSE_DIALOG_AUTHOR_ID,
                    "expected_class_state":
                        crate::fems::memory_proposal::FEMS_PROPOSE_CLASS_STATE_AUTHOR_ID,
                    "expected_confirm":
                        crate::fems::memory_proposal::FEMS_PROPOSE_CONFIRM_AUTHOR_ID,
                })
                .to_string(),
            ),
            crate::fems::memory_proposal::FEMS_PROPOSE_CONFIRM_AUTHOR_ID => {
                let operation = self.memory_proposal_operation.as_ref()?;
                Some(
                    serde_json::json!({
                        "action": "confirm-memory-proposal",
                        "target": author_id,
                        "operation_id": operation.operation_id,
                        "workspace_id": operation.workspace_id,
                        "expected_status":
                            crate::fems::memory_proposal::FEMS_PROPOSE_STATUS_AUTHOR_ID,
                        "expected_state": "completed",
                        "expected_outcome": "event_persisted",
                    })
                    .to_string(),
                )
            }
            _ => {
                let class = Self::proposal_class_for_author_id(author_id)?;
                Some(
                    serde_json::json!({
                        "action": "select-memory-class",
                        "target": author_id,
                        "class": class.wire(),
                        "expected_class_state":
                            crate::fems::memory_proposal::FEMS_PROPOSE_CLASS_STATE_AUTHOR_ID,
                    })
                    .to_string(),
                )
            }
        }
    }

    /// `true` only for a declaration THIS observer authored for THIS target. A neighbouring observer
    /// (MT-033's palette/menu declarations, MT-035's undo declarations) can address the same node, so
    /// a receipt is never bound to another mechanism's semantic.
    pub(super) fn proposal_declaration_is_own(declared_semantic: &str, author_id: &str) -> bool {
        serde_json::from_str::<serde_json::Value>(declared_semantic)
            .ok()
            .is_some_and(|value| {
                value["target"].as_str() == Some(author_id)
                    && matches!(
                        value["action"].as_str(),
                        Some(
                            "editor-select-all"
                                | "open-propose-to-memory-dialog"
                                | "select-memory-class"
                                | "confirm-memory-proposal"
                        )
                    )
            })
    }

    /// Advance the durable observer for an Argus-dispatched proposal-flow control BEFORE the same
    /// captured snapshot is acknowledged. Without this the first post-dispatch snapshot would still
    /// show the observer at its pre-click generation and the ActionChannel would terminalize the
    /// receipt as `Indeterminate` — the exact MT-064 FAIL_V4 defect.
    pub(super) fn reconcile_proposal_flow(&mut self) {
        if self.observed.memory_proposal_flow.is_pending() {
            return;
        }
        let activation = self.dispatched_activation();
        let Some((author_id, _payload, declared_semantic)) = activation else {
            return;
        };
        let Some(declared_semantic) = declared_semantic
            .filter(|semantic| Self::proposal_declaration_is_own(semantic, &author_id))
        else {
            return;
        };
        let Ok(declared) = serde_json::from_str::<serde_json::Value>(&declared_semantic) else {
            return;
        };
        let expectation = match declared["action"].as_str() {
            Some("editor-select-all") => {
                let (Some(pane_id), Some(document_id), Some(document_len), Some(content_hash)) = (
                    declared["pane_id"].as_str(),
                    declared["document_id"].as_str(),
                    declared["document_len"].as_u64(),
                    declared["document_content_hash"].as_str(),
                ) else {
                    return;
                };
                ProposalStep::SelectAll {
                    pane_id: pane_id.to_owned(),
                    document_id: document_id.to_owned(),
                    document_len: document_len as usize,
                    document_content_hash: content_hash.to_owned(),
                    prior_selection: self.observed.prior_selection.clone(),
                }
            }
            Some("open-propose-to-memory-dialog") => ProposalStep::OpenDialog {
                prior_operation_id: self.observed.prior_proposal_operation_id.clone(),
            },
            Some("select-memory-class") => {
                let Some(class_wire) = declared["class"].as_str() else {
                    return;
                };
                ProposalStep::SelectClass {
                    class_wire: class_wire.to_owned(),
                }
            }
            Some("confirm-memory-proposal") => {
                let Some(operation_id) = declared["operation_id"].as_str() else {
                    return;
                };
                ProposalStep::Confirm {
                    operation_id: operation_id.to_owned(),
                }
            }
            _ => return,
        };
        let current_semantic = self.proposal_semantic(&author_id);
        self.observed.memory_proposal_flow.begin(Instant::now(), author_id,
            declared_semantic.clone(),
            expectation,
        );
        if current_semantic.as_deref() != Some(declared_semantic.as_str()) {
            // The exact declared context no longer exists at dispatch time. That is a causally owned
            // failure of THIS action, not an unknown outcome, so it publishes a typed terminal
            // failure instead of decaying into a silent Indeterminate.
            self.observed.memory_proposal_flow.complete_failed(
                "stale MT-064 proposal-flow context changed between inspect and dispatch"
                    .to_owned(),
                serde_json::json!({
                    "schema_id": "hsk.wp_kernel_012.mt_064.stale_context@1",
                    "declared_semantic": declared_semantic,
                    "current_semantic": current_semantic,
                })
                .to_string(),
            );
        }
    }

    /// Terminalize the bound proposal-flow action from its OWN authoritative post-state.
    pub(super) fn advance_proposal_flow(
        &mut self,
        snapshot: &UiTreeSnapshot,
        selection: &SelectionState,
    ) {
        if !self.observed.memory_proposal_flow.is_pending() {
            return;
        }
        let Some(expectation) = self.observed.memory_proposal_flow.expectation().cloned() else {
            return;
        };
        match expectation {
            ProposalStep::SelectAll {
                pane_id,
                document_id,
                document_len,
                document_content_hash,
                prior_selection,
            } => {
                let observed = selection.value();
                let changed = observed != prior_selection;
                let full_range = selection.pane_id.as_deref() == Some(pane_id.as_str())
                    && selection.start == Some(0)
                    && selection.end == Some(document_len)
                    && selection.text_len == Some(document_len)
                    && selection.content_hash.as_deref() == Some(document_content_hash.as_str());
                if changed && full_range {
                    self.observed.memory_proposal_flow.complete_applied(
                        serde_json::json!({
                            "schema_id": "hsk.wp_kernel_012.mt_064.select_all_terminal_detail@1",
                            "target_author_id": SELECT_ALL_TARGET,
                            "pane_id": pane_id,
                            "document_id": document_id,
                            "document_len": document_len,
                            "document_content_hash": document_content_hash,
                            "prior_selection_state": prior_selection,
                            "observed_selection_state": observed,
                            "selection_state_author_id": SHARED_SELECTION_STATE_AUTHOR_ID,
                        })
                        .to_string(),
                    );
                }
            }
            ProposalStep::OpenDialog { prior_operation_id } => {
                let current_operation_id = self.proposal_current_operation_id();
                let fresh_operation =
                    current_operation_id != "none" && current_operation_id != prior_operation_id;
                let required = [
                    crate::fems::memory_proposal::FEMS_PROPOSE_DIALOG_AUTHOR_ID.to_owned(),
                    crate::fems::memory_proposal::FEMS_PROPOSE_CLASS_STATE_AUTHOR_ID.to_owned(),
                    crate::fems::memory_proposal::FEMS_PROPOSE_CONFIRM_AUTHOR_ID.to_owned(),
                    crate::fems::memory_proposal::fems_class_author_id(
                        crate::fems::memory_proposal::MemoryClass::Episodic,
                    ),
                    crate::fems::memory_proposal::fems_class_author_id(
                        crate::fems::memory_proposal::MemoryClass::Semantic,
                    ),
                    crate::fems::memory_proposal::fems_class_author_id(
                        crate::fems::memory_proposal::MemoryClass::Procedural,
                    ),
                ];
                let mounted = required
                    .iter()
                    .all(|author_id| Self::proposal_snapshot_has(snapshot, author_id));
                if self.pending_memory_proposal.is_some() && fresh_operation && mounted {
                    self.observed.memory_proposal_flow.complete_applied(
                        serde_json::json!({
                            "schema_id": "hsk.wp_kernel_012.mt_064.open_dialog_terminal_detail@1",
                            "target_author_id": PALETTE_ROW_TARGET,
                            "prior_operation_id": prior_operation_id,
                            "operation_id": current_operation_id,
                            "mounted_author_ids": required,
                            "class_state": Self::proposal_snapshot_value(
                                snapshot,
                                crate::fems::memory_proposal::FEMS_PROPOSE_CLASS_STATE_AUTHOR_ID,
                            ),
                        })
                        .to_string(),
                    );
                }
            }
            ProposalStep::SelectClass { class_wire } => {
                let Some(dialog) = self.pending_memory_proposal.as_ref() else {
                    return;
                };
                let class_state = Self::proposal_snapshot_value(
                    snapshot,
                    crate::fems::memory_proposal::FEMS_PROPOSE_CLASS_STATE_AUTHOR_ID,
                );
                let selected_matches = class_state.as_deref().is_some_and(|value| {
                    structured_field(value, "selected_class") == Some(class_wire.as_str())
                        && structured_field(value, "proposal_class")
                            == Some(class_wire.as_str())
                });
                let radio_author_id = format!(
                    "{}{class_wire}",
                    crate::fems::memory_proposal::FEMS_CLASS_AUTHOR_PREFIX
                );
                if selected_matches
                    && dialog.class.wire() == class_wire
                    && dialog.proposal.class.wire() == class_wire
                    && Self::proposal_snapshot_has(snapshot, &radio_author_id)
                {
                    let detail = serde_json::json!({
                        "schema_id": "hsk.wp_kernel_012.mt_064.select_class_terminal_detail@1",
                        "target_author_id": radio_author_id,
                        "requested_class": class_wire,
                        "selected_class": class_wire,
                        "previewed_proposal_class": dialog.proposal.class.wire(),
                        "review_gated": dialog.proposal.is_review_gated(),
                        "class_state_author_id":
                            crate::fems::memory_proposal::FEMS_PROPOSE_CLASS_STATE_AUTHOR_ID,
                        "class_state": class_state,
                        "content_hash": dialog.proposal.source.content_hash,
                    })
                    .to_string();
                    self.observed.memory_proposal_flow
                        .complete_applied(detail);
                }
            }
            ProposalStep::Confirm { operation_id } => {
                let Some(app_status) = self.memory_proposal_status_value.clone() else {
                    return;
                };
                if structured_field(&app_status, "operation_id")
                    != Some(operation_id.as_str())
                {
                    return;
                }
                // The mounted status node must carry the SAME value in this exact fresh tree; an
                // app-side field alone is not an observable post-state.
                let mounted_status = Self::proposal_snapshot_value(
                    snapshot,
                    crate::fems::memory_proposal::FEMS_PROPOSE_STATUS_AUTHOR_ID,
                );
                if mounted_status.as_deref() != Some(app_status.as_str()) {
                    return;
                }
                let state = structured_field(&app_status, "state");
                let outcome = structured_field(&app_status, "outcome");
                let proposal_id = structured_field(&app_status, "proposal_id")
                    .filter(|value| !value.is_empty() && *value != "none");
                let event_id = structured_field(&app_status, "event_id")
                    .filter(|value| !value.is_empty() && *value != "none");
                let detail = serde_json::json!({
                    "schema_id": "hsk.wp_kernel_012.mt_064.confirm_terminal_detail@1",
                    "target_author_id":
                        crate::fems::memory_proposal::FEMS_PROPOSE_CONFIRM_AUTHOR_ID,
                    "operation_id": operation_id,
                    "status_author_id":
                        crate::fems::memory_proposal::FEMS_PROPOSE_STATUS_AUTHOR_ID,
                    "status_value": app_status,
                    "proposal_id": proposal_id,
                    "event_id": event_id,
                })
                .to_string();
                match (state, outcome, proposal_id, event_id) {
                    (Some("completed"), Some("event_persisted"), Some(_), Some(_)) => {
                        self.observed.memory_proposal_flow
                            .complete_applied(detail);
                    }
                    (Some("submitting"), _, _, _) => {}
                    (Some(state), _, _, _) => {
                        // A terminal non-success status is a causally owned FAILURE of this exact
                        // confirm click (proposal rejected, FR event missing, backend error). It
                        // publishes a typed terminal failure, never a silent success.
                        self.observed.memory_proposal_flow.complete_failed(
                            format!(
                                "mounted proposal confirm reached terminal state={state} outcome={}",
                                outcome.unwrap_or("unknown")
                            ),
                            detail,
                        );
                    }
                    _ => {}
                }
            }
        }
    }

    pub(super) fn proposal_snapshot_has(
        snapshot: &UiTreeSnapshot,
        author_id: &str,
    ) -> bool {
        snapshot
            .iter_nodes()
            .any(|node| node.author_id.as_deref() == Some(author_id))
    }

    pub(super) fn proposal_snapshot_value(
        snapshot: &UiTreeSnapshot,
        author_id: &str,
    ) -> Option<String> {
        snapshot
            .iter_nodes()
            .find(|node| node.author_id.as_deref() == Some(author_id))
            .and_then(|node| node.value.clone())
    }

    /// Project the MT-064 proposal-flow declarations, the authoritative shared-selection state node,
    /// and the durable completion observer into the fresh snapshot the ActionChannel acknowledges.
    pub(super) fn project_fems_proposal_flow(
        &mut self,
        snapshot: &mut UiTreeSnapshot,
    ) {
        let selection = self.live_selection_state();
        self.reconcile_proposal_flow();
        self.advance_proposal_flow(snapshot, &selection);
        // BOUNDED polling: a predicate that never appears fails with a TYPED rejection instead of
        // leaving the observer pending forever (which would block every later action from binding).
        if self
            .observed.memory_proposal_flow
            .window_elapsed(Instant::now())
        {
            let expectation = self.observed.memory_proposal_flow.expectation().cloned();
            self.observed.memory_proposal_flow.complete_failed(
                format!(
                    "MT-064 proposal-flow completion predicate did not appear within the bounded {}s observation window",
                    OBSERVATION_WINDOW.as_secs()
                ),
                serde_json::json!({
                    "schema_id": "hsk.wp_kernel_012.mt_064.observation_window_elapsed@1",
                    "expectation": format!("{expectation:?}"),
                    "observed_selection_state": selection.value(),
                    "observed_status_value": self.memory_proposal_status_value,
                })
                .to_string(),
            );
        }

        let declarations = snapshot
            .iter_nodes()
            .filter_map(|node| {
                let author_id = node.author_id.as_deref()?;
                // The class radios intentionally stay mounted after activation, so they declare the
                // stricter PERSISTENT form; every other proposal-flow control disappears with its
                // menu / palette / dialog and declares the transient form.
                let persistent_target = Self::proposal_class_for_author_id(author_id).is_some();
                let semantic = self.proposal_semantic(author_id)?;
                self.observed.memory_proposal_flow
                    .declaration(author_id, &semantic, persistent_target)
                    .map(|value| (author_id.to_owned(), value))
            })
            .collect::<Vec<_>>();
        for (author_id, value) in declarations {
            set_node_value(snapshot, &author_id, &value);
        }

        let selection_value = selection.value();
        push_status(
            snapshot,
            egui::Id::new(SHARED_SELECTION_STATE_AUTHOR_ID).value(),
            SHARED_SELECTION_STATE_AUTHOR_ID,
            "MT-064 shared selection state",
            Some(selection_value.clone()),
        );

        publish(snapshot, &MemoryProposalFlow::CHANNEL, self.observed.memory_proposal_flow.observer_value());

        // Record the priors LAST, so the next dispatch's expectation carries the state this exact
        // snapshot published rather than the post-click state it is meant to be compared against.
        self.observed.prior_selection = selection_value;
        self.observed.prior_proposal_operation_id = self.proposal_current_operation_id();
    }

    // ── WP-KERNEL-012 MT-065 V5 ─────────────────────────────────────────────────────────────────

    /// Sample the AUTHORITATIVE live MemoryPack read state from the mounted MT-063 panel. This is the
    /// same state machine the panel projects into `editor.fems.memorypack-status`, read from the app
    /// model rather than re-parsed out of the AccessKit projection.
    pub(super) fn memory_pack_state(&self) -> PackState {
        self.editor_mounts
            .secondary
            .relevant_memory
            .lock()
            .map(|panel| {
                let context_key = panel
                    .last_context()
                    .map(crate::fems::memory_client::MemoryContext::context_key)
                    .unwrap_or_else(|| "none".to_owned());
                let (state, items) = if panel.blocker().is_some() {
                    ("error".to_owned(), 0)
                } else if panel.in_flight() {
                    ("loading".to_owned(), 0)
                } else if let Some(pack) = panel.current() {
                    let items = pack.items.len();
                    (if items == 0 { "empty" } else { "ready" }.to_owned(), items)
                } else {
                    ("idle".to_owned(), 0)
                };
                PackState {
                    context_key,
                    completed: panel.completed_refreshes(),
                    generation: panel.refresh_generation(),
                    in_flight: panel.in_flight(),
                    state,
                    items,
                }
            })
            .unwrap_or_default()
    }

    /// The mounted FEMS Relevant Memory utility surface's pane type.
    pub(super) fn relevant_memory_pane_type() -> PaneType {
        crate::editor_pane_factories::placeholder_pane_type(
            crate::editor_pane_factories::RELEVANT_MEMORY_PANE_LABEL,
        )
    }

    /// Resolve a tab AccessKit author id back to its exact `(pane, index)` in the live tab model.
    /// The author id is matched through the production [`crate::tab_bar::tab_author_id_for`] contract
    /// (which owns the pane-a User Manual stable-id override) rather than parsed by hand.
    pub(super) fn swarm_resolve_tab_target(&self, author_id: &str) -> Option<(PaneId, usize)> {
        self.tab_bar_states.iter().find_map(|(pane_id, bar)| {
            bar.tabs.iter().enumerate().find_map(|(index, tab)| {
                (crate::tab_bar::tab_author_id_for(pane_id.as_ref(), index, &tab.pane_type)
                    == author_id)
                    .then(|| (pane_id.clone(), index))
            })
        })
    }

    /// The ONE shared intent helper both the declaration and the dispatch binding build their
    /// semantic from, so an inspected declaration and its bound completion can never drift into
    /// differently-shaped JSON (the acknowledgement compares them byte-for-byte). Volatile pre-state
    /// (refresh counters) lives in the observer's expectation, never in the semantic, because the
    /// declaration is published one snapshot BEFORE the dispatch frame.
    pub(super) fn swarm_semantic(&self, author_id: &str) -> Option<String> {
        match author_id {
            RELEVANT_MEMORY_MENU_TARGET => Some(
                serde_json::json!({
                    "action": "mt065.open-relevant-memory-pane",
                    "target": author_id,
                    "pane_label": crate::editor_pane_factories::RELEVANT_MEMORY_PANE_LABEL,
                    "expected_panel":
                        crate::fems::relevant_memory_panel::RELEVANT_MEMORY_PANEL_AUTHOR_ID,
                    "expected_status":
                        crate::fems::relevant_memory_panel::RELEVANT_MEMORY_STATUS_AUTHOR_ID,
                })
                .to_string(),
            ),
            crate::fems::relevant_memory_panel::RELEVANT_MEMORY_REFRESH_AUTHOR_ID => Some(
                serde_json::json!({
                    "action": "mt065.refresh-memory-pack",
                    "target": author_id,
                    "context_key": self.memory_pack_state().context_key,
                    "expected_status":
                        crate::fems::relevant_memory_panel::RELEVANT_MEMORY_STATUS_AUTHOR_ID,
                })
                .to_string(),
            ),
            crate::fems::memory_proposal::FEMS_PROPOSE_CANCEL_AUTHOR_ID => {
                let operation = self.memory_proposal_operation.as_ref()?;
                Some(
                    serde_json::json!({
                        "action": "mt065.cancel-memory-proposal",
                        "target": author_id,
                        "operation_id": operation.operation_id,
                        "workspace_id": operation.workspace_id,
                        "expected_dialog_absent":
                            crate::fems::memory_proposal::FEMS_PROPOSE_DIALOG_AUTHOR_ID,
                        "expected_status":
                            crate::fems::memory_proposal::FEMS_PROPOSE_STATUS_AUTHOR_ID,
                        "expected_state": "cancelled",
                        "expected_outcome": "cancelled_before_submit",
                    })
                    .to_string(),
                )
            }
            _ => None,
        }
    }

    /// `true` only for a declaration THIS observer authored for THIS target. Neighbouring observers
    /// (MT-033's menu/palette declarations, MT-064's proposal-flow declarations) can address adjacent
    /// nodes, so a receipt is never bound to another mechanism's semantic.
    pub(super) fn swarm_declaration_is_own(declared_semantic: &str, author_id: &str) -> bool {
        serde_json::from_str::<serde_json::Value>(declared_semantic)
            .ok()
            .is_some_and(|value| {
                value["target"].as_str() == Some(author_id)
                    && matches!(
                        value["action"].as_str(),
                        Some(
                            "mt065.open-relevant-memory-pane"
                                | "mt065.refresh-memory-pack"
                                | "mt065.cancel-memory-proposal"
                        )
                    )
            })
    }

    /// Bind an Argus-dispatched swarm-flow control BEFORE the same captured snapshot is acknowledged.
    /// Without this the first post-dispatch snapshot would still show the observer at its pre-click
    /// generation and the `ActionChannel` would terminalize the receipt `Indeterminate`.
    pub(super) fn reconcile_fems_swarm_flow(&mut self) {
        if self.observed.memory_swarm_flow.is_pending() {
            return;
        }
        let activation = self.dispatched_activation();
        let Some((author_id, _payload, declared_semantic)) = activation else {
            return;
        };
        let Some(declared_semantic) = declared_semantic
            .filter(|semantic| Self::swarm_declaration_is_own(semantic, &author_id))
        else {
            return;
        };
        let Ok(declared) = serde_json::from_str::<serde_json::Value>(&declared_semantic) else {
            return;
        };
        let prior = self.observed.prior_memory_pack.clone();
        let expectation = match declared["action"].as_str() {
            Some("mt065.open-relevant-memory-pane") => {
                SwarmStep::OpenRelevantMemoryPane
            }
            Some("mt065.refresh-memory-pack") => {
                let Some(context_key) = declared["context_key"].as_str() else {
                    return;
                };
                SwarmStep::RefreshMemoryPack {
                    context_key: context_key.to_owned(),
                    prior_completed: prior.completed,
                    prior_generation: prior.generation,
                }
            }
            Some("mt065.cancel-memory-proposal") => {
                let Some(operation_id) = declared["operation_id"].as_str() else {
                    return;
                };
                SwarmStep::CancelProposalDialog {
                    operation_id: operation_id.to_owned(),
                }
            }
            _ => return,
        };
        let current_semantic = self.swarm_semantic(&author_id);
        self.observed.memory_swarm_flow.begin(Instant::now(), author_id,
            declared_semantic.clone(),
            expectation,
        );
        if current_semantic.as_deref() != Some(declared_semantic.as_str()) {
            // The exact declared context no longer exists at dispatch time. That is a causally owned
            // failure of THIS action, not an unknown outcome, so it publishes a typed terminal
            // failure instead of decaying into a silent Indeterminate.
            self.observed.memory_swarm_flow.complete_failed(
                "stale MT-065 swarm-flow context changed between inspect and dispatch".to_owned(),
                serde_json::json!({
                    "schema_id": "hsk.wp_kernel_012.mt_065.stale_context@1",
                    "declared_semantic": declared_semantic,
                    "current_semantic": current_semantic,
                })
                .to_string(),
            );
        }
    }

    /// Terminalize the bound swarm-flow action from its OWN authoritative post-state.
    pub(super) fn advance_fems_swarm_flow(
        &mut self,
        snapshot: &UiTreeSnapshot,
    ) {
        if !self.observed.memory_swarm_flow.is_pending() {
            return;
        }
        let Some(expectation) = self.observed.memory_swarm_flow.expectation().cloned() else {
            return;
        };
        match expectation {
            SwarmStep::OpenRelevantMemoryPane => {
                let panel_author_id =
                    crate::fems::relevant_memory_panel::RELEVANT_MEMORY_PANEL_AUTHOR_ID;
                let status_author_id =
                    crate::fems::relevant_memory_panel::RELEVANT_MEMORY_STATUS_AUTHOR_ID;
                let mounted = Self::proposal_snapshot_has(snapshot, panel_author_id)
                    && Self::proposal_snapshot_has(snapshot, status_author_id);
                let relevant_memory_type = Self::relevant_memory_pane_type();
                let active_pane_id = self.active_pane.clone();
                let active_tab_is_pane = active_pane_id.as_ref().is_some_and(|pane_id| {
                    self.tab_bar_states
                        .get(pane_id)
                        .and_then(|bar| bar.active())
                        .is_some_and(|tab| tab.pane_type == relevant_memory_type)
                });
                if mounted && active_tab_is_pane {
                    self.observed.memory_swarm_flow.complete_applied(
                        serde_json::json!({
                            "schema_id":
                                "hsk.wp_kernel_012.mt_065.open_relevant_memory_terminal_detail@1",
                            "target_author_id": RELEVANT_MEMORY_MENU_TARGET,
                            "active_pane_id": active_pane_id.as_ref().map(ToString::to_string),
                            "pane_label": crate::editor_pane_factories::RELEVANT_MEMORY_PANE_LABEL,
                            "panel_author_id": panel_author_id,
                            "status_author_id": status_author_id,
                            "status_value": Self::proposal_snapshot_value(snapshot, status_author_id),
                        })
                        .to_string(),
                    );
                }
            }
            SwarmStep::RefreshMemoryPack {
                context_key,
                prior_completed,
                prior_generation,
            } => {
                let status_author_id =
                    crate::fems::relevant_memory_panel::RELEVANT_MEMORY_STATUS_AUTHOR_ID;
                let live = self.memory_pack_state();
                // The MOUNTED status node must carry the SAME terminal counters in this exact fresh
                // tree; an app-side field alone is not an observable post-state.
                let mounted_status = Self::proposal_snapshot_value(snapshot, status_author_id);
                let mounted_agrees = mounted_status.as_deref().is_some_and(|value| {
                    structured_field(value, "completed")
                        .and_then(|completed| completed.parse::<u64>().ok())
                        == Some(live.completed)
                        && structured_field(value, "generation")
                            .and_then(|generation| generation.parse::<u64>().ok())
                            == Some(live.generation)
                        && structured_field(value, "state") == Some(live.state.as_str())
                });
                let newer = live.completed > prior_completed && live.generation > prior_generation;
                if newer && live.is_terminal() && live.context_key == context_key && mounted_agrees
                {
                    self.observed.memory_swarm_flow.complete_applied(
                        serde_json::json!({
                            "schema_id":
                                "hsk.wp_kernel_012.mt_065.memorypack_refresh_terminal_detail@1",
                            "target_author_id":
                                crate::fems::relevant_memory_panel::RELEVANT_MEMORY_REFRESH_AUTHOR_ID,
                            "status_author_id": status_author_id,
                            "context_key": context_key,
                            "prior_completed": prior_completed,
                            "prior_generation": prior_generation,
                            "completed": live.completed,
                            "generation": live.generation,
                            "state": live.state,
                            "items": live.items,
                            "status_value": mounted_status,
                        })
                        .to_string(),
                    );
                }
            }
            SwarmStep::CancelProposalDialog { operation_id } => {
                let dialog_author_id = crate::fems::memory_proposal::FEMS_PROPOSE_DIALOG_AUTHOR_ID;
                let status_author_id = crate::fems::memory_proposal::FEMS_PROPOSE_STATUS_AUTHOR_ID;
                let Some(app_status) = self.memory_proposal_status_value.clone() else {
                    return;
                };
                if structured_field(&app_status, "operation_id")
                    != Some(operation_id.as_str())
                {
                    return;
                }
                let mounted_status = Self::proposal_snapshot_value(snapshot, status_author_id);
                if mounted_status.as_deref() != Some(app_status.as_str()) {
                    return;
                }
                let dialog_closed = self.pending_memory_proposal.is_none()
                    && !Self::proposal_snapshot_has(snapshot, dialog_author_id);
                let state = structured_field(&app_status, "state");
                let outcome = structured_field(&app_status, "outcome");
                let detail = serde_json::json!({
                    "schema_id": "hsk.wp_kernel_012.mt_065.cancel_terminal_detail@1",
                    "target_author_id": crate::fems::memory_proposal::FEMS_PROPOSE_CANCEL_AUTHOR_ID,
                    "operation_id": operation_id,
                    "dialog_author_id": dialog_author_id,
                    "dialog_absent": !Self::proposal_snapshot_has(snapshot, dialog_author_id),
                    "pending_dialog_cleared": self.pending_memory_proposal.is_none(),
                    "status_author_id": status_author_id,
                    "status_value": app_status,
                })
                .to_string();
                match (state, outcome) {
                    (Some("cancelled"), Some("cancelled_before_submit")) if dialog_closed => {
                        self.observed.memory_swarm_flow
                            .complete_applied(detail);
                    }
                    (Some("cancelled"), Some("cancelled_before_submit")) => {}
                    (Some(state), _) => {
                        // A different terminal status for THIS operation is a causally owned FAILURE
                        // of this exact cancel click, never a silent success.
                        self.observed.memory_swarm_flow.complete_failed(
                            format!(
                                "mounted proposal cancel reached terminal state={state} outcome={}",
                                outcome.unwrap_or("unknown")
                            ),
                            detail,
                        );
                    }
                    _ => {}
                }
            }
        }
    }

    /// Advance the SAME-TARGET activation token for a durable pane tab. Tab activation is applied
    /// synchronously by `split_layout`, so the exact post-state is already authoritative on the first
    /// post-dispatch snapshot. An activation that did NOT happen simply leaves the generation
    /// unchanged and the receipt stays `Indeterminate` — it is never turned into a typed rejection.
    pub(super) fn reconcile_tab_activation(&mut self) {
        let dispatched = self.dispatched_target();
        let already_bound = dispatched.as_deref().is_some_and(|target| {
            self.observed.memory_swarm_flow.bound_tab
                .as_deref()
                == Some(target)
        });
        if already_bound {
            // The SAME dispatch is still in flight; one click advances the generation exactly once.
            return;
        }
        self.observed.memory_swarm_flow.bound_tab = None;
        let Some(target) = dispatched else {
            return;
        };
        if !crate::tab_bar::is_tab_author_id(&target) {
            return;
        }
        let Some((pane_id, index)) = self.swarm_resolve_tab_target(&target) else {
            return;
        };
        let activated = self
            .tab_bar_states
            .get(&pane_id)
            .is_some_and(|bar| bar.active_index == index)
            && self.active_pane.as_ref() == Some(&pane_id);
        if activated {
            self.observed.memory_swarm_flow
                .complete_tab_activation(&target);
            self.observed.memory_swarm_flow.bound_tab = Some(target);
        }
    }

    /// Project the MT-065 swarm-flow declarations, the per-tab activation tokens, and the durable
    /// completion observer into the fresh snapshot the `ActionChannel` acknowledges.
    pub(super) fn project_fems_swarm_flow(
        &mut self,
        snapshot: &mut UiTreeSnapshot,
    ) {
        self.reconcile_fems_swarm_flow();
        self.advance_fems_swarm_flow(snapshot);
        // BOUNDED polling: a predicate that never appears fails with a TYPED rejection instead of
        // leaving the observer pending forever (which would block every later action from binding).
        if self
            .observed.memory_swarm_flow
            .window_elapsed(Instant::now())
        {
            let expectation = self.observed.memory_swarm_flow.expectation().cloned();
            let live = self.memory_pack_state();
            self.observed.memory_swarm_flow.complete_failed(
                format!(
                    "MT-065 swarm-flow completion predicate did not appear within the bounded {}s observation window",
                    OBSERVATION_WINDOW.as_secs()
                ),
                serde_json::json!({
                    "schema_id": "hsk.wp_kernel_012.mt_065.observation_window_elapsed@1",
                    "expectation": format!("{expectation:?}"),
                    "observed_memory_pack_state": format!("{live:?}"),
                    "observed_proposal_status_value": self.memory_proposal_status_value,
                })
                .to_string(),
            );
        }
        self.reconcile_tab_activation();

        let declarations = snapshot
            .iter_nodes()
            .filter_map(|node| {
                let author_id = node.author_id.as_deref()?;
                // The Refresh control intentionally stays mounted (and briefly disabled) across its
                // async read, so it declares the stricter PERSISTENT form; the menu leaf and the
                // dialog Cancel button disappear with their surface and declare the transient form.
                let persistent_target = author_id
                    == crate::fems::relevant_memory_panel::RELEVANT_MEMORY_REFRESH_AUTHOR_ID;
                let semantic = self.swarm_semantic(author_id)?;
                self.observed.memory_swarm_flow
                    .declaration(author_id, &semantic, persistent_target)
                    .map(|value| (author_id.to_owned(), value))
            })
            .collect::<Vec<_>>();
        for (author_id, value) in declarations {
            set_node_value(snapshot, &author_id, &value);
        }

        let tab_tokens = snapshot
            .iter_nodes()
            .filter_map(|node| {
                let author_id = node.author_id.as_deref()?;
                if !crate::tab_bar::is_tab_author_id(author_id) {
                    return None;
                }
                self.observed.memory_swarm_flow
                    .tab_token(author_id)
                    .map(|value| (author_id.to_owned(), value))
            })
            .collect::<Vec<_>>();
        for (author_id, value) in tab_tokens {
            set_node_value(snapshot, &author_id, &value);
        }

        publish(snapshot, &MemorySwarmFlow::CHANNEL, self.observed.memory_swarm_flow.observer_value());

        // Record the prior LAST, so the next dispatch's expectation carries the read state THIS exact
        // snapshot published rather than the post-click state it is meant to be compared against.
        self.observed.prior_memory_pack = self.memory_pack_state();
    }

    pub(super) fn undo_live_context(&self) -> Option<egui::Context> {
        self.frame_ctx.clone()
    }

    pub(super) fn undo_baseline(&self, ctx: &egui::Context) -> UndoBaseline {
        let pane_id = self.undo_target_pane(ctx);
        let bus = crate::interop::InteractionBus::get_or_init(ctx);
        crate::interop::InteractionBus::with_try_lock(&bus, |bus| UndoBaseline {
            transition_generation: bus
                .last_undo_transition()
                .map(|transition| transition.generation)
                .unwrap_or_default(),
            pane_id: pane_id.clone(),
            local_count: pane_id
                .as_ref()
                .map(|pane| bus.undo_scope().local_undo_count(pane))
                .unwrap_or_default(),
            cross_count: bus.undo_scope().cross_pane_undo_count(),
            pending: bus.pending_cross_pane_observation(),
        })
        .unwrap_or(UndoBaseline {
            transition_generation: 0,
            pane_id,
            local_count: 0,
            cross_count: 0,
            pending: None,
        })
    }

    pub(super) fn undo_semantic(&self, author_id: &str, ctx: &egui::Context) -> Option<String> {
        let command_id = match author_id {
            "menu.edit.undo" => crate::command_registry::CMD_EDITOR_EDIT_UNDO,
            "menu.edit.undo-cross-pane" => crate::command_registry::CMD_EDITOR_EDIT_UNDO_CROSS_PANE,
            _ => return None,
        };
        let baseline = self.undo_baseline(ctx);
        Some(
            serde_json::json!({
                "action": if author_id == "menu.edit.undo" { "focused-local-undo" } else { "cross-pane-undo" },
                "target": author_id,
                "command_id": command_id,
                "transition_generation_before": baseline.transition_generation,
                "focused_pane_id": baseline.pane_id.as_ref().map(ToString::to_string),
                "focused_local_count_before": baseline.local_count,
                "cross_count_before": baseline.cross_count,
                "pending_action_id_before": baseline.pending.as_ref().map(|pending| pending.action_id.as_str()),
            })
            .to_string(),
        )
    }

    pub(super) fn dispatched_semantic(&self, author_id: &str) -> Option<String> {
        self.dispatched_activation()
            .and_then(|(target, _payload, semantic)| (target == author_id).then_some(semantic))
            .flatten()
    }

    pub(super) fn undo_transition_detail(
        transition: &crate::interop::interaction_bus::UndoTransitionObservation,
    ) -> String {
        let pending_action_id = transition
            .pending_after
            .as_ref()
            .or(transition.pending_before.as_ref())
            .map(|pending| pending.action_id.as_str());
        serde_json::json!({
            "transition_generation": transition.generation,
            "operation": Self::undo_operation_name(transition.operation),
            "ok": transition.result.ok,
            "error": transition.result.error,
            "focused_pane_id": transition.pane_id.as_ref().map(ToString::to_string),
            "action_id": transition.action_id,
            "direction": transition.direction.map(|direction| format!("{:?}", direction)),
            "description": transition.description,
            "local_before": transition.local_before,
            "local_after": transition.local_after,
            "cross_before": transition.cross_before,
            "cross_after": transition.cross_after,
            "pending": transition.pending_after.is_some(),
            "pending_action_id": pending_action_id,
            "pending_before_action_id": transition.pending_before.as_ref().map(|pending| pending.action_id.as_str()),
            "pending_after_action_id": transition.pending_after.as_ref().map(|pending| pending.action_id.as_str()),
        })
        .to_string()
    }

    pub(super) fn undo_operation_name(
        operation: crate::interop::interaction_bus::UndoTransitionOperation,
    ) -> &'static str {
        match operation {
            crate::interop::interaction_bus::UndoTransitionOperation::LocalUndo => "local_undo",
            crate::interop::interaction_bus::UndoTransitionOperation::CrossPaneUndo => {
                "cross_pane_undo"
            }
            crate::interop::interaction_bus::UndoTransitionOperation::CompensationSettled => {
                "compensation_settled"
            }
            crate::interop::interaction_bus::UndoTransitionOperation::CompensationCancelled => {
                "compensation_cancelled"
            }
        }
    }

    pub(super) fn reconcile_unified_undo(&mut self, ctx: &egui::Context) {
        if !self.observed.unified_undo.is_pending()
        {
            return;
        }
        let Some(target) = self
            .observed.unified_undo.target()
            .map(ToOwned::to_owned)
        else {
            return;
        };
        let Some(baseline) = self.observed.unified_undo.baseline().clone() else {
            return;
        };
        let bus = crate::interop::InteractionBus::get_or_init(ctx);
        let transition = crate::interop::InteractionBus::with_try_lock(&bus, |bus| {
            bus.undo_transitions_after(baseline.transition_generation)
                .find(|transition| match target.as_str() {
                    "menu.edit.undo" => {
                        matches!(
                            transition.operation,
                            crate::interop::interaction_bus::UndoTransitionOperation::LocalUndo
                        ) && transition.pane_id == baseline.pane_id
                    }
                    "menu.edit.undo-cross-pane" => matches!(
                        transition.operation,
                        crate::interop::interaction_bus::UndoTransitionOperation::CrossPaneUndo
                    ),
                    _ => false,
                })
                .cloned()
        })
        .flatten();
        let Some(transition) = transition else {
            return;
        };

        let detail = Self::undo_transition_detail(&transition);
        if transition.result.ok {
            self.observed.unified_undo.complete_applied(detail);
        } else {
            self.observed.unified_undo.complete_failed(
                transition
                    .result
                    .error
                    .clone()
                    .unwrap_or_else(|| "undo transition failed".to_owned()),
                detail,
            );
        }
    }

    pub(super) fn undo_state_value(&self, ctx: &egui::Context) -> String {
        let baseline = self.undo_baseline(ctx);
        let bus = crate::interop::InteractionBus::get_or_init(ctx);
        let transition = crate::interop::InteractionBus::with_try_lock(&bus, |bus| {
            bus.last_undo_transition().cloned()
        })
        .flatten();
        let pending_action_id = baseline
            .pending
            .as_ref()
            .map(|pending| pending.action_id.as_str());
        serde_json::json!({
            "focused_pane_id": baseline.pane_id.as_ref().map(ToString::to_string),
            "focused_local_count": baseline.local_count,
            "cross_undo_count": baseline.cross_count,
            "pending": baseline.pending.is_some(),
            "pending_action_id": pending_action_id,
            "pending_detail": baseline.pending.as_ref().map(|pending| serde_json::json!({
                "action_id": pending.action_id,
                "direction": format!("{:?}", pending.direction),
                "description": pending.description,
            })),
            "last_operation": transition.as_ref().map(|transition| Self::undo_operation_name(transition.operation)),
            "last_action_id": transition.as_ref().and_then(|transition| transition.action_id.as_deref()),
            "transition": transition.as_ref().map(|transition| serde_json::json!({
                "generation": transition.generation,
                "operation": Self::undo_operation_name(transition.operation),
                "ok": transition.result.ok,
                "error": transition.result.error,
                "action_id": transition.action_id,
                "pane_id": transition.pane_id.as_ref().map(ToString::to_string),
                "local_before": transition.local_before,
                "local_after": transition.local_after,
                "cross_before": transition.cross_before,
                "cross_after": transition.cross_after,
            })),
        })
        .to_string()
    }

    pub(super) fn project_unified_undo(
        &mut self,
        snapshot: &mut UiTreeSnapshot,
    ) {
        let Some(ctx) = self.undo_live_context() else {
            return;
        };
        self.reconcile_unified_undo(&ctx);

        if let Some(value) = self.observed.unified_undo.menu_token() {
            set_node_value(snapshot, "menu-edit", &value);
        }

        let declarations = snapshot
            .iter_nodes()
            .filter_map(|node| {
                let author_id = node.author_id.as_deref()?;
                let semantic = self.undo_semantic(author_id, &ctx)?;
                self.observed.unified_undo
                    .declaration(&semantic)
                    .map(|value| (author_id.to_owned(), value))
            })
            .collect::<Vec<_>>();
        for (author_id, value) in declarations {
            set_node_value(snapshot, &author_id, &value);
        }

        let state_value = self.undo_state_value(&ctx);
        set_node_value(snapshot, UNDO_STATE_AUTHOR_ID, &state_value);
        let pane_ids = self
            .pane_registry
            .lock()
            .map(|registry| registry.pane_ids())
            .unwrap_or_default();
        let live_bus = crate::interop::InteractionBus::get_or_init(&ctx);
        let live_counts = crate::interop::InteractionBus::with_try_lock(&live_bus, |bus| {
            pane_ids
                .into_iter()
                .map(|pane_id| {
                    let count = bus.local_undo_count(&pane_id);
                    (pane_id, count)
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
        for (pane_id, count) in live_counts {
            let undo_count_author_id = crate::interop::undo_count_author_id(&pane_id);
            set_node_value(snapshot,
                &undo_count_author_id,
                &format!("Undo ({count})"),
            );
        }

        publish(snapshot, &UnifiedUndo::<UndoBaseline>::CHANNEL, self.observed.unified_undo.observer_value());
    }

    // ── WP-KERNEL-012 MT-079 V5: host-mount lifecycle action completion ─────────────────────────────

    /// The exact `PaneType` a VIEW > Open Editor Surfaces leaf opens, for the leaves whose route is a
    /// plain `open_content_on_active_pane(pane_type, None)`. `menu.view.open-wiki-projection` is
    /// deliberately absent: with no bound projection it opens the Quick Switcher rather than a pane,
    /// so a pane-delta expectation would be a lie about what that leaf does.
    pub(super) fn view_surface_pane_type(author_id: &str) -> Option<PaneType> {
        if let Some(pane_type) = crate::settings_dialog::feature_from_open_author_id(author_id) {
            return Some(pane_type);
        }
        let pane_type = match author_id {
            "menu.view.open-code-editor" => PaneType::CodeSymbol,
            "menu.view.open-rich-note" => PaneType::LoomWikiPage,
            "menu.view.open-runtime-chat" => PaneType::RuntimeChat,
            "menu.view.open-canvas" => PaneType::AtelierEditor,
            "menu.view.open-loom-search" => PaneType::LoomSearchV2,
            "menu.view.open-find-in-files" => PaneType::FindInFiles,
            "menu.view.open-daily-journal" => PaneType::LoomDailyJournal,
            "menu.view.open-knowledge-graph" => {
                crate::editor_pane_factories::placeholder_pane_type(
                    crate::editor_pane_factories::GRAPH_VIEW_PANE_LABEL,
                )
            }
            "menu.view.open-folders" => crate::editor_pane_factories::placeholder_pane_type(
                crate::editor_pane_factories::FOLDER_TREE_PANE_LABEL,
            ),
            "menu.view.open-tags" => crate::editor_pane_factories::placeholder_pane_type(
                crate::editor_pane_factories::TAGS_PANE_LABEL,
            ),
            "menu.view.open-block-collections" => {
                crate::editor_pane_factories::placeholder_pane_type(
                    crate::editor_pane_factories::BLOCK_COLLECTIONS_PANE_LABEL,
                )
            }
            "menu.view.open-diff-editor" => crate::editor_pane_factories::placeholder_pane_type(
                crate::editor_pane_factories::DIFF_MERGE_PANE_LABEL,
            ),
            _ => return None,
        };
        Some(pane_type)
    }

    /// The ONE shared intent helper both the declaration and the dispatch binding build their
    /// semantic from, so an inspected declaration and its bound completion can never drift into
    /// differently-shaped JSON (the acknowledgement compares them byte-for-byte). Deliberately
    /// IDENTITY-ONLY: volatile pre-state (tab counts) lives in the observer's expectation, never in
    /// the semantic, because the declaration is published one snapshot before the dispatch frame.
    pub(super) fn open_surface_semantic(author_id: &str) -> Option<String> {
        let pane_type = Self::view_surface_pane_type(author_id)?;
        Some(
            serde_json::json!({
                "action": "mt079.open-editor-surface",
                "target": author_id,
                "pane_type": pane_type.label(),
            })
            .to_string(),
        )
    }

    /// The shared intent helper for a tab close button (`tab-close-{pane_id}-{index}`).
    pub(super) fn close_tab_semantic(author_id: &str, pane_id: &str, index: usize) -> String {
        serde_json::json!({
            "action": "mt079.close-mounted-tab",
            "target": author_id,
            "pane_id": pane_id,
            "tab_index": index,
        })
        .to_string()
    }

    /// The shared intent helper for a pane-header / tab "Pop Out" entry. The detached pane identity is
    /// deliberately NOT part of the semantic: the context-menu owner is not addressable from the
    /// snapshot projection, so including it would let the declaration and the dispatch binding drift.
    /// The exact pane id is carried by the expectation and republished in the terminal detail.
    pub(super) fn pop_out_semantic(author_id: &str) -> String {
        serde_json::json!({
            "action": "mt079.pop-out-mounted-pane",
            "target": author_id,
        })
        .to_string()
    }

    /// Parse a tab close button's stable `tab-close-{pane_id}-{index}` author id. Pane ids themselves
    /// contain `-`, so the INDEX is split off the tail.
    pub(super) fn parse_tab_close_author_id(author_id: &str) -> Option<(String, usize)> {
        let rest = author_id.strip_prefix("tab-close-")?;
        let (pane_id, index) = rest.rsplit_once('-')?;
        if pane_id.is_empty() {
            return None;
        }
        Some((pane_id.to_owned(), index.parse().ok()?))
    }

    /// Sample the AUTHORITATIVE live tab/pane facts the host-mount observer reconciles against.
    pub(super) fn host_mount_observation(&self) -> host_mount::Observation {
        let mut pane_tabs: Vec<(String, usize)> = self
            .tab_bar_states
            .iter()
            .map(|(pane_id, bar)| (pane_id.as_ref().to_owned(), bar.tabs.len()))
            .collect();
        pane_tabs.sort();
        let total_tabs = pane_tabs.iter().map(|(_, count)| *count).sum();
        let active_tab = self
            .active_pane
            .as_ref()
            .and_then(|pane_id| self.tab_bar_states.get(pane_id))
            .and_then(|bar| bar.active());
        let mut observation = host_mount::Observation {
            pane_tabs,
            total_tabs,
            active_pane_id: self.active_pane.as_ref().map(ToString::to_string),
            active_tab_pane_type_label: active_tab.map(|tab| tab.pane_type.label()),
            active_tab_content_id: active_tab.and_then(|tab| tab.content_id.clone()),
            ..host_mount::Observation::default()
        };
        match self.observed.host_mount.expectation() {
            Some(host_mount::Expectation::OpenSurface {
                target_pane_id,
                pane_type_label,
                ..
            }) => {
                let instances = self
                    .tab_bar_states
                    .get(&PaneId::from(target_pane_id.as_str()))
                    .map(|bar| {
                        bar.tabs
                            .iter()
                            .filter(|tab| {
                                &tab.pane_type.label() == pane_type_label
                                    && tab.content_id.is_none()
                            })
                            .count()
                    })
                    .unwrap_or_default();
                observation.target_pane_type_instances = instances;
            }
            Some(host_mount::Expectation::CloseTab {
                pane_id,
                closed_pane_type_label,
                closed_content_id,
                ..
            }) => {
                observation.closed_identity_absent = self
                    .tab_bar_states
                    .get(&PaneId::from(pane_id.as_str()))
                    .map(|bar| {
                        !bar.tabs.iter().any(|tab| {
                            &tab.pane_type.label() == closed_pane_type_label
                                && &tab.content_id == closed_content_id
                        })
                    })
                    .unwrap_or(true);
            }
            Some(host_mount::Expectation::PopOut { pane_id }) => {
                let pane_id = PaneId::from(pane_id.as_str());
                observation.popped_out = self.popout_manager.is_popped_out(&pane_id);
                observation.pane_record_present = self
                    .pane_registry
                    .lock()
                    .map(|registry| registry.get(&pane_id).is_some())
                    .unwrap_or(false);
            }
            None => {}
        }
        observation
    }

    /// Bind the canonical Argus click that is dispatching THIS frame to a VIEW open-surface action.
    /// Captures the pre-dispatch tab facts so the reconciler can prove an exact reuse-or-create
    /// outcome (and reject a duplicate) rather than accepting "a matching pane exists now".
    pub(super) fn begin_open_surface(&mut self, author_id: &str) -> bool {
        let Some(pane_type) = Self::view_surface_pane_type(author_id) else {
            return false;
        };
        let Some(semantic) = Self::open_surface_semantic(author_id) else {
            return false;
        };
        let Some(target_pane) = self.module_target_pane() else {
            return false;
        };
        let pane_type_label = pane_type.label();
        let prior_pane_tabs = self
            .tab_bar_states
            .get(&target_pane)
            .map(|bar| bar.tabs.len())
            .unwrap_or_default();
        let expect_reuse = self
            .tab_bar_states
            .get(&target_pane)
            .map(|bar| {
                bar.tabs
                    .iter()
                    .any(|tab| tab.pane_type.label() == pane_type_label && tab.content_id.is_none())
            })
            .unwrap_or(false);
        let prior_total_tabs = self.tab_bar_states.values().map(|bar| bar.tabs.len()).sum();
        self.observed.host_mount.begin(Instant::now(), author_id.to_owned(),
            semantic,
            host_mount::Expectation::OpenSurface {
                target_pane_id: target_pane.as_ref().to_owned(),
                pane_type_label,
                prior_pane_tabs,
                prior_total_tabs,
                expect_reuse,
            },
        )
    }

    /// Bind a canonical Argus tab-close click to its exact closed tab identity + sibling baseline.
    pub(super) fn begin_close_tab(&mut self, author_id: &str, pane_id: &PaneId, index: usize) -> bool {
        let Some(bar) = self.tab_bar_states.get(pane_id) else {
            return false;
        };
        let Some(tab) = bar.tabs.get(index) else {
            return false;
        };
        let closed_pane_type_label = tab.pane_type.label();
        let closed_content_id = tab.content_id.clone();
        let prior_pane_tabs = bar.tabs.len();
        let prior_total_tabs = self.tab_bar_states.values().map(|bar| bar.tabs.len()).sum();
        let mut prior_sibling_tabs: Vec<(String, usize)> = self
            .tab_bar_states
            .iter()
            .filter(|(sibling, _)| *sibling != pane_id)
            .map(|(sibling, bar)| (sibling.as_ref().to_owned(), bar.tabs.len()))
            .collect();
        prior_sibling_tabs.sort();
        let semantic = Self::close_tab_semantic(author_id, pane_id.as_ref(), index);
        self.observed.host_mount.begin(Instant::now(), author_id.to_owned(),
            semantic,
            host_mount::Expectation::CloseTab {
                pane_id: pane_id.as_ref().to_owned(),
                closed_pane_type_label,
                closed_content_id,
                prior_pane_tabs,
                prior_total_tabs,
                prior_sibling_tabs,
            },
        )
    }

    /// Bind a canonical Argus "Pop Out" click to its exact detached pane identity.
    pub(super) fn begin_pop_out(&mut self, author_id: &str, pane_id: &PaneId) -> bool {
        let semantic = Self::pop_out_semantic(author_id);
        self.observed.host_mount.begin(Instant::now(), author_id.to_owned(),
            semantic,
            host_mount::Expectation::PopOut {
                pane_id: pane_id.as_ref().to_owned(),
            },
        )
    }

    /// Project the MT-079 host-mount declarations onto every steerable host-mount target present in
    /// the fresh snapshot, reconcile the in-flight action against authoritative live tab/pane state,
    /// and publish the durable observer the ActionChannel acknowledges.
    pub(super) fn project_host_mount(
        &mut self,
        snapshot: &mut UiTreeSnapshot,
    ) {
        let observation = self.host_mount_observation();
        self.observed.host_mount.update(Instant::now(), &observation);

        let mut declarations: Vec<(String, String)> = Vec::new();
        for node in snapshot.iter_nodes() {
            let Some(author_id) = node.author_id.as_deref() else {
                continue;
            };
            let semantic = if let Some(semantic) = Self::open_surface_semantic(author_id) {
                semantic
            } else if let Some((pane_id, index)) = Self::parse_tab_close_author_id(author_id)
            {
                Self::close_tab_semantic(author_id, &pane_id, index)
            } else if matches!(
                author_id,
                host_mount::PANE_POP_OUT_TARGET | host_mount::TAB_POP_OUT_TARGET
            ) {
                Self::pop_out_semantic(author_id)
            } else {
                continue;
            };
            if let Some(value) = self.observed.host_mount.declaration(&semantic) {
                declarations.push((author_id.to_owned(), value));
            }
        }
        for (author_id, value) in declarations {
            set_node_value(snapshot, &author_id, &value);
        }

        publish(snapshot, &HostMount::CHANNEL, self.observed.host_mount.observer_value());
    }

    pub(super) fn project_flight_recorder_open(
        &mut self,
        snapshot: &mut UiTreeSnapshot,
    ) {
        let pane_mounted = snapshot.iter_nodes().any(|node| {
            node.author_id.as_deref()
                == Some(crate::flight_recorder_pane::FLIGHT_RECORDER_PANE_AUTHOR_ID)
        });
        let targeted_active_pane = self
            .observed.flight_recorder_open.expected_pane_id()
            .as_deref()
            .zip(self.active_pane.as_ref())
            .is_some_and(|(expected, active)| {
                expected == active.as_ref()
                    && self
                        .tab_bar_states
                        .get(active)
                        .and_then(|bar| bar.active())
                        .is_some_and(|tab| tab.pane_type == PaneType::FlightRecorder)
            });
        self.observed.flight_recorder_open
            .update(pane_mounted && targeted_active_pane);

        for target in ["menu.operator.flight-recorder", "menu.run.flight-recorder"] {
            if let Some(value) = self
                .observed.flight_recorder_open
                .declaration(target)
            {
                set_node_value(snapshot, target, &value);
            }
        }

        publish(snapshot, &FlightRecorderOpen::CHANNEL, self.observed.flight_recorder_open.observer_value());
    }

    pub(super) fn project_quick_switcher_open(
        &mut self,
        snapshot: &mut UiTreeSnapshot,
    ) {
        let mounted = self.quick_switcher_open
            && snapshot.find_by_author_id(quick_switcher::DIALOG_AUTHOR_ID).is_some()
            && snapshot.find_by_author_id(quick_switcher::SEARCH_AUTHOR_ID).is_some();
        self.observed.switcher_open.update(mounted, self.quick_switcher_open_count);

        for target in [
            "menu.edit.quick-switcher",
            "menu.view.open-quick-switcher",
            "menu.go.quick-switcher",
        ] {
            if let Some(value) = self
                .observed.switcher_open
                .declaration(target)
            {
                set_node_value(snapshot, target, &value);
            }
        }

        publish(snapshot, &quick_switcher::Open::CHANNEL, self.observed.switcher_open.observer_value());
    }

    pub(super) fn project_quick_switcher_search(
        &mut self,
        snapshot: &mut UiTreeSnapshot,
    ) {
        if !self.observed.switcher_search.is_pending() {
            if let Some((target, payload, semantic)) = self.dispatched_activation() {
                if target == quick_switcher::SEARCH_ACTION_AUTHOR_ID
                    && semantic.as_deref() == Some(quick_switcher::search_semantic().as_str())
                {
                    let request = payload
                        .as_deref()
                        .ok_or(crate::quick_switcher::SWITCHER_SEARCH_ACTION_PAYLOAD_ERROR)
                        .and_then(crate::quick_switcher::parse_search_action_payload)
                        .map(|parsed| (parsed.query, parsed.expected_result_author_id));
                    let submitted = self.quick_switcher_explicit_search_submission.take();
                    let bytes = payload.as_deref().map(str::len);
                    self.observed.switcher_search.begin(Instant::now(), bytes, request, submitted);
                }
            }
        }
        let state = quick_switcher::SearchState {
            overlay_open: self.quick_switcher_open,
            shown_query: &self.quick_switcher_snapshot_query,
            completed_sequence: self.quick_switcher_search.completed_sequence(),
            delivery_error: self.quick_switcher_search.error(),
        };
        self.observed.switcher_search.update(state, |author_id| {
            let row = snapshot.find_unique_by_author_id(author_id).map(|node| quick_switcher::ResultRow {
                node_id: node.node_id,
                role: node.role.clone(),
                label: node.label.clone(),
            });
            (snapshot.author_id_match_count(author_id), row)
        });
        if let Some(value) = self.observed.switcher_search.declaration() {
            set_node_value(snapshot, quick_switcher::SEARCH_ACTION_AUTHOR_ID, &value);
        }
        publish(snapshot, &quick_switcher::Search::CHANNEL, self.observed.switcher_search.observer_value());
    }

    /// WP-KERNEL-012 MT-028: publish the shell-owned Notes-Search result-navigation observer.
    ///
    /// The clicked row is a TRANSIENT target (routing replaces the search surface with the target
    /// editor on the same pane), so its declaration lives on the row while this durable `Role::Status`
    /// observer lives on the shell and survives the row's disappearance. `Applied` is published only
    /// when the exact declared block/content-type pair was routed by THIS shell's MT-028 open queue
    /// AND that routed tab is bound to the same canonical id in the live tab state.
    pub(super) fn project_loom_search_open(
        &mut self,
        snapshot: &mut UiTreeSnapshot,
    ) {
        if !self.observed.search_result_open.is_pending() {
            let activation = self.dispatched_activation();
            if let Some((target, _payload, Some(semantic))) = activation {
                if target.starts_with(crate::loom_search_v2::RESULT_AUTHOR_ID_PREFIX)
                    && semantic.contains("\"open-search-result\"")
                {
                    self.observed.search_result_open
                        .begin(Instant::now(), target, semantic);
                }
            }
        }

        let routed = self.observed.routed_search_result.clone();
        let mounted = routed.as_ref().is_some_and(|routed| {
            self.tab_bar_states.values().any(|bar| {
                bar.tabs.iter().any(|tab| {
                    tab.pane_type.label() == routed.pane_type_label
                        && tab.content_id.as_deref() == Some(routed.block_id.as_str())
                })
            })
        });
        self.observed.search_result_open
            .update(Instant::now(), routed.as_ref(), mounted);

        publish(snapshot, &SearchResultOpen::CHANNEL, self.observed.search_result_open.observer_value());
    }

    /// MT-029 V5: project the shell-owned Find-in-Files result-navigation observer into the
    /// authoritative MCP snapshot. `begin` binds the exact dispatched row + its pre-dispatch semantic;
    /// the terminal transition requires the routed content identity to be mounted on the origin pane.
    pub(super) fn project_find_result_open(
        &mut self,
        snapshot: &mut UiTreeSnapshot,
    ) {
        if !self.observed.find_result_open.is_pending() {
            let activation = self.dispatched_activation();
            if let Some((target, _payload, Some(semantic))) = activation {
                if target.starts_with(crate::find_in_files::RESULT_AUTHOR_ID_PREFIX)
                    && semantic.contains("\"open-find-result\"")
                {
                    self.observed.find_result_open
                        .begin(Instant::now(), target, semantic);
                }
            }
        }

        if let Some(routed) = self.observed.routed_find_result.clone() {
            self.observed.find_result_open
                .record_dispatch(routed);
        }
        let mounted = self
            .observed.find_result_open.expected()
            .clone()
            .is_some_and(|expected| {
                self.tab_bar_states.iter().any(|(pane_id, bar)| {
                    pane_id.as_ref() == expected.pane_id
                        && bar.tabs.iter().any(|tab| {
                            tab.pane_type.label() == expected.pane_type_label
                                && match expected.content_id.as_deref() {
                                    Some(content_id) => {
                                        tab.content_id.as_deref() == Some(content_id)
                                    }
                                    None => true,
                                }
                        })
                })
            });
        self.observed.find_result_open
            .update(mounted);

        publish(snapshot, &FindResultOpen::CHANNEL, self.observed.find_result_open.observer_value());
    }

    /// MT-068 V5: project the shell-owned Locus chip navigation observer into the authoritative MCP
    /// snapshot and publish each mounted chip's transient target declaration.
    ///
    /// `begin` binds the exact dispatched chip and the semantic tuple that chip already declared, so a
    /// receipt can never be attached to a different work unit. The terminal transition requires the
    /// routed record identity this shell actually navigated to be mounted as a `KernelDcc` tab bound to
    /// that record's canonical content id — never the click being consumed, never the chip vanishing.
    pub(super) fn project_locus_ref_open(
        &mut self,
        snapshot: &mut UiTreeSnapshot,
    ) {
        if !self.observed.locus_open.is_pending() {
            let activation = self.dispatched_activation();
            if let Some((target, _payload, Some(semantic))) = activation {
                if let Some(expected) = routed_locus_chip(&target) {
                    if semantic == expected.semantic(&target) {
                        self.observed.locus_open
                            .begin(Instant::now(), target, semantic, expected);
                    }
                }
            }
        }

        let routed = self.observed.routed_locus.clone();
        let mounted = routed.as_ref().is_some_and(|routed| {
            self.tab_bar_states.values().any(|bar| {
                bar.tabs.iter().any(|tab| {
                    tab.pane_type.label() == routed.pane_type_label
                        && tab.content_id.as_deref() == Some(routed.content_id.as_str())
                })
            })
        });
        if self
            .observed.locus_open
            .update(Instant::now(), routed.as_ref(), mounted)
        {
            // The navigation record has now been consumed as this action's proof; a later action must
            // produce its own.
            self.observed.routed_locus = None;
        }

        let declarations = snapshot
            .iter_nodes()
            .filter_map(|node| {
                let author_id = node.author_id.as_deref()?;
                let identity = routed_locus_chip(author_id)?;
                let semantic = identity.semantic(author_id);
                self.observed.locus_open
                    .declaration(&semantic)
                    .map(|value| (author_id.to_owned(), value))
            })
            .collect::<Vec<_>>();
        for (author_id, value) in declarations {
            set_node_value(snapshot, &author_id, &value);
        }

        publish(snapshot, &LocusOpen::CHANNEL, self.observed.locus_open.observer_value());
    }

    /// The pre-dispatch semantic tuple an MT-117 target declares, or `None` when this author_id is not
    /// an MT-117 target or its surface currently carries no bindable identity.
    ///
    /// Every value here is read BEFORE the action runs and becomes the causal binding the terminal
    /// state is checked against, so the receipt can never be attached to a different artifact, document,
    /// calendar event, or activity span.
    pub(super) fn interop_semantic(&self, author_id: &str) -> Option<String> {
        let semantic = match author_id {
            crate::stage_pane::STAGE_CAPTURE_EMBED_BACK_AUTHOR_ID => {
                // Only an ALREADY-terminal embed is a baseline. `Persisting`/`LedgerPending`/`Failed`
                // are not durable successes, so they must not suppress the transition this click makes.
                let baseline = self.stage_pane.lock().ok().and_then(|pane| {
                    match pane.last_embed_back.as_ref() {
                        Some(crate::stage_pane::EmbedBackOutcome::Embedded {
                            artifact_id,
                            sha256,
                            ..
                        }) => Some((artifact_id.clone(), sha256.clone())),
                        _ => None,
                    }
                });
                serde_json::json!({
                    "action": "stage-embed-back",
                    "target": author_id,
                    "baseline_artifact_id": baseline.as_ref().map(|(id, _)| id.as_str()),
                    "baseline_sha256": baseline.as_ref().map(|(_, sha)| sha.as_str()),
                })
            }
            RICH_SAVE_TARGET => {
                let state = self.active_rich_state();
                let state = state.lock().ok()?;
                let save = state.save.as_ref()?;
                serde_json::json!({
                    "action": "save-rich-document",
                    "target": author_id,
                    "document_id": save.document_id(),
                    "baseline_doc_version": save.doc_version,
                })
            }
            id if id
                == crate::rich_editor::daily_notes::date_nav::DAILY_JOURNAL_DATE_NAV_AUTHOR_IDS
                    .next_day =>
            {
                // The baseline is the CURRENTLY displayed date. Navigation is what this click must
                // durably produce, so the header still reading this value means it has not happened.
                let journal = self.editor_mounts.secondary.daily_journal.lock().ok()?;
                serde_json::json!({
                    "action": "journal-date-nav",
                    "target": author_id,
                    "baseline_date_display": journal.nav.current_display(),
                })
            }
            crate::graph::daily_journal_panel::DAILY_JOURNAL_CALENDAR_EVENT_CHIP_AUTHOR_ID => {
                let journal = self.editor_mounts.secondary.daily_journal.lock().ok()?;
                let event = journal.event.as_ref()?;
                // MT-130: the chip's structured DOMAIN identity travels inside this semantic.
                //
                // The chip node can carry exactly one AccessKit value, and two readers want it:
                // `pending_click_completion` parses the WHOLE value as a closed
                // `handshake.click-completion/v1` token (deny_unknown_fields), while the MT-067 proof
                // reads `calendar_event_id` / `daily_note_doc_id` off that same value. A merged object
                // satisfies the second and makes the FIRST fail to parse, which is why every chip
                // receipt was indeterminate with "click target disappeared before its effect could be
                // observed" - the declaration never registered at all.
                //
                // Carrying the domain identity in `semantic_value` keeps BOTH properties on the same
                // node: the token stays closed, and the exact event + daily-note binding stays
                // addressable. Nothing is relaxed and no other microtask's predicate is rewritten -
                // the MT-067 reader is pointed at where the product now publishes it.
                serde_json::json!({
                    "action": "open-calendar-event",
                    "target": author_id,
                    "calendar_event_id": event.id,
                    "daily_note_doc_id": event
                        .daily_note_doc_id
                        .as_ref()
                        .map(crate::interop::DocId::as_str),
                })
            }
            crate::graph::daily_journal_panel::CALENDAR_EVENT_ACTIVITY_TAB_AUTHOR_ID => {
                let journal = self.editor_mounts.secondary.daily_journal.lock().ok()?;
                let event = journal.event.as_ref()?;
                let spans = match &journal.activity {
                    crate::graph::daily_journal_panel::ActivityCorrelation::Spans(spans) => spans,
                    _ => return None,
                };
                // Bind the EXACT span already correlated to this event, plus the exact documents it
                // says were edited during it. Both are read from persisted interop state, never
                // invented, so an activation that renders a DIFFERENT span cannot terminalize.
                let span = spans
                    .iter()
                    .find(|span| span.calendar_event_id.as_deref() == Some(event.id.as_str()))?;
                serde_json::json!({
                    "action": "open-calendar-activity",
                    "target": author_id,
                    "calendar_event_id": event.id,
                    "activity_span_id": span.span_id,
                    "edited_document_ids": span
                        .edited_doc_ids
                        .iter()
                        .map(|doc| doc.as_str())
                        .collect::<Vec<_>>(),
                })
            }
            _ => return None,
        }
        .to_string();
        // MT-113 authoring contract: an over-budget field would make `serialize_*` return `None` and
        // silently disable the very token this MT adds. Refuse to publish an unbindable declaration
        // instead, so the receipt stays an honest `indeterminate` rather than a broken acknowledgement.
        (semantic.len() <= crate::mcp::action::MAX_CLICK_COMPLETION_SEMANTIC_BYTES)
            .then_some(semantic)
    }

    /// Request ONE independent re-read of canonical document state for a dispatched save.
    ///
    /// This is the save action's authoritative effect: a fresh authoritative GET, NOT the frontend's own
    /// save response and NOT the local dirty flag. It is spawned off the frame thread (HBR-QUIET) and is
    /// issued only while an Argus-bound observation is `Pending`, which is what keeps the observer
    /// proof-only.
    pub(super) fn request_save_readback(&self, document_id: &str) -> bool {
        let Some(handle) = self.runtime_handle.clone() else {
            return false;
        };
        let client =
            crate::backend_client::RichDocClient::new(&self.rich_doc_base_url, handle.clone())
                .with_authenticated_context(self.local_account.context().cloned());
        let cell = Arc::clone(&self.observed.save_readback);
        let document_id = document_id.to_owned();
        handle.spawn(async move {
            let result = client
                .load_document(&document_id)
                .await
                .map(|body| body.doc_version)
                .map_err(|error| error.to_string());
            if let Ok(mut slot) = cell.lock() {
                *slot = Some(SaveReadback {
                    document_id,
                    result,
                });
            }
        });
        true
    }

    /// Advance the in-flight MT-117 action against its AUTHORITATIVE durable effect, read from the live
    /// app model and from `snapshot` — the SAME fresh tree `ActionChannel::acknowledge_after_render`
    /// then acknowledges the receipt against.
    pub(super) fn interop_advance(&mut self, snapshot: &UiTreeSnapshot) {
        if !self.observed.interop_action.is_pending() {
            return;
        }
        let Some(expectation) = self.observed.interop_action.expectation().cloned() else {
            return;
        };
        match expectation {
            InteropStep::JournalDateNav {
                baseline_date_display,
            } => {
                // The authoritative durable effect of a date-nav click is that the journal actually
                // navigated: the date header, read from the SAME fresh tree the ActionChannel
                // acknowledges, now shows a DIFFERENT date than it did at declaration time. Reading
                // it from the snapshot rather than from panel state keeps this bound to what the
                // operator and a steering model can both observe.
                let Some(header) = snapshot_value(
                    snapshot,
                    crate::graph::daily_journal_panel::DAILY_JOURNAL_DATE_HEADER_AUTHOR_ID,
                ) else {
                    return;
                };
                if header == baseline_date_display {
                    // Still the pre-click date: navigation has not landed. Stay Pending so the
                    // bounded window can publish a typed rejection rather than a false Applied.
                    return;
                }
                let header = header.to_owned();
                self.observed.interop_action.complete_applied(
                    serde_json::json!({
                        "schema_id": "hsk.wp_kernel_012.mt_117.journal_date_nav_applied@1",
                        "baseline_date_display": baseline_date_display,
                        "resulting_date_display": header,
                        "date_header_author_id":
                            crate::graph::daily_journal_panel::DAILY_JOURNAL_DATE_HEADER_AUTHOR_ID,
                    })
                    .to_string(),
                );
            }
            InteropStep::StageEmbedBack {
                baseline_artifact_id,
                baseline_sha256,
            } => {
                let outcome = self
                    .stage_pane
                    .lock()
                    .ok()
                    .and_then(|pane| pane.last_embed_back.clone());
                let Some(crate::stage_pane::EmbedBackOutcome::Embedded {
                    artifact_id,
                    sha256,
                    target_pane,
                }) = outcome
                else {
                    return;
                };
                // Single-use: an embed identical to the one already terminal before dispatch is the
                // PRIOR action's success and can never be replayed as proof of this one.
                let baseline = baseline_artifact_id.zip(baseline_sha256);
                if baseline.as_ref() == Some(&(artifact_id.clone(), sha256.clone())) {
                    return;
                }
                let short_sha = sha256.chars().take(12).collect::<String>();
                let status = snapshot_value(
                    snapshot,
                    crate::stage_pane::STAGE_EMBED_BACK_STATUS_AUTHOR_ID,
                );
                if !status
                    .is_some_and(|value| value.contains(&artifact_id) && value.contains(&short_sha))
                {
                    return;
                }
                self.observed.interop_action.complete_applied(
                    serde_json::json!({
                        "schema_id": "hsk.wp_kernel_012.mt_117.stage_embed_back_applied@1",
                        "persisted_artifact_id": artifact_id,
                        "persisted_sha256": sha256,
                        "persisted_short_sha256": short_sha,
                        "embed_target_pane": target_pane,
                        "status_node_author_id":
                            crate::stage_pane::STAGE_EMBED_BACK_STATUS_AUTHOR_ID,
                        "ledger_acknowledged": true,
                    })
                    .to_string(),
                );
            }
            InteropStep::RichSave {
                document_id,
                baseline_doc_version,
            } => {
                // A delivered readback is terminal either way: it is an independent canonical re-read,
                // so it can prove the advance OR prove it did not happen.
                let delivered = self
                    .observed.save_readback
                    .lock()
                    .ok()
                    .and_then(|mut slot| slot.take());
                if let Some(readback) = delivered {
                    if readback.document_id != document_id {
                        // A re-read of some OTHER document can never acknowledge this action.
                        return;
                    }
                    match readback.result {
                        Ok(observed) if observed > baseline_doc_version => {
                            self.observed.interop_action.complete_applied(
                                serde_json::json!({
                                    "schema_id":
                                        "hsk.wp_kernel_012.mt_117.rich_save_applied@1",
                                    "document_id": document_id,
                                    "baseline_doc_version": baseline_doc_version,
                                    "readback_doc_version": observed,
                                    "readback": "GET /knowledge/documents/{document_id}",
                                    "proof": "advanced doc_version from a fresh authoritative re-read",
                                })
                                .to_string(),
                            );
                        }
                        Ok(observed) => self.observed.interop_action.complete_failed(
                            format!(
                                "the fresh authoritative re-read of {document_id} reports doc_version {observed}, which did not advance past the pre-dispatch {baseline_doc_version}"
                            ),
                            serde_json::json!({
                                "schema_id": "hsk.wp_kernel_012.mt_117.rich_save_not_advanced@1",
                                "document_id": document_id,
                                "baseline_doc_version": baseline_doc_version,
                                "readback_doc_version": observed,
                            })
                            .to_string(),
                        ),
                        Err(error) => self.observed.interop_action.complete_failed(
                            format!(
                                "the fresh authoritative re-read of {document_id} failed: {error}"
                            ),
                            serde_json::json!({
                                "schema_id": "hsk.wp_kernel_012.mt_117.rich_save_readback_failed@1",
                                "document_id": document_id,
                                "baseline_doc_version": baseline_doc_version,
                                "readback_error": error,
                            })
                            .to_string(),
                        ),
                    }
                    return;
                }
                if self.observed.interop_action.save_readback_requested {
                    return;
                }
                // Only ask for the re-read once the mounted SaveManager has actually SETTLED a save —
                // a re-read issued mid-flight would race the write and could read the pre-save version.
                let settled = {
                    let state = self.active_rich_state();
                    let state = state
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    state.save.as_ref().is_some_and(|save| {
                        save.document_id() == document_id
                            && !save.is_saving()
                            && save.doc_version > baseline_doc_version
                            && save.last_save_receipt_event_id.is_some()
                    })
                };
                if settled && self.request_save_readback(&document_id) {
                    self.observed.interop_action.save_readback_requested = true;
                }
            }
            InteropStep::CalendarEvent { calendar_event_id } => {
                // The TabBarState routing model is not projected as an addressable value, so the exact
                // event must own the ACTIVE tab of the ACTIVE pane in the live model AND be exposed by
                // the mounted Details projection in this same terminal tree.
                let active_tab_is_the_event = self
                    .active_pane
                    .as_ref()
                    .and_then(|pane| self.tab_bar_states.get(pane))
                    .and_then(|bar| bar.tabs.get(bar.active_index))
                    .is_some_and(|tab| {
                        tab.pane_type == PaneType::CalendarEvent
                            && tab.content_id.as_deref() == Some(calendar_event_id.as_str())
                    });
                let details_expose_the_event = snapshot_value(
                    snapshot,
                    crate::graph::daily_journal_panel::CALENDAR_EVENT_DETAILS_AUTHOR_ID,
                )
                .is_some_and(|value| value.contains(&calendar_event_id));
                let pane_mounted = snapshot
                    .find_by_author_id(
                        crate::graph::daily_journal_panel::CALENDAR_EVENT_PANE_AUTHOR_ID,
                    )
                    .is_some();
                if active_tab_is_the_event && details_expose_the_event && pane_mounted {
                    self.observed.interop_action.complete_applied(
                        serde_json::json!({
                            "schema_id": "hsk.wp_kernel_012.mt_117.calendar_event_applied@1",
                            "mounted_calendar_event_id": calendar_event_id,
                            "active_tab_pane_type": PaneType::CalendarEvent.label(),
                            "details_author_id":
                                crate::graph::daily_journal_panel::CALENDAR_EVENT_DETAILS_AUTHOR_ID,
                            "pane_author_id":
                                crate::graph::daily_journal_panel::CALENDAR_EVENT_PANE_AUTHOR_ID,
                        })
                        .to_string(),
                    );
                }
            }
            InteropStep::CalendarActivity {
                calendar_event_id,
                activity_span_id,
                edited_document_ids,
            } => {
                let span_author = crate::graph::daily_journal_panel::calendar_event_span_author_id(
                    &activity_span_id,
                );
                if snapshot.find_by_author_id(&span_author).is_none() {
                    return;
                }
                let observed_documents = edited_document_ids
                    .iter()
                    .filter(|doc_id| {
                        let author = crate::graph::daily_journal_panel::activity_item_author_id(
                            &crate::interop::DocId::from((*doc_id).clone()),
                        );
                        snapshot.find_by_author_id(&author).is_some()
                    })
                    .cloned()
                    .collect::<Vec<_>>();
                if observed_documents.is_empty() {
                    return;
                }
                self.observed.interop_action.complete_applied(
                    serde_json::json!({
                        "schema_id": "hsk.wp_kernel_012.mt_117.calendar_activity_applied@1",
                        "calendar_event_id": calendar_event_id,
                        "activity_span_id": activity_span_id,
                        "span_author_id": span_author,
                        "declared_edited_document_ids": edited_document_ids,
                        "observed_edited_document_ids": observed_documents,
                    })
                    .to_string(),
                );
            }
        }
    }

    /// MT-117: project the shell-owned Stage / rich-save / Calendar observer into the authoritative MCP
    /// snapshot and publish each mounted target's declaration.
    pub(super) fn project_interop_action(
        &mut self,
        snapshot: &mut UiTreeSnapshot,
    ) {
        if !self.observed.interop_action.is_pending() {
            let activation = self.dispatched_activation();
            if let Some((target, _payload, Some(semantic))) = activation {
                if let Some(expectation) = InteropStep::from_semantic(&target, &semantic) {
                    // A stale readback from an earlier action must never acknowledge this one.
                    if let Ok(mut slot) = self.observed.save_readback.lock() {
                        *slot = None;
                    }
                    self.observed.interop_action
                        .begin(Instant::now(), target, semantic, expectation);
                }
            }
        }

        self.interop_advance(snapshot);

        // BOUNDED polling: an effect that never arrives fails with a TYPED rejection instead of leaving
        // the observer pending forever, which would block every LATER action from binding at all.
        if self
            .observed.interop_action
            .window_elapsed(Instant::now())
        {
            let expectation = self.observed.interop_action.expectation().cloned();
            let target = self
                .observed.interop_action
                .target().unwrap_or_default().to_owned();
            self.observed.interop_action.complete_failed(
                format!(
                    "the MT-117 durable effect for {target} did not appear within the bounded {}s observation window",
                    OBSERVATION_WINDOW.as_secs()
                ),
                serde_json::json!({
                    "schema_id": "hsk.wp_kernel_012.mt_117.observation_window_elapsed@1",
                    "target": target,
                    "expectation": format!("{expectation:?}"),
                    "save_readback_requested":
                        self.observed.interop_action.save_readback_requested,
                })
                .to_string(),
            );
        }

        let declarations = snapshot
            .iter_nodes()
            .filter_map(|node| {
                let author_id = node.author_id.as_deref()?;
                let semantic = self.interop_semantic(author_id)?;
                self.observed.interop_action
                    .declaration(author_id, &semantic, interop_target_mode(author_id))
                    .map(|value| (author_id.to_owned(), value))
            })
            .collect::<Vec<_>>();
        for (author_id, value) in declarations {
            // MT-130: the declaration now OWNS the chip value outright.
            //
            // It was previously MERGED into the chip domain object, because test_calendar_interop
            // reads calendar_event_id / daily_note_doc_id straight off this node and clobbering
            // put them out of reach. But a merged object is not a valid closed token:
            // pending_click_completion parses the WHOLE value as ClickCompletionToken, which
            // carries deny_unknown_fields, so the foreign domain keys made that parse fail and NO
            // completion was ever registered. Every chip receipt came back indeterminate with
            // "click target disappeared before its effect could be observed" - a string emitted
            // ONLY from the generic no-completion arm, which is what proved the declaration never
            // parsed rather than merely failing later.
            //
            // The domain identity is not lost. interop_semantic now carries calendar_event_id AND
            // daily_note_doc_id inside the token semantic_value, on the SAME node, so both readers
            // are satisfied without relaxing the token schema and without rewriting another
            // microtask terminal predicate. When MT-117 publishes nothing, the panel own domain
            // value remains exactly as before.
            set_node_value(snapshot, &author_id, &value);
        }

        publish(snapshot, &InteropAction::CHANNEL, self.observed.interop_action.observer_value());
    }

    pub(super) fn project_ckc_module(
        &mut self,
        snapshot: &mut UiTreeSnapshot,
    ) {
        if !self.observed.ckc_module.is_pending()
        {
            let activation = self.dispatched_activation();
            if let Some((target, _payload, semantic)) = activation {
                let expected_semantic = ckc_module::semantic();
                if target == ckc_module::TARGET
                    && semantic.as_deref() == Some(expected_semantic.as_str())
                {
                    self.observed.ckc_module.begin(Instant::now(), expected_semantic);
                }
            }
        }

        self.observed.ckc_module
            .update(self.module_switcher.active() == ModuleId::Ckc);

        if let Some(value) = self.observed.ckc_module.declaration() {
            set_node_value(snapshot,
                ckc_module::TARGET,
                &value,
            );
        }
        publish(snapshot, &ckc_module::Select::CHANNEL, self.observed.ckc_module.observer_value());
    }
}
