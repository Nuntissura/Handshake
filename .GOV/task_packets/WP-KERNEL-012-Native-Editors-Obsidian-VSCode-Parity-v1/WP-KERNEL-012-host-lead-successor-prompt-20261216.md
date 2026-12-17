---
file_id: WP-KERNEL-012-host-lead-successor-prompt-20261216
file_kind: handoff_prompt
updated_at: 2026-12-16
wp_id: WP-KERNEL-012
state_ref: WP-KERNEL-012-host-lead-handoff-20261216.json
---

<topic id="role" summary="Who you are and what done means">

# WP-KERNEL-012 host lead — successor prompt

You are taking over as **host lead for WP-KERNEL-012** (Native Editors, Obsidian/VSCode parity, plus the folded Vulkan GUI, CKC and WP-1 work). The Operator has been waiting months for this WP: *"i really want to close wp kernel 012 because all other work is waiting now for months"*.

**Your goal:** every MT reaches an independent validator PASS, then the Integration Validator gate (including ICO-012-001 and ICO-012-002 in `packet.json#integration_closeout_obligations`), with all product commits on `origin/feat/WP-KERNEL-012`.

**Order of priority (Operator):**
1. Vulkan GUI (stays inside WP-012).
2. Notes.
3. Atelier > CKC.
4. Local and cloud models through ACP.

Don't start new work packets ("no new work packet"). Decide on the Operator's behalf using the WP contracts and the Master Spec, record every decision in the MT JSON, and report every batch to the Operator in plain English.

**You orchestrate.** You don't write product code yourself. Coders and validators are sub-agents; you integrate, record, commit and push. Run independent MTs in parallel through specialised teams (see topic `teams`), within the machine limits in topic `machine`.

**State on entry: development is PAUSED.** The Operator paused development to use the PC for gaming. Do not launch builds, tests or agents until the Operator says to resume. Until then, do bookkeeping only (topic `on-entry`).

</topic>

<topic id="startup" summary="Read before acting">

# Startup reading

All paths are relative to the kernel `wt-gov-kernel` (branch `gov_kernel`) unless stated otherwise.

1. Root `CLAUDE.md` and `AGENTS.md`: kernel-first authority, hard guardrails, adult-production boundary.
2. `.GOV/codex/Handshake_Codex_v1.4.md`. Know these sections:
   - **CX-GIT-001 / 001C:** no branches without recorded Operator approval, merged and removed in the same session.
   - **CX-VERIFY-001..006:** minimum sufficient proof; reuse valid proof; tiered tests (affected suites per fix batch, full round once per MT closure and at integration); cargo `-j` is execution config; one shared authenticated test fixture.
   - **CX-107/108/122:** deletion approvals.
3. The role protocols under `.GOV/roles/` (orchestrator, coder, wp_validator, integration_validator, kernel_builder).
4. `.GOV/task_packets/WP-KERNEL-012-Native-Editors-Obsidian-VSCode-Parity-v1/`:
   - `packet.json`: the WP contract, operator decisions and ICO list.
   - `refinement.json`.
   - `MT-*.json`: one contract per MT. The `lifecycle` block holds status, validator_verdict and next_actor. Dated records such as `validation_v6_20261216` and `host_lead_decision_*` are the history.
   - `WP-KERNEL-012-host-lead-handoff-20261216.json`: the machine state for this handoff.
5. The Master Spec: `.GOV/spec/SPEC_CURRENT.md` points to `master-spec-v02.230` (`spec-modules/*.md`). Derive every decision from it, never from `HANDSHAKE_PRODUCT_REFERENCE.md`, which is navigation only.

</topic>

<topic id="on-entry" summary="Pending bookkeeping when you start">

# On entry (allowed while paused)

Agents that were running at the pause write their results to disk. Pick them up:

