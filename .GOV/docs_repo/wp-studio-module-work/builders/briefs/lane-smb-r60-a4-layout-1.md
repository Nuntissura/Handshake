---
file_id: LANE-SMB-R60-A4-LAYOUT-1
file_kind: lane_brief
updated_at: 2026-12-15T04:42:04Z
wp: WP-KERNEL-STUDIO
lane: SMB-R60-A4-LAYOUT-1
lane_file: builders/lanes/hsk-studio-r60-a4-layout-1.json
crates: press-read, layout, harness-view, harness
model: codex
effort: high
binding_rules: builders/briefs/wave-parity-2-common.md (HOST INTEGRATION (1)-(7), rules 4a-4e, PUSH SAFETY, RUN LOGS, RED COMMITS with lane-check --per-sha, loop cap, lane worktree)
---

<topic id="target" status="active" summary="PDF text retention, layout overrides, geometry and export admission">

## Target

Reconcile the Operator's 2026-12-15 request for all 18 failed probe findings and six paused branches. This lane covers only the cases below. Source is Handshake_Artifacts/WP-KERNEL-STUDIO/studio-round/validator-R60-a4/probe_failures.json at 198f6dc4. Keep these results historical. Read each listed owner brief and referenced MT or spec clause. No MT claim or round verdict. See lane-smb-r60-followups-1.md. Recheck locations on the assigned base. Author your own compiling red tests from the descriptions, preserving all named cases, including hostile paths. Never commit validator sources or change validator expectations. Record V4-06 failure classes, regex and complete site dispositions, review findings, exact proof/logs and residual risks in the lane file. Ask the lead before widening scope. Follow existing attribution, admission and diagnostics contracts. No new dependencies or Desktop wiring.

### SMB-TYPE-CHARACTER-ATTRIBUTES-1 r60a4_d_p3_charattr actualtext-copied-per-glyph-unbounded (HIGH)

crates/hsk-studio-press-read/src/vector_read.rs:513-518 (draw_glyph clones the innermost /ActualText into every glyph)

a 38,826-byte PDF (one 4096-char /ActualText over 20,000 glyphs) makes read_vector_document retain 81,920,000 bytes of ActualText (20,000 copies); at MAX_VECTOR_ITEMS 200,000 and 4-byte chars about 3.2 GB

lane claim: case transforms under /ActualText (press-read reads, bounded); V4-01/V4-02 aggregate bound before allocating. Repair direction — share one value per span (Arc<str>) or charge retained ActualText bytes to an aggregate budget.

Original cases — hsk-studio-press-read::r60a4_d_p3_charattr r60a4_d_one_actual_text_over_many_glyphs_is_not_copied_per_glyph

Evidence — h4-r60a4_d_p3_charattr.log (sha256 6a4773c274d068789ce08995642ee6fd56fcdeca77eb42fe2b21c02bd5441d3d)

### SMB-TYPE-CHARACTER-ATTRIBUTES-1 r60a4_d_p2_charattr insertion-point-read-disagrees-with-typing (MEDIUM)

crates/hsk-studio-harness-view/src/layout_ui.rs:1573 (start == end reads the byte after the point) vs crates/hsk-studio-layout/src/textflow.rs:331-340 (typed text takes the attributes before)

at an override's end the insertion-point read says tracking 0.0 while a character typed there gets 50.0; at its start the read says 50.0 and the typed character gets 0.0

