---
file_id: model-manual
file_kind: ModelManual
updated_at: "2026-05-18T00:00:00Z"
manual_version: "1.7.0"
---

# ModelManual

This legacy ModelManual projection is a compatibility artifact. UserManual is canonical.

<topic id="feature-local-account" status="current" version="1.7.0" summary="Local account">

## Feature Group: Local account

ID: `local_account`

Explicit installation Owner setup, password login and private resource access.

Commands:
- `local_account_authority`

</topic>

<topic id="feature-hbr-process-diagnostics" status="current" version="1.7.0" summary="HBR, Process Ledger, And Diagnostics">

## Feature Group: HBR, Process Ledger, And Diagnostics

ID: `hbr_process_diagnostics`

Build-rule enforcement, typed violation receipts, process lifecycle evidence, and no-context diagnostics entrypoints.

Commands:
- `model_manual_get`
- `model_manual_list_commands`
- `model_manual_search`
- `hbr_violation_emit`
- `hbr_matrix_check`
- `hbr_validator_scan`
- `process_ledger_writer`
- `process_ledger_overflow_event`
- `process_ledger_reclaim`
- `process_ledger_staleness_reclaim`
- `diagnostics_capture_headless`
- `visual_debug_dom_snapshot`
- `visual_debug_console_stream_start`
- `visual_debug_console_stream_stop`
- `backend_inspector_read`
- `kernel_inspector_port`
- `kernel_inspector_list_sessions`
- `kernel_inspector_session_state`
- `kernel_inspector_event_ledger_tail`
- `kernel_inspector_process_ledger_active`
- `kernel_inspector_trace_projection`
- `kernel_inspector_loaded_models`
- `inspector_replay_drive`

</topic>

<topic id="feature-sandbox" status="current" version="1.7.0" summary="Sandbox">

## Feature Group: Sandbox

ID: `sandbox`

KERNEL-004 sandbox adapter surfaces for boxed model-written code and validation runners.

Commands:
- `sandbox_adapter_run`
- `sandbox_adapter_health`

</topic>

<topic id="feature-model-runtime" status="current" version="1.7.0" summary="Model Runtime">

## Feature Group: Model Runtime

ID: `model_runtime`

Local model registration, generation, LoRA hot-swap, KV cache controls, and inference-lab technique switches.

Commands:
- `model_runtime_generate`
- `model_runtime_register_model`
- `inference_lab_apply_technique`

</topic>

<topic id="feature-memory-self-improvement" status="current" version="1.7.0" summary="Memory And Self Improvement">

## Feature Group: Memory And Self Improvement

ID: `memory_self_improvement`

Memory capsule retrieval, distillation candidates, and bounded self-improvement loop controls.

Commands:
- `memory_capsule_build`
- `memory_calibration_snapshot`
- `self_improvement_run_iteration`
- `distillation_candidate_review`

</topic>

<topic id="feature-atelier-character-core" status="current" version="1.7.0" summary="Atelier Character Identity And Sheets">

## Feature Group: Atelier Character Identity And Sheets

ID: `atelier_character_core`

Character identity (stable public_id vs internal_id) and append-only character-sheet versions and history. (MT-052)

Commands:
- `atelier_create_character`
- `atelier_append_sheet_version`
- `atelier_sheet_version_history`

</topic>

<topic id="feature-atelier-media-intake" status="current" version="1.7.0" summary="Atelier Media Library And Intake Review">

## Feature Group: Atelier Media Library And Intake Review

ID: `atelier_media_intake`

Media identity with content-hash dedup, intake batches and lane classification. (MT-053)

Commands:
- `atelier_materialize_media_asset`
- `atelier_open_intake_batch`
- `atelier_add_intake_item`
- `atelier_list_intake_batch_items`
- `atelier_apply_intake_classification`

</topic>

<topic id="feature-atelier-collections-contact-sheets" status="current" version="1.7.0" summary="Atelier Collections And Contact Sheets">

## Feature Group: Atelier Collections And Contact Sheets

ID: `atelier_collections_contact_sheets`

Named ordered image collections and contact sheets. This manual lists no single command for them; the user manual describes the CastKit album and contact-sheet screens. (MT-054)

Commands:

</topic>

<topic id="feature-atelier-search-tags-similarity" status="current" version="1.7.0" summary="Atelier Similarity">

## Feature Group: Atelier Similarity

ID: `atelier_search_tags_similarity`

Perceptual-hash similarity search over stored pictures. (MT-058)

Commands:
- `atelier_find_similar_assets`

</topic>

<topic id="feature-atelier-exports" status="current" version="1.7.0" summary="Atelier Exports And Backup">

## Feature Group: Atelier Exports And Backup

ID: `atelier_exports`

No export or backup command is left in this manual. (MT-059, MT-073, MT-074, MT-075)

Commands:

</topic>

<topic id="feature-atelier-pose-context-and-rig" status="current" version="1.7.0" summary="Atelier Pose Rigs">

## Feature Group: Atelier Pose Rigs

ID: `atelier_pose_context_and_rig`

Read one stored OpenPose rig with its keypoints. (MT-122)

Commands:
- `atelier_get_pose_rig`

</topic>

<topic id="feature-atelier-pose-comfy-deferred-boundaries" status="current" version="1.7.0" summary="Atelier Pose/ComfyUI Deferred Boundaries And Adapters">

## Feature Group: Atelier Pose/ComfyUI Deferred Boundaries And Adapters

ID: `atelier_pose_comfy_deferred_boundaries`

No bridge, URL image import or calibration command is left in this manual. (MT-125)

Commands:

</topic>

<topic id="feature-diagnostics-source-evidence-matrix" status="current" version="1.7.0" summary="Diagnostics Source Evidence And Status Matrix">

## Feature Group: Diagnostics Source Evidence And Status Matrix

ID: `diagnostics_source_evidence_matrix`

Source/evidence matrix tying each automation manual surface to a real backend command map, sessions, leases, visual capture, local LLM, AI tagging, and build/release diagnostics, so a no-context model can see which surface is Wired vs Planned and where its evidence comes from. (MT-132)

Commands:
- `diagnostics_source_evidence_matrix`
- `kernel_action_catalog_view`
- `kernel_inspector_list_sessions`
- `kernel_inspector_loaded_models`
- `diagnostics_problem_store_query`

</topic>

<topic id="feature-diagnostics-no-context-manual-structure" status="current" version="1.7.0" summary="No-Context Model Manual Structure">

## Feature Group: No-Context Model Manual Structure

ID: `diagnostics_no_context_manual_structure`

The built-in ModelManual skeleton itself: typed feature groups, command references, safety constraints, and workflows, retrievable through the wired kernel.model_manual.* IPC bridge plus the catalog-governed manual section edit path, so a no-context model can read and navigate the manual without chat history. (MT-135)

Commands:
- `model_manual_get`
- `model_manual_list_commands`
- `model_manual_search`
- `kernel_model_manual_update_section`

</topic>

<topic id="feature-diagnostics-gui-verification-checklist" status="current" version="1.7.0" summary="GUI Verification Checklist">

## Feature Group: GUI Verification Checklist

ID: `diagnostics_gui_verification_checklist`

Model-visible GUI verification surface: DOM snapshots and stable element ids, console/exception streams, and product screenshot capture, covering readability, control discoverability, navigation coherence, no-overlap layout, responsive layout, visible state, and stable identifiers. (MT-159)

Commands:
- `visual_debug_dom_snapshot`
- `visual_debug_console_stream_start`
- `visual_debug_console_stream_stop`
- `kernel_product_screenshot_capture_execute`
- `kernel_visual_debugging_loop_project`

</topic>

<topic id="feature-diagnostics-build-rules-read-evidence" status="current" version="1.7.0" summary="Build Rules Read Evidence">

## Feature Group: Build Rules Read Evidence

ID: `diagnostics_build_rules_read_evidence`

The HBR build-rule gate as model-visible read/acknowledge evidence before build/test/release work: the typed handoff gate, the HBR matrix and validator-scan checks, and typed violation receipts a model must read and clear before closure. (MT-164)

Commands:
- `diagnostics_hbr_handoff_gate_evaluate`
- `hbr_matrix_check`
- `hbr_validator_scan`
- `hbr_violation_emit`

</topic>

<topic id="feature-diagnostics-integration-smoke-path" status="current" version="1.7.0" summary="Diagnostics Integration Smoke Path">

## Feature Group: Diagnostics Integration Smoke Path

ID: `diagnostics_integration_smoke_path`

One end-to-end no-context model operation path: claim a lease, read session state, run a catalog command through the inspector replay-drive seam, capture a visual snapshot, and confirm release. (MT-181)

Commands:
- `kernel_role_mailbox_claim_lease_project`
- `kernel_inspector_session_state`
- `inspector_replay_drive`
- `kernel_inspector_event_ledger_tail`

</topic>

<topic id="feature-diagnostics-red-team-drift-guards" status="current" version="1.7.0" summary="Diagnostics Red-Team Manual Visual And Command Drift Guards">

## Feature Group: Diagnostics Red-Team Manual Visual And Command Drift Guards

ID: `diagnostics_red_team_drift_guards`

Negative checks that turn manual-command drift and visual-loop drift risks into focused guards: the action-catalog command map and the visual debugging loop drift/steering surface. (MT-183)

Commands:
- `kernel_action_catalog_view`
- `kernel_visual_debugging_loop_project`

</topic>

<topic id="feature-diagnostics-core-row-merge" status="current" version="1.7.0" summary="Atelier Core Commands">

## Feature Group: Atelier Core Commands

ID: `diagnostics_core_row_merge`

The atelier Core/Data commands a model needs first: create a character and store a picture. (MT-185)

Commands:
- `atelier_create_character`
- `atelier_materialize_media_asset`

</topic>

<topic id="feature-diagnostics-owned-row-merge" status="current" version="1.7.0" summary="Diagnostics Commands">

## Feature Group: Diagnostics Commands

ID: `diagnostics_owned_row_merge`

