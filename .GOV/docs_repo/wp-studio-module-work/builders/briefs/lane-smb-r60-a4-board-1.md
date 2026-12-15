---
file_id: LANE-SMB-R60-A4-BOARD-1
file_kind: lane_brief
updated_at: 2026-12-15T04:58:32Z
wp: WP-KERNEL-STUDIO
lane: SMB-R60-A4-BOARD-1
lane_file: builders/lanes/hsk-studio-r60-a4-board-1.json
crates: harness-view, native-host, harness
model: codex
effort: high
binding_rules: builders/briefs/wave-parity-2-common.md (HOST INTEGRATION (1)-(7), rules 4a-4e, PUSH SAFETY, RUN LOGS, RED COMMITS with lane-check --per-sha, loop cap, lane worktree)
---

<topic id="target" status="active" summary="Board identities, independent copies, undo and menu profile">

## Target

Reconcile the Operator's 2026-12-15 request for all 18 failed probe findings and six paused branches. This lane covers only the cases below. Source is Handshake_Artifacts/WP-KERNEL-STUDIO/studio-round/validator-R60-a4/probe_failures.json at 198f6dc4. Keep these results historical. Read each listed owner brief and referenced MT or spec clause. No MT claim or round verdict. See lane-smb-r60-followups-1.md. Recheck locations on the assigned base. Author your own compiling red tests from the descriptions, preserving all named cases, including hostile paths. Never commit validator sources or change validator expectations. Record V4-06 failure classes, regex and complete site dispositions, review findings, exact proof/logs and residual risks in the lane file. Ask the lead before widening scope. Follow existing attribution, admission and diagnostics contracts. No new dependencies or Desktop wiring.

### SMB-BOARD-1 r60a4_a_p1_board connector-reattaches-to-reused-node-id (HIGH)

crates/hsk-studio-harness-view/src/view/board/write.rs:117-136 (board_layer_id skips live nodes and entries, not connector endpoints); view/layer_records.rs:46-48 (endpoints kept); view/board.rs:357-368

a connector broken by board.node.delete (and by Layers > Delete) reads state 'attached' once a new sticky takes the deleted id SLYR-...-000000000001 (left 'attached', right 'broken'), so moving the new node reroutes it

lane claim: connector with node and magnet endpoints, rerouted in the step; MT-33583/MT-33611 broken connector reported. Repair direction — mint ids no connector endpoint names, or tombstone endpoints on delete.

Original cases — hsk-studio-harness::r60a4_a_p1_board r60a4_a_a_connector_broken_by_a_delete_never_attaches_to_a_node_that_reuses_the_deleted_id; hsk-studio-harness::r60a4_a_p1_board r60a4_a_a_connector_broken_by_layers_delete_never_attaches_to_a_node_that_reuses_the_deleted_id

Evidence — h1-r60a4_a_p1_board.log (sha256 68cf40390b7fcdd1d78f9562ed383a1673637bd6ee00d54793cd97c996df4711)

### SMB-BOARD-1 r60a4_a_p2_board board-edit-mutates-duplicate-copy (HIGH)

