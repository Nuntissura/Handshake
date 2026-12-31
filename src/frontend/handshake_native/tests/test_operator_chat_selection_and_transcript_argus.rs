//! Component coverage for local pending-profile launch timing and transcript rendering.
//! A recording backend simulates the internal audit before its launch response.
//! These mocks provide no backend admission, process, device or runtime proof.

use std::sync::{Arc, Mutex};

use egui_kittest::kittest::{NodeT, Queryable};
use egui_kittest::Harness;
use handshake_native::app::{HandshakeApp, HealthDisplayState};
use handshake_native::backend_client::HealthInfo;
use handshake_native::operator_chat_pane::{
    earlier_read_author_id, model_selection_author_id, profile_selection_author_id, session_selection_author_id,
    transcript_row_author_id_for, EarlierCell, EarlierNext, EarlierPage, WaitingAct, WaitingAnswerCell, WaitingCell, WaitingFailure,
    WaitingList, WaitingPage,
    LaunchCell, ModelsCell, OperatorChatBackend, OperatorChatCloudRow,
    OperatorChatLaunchPaneFactory, OperatorChatLaunchSelection, OperatorChatLaunched,
    OperatorChatModelInventory, OperatorChatModelRow, OperatorChatRoutingAction,
    OperatorChatSessionRow, OperatorChatSubagentRow, RoutingCell, SelectionCell, TranscriptCell,
    TranscriptRow, FOLDER_PICKER_AUTHOR_ID, LAUNCH_AUTHOR_ID, LAUNCH_STATUS_AUTHOR_ID,
    PROMPT_INPUT_AUTHOR_ID, REFRESH_MODELS_AUTHOR_ID, ROUTING_CANCEL_AUTHOR_ID,
    ROUTING_REQUEST_AUTHOR_ID, ROUTING_STATUS_AUTHOR_ID, DETAILS_AUTHOR_ID, EARLIER_AUTHOR_ID,
    WAITING_APPROVE_AUTHOR_ID, WAITING_AUTHOR_ID, WAITING_CRITERIA_AUTHOR_ID, WAITING_REFUSE_AUTHOR_ID,
    WAITING_REFUSE_CONFIRM_AUTHOR_ID, WAITING_REVIEW_AUTHOR_ID, WAITING_SEND_AGAIN_AUTHOR_ID, WAITING_TEXT_AUTHOR_ID, WAITING_TOLD_AUTHOR_ID,
    WAITING_NOTE_AUTHOR_ID, WAITING_SHOW_NEXT_AUTHOR_ID, WAITING_STOPPED_AUTHOR_ID, WAITING_WHOLE_AUTHOR_ID,
    MODEL_PICKER_AUTHOR_ID,
};
use handshake_native::pane_registry::PaneType;

#[path = "native_gui_support/test_picture.rs"]
mod test_picture;
use test_picture::picture;


// Component-only profile fixture. No real artifact, inference or device proof is asserted.
fn component_profile(model_id: &str) -> handshake_native::backend_client::EngineProfileSnapshotV1 {
    let profile = handshake_dexterity::EngineProfile {
        id: format!("component-{model_id}"),
        revision: 1,
        model: handshake_dexterity::Model {
            id: model_id.to_owned(),
            format: handshake_dexterity::ModelFormat::GgufQ4_0,
            content_sha256: "1".repeat(64),
            compiled_context: None,
        },
        engine: handshake_dexterity::Engine::GenieXLlamaCpp,
        device: handshake_dexterity::Device::Cpu,
        preset: handshake_dexterity::Preset {
            name: "component-fixture".to_owned(),
            context_limit: 2048,
            max_tokens: 128,
            sampling: handshake_dexterity::Sampling::LlamaCpp {
                temperature: 0.7, top_k: 40, top_p: 0.95, min_p: 0.05,
            },
        },
    };
    let resolved = handshake_dexterity::Registry::new(vec![profile.clone()])
        .and_then(|registry| registry.resolve(&profile.id))
        .expect("valid component profile");
    handshake_native::backend_client::EngineProfileSnapshotV1 {
        profile, fingerprint: resolved.fingerprint().to_owned(),
    }
}

/// A recording backend: delivers a fixed inventory + transcript, and records every
/// model selection the pane sends so F6 is provable.
struct RecordingBackend {
    inventory: Mutex<OperatorChatModelInventory>,
    run_id: String,
    transcript: Vec<TranscriptRow>,
    selections: Mutex<Vec<(OperatorChatLaunchSelection, Option<String>)>>,
    launches: Mutex<Vec<(OperatorChatLaunchSelection, String, String, String)>>,
}

impl OperatorChatBackend for RecordingBackend {
    fn fetch_models(&self, cell: ModelsCell) {
        if let Ok(mut slot) = cell.lock() {
            *slot = Some(Ok(self.inventory.lock().expect("inventory lock").clone()));
        }
    }

    fn record_selection(
        &self,
        selection: OperatorChatLaunchSelection,
        working_dir: Option<String>,
        cell: SelectionCell,
    ) {
        self.selections
            .lock()
            .expect("selections lock")
            .push((selection, working_dir));
        *cell.lock().expect("selection audit cell") = Some(Ok(()));
    }

    fn launch(
        &self,
        _: uuid::Uuid,
        selection: OperatorChatLaunchSelection,
        owner_session_id: &str,
        working_dir: &str,
        prompt: &str,
        _: Option<&str>,
        cell: LaunchCell,
    ) {
        if selection.lane_kind == "local" {
            // Component simulation of the backend's internal launch-audit boundary.
            self.selections.lock().expect("selections lock")
                .push((selection.clone(), Some(working_dir.to_owned())));
        }
        let engine_profile = selection.engine_profile.clone();
        self.launches.lock().expect("launches lock").push((
            selection,
            owner_session_id.to_string(),
            working_dir.to_string(),
            prompt.to_string(),
        ));
        if let Ok(mut slot) = cell.lock() {
            *slot = Some(Ok(OperatorChatLaunched {
                engine_profile,
                instance_id: "inst-1".to_string(),
                run_id: self.run_id.clone(),
                lane_id: "lane-1".to_string(), history: None,
            }));
        }
    }

    fn fetch_transcript(&self, _run_id: &str, cell: TranscriptCell) {
        if let Ok(mut slot) = cell.lock() {
            *slot = Some(Ok(self.transcript.clone()));
        }
    }

    fn routing_action(
        &self,
        _action: OperatorChatRoutingAction,
        _request_json: String,
        cell: RoutingCell,
    ) {
        if let Ok(mut slot) = cell.lock() {
            *slot = Some(Ok(serde_json::json!({"status": "routed"})));
        }
    }
}

fn ok_app_with(backend: Arc<RecordingBackend>) -> HandshakeApp {
    let mut app = HandshakeApp::with_health(HealthDisplayState::Ok(HealthInfo {
        status: "ok".to_string(),
        db_status: "ok".to_string(),
        migration_version: Some(1),
    }));
    app.set_pane_factory(
        PaneType::OperatorChatLaunch,
        Box::new(OperatorChatLaunchPaneFactory::with_backend(
            backend as Arc<dyn OperatorChatBackend>,
        )),
    );
    app
}

fn live_author_ids(harness: &Harness<'_, HandshakeApp>) -> Vec<String> {
    harness
        .root()
        .children_recursive()
        .filter_map(|n| n.accesskit_node().author_id().map(str::to_owned))
        .collect()
}

/// A plain text has its words as value, not as label.
fn live_labels(harness: &Harness<'_, HandshakeApp>) -> Vec<String> {
    harness
        .root()
        .children_recursive()
        .filter_map(|n| {
            let node = n.accesskit_node();
            node.label().or_else(|| node.value().filter(|_| node.role() == egui::accesskit::Role::Label))
        })
        .collect()
}