The Diagnostics commands: the diagnostics problem store, the action catalog command map and inspector state reads. (MT-187)

Commands:
- `diagnostics_problem_store_query`
- `kernel_action_catalog_view`
- `kernel_inspector_session_state`

</topic>

<topic id="feature-knowledge-rich-documents" status="current" version="1.7.0" summary="Rich Document Authority (Editor Backend)">

## Feature Group: Rich Document Authority (Editor Backend)

ID: `knowledge_rich_documents`

The RichDocument authority model behind the editor/Loom: create, load (with the typed block tree), and optimistic-concurrency save of a structured ProseMirror document against knowledge_rich_documents (embedded SurrealDB + EventLedger, never the legacy documents/blocks surface, never a markdown vault). Plus revision history, markdown/HTML/text/wiki-Loom/context-bundle projections (regenerable, never authority), typed embed references + the broken-embed repair queue, and document backlinks with stable relationship ids. Every write is gated by the server-enforced permission boundary and leaves a save receipt. (MT-145..MT-160)

Commands:
- `knowledge_document_create`
- `knowledge_document_load`
- `knowledge_document_save`
- `knowledge_document_blocks`
- `knowledge_document_history`
- `knowledge_document_projection`
- `knowledge_document_import`
- `knowledge_document_embeds`
- `knowledge_document_embed_repair`
- `knowledge_document_backlinks`

</topic>

<topic id="command-local-account-authority" status="wired" version="1.7.0" summary="local_account_authority">

## Command: local_account_authority

ID: `local_account_authority`

Status: `wired`

Description: HTTP routes in src/api/authority.rs: GET/POST /authority/setup, POST /authority/login, GET/POST /authority/session, POST /authority/logout. These are HTTP endpoints, not IPC commands.

Expected input: A live native channel in x-hsk-channel-binding-token. Setup/login accept account_name and password (12–1024 UTF-8 bytes). Login returns a one-use token; POST /authority/session exchanges its token and account/principal/access-space ids. Protected requests additionally carry the separate x-hsk-session-token.

Expected output: Explicit setup status, one-use login credential, authenticated session, current account identity or logout acknowledgment. Session secrets remain in the OS-bound vault; passwords and bearer values must never enter diagnostics.

Schema fields:
- account_id
- principal_id
- session_id
- access_space_id

Common errors:
- HSK-403-PROTECTED-RESOURCE is intentionally constant for rejected authentication or resource access
- OS-bound vault unavailable
- Owner setup already completed

Recovery steps:
- Check GET /authority/session to distinguish a rejected session from a denied resource; a resource403 alone does not imply logout
- Use the native Local account controls to log in again; do not substitute the native channel token for an account session
- Create a newly owned workspace; legacy ownerless data is never automatically claimed


</topic>

<topic id="command-model-manual-get" status="wired" version="1.7.0" summary="model_manual_get">

## Command: model_manual_get

ID: `model_manual_get`

Status: `wired`

IPC channel: `kernel.model_manual.get`

Tauri command: `model_manual_get`

Description: Return the full typed ModelManual manifest as JSON for an in-app or no-context model reader.

Expected input: No input.

Expected output: Manual JSON containing version, feature groups, command references, safety constraints, and workflows.

Schema fields:
- version
- feature_groups
- command_reference
- safety_constraints
- workflows

Common errors:
- IPC bridge not registered
- manual projection consumer expects stale field names

Recovery steps:
- Check MANUAL_VERSION and the MT-013 IPC bridge registration
- Use model_manual_list_commands to inspect the current command index


</topic>

<topic id="command-model-manual-list-commands" status="wired" version="1.7.0" summary="model_manual_list_commands">

## Command: model_manual_list_commands

ID: `model_manual_list_commands`

Status: `wired`

IPC channel: `kernel.model_manual.list_commands`

Tauri command: `model_manual_list_commands`

Description: Return the command reference index without the long workflow and recovery text.

Expected input: No input.

Expected output: CommandReference summary rows keyed by stable command id.

Schema fields:
- id
- name
- status
- ipc_channel
- tauri_command

Common errors:
- Command id not found in a feature group

Recovery steps:
- Run model_manual_tests to verify feature group references resolve


</topic>

<topic id="command-model-manual-search" status="wired" version="1.7.0" summary="model_manual_search">

## Command: model_manual_search

ID: `model_manual_search`

Status: `wired`

IPC channel: `kernel.model_manual.search`

Tauri command: `model_manual_search`

Description: Search command, workflow, safety, and feature group text by substring.

Expected input: A non-empty query string.

Expected output: Search results referencing command ids, workflow ids, and safety constraint ids.

Schema fields:
- query
- results
- command_id
- workflow_id

Common errors:
- Empty query
- manual data not loaded through the IPC bridge

Recovery steps:
- Call model_manual_get for the full manifest
- Retry with a concrete command, workflow, or HBR id


</topic>

<topic id="command-hbr-violation-emit" status="wired" version="1.7.0" summary="hbr_violation_emit">

## Command: hbr_violation_emit

ID: `hbr_violation_emit`

Status: `wired`

CLI flag: `--self-test`

Description: Emit or validate canonical HBR_VIOLATION JSONL receipts for build-time and handoff-time routing.

Expected input: An HBR_VIOLATION object or self-test flag.

Expected output: Sorted-key UTF-8 JSONL receipt with a UUID v7 receipt_uuid.

Schema fields:
- receipt_kind
- schema_version
- receipt_uuid
- hbr_id
- wp_id
- violation_class

Common errors:
- Unknown violation_class
- receipt_uuid is not UUID v7
- freeform notes used as routing data

Recovery steps:
- Validate against hbr-violation.schema.json
- Rebuild the receipt from typed HBR fields instead of notes text


</topic>

<topic id="command-hbr-matrix-check" status="wired" version="1.7.0" summary="hbr_matrix_check">

## Command: hbr_matrix_check

ID: `hbr_matrix_check`

Status: `wired`

CLI flag: `--all-packets`

Description: Verify PACKET_ACCEPTANCE_MATRIX HBR rows block PASS closure when any row remains PENDING, STEER, or BLOCKED.

Expected input: A packet path or all-packets mode.

Expected output: Exit 0 on pass; JSONL failures on matrix violations.

Schema fields:
- acceptance_matrix
- hbr
- hbr_not_applicable
- evidence_pointer
- validator_verdict

Common errors:
- PROVED row has no evidence_pointer
- NOT_APPLICABLE row lacks a ledger reason

Recovery steps:
- Hydrate the matrix from HANDSHAKE_BUILD_RULES
- Attach runnable evidence or not-applicable reasons


</topic>

<topic id="command-hbr-validator-scan" status="wired" version="1.7.0" summary="hbr_validator_scan">

## Command: hbr_validator_scan

ID: `hbr_validator_scan`

Status: `wired`

CLI flag: `--packet`

Description: Resolve PROVED HBR evidence pointers to tests, receipts, artifacts, or EventLedger rows.

Expected input: A work-packet JSON file with HBR matrix rows.

Expected output: Exit 0 when PROVED evidence resolves; downgraded STEER rows written atomically otherwise.

Schema fields:
- evidence_pointer
- hbr_evidence_results
- hbr_event_ledger

Common errors:
- Unknown evidence URI scheme
- test evidence has no recorded PASS result

Recovery steps:
- Use test://, receipt://, artifact://, or event:// pointers
- Record the passing proof result before claiming PROVED


</topic>

<topic id="command-process-ledger-writer" status="wired" version="1.7.0" summary="process_ledger_writer">

## Command: process_ledger_writer

ID: `process_ledger_writer`

Status: `wired`

Description: Append START and STOP process lifecycle events through the bounded ProcessOwnershipLedger writer.

Expected input: Typed ProcessStart and ProcessStop records from model engines, sandbox containers, workers, plugins, or helper subprocesses.

Expected output: Embedded SurrealDB kernel_process_lifecycle rows with UUID v7 process_uuid values and matched lifecycle timestamps.

Schema fields:
- process_uuid
- engine_kind
- started_at
- stopped_at
- exit_code
- owner_role
- owner_wp

Common errors:
- Writer channel saturated
- STOP arrives after START overflow
- Embedded lifecycle schema missing

Recovery steps:
- Inspect FR_EVT_LEDGER_OVERFLOW events
- Use the STOP upsert path to preserve termination evidence
- Verify the embedded SurrealDB lifecycle schema bootstrap


</topic>

<topic id="command-process-ledger-overflow-event" status="wired" version="1.7.0" summary="process_ledger_overflow_event">

## Command: process_ledger_overflow_event

ID: `process_ledger_overflow_event`

Status: `wired`

Description: Emit typed FR_EVT_LEDGER_OVERFLOW EventLedger rows when the process lifecycle writer channel saturates.

Expected input: A dropped LedgerEvent sampled from a full bounded channel.

Expected output: FR_EVT_LEDGER_OVERFLOW NewKernelEvent payload with overflow count, configured capacity, dropped event kind, and sampled lifecycle payload.

Schema fields:
- event_type
- overflow_count
- capacity
- dropped_event_kind
- sampled_event_payload

Common errors:
- Overflow sink unavailable
- sampled payload lacks process_uuid
- degraded flag not cleared after drain

Recovery steps:
- Verify the overflow sink records the event before returning Ok
- Drain queued lifecycle events
- Confirm process_ledger::is_degraded() returns false after a successful drain


</topic>

<topic id="command-process-ledger-reclaim" status="wired" version="1.7.0" summary="process_ledger_reclaim">

## Command: process_ledger_reclaim

ID: `process_ledger_reclaim`

Status: `wired`

Description: Reclaim open process lifecycle rows on session close, failure, staleness, or operator cancel.

Expected input: A session id and ReclaimTrigger value: close, failure, stale, or operator_cancel.

Expected output: ReclaimReport only after every owned process cleanup succeeds and each exact SurrealDB STOP is durably persisted with exit_code -1; otherwise reclaim fails loud and leaves any surviving process non-terminal for retry.