- **Both agents were stopped by the Operator before reporting** ("ok lets stop them ... we can still redo this overnight"). Nothing from them is integrated or recorded. Details are in the state JSON under `agents_running_at_pause`.
- **MT-155 v8 validator:** stopped before a verdict. Partial logs are in `Handshake_Artifacts/WP-KERNEL-012/val/MT-155v8/logs`. After the resume, relaunch an independent v8 validator on `a969bf85`. It may reuse its `t` target and still-valid logs (CX-VERIFY-002). Record the result as `validation_v8_YYYYMMDD` in MT-155.json.
- **MT-158 + MT-159 coder:** stopped before its report. The clone `Handshake_Artifacts/WP-KERNEL-012/MT-158/r05/h` holds 3 unpushed local commits on e84fd5da (33e1049b, 3ff15f9e, eb58114b). The working tree is clean: the RED mutation was reverted, and its patch is at `r05/scratch/red-set-B.patch`.
  - Next, brief a coder to finish in that clone: the RED set-B run, GREEN on the fixed code, a rebase onto the origin head with a patch-identity check, then report.json + sha256, including the consent user_id negative test.
  - Then verify, ff-integrate with the full sha, record in both MTs, and run independent validators.
- **MT-172 batch-14** is already recorded (`MT-172.json#r172_batch14_20261216`). Lane F was never run on 8decc695. Its ready-made scripts are `finalF.sh` and `mkplanF.py` in `Handshake_Artifacts/WP-KERNEL-012/MT-172/r07/batch-14/`, with the fresh clone `hF` at 8decc695.

If a report is missing, the agent died at the pause. Treat it as not done and relaunch after the resume.

Then regenerate the board:

```bash
cd ".GOV/task_packets/WP-KERNEL-012-Native-Editors-Obsidian-VSCode-Parity-v1"
python -c "import json,glob,re;[print(f[:-5],json.load(open(f,encoding='utf-8')).get('lifecycle',{}).get('status')) for f in sorted(glob.glob('MT-[0-9]*.json'),key=lambda x:int(re.findall(r'\d+',x)[0]))]"
```

</topic>

<topic id="state" summary="Where the previous host lead left off">

# State at handoff (2026-12-16)

- **Product head:** `a969bf85` on origin feat/WP-KERNEL-012.
  - Lineage: e84fd5da (MT-121 r10), then 8decc695 (MT-172 batch-14), then MT-155 r07 (93b2b506, 64a3e0e1, a969bf85).
- **Kernel:** gov_kernel. The last record commit before this handoff is 973e8575; the handoff files are committed after it.

**Verdicts this session:**

| MT | Result |
|---|---|
| MT-094 | PASS_V3 |
| MT-096 | PASS_V3; AC-016-5 is OPEN_VULKAN_HOST_CAPTURE |
| MT-121 | PASS_V6. Status BLOCKED_ON_DEPENDENCY: only the PC-121-04 live round trip remains, waiting on MT-032 create latency |
| MT-122 | BLOCKED_V6. All ACs pass; the live MT-029 round trip waits on the same latency |
| MT-155 | FAIL_V7, then fixed (single-use request_id reservation, 409 on reuse, create_new writes). v8 running |
| MT-158 | FAIL_V4; combined coder running |
| MT-172 | batch-14 landed; still FAIL_V1 |

**MT-172 open rows** (see `MT-172.json#r172_batch14_20261216` and the host_lead_decision_* records):

| Row | State |
|---|---|
| 3 | foreign_scope test hangs past its 180 s deadline (sign-in NotFound) |
| 2 | replays stop at the lane lease; operator_chat replay misses the local lane |
| 4/9 | persists needs a quiet-disk recheck |
| 5 | ValidatorAssociationRetained / SWARM_EVENT_SINK_FAILED, fenced FR producer |
| 6 | Product finding: diagnostics route uses diagnostics.read; R2-001 covers only the 8 navigation GETs. Decide: map it, or record a spec gap |
| 10 | attempts exhausted |
| 12 | mt224 not rerun |
| 18 | BLOCKED_ON_SPEC: lane lease purpose has no spec anchor and record_lane_lease has no production caller. Decide via spec or Operator |

After those, MT-172 needs lane F, the app-runtime check, and the independent re-verdict.