fn node_by_author<'a>(
    harness: &'a Harness<'_, HandshakeApp>,
    author_id: &str,
) -> egui_kittest::Node<'a> {
    harness
        .root()
        .children_recursive()
        .find(|n| n.accesskit_node().author_id() == Some(author_id))
        .unwrap_or_else(|| {
            panic!(
                "{author_id} missing from live tree: {:?}",
                live_author_ids(harness)
            )
        })
}

struct RejectingSelectionBackend;

impl OperatorChatBackend for RejectingSelectionBackend {
    fn fetch_models(&self, cell: ModelsCell) {
        *cell.lock().expect("models cell") = Some(Ok(OperatorChatModelInventory {
            inventory_source: "selection-rejection-probe".to_owned(),
            sessions: vec![OperatorChatSessionRow {
                session_id: "session-ready".to_owned(),
                parent_session_id: Some("component-root".to_owned()),
                label: "Ready session".to_owned(),
                status: "available".to_owned(),
            }],
            local: vec![OperatorChatModelRow {
                model_id: "local-model-rejected".to_owned(),
                engine_profile: Some(component_profile("local-model-rejected")),
                display_name: "Rejected local model".to_owned(),
                runtime_binding: "candle".to_owned(),
                ready: true,
                ..Default::default()
            }],
            ..Default::default()
        }));
    }

    fn record_selection(
        &self,
        _selection: OperatorChatLaunchSelection,
        _working_dir: Option<String>,
        cell: SelectionCell,
    ) {
        *cell.lock().expect("selection cell") = Some(Err(
            "500 selection_audit_failed: recorder unavailable".to_owned(),
        ));
    }

    fn launch(
        &self,
        _: uuid::Uuid,
        selection: OperatorChatLaunchSelection,
        owner_session_id: &str,
        working_dir: &str,
        prompt: &str,
        _: Option<&str>,
        cell: LaunchCell,
    ) {
        assert_eq!(selection,
            OperatorChatLaunchSelection::local(component_profile("local-model-rejected")));
        assert_eq!(owner_session_id, "session-ready");
        assert_eq!(working_dir, "D:/work/rejected-repo");
        assert_eq!(prompt, "exercise component audit rejection");
        // This mock models an audit rejection, not a process factory or runtime proof.
        *cell.lock().expect("launch rejection cell") =
            Some(Err("component_selection_audit_failed".to_owned()));
    }

    fn fetch_transcript(&self, _run_id: &str, _cell: TranscriptCell) {}

    fn routing_action(
        &self,
        _action: OperatorChatRoutingAction,
        _request_json: String,
        cell: RoutingCell,
    ) {
        *cell.lock().expect("routing cell") = Some(Ok(serde_json::json!({})));
    }
}

#[test]
fn operator_chat_rejects_model_selection_when_audit_persistence_fails() {
    let mut app = HandshakeApp::with_health(HealthDisplayState::Ok(HealthInfo {
        status: "ok".to_owned(),
        db_status: "ok".to_owned(),
        migration_version: Some(1),
    }));
    app.set_pane_factory(
        PaneType::OperatorChatLaunch,
        Box::new(OperatorChatLaunchPaneFactory::with_backend(Arc::new(
            RejectingSelectionBackend,
        ))),
    );
    let mut harness =
        Harness::builder().build_state(|ctx, app: &mut HandshakeApp| app.ui(ctx), app);
    harness.run();
    node_by_author(&harness, "menu-run").click();
    harness.run();
    node_by_author(&harness, "menu.models.operator-chat").click();
    harness.run();
    node_by_author(&harness, REFRESH_MODELS_AUTHOR_ID).click_accesskit();
    harness.run();
    harness.run();

    let model_author = profile_selection_author_id(&component_profile("local-model-rejected"));
    node_by_author(&harness, &model_author).click_accesskit();
    harness.run();
    harness.run();

    node_by_author(&harness, &session_selection_author_id("session-ready")).click_accesskit();
    harness.run();
    node_by_author(&harness, FOLDER_PICKER_AUTHOR_ID).focus();
    harness.run();
    node_by_author(&harness, FOLDER_PICKER_AUTHOR_ID).type_text("D:/work/rejected-repo");
    harness.run();
    node_by_author(&harness, PROMPT_INPUT_AUTHOR_ID).focus();
    harness.run();
    node_by_author(&harness, PROMPT_INPUT_AUTHOR_ID)
        .type_text("exercise component audit rejection");
    harness.run();
    node_by_author(&harness, LAUNCH_AUTHOR_ID).click_accesskit();
    harness.run();
    harness.run();

    harness.get_by_label(
        "Launch was not accepted; no audited local selection was applied.",
    );
    assert!(
        node_by_author(&harness, LAUNCH_AUTHOR_ID)
            .accesskit_node()
            .is_disabled(),
        "an unaudited model selection must not become launchable"
    );
}

