---
file_id: WP-KERNEL-012-handover-20270102
file_kind: handover
updated_at: 2027-01-02T09:00:00+01:00
---

<topic id="start-here" status="current" wp="WP-KERNEL-012">

# Handover for the next development lead (any model)

The Operator has no technical knowledge. Talk plain language, conclusion first, product and repo governance apart. They want microtasks finished and passed on their own criteria, fast: no extra tests, proofs or checks, no pictures, little paperwork. Adding features, accessibility and connections between parts is welcome. The MT files and packet.json win over this text. Agents of the old session do not exist for you: their unfinished work is in the worktree and in `Handshake_Artifacts/WP-KERNEL-012/handover/` (one short file per MT).

Places, all under `Handshake Worktrees/`:
- Kernel (governance): `wt-gov-kernel`, branch `gov_kernel`.
- Product: `wt-012-modules`, branch `feat/WP-KERNEL-012-modules`, base ead4413ec. `github` is the GitHub remote; `origin` is a local folder. GitHub's `feat/WP-KERNEL-012` gets every commit of it by fast-forward; push again after new commits. The branch is checked out in `app-next-1`, which must not be edited.
- Artifacts: `Handshake_Artifacts/WP-KERNEL-012`. Build folders: `C:/.temp/WP-KERNEL-012/modules/`.
- Build: `cargo +1.97.1-x86_64-pc-windows-msvc --locked`, `CARGO_INCREMENTAL=0`. Large builds one per disk through `Handshake_Artifacts/WP-KERNEL-012/teams/slot.sh`.

</topic>

<topic id="taken-over" status="current" wp="WP-KERNEL-012">

# Taken over by Codex on 2 January 2027, 09:15

- Product: `c1d956be274a79d20985af678ecc688960a2b0b5`, local branch `feat/WP-KERNEL-012-modules`, on GitHub as `feat/WP-KERNEL-012`. The worktree `wt-012-modules` is clean and clear: no agent of Claude writes in it any more.
- Still running: the release build of handshake_core from d7938eb39 (cargo 60360, since 08:53, about 40 minutes). One agent of Claude waits for it, does the first look, puts the program in `MT-218/release/joint-next` and writes the result in `backend-build-183.md`. It writes nothing in the worktree.
- First: put that `handshake_core.exe` in window-3, look at search, tags and links of notes, and give the Operator that window. Then the next build of the backend with fb7ddcfa8 and 6aa1e94bc, and a window from the newest commit with Notes Media and dropping files. MT-278 waits.

</topic>

<topic id="mistakes" status="current" wp="WP-KERNEL-012" summary="What the Claude lead did wrong and what it cost">

# Mistakes of the previous lead (Claude). Do not repeat them

1. Too much testing, proving and recording, too little finished. The Operator said several times that this had to stop, and after hours of work there was no usable window. The first usable window came within about 40 minutes, once five agents had one visible goal and one of them was responsible for the whole.
2. Own rules, limits and waiting steps were added that stand in no microtask. Do what the microtask says, nothing more.
3. Microtasks were recorded as passed while the app did not work. The Operator withdrew six of them. Nobody writes "passed" or "works" for what only compiles.
4. Parts were written crate by crate and put into the window late. Faults that a person sees in the first minute (sign-in, line endings changed on saving, a click that does not place the cursor, search of notes refused by the database) came out only then. Mount each part as soon as it compiles and look at it once.
5. Many agents waited for one file, `handshake_shell/shell/src/mounted.rs`, and twice somebody else wrote in it and lost a line. One writer, short changes, lines for it sent by message.
6. Expensive builds were started before the thing in them had run once in its small crate. handshake_core takes about 40 minutes or more; one build was lost to patches with Windows line endings, one was stopped halfway because search of notes failed. Collect the changes, run them once in the small crate, then build once.
7. Scripts that drive the whole app were rewritten again and again. Opening the app and clicking by hand found more in ten minutes.
8. Everything went through the lead, who became the bottleneck. Chats and agents write to each other directly.
9. Settings were shown and counted that did nothing. Show nothing that is not connected.
10. The Operator got long reports with technical words. Short, plain, conclusion first, and honest about what is not finished.

</topic>

<topic id="workflow" status="current" wp="WP-KERNEL-012" summary="How to work, in the Operator's words and the repo's rules">

# Workflow

The Operator: "not waste time and tokens", no "unneasecerry paperwork or bisywork", "every mt can have its own chat with a dev leader and a team of coders and code checkers/reviewers (minimal tests!!)", "let the chat leaders communicate with eachother directly", "no timewasting on tests etc."