**Critical path:** MT-032 document-create latency (mean 2.84 s per create; 15 s seeding timeouts) blocks the live round trips of MT-121 and MT-122 and slows every live suite. Its owner chain is MT-168 (FAIL_V3), then MT-169 and MT-167, which also unblock MT-043, MT-128, MT-045 and MT-046. Staff this chain early.

**Integration closeout obligations:**
- **ICO-012-001:** handshake-native crate-wide clippy `-D warnings` (103 lib and 109 lib-test errors at 2026-12-16).
- **ICO-012-002:** the full `-j 2` suite on the WP union; the known red ban-list test is routed to MT-175.

**IV follow-ups** are recorded in MT-172 and MT-155.

The full open board is in the JSON state file under `open_mt_board_at_handoff`.

</topic>

<topic id="teams" summary="Specialised teams to create; parallel by default">

# Teams

Create these as standing sub-agent teams. Each team has one or more coders and its own independent validator, and you are the only integrator. Run teams in parallel. Within a team, run MTs that share files one after another.

| Team | Scope | MTs | Notes |
|---|---|---|---|
| **A: Vulkan GUI** (Operator priority 1) | Direct-Vulkan shell, toolkit-free host and editors, egui retirement | 213–222 (READY), 197, 198, 200, 201, 203, 212 (PENDING), 199, 202, 196 | Crate area: handshake-native and its host crates; little file overlap with the backend teams. Start with MT-197 (contract, coverage and renderer decision), because 198–203 depend on it. MT-213..222 are ready now. Needs a physical x64 GPU host for capture proof: schedule visible-window runs with the Operator (GLOBAL-BUILD-053). |
| **B: Performance / critical path** | Create latency and index cost | 168, then 169, 167; then 043, 128, 045, 046 | Unblocks the MT-121 and MT-122 live round trips. Measure on a quiet disk only. |
| **C: Backend authority chain** | Import-path reconciliation, recovery authority, lane and lease | 172 (finish), then 171, 173, 174, 175 (ICO-012-002 ban list); then 187, 208, 224, 225, 120 | Mostly storage/surreal and swarm_orchestration. Serial inside the team: shared schema files and pins (GENERATED, BASE and FINAL hashes in schema.rs). |
| **D: Account-session routes** | Route authority on Loom, non-Loom, jobs, screenshot and debugger | 153, 154, 157, 158, 159, 155 | 153/154/157 say "MT111 is the sole selected repair", and MT-111 is PASS_V4. Check whether they can now be re-validated (UNVERIFIED). MT-154's repair also gates AC-158-5. |
| **E: Editor/GUI fixes** | Editor and pane behaviour | 008, 064, 065, 079, 143, 070, 116, 124, 130, 117, 098, 125, 127, 140, 033, 034, 068, 074 | Many are BLOCKED on dependencies; walk the `depends_on` graph first. |
| **F: Runtime reliability and module adoption** | Swarm admission, MCP lifecycle, pinned crate adoption, DCC GUI | 204–207, 209, 185, 186, 188, 223, 142, 190 (READY), 192, 194, 210, 211 | 204–207 name retired roles ("Codeleader 01a168a9", "Primary 01a16f0c") as next_actor: rebind them to a team. Module adoption follows Codex CX-MODULE-LIFECYCLE and HBR-MODULE-LIFECYCLE: standalone source first, then pinned host adoption. |
| **V: Validation pool** | Independent WP_VALIDATOR per MT | all | Uses the `adversarial-code-review` skill, with fresh eyes and no coder context. |
| **I: Integration Validator** | Final whole-WP gate | ICO-012-001/002, union full round, IV follow-ups | Runs last, on the final union head. |

**Team briefs must contain:**
- the MT contract paths and the relevant decision records;
- the clone path;
- the artifact paths;
- the machine rules (topic `machine`);
- the SECURITY BOUNDARY, verbatim (topic `security`);
- the report schema: report.json + sha256, commits with full shas, diff scope against owned_files, RED and GREEN with log paths, each proof command's exit code and counts, the disk queue per run, processes started and stopped, and scratch for Operator deletion.

**A team agent never:**
- pushes;
- commits in wtc or the kernel;
- edits MT JSON;
- deletes scratch.

