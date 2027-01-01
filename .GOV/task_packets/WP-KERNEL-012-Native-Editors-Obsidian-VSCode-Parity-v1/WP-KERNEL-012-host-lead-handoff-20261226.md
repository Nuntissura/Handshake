---
file_id: WP-KERNEL-012-host-lead-handoff-20261226
file_kind: handoff_report
updated_at: "2027-01-01"
wp_id: WP-KERNEL-012-Native-Editors-Obsidian-VSCode-Parity-v1
state_ref: packet.json
snapshot_gov_kernel: ebccd5ee0d96cfce7fc913425baaa3b6598a68fd
---

<topic id="rewrite-20270101" wp="WP-KERNEL-012" updated_at="2027-01-01" summary="The packet is rewritten. 91 open microtasks. HSKernel comes first.">

## 1 January 2027

**Repo Governance**

The Operator approved the [rewrite of the microtasks](WP-KERNEL-012-microtask-rewrite-20270101.json). Start there: it holds the order, where every old microtask goes, and what is not approved yet. MT-229 to MT-277 are new. WP-1 and the CastKit packet are closed as merged into this packet, not as passed.

The Operator decided that all old test code goes and that each new crate gets a few small new checks. The lists are made and stand in the [technical debt registry](../../roles_shared/records/TECHNICAL_DEBT_REGISTRY.json). The approved test code is deleted and pushed: product commit `6dbc873cf`. MT-229 stays open for its leftovers and the installer. Next: the Operator approves the leftover list of MT-229 and the list of MT-230. Nothing is deleted before that.

**Handshake (Product)**

NONE. No product code changed.

</topic>

<topic id="single-mt" wp="WP-KERNEL-012" updated_at="2026-12-31" summary="MT-203 and MT-186 PASS_V1. Kumihimo guide 0.5.1 published.">

## 31 December 2026

**Handshake (Product)**

