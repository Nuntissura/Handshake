---
file_id: LANE-SMB-R60-A4-EFFECTS-1
file_kind: lane_brief
updated_at: 2026-12-15T04:58:32Z
wp: WP-KERNEL-STUDIO
lane: SMB-R60-A4-EFFECTS-1
lane_file: builders/lanes/hsk-studio-r60-a4-effects-1.json
crates: harness-view, harness-core, harness
model: codex
effort: high
binding_rules: builders/briefs/wave-parity-2-common.md (HOST INTEGRATION (1)-(7), rules 4a-4e, PUSH SAFETY, RUN LOGS, RED COMMITS with lane-check --per-sha, loop cap, lane worktree)
---

<topic id="target" status="active" summary="DNG packet preservation, undo names and filter admission">

## Target

Reconcile the Operator's 2026-12-15 request for all 18 failed probe findings and six paused branches. This lane covers only the cases below. Source is Handshake_Artifacts/WP-KERNEL-STUDIO/studio-round/validator-R60-a4/probe_failures.json at 198f6dc4. Keep these results historical. Read each listed owner brief and referenced MT or spec clause. No MT claim or round verdict. See lane-smb-r60-followups-1.md. Recheck locations on the assigned base. Author your own compiling red tests from the descriptions, preserving all named cases, including hostile paths. Never commit validator sources or change validator expectations. Record V4-06 failure classes, regex and complete site dispositions, review findings, exact proof/logs and residual risks in the lane file. Ask the lead before widening scope. Follow existing attribution, admission and diagnostics contracts. No new dependencies or Desktop wiring.

### SMB-PS-FILTER-ADJUST-COMMANDS-1 r60a4_b_p2_psfilter dng-packet-refused-without-crop (MEDIUM)

crates/hsk-studio-harness-view/src/view/develop.rs:912-923 (dng_xmp_with_crop sends every caller packet through the lrcat codec)

with no develop crop a caller XMP packet develop accepts (one 70,000-byte attribute value) refuses the DNG export xmp_invalid (xmp_text_too_long); before this lane it was embedded byte for byte

lane capabilities STU-RAW-015: caller packet kept byte for byte without a crop, as before. Repair direction — no crop: embed the caller's packet unchanged.

Original cases — hsk-studio-harness::r60a4_b_p2_psfilter r60a4_b_a_dng_export_without_a_crop_embeds_a_valid_caller_packet_byte_for_byte

Evidence — h2-r60a4_b_p2_psfilter.log (sha256 8dbeb531466b8554439509dbc761cfbab12460494b4d3bf5cb345d2ac8a7e4b5)

### SMB-PS-FILTER-ADJUST-COMMANDS-1 r60a4_b_p1_psfilter undo-name-not-catalog-id (MEDIUM)

crates/hsk-studio-harness-view/src/view/place.rs:539 (Run::set_tiles_and_entry); harness-core harness.rs:1886 (label '{op} {token}')

effect.apply commits the undo name 'effect.apply raster_records', not the catalog id 'effect.apply' (and under command layer.set_tiles_and_entry)

lead common ruling UNDO NAMES 2026-11-13 (an undo name is the catalog id; every committed undo name is a catalog row). Repair direction — commit effect.*/adjustment.edit through Run::set_entry_step with the catalog id.

Original cases — hsk-studio-harness::r60a4_b_p1_psfilter r60a4_b_effect_rows_commit_under_their_catalog_id

Evidence — h2-r60a4_b_p1_psfilter.log (sha256 925d7034de925c9c26e3044e3b7d719ab6114be2cec7a5004279030f48d41b03)

### SMB-PS-FILTER-ADJUST-COMMANDS-1 r60a4_b_p3_psfilter accepted-smart-filter-unrenderable-after-move (MEDIUM)

crates/hsk-studio-harness-view/src/view/place.rs:1137-1189 (transform.move rewrites tiles, keeps the stack); view/raster_effects.rs:957-966 (admission)