#[test]
fn operator_chat_model_select_fires_audit_and_launch_renders_fetched_transcript() {
    let backend = Arc::new(RecordingBackend {
        inventory: Mutex::new(OperatorChatModelInventory {
            inventory_source: "operator_chat_backend".to_string(),
            sessions: vec![
                OperatorChatSessionRow {
                    session_id: "child-a".to_string(),
                    parent_session_id: Some("root-a".to_string()),
                    label: "child-a / CODER / gpt-test".to_string(),
                    status: "available".to_string(),
                },
                OperatorChatSessionRow {
                    session_id: "paused-child".to_string(),
                    parent_session_id: Some("root-a".to_string()),
                    label: "paused-child / CODER / gpt-test".to_string(),
                    status: "unavailable".to_string(),
                },
            ],
            local: vec![
                OperatorChatModelRow {
                    model_id: "local-model-1".to_string(),
                engine_profile: Some(component_profile("local-model-1")),
                    display_name: "Local Model 1".to_string(),
                    runtime_binding: "candle".to_string(),
                    ready: true,
                    ..Default::default()
                },
                OperatorChatModelRow {
                    model_id: "local-model-unavailable".to_string(),
                engine_profile: Some(component_profile("local-model-unavailable")),
                    display_name: "Unavailable Local Model".to_string(),
                    runtime_binding: "candle".to_string(),
                    ready: false,
                    ..Default::default()
                },
            ],
            cloud_byok: vec![OperatorChatCloudRow {
                provider: "anthropic".to_string(),
                model_id: "claude-sonnet-4".to_string(),
                label: "Anthropic (Claude)".to_string(),
                status: "configured".to_string(),
            }],
            cloud_cli_bridge: vec![OperatorChatCloudRow {
                provider: "codex".to_string(),
                model_id: "gpt-5-codex".to_string(),
                label: "GPT / Codex CLI".to_string(),
                status: "logged_in".to_string(),
            }],
            subagents: vec![OperatorChatSubagentRow {
                role: "subagent_coder".to_string(),
                model_id: "subagent://operator-chat/coder".to_string(),
                label: "Subagent Manager / Coder".to_string(),
                status: "available".to_string(),
            }],
            ..Default::default()
        }),
        run_id: "operator-run-42".to_string(),
        transcript: vec![
            TranscriptRow {
                role: "thinking".to_string(),
                text: "captured-thought-abc123".to_string(),
                message_id: Some("msg-thought-1".to_string()),
                ordered_index: Some(1),
            },
            TranscriptRow {
                role: "text".to_string(),
                text: "captured-answer-def456".to_string(),
                message_id: Some("msg-answer-2".to_string()),
                ordered_index: Some(2),
            },
        ],
        selections: Mutex::new(Vec::new()),
        launches: Mutex::new(Vec::new()),
    });

    let mut harness = Harness::builder().build_state(
        |ctx, a: &mut HandshakeApp| a.ui(ctx),
        ok_app_with(backend.clone()),
    );
    harness.run();

    // Open the pane through the RUN menu leaf.
    node_by_author(&harness, "menu-run").click();
    harness.run();
    node_by_author(&harness, "menu.models.operator-chat").click();
    harness.run();
    harness.run();
    assert!(
        harness.state().tab_bar_states().values().any(|bar| bar
            .tabs
            .iter()
            .any(|tab| tab.pane_type == PaneType::OperatorChatLaunch)),
        "Run menu opened a native OperatorChatLaunch tab"
    );

    // Refresh models: the recording backend delivers the inventory; the row renders.
    node_by_author(&harness, REFRESH_MODELS_AUTHOR_ID).click_accesskit();
    harness.run();
    harness.run();
    let model_author = profile_selection_author_id(&component_profile("local-model-1"));
    let unavailable_model_author =
        profile_selection_author_id(&component_profile("local-model-unavailable"));
    let session_author = session_selection_author_id("child-a");
    let unavailable_session_author = session_selection_author_id("paused-child");
    let cloud_author = model_selection_author_id("cloud", Some("anthropic"), "claude-sonnet-4");
    let cli_author = model_selection_author_id("cli", Some("codex"), "gpt-5-codex");
    let subagent_author = model_selection_author_id(
        "subagent",
        Some("subagent_coder"),
        "subagent://operator-chat/coder",
    );
    assert!(
        live_author_ids(&harness)
            .iter()
            .any(|id| *id == model_author),
        "the enumerated model row renders and is addressable"
    );
    assert!(
        node_by_author(&harness, &unavailable_model_author)
            .accesskit_node()
            .is_disabled(),
        "a not-ready local model row is visible but disabled"
    );
    assert!(
        node_by_author(&harness, &unavailable_session_author)
            .accesskit_node()
            .is_disabled(),
        "an inactive governed session is visible but disabled"
    );
    assert!(
        node_by_author(&harness, LAUNCH_AUTHOR_ID)
            .accesskit_node()
            .is_disabled(),
        "launch remains disabled until a governed owner session is selected"
    );
    node_by_author(&harness, &session_author).click_accesskit();
    harness.run();
    assert!(
        live_author_ids(&harness)
            .iter()
            .any(|id| *id == cloud_author)
            && live_author_ids(&harness).iter().any(|id| *id == cli_author)
            && live_author_ids(&harness)
                .iter()
                .any(|id| *id == subagent_author),
        "cloud, CLI, and subagent rows render with scoped author ids"
    );

    // F6: cloud, CLI, and subagent rows send structured context, not just a label.
    node_by_author(&harness, &cloud_author).click_accesskit();
    harness.run();
    node_by_author(&harness, &cli_author).click_accesskit();
    harness.run();
    node_by_author(&harness, &subagent_author).click_accesskit();
    harness.run();
    let selections = backend.selections.lock().expect("selections").clone();
    assert!(
        selections.iter().any(|(selection, _)| {
            selection.lane_kind == "cloud"
                && selection.model_id == "claude-sonnet-4"
                && selection.cloud_provider.as_deref() == Some("anthropic")
        }),
        "cloud selection audit carries lane/model/provider context: {selections:?}"
    );
    assert!(
        selections.iter().any(|(selection, _)| {
            selection.lane_kind == "cli"
                && selection.model_id == "gpt-5-codex"
                && selection.cli_provider.as_deref() == Some("codex")
        }),
        "CLI selection audit carries the exact provider context: {selections:?}"
    );
    assert!(
        selections.iter().any(|(selection, _)| {
            selection.lane_kind == "subagent"
                && selection.model_id == "subagent://operator-chat/coder"
                && selection.cloud_provider.is_none()
                && selection.cli_provider.is_none()
        }),
        "subagent selection audit carries the no-OS lane/model context: {selections:?}"
    );

    // Local choice is pending; the complete ordinary launch owns its audit.
    node_by_author(&harness, &model_author).click_accesskit();
    harness.run();
    harness.run();
    assert!(
        !backend.selections.lock().expect("selections").iter()
            .any(|(selection, _)| selection.lane_kind == "local"),
        "a local profile stays pending before a complete ordinary launch"
    );

    // Type folder + prompt (in-app AccessKit focus only; HBR-QUIET).
    node_by_author(&harness, FOLDER_PICKER_AUTHOR_ID).focus();
    harness.run();
    node_by_author(&harness, FOLDER_PICKER_AUTHOR_ID).type_text("D:/work/repo");
    harness.run();
    node_by_author(&harness, PROMPT_INPUT_AUTHOR_ID).focus();
    harness.run();
    node_by_author(&harness, PROMPT_INPUT_AUTHOR_ID).type_text("audit the repo");
    harness.run();

    // F8: launch -> the pane fetches + RENDERS the captured transcript rows.
    node_by_author(&harness, LAUNCH_AUTHOR_ID).click_accesskit();
    harness.run();
    harness.run();
    harness.run();

    assert!(
        backend
            .selections
            .lock()
            .expect("selections")
            .iter()
            .any(|(selection, _)| selection == &OperatorChatLaunchSelection::local(component_profile("local-model-1"))),
        "the complete ordinary local launch carries the exact selection into the component audit"
    );

    let launches = backend.launches.lock().expect("launches");
    assert_eq!(
        launches.as_slice(),
        &[(
            OperatorChatLaunchSelection::local(component_profile("local-model-1")),
            "child-a".to_string(),
            "D:/work/repo".to_string(),
            "audit the repo".to_string(),
        )],
        "launch carries the structured LOCAL lane and selected governed owner session"
    );
    drop(launches);

    // A refreshed backend inventory is canonical: degrading the selected owner
    // clears it and disables launch instead of retaining a stale Option value.
    {
        let mut inventory = backend.inventory.lock().expect("inventory");
        inventory
            .sessions
            .iter_mut()
            .find(|row| row.session_id == "child-a")
            .expect("child-a inventory row")
            .status = "unavailable".to_string();
    }
    node_by_author(&harness, REFRESH_MODELS_AUTHOR_ID).click_accesskit();
    harness.run();
    harness.run();
    assert!(
        node_by_author(&harness, LAUNCH_AUTHOR_ID)
            .accesskit_node()
            .is_disabled(),
        "launch disables when refresh invalidates the selected owner session"
    );
    harness.get_by_label(
        "Inventory refresh cleared selection: selected governed session is no longer available. Select an available row before launch.",
    );

    // Restore the owner, select it again, then degrade the selected local model.
    // The model selection is cleared independently and the visible reason names it.
    {
        let mut inventory = backend.inventory.lock().expect("inventory");
        inventory
            .sessions
            .iter_mut()
            .find(|row| row.session_id == "child-a")
            .expect("child-a inventory row")
            .status = "available".to_string();
    }
    node_by_author(&harness, REFRESH_MODELS_AUTHOR_ID).click_accesskit();
    harness.run();
    harness.run();
    assert!(
        node_by_author(&harness, LAUNCH_AUTHOR_ID)
            .accesskit_node()
            .is_disabled(),
        "recovering the backend session row does not resurrect the cleared owner selection"
    );
    node_by_author(&harness, &session_author).click_accesskit();
    harness.run();
    assert!(
        !node_by_author(&harness, LAUNCH_AUTHOR_ID)
            .accesskit_node()
            .is_disabled(),
        "the still-canonical selected model can be paired with the restored owner"
    );
    {
        let mut inventory = backend.inventory.lock().expect("inventory");
        inventory
            .local
            .iter_mut()
            .find(|row| row.model_id == "local-model-1")
            .expect("selected local model row")
            .ready = false;
    }
    node_by_author(&harness, REFRESH_MODELS_AUTHOR_ID).click_accesskit();
    harness.run();
    harness.run();
    assert!(
        node_by_author(&harness, LAUNCH_AUTHOR_ID)
            .accesskit_node()
            .is_disabled(),
        "launch disables when refresh invalidates the selected local model"
    );
    harness.get_by_label(
        "Inventory refresh cleared selection: selected model is no longer ready or available. Select an available row before launch.",
    );
    {
        let mut inventory = backend.inventory.lock().expect("inventory");
        inventory
            .local
            .iter_mut()
            .find(|row| row.model_id == "local-model-1")
            .expect("selected local model row")
            .ready = true;
    }
    node_by_author(&harness, REFRESH_MODELS_AUTHOR_ID).click_accesskit();
    harness.run();
    harness.run();
    assert!(
        node_by_author(&harness, LAUNCH_AUTHOR_ID)
            .accesskit_node()
            .is_disabled(),
        "recovering the backend model row does not resurrect the cleared model selection"
    );

    let transcript_authors = live_author_ids(&harness)
        .into_iter()
        .filter(|id| id.starts_with("operator-chat.transcript."))
        .collect::<Vec<_>>();
    assert!(
        transcript_authors
            .iter()
            .any(|id| *id == transcript_row_author_id_for(0, Some("msg-thought-1"))),
        "fetched transcript rows render with backend-message author ids: {transcript_authors:?}"
    );
    let labels = live_labels(&harness);
    assert!(
        labels.iter().any(|l| l.contains("captured-thought-abc123")),
        "the fetched captured thought row renders in the transcript: {labels:?}"
    );
    assert!(
        labels.iter().any(|l| l.contains("captured-answer-def456")),
        "the fetched captured answer row renders in the transcript"
    );
    assert!(
        labels
            .iter()
            .any(|l| l.contains("launched run operator-run-42")),
        "launch status renders outside the transcript with its own author id"
    );
    assert!(
        live_author_ids(&harness)
            .iter()
            .any(|id| id == LAUNCH_STATUS_AUTHOR_ID),
        "launch status has a distinct AccessKit target"
    );
    assert!(
        !labels
            .iter()
            .any(|l| l.contains("system: launched run operator-run-42")),
        "launch status is not injected as a synthetic transcript row"
    );
}


