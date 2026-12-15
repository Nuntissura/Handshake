---
file_id: LANE-SMB-FIX-PENDING-STAGING-1
file_kind: lane_brief
updated_at: 2026-12-15T04:23:58Z
wp: WP-KERNEL-STUDIO
lane: SMB-FIX-PENDING-STAGING-1
lane_file: builders/lanes/hsk-studio-fix-pending-staging-1.json
crates: hsk-studio-vulkan
model: codex
effort: high
binding_rules: builders/briefs/wave-parity-2-common.md (HOST INTEGRATION (1)-(7), rules 4a-4e, PUSH SAFETY, RUN LOGS, RED COMMITS with lane-check --per-sha, loop cap, lane worktree)
---

<topic id="target" status="active" summary="Retain GPU staging until submitted work settles">

## Target

[SMB-FIX-PENDING-STAGING-1] At d32d0574 crates/hsk-studio-vulkan/src/owner.rs:523-527,1040-1044,1198-1202 a failed wait can leave submitted work using freed staging. Follow kumihimo-vulkan/src/owner.rs submission state, pending_staging and teardown ordering, including tests at 1313 onward. Cover upload and readback, failure before submit, uncertain waits, timeout, device loss, success and poison. Keep operation waits bounded. Preserve present behavior. V4-06 sweep 'submit_wait|destroy\(|device_wait_idle' across this crate including presenter and pass. Report any necessary scope extension to lead before editing. Read MT-36250 (AC-HOST-005/006 context only) and owner brief lines 25-34. Require validation on and zero unexpected errors for GPU tests, list and rule on warnings. No forced GPU hangs or foreground windows.

Use the canonical Kumihimo/product implementation at codex/handpick 3da67c7a as the repair source. Keep Studio-specific behavior. No dependencies, packaging, host integration, RF-12, new asset or branch promotion. No MT claim. Review the current owner brief SMB-VK-UI-PASS-1 and its spec anchors. No new catalog commands. Respect the wider pause.

</topic>

<topic id="host-integration" status="active" ingestable="true" summary="host_integration block for this lane">

```json
{"schema_id": "hsk.studio_mt_host_integration@1", "direction_ref": "STUDIO-INTEGRATION-REFACTOR-INVENTORY-20261030", "spec_version": "v02.229", "gui_host": "none", "gpu": "none", "diagnostics": {"internal_diagnostics": "Preserve existing behavior and refusal reporting.", "flight_recorder": "none", "palmistry": "none"}, "control_descriptors": "none", "attribution": "not_applicable", "jobs": "none", "settings": "none", "refactor_exposure": "low"}
```

</topic>

<topic id="paths" status="active" summary="Owned paths">

## Owned paths (lane worktree `wt-studio-lanes/smb-layout-blank-line-lookups-1`, branch `lane/smb-fix-pending-staging-1`, base d32d0574a827b9bc71eb38e0149b84b1ced36a7a)

Only crates/hsk-studio-vulkan/src/owner.rs including unit tests and if needed crates/hsk-studio-vulkan/tests/owner_offscreen.rs. The V4-06 sweep also found that UiPass::drop frees persistent staging after an unchecked idle wait (src/ui.rs:1544-1560). Include only its call to the canonical teardown helper, as in Kumihimo/product/kumihimo-vulkan/src/ui.rs:1501. Cover ui_pass in the bundle. Leave present.rs unchanged.

</topic>

<topic id="proof" status="active" summary="Proof and run order">

## Proof

- Red first per item, proven red by running it; keep compiling red commits, a pushed red commit must compile the round units of the changed crates and direct dependents and fail only its own new tests.
- One bundled run on D: (`lane-check.sh --owner smb-layout-blank-line-lookups-1 --disk d`): step 0; cargo nextest run -p hsk-studio-vulkan; doctests if added.
- Before that bundled run, message the lead with your tip: read-only code-check and red-team agents inspect the diff first (HANDOFF topic workflow, item 10). Until then use `cargo check` and focused tests only, through `lane-check.sh` or a shell that sourced `builders/studio-env.sh`. A repo-local `target/` is a governance violation.
- Push when that run is green: rebase on `origin/codex/handshake-studio-assets`, `lane-check.sh --owner smb-layout-blank-line-lookups-1 --disk d --per-sha HEAD~1` (the tip only, item 11), push on `PER_SHA_RESULT OK` with the guarded sha form.
- If origin moves after your bundled run: when the commits touch none of your crates, rebase, `--per-sha`, your new tests only, push; when they touch one of your crates, run that crate's suite once, then the same. Do not repeat whole runs for a move. The next full round proves the union.
- Set READY_FOR_VALIDATION on a pushed commit. Never claim PASS.

</topic>