after effect.apply admits a liquify entry, a legal transform.move across a 256-pixel cell leaves the document unexportable: render_cpu InvalidPlan(SmartFilterParameter { node: 4 })

lane claim: render admission at the command; lead ruling F1 (an accepted command never leaves the export refused). Repair direction — re-admit the stack on transform (typed refusal) or move the mesh with the content.

Original cases — hsk-studio-harness::r60a4_b_p3_psfilter r60a4_b_a_moved_layer_with_an_accepted_liquify_entry_still_exports

Evidence — h2-r60a4_b_p3_psfilter.log (sha256 2aa6f877f41c5af06637cc69c0c231724bbde29115bbcca3c517e924bfe6c424)

[SSD-20261215] Operator permits STUDIO_SSD_CAP_GB=440 for this repair pass only, STUDIO_BUILD_DISK=ssd. No cache deletion. Use the existing owner and disk lock. The 2026-11-07 capacity ruling permits READY handover on a pushed tip. Include exact effect.toggle undo ID in its product tests. When integrating with SMB-MENU-EFFECT-BOARD-LEAVES-1 require exact history in the corresponding menu_effect_board_leaves test. Preserve the other lane's changes.

</topic>

<topic id="host-integration" status="active" ingestable="true" summary="host_integration block for this lane">

```json
{"schema_id": "hsk.studio_mt_host_integration@1", "direction_ref": "STUDIO-INTEGRATION-REFACTOR-INVENTORY-20261030", "spec_version": "v02.229", "gui_host": "none", "gpu": "none", "diagnostics": {"internal_diagnostics": "Preserve typed refusals and existing bounded diagnostics, including host and model-visible receipts.", "flight_recorder": "none", "palmistry": "none"}, "control_descriptors": "none", "attribution": "Preserve existing actor attribution and catalog IDs. Retain one-step undo and redo.", "jobs": "Preserve host job admission for adjustments and transforms, checking admission before committing changes.", "settings": "none", "refactor_exposure": "high"}
```

</topic>

<topic id="paths" status="active" summary="Owned paths">

## Owned paths (lane worktree `wt-studio-lanes/smb-layout-composer-depth-1`, branch `lane/smb-r60-a4-effects-1`, base 1b840fd1a00a9a8eb2fd957480cb511fcc110790)

Under handshake-studio-assets/crates, using the existing hsk-studio- prefix — harness-view view/develop, place, raster_effects, related smart filter helpers, harness-core src/harness.rs for step attribution only. Tests in owning crates and harness. At integration only, the effect.toggle assertion in harness/tests/menu_effect_board_leaves.rs.

</topic>

<topic id="proof" status="active" summary="Proof and run order">

## Proof

- Red first per item, proven red by running it; keep compiling red commits, a pushed red commit must compile the round units of the changed crates and direct dependents and fail only its own new tests.
- One bundled run on C: (`lane-check.sh --owner smb-layout-composer-depth-1`): step 0; harness-view [viewer], affected DNG, effects, adjustment and movement harness [viewer] tests, harness-core if changed. Preserve cropped XMP handling and document state on refusal; all added regression targets; doctests if added.
- Before that bundled run, message the lead with your tip: read-only code-check and red-team agents inspect the diff first (HANDOFF topic workflow, item 10). Until then use `cargo check` and focused tests only, through `lane-check.sh` or a shell that sourced `builders/studio-env.sh`. A repo-local `target/` is a governance violation.
- Push when that run is green: rebase on `origin/codex/handshake-studio-assets`, `lane-check.sh --owner smb-layout-composer-depth-1 --per-sha HEAD~1` (the tip only, item 11), push on `PER_SHA_RESULT OK` with the guarded sha form.
- If origin moves after your bundled run: when the commits touch none of your crates, rebase, `--per-sha`, your new tests only, push; when they touch one of your crates, run that crate's suite once, then the same. Do not repeat whole runs for a move. The next full round proves the union.
- Set READY_FOR_VALIDATION on a pushed commit. Never claim PASS.

</topic>