// Deferred cells model response order only. No backend admission or runtime is asserted.
#[derive(Default)]
struct DeferredLaunchBackend {
    models: Mutex<Vec<ModelsCell>>,
    selection_audits: Mutex<Vec<(OperatorChatLaunchSelection, SelectionCell)>>,
    launches: Mutex<Vec<(OperatorChatLaunchSelection, LaunchCell)>>,
    transcript_calls: Mutex<Vec<String>>,
    pending_routing: Mutex<Option<RoutingCell>>,
}

impl OperatorChatBackend for DeferredLaunchBackend {
    fn fetch_models(&self, cell: ModelsCell) {
        self.models.lock().expect("model cells").push(cell);
    }
    fn record_selection(
        &self,
        selection: OperatorChatLaunchSelection,
        _: Option<String>,
        cell: SelectionCell,
    ) {
        assert_ne!(selection.lane_kind, "local");
        self.selection_audits
            .lock()
            .expect("selection audit cells")
            .push((selection, cell));
    }
    fn launch(&self, _: uuid::Uuid, selection: OperatorChatLaunchSelection, owner: &str, folder: &str,
        prompt: &str, _: Option<&str>, cell: LaunchCell) {
        assert_eq!(owner, "component-owner");
        assert_eq!(folder, "D:/work/deferred-component");
        assert_eq!(prompt, "deferred component request");
        self.launches.lock().expect("launch cells").push((selection, cell));
    }
    fn fetch_transcript(&self, run: &str, cell: TranscriptCell) {
        self.transcript_calls.lock().expect("transcript calls").push(run.to_owned());
        *cell.lock().expect("transcript cell") = Some(Ok(Vec::new()));
    }
    fn routing_action(&self, action: OperatorChatRoutingAction, _: String, cell: RoutingCell) {
        assert_eq!(action, OperatorChatRoutingAction::Cancel);
        assert!(self.pending_routing.lock().unwrap().replace(cell).is_none());
    }
}