Schema fields:
- session_id
- trigger
- processes_reclaimed
- kill_result
- total_duration_ms

Common errors:
- SandboxKill binding missing
- external cleanup failed and the owned process survived
- durable cleanup marker or exact STOP persistence failed

Recovery steps:
- Treat every kill error as failed reclaim; fix the sandbox adapter or external process state before retrying
- Verify a surviving process remains non-terminal and its exact reclaim claim was released
- Inspect the owner-qualified reclaim marker and await the direct SurrealDB STOP write before accepting success


</topic>

<topic id="command-process-ledger-staleness-reclaim" status="wired" version="1.7.0" summary="process_ledger_staleness_reclaim">

## Command: process_ledger_staleness_reclaim

ID: `process_ledger_staleness_reclaim`

Status: `wired`

Description: Run the background staleness reclaim loop with a configurable heartbeat TTL and scan interval.

Expected input: StalenessReclaimConfig plus a stale-session source.

Expected output: Background task that calls process_ledger_reclaim with trigger stale for each stale session.

Schema fields:
- ttl
- scan_interval
- stale_sessions
- trigger

Common errors:
- TTL configured as zero
- scan interval configured as zero
- stale source fails

Recovery steps:
- Use the 5 minute default TTL when unset
- Use the 30 second default scan interval when unset
- Keep stale-source failures isolated to the current scan tick


</topic>

<topic id="command-diagnostics-capture-headless" status="planned" version="1.7.0" summary="diagnostics_capture_headless">

## Command: diagnostics_capture_headless

ID: `diagnostics_capture_headless`

Status: `planned`

IPC channel: `kernel.diagnostics.capture`

Tauri command: `diagnostics_capture_headless`

Description: Capture GUI state, screenshots, console events, and network events without stealing operator focus.

Expected input: A target route, viewport, and optional selector.

Expected output: Diagnostic capture artifact references and replay metadata.

Schema fields:
- viewport
- selector
- screenshot_ref
- console_events
- network_events

Common errors:
- Target route not mounted
- foreground window requested during model-driven testing

Recovery steps:
- Use hidden-window/headless mode
- Open the diagnostics panel replay for the failed step


</topic>

<topic id="command-visual-debug-dom-snapshot" status="wired" version="1.7.0" summary="kernel_visual_debug_dom_snapshot">

## Command: kernel_visual_debug_dom_snapshot

ID: `visual_debug_dom_snapshot`

Status: `wired`

IPC channel: `kernel.visual_debug.dom_snapshot`

Tauri command: `kernel_visual_debug_dom_snapshot`

Description: Return a CDP DOM.getDocument or selector-scoped DOM.describeNode snapshot for diagnostics without foreground interaction.

Expected input: DomScope JSON: { kind: 'full' } or { kind: 'selector', selector: '<css selector>' }.

Expected output: DomTree JSON with owned nodes, attributes, children, and stable_element_id populated only from data-testid.

Schema fields:
- kind
- selector
- root
- node_id
- node_name
- attributes
- children
- stable_element_id

Common errors:
- WebView2 CDP port unavailable
- selector did not match any element
- CDP DOM response omitted node data

Recovery steps:
- Check kernel_visual_debug_launch_config for the active CDP port
- Retry with a data-testid selector from the current route
- Use the screenshot command to confirm the renderer loaded before snapshotting


</topic>

<topic id="command-visual-debug-console-stream-start" status="wired" version="1.7.0" summary="kernel_visual_debug_console_stream_start">

## Command: kernel_visual_debug_console_stream_start

ID: `visual_debug_console_stream_start`

Status: `wired`

IPC channel: `kernel.visual_debug.console_stream.start`

Tauri command: `kernel_visual_debug_console_stream_start`

Description: Start a WebView2 CDP Runtime console/exception stream and emit console_event payloads to the diagnostics panel.

Expected input: ConsoleScope JSON: { kind: 'all' }.

Expected output: Object containing a UUID v7 stream_id; subsequent console_event payloads contain stream_id, kind, message, timestamp, and optional stack.

Schema fields:
- stream_id
- kind
- level
- message
- timestamp
- stack

Common errors:
- WebView2 CDP port unavailable
- CDP Runtime.enable failed
- diagnostics event listener not registered

Recovery steps:
- Check kernel_visual_debug_launch_config for the active CDP port
- Restart the stream and subscribe to console_event before injecting diagnostics actions


</topic>

<topic id="command-visual-debug-console-stream-stop" status="wired" version="1.7.0" summary="kernel_visual_debug_console_stream_stop">

## Command: kernel_visual_debug_console_stream_stop

ID: `visual_debug_console_stream_stop`

Status: `wired`

IPC channel: `kernel.visual_debug.console_stream.stop`

Tauri command: `kernel_visual_debug_console_stream_stop`

Description: Stop a running WebView2 CDP Runtime console/exception stream and unregister its in-memory task handle.

Expected input: The stream_id returned by kernel_visual_debug_console_stream_start.

Expected output: Object with stopped flag indicating whether a matching stream was found and aborted.

Schema fields:
- stream_id
- stopped

Common errors:
- Unknown stream_id
- stream already stopped
- console stream registry unavailable

Recovery steps:
- Treat false stopped as idempotent cleanup
- Start a fresh stream before the next visual diagnostics capture


</topic>

<topic id="command-backend-inspector-read" status="planned" version="1.7.0" summary="backend_inspector_read">

## Command: backend_inspector_read

ID: `backend_inspector_read`

Status: `planned`

IPC channel: `kernel.inspector.read`

Tauri command: `backend_inspector_read`

Description: Read structured backend state for model navigation without screen scraping.

Expected input: An inspector surface id and optional selector.

Expected output: Structured state snapshot with stable ids and trace references.

Schema fields:
- surface
- selector
- state_snapshot
- trace_id

Common errors:
- Unknown inspector surface
- state snapshot exceeds configured budget

Recovery steps:
- List available inspector surfaces
- Narrow the selector before retrying


</topic>

<topic id="command-kernel-inspector-port" status="wired" version="1.7.0" summary="kernel_inspector_port">

## Command: kernel_inspector_port

ID: `kernel_inspector_port`

Status: `wired`

IPC channel: `kernel.inspector.port`

Tauri command: `kernel_inspector_port`

Description: Return the optional local inspector HTTP port exposed to diagnostics tooling.

Expected input: No input.

Expected output: InspectorReadV1-adjacent port response: the current random local inspector port, or null when the HTTP inspector is not running.

Schema fields:
- port

Common errors:
- Inspector port state is not registered
- inspector port state mutex poisoned

Recovery steps:
- Verify Tauri Builder manages InspectorPortState
- Fall back to in-process kernel.inspector.* IPC commands when no port is running


</topic>

<topic id="command-kernel-inspector-list-sessions" status="wired" version="1.7.0" summary="kernel_inspector_list_sessions">

## Command: kernel_inspector_list_sessions

ID: `kernel_inspector_list_sessions`

Status: `wired`

IPC channel: `kernel.inspector.list_sessions`

Tauri command: `kernel_inspector_list_sessions`

Description: Read all visible inspector sessions through the in-process InspectorReadV1 trait.

Expected input: No input.

Expected output: InspectorReadV1 SessionSummary rows serialized for Diagnostics-panel navigation.

Schema fields:
- id
- state
- model_id
- active_process_count

Common errors:
- InspectorReadV1 state is not registered
- session list is empty before a governed run starts

Recovery steps:
- Verify Tauri Builder manages Arc<dyn InspectorReadV1>
- Start or resume a governed session before expecting active rows


</topic>

<topic id="command-kernel-inspector-session-state" status="wired" version="1.7.0" summary="kernel_inspector_session_state">

## Command: kernel_inspector_session_state

ID: `kernel_inspector_session_state`

Status: `wired`

IPC channel: `kernel.inspector.session_state`

Tauri command: `kernel_inspector_session_state`

Description: Read a single session state by SessionId through the in-process InspectorReadV1 trait.

Expected input: A SessionId for the governed model session.

Expected output: InspectorReadV1 SessionStateRead JSON or null when the session is unknown.

Schema fields:
- session_id
- id
- state
- latest_event_id
- active_process_count

Common errors:
- Unknown session_id
- InspectorReadV1 state is not registered

Recovery steps:
- Call kernel_inspector_list_sessions to discover valid ids
- Confirm the diagnostics panel is attached to the current app process


</topic>

<topic id="command-kernel-inspector-event-ledger-tail" status="wired" version="1.7.0" summary="kernel_inspector_event_ledger_tail">

## Command: kernel_inspector_event_ledger_tail

ID: `kernel_inspector_event_ledger_tail`

Status: `wired`

IPC channel: `kernel.inspector.event_ledger_tail`

Tauri command: `kernel_inspector_event_ledger_tail`

Description: Read the newest EventLedger rows through the in-process InspectorReadV1 trait without using the HTTP server.

Expected input: A non-negative tail limit n.

Expected output: InspectorReadV1 EventLedgerRow JSON ordered by the reader implementation's tail semantics.

Schema fields:
- n
- event_id
- event_type
- event_sequence
- created_at_utc
- payload_hash
- payload

Common errors:
- Tail limit is too small to include the needed event
- InspectorReadV1 state is not registered

Recovery steps:
- Increase n for the diagnostic query
- Use kernel_inspector_trace_projection for session-scoped reconstruction


</topic>

<topic id="command-kernel-inspector-process-ledger-active" status="wired" version="1.7.0" summary="kernel_inspector_process_ledger_active">

## Command: kernel_inspector_process_ledger_active

ID: `kernel_inspector_process_ledger_active`

Status: `wired`

IPC channel: `kernel.inspector.process_ledger_active`

Tauri command: `kernel_inspector_process_ledger_active`

Description: Read active process ownership rows through the in-process InspectorReadV1 trait.

Expected input: No input.

Expected output: InspectorReadV1 ProcessRow JSON for currently running owned processes.

