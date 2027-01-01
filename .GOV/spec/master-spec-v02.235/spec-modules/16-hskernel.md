---
schema: handshake.indexed_spec.module@1
spec_version: "v02.235"
bundle_id: "master-spec-v02.235"
module_id: "16"
section_id: "16"
title: "16. HSKernel"
source_baseline_version: "v02.233"
source_baseline_path: ".GOV/spec/master-spec-v02.233/spec-changelog.jsonl"
source_record: "entry v02.233 #/authority"
source_record_sha256: "7ef7137ec4f7261c836f8955784b2572d94b80e83db7a581c49a9fd3293f32dd"
source_body_original_sha256: "9ed6e34b1dd2ae44b5d861e76f441e03dfedbee9294d530634c9a0227dc4dc0c"
body_sha256: "9ed6e34b1dd2ae44b5d861e76f441e03dfedbee9294d530634c9a0227dc4dc0c"
metadata_rule: "frontmatter is machine metadata; body follows after this block"
---
# 16. HSKernel

[ADD v02.233] HSKernel is the reusable backend module that does the bookkeeping for every project under its host app and runs the models that work on those projects. This chapter states product requirements. It does not claim that any of them is built.

## 16.1 What HSKernel is

[HSKERNEL-001] HSKernel MUST be a backend module that other apps can reuse. Handshake Desktop is its first host app.

[HSKERNEL-002] HSKernel MUST contain: the connection contracts through which modules and tools attach (HSKernelSDK), Dexterity, the project records, the stock templates, the message boards, the fail logs and the automation.

[HSKERNEL-003] HSKernel MUST work in a host app that has no Loom, no Studio and no Handshake screens.

[HSKERNEL-004] The host app supplies the database connection, sign-in, secrets and screens through declared contracts. HSKernel MUST NOT depend on database tables or code that belong to another module of Handshake.

[HSKERNEL-005] This chapter is the source of the HSKernel requirements. The reusable implementation is then developed in and published from the existing HSKernel kit in the Handshake Portal Asset Library. A second, competing kit MUST NOT be created.

## 16.2 Product governance and repo governance are two things

[HSKERNEL-006] Product governance is what HSKernel does, while the app runs, for the projects it holds. Repo governance is the set of files, rules and scripts with which people and agents build Handshake itself, such as `/.GOV/`, `AGENTS.md` and `CLAUDE.md`.

[HSKERNEL-007] Repo governance is not a product requirement. HSKernel MUST NOT read it, write it, copy its file layout or need it in order to work.

[HSKERNEL-008] Handshake itself is meant to become a project in HSKernel, held like any other project. HSKernel then takes over the work that repo governance does today.

[HSKERNEL-009] That takeover happens per project, at one moment that the Operator approves. Before that moment repo governance is the only authority for building Handshake, and afterwards HSKernel is. The same work never has two authorities. For this, a separate tool outside HSKernel converts the existing records once into the JSON format of a project export, and a person imports that file under HSKERNEL-068 and HSKERNEL-071.

## 16.3 The database holds the records

[HSKERNEL-010] The database connected to HSKernel MUST be the only authority for specifications, codexes, build rules, templates, work packets, microtasks, picotasks, fail logs, message boards and states.

[HSKERNEL-011] HSKernel MUST NOT keep work packets, microtasks or picotasks as files on disk, in a project folder or in Git. This includes JSON files, JSONL files and Markdown mirrors.

[HSKERNEL-012] A person MUST be able to export a single record, such as one work packet or one specification chapter, and choose JSON or Markdown. JSON follows the structure of the record in the database. Markdown is made for reading. An export states its source record, revision and time.

[HSKERNEL-066] A person MUST be able to export a whole project in one action: its specification, codex, build rules, templates, work packets, microtasks, picotasks, fail logs, message boards, states and links. JSON is the standard format and has every ID, field and link of everything the person may see. Markdown can be chosen as well.

[HSKERNEL-067] A project export MUST list what it contains and what it leaves out. It never contains passwords, keys or records that the person may not see.

[HSKERNEL-068] A person, and never a model, can import a JSON project export as a new project, for example on another computer. An import MUST NOT overwrite or change an existing project, and its records are marked as imported, so that an edited file cannot pass as work that HSKernel checked itself.

[HSKERNEL-071] Imported states, verdicts, check results, authors and times are statements from the file. They MUST NOT count as passed, unlock other work or start automation until HSKernel has checked them again. The mark that a record was imported cannot be removed and stays in later exports. Consents, rights and running models are not imported. Import needs the direct confirmation of a signed-in person. Work records get new IDs and keep the old ID as a reference. Codex and build rules keep their IDs (HSKERNEL-022).

