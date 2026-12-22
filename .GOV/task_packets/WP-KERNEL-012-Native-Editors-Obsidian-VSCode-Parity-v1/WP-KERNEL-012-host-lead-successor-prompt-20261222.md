---
file_id: WP-KERNEL-012-host-lead-successor-prompt-20261222
file_kind: handoff_prompt
updated_at: 2026-12-22
wp_id: WP-KERNEL-012
state_ref: MT-172.json
---

<topic id="takeover" summary="Start here and retain the live build">

# Take over WP-KERNEL-012 as host lead

The operator's current scope is "resume mt172 with your specialised teams and dont stop until it passes validation. reuse the successful build, only run the missing or failed tests and resolve blockers autonomously. stop after mt 172". Coordinate specialists. Do not write product code yourself. Keep implementers and independent validators separate. Work through every justified MT-172 action. Do not move on to another MT or merge main. Preserve budgets and evidence.

**First, attach to the existing R48 job.** Start in handshake_main. Resolve the common worktrees parent, then Handshake_Artifacts/WP-KERNEL-012 under it (A). Use the actual configured artifact root if different. V = A/MT-172/r48/val. Check V/logs immediately. At 03:31 local on Dec 22 the detached build was live. Do not start a second build, reuse a PID without checking its creation time, remove a marker, or take an occupied slot. Check for the previous validator binding and coordinate a single owner before any new action. Agent names here identify prior responsibilities, not guaranteed active sessions.

Read-only PowerShell from handshake_main

```powershell
$worktrees = Split-Path -Parent (Get-Location).Path
$artifacts = if ($env:HANDSHAKE_ARTIFACTS_ROOT) { $env:HANDSHAKE_ARTIFACTS_ROOT } else { Join-Path $worktrees 'Handshake_Artifacts' }
$wpArtifacts = Join-Path $artifacts 'WP-KERNEL-012'
$val = Join-Path $wpArtifacts 'MT-172/r48/val'
$logs = Join-Path $val 'logs'
Get-ChildItem -LiteralPath $logs
Get-ChildItem -LiteralPath "$logs/observer-build"
Get-Content -LiteralPath "$logs/observer-build/watch-ready.json"
Get-Content -LiteralPath "$logs/observer-build/observe.jsonl" -Tail 2
Get-ChildItem -LiteralPath $wpArtifacts -Filter 'slot-disk*'
Get-Process -Id 142956 -ErrorAction SilentlyContinue | Select-Object Id,Path,@{Name='CreationFileTime';Expression={$_.StartTime.ToFileTimeUtc()}}
```

At the last check the observer was PID 142956 FILETIME 134423783611883769, watch SHA prefix 5ccc94ac, Bash 140272, validator 71532, Cargo 112860. C owner mt172-r48-wpv. Four binaries had linked, the library test was compiling. Observations every 25s, inspect at least every 60s while active. Inspect resource.failure, errors and exit status before reporting success. The snapshot can age. A build.running.json may outlive its child. Check build.json, observer-build/outer-exit.json, process identities, actual slot release, post.json and hashes. If post is absent after both slots and compiler are clear, have one validator follow the existing inventory.py post contract once after confirming the prior owner will not run it. Preserve all logs. No tests authorized by build approval.

</topic>

<topic id="authority" summary="Use live governance and exact feature source">

Read root AGENTS.md and CLAUDE.md, then use sibling wt-gov-kernel/.GOV for live governance. Read codex/Handshake_Codex_v1.4.md, roles_shared/records/HANDSHAKE_BUILD_RULES.json, the assigned folded role protocol, spec/SPEC_CURRENT.md and the applicable Master Spec sections. The live packet directory is task_packets/WP-KERNEL-012-Native-Editors-Obsidian-VSCode-Parity-v1. Read packet.json, MT-172.json, assigned gameplan.yaml and confirmations. Use the gameplan skill and existing controller for the correct role, worktree and moment. Prior orientation is WP-KERNEL-012-host-lead-successor-prompt-20261216.md and WP-KERNEL-012-host-lead-handoff-20261216.json. Apply later decisions and current records first. Read A/teams/team-rules-20261217.md.

Use packet operator_delegation_20261221 (515d1874), MT-172 delegated_resolution_20261221 and host_lead_20261221/20261222 keys. Record concrete decisions, preserve acceptance, timings, attribution and retry counts. One diagnostic per exhausted failure and one confirmation after demonstrated correction. No unchanged retry. No broad test sweep. Do not treat an update request as a stop. Keep Handshake (Product) separate from Repo Governance in operator updates.

Product checkout is sibling wtc-native-editors-v1, feat/WP-KERNEL-012. Verified clean local, tracking and remote e801596a93a4e24dda266c98f109b00d78fa6133 tree 6771ac489dc5c04d81171d88d7482fdb7946cc01. gov_kernel admission commit 374c357199c54773b25783b89c5b5605df051284. Recheck live. Only host lead integrates reviewed compiled private checkpoints by guarded FF to the WP branch and commits scoped .GOV records in wt-gov-kernel. Preserve unrelated work. No edits to main, no clean/reset, no new branch or worktree cleanup.