[MT-203](MT-203.json#/validation_v1_20261231) received independent PASS_V1 on `d2b328977`, with the limits listed there. The app people use still draws with egui/wgpu; MT-220 removes that. [MT-223](MT-223.json#/validation_v2_20261231) received PASS_V2 on the same commit. [MT-215](MT-215.json#/validation_v3_20261231) received PASS_V3 on `787147e98`, with the repair of the false rejected click receipts. The product candidate is now `787147e98`. [MT-186](MT-186.json#/validation_v1_20261231) received independent PASS_V1 on the same commit after one run of two starts of the deployed app. Its limits, carry and findings are listed there. MT-185 needs its own admission.

**Repo Governance**

The Kumihimo guide 0.5.1 is [published at revision 15](MT-203.json#/host_lead_20261229/asset_scope/selection_guide/republication_20261231/resubmission_r14/publication_result). Handshake keeps its revision 12 pin. No further MT is assigned.

The inventory has 156 passes and 65 open MTs, comprising 32 blocked, 13 failed, 11 pending and 9 ready. The sections below are history and their counts and assignments no longer apply.

## 29 December 2026

**Handshake (Product)**

[MT-215](MT-215.json#/verdicts/1) received independent PASS_V2 for all 11 criteria on `3146b2c9c`. The validator reconciled 191 distinct selectors, including live signed crash and freeze cases. The 28 program comparisons and Core comparison differed only in link timestamps and debug metadata. The [first verdict](MT-215.json#/verdicts/0) and failures remain recorded. The port verdict applies only to the MT-215 portions of [MT-212 routing](MT-212.json#/vulkan_direct_routing_20261125) rows 7, 23, 25, 78, 79, 80, 86 and 88. No parent picotask verdict changed.

MT-215 released both disk slots. MT-203 released D from iv203. Kumihimo uses the same slot serially for its build. Retain the warm targets, both credential stops, rollback files, failure records and comparison binaries for WP review. The only cleanup candidates awaiting exact-list approval under [the packet](packet.json#/operator_decision_20261217_c_drive_build_grant/controls) are three 24-byte files named `tmp/shader_validation_cache.bin` in `MT-215/iv215/hw-03`, `MT-215/iv215/hw-11` and `MT-215/iv215-r2/hw-14` under `Handshake_Artifacts/WP-KERNEL-012`. Removing those files would discard only regenerable caches.

Earlier, the Operator selected [MT-198](MT-198.json) alone, starting with KG-03. [MT-197](MT-197.json#/lifecycle) has PASS_V1. [Both KG-03 owner sessions are recovered](MT-198.json#/kg03_recovery_20261229). [Text mechanics 0.1.1](MT-198.json#/kg03_text_mechanics_20261229) is published at revision 4 and independently verified. [Kumihimo 0.3.0](MT-198.json#/kg03_publication_20261229) is published at revision 8, generation 43, source `c8dcfe42`. The two approved temporary refs were removed. [AC198-8 condition 3](MT-198.json#/qualification_20261229/hardware) passed independently on the RTX 3090 with all 15 draws matching CPU bytes. [Independent MT-198 PASS_V1](MT-198.json#/validation_v1_20261229) covers all nine criteria for standalone qualification. KG-01, KG-03, KG-04 and KG-05 closed. At standalone qualification KG-02 and KG-06 through KG-11 were open. MT-199 host adoption remains separate. KG-03 supplies shared text behavior for MT-216 S4, MT-217 S3, MT-213 S5 and MT-201. None is assigned here.

[MT-172](MT-172.json#/validation_v2_20261224) retains PASS_V2. Later independent decisions cover [PT039](MT-172.json#/wp_validator_pt039_verdict_20261226) and [PT041](MT-172.json#/wp_validator_pt041_verdict_20261227) only within their recorded scopes. [PT001](MT-172.json#/wp_validator_pt001_conservation_20261226) remains open. [PT038](MT-172.json#/wp_validator_pt038_confirmation_20261227) exhausted the two diagnostic repeats without a PT verdict. [MT-153 PT-153-4](MT-153.json#/handoff/attempt_diagnoses/MT-153-NATIVE-LOOM) is blocked with no further runs authorized.

**Repo Governance**

Both status maps use the individual contracts below. The December 28 counts and discrepancies are historical. The current inventory has 154 passes and 67 open MTs, comprising 34 blocked, 13 failed, 11 pending and 9 ready. [MT-203](MT-203.json#/host_lead_20261229) is the sole assignment, including only strictly necessary prerequisites. Renderer checkpoint 2ab6a9b2b cleared independent source review, both compile checks and [56 independent CPU cases](MT-203.json#/host_lead_20261229/validation_entrypoint/cpu). Windows rebooted following a bugcheck before GPU testing. [Restart checks](MT-203.json#/host_lead_20261229/validation_entrypoint/restart) preserve finished steps. The [focused Vulkan round](MT-203.json#/validation/proof_records/2) passed 66 of 67 GPU cases. The multiwindow acquire case hit the shared 64-submission limit twice before the latency assertion. [The reviewed test correction](MT-203.json#/host_lead_20261229/gpu55_repair) at 4a15218a3 limits each producer to 32 outstanding submissions and verifies concurrent sampling. Renderer and shell test compilation passed. [The isolated physical retest](MT-203.json#/validation/proof_records/4) passed at 4a15218a3 with the unchanged 10 ms limit. No whole-MT verdict. [Kumihimo GUI separation](MT-203.json#/host_lead_20261229/asset_scope) started in an isolated r9 draft. The three standalone consumer checks and [40 focused CPU cases](MT-203.json#/host_lead_20261229/asset_scope/portal/build_result) passed. [Nine offscreen tests](MT-203.json#/host_lead_20261229/asset_scope/portal/device_result) passed on RTX 3090. The direct Vulkan and wgpu Vulkan scene readbacks matched CPU bytes exactly. [Staging](MT-203.json#/host_lead_20261229/asset_scope/portal/stage_attempts) passed both checks at f04df5a2 after switching to the bundled Portal interpreter. [Consumer checks](MT-203.json#/host_lead_20261229/asset_scope/portal/consumer_stock) passed for 4a15218a3 with no wgpu in the direct graph, three author-ID tests and verified rollback. [Independent review](MT-203.json#/host_lead_20261229/asset_scope/portal/review_1) requested six more wgpu limit checks. The corrected test passed. The [corrected physical case](MT-203.json#/host_lead_20261229/asset_scope/portal/correction_1/gpu09_result) matched all 120000 RGBA bytes after an unrelated window interrupted the first launch before test execution. The [corrected consumer check](MT-203.json#/host_lead_20261229/asset_scope/portal/correction_1/consumer) passed against 8d75d215 after restaging. Both dependency graphs and rollback matched. Fresh independent review approved 8d75d215. [Kumihimo 0.4.0](MT-203.json#/host_lead_20261229/asset_scope/portal/publication) is published at Work revision 10, generation 58. Both proposal histories remain after approved branch removal. Host pins are unchanged. [KG-11](MT-203.json#/host_lead_20261229/kg11) was required for AC203-1/2/6 and KG-02. [Both source reviewers](MT-203.json#/host_lead_20261229/kg11/reviews) cleared the corrected retirement and rebind behavior. [Shared-device verification](MT-203.json#/host_lead_20261229/kg11/device_result_1) failed threshold parity and Vulkan shader validation. After two shader corrections, [all 89 shared-device cases passed](MT-203.json#/host_lead_20261229/kg11/repair_1/runtime/shared) on the RTX 3090. The 13 affected cases ran with Khronos validation and no further errors. [Subsequent captures](MT-203.json#/host_lead_20261229/kg11/repair_1/batch_result) covered 87 default, 97 fault and 4 desktop cases under quiet operation. The two configurations without `shared-device` retain their explicit missing-feature markers. The authorized [eight-case recapture](MT-203.json#/host_lead_20261229/kg11/repair_1/batch_result/both_03/recapture) passed all 2,940 desktop samples. All 100 combined cases now have quiet evidence. Five expected negative controls remain recorded. [KG-11](MT-203.json#/host_lead_20261229/kg11/stage/publication) closed for standalone source at r5 on 1f697d29. Both registered checks passed with rollback. [KG-02](MT-198.json#/kg02_publication_20261230) standalone Vulkan 0.4.0 is published at r12 on 2b2648da. The borrowed-only build and staging retirement passed. [Host integration](MT-203.json#/host_lead_20261229/host_integration) at `374d06593` closed KG-02 and pinned both revisions. Independent validation passed 29 CPU cases, four physical GPU cases and one signed staging case. AC203-2 and AC203-6 still need the mounted joint application candidate at MT-202, before the MT-199 switch. The [owner staging readout](MT-203.json#/host_lead_20261229/staging_readout) at `a40eba159` passed its ledger test and both physical Vulkan tests. [MT-214 S7](MT-214.json#/host_lead_20261230_s7) at `6a9f9e29e` passed 30 CPU and four physical cases after correcting the Argus fixture path. The V2 ring contains nine GPU records, including rows 240–242. Standalone Palmistry acknowledged Shutdown. Actual GPU failure retention remains outstanding. [Terminal drain](MT-214.json#/host_lead_20261230_s7/terminal) at `0cb1797cc` cleared review and both compile checks. Independent validation proved 47 of 48 executions, including held-window shutdown and signed clean acknowledgement. The zero-time negative skipped on presentation-fence hardware. [Controlled loss](MT-214.json#/host_lead_20261230_s7/controlled_loss) at `62f58fb8f` passed both source guards and the private RTX 3090 test. The rebind preserved the reservation and completed a new presentation before settlement. [GPU denial](MT-203.json#/host_lead_20261229/denial) at `677b02b4a` preserved the three surviving windows and the exact ClaimLimit event in the watcher snapshot. Signed unexpected exit verified separately. Observer RED on a prior multiwindow case reconciled from time-bound membership. [Allocation accounting](MT-203.json#/host_lead_20261229/precharge) at `f1e85eaf7` passed eight CPU and 15 physical cases, including image and buffer refusal before memory placement. Shipping adoption and acceptance remain open. See [startup prerequisites](MT-203.json#/host_lead_20261229/startup_readback). [MT-186](MT-186.json#/host_lead_20261230) cleared both compiler prerequisites at `f1e85eaf7`. Genuine deployment and authenticated context remain open. At `d9cad84cf` see the [owner and client inventory](MT-203.json#/host_lead_20261229/owner_readback). The [recovery correction](MT-214.json#/host_lead_20261230_s7/recovery_limits) passed 24 CPU and two physical checks. The third controlled loss ended both windows. Palmistry retained all 25 rows. At `1f3bbf1b6` the [upload refusal](MT-214.json#/host_lead_20261230_s7/staging_failure) passed 18 CPU checks and one private Vulkan test. Both refusal events survived. At `e895f3625` the [retained shutdown test](MT-203.json#/host_lead_20261229/retained_shutdown) verified post-submit revocation, completion, one reclaim and all 12 watcher rows. Production startup, logout and cutover remain open. See [settlement coverage](MT-203.json#/host_lead_20261229/settlement_reuse). Older parallel dispatch instructions and the sequence below are historical for this assignment.

</topic>

<topic id="mt121-closure" wp="WP-KERNEL-012" updated_at="2026-12-28" summary="MT-121 passed independent validation. WP remains open.">

# WP-KERNEL-012 · 28 December 2026

**Handshake (Product)**

**152 of 221 MTs have recorded passes.** The 69 open MTs comprise 33 blocked, 13 failed, 13 pending and 10 ready. These are lifecycle counts, not active assignments. No next dispatch is authorized here.

[MT-121](MT-121.json#/validation_v11_20261228) passed independent validation at `PASS_V11`. WPV reconciled 65 unique successes across PC01–04. IV concurred on all five acceptance criteria and PT-121-1 through PT-121-3. V15 failed at `wait_replace` and the isolated V16 repeat passed. All five program comparisons found differences confined to PE timestamps and RSDS metadata. The memory fault remains open. This verdict gives no WP integration or MT-013 smoke credit.

**Repo Governance**

The product commit is `1ee4d59da5d954e027a48c0e3b0453be2b5b5760`. The verdict is on `gov_kernel` at `665a05e0f0f9a962b642f95b609b77c2419ba389`. The [single-branch decision](packet.json#/operator_decision_20261226_single_wp_branch) supersedes the older no-branch and session-end removal instructions for `feat/WP-KERNEL-012` only. Keep that one persistent local and GitHub branch in `MT-172/r52/app-next-1` under the WP artifact root. Leave main untouched. Create no siblings. Preserve unique tips and require exact approval for sibling removal.

Use the [priority gameplan](WP-KERNEL-012-priority-gameplan.json) with live contracts and independent verdicts. Skip MT-121 unless a specific failure or changed input invalidates proof. The 26 December working-copy inventory, launch directions and historical results below are background only. The refreshed status table and machine-readable MT inventory reflect 28 December.

</topic>

<topic id="handoff" wp="WP-KERNEL-012" summary="What stopped, what passed and what to pick up">

# WP-KERNEL-012 · Claude Desktop handoff

> The operator’s priority for every test round is **batched, non-fail-fast validation with failure aggregation and incremental retesting**.
>
> Cargo builds and repeated test runs are the biggest time sinks. Check existing evidence, running jobs, test binaries and warm targets before spending another build. One ordinary failure must stay visible while the other independent cases finish.

**Handshake (Product)**

Claude stopped during **MT-116 AC-116-2**, a visual check of long cross-reference labels. The last visible attempt hit protected API errors. A separate, newer combined desktop candidate failed to compile. Neither the trial nor the combined candidate establishes feature parity.

The 150 primary picotasks need individual accounting. Their parents do not supply a blanket verdict. No new product validation was run for this report.

| Question | Finding |
|---|---|
| Where did Claude leave off? | Claude Desktop session `wp kernel 012 22-12-2026`, messages 1586–1589 and expanded tool results. The session ended with two “No usage credits” responses. No MT-116 frame verdict followed. |
| What should the next lead do first? | Preserve the trial and source copies. Reconcile the existing post-MT-172 test reduction and backend split against the active code. That work has explicit priority before MT-168 and the other open MTs. The interrupted chip check stays open. |
| What is the next known compile failure? | The native check for `app-next-1` reports E0502 while delivering saved settings. The core check finished. Check for a later repair before assigning the failing expression. |
| What is the largest cleanup risk? | An existing test-removal candidate mixes product tests, copied repo files, CI and manual changes. Its review names missing coverage. Applying it wholesale could discard required behavior or proof. |
| What is the product priority? | Finish the contracted Notes/Obsidian and VS Code workflows first, then HSKernel local and cloud calls. Retain every other contracted outcome. The only general optimization exception is measured UI and database speed. |

**Repo Governance**

Start with the [successor prompt](WP-KERNEL-012-host-lead-successor-prompt-20261226.md). This is a dated inventory. [packet.json](packet.json), each live MT, its effective amendments and the independent verdicts control. This report grants no approval, changes no state and adds no test requirement. The December 22 prompt described an earlier MT-172-only session. Its start location, stop point and live-job assumptions are obsolete.

</topic>

<topic id="direct-vulkan" wp="WP-KERNEL-012" summary="The final native app must use direct Vulkan and retire the old egui stack">

## Handshake (Product) · direct Vulkan is the required destination

**The finished native app must use pure Vulkan. All old egui, eframe and wgpu components in the native product, test and packaging paths must go.** A Vulkan-backed egui window cannot satisfy this. The operator reconfirmed this scope on takeover. The [Master Spec, section 15](../../spec/master-spec-v02.232/spec-modules/15-native-desktop-gui-vulkan-gpu-ownership.md) states it in GUI-DESKTOP-003, 024–026 and section 15.5.

| Responsibility | Contract and observed state |
|---|---|
| Kernel startup | [MT-219](MT-219.json) registers `device.gpu.shell`. [MT-222](MT-222.json) binds renderer-only, revocable startup authority to real process birth and shell generation. A registration, account, model, profile or runtime lease cannot mint it. In the Vulkan checkout `MT-213/vulkan-lane/h` at `222e6d3bd`, `src/frontend/handshake_shell/shell/src/authority.rs` lines 120–121 still unconditionally return `StartupRefusal::NoDeviceAuthority`. Check other pending work before repairing it. Never bypass it with a test device. |
| GPU and memory | [MT-203](MT-203.json) AC203-1–7 puts device, queue, pool, resource and budget ownership in Handshake. Current and future render, inference and 3D modules use scoped typed clients. The same checkout has `GpuOwner`, `attach_client` and `memory_use` in `src/frontend/handshake_native/vulkan-renderer/src/owner.rs` lines 158, 237 and 293. Implementation exists. Independent acceptance remains PENDING. No requirement for a separate Vulkan process was inferred. |
| Lifetime and diagnosis | Account for real allocations, reservations, staging, pressure, shared versus dedicated memory and in-flight work. Retain ownership until settlement and reclaim once. Verify loss/recovery, resize, detach and shutdown. Correlate `internal_diagnostics` with standalone Palmistry. MT-199 AC199-8 requires mutually exclusive native runtime, MCP and watcher ownership during transition. A unique port per process cannot establish exclusivity. |

**The release sequence** comes from `packet.json#/operator_vulkan_gui_refactor_20261125/order_and_gate`, MT-199 AC199-7–12 and MT-220 AC220-1–8.

1. Bring together MT-203 ownership, MT-214 window/surface/input/accessibility, MT-215 Argus and Palmistry ports, and the required canonical asset work. The Vulkan resume note flags a Kumihimo pin gap. Verify the actual published revision and host pin. Preserve the separate registration and issuer dependencies.
2. MT-213 requires the zero-egui x64 Windows gate with all eleven checks and independent PASS before docking and migration. Existing experimental work, an S4 result or screenshots alone cannot open this gate. Respect its recorded failure path.
3. Then route MT-199/200/201/212 into the new shell. MT-216/217/218 extract code editor, rich editor and host state under recorded writer releases. Keep the existing egui host frozen to fixes only, with each new-shell counterpart accounted for. No new egui features.
4. MT-202 must prove the real candidate, including the original WP012, CKC and WP1 workflows. Only then can MT-199 switch installer, launcher, CI and manual in one recorded commit with the previous release, tag and rollback steps intact.
5. MT-220 removes the old stack against the exact approved list. Verify its complete AC220-3 dependency and patch exclusions, replacement coverage, restored settings/layout/keymap/session, consistent Argus IDs, **fresh freeze and crash survivor records with egui absent**, documentation and packaging. AC220-7 requires a recoverable branch and release artifact. Verify existing recovery coverage. If absent, keep the removal blocked under the no-new-branch order and request only that concrete decision.
6. MT-221 reconciles the complete legacy census and native mappings with independent switch-over evidence. Preserve the separate Tauri/React `app/` for WP-017. Its residual retirement belongs to WP-018. This boundary does not exempt any native egui component.

</topic>

<topic id="working-copies" wp="WP-KERNEL-012" summary="Exact roots, source identities and incomplete work">

## Handshake (Product) · working copies

The live governance root is `wt-gov-kernel` on `gov_kernel`. Resolve the configured artifact root or discover `Handshake_Artifacts` beside that kernel. Below, **A** is its `WP-KERNEL-012` folder, **R** is `A/MT-172/r52` and **V** is `A/MT-213/vulkan-lane`. The historical MT-172 folder holds work for many MTs. The desktop repair base, trial and combined candidate are different Git checkouts. Use only working WP-012 code. The operator excludes `main` from this assignment.

| Location | Observed HEAD | What the next owner must distinguish |
|---|---|---|
| `R/app-engine-profiles-1` | `bf58c9ae7` | Trial source. `R/el10/release.json` pins tree `415d7e790`. Trial under `A/MT-172/trial-bf58c9ae/app`. Check actual processes and executable hashes before using evidence. Leave the user's app, backend and Palmistry alone. |
| `R/app-desktop-join-1` | `1074f2baf` | Claude's stated base for new desktop fixes, tree `da9a6db53`. Contains the folder indexing work. |
| `R/app-next-1` and `R/app-join-2` | `df9c4e515` | Combined candidate, tree `036526538`. Inspect the delta and independent tips before choosing a repair destination. `17e3f1985` is present here. It does not settle the performance MTs. |
| `R/app-code-index-1` and `R/app-code-folder-1` | `5640624af` | Already an ancestor of `1074f2baf`. Avoid a duplicate implementation. |
| `R/app-note-delete-1` | `cdbb1771c` | Three MT-142 deletion repairs awaiting reconciliation and independent proof. Keep note deletion UI work separate from backend receipts. |
| `R/app-rights-1` | `fe770770c` | MT-224 delegated launch. Compare `A/after-172/MT-224-schema-delegated-starts.surql` with live schema history, revision 175 after 174, and verify workspace authority. A draft cannot authorize a migration. |
| `R/app-mt175-1` | `2a4789cbf` | Repairs for the missing MT-175 behavior. Check the manual search focus, resource sampling, actions per frame and startup/shortcut behavior against the AC1 finding. |
| `R/app-recorder-1` | `33c41619c` | MT-225 recorder work. Its measurements and event-name disposition are still open. |
| `R/app-mt228-1` | `4b9dbf97e` | Recorded sessions, Loom AI, spawn tree and media work. Preserve untracked design-pack-40 fonts. |
| `V/h` | `222e6d3bd` | Separate Vulkan history. `V/RESUME.md#mt-199-writing` identifies Notes edit/save/create work including `427d9fb64` as written and uncompiled. Preserve its build hold and disk assignment. |
| `A/test-cut/clone` | `093b28fb2` | Detached removal proposal based on `a4e2ec141`. Keep for comparison. No permission to apply the entire patch. |

The R inventory found 64 `app-*` Git copies with object alternates, 60 detached and four on local branches, with 18 distinct tips after ancestry reduction. Preserve object providers including `app-front-1`. Protect local changes in `app-chat-3-check` (four Cargo files with temporary Dexterity paths) and `app-mt228-1`. Recheck dirty files, alternates, child processes, active owners and unique commits before acting. A clean detached checkout can hold the only copy of a commit.

**Two checks prevent duplicate work**

- `R/app-next-1-check-logs/check-native-4.log` reports `src/frontend/handshake_native/src/app.rs` lines 24588 and 24647. A temporary from `settings_save_cell.try_lock()` still holds an immutable borrow at `self.settings_went_through()`. `check-core-5.log` finished the dev check. This says nothing about native runtime acceptance.
- A Git ancestry check on `1074f2baf` confirmed `5640624af`. In the native `src/app` directory, `code_explorer_view.rs` lines 189 and 318, `code_index_view.rs` line 152 and `code_files.rs` line 515 show the control, Stop and progress. Compare only remaining menu/palette, skipped counts, empty-state actions, unindexed code-reference and receipt requirements against the applicable criteria. The older trial led Claude to duplicate a diagnosis.

</topic>

<topic id="last-proof" wp="WP-KERNEL-012" summary="Interrupted chip proof and bounded results from the trial">

## Handshake (Product) · what the last run proves

The last manual attempt got through sign-in. The code navigation index POST and logout returned HTTP 403 `HSK-403-PROTECTED-RESOURCE`. Claude inspected `stage.rs` / `capture_channel_binding` and `local_account.rs` / `channel_request`. **Cause UNVERIFIED.** Check the canonical authenticated account, workspace and channel path before touching chip layout. Preserve protections. Do not recover secrets or replay the temporary `hand/idx.py` session.

[MT-116](MT-116.json) still says BLOCKED. Its `blocked_on` names MT-027, which has PASS_V18, while `depends_on` still names failing MT-068. Resolve the live dependency and the approved order before scheduling. AC-116-1 through 4 require the same font metric for the label and pill, containment through at least 44 characters, direct opening and description of legible frames at exact measured ID lengths, resolved, missing and code-ref variants, and visual regression proof on MT-034/042/068/074. A captured file by itself cannot settle this.

**Trial results on `bf58c9ae` only** · `R/el10/{native,core,attach}/rows.jsonl`

99 attempts covered 87 distinct selectors. 67 passed first time, 5 passed after an unsuccessful attempt, 7 failed twice and 8 failed once. Keep both attempts and their context. Of 85 entries in part 1, 62 match the exact program and selector, 19 have a matching program and final test name with a different module path, and four have no such match. Verify all 19 before crediting them. Parts 2 and 3 have 54 and 321 entries respectively without a match in el10. These lists do not set the acceptance floor.

| Evidence under R | Actionable reading |
|---|---|
| `el10/attach/05,07` | MT-008 AC006 live hover failed twice. Retain the failure and diagnose the required path. |
| `el10/attach/06,08` and `el7/results.tsv` row 0764 | MT-153 canvas failed then passed in 48.4 s. Block collection has a green result. Check candidate relevance and the outstanding V17 verdict before commissioning repeats. |
| `el10/native/0012,0032` and `0031,0033` | MT-034 and Stage embed/save paths failed twice. `0030` IC11 was green. The FEMS cases around `0023–0029` include an indexing failure. Do not assume one common cause. |
| `el10/core/0052,0056` | MT-142 load failures include 16 deletion timeouts, two unacknowledged requested deletes and a ledger mismatch of three rows versus one explainable row. Compare the separate repair tip first. |
| `el10/core/0057,0058` | Local catalogue startup failed twice. Root cause open. This does not establish that all model calls fail. |
| `el10/next-version.json` | A proposed batch for index, code navigation, FEMS and interconnect cases. Require a live criterion or invalidated proof before spending time on a selector. The n-gram speed case belongs to WP-004. |

</topic>

<topic id="cleanup" wp="WP-KERNEL-012" summary="Test reduction, product debris, warm targets and removal boundaries">

## Handshake (Product) · remove waste without losing coverage

**The test cut exists. It is not safe to replay as a batch.** On `1074f2baf`, 1,278 of 7,976 tracked paths matched test, spec or fixture naming patterns. 786 Rust files under `src` contain the literal `#[cfg(test)]`. The groups overlap. A test module in a source file does not establish that it ships in the release binary.

| Existing evidence | What it means for removal |
|---|---|
| `A/test-cut/clone`, `a4e2ec141..093b28fb2` | 6,348 files differ, including 4,641 copied `.GOV` paths, 1,448 under `src`, 180 under `app` and 70 under `tests`. The `src` and `app` diff alone removes 521,321 lines and adds 8,251. The series also changes CI, manuals and root files. Separate by purpose. Protect live kernel records and runtime consumers. |
| `A/test-cut/{delete,keep,open-mt-tests-deleted,review,unsure,dead-product-code}.tsv` | Respectively 8,506, 3,106, 1,265, 57, 12 and 117 data rows. Rows can overlap and include whole files. The review identifies missing selected, access and data checks. Later repairs restored some. Compare actual survivors and replacements on the intended head. Treat text-only reachability as unverified. |
| `A/backend-split/plan-draft-1.md` and `test-programs.json` | Draft from `43c51d6a` / `40d100f1`, including 486 backend test programs. Existing consolidation commits include `150faaf45` and `f72aff152`. Reconcile duplicate aggregate includes, empty support programs and test isolation with current Cargo declarations. Preserve selectors and process boundaries. |
| [MT-220 migration map](WP-KERNEL-012-MT-220-test-migration-map-1074f2baf.json) | Static comparison against shell `7d0b5c19e`, 229 files, 2,145 cases, 1,836 egui cases. 156 rows lack a replacement, 13 only share identifiers, 52 have no egui text and 8 are support/shims. No row authorizes a drop. Preserve the switch-over dependencies of MT-220/221. |
| `A/after-172/dead-code-candidates.md` | Old recovery and mailbox helpers, duplicate routes and hardcoded repo references need caller and feature checks. Some belong to WP-009 or still serve the old app. Keep MT-223 claim/restart coverage and unrelated functions with the same names. |

The explicit order lives in `packet.json#/operator_backend_crate_split_20261224_decision` and `#/operator_less_code_rebuild_20261224`, with `MT-172.json#/operator_direction_20261224_remove_old_tests`. Reduce tests first. Combine compatible programs, preserve isolated ones, separate storage dependencies, then Flight Recorder and kernel, then remaining pieces one at a time. Reconcile what already landed. Keep all required features working. Avoid scope changes from the draft.

**Reusable build outputs** · identify the actual owner before allocation

| Candidate | Last evidence |
|---|---|
| `A/t` | Dev core check per `R/app-next-1-check-logs/check-core-5.log`. Confirm checkout, profile, feature and target compatibility. |
| `A/r` and `A/MT-172/r07/t` | Release core and native target locations in `R/production-build-bf58c9ae/out/build.json`. Preserve reusable dependencies and the trial. |
| SSD grant, `team-b/target` | `R/el10/build.py` identifies the trial test build using `R/c8-core`. Check the current owner and exact input tree. |
| SSD grant, `team-a/target` | Vulkan reuse candidate. Confirm with its owner before any change, including partial cleanup. |

`packet.json#/operator_decision_20261217_c_drive_build_grant` defines the machine-local location and permitted uses. `#/operator_decision_20261221_ssd` raises only the total cap to **220 GB across owners**. Keep the harness store guard intact. Recheck device free space, aggregate unique bytes, active locks, processes and ownership immediately before each allocation and round.

`A/after-172/c-disk-20261224.md` proposed 68.3 GB and separately identified 20.17 GB of possible Vulkan files. These are historical estimates. `A/cleanup-20261224/list-1.tsv`, `list-1-caches.tsv` and `list-2-governance.tsv` mix parent and child scopes. For example, the first lists `MT-172/r08` for removal while the cache list retains its 27.267 GB `val/target`. **Never delete a parent containing a retained child.** Refresh the exact list, exclude protected contents and present net savings, ownership, lost proof and rebuild cost. No removal or approval has occurred in this handoff.

</topic>

<topic id="open-work" wp="WP-KERNEL-012" summary="Reading order for each outstanding group">

## Handshake (Product) · remaining work

These groups point to existing work. Read the actual dependency, amendment and verdict for the selected item. Numbers below are MT suffixes. The index at the end lists the exact IDs and recorded states.

| Work | MTs | Where the lead should pick up |
|---|---|---|
| Code navigation, storage and editor performance | 008, 043, 064, 065, 128, 167, 168, 169 | After the recorded post-172 work, revisit 168 F1/F3 and the indexed grant/delete scans. Compare the optimization with the required measurements. 167 and 169 depend on 168. Trace hover and FEMS indexing failures through 167, and creation/resave timing through 169 for 043/128. Keep the original thresholds. |
| Notes, Stage, references and interconnection | 033, 034, 046, 068, 074, 116, 117, 124, 143 | Check 033 V9 against the precise amendment and AC-007. Do not silently substitute the proposed field wording. Resolve 034/068 for the shared layout proof. 074 V8 needs the second four-OP run on the same build with no residual rows. Preserve the 124 end-of-WP reverted RED. |
| Native host, terminal, authority and data | 079, 098, 120, 121, 125, 140, 142, 153, 154 | Use the real mounted panes, save attribution, viewport and chosen workspace. Preserve 125's two-workspace reverted RED. For 142 V2, assess deletion fixes, 16 workers, cancelled shutdown and the unfinished 64-worker/50,000 operation run. Defer the expensive run until its harness and inputs are stable. 153 V17 was inconclusive. Resolve its two native cases before dependent 154. |
| Import reconciliation | 171, 173, 174, 175 | `validation_ac1_20261224` on `df9c4e515` passed AC1 only for 171/173/174. All four MTs remain BLOCKED. 175 AC1 failed on manual search focus, resource sampling control, swarm actions per frame and startup panes/settings shortcuts. Inspect `2a4789cbf` before rework. |
| Publication, admission, recovery and shutdown | 185, 186, 187, 188 | Respect 186 → 185 → 187, authentic registry publication, recovery authorization and production shutdown. A generated registry draft cannot establish publication. |
| Pinned modules and host behavior | 190, 192, 194, 196, 198, 210, 211 | Verify actual consumption of the text mechanics and rich document modules. Preserve selection/list behavior in 194. Check Engine Profiles and the GenieX NPU requirement in 196. Keep 198 asset ownership and 210's failed standalone schema proof distinct from 211 host adoption. |
| Shell, Notes, input and rendering | 199–203, 212–222 | Respect the direct Vulkan routing and owner holds. Use the recorded AC199-8 host lock issue, then AC199-9 and AC199-10 when migration is eligible. Preserve 200/201 and GPU ownership dependencies. Check 213–218 and 222 against their own gates. 219 AC219-3 needs a named human review of the exact registry diff and hash. Resolve the v02.229 reference against the recorded run note. No switch-over before 202 or early retirement under 220/221. |
| MCP and runtime reliability | 204–209 | Verify admission, deadlines, cancellation, ownership, resource policy, claim fencing, replay and the dependent Dev Command Center surface. Old allocation holds referring to 172 need a fresh authority check. |
| Models, events, backend and old app | 224–228 | Reconcile delegated launch, Flight Recorder persistence, local/cloud turn history, loaded model, Stop, streaming, backend ownership and native coverage of the old web app. Keep the Inference Lab disposition separate. |
| End-of-WP checks | 045, 127 | Preserve the large-document proof and the specified remaining ignored cases, idle release checks and final sweep. Keep expensive final-only proofs out of the fix loop. |

**Product priorities from the operator**

- Verify full Notes and code editor workflows at their existing acceptance boundaries, including the callable APIs. Continue into HSKernel cloud and local model access. Keep the contracted API path usable by models, especially for Notes.
- Use Argus for real inspection, actions, values and screenshots by authorized internal and external agents. Inspect actual rendered frames. Check readability, discoverability, overlap, resizing and important state where GUI proof applies. Keep tests quiet.
- Distinguish Flight Recorder business events, `internal_diagnostics` app/inference/GPU performance and the independent read-only Palmistry observer. Palmistry must keep host-load evidence useful through an app crash, stall or freeze. Never turn it into a control channel.
- The operator reported a cramped trial sign-in screen and account controls crowded at the top after login. `local_account.rs` around 724 and 861 shows a strip and an authenticated Account menu. Verify the rendered behavior against the existing menubar and layout requirements. The requested direction is a legible sign-in and Account in the top menubar. Do not add a new profile/workspace or image-library isolation system.
- Full access and automatic review by a cloud or fresh small local model are Dexterity preferences for a separate authorized decision. Preserve existing controls. The observations above do not amend any MT or PT.

</topic>

<topic id="validation" wp="WP-KERNEL-012" summary="Acceptance evidence and remaining independent decisions">

## Repo Governance · which outcomes still need proof

**How to spend the next build** · Use **batched, non-fail-fast validation with failure aggregation and incremental retesting** under the applicable Gameplan and WP rules.

| Decision | Lead action |
|---|---|
| Is a build needed? | Identify the uncovered MT/PT criterion. Reuse valid proof first, then an exact compatible binary. If compilation is necessary, share one warm Cargo build per compatible package, profile, feature set and target across eligible MTs. |
| A case fails or times out | Preserve the result. Let independent cases finish on the frozen candidate. Check both the runner and the enclosing job. Honor prerequisite, safety and operator stops. |
| What needs repair? | Compare selected cases with actual results. Keep failures, timeouts, skips and missing evidence distinct. Group by demonstrated cause, assign independent fixes together and queue changes for the next candidate. |
| What runs again? | During repair, rerun only failed, missing and affected cases within authorized limits. Retain all mandatory closure, integration and independent proofs. |

See the [successor prompt](WP-KERNEL-012-host-lead-successor-prompt-20261226.md) for WP012-LEAD-017–020 and 036–040.

The packet is **In Progress**. Snapshot from the exact `MT-###.json` contracts, excluding `MT-136-candidate-boundary.json` and the unused 176–182 range. MT-136 itself is present. Before reconciliation the tracker omitted 50 MTs and disagreed on 22 more. The 24 December open list, parity hints and prior handoffs cannot override a current contract. Compare `criterion_amendment_20261224` in 033, 043, 046, 098, 120 and 128, including IC18 in 046, with the original text, delegation and last finding. Preserve every feature and original failure. Escalate an unresolved conflict without rewriting the criterion.

| Recorded state | Count | Interpretation |
|---|---:|---|
| PASS_V* | 153 | Preserve the verdict and candidate. Reassess only relevant changed inputs or uncovered outcomes. MT-158/159 include PASS_V6. |
| FAIL_V* | 13 | 008, 043, 046, 064, 065, 068, 079, 098, 128, 143, 154, 168, 210. |
| BLOCKED | 33 | Inspect the live blocker and partial verdict. |
| READY | 10 | MT-213–222. Readiness is distinct from permission to run on a device. |
| PENDING | 12 | Retain dependencies, decisions and open items. |

**Picotasks and proof targets**

| Owner | Exact source | Evidence boundary |
|---|---|---|
| [MT-172](MT-172.json) · 41 | `#/picotask_plan/items` | `#/validation_v2_20261224` passed the parent on `bcd095f4`. `R/validator-bcd095f4/verdict.json#/picotasks` accepts zero individual PTs. `R/closeout-drafts/picotask-results-bcd095f4.tsv` covers only 29 distinct PTs. Check PT010, 021, 024, 034 and all remaining rows individually. The December 23 note on five accepted picotasks records source reading alone. The separate-validator run 0984 and crash recovery evidence cannot be called green by omission. |
| [MT-212](MT-212.json) · 92 | `#/picotask_plan/items` and `#/vulkan_direct_routing_20261125/rows` | 67 WP012, 20 CKC and 5 WP1. The 67-row dependency matrix misses 25. 69 items route parts to other MTs. Rejoin each part at the parent. `#/picotask_state_note_20261224` on `7f9d06f5d` describes 80 in code, 8 partial and 4 waiting. No runtime verdict follows from that reading. Two character-sheet items await the operator's redesign. |
| [MT-225](MT-225.json) · 17 | `#/execution/picotasks` | Include 12a, 12b and 12c. Preserve the pre-change baseline and each `done_when`. OI225-5 still lacks fixture sizing and store measurements. OI225-13 needs the operator's decision before AC225-4 can pass on 14 events now returned by name instead of `system`. |
| [MT-214](MT-214.json) · separate repair history | `#/e9b_fixes_20261127/picotask_1` through `picotask_3`, `#/e9f1_fix_design_20261128/picotasks` 1–8 and `#/e9f1_pt9_20261128` | Preserve both numbered groups separately, existing proof, optional PT-7, hold decisions and `#/e9_pt4_pt6_remaining_proof_20261128`. The third E9B entry describes six egui literals awaiting a build slot at that time. Check later evidence. These 12 references do not imply 12 new mandatory runs. |
| 197 contracts · 760 entries | `#/scope/proof_targets` | Some have PT labels, for example PT-142-7. Check every applicable entry against its source. Count separately from the 150 primary picotasks. Retain the `proof` and `closure_unit` structures of newer contracts too. |

The MT-172 record documents an expansion from about 150 selected store tests to 987 required checks. `MT-172.json#/operator_direction_20261224_no_invented_criteria` cancelled that expansion. `#/operator_direction_20261224_contract_only_and_working_app` controls the reading of the historical B1–B7 findings. Retain red, omitted and inconclusive evidence without manufacturing a new MT-172 gate.

**Whole-WP obligations**

- `packet.json#/operator_decision_20261222_mt172_pass_scope/whole_wp_open_conditions` retains actual 39-entry registry publication with authentic evidence, four navigation Flight Recorder references and dependent navigation/recovery proof for PT025, and exact HSKernelSDK source, revision and compatibility or an authorized disposition.
- `#/integration_closeout_obligations/items` preserves ICO-012-001 native all-target lint and ICO-012-002 full native suite on the WP union at the specified boundaries. Require independent integration validation. An individual MT verdict cannot settle them.
- `#/host_lead_20261222_whole_wp_condition_watcher_lock` and `#/host_lead_20261222_whole_wp_condition_routing_byok` are recorded host-lead concerns. Check the actual watcher authority and exact-launch consent provisions against the binding contracts. A lead note alone cannot add a pass condition.
- `#/governance_pin` fixes `896f4e15`. `#/operator_adoption_20261221` renews only the selected delta. Keep applicable later decisions and budgets, earlier verdicts, evidence and real approval boundaries. The current restriction to the working WP overrides historical instructions to use an integration branch. If a final action needs excluded access, identify that exact blocker and leave it open.

</topic>

<topic id="index" wp="WP-KERNEL-012" ingestable="true" summary="Read-only index of contracts and picotasks at the snapshot">

## Repo Governance · machine-readable inventory

MT suffixes are zero-padded. Resolve each to `MT-###.json#/lifecycle/status` and read the complete contract. The PT rows contain the zero-based source index, exact ID and title. For MT-212 the fourth field is the December 24 static observation. It is never a verdict. The routing array has the same ID at each index. This index is a snapshot for comparison only.

```json
{
  "statuses": {
    "BLOCKED": ["033","034","045","074","116","117","120","124","125","127","140","142","153","167","169","171","173","174","175","186","187","188","190","192","194","199","204","205","206","207","208","209","211"],
    "FAIL_V1": ["210"],
    "FAIL_V3": ["128","168"],
    "FAIL_V4": ["143","154"],
    "FAIL_V6": ["043"],
    "FAIL_V7": ["068"],
    "FAIL_V8": ["098"],
    "FAIL_V9": ["008","046","064","065","079"],
    "PASS_V1": ["001","002","003","004","005","006","007","009","010","011","012","013","015","016","017","018","019","020","030","031","037","038","039","040","041","044","047","048","049","050","051","052","053","054","055","056","057","058","059","060","061","062","063","069","071","073","075","076","077","078","080","081","082","083","084","085","086","087","089","090","091","093","095","097","099","100","101","102","103","104","105","106","107","110","112","114","118","119","126","133","134","139","145","146","149","160","161","163","166","183","184","189","191","193","195","197","198","223"],
    "PASS_V10": ["036"],
    "PASS_V11": ["121"],
    "PASS_V13": ["042"],
    "PASS_V15": ["032"],
    "PASS_V18": ["027","109"],
    "PASS_V2": ["123","132","135","148","156","162","170","172"],
    "PASS_V3": ["092","094","096","131","150","164"],
    "PASS_V4": ["111","113","130","165"],
    "PASS_V5": ["014","021","022","024","028","029","072","115"],
    "PASS_V6": ["035","141","147","151","152","157","158","159"],
    "PASS_V7": ["025","070","108","122","137","138","144"],
    "PASS_V8": ["026","067","088","136","155"],
    "PASS_V9": ["023","066","129"],
    "PENDING": ["185","196","200","201","202","203","212","224","225","226","227","228"],
    "READY": ["213","214","215","216","217","218","219","220","221","222"]
  },
  "tracker_missing": [],
  "tracker_differs": [],
  "tracker_missing_20261228": ["MT-171","MT-173","MT-174","MT-175","MT-183","MT-184","MT-185","MT-186","MT-187","MT-188","MT-189","MT-190","MT-191","MT-192","MT-193","MT-194","MT-195","MT-196","MT-197","MT-198","MT-199","MT-200","MT-201","MT-202","MT-203","MT-204","MT-205","MT-206","MT-207","MT-208","MT-209","MT-210","MT-211","MT-212","MT-213","MT-214","MT-215","MT-216","MT-217","MT-218","MT-219","MT-220","MT-221","MT-222","MT-223","MT-224","MT-225","MT-226","MT-227","MT-228"],
  "tracker_differs_20261228": ["MT-035","MT-068","MT-070","MT-079","MT-092","MT-094","MT-096","MT-098","MT-111","MT-122","MT-130","MT-136","MT-143","MT-153","MT-154","MT-155","MT-157","MT-158","MT-159","MT-168","MT-170","MT-172"],
  "MT-172.json#/picotask_plan/items": [
    [0,"WP012-MT172-PT001","Exact imported-source conservation"],
    [1,"WP012-MT172-PT002","Connected routing and authenticated context"],
    [2,"WP012-MT172-PT003","Routing action and schema policies"],
    [3,"WP012-MT172-PT004","Public routing lifecycle regressions"],
    [4,"WP012-MT172-PT005","Recovery witness and bounded replay repair"],
    [5,"WP012-MT172-PT006","Ordered outbox and committed acknowledgement repair"],
    [6,"WP012-MT172-PT007","Retired database lifecycle assertion conservation"],
    [7,"WP012-MT172-PT008","Model selection replacement harness"],
    [8,"WP012-MT172-PT009","Knowledge and CRDT helper conservation"],
    [9,"WP012-MT172-PT010","Promotion and exact-scope assertion conservation"],
    [10,"WP012-MT172-PT011","Recovery API and retired assertion closure"],
    [11,"WP012-MT172-PT012","Independent Palmistry lifecycle survival"],
    [12,"WP012-MT172-PT013","Diagnostics public/native executable composition"],
    [13,"WP012-MT172-PT014","Terminal outbox assertion closure"],
    [14,"WP012-MT172-PT015","Manual helper and original manual acceptance"],
    [15,"WP012-MT172-PT016","Retained Ollama destination and default boot"],
    [16,"WP012-MT172-PT017","Retained process reclaim destination"],
    [17,"WP012-MT172-PT018","Durable writer, overflow and reopen assertions"],
    [18,"WP012-MT172-PT019","Supported-backend restart and resume"],
    [19,"WP012-MT172-PT020","Actual MemoryPack workflow witness"],
    [20,"WP012-MT172-PT021","Private navigation membership and document links"],
    [21,"WP012-MT172-PT022","Canonical Artifact producer and registrations"],
    [22,"WP012-MT172-PT023","Private run-memory witness"],
    [23,"WP012-MT172-PT024","Private Artifact payload witness"],
    [24,"WP012-MT172-PT025","Private microtask witness"],
    [25,"WP012-MT172-PT026","Original real-model launch and runtime ownership"],
    [26,"WP012-MT172-PT027","Canonical model registry and provider selection"],
    [27,"WP012-MT172-PT028","Actual native Operator Chat"],
    [28,"WP012-MT172-PT029","Consumed CKC identity acceptance binding"],
    [29,"WP012-MT172-PT030","Consumed CKC review and export acceptance binding"],
    [30,"WP012-MT172-PT031","Carried CKC shared integration obligations"],
    [31,"WP012-MT172-PT032","SingleRun consent, vault and frontend secrecy"],
    [32,"WP012-MT172-PT033","CRDT snapshot and real update conservation"],
    [33,"WP012-MT172-PT034","All six routing waves, cancellation and leases"],
    [34,"WP012-MT172-PT035","Native DTO, canonical router and embedded lifecycle"],
    [35,"WP012-MT172-PT036","Canonical manual and behavior coverage"],
    [36,"WP012-MT172-PT037","Operator Chat event cardinality"],
    [37,"WP012-MT172-PT038","Flight Recorder, internal diagnostics and Palmistry bindings"],
    [38,"WP012-MT172-PT039","One coherent changed-candidate compile"],
    [39,"WP012-MT172-PT040","Join all consumed original acceptance"],
    [40,"WP012-MT172-PT041","Moved swarm event-ID proof ownership"]
  ],
  "MT-212.json#/picotask_plan/items": [
    [0,"GUI-WP012-172-CHAT","Canonical Operator Chat model/session launch and transcript","IN CODE"],
    [1,"GUI-WP012-172-MODELS","Model registry/provider selection and lifecycle receipts","IN CODE"],
    [2,"GUI-WP012-172-ROUTING","Truthful routing lifecycle/recovery/cancel/authority result","IN CODE"],
    [3,"GUI-WP012-172-SCOPE","Account/session/provider invalidation and secret ownership","IN CODE"],
    [4,"GUI-WP012-172-DIAGNOSTICS","Correlated live activity and observer diagnostics","IN CODE"],
    [5,"GUI-WP012-172-MANUAL","Discoverable Operator Chat/provider/runtime manual","IN CODE"],
    [6,"GUI-CKC-MT-004-atelier-entry","Atelier module entry, sibling tabs and menu navigation","IN CODE"],
    [7,"GUI-CKC-MT-007-argus","Atelier Argus inspect, steer and terminal observation","IN CODE"],
    [8,"GUI-CKC-MT-009-sheet","Character sheet selection, versioned edits and recovery","WAITS: person's redesign"],
    [9,"GUI-CKC-MT-010-media","Albums, membership provenance, paged media and attribution","IN CODE"],
    [10,"GUI-CKC-MT-011-search","Fuzzy, vector and combined search with tag notes","IN CODE"],
    [11,"GUI-CKC-MT-012-story-moodboard","Story content and honest moodboard operations","IN CODE"],
    [12,"GUI-CKC-MT-013-book-layout","Default book layout and optional middle work area","IN CODE"],
    [13,"GUI-CKC-MT-014-posekit-export","Posekit split view, rotation and traced backend export","IN CODE"],
    [14,"GUI-CKC-MT-015-markers-framing","Pose marker and output framing editing","IN CODE"],
    [15,"GUI-CKC-MT-016-artifact-links","Sheet-version artifact attach, reuse and detach","WAITS: person's redesign"],
    [16,"GUI-CKC-MT-017-ingest","Dataset review, classification and CKC linkage","IN CODE"],
    [17,"GUI-CKC-MT-018-contact-sheet","Contact-sheet layout, preview and lineage","IN CODE"],
    [18,"GUI-CKC-MT-030-facial-review","Facial analysis, shard review, montage and export","IN CODE"],
    [19,"GUI-CKC-MT-020-prompt-feedback","Prompt receipts, review, rewrite and export","PARTLY"],
    [20,"GUI-CKC-MT-042-settings","Atelier feature preferences in shared Settings","IN CODE"],
    [21,"GUI-CKC-MT-062-model-ops","Model-operation lease and receipt controls","PARTLY"],
    [22,"GUI-CKC-MT-047-media-lifetime","Verified byte consumers and image lifetime","IN CODE"],
    [23,"GUI-CKC-MT-050-png-recovery","Explicit retry of the same failed exported PNG","IN CODE"],
    [24,"GUI-CKC-MT-021-manual","Built-in Atelier workflow, control and recovery guidance","PARTLY"],
    [25,"GUI-CKC-MT-005-vulkan-host","Actual Vulkan host, shared diagnostics and teardown","PARTLY"],
    [26,"GUI-WP1-MT015-001","Optional BYOK Settings and redacted outcomes","IN CODE"],
    [27,"GUI-WP1-MT015-002","Official CLI login inside Settings","IN CODE"],
    [28,"GUI-WP1-MT021-001","Discoverable original console action","IN CODE"],
    [29,"GUI-WP1-MT021-002","Settings provider posture and real concurrency","IN CODE"],
    [30,"GUI-WP1-MT021-003","Engine Profiles effect and stable ID","IN CODE"],
    [31,"GUI-WP012-host-vulkan","Keep original native pane factories on actual Vulkan","IN CODE"],
    [32,"GUI-WP012-layout-dock","Keep shared-edge docking and original default worksurface","IN CODE"],
    [33,"GUI-WP012-layout-persistence","Keep canonical layout identity through reopen and multiwindow","IN CODE"],
    [34,"GUI-WP012-layout-materials","Finish only changed workbench visual states","IN CODE"],
    [35,"GUI-WP012-code-text","Retain highlighted code and virtual rows","IN CODE"],
    [36,"GUI-WP012-code-cursors","Keep multicursor and line-edit actions coherent","IN CODE"],
    [37,"GUI-WP012-code-find","Keep code find/replace options and failures usable","IN CODE"],
    [38,"GUI-WP012-code-fold","Keep fold controls aligned with virtual rows","IN CODE"],
    [39,"GUI-WP012-code-navigation","Retain completion/signatures and code navigation","IN CODE"],
    [40,"GUI-WP012-code-diagnostics","Keep scoped gutter breakpoints and quick fixes","IN CODE"],
    [41,"GUI-WP012-code-rename","Keep rename preview Apply inside its viewport","IN CODE"],
    [42,"GUI-WP012-code-diff","Keep diff/merge conflict decisions interactive","IN CODE"],
    [43,"GUI-WP012-code-format","Keep formatting scoped to the actual code selection","IN CODE"],
    [44,"GUI-WP012-code-chrome","Keep code decoration and sticky-header hit bounds correct","IN CODE"],
    [45,"GUI-WP012-rich-edit","Keep rich edits on the canonical document owner","IN CODE"],
    [46,"GUI-WP012-rich-format","Keep toolbar and block/inline formatting coherent","IN CODE"],
    [47,"GUI-WP012-rich-embeds","Keep embeds and CKC drops bounded and traceable","IN CODE"],
    [48,"GUI-WP012-rich-links","Keep wikilink resolution and chip geometry correct","IN CODE"],
    [49,"GUI-WP012-rich-slash","Keep slash menu/prompt identity and focus correct","IN CODE"],
    [50,"GUI-WP012-rich-properties","Keep document properties scoped and persisted","IN CODE"],
    [51,"GUI-WP012-rich-find","Keep rich find/replace and highlights on the real galley","IN CODE"],
    [52,"GUI-WP012-rich-journal","Keep journal/calendar selected date synchronized","IN CODE"],
    [53,"GUI-WP012-rich-save","Keep open/save/recovery/reopen genuine","IN CODE"],
    [54,"GUI-WP012-rich-reading","Keep reading mode, outline and Markdown projection coherent","IN CODE"],
    [55,"GUI-WP012-graph-tags","Keep inline tags and tag hubs on the same resources","IN CODE"],
    [56,"GUI-WP012-graph-view","Keep local/global graph controls interactive","IN CODE"],
    [57,"GUI-WP012-graph-folders","Keep canonical folder-tree label/move behavior","IN CODE"],
    [58,"GUI-WP012-graph-sidebar","Keep link/sidebar and saved-row actions bounded","IN CODE"],
    [59,"GUI-WP012-graph-wiki","Keep wiki projection overlay honest","IN CODE"],
    [60,"GUI-WP012-graph-canvas","Keep canvas placement, sections and inline edits","PARTLY"],
    [61,"GUI-WP012-graph-collections","Keep collection table/kanban/calendar actions consistent","IN CODE"],
    [62,"GUI-WP012-search-loom","Keep scoped Loom Search facets and result activation","IN CODE"],
    [63,"GUI-WP012-search-files","Keep Find in Files rows and chrome reachable","IN CODE"],
    [64,"GUI-WP012-search-handpick","Retain unchanged canonical Handpick integration","IN CODE"],
    [65,"GUI-WP012-interop-selection","Keep cross-surface selection and undo ownership","IN CODE"],
    [66,"GUI-WP012-interop-loom","Keep block addressability and scoped persistence consumers","IN CODE"],
    [67,"GUI-WP012-interop-coderefs","Keep code/note cross-references genuine","IN CODE"],
    [68,"GUI-WP012-interop-events","Keep scoped Flight Recorder drilldown bound to real actions","IN CODE"],
    [69,"GUI-WP012-fems-retrieval","Keep relevant-memory capsule availability visible","IN CODE"],
    [70,"GUI-WP012-fems-proposal","Keep proposal review/commit/retry identity durable","IN CODE"],
    [71,"GUI-WP012-interop-stage","Keep Stage route/capture and actual completion","IN CODE"],
    [72,"GUI-WP012-interop-locus","Keep Locus reference/job drilldown scoped","IN CODE"],
    [73,"GUI-WP012-navigation-menus","Keep menus and navigation effects coherent","IN CODE"],
    [74,"GUI-WP012-navigation-status","Keep editor status and language controls accurate","IN CODE"],
    [75,"GUI-WP012-settings-hierarchy","Build discoverable module/feature Settings navigation","IN CODE"],
    [76,"GUI-WP012-settings-profiles","Keep complete profile editing and full-profile dispatch","IN CODE"],
    [77,"GUI-WP012-manual-topics","Keep original editor manual topics and real tool IDs aligned","IN CODE"],
    [78,"GUI-WP012-inspect-layout","Keep canonical Kumihimo tree in visual debugging","IN CODE"],
    [79,"GUI-WP012-inspect-capture-auth","Keep screenshots permission and lifetime bound","IN CODE"],
    [80,"GUI-WP012-argus-actions","Keep quiet actions attributable to real effects","IN CODE"],
    [81,"GUI-WP012-diagnostics-export","Keep debug-bundle export/download authorized","PARTLY"],
    [82,"GUI-WP012-runtime-mcp","Project MCP admission/reconnect/cancellation in Kernel DCC","IN CODE"],
    [83,"GUI-WP012-runtime-budget","Project actual resource admission and remaining budgets","IN CODE"],
    [84,"GUI-WP012-runtime-fences","Project current claimant and attempt fences","PARTLY"],
    [85,"GUI-WP012-runtime-recovery","Project legacy recovery lineage and replay state","IN CODE"],
    [86,"GUI-WP012-runtime-shutdown","Keep actual shutdown ACK/drain failures truthful","PARTLY"],
    [87,"GUI-WP012-gpu-ownership","Bind unresolved canonical GPU allocation owner","WAITS: new shell"],
    [88,"GUI-WP012-proof-workflows","Qualify changed flows in the existing Coding batch","WAITS: build and run"],
    [89,"GUI-WP012-process-terminal","Keep terminal launch tied to chosen workspace","IN CODE"],
    [90,"GUI-WP012-input-ime","Keep font fallback and inline IME composition real","IN CODE"],
    [91,"GUI-WP012-input-unicode","Keep Unicode segmentation and honest complex-script support","IN CODE"]
  ],
  "MT-225.json#/execution/picotasks": [
    [0,"PT225-01","Capture the baseline before any change"],
    [1,"PT225-02","Define the SurrealDB Flight Recorder schema"],
    [2,"PT225-03","Implement the SurrealDB recorder for the FlightRecorder trait"],
    [3,"PT225-04","Idempotent replay (transferred MT-172 B4)"],
    [4,"PT225-05","Diagnostics store on SurrealDB"],
    [5,"PT225-06","Replace duckdb_connection() consumers with typed methods"],
    [6,"PT225-07","Role mailbox DuckDB tables"],
    [7,"PT225-08","Retention through a non-privileged service path"],
    [8,"PT225-09","Export bundle and optional JSONL export"],
    [9,"PT225-10","Runtime wiring"],
    [10,"PT225-11","Remove the dependency, feature and stub"],
    [11,"PT225-12a","Migrate in-crate tests and harness"],
    [12,"PT225-12b","Migrate integration tests"],
    [13,"PT225-12c","Migrate bins and the Tauri app tests"],
    [14,"PT225-13","Delete duckdb.rs and stale comments"],
    [15,"PT225-14","Performance at 30-day volume"],
    [16,"PT225-15","User manual and HBR-INT-009 record"]
  ],
  "MT-214.json": [
    "#/e9b_fixes_20261127/picotask_1",
    "#/e9b_fixes_20261127/picotask_2",
    "#/e9b_fixes_20261127/picotask_3",
    "#/e9f1_fix_design_20261128/picotasks/0",
    "#/e9f1_fix_design_20261128/picotasks/1",
    "#/e9f1_fix_design_20261128/picotasks/2",
    "#/e9f1_fix_design_20261128/picotasks/3",
    "#/e9f1_fix_design_20261128/picotasks/4",
    "#/e9f1_fix_design_20261128/picotasks/5",
    "#/e9f1_fix_design_20261128/picotasks/6",
    "#/e9f1_fix_design_20261128/picotasks/7",
    "#/e9f1_pt9_20261128"
  ]
}
```

</topic>