[HSKERNEL-013] An export is a copy to read. Changing, adding or deleting an exported file MUST NOT change a record, and HSKernel MUST NOT read a record of an existing project back from an export.

[HSKERNEL-072] HSKernel MUST NOT write an export into a project folder or into Git, and MUST NOT give an export to a model as its task.

[HSKERNEL-014] Git holds the code of a project. A record refers to code by its commit.

[HSKERNEL-015] HSKernel MUST support a database backup and a tested restore, because no second copy of the records exists on disk.

[HSKERNEL-016] Every change of a record MUST keep the earlier revision, who or what made the change, and when.

[HSKERNEL-017] Each project's records MUST stay separate. Access follows the account and resource rules of sections 5.9 and 11.1.

## 16.4 Projects and stock templates

[HSKERNEL-018] HSKernel MUST set up a new project with the same folder structure every time. Product code, build output and test files have separate folders, and test files MUST NOT be placed in the product code.

[HSKERNEL-019] Each project MUST hold its own specification, in chapters by topic.

[HSKERNEL-020] HSKernel MUST hold stock templates for the codex, the build rules, the work packet, the microtask and the picotask. A new project starts with its own copy and can change that copy to fit its needs and workflow.

[HSKERNEL-021] HSKernel MUST offer editing of a project's specification, codex and build rules, and separate editing of the stock templates, including adding fields and rules.

[HSKERNEL-022] A stock rule MUST keep the same ID in every project. An ID is never renumbered or given to another rule.

[HSKERNEL-023] A project that changes a stock rule keeps its ID, and HSKernel shows the difference from stock. A rule that exists only in one project is recognizable as such by its ID.

[HSKERNEL-024] A change of a stock template MUST NOT silently change an existing project. HSKernel shows the difference, and the project takes it over only when a person accepts it.

## 16.5 Work packets, microtasks and picotasks

[HSKERNEL-025] HSKernel MUST hold work packets, microtasks and picotasks for each project. A microtask belongs to one work packet.

[HSKERNEL-026] A picotask belongs to one microtask. It is a single step that a small local model can finish in one run with the context that HSKernel gives it. Using picotasks is optional.

[HSKERNEL-027] Each of the three MUST show its state and stage, its goal and limits, what it depends on, the chapters and rules that apply, the results handed in, and the time it took.

[HSKERNEL-028] HSKernel MUST give a model the chapters and rules that apply to its task, and not the whole specification or rulebook. The model can ask for more.

[HSKERNEL-029] A project can set how finely work is split for each kind of model, so that a strong model is not forced through steps meant for a small one. The required checks and the verdict stay the same.

[HSKERNEL-030] Locus (section 2.3.15) is the work tracking of HSKernel. Its tracking, dependency and ready-work rules stay in force where this chapter does not change them.

## 16.6 Models hand in work, HSKernel does the paperwork

[HSKERNEL-031] Models MUST NOT write or edit paperwork. A model hands in its work to HSKernel through a defined operation, and HSKernel makes the record.

[HSKERNEL-032] The model supplies text: what it did, what it found and what is still open. HSKernel MUST itself supply every fact it can establish, including IDs, model identity, times, commit, changed files, commands run, exit codes and test results.

[HSKERNEL-033] A model MUST NOT be able to set a state, a verdict, a time, an identity or a check result. Models get no direct write access to the database of HSKernel.

[HSKERNEL-069] A model can only propose text for a task, specification, codex, build rule or template. Goals, limits and required checks take effect when a person, or a project rule that a person has set, accepts them. The model that does the work MUST NOT be able to change them.

[HSKERNEL-070] HSKernel MUST itself run the required checks, on the handed-in commit, in a clean copy that the model cannot change. Changed tests or check settings are shown and need separate acceptance.

[HSKERNEL-075] HSKernel MUST be able to check handed-in work in two ways: it runs the evals and the test suite that are written in parallel with the code, and it starts a validator agent or a team of validator agents. A project chooses one of them or both.

[HSKERNEL-034] HSKernel MUST check handed-in work against the task before it changes a state. Work that names a missing commit, lies outside the limits of the task or lacks a required result MUST be refused with the reason.

[HSKERNEL-035] What a model states and HSKernel cannot establish MUST be recorded as a statement of that model and never as proof.

[HSKERNEL-065] A model's own confidence score MUST NOT count as a check.

[HSKERNEL-036] The verdict MUST NOT come from the model that made the work, from a model that it started or steered, or from a model that started or steered it for this work. Whether work is good, where that cannot be measured, is decided by another model or a person, and the record says which.

[HSKERNEL-037] The Operator can overrule a state or verdict. HSKernel records it as a decision of the Operator and does not present it as a passed check.