#[test]
fn routing_cancel_displays_only_positive_ledger_sequences() {
    let backend = Arc::new(DeferredLaunchBackend::default());
    let mut app = HandshakeApp::with_health(HealthDisplayState::Ok(HealthInfo {
        status: "ok".to_owned(), db_status: "ok".to_owned(), migration_version: Some(1),
    }));
    app.set_pane_factory(PaneType::OperatorChatLaunch,
        Box::new(OperatorChatLaunchPaneFactory::with_backend(backend.clone())));
    let mut harness = Harness::builder()
        .with_size(egui::vec2(1440.0, 900.0))
        .build_state(|ctx, app: &mut HandshakeApp| app.ui(ctx), app);
    harness.run();
    node_by_author(&harness, "menu-run").click();
    harness.run();
    node_by_author(&harness, "menu.models.operator-chat").click();
    harness.run();
    node_by_author(&harness, DETAILS_AUTHOR_ID).click_accesskit();
    harness.run();
    node_by_author(&harness, ROUTING_REQUEST_AUTHOR_ID).focus();
    harness.run();
    node_by_author(&harness, ROUTING_REQUEST_AUTHOR_ID)
        .type_text(r#"{"execution_id":"component-execution","reason":"cancel"}"#);
    harness.run();

    for (revision, sequence) in [(1, 0), (2, 1), (3, -1)] {
        node_by_author(&harness, ROUTING_CANCEL_AUTHOR_ID).click_accesskit();
        harness.run_steps(2);
        let cell = backend.pending_routing.lock().unwrap().take().expect("cancel dispatched");
        let pending = node_by_author(&harness, ROUTING_STATUS_AUTHOR_ID).accesskit_node().label().unwrap();
        assert!(pending.contains("Cancel execution pending for execution component-execution"), "{pending}");

        *cell.lock().unwrap() = Some(Ok(serde_json::json!({
            "schema_id": "hsk.model_lane_routing_execution@5",
            "execution_id": "component-execution", "run_id": "component-run",
            "status": "cancelled", "revision": revision,
            "event_ledger_event_id": format!("component-event-{revision}"), "event_ledger_seq": sequence,
        })));
        harness.run();
        let status = node_by_author(&harness, ROUTING_STATUS_AUTHOR_ID).accesskit_node().label().unwrap();
        assert_eq!(status.contains("Routing response is invalid"), sequence <= 0, "{status}");
        assert_eq!(status.contains("last readback:"), revision >= 2, "{status}");
        if revision >= 2 {
            assert!(status.contains("revision 2. EventLedger component-event-2 (sequence 1)"), "{status}");
        }
        if sequence <= 0 {
            assert!(!status.contains(&format!("component-event-{revision}")), "{status}");
        }
    }
}

fn deferred_inventory(owner_available: bool) -> OperatorChatModelInventory {
    OperatorChatModelInventory {
        local: vec![OperatorChatModelRow {
            model_id: "deferred-component-model".to_owned(),
            engine_profile: Some(component_profile("deferred-component-model")),
            display_name: "Deferred component profile".to_owned(),
            runtime_binding: "component-only".to_owned(), ready: true,
            ..Default::default()
        }],
        sessions: vec![OperatorChatSessionRow {
            session_id: "component-owner".to_owned(),
            parent_session_id: Some("component-root".to_owned()),
            status: if owner_available { "available" } else { "unavailable" }.to_owned(),
            ..Default::default()
        }],
        ..Default::default()
    }
}

#[test]
fn rejected_or_cancelled_replacement_selection_cannot_launch_the_previous_model() {
    let backend = Arc::new(DeferredLaunchBackend::default());
    let mut app = HandshakeApp::with_health(HealthDisplayState::Ok(HealthInfo {
        status: "ok".to_owned(),
        db_status: "ok".to_owned(),
        migration_version: Some(1),
    }));
    app.set_pane_factory(
        PaneType::OperatorChatLaunch,
        Box::new(OperatorChatLaunchPaneFactory::with_backend(backend.clone())),
    );
    // Shorter than the 250 ms after which a waiting pane asks for a frame, so that `run` comes to an end.
    let mut harness = Harness::builder().with_step_dt(0.2).build_state(|ctx, app: &mut HandshakeApp| app.ui(ctx), app);
    harness.run();
    node_by_author(&harness, "menu-run").click();
    harness.run();
    node_by_author(&harness, "menu.models.operator-chat").click();
    harness.run();
    node_by_author(&harness, REFRESH_MODELS_AUTHOR_ID).click_accesskit();
    harness.run();

    let mut inventory = deferred_inventory(true);
    inventory.cloud_cli_bridge.push(OperatorChatCloudRow {
        provider: "codex".to_owned(),
        model_id: "component-cli".to_owned(),
        label: "Component CLI".to_owned(),
        status: "logged_in".to_owned(),
    });
    let models = backend.models.lock().expect("model cells")[0].clone();
    *models.lock().expect("models") = Some(Ok(inventory));
    harness.run();

    let profile = component_profile("deferred-component-model");
    let local = profile_selection_author_id(&profile);
    let cli = model_selection_author_id("cli", Some("codex"), "component-cli");
    node_by_author(&harness, &local).click_accesskit();
    harness.run();
    node_by_author(&harness, &session_selection_author_id("component-owner")).click_accesskit();
    harness.run();
    node_by_author(&harness, FOLDER_PICKER_AUTHOR_ID).focus();
    harness.run();
    node_by_author(&harness, FOLDER_PICKER_AUTHOR_ID).type_text("D:/work/deferred-component");
    harness.run();
    node_by_author(&harness, PROMPT_INPUT_AUTHOR_ID).focus();
    harness.run();
    node_by_author(&harness, PROMPT_INPUT_AUTHOR_ID).type_text("deferred component request");
    harness.run();
    node_by_author(&harness, LAUNCH_AUTHOR_ID).click_accesskit();
    harness.run();

    let first_launch = backend.launches.lock().expect("launch cells")[0].1.clone();
    *first_launch.lock().expect("first launch") = Some(Ok(OperatorChatLaunched {
        engine_profile: Some(profile.clone()),
        instance_id: "accepted-instance".to_owned(),
        run_id: "accepted-run".to_owned(),
        lane_id: "accepted-lane".to_owned(), history: None,
    }));
    harness.run();
    harness.run();
    assert!(!node_by_author(&harness, LAUNCH_AUTHOR_ID).accesskit_node().is_disabled());

    node_by_author(&harness, &cli).click_accesskit();
    harness.run();
    harness.run();
    assert!(node_by_author(&harness, LAUNCH_AUTHOR_ID).accesskit_node().is_disabled());
    let (selection, rejected) = backend.selection_audits.lock().expect("audit cells")[0].clone();
    assert_eq!(selection, OperatorChatLaunchSelection::cli("component-cli", "codex"));
    *rejected.lock().expect("rejected selection") = Some(Err("component audit denied".to_owned()));
    harness.run();
    assert!(node_by_author(&harness, LAUNCH_AUTHOR_ID).accesskit_node().is_disabled());

    node_by_author(&harness, &cli).click_accesskit();
    harness.run();
    let cancelled = backend.selection_audits.lock().expect("audit cells")[1].1.clone();
    node_by_author(&harness, REFRESH_MODELS_AUTHOR_ID).click_accesskit();
    harness.run();
    let models = backend.models.lock().expect("model cells")[1].clone();
    *models.lock().expect("models") = Some(Ok(deferred_inventory(true)));
    harness.run();
    *cancelled.lock().expect("cancelled selection") = Some(Ok(()));
    harness.run();
    assert!(node_by_author(&harness, LAUNCH_AUTHOR_ID).accesskit_node().is_disabled());
    assert_eq!(backend.launches.lock().expect("launch cells").len(), 1);
    assert_eq!(
        backend.transcript_calls.lock().expect("transcript calls").as_slice(),
        &["accepted-run".to_owned()]
    );
    assert!(live_labels(&harness).iter().any(|label| label.contains("launched run accepted-run")));

    node_by_author(&harness, &local).click_accesskit();
    harness.run();
    harness.run();
    assert!(!node_by_author(&harness, LAUNCH_AUTHOR_ID).accesskit_node().is_disabled());
    node_by_author(&harness, LAUNCH_AUTHOR_ID).click_accesskit();
    harness.run();
    let launches = backend.launches.lock().expect("launch cells");
    assert_eq!(launches.len(), 2);
    assert_eq!(launches[1].0, OperatorChatLaunchSelection::local(profile));
}

#[test]
fn deferred_local_launch_recovery_does_not_accept_stale_or_mismatched_reply_or_consume_b() {
    for case in ["owner-disappeared", "mismatched-profile", "empty-run-id"] {
        let backend = Arc::new(DeferredLaunchBackend::default());
        let mut app = HandshakeApp::with_health(HealthDisplayState::Ok(HealthInfo {
            status: "ok".to_owned(), db_status: "ok".to_owned(), migration_version: Some(1),
        }));
        app.set_pane_factory(PaneType::OperatorChatLaunch,
            Box::new(OperatorChatLaunchPaneFactory::with_backend(backend.clone())));
        // Shorter than the 250 ms after which a waiting pane asks for a frame, so that `run` comes to an end.
        let mut harness = Harness::builder().with_step_dt(0.2).build_state(|ctx, app: &mut HandshakeApp| app.ui(ctx), app);
        harness.run();
        node_by_author(&harness, "menu-run").click(); harness.run();
        node_by_author(&harness, "menu.models.operator-chat").click(); harness.run();
        node_by_author(&harness, REFRESH_MODELS_AUTHOR_ID).click_accesskit(); harness.run();
        let models = backend.models.lock().expect("model cells").last().expect("refresh").clone();
        *models.lock().expect("models") = Some(Ok(deferred_inventory(true)));
        harness.run(); harness.run();
        let profile = component_profile("deferred-component-model");
        node_by_author(&harness, &profile_selection_author_id(&profile)).click_accesskit(); harness.run();
        node_by_author(&harness, &session_selection_author_id("component-owner")).click_accesskit(); harness.run();
        node_by_author(&harness, FOLDER_PICKER_AUTHOR_ID).focus(); harness.run();
        node_by_author(&harness, FOLDER_PICKER_AUTHOR_ID).type_text("D:/work/deferred-component"); harness.run();
        node_by_author(&harness, PROMPT_INPUT_AUTHOR_ID).focus(); harness.run();
        node_by_author(&harness, PROMPT_INPUT_AUTHOR_ID).type_text("deferred component request"); harness.run();
        node_by_author(&harness, LAUNCH_AUTHOR_ID).click_accesskit(); harness.run();
        let a = backend.launches.lock().expect("launch cells")[0].1.clone();
        assert!(backend.transcript_calls.lock().expect("transcript calls").is_empty());
        if case == "owner-disappeared" {
            // Deliver inventory and A together: the native drain reads models first.
            node_by_author(&harness, REFRESH_MODELS_AUTHOR_ID).click_accesskit(); harness.run();
            let models = backend.models.lock().expect("model cells").last().expect("refresh").clone();
            *models.lock().expect("models") = Some(Ok(deferred_inventory(false)));
        }
        *a.lock().expect("A") = Some(Ok(OperatorChatLaunched {
            engine_profile: Some(if case == "mismatched-profile" {
                component_profile("different-component-model")
            } else { profile.clone() }),
            instance_id: "component-instance-A".to_owned(),
            run_id: if case == "empty-run-id" { "" } else { "component-run-A" }.to_owned(),
            lane_id: "component-lane-A".to_owned(), history: None,
        }));
        harness.run(); harness.run();
        assert!(live_labels(&harness).iter().any(|label|
            label.contains("Unaccepted launch response:") && label.contains("component-instance-A")), "{case}");
        assert!(backend.transcript_calls.lock().expect("transcript calls").is_empty(), "{case}");
        // Restore current inputs, begin B, then publish a duplicate late result into A's own cell.
        node_by_author(&harness, REFRESH_MODELS_AUTHOR_ID).click_accesskit(); harness.run();
        let models = backend.models.lock().expect("model cells").last().expect("refresh").clone();
        *models.lock().expect("models") = Some(Ok(deferred_inventory(true)));
        harness.run(); harness.run();
        node_by_author(&harness, &session_selection_author_id("component-owner")).click_accesskit(); harness.run();
        node_by_author(&harness, LAUNCH_AUTHOR_ID).click_accesskit(); harness.run();
        let b = backend.launches.lock().expect("launch cells")[1].1.clone();
        *a.lock().expect("late A") = Some(Ok(OperatorChatLaunched {
            engine_profile: Some(profile.clone()), instance_id: "late-instance-A".to_owned(),
            run_id: "late-run-A".to_owned(), lane_id: "late-lane-A".to_owned(), history: None,
        }));
        harness.run(); harness.run();
        assert!(node_by_author(&harness, LAUNCH_AUTHOR_ID).accesskit_node().is_disabled());
        assert!(backend.transcript_calls.lock().expect("transcript calls").is_empty());
        *b.lock().expect("B") = Some(Ok(OperatorChatLaunched {
            engine_profile: Some(profile), instance_id: "component-instance-B".to_owned(),
            run_id: "component-run-B".to_owned(), lane_id: "component-lane-B".to_owned(), history: None,
        }));
        harness.run(); harness.run();
        assert_eq!(*backend.transcript_calls.lock().expect("transcript calls"), vec!["component-run-B".to_owned()]);
        assert!(!live_labels(&harness).iter().any(|label| label.contains("late-run-A")));
        // Registration keys survive removal of an earlier recovery entry.
        node_by_author(&harness, LAUNCH_AUTHOR_ID).click_accesskit(); harness.run();
        let c = backend.launches.lock().expect("launch cells")[2].1.clone();
        *c.lock().expect("C") = Some(Ok(OperatorChatLaunched {
            engine_profile: None, instance_id: "component-instance-C".to_owned(),
            run_id: "component-run-C".to_owned(), lane_id: "component-lane-C".to_owned(), history: None,
        }));
        harness.run(); harness.run();
        let c_dismiss = "operator-chat.launch-recovery.dismiss.2";
        assert!(live_author_ids(&harness).iter().any(|id| id == c_dismiss));
        node_by_author(&harness, "operator-chat.launch-recovery.dismiss.0").click_accesskit();
        harness.run(); harness.run();
        assert!(!live_author_ids(&harness).iter()
            .any(|id| id == "operator-chat.launch-recovery.dismiss.0"));
        assert!(live_author_ids(&harness).iter().any(|id| id == c_dismiss),
            "dismissing A must not rename C's automation target");
        node_by_author(&harness, c_dismiss).click_accesskit(); harness.run(); harness.run();
        assert!(!live_labels(&harness).iter().any(|label|
            label.contains("Unaccepted launch response:") && label.contains("component-instance-C")));
        assert_eq!(*backend.transcript_calls.lock().expect("transcript calls"),
            vec!["component-run-B".to_owned()]);
    }
}

/// Gives fixed cards and records what the pane asks and sends.
#[derive(Default)]
struct CardBackend {
    waiting: Mutex<Vec<serde_json::Value>>,
    /// `waiting` as it was read last.
    listed: Mutex<Option<Arc<WaitingPage>>>,
    /// The answer to the question for one item.
    whole: Mutex<Option<serde_json::Value>>,
    answer: Mutex<serde_json::Value>,
    /// The next answer is lost: `true` when the request itself arrived.
    lost: Mutex<Option<bool>>,
    earlier: Mutex<EarlierPage>,
    sent: Mutex<Vec<(WaitingAct, serde_json::Value)>>,
    read: Mutex<Vec<String>>,
}

impl WaitingList for CardBackend {
    fn waiting_work(&self) -> (Option<Arc<WaitingPage>>, bool) {
        (Some(self.listed.lock().unwrap().get_or_insert_with(|| page_of(&self.waiting.lock().unwrap())).clone()), false)
    }
    fn read_waiting_work_again(&self) {
        *self.listed.lock().unwrap() = None;
    }
}

fn page_of(waiting: &[serde_json::Value]) -> Arc<WaitingPage> {
    let page = serde_json::json!({"waiting": waiting, "unreadable": [], "next": null});
    Arc::new(serde_json::from_value(page).unwrap())
}

impl CardBackend {
    fn list(&self, waiting: Vec<serde_json::Value>) {
        *self.waiting.lock().unwrap() = waiting;
        self.read_waiting_work_again();
    }
}

impl OperatorChatBackend for CardBackend {
    fn fetch_models(&self, cell: ModelsCell) {
        *cell.lock().unwrap() = Some(Ok(OperatorChatModelInventory::default()));
    }
    fn record_selection(&self, _: OperatorChatLaunchSelection, _: Option<String>, _: SelectionCell) {}
    fn launch(&self, _: uuid::Uuid, _: OperatorChatLaunchSelection, _: &str, _: &str, _: &str, _: Option<&str>, _: LaunchCell) {}
    fn fetch_transcript(&self, run_id: &str, cell: TranscriptCell) {
        self.read.lock().unwrap().push(run_id.to_owned());
        *cell.lock().unwrap() = Some(Ok(Vec::new()));
    }
    fn fetch_waiting_work(&self, _: (String, String), cell: WaitingCell) {
        let whole = self.whole.lock().unwrap().iter().cloned().collect::<Vec<_>>();
        *cell.lock().unwrap() = Some(Ok(WaitingPage::clone(&page_of(&whole))));
    }
    fn answer_waiting_work(&self, act: WaitingAct, request: serde_json::Value, cell: WaitingAnswerCell) {
        let lost = self.lost.lock().unwrap().take();
        if lost != Some(false) {
            self.waiting.lock().unwrap().retain(|work| work["execution_id"] != request["execution_id"]);
        }
        self.sent.lock().unwrap().push((act, request));
        *cell.lock().unwrap() = Some(match lost {
            Some(_) => Err(WaitingFailure::Unclear),
            None => Ok(self.answer.lock().unwrap().clone()),
        });
    }
    fn fetch_earlier_work(&self, _: Option<EarlierNext>, cell: EarlierCell) {
        *cell.lock().unwrap() = Some(Ok(std::mem::take(&mut *self.earlier.lock().unwrap())));
    }
    fn routing_action(&self, _: OperatorChatRoutingAction, _: String, _: RoutingCell) {}
}

fn card(waits_for: &str, text: &str, shortened: bool, validator: serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "execution_id": "execution-1", "run_id": "run-1", "stage_id": "decision", "waits_for": waits_for,
        "revision": 1, "asked_at_utc": null, "lease_ends_at_utc": null, "lease_has_ended": false,
        "request": {"text": "Write a greeting.", "shortened": false, "characters": 17, "unreadable": null},
        "work": {"text": text, "shortened": shortened, "characters": text.len() + usize::from(shortened), "unreadable": null},
        "model": {"name": "Component model", "kind": "local", "provider": null},
        "candidate": if shortened { serde_json::Value::Null } else { serde_json::json!({"attempt": 1}) },
        "routing_request": {"execution_id": "execution-1"}, "validator": validator,
    })
}