Schema fields:
- process_uuid
- session_id
- engine_kind
- status

Common errors:
- No active processes
- process ledger writer has not emitted START evidence

Recovery steps:
- Inspect session state and EventLedger tail
- Use process reclaim surfaces if stale process rows remain


</topic>

<topic id="command-kernel-inspector-trace-projection" status="wired" version="1.7.0" summary="kernel_inspector_trace_projection">

## Command: kernel_inspector_trace_projection

ID: `kernel_inspector_trace_projection`

Status: `wired`

IPC channel: `kernel.inspector.trace_projection`

Tauri command: `kernel_inspector_trace_projection`

Description: Read the HBR-VIS-004 session TraceProjection through the in-process InspectorReadV1 trait.

Expected input: A SessionId for the governed model session.

Expected output: InspectorReadV1 TraceProjection JSON or null when the session has no durable trace events.

Schema fields:
- session_id
- opened_at
- closed_at
- what_task
- what_context
- what_returns
- what_tool_calls
- what_artifacts
- what_validation
- what_promotion

Common errors:
- Unknown session_id
- session has no durable EventLedger rows

Recovery steps:
- Call kernel_inspector_event_ledger_tail to confirm events exist
- Use the HTTP /inspector/v1/trace/{session_id} route only when in-process IPC is unavailable


</topic>

<topic id="command-kernel-inspector-loaded-models" status="wired" version="1.7.0" summary="kernel_inspector_loaded_models">

## Command: kernel_inspector_loaded_models

ID: `kernel_inspector_loaded_models`

Status: `wired`

IPC channel: `kernel.inspector.loaded_models`

Tauri command: `kernel_inspector_loaded_models`

Description: Read loaded model rows through the in-process InspectorReadV1 trait.

Expected input: No input.

Expected output: InspectorReadV1 ModelLoadedRow JSON for local or registered model adapters.

Schema fields:
- model_id
- adapter_id
- process_uuid
- loaded_at_utc

Common errors:
- No model is loaded
- model runtime has not registered an adapter row

Recovery steps:
- Register or load a model before expecting rows
- Inspect process ledger rows for the backing model process


</topic>

<topic id="command-inspector-replay-drive" status="wired" version="1.7.0" summary="inspector_replay_drive">

## Command: inspector_replay_drive

ID: `inspector_replay_drive`

Status: `wired`

IPC channel: `/inspector/v1/replay-drive`

Description: POST the only inspector-plane mutation path through KernelActionCatalogV1 plus a verified WriteBoxV1 envelope.

Expected input: JSON body with exactly action_id and envelope. Any extra or missing top-level field is a forbidden parallel-mutation attempt.

Expected output: ReplayDriveResponse with dispatched status, write_box_id, result_schema_id, and INSPECTOR_REPLAY_DRIVE EventLedger receipt metadata.

Schema fields:
- action_id
- envelope
- schema_id
- signer
- signature
- write_box
- event_type

Common errors:
- Malformed JSON
- forbidden body shape
- invalid WriteBoxV1 envelope signature
- unknown KernelActionCatalogV1 action_id

Recovery steps:
- Send only { action_id, envelope }
- Regenerate the envelope signature from the WriteBoxV1 payload
- Check the action catalog before retrying


</topic>

<topic id="command-sandbox-adapter-run" status="planned" version="1.7.0" summary="sandbox_adapter_run">

## Command: sandbox_adapter_run

ID: `sandbox_adapter_run`

Status: `planned`

IPC channel: `kernel.sandbox.run`

Tauri command: `sandbox_adapter_run`

Description: Run model-written code or validation work inside the selected SandboxAdapter.

Expected input: Adapter id, workspace ref, command descriptor, and ownership context.

Expected output: Sandbox run result with process ledger references and denial evidence when blocked.

Schema fields:
- adapter_id
- workspace_ref
- command_descriptor
- process_uuid

Common errors:
- Adapter unavailable
- command descriptor requests undeclared filesystem or network access

Recovery steps:
- Check sandbox_adapter_health
- Repair the command descriptor allowlist and retry


</topic>

<topic id="command-sandbox-adapter-health" status="planned" version="1.7.0" summary="sandbox_adapter_health">

## Command: sandbox_adapter_health

ID: `sandbox_adapter_health`

Status: `planned`

IPC channel: `kernel.sandbox.health`

Tauri command: `sandbox_adapter_health`

Description: Report adapter availability and host capability gaps before a sandbox run starts.

Expected input: Optional adapter id filter.

Expected output: Health rows for WSL2 Podman, Windows native jail, Docker compatibility, and future adapters.

Schema fields:
- adapter_id
- availability
- reason
- host_capabilities

Common errors:
- Host capability probe failed
- adapter is intentionally compatibility-only

Recovery steps:
- Select an available adapter
- Use Docker only when explicitly opted in


</topic>

<topic id="command-model-runtime-generate" status="planned" version="1.7.0" summary="model_runtime_generate">

## Command: model_runtime_generate

ID: `model_runtime_generate`

Status: `planned`

IPC channel: `kernel.model_runtime.generate`

Tauri command: `model_runtime_generate`

Description: Generate text through the bound local ModelRuntime adapter.

Expected input: Model id, prompt, and generation options.

Expected output: Generated text plus runtime metrics, process ledger refs, and cache metadata.

Schema fields:
- model_id
- prompt
- runtime_adapter
- generation_options
- process_uuid

Common errors:
- Model not loaded
- runtime adapter does not support requested technique

Recovery steps:
- Register or load the model
- Disable unsupported inference-lab toggles


</topic>

<topic id="command-model-runtime-register-model" status="planned" version="1.7.0" summary="model_runtime_register_model">

## Command: model_runtime_register_model

ID: `model_runtime_register_model`

Status: `planned`

IPC channel: `kernel.model_runtime.register_model`

Description: Catalog-only governed action for registering a local model artifact with immutable adapter binding and capability metadata.

Expected input: Artifact path, sha256, adapter kind, and capability declaration.

Expected output: Model registry entry available to runtime and inference-lab surfaces after the governed action is wired.

Schema fields:
- model_id
- artifact_path
- sha256
- adapter_kind
- capabilities

Common errors:
- Artifact hash mismatch
- adapter kind unsupported for artifact format

Recovery steps:
- Recompute sha256
- Choose LlamaCppRuntime for GGUF or CandleRuntime for safetensors where supported
- Use catalog action kernel.model_runtime.register_model rather than a Tauri command until the IPC surface is implemented


</topic>

<topic id="command-inference-lab-apply-technique" status="planned" version="1.7.0" summary="inference_lab_apply_technique">

## Command: inference_lab_apply_technique

ID: `inference_lab_apply_technique`

Status: `planned`

IPC channel: `kernel.inference_lab.apply_technique`

Tauri command: `inference_lab_apply_technique`

Description: Apply a supported inference technique such as LoRA, KV cache controls, steering vectors, or speculative decoding.

Expected input: Technique id, model id, enabled flag, and technique parameters.

Expected output: Updated runtime configuration or a typed unsupported-technique failure.

Schema fields:
- technique_id
- enabled
- parameters
- model_id

Common errors:
- Technique unsupported by selected adapter
- parameter range invalid

Recovery steps:
- Inspect model capabilities
- Reset the technique to its default parameters


</topic>

<topic id="command-memory-capsule-build" status="planned" version="1.7.0" summary="memory_capsule_build">

## Command: memory_capsule_build

ID: `memory_capsule_build`

Status: `planned`

IPC channel: `kernel.memory_capsule.build`

Tauri command: `memory_capsule_build`

Description: Build a bounded memory capsule for a task from approved retrieval sources.

Expected input: Task kind, token budget, and retrieval policy parameters.

Expected output: Memory capsule artifact and audit reference.

Schema fields:
- task_kind
- budget_tokens
- capsule_refs
- audit_ref

Common errors:
- Capsule exceeds token budget
- retrieval policy returns no eligible sources

Recovery steps:
- Lower top-k or capsule size
- Inspect retrieval audit refs


</topic>

<topic id="command-memory-calibration-snapshot" status="wired" version="1.7.0" summary="kernel_memory_calibration_snapshot">

## Command: kernel_memory_calibration_snapshot

ID: `memory_calibration_snapshot`

Status: `wired`

IPC channel: `kernel.memory_calibration.snapshot`

Tauri command: `kernel_memory_calibration_snapshot`

Description: Return the read-only FEMS calibration snapshot for operator and model diagnostics.

Expected input: No input.

Expected output: CalibrationSnapshot with six typed signal values, thresholds, timestamps, details, and per-signal source errors.

Schema fields:
- bloat
- stale_dominance
- trust_drift
- embedding_gap
- degradation_rate
- hygiene_lag
- signal_errors

Common errors:
- Embedded SurrealDB memory calibration state unavailable
- invalid calibration threshold
- calibration source IO failed

Recovery steps:
- Check HANDSHAKE_DATA_DIR and embedded SurrealDB availability
- Inspect signal_errors to identify which collector failed
- Run calibration_tests for threshold and snapshot-shape regression coverage


</topic>

<topic id="command-self-improvement-run-iteration" status="planned" version="1.7.0" summary="self_improvement_run_iteration">

## Command: self_improvement_run_iteration

ID: `self_improvement_run_iteration`

Status: `planned`

IPC channel: `kernel.self_improvement.run_iteration`

Tauri command: `self_improvement_run_iteration`

Description: Run one bounded self-improvement iteration against the fixed HBR corpus.

Expected input: Corpus id, editable surface parameters, and promotion thresholds.

Expected output: Iteration report with dev and holdout metrics plus promotion decision.

Schema fields:
- corpus_id
- dev_score
- holdout_score
- promotion_decision

Common errors:
- Goodhart sentinel paused the loop
- holdout score below promotion floor

Recovery steps:
- Review promotion gate evidence
- Adjust only approved retrieval or manual parameters


</topic>

<topic id="command-distillation-candidate-review" status="planned" version="1.7.0" summary="distillation_candidate_review">