## 16.7 Fail log

[HSKERNEL-038] Every work packet MUST have a fail log that gathers its failures over time.

[HSKERNEL-039] HSKernel MUST add failed checks, refused work and stopped models to the fail log itself. A model can add an explanation but cannot remove or rewrite an entry.

[HSKERNEL-040] The fail logs MUST be searchable per work packet, per project and across projects, so that workflow, rules and tools can be improved from them later.

## 16.8 Message board and direct steering

[HSKERNEL-041] Every work packet MUST have a lasting message board, on which models and people leave messages that need no direct steering.

[HSKERNEL-042] Direct steering of a running model goes through the ACP of Dexterity. Leaving a message on the board MUST NOT need the ACP or a running receiver.

[HSKERNEL-043] Messages on the board and steering through the ACP MUST both be kept with the work packet, with sender, receiver and time.

[HSKERNEL-044] A message MUST NOT change a state, a limit, a right or a verdict. For the receiver it is information to weigh, and a steering instruction counts only within the rights that section 16.9 gives its sender.

[HSKERNEL-045] The Role Mailbox (section 2.6.8.10) is the basis of the message board. Its thread, lease and expiry rules are reused. Its export to files is not.

## 16.9 Dexterity

[HSKERNEL-046] Dexterity MUST be a part of HSKernel. It starts, steers and stops local and cloud models, and it holds the ACP.

[HSKERNEL-047] Dexterity MUST be able to run a local model on the machine itself, in a VM or in Kubernetes. A place that is not available is reported as such and never replaced silently by another.

[HSKERNEL-048] A cloud model MUST be able to start and steer local models through the ACP of Dexterity.

[HSKERNEL-049] A model that is started or steered by another model MUST NOT get more rights than the model that steers it. Stopping the first MUST also stop every model that it started.

[HSKERNEL-050] The ACP gives a model the files and task data it needs. The model returns text and work, which HSKernel handles under section 16.6.

[HSKERNEL-064] Every model that Dexterity starts, also in Kubernetes, MUST follow the isolation rules of section 3.5 and the process records of section 5.7.

[HSKERNEL-051] The Engine Profiles rules (section 4.3.7.6) and the rules for running several models (section 4.3.9) stay in force. Dexterity in HSKernel is their owner.

## 16.10 Automation and takeover

[HSKERNEL-052] HSKernel MUST be able to start a next step by itself when a state changes. Example: a coder hands in its work, and HSKernel starts a local model to check it.

[HSKERNEL-053] HSKernel MUST detect a model that keeps failing without progress, stop it, free its memory and let another model take over, including a cloud model.

[HSKERNEL-073] Progress means that a required check that failed now passes. The project sets how many attempts without progress are allowed. The default is two.

[HSKERNEL-054] The model that takes over MUST get the same work packet, microtask or picotask, the fail log, the message board and the commit where the work stands. It MUST NOT need the chat of the stopped model.

[HSKERNEL-055] The order of takeover follows section 2.6.6.8.9. A person MUST be able to give standing consent once for a project, so that a cloud model can take over from a stuck model without a new question. Standing consent names the provider, the models, the kinds of data, a cost limit and an end date (section 11.1.7.4). HSKernel makes the receipt for each request under it, and it also counts as the decision of the person at the hard gate. A request that standing consent does not cover waits for a person.

[HSKERNEL-056] Each project has limits for the number of attempts, the running time and the cost of cloud models. When a limit is reached, HSKernel stops and asks a person.

[HSKERNEL-057] Automation can be switched off for each project, and a person can stop any running model.

## 16.11 Loom connects, HSKernel owns

[HSKERNEL-058] Where the host app has Loom, work packets, microtasks and picotasks MUST be recorded in Loom, so that notes, loose ideas, images, renders, reference images and positive and negative prompts can be linked to them.

[HSKERNEL-059] Loom holds its own item for a record, with its Loom identity, tags, links and searchable text. The contents and state stay in HSKernel, and a change in Loom MUST NOT change them.

[HSKERNEL-074] HSKernel gives a record its ID and title, also where there is no Loom. Where there is Loom, each project belongs to one Loom workspace.

## 16.12 Screens

[HSKERNEL-060] The Dev Command Center (section 10.11) is the screen in Handshake Desktop for projects, work and models in HSKernel. It shows the records of HSKernel and changes them only through its operations. It holds no records of its own.

## 16.13 Which text goes first

[HSKERNEL-061] Where an older section conflicts with this chapter about who owns project records, where they are stored or who may change them, this chapter goes first. The rest of that section stays in force.