fn card_harness(backend: &Arc<CardBackend>) -> Harness<'static, HandshakeApp> {
    let mut app = HandshakeApp::with_health(HealthDisplayState::Ok(HealthInfo {
        status: "ok".to_owned(), db_status: "ok".to_owned(), migration_version: Some(1),
    }));
    app.set_pane_factory(PaneType::OperatorChatLaunch,
        Box::new(OperatorChatLaunchPaneFactory::with_backend(backend.clone()).with_waiting_list(backend.clone())));
    let mut harness = Harness::builder()
        .with_size(egui::vec2(1280.0, 720.0))
        .build_state(|ctx, app: &mut HandshakeApp| app.ui(ctx), app);
    harness.run();
    node_by_author(&harness, "menu-run").click();
    harness.run();
    node_by_author(&harness, "menu.models.operator-chat").click();
    harness.run();
    harness.run_steps(3);
    harness
}

fn press(harness: &mut Harness<'_, HandshakeApp>, author_id: &str) {
    node_by_author(harness, author_id).click_accesskit();
    harness.run_steps(5);
}

fn text_of(harness: &Harness<'_, HandshakeApp>, author_id: &str) -> String {
    node_by_author(harness, author_id).accesskit_node().label().unwrap_or_default()
}

fn is_shown(harness: &Harness<'_, HandshakeApp>, author_id: &str) -> bool {
    live_author_ids(harness).iter().any(|id| id == author_id)
}