</topic>

<topic id="next" summary="Only missing or failed proof">

R44 at 44510a11 built successfully. Preserve the passing context-bundle replay (155.31s, a378c95c) and all still-valid results. R45 b60cc77a reduced repeated linked-row reads in four SurrealDB functions and preserved inverse declarations. R46 0382a73a added opt-in static diagnostic labels. R47 e801596a changed the current FINAL pin only. The standalone parser reproduced the old catalog and four old blocks. The new hash 5579cea1a2849e031e9fd75c471f9a16f8eab7ad0fa0956af5b45d82f48a75fd is a prediction until measured. R47 warm library check exit 0, 560 warnings, receipt 232b5a74. Seven new formatting differences were identified in R46, see r47/compile/rustfmt.json. Do not blanket-format inherited drift or claim formatting PASS.

R48 is one --no-run build using team-b/target and the exact DB8 profile, digest a279fd30 for the decision, 30414103 for the config. Preserve R44 copies under V/r44-preserved and receipt 76011b5e. Thirty old R12/R19 outputs were verified, archived and retired, 15,867,970,048 bytes. No further removal approved by that decision. Allocation 0e698e04 measured 199,569,461,964 unique bytes, 18.5 GB build reserve, 15 GB remeasure, 1.5 GB Portal reserve, 220 GB aggregate cap, 50 GiB free floor. Reinspect before each allocation or cleanup. Preserve MT-172/r07/t and warm caches.

After verifying build and post inventory, recheck scripts against actual emitted binaries and module selectors. Use the existing dormant launchers in V. Review each release separately, refresh GP checks and require live passive observer before launch. Shared D sampler A/MT-172/r44/val/recovery/logs/diskq.log, PID 144392 FILETIME 134423725280851912 at handoff. Check expiry, never duplicate. Require six samples <=2 over >=300s with latest fresh, single isolated store, GP131 and exact protected 50 before and after. No credential changes. Use separate owner directories and no concurrent embedded runs.

1. Schema validator pin_projection. V/schema/verify-runtime.py f90d61e0. Run only the three required cases in order, each after accepted predecessor receipts. First mt139_current_schema_info_pin_matches_fresh_mem_catalog, then revision_171_upgrade_and_reopen_preserves_base_and_final, then bootstrap_is_concurrent_restart_safe_and_receipt_is_live. Inspect measured BASE and FINAL. Preserve historical pins. Check r47/report.json for remaining genuinely affected deltas.
2. Recovery validator pin. V/recovery/verify-runtime.py 8f065887. R44 race 849dda0f missed the original 15s join. R45 changes its linked-record reads. After demonstrated applicable correction and release, confirm the race once, then its pending 10s sibling only after success. No deadline changes.
3. Validator focus172. V/focused/verify-runtime.py 7460641e. R44 foreign c3a16ccb failed the positive owner projection at diagnostics test line 785. Use R46 static phase/class only. Hold dependent posture and row 10 until green. R44 chat b9900a9a failed Cloud launch at line 1123 before replay, with two store entries retained. Leave them alone. A prior confirmation is spent. Establish changed-path evidence and separate authority before any new attempt.
4. AC9 validator. V/ac9/verify-runtime.py ac2e32b5. R44 bd45b9bd failed line 1209 in authority production and shutdown. No designation category was observed. Do not assume a timeout. The new capture separates static failure classes. Review changed path before release. The required host_lead_20261222_r48_ac9 decision has not been granted. Read the script's exact digest and decision fields.
5. B3 current manual version .42 has missing targeted API, content and behavior checks. Reconcile against host_lead_20261222_b3_inspection, the three newly linked manual binaries and earlier receipts. Preserve green tests. Use the actual verdict and batch records for remaining cases, including outstanding row 3 and B1–B7. Do not count the library check as B7.

</topic>

<topic id="closure" summary="Independent acceptance remains open">

Formal verdict remains FAIL_V1. Read A/MT-172/r07/closeout/validator/verdict.json, MT-172 r172_validator_verdict_20261213, r172_batch14_20261216, later decisions, and the original AC1/AC2. Reconcile B4 on the final candidate using the existing remediation helper. Verify B5 and exact B6 scopes, then independent B7 on stable inputs. No self-certification.

Read host_lead_20261222_external and independently recheck packet.json lines 2921–2922 and 3100–3137. Actual published registry had 37 entries, while the approved draft requires 39. MT-185 owns real publication and authentic Flight Recorder proof. MT-184 passed, MT-186 remained blocked on native deployment and authenticated context. The exact draft already has human approval. Separate PT025 navigation evidence still requires four real Flight Recorder references and canonical producer, receipt, grant and validator bindings. The current leaf clears the references. No unchanged acquisition, fabricated references or weakened assertions. Confirm whether upstream evidence has since arrived. Preserve the MT-172-only scope, complete independent work and report exact unresolved dependencies if no authorized route remains. Stop after MT-172.

</topic>
