---
file_id: LANE-SMB-R60-A4-WEB-1
file_kind: lane_brief
updated_at: 2026-12-15T04:42:04Z
wp: WP-KERNEL-STUDIO
lane: SMB-R60-A4-WEB-1
lane_file: builders/lanes/hsk-studio-r60-a4-web-1.json
crates: harness-core, harness
model: codex
effort: high
binding_rules: builders/briefs/wave-parity-2-common.md (HOST INTEGRATION (1)-(7), rules 4a-4e, PUSH SAFETY, RUN LOGS, RED COMMITS with lane-check --per-sha, loop cap, lane worktree)
---

<topic id="target" status="active" summary="Web move, scan, locked-region and BOM regressions">

## Target

Reconcile the Operator's 2026-12-15 request for all 18 failed probe findings and six paused branches. This lane covers only the cases below. Source is Handshake_Artifacts/WP-KERNEL-STUDIO/studio-round/validator-R60-a4/probe_failures.json at 198f6dc4. Keep these results historical. Read each listed owner brief and referenced MT or spec clause. No MT claim or round verdict. See lane-smb-r60-followups-1.md. Recheck locations on the assigned base. Author your own compiling red tests from the descriptions, preserving all named cases, including hostile paths. Never commit validator sources or change validator expectations. Record V4-06 failure classes, regex and complete site dispositions, review findings, exact proof/logs and residual risks in the lane file. Ask the lead before widening scope. Follow existing attribution, admission and diagnostics contracts. No new dependencies or Desktop wiring.

### SMB-WEB-SITE-2 r60a4_c_p1_website2 move-backslash-spelling-unreported (MEDIUM)

crates/hsk-studio-harness-core/src/web_site.rs:1823-1843 (left_denied splits on '/' only)

web.move_file is accepted complete=true with left_denied [] while index.html still loads the old place through img\hero.png (and img%5Chero.png); the R60-a3 h1 probe still fails on its backslash case

lane claim: change-link with case and percent spellings, engine-denied spellings left_denied, complete=false; R60-a3 probe leads on SMB-WEB-SITE-1 code fixed. Repair direction — normalise '\' and %5C before testing a denied reference; list it left_denied.

Original cases — hsk-studio-harness::r60a4_c_p1_website2 r60a4_c_a_backslash_spelling_is_never_left_unreported; hsk-studio-harness::r60a4_c_p1_website2 r60a4_c_a_percent_5c_spelling_is_never_left_unreported

Evidence — h3-r60a4_c_p1_website2.log (sha256 f3e328180e9fdd59493444f4525c9150729d8ff2636eb4c965864313b52fe30e)

### SMB-WEB-SITE-2 r60a4_c_p2_website2 skipped-site-files-unreported (MEDIUM)

crates/hsk-studio-harness-core/src/web_site.rs:1847-1849 (not_scanned keeps page and sheet roles only), :4089 (synchronize drops walk.skipped)

a move is accepted complete=true, not_scanned [] while 'my pages/about.html' still loads img/hero.png; web.synchronize put applies complete=true with no row for 'about us.html', which never reached the target; the R60-a3 h4 probe still fails

lane claim: the R60-a3 probe leads on SMB-WEB-SITE-1 code fixed (h4 site-graph-skips-non-portable-names); web.synchronize put/get with plan digest. Repair direction — carry skipped folders and files into not_scanned and the sync receipt (complete=false).

Original cases — hsk-studio-harness::r60a4_c_p2_website2 r60a4_c_a_page_in_a_skipped_folder_makes_the_move_receipt_incomplete; hsk-studio-harness::r60a4_c_p2_website2 r60a4_c_a_sync_put_never_skips_a_site_file_silently

Evidence — h3-r60a4_c_p2_website2.log (sha256 11215ff50fa9e030915bda64ce0babe9f872f21f3c3b7fb5316b15d3690460d0)

### SMB-WEB-SITE-2 r60a4_c_p4_website2 locked-region-guard-fails-open (MEDIUM)

crates/hsk-studio-harness-core/src/web_site.rs:3083-3091 (locked_guard returns Ok when the instance markup no longer reads)

after an allowed edit inserts a marker comment inside an editable region, an edit of the locked text (web.remove_attribute) is accepted

lane claim: STU-WEB-094 locked-region guard on every write path. Repair direction — fail closed when the instance no longer reads as the same instance.

Original cases — hsk-studio-harness::r60a4_c_p4_website2 r60a4_c_the_locked_region_guard_survives_a_marker_inserted_in_an_editable_region

Evidence — h3-r60a4_c_p4_website2.log (sha256 9925b6fe5baf3c6fc861aa94fa996cf35828ccb801845638637da05e1da9d275)