1. One microtask, one leader, one visible result. Build, mount in the window, look once, repair, next.
2. Tests: only what a criterion of the microtask asks for, one run, several on one build. No extra tests, checks, proofs, screenshots or reports. Never run again what is green and unchanged (Codex CX-VERIFY-001 to 007).
3. One independent check per microtask, at its end, by somebody who did not write it. No checks in between.
4. Paperwork: one record in the MT file when something is finished or decided by the Operator. Nothing else.
5. Never two writers in one file. Commit small and often by exact path, push by fast-forward.
6. A cause that failed twice: stop, look at it, and tell the Operator what is needed.
7. Look first whether Handshake or the Portal Asset Library already has it. Small crates; backend, screen logic and drawing apart.

# Repo rules that matter every day

- Governance lives in `wt-gov-kernel` on `gov_kernel`, product code only in `wt-012-modules` (HSK-START-003, -004; HSK-TOPO-004). Never copy governance into the product or main.
- Read the build guide before building and update it when the way of building changes (HSK-START-015). This computer has a memory fault: a build that crashes without a source error at most three times, a red test once more (HSK-START-014).
- No branch without the Operator's recorded yes for that branch, and it is merged and removed afterwards (HSK-START-013). No force push, no stash, no changes to main.
- Nothing is deleted without the Operator's yes on the exact list. Build output stays in `Handshake_Artifacts` (HSK-ART-001 to -005).
- No Just recipes, memory rituals or other retired tools (HSK-START-007).
- The governance folder is shared with other lanes: commit only your own files.

</topic>

<topic id="order" status="current" wp="WP-KERNEL-012">

# Order of work

1. The new window first: what stands under 222, 321 and 322 in the state below, each part seen once in the window. The Operator uses this window every day and wants it to replace Obsidian and VS Code.
2. Repair what was seen failing (state below), then close the microtasks that are started, on their own criteria.
3. Then the microtasks of Notes that are not started (MT-284 to 320, `WP-KERNEL-012-microtask-rewrite-20270101.json`).
4. Independent checks, one per microtask at its end, by somebody who did not write it. MT-229 passes as soon as a build contains 99e31a92d.
5. MT-231 after MT-225 and MT-229, MT-232, HSKernel MT-233 to 255, MT-256, Loom MT-257 to 265, CastKit MT-266 to 274, last MT-275, 276, 277. Notes MT-284 to 320 as in `WP-KERNEL-012-microtask-rewrite-20270101.json`.

</topic>

<topic id="state" status="current" wp="WP-KERNEL-012">

# State on 2 January 2027, morning

Nothing of this round counts as passed. Three separate things: seen = seen in the running window; compiled = written and compiled, not seen; open. Commits and details are in the MT file named, in `Handshake_Artifacts/WP-KERNEL-012/handover/`.

What the Operator has now: the new window `notes-window-2` with backend revision 182 (operator-window.md). In it the Operator edited and saved a file. Its successor is ready: `Handshake_Artifacts/WP-KERNEL-012/notes-window-3/handshake-native.exe` (commit 7461430d9 with joint-183 and palmistry.exe; that name because the backend accepts the crash watcher only from it). Seen in this exact build: first account, sign-in, workspace, a new note saved, a quick note whose pin is back after a restart, log out to an empty sign-in page, sign-in again with the note still there, and every run closed. Not in it: search of notes, tags and the manual, until `handshake_core.exe` of the running build replaces the one in this folder and in `MT-214/window-3`.

Backend: `MT-218/release/joint-183` has the note routes (seen: account, sign-in, workspace, note made, read, listed). Searching notes fails in it; repaired in d7938eb39, which needs a new build of handshake_core of about 40 minutes: backend-build-183.md. Stores of revision 182 are refused by 183: move the store and its `note-history` folder aside, never delete.