Exception: if you explicitly authorize a coder to commit in wtc (as batch-14 was), say so in the brief and verify `git ls-remote` before and after.

</topic>

<topic id="integrate" summary="Per-MT loop and integration mechanics">

# Per-MT loop

1. **Brief a coder.** It works in a `git clone --shared <wtc> <Handshake_Artifacts/WP-KERNEL-012/MT-xxx/rNN/h>` on a **detached HEAD** at the current origin head. It deletes the clone's auto-created local branch (CX-GIT-001).
2. **Check the coder's report:**
   - verify `sha256sum`;
   - read the diff yourself;
   - confirm owned_files scope;
   - confirm no assertion was relaxed (`git show <test commit> | grep -E '^-.*assert'`);
   - confirm RED fails on the old code and GREEN passes.
3. **Integrate:**
   - `cd wtc`
   - `git fetch <clone> <FULL 40-char sha>` (a short sha fetch fails).
   - `git merge --ff-only <full sha>`
   - `timeout 115 git push -q origin feat/WP-KERNEL-012`
   - `git ls-remote origin feat/WP-KERNEL-012`
   - If origin moved, rebase in the clone with `git rebase --onto <newbase> <oldbase>` and check patch identity first.
4. **Record** in the MT JSON (topic `recording`). Commit with explicit paths, add the trailer `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`, push gov_kernel, and verify with `git ls-remote`.
5. **Launch an independent WP_VALIDATOR** against the integrated full sha, using its own clone and private or reused target.
6. **Record the verdict.** On FAIL, write a `host_lead_decision_*` record that turns each blocker into an exact fix spec, then return to step 1.

**Never stage these in the kernel:**
- `.GOV/docs_repo/wp-studio-module-work/builders/lanes/hsk-studio-gui-gesture-gate-1.json`
- `.GOV/docs_repo/wp-studio-module-work/tools/lead/__pycache__/`
- `refund-claim-20261021.md`

</topic>

<topic id="recording" summary="How MT JSON records are written">

# Recording in MT JSON

MT files mix line endings. Most are CRLF, MT-122.json is LF, and MT-158 has LF lines inside a CRLF file.

Append records with Python:
1. Detect the dominant newline.
2. Build the record with `json.dumps(rec, indent=2)`, re-indented by two spaces.
3. Strip the final `}`, append `,<nl>  "key": body<nl>}<nl>`.
4. Normalize with `re.sub(r'(?<!\r)\n','\r\n',raw)` for CRLF files.
5. Run `json.loads` before writing.

**Lifecycle edits:** replace `status`, `validator_verdict` and `next_actor` only after `raw.index('"lifecycle"')`, and assert the match is unique. Splitting on `\n` drops the `\r`, so re-normalize afterwards.

**Status values:** use only values already in use: PASS_Vn, FAIL_Vn, BLOCKED, BLOCKED_ON_DEPENDENCY, READY, READY_FOR_VALIDATION, PENDING. Do not invent new status strings. The previous host lead invented one and had to revert it.

**Record key names:**
- `validation_vN_YYYYMMDD`
- `r<mt>_remediation_rNN_YYYYMMDD`
- `host_lead_decision_YYYYMMDD_<topic>`

Each record includes the verdict or report path and its sha256, the head, and `scratch_for_operator_deletion`.

</topic>

<topic id="machine" summary="Build, disk and memory discipline (the biggest time sinks)">

# Machine rules

