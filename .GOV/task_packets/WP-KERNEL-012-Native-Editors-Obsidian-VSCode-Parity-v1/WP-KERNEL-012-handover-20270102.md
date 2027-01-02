---
file_id: WP-KERNEL-012-handover-20270102
file_kind: handover
updated_at: 2027-01-02T04:31:00+01:00
---

<topic id="start-here" status="current" wp="WP-KERNEL-012">

# Handover for the next development lead (any model)

The Operator has no technical knowledge. Talk plain language, conclusion first, product and repo governance apart. They want microtasks finished and passed on their own criteria, fast: no extra tests, proofs or checks, no pictures, little paperwork. Adding features, accessibility and connections between parts is welcome. The MT files and packet.json win over this text. Agents of the old session do not exist for you: their unfinished work is in the worktree and in `Handshake_Artifacts/WP-KERNEL-012/handover/` (one short file per MT).

Places, all under `Handshake Worktrees/`:
- Kernel (governance): `wt-gov-kernel`, branch `gov_kernel`.
- Product: `wt-012-modules`, branch `feat/WP-KERNEL-012-modules`, base ead4413ec. `github` is the GitHub remote; `origin` is a local folder. GitHub's `feat/WP-KERNEL-012` was fast-forwarded to 53cd821b1 (118 commits); push again after new commits. The branch is checked out in `app-next-1`, which must not be edited.
- Artifacts: `Handshake_Artifacts/WP-KERNEL-012`. Build folders: `C:/.temp/WP-KERNEL-012/modules/`.
- Build: `cargo +1.97.1-x86_64-pc-windows-msvc --locked`, `CARGO_INCREMENTAL=0`. Large builds one per disk through `Handshake_Artifacts/WP-KERNEL-012/teams/slot.sh`.

</topic>

<topic id="order" status="current" wp="WP-KERNEL-012">

# Order of work

1. Now: release build of the backend and the joint check (MT-120, 279, 299) from one tree; app and palmistry from the newest commit that compiles.
2. The owner opens three small projects and trusts their folders, then the one live run (`MT-225/modules/live-3/go.sh`), then the filter run of MT-225.
3. Independent checks for MT-120, 214 (AC214-9), 216, 217, 218, 225; then record them. MT-229 passes as soon as a build contains 99e31a92d.
4. Alongside, in the new window: MT-285 code editor, MT-295 terminal, MT-290 workbench, settings and dependencies (MT-299, 319).
5. MT-231 after MT-225 and MT-229, MT-232, HSKernel MT-233 to 255, MT-256, Loom MT-257 to 265, CastKit MT-266 to 274, last MT-275, 276, 277. Notes MT-284 to 320 as in `WP-KERNEL-012-microtask-rewrite-20270101.json`.

</topic>

<topic id="state" status="current" wp="WP-KERNEL-012">

# State on 2 January 2027, 04:30

- Nothing of this round counts as passed. The Operator withdrew MT-185, 214, 219, 221, 222 and 230 on 2 January 2027: "my app is still not woirking not a single mt is passed correctly". Their earlier checks are on record in each file.
- Each MT in work has `progress_20270102` in its file: commits, what is done, what is open.
- The new window opens as the real product but is still empty (one frame drawn); nothing of the editors is in it yet, the work on that has just started.
- SurrealDB stays at 3.2.0 for the release build, unless 3.3.5 is complete first. 3.3.5 refused one place in the schema, which is repaired; it has not started yet.
- Kumihimo (the reusable drawing component) with MT-213 and MT-297 is built, not released in the Portal Asset Library. Branches `codex/asset-1c692375fdd14c4bae66437320d88d0b` (effa8a85) and `codex/asset-9e665607e80f47708d0585b2c2f845c9` (368a199c); remove them only after the code is merged here AND the release is read back from the Library.

</topic>

<topic id="operator-rules" status="current" wp="WP-KERNEL-012">

# What the Operator decided