## Command: distillation_candidate_review

ID: `distillation_candidate_review`

Status: `planned`

IPC channel: `kernel.distillation.review_candidate`

Tauri command: `distillation_candidate_review`

Description: Review a distillation candidate before promotion into a model runtime surface.

Expected input: Candidate id and review decision payload.

Expected output: Promotion, rejection, or remediation receipt with review evidence refs.

Schema fields:
- candidate_id
- license_tags
- pii_scan
- operator_decision

Common errors:
- PII scan failed
- license tag missing
- operator decision absent

Recovery steps:
- Run content review again
- Attach required provenance and operator decision refs


</topic>

<topic id="command-atelier-create-character" status="planned" version="1.7.0" summary="AtelierStore::create_character">

## Command: AtelierStore::create_character

ID: `atelier_create_character`

Status: `planned`

Description: Create an atelier character with a stable operator-facing public_id distinct from the internal storage id (MT-006).

Expected input: A NewCharacter with display_name and an optional caller-supplied public_id.

Expected output: A Character row with both public_id and internal_id; storage keys never leak through the public_id.

Schema fields:
- public_id
- internal_id
- display_name
- created_at_utc

Common errors:
- duplicate public_id
- display_name empty

Recovery steps:
- Pick a unique public_id
- List the characters through GET /atelier/characters to find the existing one before retrying


</topic>

<topic id="command-atelier-append-sheet-version" status="planned" version="1.7.0" summary="AtelierStore::append_sheet_version">

## Command: AtelierStore::append_sheet_version

ID: `atelier_append_sheet_version`

Status: `planned`

Description: Append a new immutable character-sheet version with parent linkage and provenance (MT-012); prior versions are never mutated.

Expected input: A NewSheetVersion with character_internal_id, sheet body, and provenance.

Expected output: A SheetVersion row chained to its parent so no edit silently loses prior text.

Schema fields:
- version_id
- character_internal_id
- parent_version_id
- created_at_utc

Common errors:
- unknown character_internal_id
- stale parent_version_id

Recovery steps:
- Fetch latest_sheet_version before appending
- Re-read sheet_version_history to find the current head


</topic>

<topic id="command-atelier-sheet-version-history" status="planned" version="1.7.0" summary="AtelierStore::sheet_version_history">

## Command: AtelierStore::sheet_version_history

ID: `atelier_sheet_version_history`

Status: `planned`

Description: Read the append-only version history for a character sheet, newest to oldest.

Expected input: A character_internal_id.

Expected output: An ordered list of SheetVersion rows forming the parent chain.

Schema fields:
- character_internal_id
- version_id
- parent_version_id
- created_at_utc

Common errors:
- character has no sheet versions yet

Recovery steps:
- Append an initial sheet version before reading history


</topic>

<topic id="command-atelier-materialize-media-asset" status="planned" version="1.7.0" summary="AtelierStore::materialize_media_asset">

## Command: AtelierStore::materialize_media_asset

ID: `atelier_materialize_media_asset`

Status: `planned`

Description: Materialize a media asset in the DAM with content-hash dedup; bytes live in the ArtifactStore (MT-015), never on random filesystem paths.