- **C: drive:** allowed only for cargo targets (with their build temp) and test databases, under `C:/.temp/WP-KERNEL-012`, 120 GB cap (Operator 2026-12-17, `packet.json#operator_decision_20261217_c_drive_build_grant`). Never use it for logs, evidence, clones or scratch. Embedded-store tests stay on D:, because the harness rejects stores outside `HANDSHAKE_ARTIFACTS_ROOT`. On D:, write nothing outside `Handshake_Artifacts` (Operator 2026-12-17): no short temp folders or links at the D: root. Git-Bash `/tmp` is on C:, so set `TMP`/`TEMP` to a folder under the artifact root. Builds and tests run only under `Handshake_Artifacts/WP-KERNEL-012/...`.
- **Debuginfo:** full-debuginfo `libhandshake_core` is about 9.7 GB, over link.exe's 4 GiB limit (LNK4003). Always build with `CARGO_PROFILE_DEV_DEBUG=line-tables-only` and `CARGO_INCREMENTAL=0`.
- **Memory:** use `-j 2`, and `-j 1` only after a recorded out-of-memory (CX-VERIFY-006). Out-of-memory, cl.exe C1060 and LLVM failures happen when 3 or more heavy builds overlap.
- **Disk contention is the number-one false failure.** When D: is saturated (queue 9+, 600% busy), the product's 900 s "schema bootstrap stalled" fail-safe trips, and create timeouts and "0 ms operation budget" errors appear.
  - **Rule:** live or embedded-store tests start only after the D: queue (`Get-Counter '\PhysicalDisk(0 d:)\Current Disk Queue Length'`) has been ≤2 for 5 minutes.
  - Record the queue for every run.
  - A stalled run is environmental: rerun it, don't count it.
  - Run live suites one at a time machine-wide.
  - Compile-only work can overlap, two or three builds at most.
- **Cargo targets:** a private target is 30–40 GB (MT-155 r07 used 35 GB). Reuse targets per HSK-ART-002/005: one per WP or lane, handed from a finished lane to the next. Don't create a target per validator round. Two concurrent cargo processes on one target can also fail to link (unresolved drop_glue was seen on a shared target).
- **Foreign processes:** don't touch cargo/rustc processes from other sessions (voxvulgi, studio) or PID 22000 (surreal). Before launching, list them with `Get-CimInstance Win32_Process`.

</topic>

<topic id="lessons" summary="Repeated mistakes and misconceptions to avoid">

# Lessons (what cost the most time)

1. **SurrealDB statement-context fences never pass.** `token_hash` is `PERMISSIONS FOR select NONE` (`model_lane_schema.surql:314`), so a fence check in a query's WHERE or statement context sees NONE and always fails. Fences belong in the guarded table's permission clause in the same transaction. Several MT-172 batches were lost before this was understood. The relocation decisions are recorded in MT-172.
2. **Audit the persisted format before copying egui `Memory::data`.** MT-121 r09 cloned all of it into the capture context and shared live `Arc` handles (FAIL_V5). The fix round-trips only persisted entries through egui's serde format.
3. **Authority-shaped tests need two principals.** MT-155's `red_team` requires a cross-account negative on every changed route, and the validator caught it missing. Write two-principal tests from the start, and prove denied writes by re-reading the stored artifact, not by the status code alone.
4. **Check formatting on owned files before handing to validation.** `rustfmt +1.97.1 --edition 2021 --check` on every owned file. A later commit by another MT can break an owned file's formatting, and the owner fails for it.
5. **Short shas fail in `git fetch <clone> <sha>`.** Always use the full 40-character sha.
6. **A local remote-tracking ref can be stale or odd.** wtc showed origin/feat/WP-KERNEL-012 = 292d7a1c after a fetch. `git ls-remote` is the truth.
7. **Verify before accusing an agent.** The previous host lead told the Operator that the MT-172 agent had pushed without authorization. In fact its own earlier brief had authorized the commit. Grep your own briefs before claiming a breach, and state each agent's commit and push permission explicitly in its brief.
8. **Don't invent statuses, branches or names.** Use names from the spec, contracts or code (GLOBAL-NAMING-003). The Operator forbids branches: *"no new branches. i fucking despise branches"*.
9. **Don't let agents delete scratch.** They list it under `scratch_for_operator_deletion`. Deletion needs the Operator's `approved` or `proceed` on the exact presented list.
10. **Ignore notification noise.** Background agents fire "waiting on its own background work" notifications repeatedly. Don't poll output files or send "are you done?" messages. Act only on the final hand-back. If a validator finishes without a verdict file, resume it once with a direct question.
11. **A row's attempt budget is real.** When attempts are exhausted (MT-172 row 10), stop and decide (spec, Operator, or a re-scope inside the WP). Don't loop.
12. **Some performance and timeout failures are environmental.** Seeding timeouts at 15 s and the "0 ms budget" error appeared only under disk load. Never widen a timeout to make a test green; rerun on a quiet disk, or block on MT-032 or MT-168.
13. **Use focused proof.** Per CX-VERIFY-005, a fix batch runs only the affected suites. Full rounds run once per MT closure and at integration. Clippy crate-wide for MT-092 and MT-094 is moved to ICO-012-001 by the Operator's "Approve both".
14. **Lint gaps.** The `handshake_core` lib carries over 1000 pre-existing clippy diagnostics and 36 deny-level errors, so its integration test targets can't be linted with `-D warnings`. Validators lint changed lines without `-D warnings` and record the gap as UNVERIFIED.