#[test]
fn waiting_work_is_approved_only_when_it_is_shown_whole() {
    let backend = Arc::new(CardBackend::default());
    let beginning = "a".repeat(20_000);
    backend.list(vec![card("operator", &beginning, true, serde_json::Value::Null)]);
    *backend.whole.lock().unwrap() = Some(card("operator", &format!("{beginning}b"), false, serde_json::Value::Null));
    *backend.answer.lock().unwrap() = serde_json::json!({"execution": {"status": "succeeded"}});
    let mut harness = card_harness(&backend);
    assert_eq!(text_of(&harness, WAITING_AUTHOR_ID), "This work waits for your approval.");
    assert!(!is_shown(&harness, WAITING_APPROVE_AUTHOR_ID), "only the beginning is on the screen");

    press(&mut harness, WAITING_WHOLE_AUTHOR_ID);
    press(&mut harness, "operator-chat.waiting.text.on");
    assert_eq!(text_of(&harness, WAITING_TEXT_AUTHOR_ID), "b", "the last part can be read");
    press(&mut harness, WAITING_APPROVE_AUTHOR_ID);
    assert_eq!(*backend.sent.lock().unwrap(), [(WaitingAct::Approve, serde_json::json!({
        "execution_id": "execution-1", "stage_id": "decision", "candidate": {"attempt": 1},
        "routing_request": {"execution_id": "execution-1"},
    }))]);
    assert_eq!(text_of(&harness, WAITING_TOLD_AUTHOR_ID),
        "\"Write a greeting.\": You approved the work. The run has ended successfully.");
    assert_eq!(text_of(&harness, WAITING_AUTHOR_ID), "Nothing waits for you.");

    // Stopped work can be read and ended, and is not counted as waiting.
    let mut stopped = card("operator", "Good night", false, serde_json::Value::Null);
    stopped["lease_has_ended"] = true.into();
    backend.list(vec![stopped]);
    let mut harness = card_harness(&backend);
    assert_eq!(text_of(&harness, WAITING_AUTHOR_ID), "Nothing waits for you.");
    assert!(text_of(&harness, WAITING_STOPPED_AUTHOR_ID).contains("can no longer be approved"));
    assert_eq!(text_of(&harness, WAITING_TEXT_AUTHOR_ID), "Good night");
    assert!(is_shown(&harness, WAITING_REFUSE_AUTHOR_ID) && !is_shown(&harness, WAITING_APPROVE_AUTHOR_ID));
    if picture(&mut harness, "operator-chat-stopped-run", WAITING_REFUSE_AUTHOR_ID) {
        press(&mut harness, WAITING_REFUSE_AUTHOR_ID);
        picture(&mut harness, "operator-chat-stopped-run-question", WAITING_REFUSE_CONFIRM_AUTHOR_ID);
    }

    // Refusing asks once more.
    backend.list(vec![card("operator", "Good evening", false, serde_json::Value::Null)]);
    *backend.answer.lock().unwrap() = serde_json::json!({"execution_id": "execution-1", "status": "cancelled"});
    let mut harness = card_harness(&backend);
    press(&mut harness, WAITING_REFUSE_AUTHOR_ID);
    assert_eq!(backend.sent.lock().unwrap().len(), 1, "nothing is sent before the second answer");
    press(&mut harness, WAITING_REFUSE_CONFIRM_AUTHOR_ID);
    assert_eq!(backend.sent.lock().unwrap()[1], (WaitingAct::Refuse, serde_json::json!({
        "execution_id": "execution-1", "reason": "refused in Operator Chat",
    })));
    assert_eq!(text_of(&harness, WAITING_TOLD_AUTHOR_ID), "\"Write a greeting.\": You ended the run.");
}

#[test]
fn other_work_never_takes_the_place_of_the_shown_work_by_itself() {
    let backend = Arc::new(CardBackend::default());
    let mut second = card("operator", "Good night", false, serde_json::Value::Null);
    second["execution_id"] = "execution-2".into();
    backend.list(vec![card("operator", "Good morning", false, serde_json::Value::Null), second]);
    let mut harness = card_harness(&backend);
    picture(&mut harness, "operator-chat-approve", WAITING_APPROVE_AUTHOR_ID);
    node_by_author(&harness, WAITING_APPROVE_AUTHOR_ID).scroll_to_me();
    harness.run_steps(5);
    let place = node_by_author(&harness, WAITING_APPROVE_AUTHOR_ID).rect().center();
    // The approval is stored, its answer is lost, and the work is gone from the list.
    *backend.lost.lock().unwrap() = Some(true);
    for _ in 0..2 {
        harness.drag_at(place);
        harness.drop_at(place);
        harness.run_steps(5);
    }
    assert_eq!(backend.sent.lock().unwrap().len(), 1, "the second click meets no work");
    assert_eq!(text_of(&harness, WAITING_NOTE_AUTHOR_ID),
        "\"Write a greeting.\": this work does not wait for an answer any more.");
    assert!(!is_shown(&harness, WAITING_TEXT_AUTHOR_ID));
    press(&mut harness, WAITING_SHOW_NEXT_AUTHOR_ID);
    assert_eq!(text_of(&harness, WAITING_TEXT_AUTHOR_ID), "Good night");
    assert!(is_shown(&harness, WAITING_APPROVE_AUTHOR_ID));
}

#[test]
fn the_second_half_of_a_double_click_approves_nothing() {
    let click_at = |harness: &mut Harness<'_, HandshakeApp>, place: egui::Pos2| {
        harness.drag_at(place);
        harness.drop_at(place);
        harness.run_steps(5);
    };
    let place_of = |harness: &mut Harness<'_, HandshakeApp>, author_id: &str| {
        node_by_author(harness, author_id).scroll_to_me();
        harness.run_steps(5);
        node_by_author(harness, author_id).rect().center()
    };
    let backend = Arc::new(CardBackend::default());
    let beginning = "a".repeat(20_000);
    backend.list(vec![card("operator", &beginning, true, serde_json::Value::Null)]);
    *backend.whole.lock().unwrap() = Some(card("operator", &format!("{beginning}b"), false, serde_json::Value::Null));
    let mut harness = card_harness(&backend);
    // All clicks from here on are one quick series, however long the frames of this test are.
    harness.ctx.options_mut(|options| options.input_options.max_double_click_delay = 1000.0);
    let place = place_of(&mut harness, WAITING_WHOLE_AUTHOR_ID);
    click_at(&mut harness, place);
    assert!(is_shown(&harness, WAITING_APPROVE_AUTHOR_ID), "the whole text has arrived");
    click_at(&mut harness, place);
    assert!(backend.sent.lock().unwrap().is_empty(), "a second click at the same place");

    // Whether "Approve" stands exactly there depends on the text and the font, so one more click goes straight to it.
    let place = place_of(&mut harness, WAITING_APPROVE_AUTHOR_ID);
    click_at(&mut harness, place);
    assert!(backend.sent.lock().unwrap().is_empty(), "a click of the same series on the button");
}