Expected input: A NewMediaAsset with content_hash, artifact_ref (artifact://...), and byte_len.

Expected output: A stable MediaAsset; re-materializing identical bytes returns the existing asset.

Schema fields:
- asset_id
- content_hash
- artifact_ref
- byte_len

Common errors:
- artifact_ref is not an artifact:// ref
- byte_len not positive

Recovery steps:
- Store bytes in the ArtifactStore and use the returned artifact:// ref
- Look up get_media_asset_by_hash before re-importing


</topic>

<topic id="command-atelier-open-intake-batch" status="wired" version="1.7.0" summary="AtelierStore::open_intake_batch">

## Command: AtelierStore::open_intake_batch

ID: `atelier_open_intake_batch`

Status: `wired`

IPC channel: `/atelier/intake/batches`

Description: Open (idempotently) an intake batch for media review through the wired Axum atelier route.

Expected input: POST /atelier/intake/batches with idempotency_key, source_label, optional mode (manual|folder_scan|sourcing_run) and profile_mode.

Expected output: An IntakeBatch JSON row; replaying the same idempotency_key returns the existing batch.

Schema fields:
- idempotency_key
- source_label
- mode
- profile_mode
- batch_id
- status

Common errors:
- invalid_mode
- invalid_profile_mode
- missing idempotency_key

Recovery steps:
- Send a supported mode/profile_mode token
- Reuse the same idempotency_key to resume instead of duplicating


</topic>

<topic id="command-atelier-add-intake-item" status="wired" version="1.7.0" summary="AtelierStore::add_intake_item">

## Command: AtelierStore::add_intake_item

ID: `atelier_add_intake_item`

Status: `wired`

IPC channel: `/atelier/intake/batches/:batch_id/items`

Description: Register one source item through the typed Atelier intake route; replaying the same batch and source_path returns the canonical item without changing its lane.

Expected input: POST /atelier/intake/batches/:batch_id/items with x-hsk-actor-id plus source_path, file_name, non-negative byte_len, and optional content_hash.

Expected output: The canonical pending IntakeItem JSON row with loom_block_id null until a projection is linked.

Schema fields:
- source_path
- file_name
- byte_len
- content_hash
- item_id
- lane

Common errors:
- missing_actor
- unknown or malformed batch_id
- blank source_path or file_name
- negative byte_len

Recovery steps:
- List intake batches to find a valid batch_id
- Provide x-hsk-actor-id and a logical source reference
- Replay the same source_path to recover after an ambiguous response


</topic>

<topic id="command-atelier-list-intake-batch-items" status="wired" version="1.7.0" summary="list_intake_batch_items">

## Command: list_intake_batch_items

ID: `atelier_list_intake_batch_items`

Status: `wired`

IPC channel: `/atelier/intake/batches/:batch_id/items`

Description: List lane counts and a capped page of intake items for a batch through the wired Axum atelier route.

Expected input: GET /atelier/intake/batches/:batch_id/items with a valid batch UUID.

Expected output: Lane counts (pending/accepted/rejected/deferred/skipped/failed) plus capped item rows.

Schema fields:
- lane_counts
- items
- item_id
- lane
- file_name

Common errors:
- unknown batch_id
- malformed batch UUID

Recovery steps:
- List intake batches to find a valid batch_id
- Trust lane_counts for true totals; the item list is capped at 200


</topic>

<topic id="command-atelier-apply-intake-classification" status="planned" version="1.7.0" summary="AtelierStore::apply_intake_classification">

## Command: AtelierStore::apply_intake_classification

ID: `atelier_apply_intake_classification`

Status: `planned`

Description: Apply a review classification to an intake item, moving it into the accepted/rejected/deferred lane with an audit row.

Expected input: An intake item id plus a classification decision.

Expected output: The item with its updated lane and a recorded rejection/decision audit when applicable.

Schema fields:
- item_id
- lane
- classification
- decided_by

Common errors:
- unknown item_id
- classification not permitted for the item's current lane

Recovery steps:
- Read the item and its current lane through GET /atelier/intake/batches/:batch_id/items
- Send a classification that its current lane permits


</topic>

<topic id="command-atelier-find-similar-assets" status="planned" version="1.7.0" summary="AtelierStore::find_similar_assets">

## Command: AtelierStore::find_similar_assets

ID: `atelier_find_similar_assets`

Status: `planned`

Description: Find near-duplicate/similar media assets by Hamming distance over the 64-bit perceptual hash (dHash) similarity projection.

Expected input: A seed asset id (or dhash hex) and a max Hamming distance.

Expected output: Nearest-neighbour assets ranked by perceptual-hash distance.

Schema fields:
- asset_internal_id
- dhash_hex
- max_distance
- neighbours

Common errors:
- seed asset has no similarity projection
- invalid dhash hex

Recovery steps:
- Nothing in this version fills the projection; compare a picture that already has one
- Provide a valid 64-bit hex dHash


</topic>

<topic id="command-atelier-get-pose-rig" status="planned" version="1.7.0" summary="AtelierStore::get_pose_rig">

## Command: AtelierStore::get_pose_rig

ID: `atelier_get_pose_rig`

Status: `planned`

Description: Read one pose rig by id, including its OpenPose keypoint arrays and deterministic sidecar ref (keypoint schema inspect).

Expected input: A rig_id.

Expected output: The PoseRig, or a NotFound error.

Schema fields:
- rig_id
- canvas
- keypoints_json
- sidecar_ref

Common errors:
- unknown rig_id

Recovery steps:
- List rigs for the character to find a valid rig_id


</topic>

<topic id="command-diagnostics-source-evidence-matrix" status="planned" version="1.7.0" summary="DiagnosticsSourceEvidenceMatrix">

## Command: DiagnosticsSourceEvidenceMatrix

ID: `diagnostics_source_evidence_matrix`

Status: `planned`

Description: Build the source/evidence + status matrix mapping each automation manual surface (command map, sessions, leases, visual capture, local LLM, AI tagging, build/release diagnostics) to its real backend source and Wired-vs-Planned status. No IPC route exists yet; the matrix is assembled from the typed ModelManual command_reference plus the kernel.action_catalog.view catalog.

Expected input: The ModelManual command_reference set and the registered KernelActionCatalogV1 actions.

Expected output: A matrix row per surface with source_kind, evidence_pointer, command_status, and a blocker flag for any surface lacking a resolvable source.

Schema fields:
- surface_id
- source_kind
- evidence_pointer
- command_status
- blocker

Common errors:
- surface has no resolvable backend source
- command marked Wired without an ipc_channel or registered action

Recovery steps:
- Resolve the surface to a real command, route, or catalog action before claiming Wired
- Mark unresolved surfaces as blockers rather than fabricating evidence


</topic>

<topic id="command-kernel-action-catalog-view" status="wired" version="1.7.0" summary="kernel.action_catalog.view">

## Command: kernel.action_catalog.view

ID: `kernel_action_catalog_view`

Status: `wired`

IPC channel: `kernel.action_catalog.view`

Description: Registered KernelActionCatalogV1 projection action (src/kernel/action_catalog.rs catalog_view_action) that lists the model-facing command map: every registered action_id, its authority effect, approval posture, and write-box effects. ProjectionOnly, NoApprovalRequired.

Expected input: An action_catalog_view input envelope (hsk.kernel.action_catalog_view_input@1).

Expected output: A read-only projection (hsk.kernel.action_catalog_view_result@1) of registered actions with authority_effect and approval_posture.

Schema fields:
- action_id
- authority_effect
- approval_posture
- role_eligibility
- capability_requirements

Common errors:
- caller lacks the kernel.catalog.read capability
- catalog schema not present

Recovery steps:
- Grant the kernel.catalog.read capability
- Run the catalog_schema_present validation hook


</topic>

<topic id="command-diagnostics-problem-store-query" status="planned" version="1.7.0" summary="diagnostics::DiagnosticsStore">

## Command: diagnostics::DiagnosticsStore

ID: `diagnostics_problem_store_query`

Status: `planned`

Description: Query the deterministic diagnostics problem store (src/diagnostics/mod.rs DiagnosticsStore trait: record_diagnostic, list_problems, get_diagnostic, list_diagnostics) for fingerprinted, aggregated diagnostics. The trait is real but no IPC route is registered yet, so this is Planned.

Expected input: A DiagFilter (severity, source, surface, wsid, job_id, time range, fingerprint, limit).

Expected output: ProblemGroup rows with a stable DIAG-SCHEMA-003 fingerprint, count, and first/last seen timestamps.

Schema fields:
- fingerprint
- severity
- source
- surface
- status
- count

Common errors:
- invalid diagnostic source token
- storage backend unavailable

Recovery steps:
- Use a supported DiagnosticSource value
- Confirm the DiagnosticsStore implementation is bound to embedded SurrealDB storage


</topic>

<topic id="command-kernel-model-manual-update-section" status="wired" version="1.7.0" summary="kernel.model_manual.update_section">

## Command: kernel.model_manual.update_section

ID: `kernel_model_manual_update_section`

Status: `wired`

IPC channel: `kernel.model_manual.update_section`

Description: Registered KernelActionCatalogV1 action (src/kernel/action_catalog.rs model_manual_update_section_action) for proposing a ModelManual section edit as pre-promotion write-box evidence. Edits route through the editable-surface guard and promotion gate; this is the governed write path for the no-context manual structure read through kernel.model_manual.get.

Expected input: A model_manual section update envelope (hsk.kernel.model_manual_section_update_input@1).

Expected output: A ModelManualSectionBox write-box (hsk.write_box.model_manual_section@1) pending promotion.

Schema fields:
- manual_section_id
- before_text_hash
- after_text_hash
- validation_state

Common errors:
- editable surface guard rejected the section
- before_text_hash does not match current content

Recovery steps:
- Edit only catalog-declared editable manual sections
- Re-read the current section through kernel.model_manual.get before proposing


</topic>

<topic id="command-kernel-product-screenshot-capture-execute" status="wired" version="1.7.0" summary="kernel.product_screenshot_capture.execute">

## Command: kernel.product_screenshot_capture.execute

ID: `kernel_product_screenshot_capture_execute`

Status: `wired`

IPC channel: `kernel.product_screenshot_capture.execute`

Description: Registered KernelActionCatalogV1 action (src/kernel/action_catalog.rs, product_screenshot_capture execute action) that captures a product screenshot through a browser adapter for GUI verification (readability, no-overlap layout, visible state) without stealing operator foreground. Backed by execute_product_screenshot_capture in src/kernel/product_screenshot_capture.rs.

Expected input: A ProductScreenshotRequestV1 with a capture scope.

Expected output: A ProductScreenshotExecutionResultV1 with a screenshot artifact ref and durable execution proof stored in the artifact system.

Schema fields:
- request_id
- scope
- screenshot_artifact_ref
- execution_proof
- stored_in_artifact_system

Common errors:
- browser adapter unavailable
- capture requested a foreground window

Recovery steps:
- Use the headless browser adapter capture path
- Confirm the screenshot artifact ref was stored before asserting GUI state


</topic>

<topic id="command-kernel-visual-debugging-loop-project" status="wired" version="1.7.0" summary="kernel.visual_debugging_loop.project">

## Command: kernel.visual_debugging_loop.project

ID: `kernel_visual_debugging_loop_project`

Status: `wired`

IPC channel: `kernel.visual_debugging_loop.project`

Description: Registered KernelActionCatalogV1 projection action (src/kernel/action_catalog.rs) over the VisualDebuggingLoopV1 (src/kernel/visual_debugging_loop.rs): post-commit/post-action visual triggers, pixel/structural diff thresholds, evidence artifacts, and validator steering when a threshold is exceeded.

Expected input: A visual_debugging_loop projection envelope.

Expected output: A VisualDebuggingLoopProjectionV1 with trigger kinds, visual diff artifact refs, threshold-exceeded evidence ids, and validator_steer_required.

Schema fields:
- loop_id
- trigger_kinds
- visual_diff_artifact_refs
- threshold_exceeded_evidence_ids
- validator_steer_required

Common errors:
- no baseline screenshot recorded for the trigger
- threshold config refs are missing

Recovery steps:
- Capture a baseline before comparing
- Attach a VisualDebuggingThresholdConfigV1 before projecting


</topic>

<topic id="command-diagnostics-hbr-handoff-gate-evaluate" status="planned" version="1.7.0" summary="hbr::handoff_gate::HandoffGate">

## Command: hbr::handoff_gate::HandoffGate

ID: `diagnostics_hbr_handoff_gate_evaluate`

Status: `planned`

Description: Evaluate the typed HBR handoff gate (src/hbr/handoff_gate.rs HandoffGate) that a model reads and acknowledges before build/test/release handoff: each HandoffRule's required evidence kinds are checked and any unmet rule produces a HandoffBlock. No IPC route is registered yet, so this is Planned; the real method is HandoffGate::new + evaluate.

Expected input: An HbrPacket with an HbrAcceptanceMatrix and the recorded HandoffEvidence.

Expected output: A HandoffBlock listing failing rules (with KTR/SR receipt refs) or a clear gate when all build-rule evidence resolves.

Schema fields:
- hbr_id
- evidence_kind
- failing_rules
- handoff_block
- gate_uuid

Common errors:
- required evidence kind missing for an HBR rule
- evidence recorded under the wrong evidence_kind

Recovery steps:
- Read the failing HandoffRule evidence kinds and attach matching evidence
- Re-run hbr_matrix_check and hbr_validator_scan after recording evidence


</topic>

<topic id="command-kernel-role-mailbox-claim-lease-project" status="wired" version="1.7.0" summary="kernel.role_mailbox_claim_lease.project">

## Command: kernel.role_mailbox_claim_lease.project

ID: `kernel_role_mailbox_claim_lease_project`

Status: `wired`

IPC channel: `kernel.role_mailbox_claim_lease.project`

Description: Registered KernelActionCatalogV1 projection action (src/kernel/action_catalog.rs) over RoleMailboxClaimLeaseV1 (src/kernel/role_mailbox_claim_lease.rs): the lease claim/takeover seam a model uses at the start of the integration smoke path to claim work before reading session state.

Expected input: A role_mailbox_claim_lease projection envelope for a thread.

Expected output: A RoleMailboxClaimLeaseProjectionV1 with current claimant, lease state, expiry, and takeover legality.

Schema fields:
- thread_id
- claim_id
- lease_state
- lease_expires_at
- takeover_legality

Common errors:
- lease already held by another claimant
- lease expired mid-operation

Recovery steps:
- Check takeover_legality before claiming an expired lease
- Re-claim and re-read session state if the lease expired


</topic>

<topic id="command-knowledge-document-create" status="wired" version="1.7.0" summary="knowledge_document_create">

## Command: knowledge_document_create

ID: `knowledge_document_create`

Status: `wired`

Description: Create a RichDocument authority record (knowledge_rich_documents). The creating actor becomes the owner; authority_label defaults to 'promoted'. Leaves a KNOWLEDGE_RICH_DOCUMENT_SAVED receipt. (MT-145)

Expected input: POST /knowledge/documents with workspace_id, title, optional content_json (ProseMirror doc node) and project/folder refs; identity headers required.

Expected output: The created document (rich_document_id KRD-..., doc_version 1) and the save receipt event id.

Schema fields:
- workspace_id
- title
- content_json
- project_ref
- folder_ref

Common errors:
- Missing x-hsk-actor-id / x-hsk-kernel-task-run-id / x-hsk-session-run-id (400)
- Actor kind not allowed to write (403, e.g. cloud_model)

Recovery steps:
- Send all three identity headers
- Use an actor kind with write permission (operator/local_model/system)


</topic>

<topic id="command-knowledge-document-load" status="wired" version="1.7.0" summary="knowledge_document_load">

## Command: knowledge_document_load

ID: `knowledge_document_load`

Status: `wired`

Description: Load a RichDocument and its typed block tree (stable block ids + Raw/Derived/Display) plus its Monaco code nodes. Deterministic load from embedded SurrealDB authority. (MT-146/147/148/149)

Expected input: GET /knowledge/documents/:document_id with identity headers.

Expected output: {document, tree:{schema_version, schema_matches, block_ids, blocks}, code_nodes}.

Schema fields:
- document
- tree
- code_nodes

Common errors:
- Document id not found (404)
- Malformed document block tree (400)

Recovery steps:
- Confirm the KRD- id exists
- Inspect the stored content_json shape


</topic>

<topic id="command-knowledge-document-save" status="wired" version="1.7.0" summary="knowledge_document_save">

## Command: knowledge_document_save

ID: `knowledge_document_save`

Status: `wired`

Description: Optimistic-concurrency save of a RichDocument: succeeds only when expected_version matches the current doc_version, bumps the version, appends the revision history, leaves a save receipt, and re-extracts the document's backlinks. A stale expected_version is a 409. (MT-149/155)

Expected input: PUT /knowledge/documents/:document_id/save with {expected_version, content_json}; identity headers required.

Expected output: {document (new doc_version), save_receipt_event_id, backlinks_persisted, backlinks_skipped_reason}.

Schema fields:
- expected_version
- content_json

Common errors:
- Stale expected_version (409 conflict)
- Malformed block tree (400)
- Write not permitted for actor (403)

Recovery steps:
- Reload to get the current doc_version, re-apply edits, retry
- Validate the content_json is a doc node


</topic>

<topic id="command-knowledge-document-blocks" status="wired" version="1.7.0" summary="knowledge_document_blocks">

## Command: knowledge_document_blocks

ID: `knowledge_document_blocks`

Status: `wired`

Description: Return only the typed block tree for a document: stable block ids, kinds, heading levels, and per-block Raw/Derived/Display. (MT-146/147/148)

Expected input: GET /knowledge/documents/:document_id/blocks with identity headers.

Expected output: The block tree view; schema_matches=false signals a schema-migration need.

Schema fields:
- schema_version
- schema_matches
- block_ids
- blocks

Common errors:
- Document not found (404)
- Malformed block tree (400)

Recovery steps:
- Confirm the document exists
- Repair the stored content_json


</topic>

<topic id="command-knowledge-document-history" status="wired" version="1.7.0" summary="knowledge_document_history">

## Command: knowledge_document_history

ID: `knowledge_document_history`

Status: `wired`

Description: Return the promoted revision history, oldest first (each kept doc_version with its content hash and EventLedger promotion receipt; numbers can be missing, because automatic saves of one login share one version) plus the current authority label and owner. (MT-156)

Expected input: GET /knowledge/documents/:document_id/history with identity headers.

Expected output: {rich_document_id, current_version, authority_label, owner_*, versions[]}.

Schema fields:
- rich_document_id
- current_version
- authority_label
- versions

Common errors:
- Document not found (404)

Recovery steps:
- Confirm the KRD- id exists


</topic>

<topic id="command-knowledge-document-projection" status="wired" version="1.7.0" summary="knowledge_document_projection">

## Command: knowledge_document_projection

ID: `knowledge_document_projection`

Status: `wired`

Description: Render a regenerable projection of a document FROM its canonical block tree: markdown | html | plain_text | wiki_loom | context_bundle. Projections are NEVER authority; rendering mutates nothing. (MT-150)

Expected input: GET /knowledge/documents/:document_id/projection?format=<format> with identity headers.

Expected output: {rich_document_id, projection:{format, content}}.

Schema fields:
- format
- projection

Common errors:
- Unknown projection format (400)
- Document not found (404)

Recovery steps:
- Use one of the five documented formats
- Confirm the document exists


</topic>

<topic id="command-knowledge-document-import" status="wired" version="1.7.0" summary="knowledge_document_import">

## Command: knowledge_document_import

ID: `knowledge_document_import`

Status: `wired`

Description: Import a markdown/plain_text/html snippet into a NEW RichDocument, surfacing typed unsupported-feature warnings and capturing un-convertible content (HTML, tables) as repairable importedRaw nodes so nothing is lost. (MT-151)

Expected input: POST /knowledge/documents/import with {workspace_id, title, format, snippet}; identity headers required.

Expected output: {document, warnings[], save_receipt_event_id}.

Schema fields:
- workspace_id
- title
- format
- snippet

Common errors:
- Unknown import format (400)
- Write not permitted (403)

Recovery steps:
- Use markdown|plain_text|html
- Use a write-permitted actor kind


</topic>

<topic id="command-knowledge-document-embeds" status="wired" version="1.7.0" summary="knowledge_document_embeds">

## Command: knowledge_document_embeds

ID: `knowledge_document_embeds`

Status: `wired`

Description: List a document's typed embed references (artifact/media/source id or typed http(s) URL, never an absolute path) and the broken-embed repair queue. (MT-152/153)

Expected input: GET /knowledge/documents/:document_id/embeds (or .../embeds/broken) with identity headers.

Expected output: Embed rows with repair_state; the broken route also returns available repair actions.

Schema fields:
- embeds
- broken_embeds
- available_actions

Common errors:
- Document not found (404)

Recovery steps:
- Confirm the document exists


</topic>

<topic id="command-knowledge-document-embed-repair" status="wired" version="1.7.0" summary="knowledge_document_embed_repair">

## Command: knowledge_document_embed_repair

ID: `knowledge_document_embed_repair`

Status: `wired`

Description: Mark an embed broken (with a reason) or repair it back to ok. The intended action (relink/reresolve/remove) is recorded in the save receipt. (MT-153)

Expected input: POST /knowledge/documents/embeds/:embed_id/repair with {action?, broken_reason?}; identity headers required.

Expected output: {embed (updated repair_state), save_receipt_event_id}.

Schema fields:
- action
- broken_reason

Common errors:
- Embed not found (404)
- Write not permitted (403)

Recovery steps:
- Confirm the embed id
- Use a write-permitted actor kind


</topic>

<topic id="command-knowledge-document-backlinks" status="wired" version="1.7.0" summary="knowledge_document_backlinks">

## Command: knowledge_document_backlinks

ID: `knowledge_document_backlinks`

Status: `wired`

Description: List the backlinks a document emits (typed link blocks + inline wikilinks/mentions/tags), or POST to re-extract and persist them with stable relationship ids (idempotent rebuild from the document content). (MT-154/155)

Expected input: GET (list) or POST (rebuild) /knowledge/documents/:document_id/backlinks with identity headers.

Expected output: {source_document_id, backlinks[]}; POST also returns the extracted tags.

Schema fields:
- source_document_id
- backlinks
- tags

Common errors:
- Document not found (404)
- Index not permitted for actor (403, POST)

Recovery steps:
- Confirm the document exists
- Use an index-permitted actor kind for rebuild


</topic>

<topic id="safety-manual-same-commit-currency" status="current" version="1.7.0" summary="manual_same_commit_currency">

## Safety Constraint: manual_same_commit_currency

Constraint: HBR-MAN-001 requires every wired surface diff to update UserManual content and bump USER_MANUAL_VERSION in the same commit.

Enforcement point: hbr-man-001 paired-diff check

</topic>

<topic id="safety-manual-no-context-operation" status="current" version="1.7.0" summary="manual_no_context_operation">

## Safety Constraint: manual_no_context_operation

Constraint: HBR-MAN-002 requires a no-context model to operate core workflows from ModelManual alone without chat history.

Enforcement point: manual no-context harness

</topic>

<topic id="safety-quiet-model-operation" status="current" version="1.7.0" summary="quiet_model_operation">

## Safety Constraint: quiet_model_operation

Constraint: HBR-QUIET rules require diagnostics, GUI testing, and model-driven interaction to stay non-intrusive and observable.

Enforcement point: visual debugging and process-ledger checks

</topic>

<topic id="safety-typed-hbr-receipts" status="current" version="1.7.0" summary="typed_hbr_receipts">

## Safety Constraint: typed_hbr_receipts

Constraint: HBR violations route through typed HBR_VIOLATION receipts; notes may add context but never carry routing authority.

Enforcement point: hbr-violation.schema.json

</topic>

<topic id="workflow-local-account" status="current" version="1.7.0" summary="Local account setup and login">

## Workflow: Local account setup and login

ID: `local_account`

Prerequisites:
- Backend and native channel are available
- OS-bound secret store is available

Steps:
- Check setup status and explicitly create the installation Owner once
- Log in with account name and password, exchange the one-use credential, and keep account session and channel tokens separate
- Create a private workspace, then create/read/save documents through its exact resource grants
- Log out before changing accounts; discard or save pending edits explicitly

Expected outcome: Account/principal/session/access-space identity is visible. Typed auth events are stored in EventLedger; native-editor document events separately use Flight Recorder ingestion.

Failure modes:
- Backend unavailable: UI remains responsive and authentication is not fabricated
- Wrong, revoked or cross-account credentials are denied
- Legacy ownerless resources remain denied
- Auth EventLedger events are not claimed to be duplicated into Flight Recorder


</topic>

<topic id="workflow-startup" status="current" version="1.7.0" summary="Startup">

## Workflow: Startup

ID: `startup`

Prerequisites:
- Open the active worktree
- Read local AGENTS.md and packet authority
- Confirm the active microtask claim

Steps:
- Read the ModelManual manifest through kernel.model_manual.get when the IPC bridge is available.
- List command references and identify which feature group owns the task area.
- Run the required proof commands from the active microtask before claiming completion.

Expected outcome: The model knows the command surface, safety constraints, and verification path without prior chat context.

Failure modes:
- Manual IPC bridge not registered
- Command reference is planned and not yet callable


</topic>

<topic id="workflow-governed-session-run" status="current" version="1.7.0" summary="Basic Governed Session Run">

## Workflow: Basic Governed Session Run

ID: `governed_session_run`

Prerequisites:
- Active work packet
- Claimed microtask
- Known proof commands

Steps:
- Use the feature group to find command references relevant to the microtask.
- Execute only wired commands unless a planned entry is explicitly being implemented.
- Emit typed receipts or events for HBR failures and rerun verification after repair.

Expected outcome: The governed session completes with traceable evidence and no stale manual assumptions.

Failure modes:
- HBR matrix row remains PENDING
- Evidence pointer cannot be resolved
- USER_MANUAL_VERSION not bumped after a wired-surface diff


</topic>

<topic id="workflow-diagnostics-panel-triage" status="current" version="1.7.0" summary="Diagnostics Panel Triage">

## Workflow: Diagnostics Panel Triage

ID: `diagnostics_panel_triage`

Prerequisites:
- Diagnostics capture surface available
- Target app route or backend state selector

Steps:
- Capture a headless visual or backend snapshot without foreground focus.
- Inspect stable element ids, logs, traces, and process ledger refs.
- Attach screenshot, event, artifact, or receipt evidence to the relevant HBR row.

Expected outcome: A no-context model can isolate UI or runtime failures without screen-scraping guesses.

Failure modes:
- Capture attempts to open a foreground window
- Snapshot lacks stable identifiers
- Process ledger START/STOP evidence is missing


</topic>

<topic id="workflow-atelier-character-identity-and-sheet" status="current" version="1.7.0" summary="Atelier Character Identity And Sheets (MT-052)">

## Workflow: Atelier Character Identity And Sheets (MT-052)

ID: `atelier_character_identity_and_sheet`

Prerequisites:
- Atelier embedded SurrealDB store reachable

Steps:
- Create a character with create_character; use its public_id for operator-facing references.
- Append an initial sheet version with append_sheet_version.
- Change the sheet by appending a new version with append_sheet_version; earlier versions never change.
- Read sheet_version_history to confirm prior versions were preserved.

Expected outcome: A character exists with a stable public_id and an append-only sheet history where no edit loses prior text.

Failure modes:
- duplicate public_id
- stale parent version on edit


</topic>

<topic id="workflow-atelier-media-library-and-intake-review" status="current" version="1.7.0" summary="Atelier Media Library And Intake Review (MT-053)">

## Workflow: Atelier Media Library And Intake Review (MT-053)

ID: `atelier_media_library_and_intake_review`

Prerequisites:
- ArtifactStore configured
- Atelier route server running for intake endpoints

Steps:
- Materialize media into the DAM with materialize_media_asset (content-hash dedup).
- Open an intake batch through POST /atelier/intake/batches.
- List lane counts and items through GET /atelier/intake/batches/:batch_id/items.
- Classify items with apply_intake_classification.

Expected outcome: Imported media is deduped and triaged through intake lanes.

Failure modes:
- non-artifact:// ref
- invalid intake mode
- unknown batch_id


</topic>

<topic id="workflow-atelier-documents-story-scripts" status="current" version="1.7.0" summary="Atelier Character Notes (MT-055)">

## Workflow: Atelier Character Notes (MT-055)

ID: `atelier_documents_story_scripts`

Prerequisites:
- A character exists

Steps:
- Keep notes in the character sheet and store them with append_sheet_version; there are no separate character documents, story cards or scripts.

Expected outcome: Character notes keep full version history in the sheet versions.

Failure modes:
- stale parent version on edit


</topic>

<topic id="workflow-atelier-search-palette-and-similarity" status="current" version="1.7.0" summary="Atelier Similarity (MT-058)">

## Workflow: Atelier Similarity (MT-058)

ID: `atelier_search_palette_and_similarity`

Prerequisites:
- Similarity projections populated for similarity search

Steps:
- Find near-duplicates with find_similar_assets over the perceptual-hash projection.

Expected outcome: Perceptual-hash similarity resolves over the stored pictures.

Failure modes:
- seed asset has no similarity projection


</topic>

<topic id="workflow-atelier-pose-context-and-rig" status="current" version="1.7.0" summary="Atelier Pose Rigs (MT-122)">

## Workflow: Atelier Pose Rigs (MT-122)

ID: `atelier_pose_context_and_rig`

Prerequisites:
- Atelier embedded SurrealDB store reachable

Steps:
- Inspect the keypoints of a stored rig with get_pose_rig.

Expected outcome: A pose rig is read from embedded SurrealDB without running a detector.

Failure modes:
- unknown rig id


</topic>

<topic id="workflow-atelier-pose-comfy-deferred-boundaries" status="current" version="1.7.0" summary="Atelier Pose/ComfyUI Deferred Boundaries And Adapters (MT-125)">

## Workflow: Atelier Pose/ComfyUI Deferred Boundaries And Adapters (MT-125)

ID: `atelier_pose_comfy_deferred_boundaries`

Prerequisites:
- A stored pose rig exists

Steps:
- Nothing of this boundary can be called any more: bridge registration, the rejected-output list, URL image import and blocked calibration were removed. Read a stored rig with get_pose_rig.

Expected outcome: A model does not look for a ComfyUI bridge, a URL image import or a calibration function.

Failure modes:
- unknown rig id


</topic>

<topic id="workflow-diagnostics-source-evidence-matrix" status="current" version="1.7.0" summary="Diagnostics Source Evidence And Status Matrix (MT-132)">

## Workflow: Diagnostics Source Evidence And Status Matrix (MT-132)

ID: `diagnostics_source_evidence_matrix`

Prerequisites:
- ModelManual reachable through kernel.model_manual.get
- Action catalog reachable through kernel.action_catalog.view

Steps:
- List the command map with kernel.action_catalog.view and the manual command_reference with model_manual_list_commands.
- For each surface, resolve its source (catalog action, IPC route, or backend method) and record an evidence_pointer with diagnostics_source_evidence_matrix.
- Inspect live sessions and loaded models with the inspector reads to confirm runtime evidence; query diagnostics_problem_store_query for recorded problems.
- Mark any surface with no resolvable source as a blocker; never claim Wired without a registered action or route.

Expected outcome: A no-context model has a source/evidence + status matrix showing which diagnostics surfaces are Wired vs Planned and where each surface's evidence comes from.

Failure modes:
- surface marked Wired without a registered source
- evidence pointer cannot be resolved


</topic>

<topic id="workflow-diagnostics-no-context-manual-structure" status="current" version="1.7.0" summary="No-Context Model Manual Structure (MT-135)">

## Workflow: No-Context Model Manual Structure (MT-135)

ID: `diagnostics_no_context_manual_structure`

Prerequisites:
- kernel.model_manual.* IPC bridge registered

Steps:
- Read the full manual manifest with model_manual_get (version, feature_groups, command_reference, safety_constraints, workflows).
- List the command index with model_manual_list_commands and search by area with model_manual_search.
- Propose any manual edit as governed write-box evidence through kernel.model_manual.update_section.

Expected outcome: A no-context model can read and navigate the built-in manual skeleton and propose edits only through the governed catalog action.

Failure modes:
- IPC bridge not registered
- edit attempted outside the editable-surface guard


</topic>

<topic id="workflow-diagnostics-gui-verification-checklist" status="current" version="1.7.0" summary="GUI Verification Checklist (MT-159)">

## Workflow: GUI Verification Checklist (MT-159)

ID: `diagnostics_gui_verification_checklist`

Prerequisites:
- WebView2 CDP port available
- Product screenshot browser adapter available

Steps:
- Snapshot the DOM with visual_debug_dom_snapshot and confirm stable element ids (data-testid) for discoverability and stable identifiers.
- Start visual_debug_console_stream_start to catch console/exception noise, then stop it with visual_debug_console_stream_stop.
- Capture a product screenshot with kernel.product_screenshot_capture.execute to verify readability, no overlap, responsive layout, and visible state without stealing focus.
- Project the visual debugging loop with kernel.visual_debugging_loop.project to compare against the baseline.

Expected outcome: GUI readability, discoverability, navigation, no-overlap layout, responsiveness, visible state, and stable ids are all verified through observable, non-intrusive surfaces.

Failure modes:
- capture opened a foreground window
- snapshot lacked stable element ids
- no baseline to diff against


</topic>

<topic id="workflow-diagnostics-build-rules-read-evidence" status="current" version="1.7.0" summary="Build Rules Read Evidence (MT-164)">

## Workflow: Build Rules Read Evidence (MT-164)

ID: `diagnostics_build_rules_read_evidence`

Prerequisites:
- An HBR acceptance matrix exists for the work packet

Steps:
- Evaluate the typed handoff gate with diagnostics_hbr_handoff_gate_evaluate to see which build-rule evidence kinds are required before build/test/release.
- Run hbr_matrix_check so PENDING/STEER/BLOCKED HBR rows block PASS closure.
- Resolve PROVED evidence pointers with hbr_validator_scan; emit typed receipts with hbr_violation_emit for any failure.

Expected outcome: A model reads and acknowledges the build-rule gate, with typed evidence, before build/test/release work proceeds.

Failure modes:
- required evidence kind missing
- PROVED row has no resolvable evidence pointer


</topic>

<topic id="workflow-diagnostics-integration-smoke-path" status="current" version="1.7.0" summary="Diagnostics Integration Smoke Path (MT-181)">

## Workflow: Diagnostics Integration Smoke Path (MT-181)

ID: `diagnostics_integration_smoke_path`

Prerequisites:
- A governed session and thread exist
- Inspector and action catalog reachable

Steps:
- Claim the lease with kernel.role_mailbox_claim_lease.project, then read session state with kernel_inspector_session_state.
- Run the only inspector-plane mutation through inspector_replay_drive (action_id + verified WriteBoxV1 envelope) and confirm the receipt in kernel_inspector_event_ledger_tail.
- Capture a visual snapshot for GUI evidence and confirm lease release.

Expected outcome: One end-to-end no-context operation path (session -> lease -> state -> command -> receipt -> visual -> release) is provable.

Failure modes:
- lease held by another claimant
- replay-drive envelope signature invalid


</topic>

<topic id="workflow-diagnostics-red-team-drift-guards" status="current" version="1.7.0" summary="Diagnostics Red-Team Manual Visual And Command Drift Guards (MT-183)">

## Workflow: Diagnostics Red-Team Manual Visual And Command Drift Guards (MT-183)

ID: `diagnostics_red_team_drift_guards`

Prerequisites:
- ModelManual and action catalog reachable

Steps:
- Compare the Wired manual commands with kernel_action_catalog_view and find any that does not resolve to a registered kernel.action_catalog.view action or IPC route.
- Confirm USER_MANUAL_VERSION was bumped on the wired-surface diff (HBR-MAN-001).
- Project the visual debugging loop with kernel.visual_debugging_loop.project to catch visual-loop drift against the baseline.

Expected outcome: Manual-command drift and visual-loop drift are caught as focused negative checks rather than silent regressions.

Failure modes:
- Wired command with no registered surface
- USER_MANUAL_VERSION not bumped
- visual baseline missing


</topic>