lane claim: the STU-TYP-222 mixed read (effective values, defaulted, insertion point). Repair direction — read the attributes typed text would take (the byte before the point, the lane's own edit rule).

Original cases — hsk-studio-harness::r60a4_d_p2_charattr r60a4_d_insertion_point_read_at_an_override_end_matches_the_typed_character; hsk-studio-harness::r60a4_d_p2_charattr r60a4_d_insertion_point_read_at_an_override_start_matches_the_typed_character

Evidence — h1-r60a4_d_p2_charattr.log (sha256 bfd6d6ea463b4ce83c51c4e9ca015bc413ed010f81840b8dee57e52a42220fd3)

### SMB-TYPE-CHARACTER-ATTRIBUTES-1 r60a4_d_p2_charattr cell-story-override-blocks-cell-edit (MEDIUM)

crates/hsk-studio-harness-view/src/layout_ui/tables.rs:174 (cell edits do not move overrides); session layout records check

after layout.set_character_attributes (tracking 10, bytes 0..5) on a table cell's story, layout.table.set_cell_text with a shorter text is refused layout_records_rejected; the named cut 'cell stories: overrides not moved' does not say an ordinary edit is then refused

lane claim: per-range overrides as Folio records that follow text edits; the delete cascade drops overrides. Repair direction — clip or drop the cell story's overrides in the cell edit's step.

Original cases — hsk-studio-harness::r60a4_d_p2_charattr r60a4_d_a_cell_story_override_does_not_block_a_later_cell_edit

Evidence — h1-r60a4_d_p2_charattr.log (sha256 bfd6d6ea463b4ce83c51c4e9ca015bc413ed010f81840b8dee57e52a42220fd3)

### SMB-LAYOUT-PDF-HOST-1 r60a4_f_p4_layoutpdf layout-export-not-admitted-bound-port (HIGH)

crates/hsk-studio-harness-view/src/view/layout_export.rs:968-985 (as_export_job uses job_admission(), resource-less with nothing open) with view/job_admission.rs:213-218

with a saturated host port bound (set_job_port) and a sized layout opened with nothing open, layout.export_pdf writes the PDF and render_pdf_page writes the PNG; the bound port is asked 0 times

lane claim: each export or render is one job admitted through the viewer's session JobPort before any work; HOST INTEGRATION (6); lead ruling 2026-11-12 resource-less admission is not accepted. Repair direction — admit layout exports through job_admission_of a derived resource, as SMB-R60-FOLLOWUPS-1 did.

Original cases — hsk-studio-harness::r60a4_f_p4_layoutpdf r60a4_f_p4a_layout_pdf_with_no_document_open_asks_the_bound_port_before_writing; hsk-studio-harness::r60a4_f_p4_layoutpdf r60a4_f_p4b_render_pdf_page_with_no_document_open_asks_the_bound_port_before_writing

Evidence — h1-r60a4_f_p4_layoutpdf.log (sha256 0fccbe57bf3eddb924764e3e6a84ca7e8323b59084789497d86debf479d80bce)

### SMB-TYPE-INDENT-SPACING-1 r60a4_d_p1_negspace negative-space-table-cell-extent (MEDIUM)

crates/hsk-studio-layout/src/table.rs:364 (cell content height from the last line), :641 (cell vertical justification block first/last line); story_tables.rs:76-80; endnotes.rs:298-301

a table cell 'a/b/c' with paragraph c at space_before -1000 pt: the row is 12 pt and line b is lost from the cell (lines at 10,10, not 10,22,10, none overset); with Bottom justification in a 40 pt row line b lands at 50..52, outside the row

lane claim: STU-TYP-185 space before/after signed (pt, finite, no bound) composed by every composer; the R60-a3 i34 class (negative space places lines outside their container) on the table-cell path; SMB-FIX-NEGATIVE-SPACE-1 floored threaded frames only (its V4-06 sweep lists threaded_reflow.rs sites only). Repair direction — use the deepest line bottom and min/max block at the table, anchored-table and endnote sites.

Original cases — hsk-studio-layout::r60a4_d_p1_negspace r60a4_d_a_cell_with_a_lifted_last_paragraph_is_as_tall_as_its_deepest_line; hsk-studio-layout::r60a4_d_p1_negspace r60a4_d_cell_vertical_justification_keeps_a_lifted_cell_inside_its_row

Evidence — h4-r60a4_d_p1_negspace.log (sha256 57ddc75b0f29ff2498812410baafa681edee1c41e7f632fd2c9265311ad54d5b)

</topic>

<topic id="host-integration" status="active" ingestable="true" summary="host_integration block for this lane">

```json
{"schema_id": "hsk.studio_mt_host_integration@1", "direction_ref": "STUDIO-INTEGRATION-REFACTOR-INVENTORY-20261030", "spec_version": "v02.229", "gui_host": "none", "gpu": "none", "diagnostics": {"internal_diagnostics": "Preserve typed refusals and existing bounded diagnostics, including host and model-visible receipts.", "flight_recorder": "none", "palmistry": "none"}, "control_descriptors": "none", "attribution": "Preserve existing actor attribution and catalog IDs. Retain one-step undo and redo.", "jobs": "Use the bound viewer JobPort and a derived resource for both export and rendering. Reject before work on refusal.", "settings": "none", "refactor_exposure": "high"}
```

</topic>

<topic id="paths" status="active" summary="Owned paths">

## Owned paths (lane worktree `wt-studio-lanes/smb-layout-blank-line-lookups-1`, branch `lane/smb-r60-a4-layout-1`, base 1b840fd1a00a9a8eb2fd957480cb511fcc110790)

Under handshake-studio-assets/crates, using the existing hsk-studio- prefix — press-read vector_read and glyph representation, layout table, story_tables and endnotes, harness-view layout_ui, layout_ui/tables and view/layout_export. Tests in owning crates and harness.

</topic>

<topic id="proof" status="active" summary="Proof and run order">

## Proof

- Red first per item, proven red by running it; keep compiling red commits, a pushed red commit must compile the round units of the changed crates and direct dependents and fail only its own new tests.
- One bundled run on D: (`lane-check.sh --owner smb-layout-blank-line-lookups-1 --disk d`): step 0; press-read and layout suites, harness-view [viewer] and harness [viewer] affected layout and type binaries. Preserve ActualText semantics with bounded unique storage. Verify refusal before file creation; all added regression targets; doctests if added.
- Before that bundled run, message the lead with your tip: read-only code-check and red-team agents inspect the diff first (HANDOFF topic workflow, item 10). Until then use `cargo check` and focused tests only, through `lane-check.sh` or a shell that sourced `builders/studio-env.sh`. A repo-local `target/` is a governance violation.
- Push when that run is green: rebase on `origin/codex/handshake-studio-assets`, `lane-check.sh --owner smb-layout-blank-line-lookups-1 --disk d --per-sha HEAD~1` (the tip only, item 11), push on `PER_SHA_RESULT OK` with the guarded sha form.
- If origin moves after your bundled run: when the commits touch none of your crates, rebase, `--per-sha`, your new tests only, push; when they touch one of your crates, run that crate's suite once, then the same. Do not repeat whole runs for a move. The next full round proves the union.
- Set READY_FOR_VALIDATION on a pushed commit. Never claim PASS.

</topic>