| Older text | What changes |
|---|---|
| 2.3.15 (Locus) | The records and operations stay. Only HSKernel itself calls an operation that sets a state, such as the gate, close and complete operations, and a model never holds the right to do so. File paths, Markdown mirrors, the two-way synchronization with `TASK_BOARD.md`, hand edits of a mirror and SQLite storage go. The task board is a view of the database. |
| 2.6.6.8 (Micro-Task Executor) | Task definitions, progress and the run ledger are records in HSKernel and not files. |
| 2.6.8.7, 2.6.8.8 and 2.6.8.13 (specification and session log) | Records and specification chapters are kept in HSKernel and not in files or folders. |
| 2.6.8.10, 4.3.9.7, 7.2.0 and 11 part 7 (Role Mailbox and the two channels) | The export of messages into the project folder goes, and no handoff waits for it. Work packet messages go to the message board. |
| 2.6.8.12 (automation levels) | A model never approves its own work, nor a change of a task, specification or rule, and its confidence score never passes anything. A verdict by another model follows HSKERNEL-036. Automatic approval means a project rule that a person has set, on checks that HSKernel ran. |
| 6, v02.166 to v02.169 rules on record files, and the matching rows in 12 | The record in HSKernel replaces the JSON file as the authority. |
| 7.5.4.8 (boundary between repo and app) | The ban on reading or writing `/.GOV/` stays. The database of HSKernel replaces `.handshake/gov/` as the place of the records. |
| 4.3.9.12.5 (storage of model sessions) | The database replaces SQLite and files. |
| 7.5.4.1 to 7.5.4.7, 7.5.4.8 apart from that boundary, 7.5.4.10 and 7.5.4.11 (Governance Kernel and Governance Pack) | These describe repo governance and are not the design of HSKernel. The principles stay: work and verdict are separate, and a chat is not a record. Sections 4.3.9.12 to 4.3.9.21, which stand in the middle of the 7.5.4.10 templates, are product requirements and stay in force. |
| 5.6 (build rules) and the roadmap line in 7.6 on working with the Governance Kernel | These apply to building Handshake. The build rules of a project in the app are records in HSKernel. |
| 7.6 (roadmap) | Lines that ask for JSON or Markdown record files, mirrors or synchronization of the task board no longer apply. |
| 10.11 (Dev Command Center) and 11 parts 7.2, 11.1.5 and 11.5.4 | Project, run, handoff and approval records belong to HSKernel. Mirror checks go, and `.handshake/workspace.json` and `devcc.db` hold no records. Roles hand in work and no longer write packets, and events refer to records instead of file paths. |
| 4.3.3.4.5, 4.3.9.9.2 and 7.2.4.1 (order of escalation) | Section 2.6.6.8.9 decides the order. |
| 2.6.6.8.9.1, 2.6.6.8.9.4, 4.3.9.14 and 11.1.7 (consent for cloud models) | Standing consent (section 11.1.7.4) is added. Everything else in these sections stays. |
| 10.12 Loom, in module 11 | The list of item types is closed today. It gets a type for work items that refers to the record in HSKernel, a link type for work and a creator type for links that the system makes. |

## 16.14 When it is proven

[HSKERNEL-062] Acceptance MUST show in the running product that:

1. a model cannot set a state or a verdict, also not by calling the database or an operation directly;
2. handed-in work with an invented commit, test result or time is refused or recorded only as a statement;
3. creating, changing or deleting files on disk changes no work packet, microtask or picotask;
4. an export in JSON and in Markdown matches the record, a project export in JSON has everything that the person may see and lists what it leaves out, and changing an exported file changes nothing in the project;
5. two projects keep their own rules, while stock rules have the same IDs in both;
6. a real cloud model steers a real local model in a VM, within its own rights;
7. a stuck local model is stopped and another model finishes the task without the old chat, a cloud model takes over under a standing consent, and a request outside that consent is not sent;
8. a model cannot pass by loosening its task, its tests or its check settings, or through a verdict of a model that it started;
9. an edited import does not count as checked work;
10. the fail log and the message board survive a restart, and a model cannot remove an entry from the fail log;
11. HSKernel works in a second host app without Loom and without Handshake screens.

[HSKERNEL-063] Kubernetes is proven separately. It does not hold up the acceptance of running on the machine itself and in a VM.

## 16.15 Handshake Portal

[HSKERNEL-076] Handshake Portal is planned to hold a cloud copy of the HSKernel database. It is a copy. The database connected to HSKernel stays the authority (HSKERNEL-010).

[HSKERNEL-077] Handshake Desktop is planned to be free, and HSKernel MUST work in it without Handshake Portal. In Handshake Portal the Git hosting (Forgejo), the asset library, the RSS feed and notes are planned to be free. The connection to Handshake Desktop and the extended features are planned to be paid.