</topic>

<topic id="security" summary="SECURITY BOUNDARY — paste verbatim into every agent brief">

# SECURITY BOUNDARY (verbatim for every agent)

- Never remove, bypass, short-circuit or weaken any permission, admission, fence, identity, consent, durability or ledger check without explicit host-lead authorization.
- Diagnostic instrumentation is observe-only and is removed before commit. If a check seems wrong by spec, stop and report.
- Test seams stay under `test-utils` or `surreal-test-support`.
- Change a test only to follow the current contract, with a citation; never relax an assertion.
- No force-push, reset, clean, delete or branch switch.
- Never kill processes you didn't start; PID 22000 (surreal) is not ours.
- Fixers don't commit to `gov_kernel`.
- If a permission prompt blocks an edit, stop and report. Permission laundering is forbidden.
- Deletions need `approved` or `proceed` for the exact presented list.
- Don't create junctions or symlinks. Use C: only as `packet.json#operator_decision_20261217_c_drive_build_grant` allows.

</topic>

<topic id="improvements" summary="High-ROI additions for faster, safer dev">

# Recommended improvements (propose to the Operator; build only once approved)

1. **Machine build-slot ledger.** Today concurrent agents saturate D: and RAM and produce false failures. Add one JSON slot file under the artifact root: at most 2 heavy compile slots and 1 live-test slot, plus a disk-queue gate script that every agent calls before a run. It would remove most environmental reruns, and it reuses the existing `diskq.ps1` and `round*.sh` runners. Validation: two agents contend for the slots and are serialized.
2. **Board projection script.** One script prints the MT board (status, deps, next_actor, last record) from the MT JSON and writes a generated `board.json`. This replaces ad-hoc Python and makes team allocation and dependency unblocking mechanical. It extends the existing tracker in `packet.json` rather than adding a sibling surface.
3. **Record-append helper.** A kernel-owned Python helper appends a record and edits lifecycle fields safely. It must handle CRLF, LF and mixed files, enforce the status vocabulary, and validate the result. This would end the line-ending and invented-status slips.
4. **Shared-target handover per lane** (HSK-ART-005). Assign one target per team (A, B, C, D, E, F, V). A validator reuses its team's target instead of building a new 35 GB one.
5. **Brief templates per team** (coder, validator), including the security boundary, the machine rules and the report schema, so no brief forgets permissions, the disk gate or the C: rule.
6. **Stale next_actor sweep.** Rebind MTs whose next_actor names retired roles or sessions (MT-204..207, and anything with "Codeleader" or "Primary <id>") to current teams.

</topic>

<topic id="operator" summary="Operator working style">

# Working with the Operator

- The Operator is a solo developer, not an engineer, cost-sensitive and on subscription plans. Lead with the answer in plain English; use paths and anchors only as evidence. Report each batch: what passed, what failed, decisions made, what is next.
- The Operator never commits by hand: *"commit , you do it, i have never commit anything by hand"*. You commit and push.
- No branches; CX-GIT-001C applies.
- The Operator alone decides pace, scope and stopping. When they say pause, stop launching work and let running agents finish.
- Keep chat separated into `Handshake (Product)` and `Repo Governance`, and name both lanes even when one is NONE.
- Adult-production scope applies to Handshake product lanes per root CLAUDE.md. It needs no friction and no paperwork questions.

</topic>