### SMB-WEB-CODE-1 r60a4_c_p5_webcode bom-open-page-blocks-site-writers (MEDIUM)

crates/hsk-studio-harness-core/src/web_commands.rs:434-437 (web.open strips the BOM; the site walk and open_on_disk keep it)

with an unchanged BOM page open, web.move_file is refused document_changed_on_disk (also change_link, template and library updates per the code read)

lane claim: every edit one named undo step, saved and reopened (review F10 BOM handling); SMB-WEB-SITE-1/2 site writers. Repair direction — compare disk text with the BOM state in the digest.

Original cases — hsk-studio-harness::r60a4_c_p5_webcode r60a4_c_an_open_bom_page_never_blocks_a_site_move

Evidence — h3-r60a4_c_p5_webcode.log (sha256 12cd451adae8e58515b9a0a69b34ae0be8b1c053f4c21294c79922c0454d2462)

### SMB-WEB-SITE-1 r60a3_h_p1_probe move-leaves-a-reference-to-from-broken (MEDIUM)

crates/hsk-studio-harness-core/src/web_site.rs:1823-1843 (a reference spelled with a backslash is neither rewritten nor listed)

the R60-a3 h1 probe at 198f6dc4: its base-href case is fixed, its backslash case still fails: web.move_file of img/hero.png is accepted with receipt complete=true, changed [], left_denied [] while index.html loads img\hero.png

lane claim: web.move_file update-links-on-move with a receipt (R60-a3 probe failure h1, class move-leaves-a-reference-to-from-broken). Repair direction — normalise backslash and %5C before matching from; rewrite or list left_denied (complete=false).

Original cases — hsk-studio-harness::r60a3_h_p1_probe r60a3_h_p1_a_move_never_leaves_a_denied_reference_to_from

Evidence — h3-a3_h1.log (sha256 bc78c37d24c648de6116f1d393592c3480edc44b2ea37259d1793e0f0e92fd8d)

</topic>

<topic id="host-integration" status="active" ingestable="true" summary="host_integration block for this lane">

```json
{"schema_id": "hsk.studio_mt_host_integration@1", "direction_ref": "STUDIO-INTEGRATION-REFACTOR-INVENTORY-20261030", "spec_version": "v02.229", "gui_host": "none", "gpu": "none", "diagnostics": {"internal_diagnostics": "Preserve typed refusals and existing bounded diagnostics, including host and model-visible receipts.", "flight_recorder": "none", "palmistry": "none"}, "control_descriptors": "none", "attribution": "Preserve existing actor attribution and catalog IDs. Retain one-step undo and redo.", "jobs": "Preserve the host-bound web writer and sync job admissions, including denial before work.", "settings": "none", "refactor_exposure": "high"}
```

</topic>

<topic id="paths" status="active" summary="Owned paths">

## Owned paths (lane worktree `wt-studio-lanes/smb-type-authored-token-1`, branch `lane/smb-r60-a4-web-1`, base 1b840fd1a00a9a8eb2fd957480cb511fcc110790)

Under handshake-studio-assets/crates, using the existing hsk-studio- prefix — harness-core/src/web_site.rs, web_commands.rs and own web helpers. Tests in owning crates and harness.

</topic>

<topic id="proof" status="active" summary="Proof and run order">

## Proof

- Red first per item, proven red by running it; keep compiling red commits, a pushed red commit must compile the round units of the changed crates and direct dependents and fail only its own new tests.
- One bundled run on D: (`lane-check.sh --owner smb-type-authored-token-1 --disk d`): step 0; harness-core suite, harness web_code, web_host, web_site and web_site_depth. Preserve BOM data and base-href cases; all added regression targets; doctests if added.
- Before that bundled run, message the lead with your tip: read-only code-check and red-team agents inspect the diff first (HANDOFF topic workflow, item 10). Until then use `cargo check` and focused tests only, through `lane-check.sh` or a shell that sourced `builders/studio-env.sh`. A repo-local `target/` is a governance violation.
- Push when that run is green: rebase on `origin/codex/handshake-studio-assets`, `lane-check.sh --owner smb-type-authored-token-1 --disk d --per-sha HEAD~1` (the tip only, item 11), push on `PER_SHA_RESULT OK` with the guarded sha form.
- If origin moves after your bundled run: when the commits touch none of your crates, rebase, `--per-sha`, your new tests only, push; when they touch one of your crates, run that crate's suite once, then the same. Do not repeat whole runs for a move. The next full round proves the union.
- Set READY_FOR_VALIDATION on a pushed commit. Never claim PASS.

</topic>