crates/hsk-studio-harness-view/src/view/board/write.rs:528-534, :148-158 (path records rewritten in place); view/layers.rs:141-187 (Layers > Duplicate copies the payload's path ids)

board.node.move of a sticky moves its Layers > Duplicate copy (copy anchors 502,500.. after, 2,0.. before); board.node.set_fill recolours the copy (10,200,30 vs 255,235,153)

lane claim: typed board.* rows, each one step; edits change only the node they name. Repair direction — write in place only when no other layer names the path, else mint a fresh record.

Original cases — hsk-studio-harness::r60a4_a_p2_board r60a4_a_moving_a_board_node_leaves_its_duplicate_where_it_is; hsk-studio-harness::r60a4_a_p2_board r60a4_a_recolouring_a_board_node_leaves_its_duplicate_as_it_is

Evidence — h1-r60a4_a_p2_board.log (sha256 2305a8b832ebbfc7c9bb1ff837d98e0b5ec1f578905e6337d29eeea79b38ee87)

### SMB-BOARD-1 r60a4_a_p3_board undo-name-not-catalog-id (MEDIUM)

crates/hsk-studio-harness-view/src/view/board.rs:590-599; harness-core harness/containers.rs:613-633

board.add commits the undo name 'add_artboard Plan' (expected 'board.add'); the node rows are named by their catalog ids (control passed)

lane claim: each one step named by its catalog id; lead common ruling UNDO NAMES 2026-11-13. Repair direction — run board.add inside Run::catalog_step("board.add").

Original cases — hsk-studio-harness::r60a4_a_p3_board r60a4_a_board_add_is_named_by_its_catalog_id

Evidence — h1-r60a4_a_p3_board.log (sha256 54ff975d0fe493bed9f064f264d3bb3831131002acc1ac8d95c153ba6ea41fa7)

### SMB-FIX-LAYER-RECORD-PRUNE-1 r60a4_a_p2_prune instance-undo-leaves-orphan-records (MEDIUM)

crates/hsk-studio-harness-view/src/view/design/instance.rs:1138-1154 (redraw writes entries outside the step; the lane's 198f6dc4 comment at :1142-1143)

after undo of design.instance.switch_variant on the .fig fixture, records still name the copies the undo removed (design_node:SLYR-...19, text_layer:SLYR-...1a); switch + undo cycles grow the entries (15,11,11 vs 11,7,7)

lane claim: records of layers any structure step removes leave in that same undo step; undo restores, redo removes (the defect class: a record outliving its layer). Repair direction — write the redraw's entries inside its step (restructure_and_entries).

Original cases — hsk-studio-harness::r60a4_a_p2_prune r60a4_a_undo_of_a_design_file_instance_command_leaves_no_record_of_the_copies_it_removed; hsk-studio-harness::r60a4_a_p2_prune r60a4_a_switch_and_undo_cycles_keep_the_entries_level

Evidence — h1-r60a4_a_p2_prune.log (sha256 1905ae63e303c1108e76adf50ab754872713f14038f56d56080c5a08fad6b533)

### SMB-GUI-MENU-1 r60a4_e_p1_guimenu profile-shrinks-silently (MEDIUM)

crates/hsk-studio-harness-view/src/view/menu_tree.rs:297-327 (Profile::of re-derives from content); crates/hsk-studio-native-host/src/gui/mod.rs:1795-1799

deleting the last raster layer drops pixel_canvas from the profile (flags {pixel_canvas} -> {}) and the frame records no profile change (profile_changes 1 -> 1)

lane claim: grow-only profile (402d02eb); STU-SHL-048 never silently (lane notes F11); MT-34482. Repair direction — persist the profile (grow on add, explicit shrink only) or record every shrink.

Original cases — hsk-studio-native-host::r60a4_e_p1_guimenu r60a4_e_p1_profile_keeps_a_grown_flag_after_its_layers_are_deleted; hsk-studio-native-host::r60a4_e_p1_guimenu r60a4_e_p1_the_frame_never_loses_a_profile_flag_unrecorded

Evidence — h4-r60a4_e_p1_guimenu.log (sha256 6dc77eaf4262fc14126efce2f266515667d6f0bb361d629bcbdc97e9bddc5fee)

[SSD-20261215] Operator permits STUDIO_SSD_CAP_GB=440 for this repair pass only, STUDIO_BUILD_DISK=ssd. No cache deletion. Use the existing owner and disk lock. The 2026-11-07 capacity ruling permits READY handover on a pushed tip. Include exact board.add undo ID in its product tests. When integrating with SMB-MENU-EFFECT-BOARD-LEAVES-1 require exact history in the corresponding menu_effect_board_leaves test. Preserve the other lane's changes.

</topic>

<topic id="host-integration" status="active" ingestable="true" summary="host_integration block for this lane">

```json
{"schema_id": "hsk.studio_mt_host_integration@1", "direction_ref": "STUDIO-INTEGRATION-REFACTOR-INVENTORY-20261030", "spec_version": "v02.229", "gui_host": "Existing native-host GUI frame and profile receipts. No new UI or Desktop integration.", "gpu": "none", "diagnostics": {"internal_diagnostics": "Preserve typed refusals and existing bounded diagnostics, including host and model-visible receipts.", "flight_recorder": "none", "palmistry": "none"}, "control_descriptors": "none", "attribution": "Preserve existing actor attribution and catalog IDs. Retain one-step undo and redo.", "jobs": "Retain existing admission, frame receipts and one-step mutations.", "settings": "none", "refactor_exposure": "high"}
```

</topic>

<topic id="paths" status="active" summary="Owned paths">

## Owned paths (lane worktree `wt-studio-lanes/smb-pr-nudge-1`, branch `lane/smb-r60-a4-board-1`, base 1b840fd1a00a9a8eb2fd957480cb511fcc110790)

Under handshake-studio-assets/crates, using the existing hsk-studio- prefix — harness-view board, layer_records, layers, design/instance, menu_tree, profile and view state. native-host GUI frame for profile changes. harness-core containers and catalog step as needed. Tests in owning crates and harness. At integration only, the board.add assertion in harness/tests/menu_effect_board_leaves.rs.

</topic>

<topic id="proof" status="active" summary="Proof and run order">

## Proof

- Red first per item, proven red by running it; keep compiling red commits, a pushed red commit must compile the round units of the changed crates and direct dependents and fail only its own new tests.
- One bundled run on C: (`lane-check.sh --owner smb-pr-nudge-1`): step 0; harness-view [viewer], affected board, instance, undo and menu targets in harness [viewer] and native-host [document], harness-core if changed. Test both deletion paths, copies on move and fill, save, reopen, undo and redo. Retain grown flags until explicit shrink for the same document; all added regression targets; doctests if added.
- Before that bundled run, message the lead with your tip: read-only code-check and red-team agents inspect the diff first (HANDOFF topic workflow, item 10). Until then use `cargo check` and focused tests only, through `lane-check.sh` or a shell that sourced `builders/studio-env.sh`. A repo-local `target/` is a governance violation.
- Push when that run is green: rebase on `origin/codex/handshake-studio-assets`, `lane-check.sh --owner smb-pr-nudge-1 --per-sha HEAD~1` (the tip only, item 11), push on `PER_SHA_RESULT OK` with the guarded sha form.
- If origin moves after your bundled run: when the commits touch none of your crates, rebase, `--per-sha`, your new tests only, push; when they touch one of your crates, run that crate's suite once, then the same. Do not repeat whole runs for a move. The next full round proves the union.
- Set READY_FOR_VALIDATION on a pushed commit. Never claim PASS.

</topic>