| MT | State |
|---|---|
| 222, 214 new window | The one place where all parts meet: `handshake_shell/shell/src/mounted.rs`, one writer only. Seen: start, account, sign-in, file tree, text, terminal and the run of window-3 above. Only a person can change settings or choose a work profile; those two are for the Operator to try |
| 321 quick notes | Seen: keep, Save, Open in full, Copy to a file, folder added, x with the pin, pins back after a restart, settings and plug-ins found. Open: search by text and `tag:` (new backend), motion of the card, files dropped into a note |
| 322 file tree | Cabinet 0.2.0 released in the Library and pinned (438b41a1d). Seen in window-3: notes in the tree with Quick notes first, then Notes Media; a new note appears and opens. Compiled: name ready to type, undo, a file dropped into a note is copied to Notes Media, files from Windows, deleting names the notes that use the file. Open: links to files do not follow a rename or move yet (the tree has to call fb7ddcfa8; until then a file in use cannot be renamed) |
| 290 tabs, panes, recent | Seen in parts, see MT-290.md. Author line and colours not seen |
| 286, 288 writing and links | Seen: a real note typed with layout, saved and there after a restart; headings, lists, tasks, callouts, code colours, reading and source view, tool row, scrolling along. Fault, seen in a build of 08:55 and not met in window-3, cause unknown: an opened note stays at "Opening the note." until the next click or key (9828f7a60 did not cure it). Tables and mathematics show as plain text, italics only as another colour. Links, backlinks, dragging: compiled. AC288-3 open (finer rights), renaming a block has no screen |
| 299 settings | 141 single settings connected, 1278 wait, mostly on other microtasks; kept after a restart of the backend (seen by requests). 15 groups have no microtask yet |
| 280 crash watcher | Seen: the watcher starts and ends with the window. Compiled: work profiles and the message after a crash; choosing a profile is for a person only, steps in MT-280.md |
| 283, 292 search and replace | Mounted; replace with undo needs a try by a person |
| 287 history | Not finished; fault: empty folders after undo of a move |
| 291, 282, 295 | Compare, masking, terminal: compiled and mounted |
| 293, 294, 296 Git | Paused; sign-in works now, so 294 can start |
| 218, 216, 217, 225, 281 current (old) app | Seen by hand on 2 January: Markdown export, save conflict with Keep yours, trust question with rust-analyzer off before and on after, problems after saving, F8, hover, preview of a rename over two files. Repaired, not seen: log out, merge with Accept buttons, status bar, dialogs readable for models (release app of 9dce699ae in `MT-218/release/joint`); a click on a word that did not place the cursor and completion that doubled the typed letters (00e4f9031, in no build yet). Open: the file list shows one file at a time, problems only after saving, measurement AC218-9. Not tried: applying the rename, format, log out. Criteria apart in MT-120, 216, 217, 218, 225 and 281-319 |
| 213, 297 Kumihimo | 0.6.0 adopted, not seen running; AC213-3 not met. Branch rule below |
| 284 notes | Trial succeeded, store and routes work; the spec text may go into the Master Spec. Links that follow moved files: fb7ddcfa8, run on a store only; the tree does not call it yet, and it needs a backend built after d7938eb39 |
| 120 | AC-120-2: Codex works on it since 09:07 (c1d956be2, 71e7e7e0e) |
| 279 | Committed, not seen |
| 219, 319 | See their files; dependencies are not installed from the window (about 1 GB, needs the Operator's yes) |

Not started: 294, 298, 300 to 303, 305 to 316, 318, 320, and everything from MT-231 on.

Branches: those of Cabinet (MT-322) are removed. Kumihimo `codex/asset-1c692375fdd14c4bae66437320d88d0b` (effa8a85) and `codex/asset-9e665607e80f47708d0585b2c2f845c9` (368a199c): remove only after the code is merged here AND the release is read back from the Library.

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

<topic id="standing-instruction" status="current" wp="WP-KERNEL-012">

# Standing instruction for every agent, as Codex passed it on from the Operator on 2 January 2027

The Operator's standing instruction for this handover applies to the incoming development lead for WP-KERNEL-012 in wt-gov-kernel and every descendant agent at every depth, including agents in new chats and their subagents. Before doing any assigned work, each agent must personally read the current kernel AGENTS.md and CLAUDE.md, .GOV/codex/Handshake_Codex_v1.4.md and the current Handshake Build Rules (HBR) resolved through the Codex. Follow all applicable instructions and rules in them. Read the applicable role protocol, task contracts and Master Spec sections as directed. Before building Handshake also read .GOV/roles_shared/docs/HANDSHAKE_BUILD_GUIDE.md and follow HSK-START-015. A parent's summary does not replace personal reading. Reuse readings within the same revision and scope as allowed. Include this entire standing instruction explicitly in every agent assignment, handoff and new chat you initiate. Require each recipient to apply it personally and propagate it recursively to every further agent and chat it starts. Confirm compliance before delegated work starts. This instruction does not itself authorize creating further agents or chats. Stay within the authorized repository and Portal connector scope.

</topic>