- Only SurrealDB. Test code and SQL in the product may go; every other whole file needs their yes on the exact list first.
- Studio is paused: its worktrees, branches and cargo folders are not touched.
- Never commit: `hsk-studio-gui-gesture-gate-1.json`, `tools/lead/__pycache__/`, `refund-claim-20261021.md`.
- Build what each microtask says and meet its criteria. The lead adds no rules, limits, checks or waiting of its own.
- No new branches, stashes, force pushes or changes to main. Downloads, deletions, money, clear changes in daily use and the Master Spec need their yes.
- Windows open only on the hidden desktop and never take the focus. Do not reduce the flight recorder.
- Notes is stock Obsidian and stock VS Code in one, looks like VS Code, nested windows that later show other modules. Notes live in the database, export on demand; project paperwork is managed by Handshake. Everything in WP-KERNEL-012, no technical debt. No Ghidra clone.
- All dependencies come with a fresh install; Settings has a sub tab Notes with a sub tab for its dependencies.
- Approvals with their limits are recorded in packet.json, MT-213, MT-297, MT-218 and MT-319.

</topic>

<topic id="to-ask" status="current" wp="WP-KERNEL-012">

# Still to ask the Operator, not urgent

- Temporary branches for small repairs in handshake_text_mechanics and handshake_diff_merge.
- Cleanup of test data: `MT-225/probe`, `MT-120/probe`, `note-text-trial/db`, the MT-219 run databases, `C:/.temp/hsk-live1-la`, `C:/.temp/WP-KERNEL-012/git-trial`, `modules/mt216-tree`, `mt216-kt`, `p-keys`, `.codex_tmp_file` in the product root, and four Windows credential entries for member enrollment (aa7782c4, 650cd2b2, 4c3e83f4, 6d1bf18e).
- A typing test of five minutes in the new window, once it opens.
- Decided by the Operator on 2 January ("Yes, use both"): the new window uses Cabinet for file trees and Handpick for the search bar. MT-291 (Cabinet) and MT-290 with MT-201 (Handpick). Keep what the tree and the search bar can do today.
- MT-299: four groups of settings are left out without the Operator's agreement: telemetry, "Override config folder", "Saved secrets", GitHub sign-in. They count as open, not as left out, until the Operator decides.
- Asked on 2 January, no answer yet: delete src/frontend/handshake_app_pages/start_page (65 lines, made on 2 January in 38fe1959e, no users found).
- To ask once the notes are mounted: delete api/knowledge_crdt.rs (three old routes without a caller).
- Ready to do: the note trial of MT-284 has succeeded, renaming included (15,000 links in 5,000 notes: 14 s). The Operator approved the text of WP-KERNEL-012-spec-changes-draft-20270101.md for that moment; it can go into the Master Spec now.
- Without an owner: the overview of models in the window (AC280-2).
- MT-321, a core feature for the Operator ("i really want it usable in wp kernel 012"): Handpick as the one search bar that turns into a quick note when nothing is found, as in Handshake Portal. The Operator's words and the criteria are in MT-321.json, the inspection of the Portal and the asset in handover/MT-321.md. It comes after the sign-in and the notes. Temporary branches for Handpick (MT-321) and Cabinet (MT-322) are approved: "branches approved if the get merged and removed after." Write their names in the MT file and remove them under the condition there.
- MT-322 belongs to MT-321 and is just as important to the Operator: Cabinet as Windows Explorer or Finder (new folder in place with its name ready to type, drag, rename, remove, little text), Quick notes at the top of the tree, and one Notes Media folder that is set on the tab Notes of the settings of Handshake. Do not copy the way Handshake Portal does this.
- MT-120: the backend of 2 January (06:3x, in MT-218/release/joint) has revision 182; the branch gets it from the agent of MT-284, as the first commit of the next backend source. AC-120-2 has no proof yet: run only_the_account_that_saved_claims_the_receipt once, together with that next build.

</topic>