#[test]
fn a_review_is_started_with_the_points_of_the_person_and_its_recommendation_is_told() {
    let backend = Arc::new(CardBackend::default());
    for (recommendation, status, told) in [
        ("recommend_changes", "failed", "The validator did not accept the work. The run has ended.\nIt was read.\n- One point is open."),
        ("recommend_accept", "succeeded", "The validator accepted the work. The run has ended successfully.\nIt was read.\n- One point is open."),
    ] {
        let validator = serde_json::json!({
            "designation_ref": "eventledger://validator-designation/event-1", "state": "ready", "ends_at_utc": null,
            "model": {"name": "Component validator", "kind": "official_cli", "provider": null},
        });
        backend.list(vec![card("validator", "Good morning", false, validator)]);
        *backend.answer.lock().unwrap() = serde_json::json!({
            "execution": {"status": status}, "validator_runner": {"ended": true},
            "review": {"signed": true, "report": {
                "recommendation": recommendation, "summary": "It was read.",
                "findings": [{"code": "one", "severity": "concern", "location": null, "detail": "One point is open."}],
            }},
        });
        let mut harness = card_harness(&backend);
        assert_eq!(text_of(&harness, WAITING_AUTHOR_ID), "This work waits for the separate validator, not for you.");
        assert!(!is_shown(&harness, WAITING_APPROVE_AUTHOR_ID), "the person cannot approve in place of the validator");
        node_by_author(&harness, WAITING_CRITERIA_AUTHOR_ID).focus();
        harness.run();
        node_by_author(&harness, WAITING_CRITERIA_AUTHOR_ID).type_text("It is polite.\n\nIt is short.");
        harness.run();
        if status == "failed" {
            picture(&mut harness, "operator-chat-review", WAITING_REVIEW_AUTHOR_ID);
        }
        // The first answer is lost: only the same request can be sent, no new review.
        *backend.lost.lock().unwrap() = Some(false);
        press(&mut harness, WAITING_REVIEW_AUTHOR_ID);
        assert!(text_of(&harness, WAITING_TOLD_AUTHOR_ID).contains("It is not known whether this arrived."));
        assert!(!is_shown(&harness, WAITING_REVIEW_AUTHOR_ID), "a new operation id could lose a signed review");
        press(&mut harness, WAITING_SEND_AGAIN_AUTHOR_ID);
        assert_eq!(text_of(&harness, WAITING_TOLD_AUTHOR_ID), format!("\"Write a greeting.\": {told}"));
        if status == "failed" {
            picture(&mut harness, "operator-chat-review-not-accepted", WAITING_TOLD_AUTHOR_ID);
        }

        let mut sent = std::mem::take(&mut *backend.sent.lock().unwrap());
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0], sent[1]);
        let (act, mut request) = sent.remove(0);
        let operation = request.as_object_mut().unwrap().remove("operation_id").unwrap();
        assert_eq!(uuid::Uuid::parse_str(operation.as_str().unwrap()).unwrap().get_version_num(), 7);
        assert_eq!((act, request), (WaitingAct::Review, serde_json::json!({
            "execution_id": "execution-1", "stage_id": "decision",
            "designation_ref": "eventledger://validator-designation/event-1",
            "criteria": ["It is polite.", "It is short."],
        })));
    }
}

#[test]
fn earlier_chats_are_listed_and_one_is_read() {
    let backend = Arc::new(CardBackend::default());
    backend.earlier.lock().unwrap().chats = vec![serde_json::from_value(serde_json::json!({
        "run_id": "earlier-run", "started_at": "2026-12-23T10:00:00Z", "model": "Component model", "ended": "cut_off",
    })).unwrap()];
    let mut harness = card_harness(&backend);
    press(&mut harness, EARLIER_AUTHOR_ID);
    assert!(live_labels(&harness).iter().any(|label| label.ends_with(", Component model: cut off")));
    press(&mut harness, &earlier_read_author_id("earlier-run"));
    assert_eq!(*backend.read.lock().unwrap(), ["earlier-run"]);
}

#[test]
fn the_chosen_model_and_folder_are_there_at_the_next_start() {
    let profile = component_profile("local-model-1");
    let with_models = |local: Vec<OperatorChatModelRow>| Arc::new(RecordingBackend {
        inventory: Mutex::new(OperatorChatModelInventory {
            inventory_source: "operator_chat_backend".to_owned(),
            local,
            ..Default::default()
        }),
        run_id: "run-1".to_owned(),
        transcript: Vec::new(),
        selections: Mutex::new(Vec::new()),
        launches: Mutex::new(Vec::new()),
    });
    let row = OperatorChatModelRow {
        model_id: "local-model-1".to_owned(),
        engine_profile: Some(profile.clone()),
        display_name: "Local model".to_owned(),
        runtime_binding: "genie_x".to_owned(),
        ready: true,
        ..Default::default()
    };
    // What the stored layout brings back is put in place before the chat is opened.
    let open = |backend: &Arc<RecordingBackend>, stored: Option<&handshake_layout_snapshot::ViewState>| {
        let mut harness = Harness::builder()
            .build_state(|ctx, app: &mut HandshakeApp| app.ui(ctx), ok_app_with(Arc::clone(backend)));
        harness.run();
        if let Some(stored) = stored {
            handshake_native::person_view::restore(&harness.ctx, stored);
        }
        node_by_author(&harness, "menu-run").click();
        harness.run();
        node_by_author(&harness, "menu.models.operator-chat").click();
        harness.run();
        harness.run();
        node_by_author(&harness, REFRESH_MODELS_AUTHOR_ID).click_accesskit();
        harness.run();
        harness.run();
        harness
    };
    let value = |harness: &Harness<'_, HandshakeApp>, author_id: &str| {
        node_by_author(harness, author_id).accesskit_node().value().unwrap_or_default()
    };

    let mut first = open(&with_models(vec![row.clone()]), None);
    node_by_author(&first, &profile_selection_author_id(&profile)).click_accesskit();
    first.run();
    node_by_author(&first, FOLDER_PICKER_AUTHOR_ID).focus();
    first.run();
    node_by_author(&first, FOLDER_PICKER_AUTHOR_ID).type_text("D:/work/kept");
    first.run();
    let stored = handshake_native::person_view::current(&first.ctx);
    let chosen = "Local: Local model (profile component-local-model-1)";
    assert_eq!(value(&first, MODEL_PICKER_AUTHOR_ID), chosen);

    let second = open(&with_models(vec![row.clone()]), Some(&stored));
    assert_eq!(value(&second, FOLDER_PICKER_AUTHOR_ID), "D:/work/kept");
    assert_eq!(value(&second, MODEL_PICKER_AUTHOR_ID), chosen, "the chosen model is chosen again");

    let says_gone = |harness: &Harness<'_, HandshakeApp>| {
        live_labels(harness).iter().any(|label| label.contains("is not available any more"))
    };
    // A model that is not loaded yet stands in the list, but is not ready. The chat looks again by itself.
    for (early, refresh) in [(Vec::new(), true), (vec![OperatorChatModelRow { ready: false, ..row.clone() }], false)] {
        let backend = with_models(early);
        let mut third = open(&backend, Some(&stored));
        assert_eq!(value(&third, MODEL_PICKER_AUTHOR_ID), "", "a model that is gone is not chosen");
        assert!(says_gone(&third), "and the chat says so");

        backend.inventory.lock().unwrap().local = vec![row.clone()];
        if refresh {
            node_by_author(&third, REFRESH_MODELS_AUTHOR_ID).click_accesskit();
        } else {
            std::thread::sleep(std::time::Duration::from_millis(3_100));
        }
        third.run_steps(4);
        third.run();
        assert_eq!(value(&third, MODEL_PICKER_AUTHOR_ID), chosen, "a model that comes later is chosen again");
        assert!(!says_gone(&third));
    }

    // A cloud model comes back the same way.
    let cloud = || {
        let backend = with_models(vec![row.clone()]);
        backend.inventory.lock().unwrap().cloud_byok = vec![OperatorChatCloudRow {
            provider: "anthropic".to_owned(),
            model_id: "claude-sonnet-4".to_owned(),
            label: "Anthropic API key".to_owned(),
            status: "configured".to_owned(),
        }];
        backend
    };
    let mut first = open(&cloud(), Some(&stored));
    let author_id = model_selection_author_id("cloud", Some("anthropic"), "claude-sonnet-4");
    node_by_author(&first, &author_id).click_accesskit();
    first.run();
    first.run();
    let chosen = value(&first, MODEL_PICKER_AUTHOR_ID);
    assert!(chosen.contains("claude-sonnet-4"), "{chosen}");
    let stored = handshake_native::person_view::current(&first.ctx);
    let second = open(&cloud(), Some(&stored));
    assert_eq!(value(&second, MODEL_PICKER_AUTHOR_ID), chosen);
    assert_eq!(value(&second, FOLDER_PICKER_AUTHOR_ID), "D:/work/kept");
}
