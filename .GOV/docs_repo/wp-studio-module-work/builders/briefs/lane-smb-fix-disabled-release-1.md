---
file_id: LANE-SMB-FIX-DISABLED-RELEASE-1
file_kind: lane_brief
updated_at: 2026-12-15T04:23:58Z
wp: WP-KERNEL-STUDIO
lane: SMB-FIX-DISABLED-RELEASE-1
lane_file: builders/lanes/hsk-studio-fix-disabled-release-1.json
crates: kumihimo-ui
model: codex
effort: high
binding_rules: builders/briefs/wave-parity-2-common.md (HOST INTEGRATION (1)-(7), rules 4a-4e, PUSH SAFETY, RUN LOGS, RED COMMITS with lane-check --per-sha, loop cap, lane worktree)
---

<topic id="target" status="active" summary="Refuse release after disable during a press">

## Target

[SMB-FIX-DISABLED-RELEASE-1] At d32d0574 crates/kumihimo-ui/src/tree.rs:541-545 matches author identity alone after a rebuild. Follow kumihimo-ui/src/tree.rs:518 and tests/refusals_and_focus.rs:8-36 upstream. Test direct and ancestor disability on release, clearing the press, and successful enabled clicks. Preserve disabled hit information used by native-host/src/gui/mod.rs for remedies. V4-06 sweep the crate for 'pointer_up|hit_test' and record each disposition. See GUI build-order B0-B5 in the existing owner brief. No MT changes.

Use the canonical Kumihimo/product implementation at codex/handpick 3da67c7a as the repair source. Keep Studio-specific behavior. No dependencies, packaging, host integration, RF-12, new asset or branch promotion. No MT claim. Review the current owner brief SMB-UI-TREE-1 and its spec anchors. No new catalog commands. Respect the wider pause.

</topic>

<topic id="host-integration" status="active" ingestable="true" summary="host_integration block for this lane">

```json
{"schema_id": "hsk.studio_mt_host_integration@1", "direction_ref": "STUDIO-INTEGRATION-REFACTOR-INVENTORY-20261030", "spec_version": "v02.229", "gui_host": "none", "gpu": "none", "diagnostics": {"internal_diagnostics": "Preserve existing behavior and refusal reporting.", "flight_recorder": "none", "palmistry": "none"}, "control_descriptors": "none", "attribution": "not_applicable", "jobs": "none", "settings": "none", "refactor_exposure": "low"}
```

</topic>

<topic id="paths" status="active" summary="Owned paths">

## Owned paths (lane worktree `wt-studio-lanes/smb-type-authored-token-1`, branch `lane/smb-fix-disabled-release-1`, base d32d0574a827b9bc71eb38e0149b84b1ced36a7a)

Only crates/kumihimo-ui/src/tree.rs and crates/kumihimo-ui/tests/tree.rs.

</topic>

<topic id="proof" status="active" summary="Proof and run order">

## Proof

- Red first per item, proven red by running it; keep compiling red commits, a pushed red commit must compile the round units of the changed crates and direct dependents and fail only its own new tests.
- One bundled run on D: (`lane-check.sh --owner smb-type-authored-token-1 --disk d`): step 0; cargo nextest run -p kumihimo-ui; doctests if added.
- Before that bundled run, message the lead with your tip: read-only code-check and red-team agents inspect the diff first (HANDOFF topic workflow, item 10). Until then use `cargo check` and focused tests only, through `lane-check.sh` or a shell that sourced `builders/studio-env.sh`. A repo-local `target/` is a governance violation.
- Push when that run is green: rebase on `origin/codex/handshake-studio-assets`, `lane-check.sh --owner smb-type-authored-token-1 --disk d --per-sha HEAD~1` (the tip only, item 11), push on `PER_SHA_RESULT OK` with the guarded sha form.
- If origin moves after your bundled run: when the commits touch none of your crates, rebase, `--per-sha`, your new tests only, push; when they touch one of your crates, run that crate's suite once, then the same. Do not repeat whole runs for a move. The next full round proves the union.
- Set READY_FOR_VALIDATION on a pushed commit. Never claim PASS.

</topic>
