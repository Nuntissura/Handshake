---
file_id: wp-kernel-012-note-form-design
file_kind: design_report
updated_at: 2027-01-01
---

<topic id="decisions" status="adopted" wp="WP-KERNEL-012" summary="Decisions of the development lead">

## Decisions

- Adopted: the database stores the exact Markdown text of a note. The five points listed under plugin functions are in the text core from the start.
- Formulas and queries follow Obsidian Bases. Dataview queries are kept as text on import and are not run.
- A trial of speed, lossless round trip and crash safety is running with another agent. This design was made by reading; nothing was built or measured for it.
- The Master Spec changes need the approval of the Operator: see `spec-changes-draft.md`. The microtasks are in `microtasks-draft.json`.

</topic>

<topic id="note-form" status="adopted" wp="WP-KERNEL-012" summary="Report 1: which form is the truth for a note">

## Recommendation

Store the exact Markdown text of a note in the database. Derive the block tree from it, and use one text engine for notes and code.

## Why text and not the tree

1. Parity. Of 175 Obsidian functions 29 are in the code. Source mode, marks at the cursor, comments, footnotes, callouts, block links and typed properties are missing or partial. On a tree each needs its own node type and converter; in text the characters are already there.
2. Lossless. The tree accepts a closed list of node types (`handshake_document/src/model/block_tree.rs`) and cannot keep `*a*` apart from `_a_`. Spec 7.1.1.10 itself calls Markdown export lossy. Exact text gives back the same bytes.
3. VS Code parity. Many cursors, folding, find, Vim and diff are built once. The code editor already has a rope buffer and edits with revision, actor and correlation.
4. Others. Obsidian keeps plain text and a cache that can be rebuilt. Logseq DB and Anytype chose structured data, and both lose data in Markdown export.

## How a note works

- **Stored:** exact UTF-8 text including line endings, an append-only edit log and regular snapshots. Tree, links, tags, properties and search rows are derived, stamped with the text revision and rebuildable.
- **Edited:** people typing together merge through a text CRDT. First candidate Yrs (MIT, already in the backend); Loro (MIT) is the alternative. Undo per author. Today's editor has no live merging: the CRDT client `backend/knowledge_crdt.rs` has no callers.
- **Shown:** one display layer hides marks away from the cursor, then wraps, then inserts blocks, as CodeMirror 6 and Zed do. Zed's editor crates are GPL: study, do not copy. Lapce is Apache-2.0.
- **Parsed:** pulldown-cmark (MIT) gives source positions, wikilinks, maths, footnotes and metadata. Obsidian extras need our own scanner. tree-sitter-md (MIT) is for colouring only.
- **Shared and searched:** rights per note in the database. Loom gets title, tags, links and search text as a derived copy.
- **Links:** the text keeps `[[Name]]`; a link row holds the fixed ID of the target. A rename updates linking notes as one recorded action. Notes that the renamer may not edit still resolve through the ID.

## Blocks of other modules

`![[picture.png]]`, `![[board.canvas]]`, or on its own line a fenced `handshake` block with kind, item ID and view. The module keeps the content. Stock Obsidian shows the fence as harmless code.

## Can a model change or hide something?

Keeping notes only in the database helps but is not enough. Needed:

- Identity (person, model, run) comes from the sign-in, not from the header `x-hsk-actor-kind`.
- A model sends only "replace this range at revision N by this text". The backend makes update and diff, and refuses anything in the CRDT that is not plain text.
- Approval binds exact base and result. An outdated proposal is refused, never merged silently (AC264-3).
- Review shows raw text with invisible characters, comments, properties, folded parts and link targets visible, and who wrote each passage.
- Text, event and author are saved together. Model revisions are never thinned out. A hash chain has a checkpoint that models cannot reach.
- Isolation: MT-232 and MT-247.

## Project paperwork

Separate records, not notes (HSKERNEL-011, 013, 031 to 033, LM-OWN-002). A note shows a record as a live read-only block. Shared are only the text viewer, diff and search. A pasted copy is marked as a copy.

## Export and import

- Same bytes: Markdown with properties, attachments, `.base` (YAML kept as text).
- Same data, not the same spacing: `.canvas`. Unknown fields are kept; module cards become file, link or text cards.
- Cannot survive in Obsidian files: rights, history, authorship, ratings, links that exist only in Loom, live module views.
- Obsidian plugins and CSS themes cannot run. Files that are not text stay attachments.
- Left out by the choice of the Operator: O-064, O-065, O-070, O-072, O-167, O-168. A `.md` in a code folder stays a file, opened in the same editor.

## What stays and what is rewritten

| Part | Result | Size |
| --- | --- | --- |
| Code buffer, find, files on disk, folding, diff | stays | small to medium |
| Accounts, rights, ledger, proposal flow, link logic, daily notes, outline | mostly stays | medium |
| Note tables, saving, drafts, history | rewrite | medium |
| Document model (4,717 lines), selection, session, block identity, export | rewrite | large |
| Live preview, tables, embeds in the Vulkan shell (17,037 egui lines mostly not reused) | new | large |
| Other code that reads the tree (78 files name `content_json`) | adapt | medium to large |

The first order of work in this report is replaced by `microtasks-draft.json`.

## What a first version would leave out

Therefore each is named in a criterion or a row: table editing in live preview; nested lists, callouts and quotes; block and heading links with rename; typed properties across notes; maths, Mermaid, safe HTML; PDF and audio embeds; canvas and base files; input method, right-to-left text and screen reader with hidden marks; many cursors; undo per author; autosave; history view, restore and compaction; display of invisible characters; index repair; import report with name clashes; export of a whole workspace; spell check and Vim; 1 MB notes; backup and restore.

## Strongest objection

Text has no guaranteed structure. Two people formatting the same words can merge into broken marks, and comfortable table editing on text is hard. Still text: damage is visible and can be undone, while a tree loses what it does not know.

## What the trial must prove (proposed limits)

1. Real Obsidian files in and out are byte-identical, and the tree rebuilds identically.
2. Live preview with table, nested callout, picture and moving 3D block in the Vulkan shell, with Japanese input.
3. A 1 MB note: typing within 16 ms, opening within 1 s. Measure Yrs and Loro (older benchmark of Loro: 4.2 s against 0.09 s).
4. 10,000 notes: open, search, rename a note with 5,000 links.
5. Two people and one model at once with a crash during saving: nothing lost, every character attributed.
6. A model that claims to be the Operator, hides text or sends an old proposal is refused or shown.
7. A query over 10,000 notes with 50,000 tasks while typing; a tag rename over 5,000 notes with a crash halfway; an AI suggestion is never found in database, draft or search.

## Not verified

All speeds; whether Kumihimo supports rows of different height with blocks inside; whether pulldown-cmark can parse only the changed part; Yrs attribution after compaction; the full rights matrix for local models; whether other routes trust the actor header. Obsidian is closed source: its behaviour is taken from its documentation.

## Sources

- github.com/obsidianmd/obsidian-help; docs.obsidian.md/Plugins/Editor/Decorations
- github.com/zed-industries/zed/blob/main/crates/editor/src/display_map.rs
- github.com/logseq/docs/blob/master/db-version.md; doc.anytype.io/anytype/data/import-and-export
- github.com/obsidianmd/jsoncanvas/blob/main/spec/1.0.md
- docs.rs/pulldown-cmark; docs.rs/yrs/latest/yrs/undo/struct.UndoManager.html; loro.dev/docs/performance/native
- crates.io and the Zed and Lapce repositories for licences

</topic>

<topic id="plugin-functions" status="adopted" wp="WP-KERNEL-012" summary="Report 2: where each chosen plugin function lives">

## Rule

What a person writes is in the text. What is calculated is derived and can be rebuilt. What has its own life (drawing, PDF, highlight) is a record that the note refers to.

| Function | Where it lives |
| --- | --- |
| Tasks with dates and repeats | In the text on the task line, in the form of the Tasks plugin (`📅 2027-01-10`, `🔁 every week`, `🆔`, `⛔`). The list over all notes is derived. Ticking in a list changes its own note, needs the right to edit it, and adds the next repeat in the same step. |
| Live queries and formulas | A query is a code block in the text; a saved base is `.base` text. Results are never stored and are calculated with the rights of the viewer. Export asks: keep the query or write today's result. |
| Typed values | Properties at the top of the text; typed rows are derived. |
| Templates, quick capture | A template is an ordinary note marked by a property; inserted text is normal text. Capture settings are a settings record. Plugin scripts do not run; there is a fixed set of functions. |
| Drawing | Own Loom record with own history and simultaneous editing. The text holds `![[sketch.excalidraw]]`. Plain JSON goes in and out. The plugin code is AGPL: idea only. |
| PDF highlights and passage links | The PDF stays unchanged as a Loom file. The link is in the text: `[[file.pdf#page=1&selection=4,0,5,20&color=red]]` (form of PDF++). A highlight without a note is a record with page, quoted words and position. |
| Tables with formulas | Table and formula line directly under it in the text. Results are also written in the cells, recalculated only when a person asks, as a recorded edit. |
| Weekly, monthly, yearly notes | Ordinary notes. A record with period, date and workspace prevents doubles. |
| Renaming or joining a tag | Tags in text stay text; the tag has a fixed ID in Loom. One action over all notes that the person may edit; others keep the old word as alias. A tag given in Loom is not written into the text; an export can add it to the properties. |
| Coloured highlights, callouts | In the text in stock syntax. Own types and colours are settings. |
| Maths, diagrams | Source in the text, picture derived. |
| Contents list | Derived; in the text only when inserted. |
| Moving list items | A text edit. What is folded is kept per person. |
| Completion | Word index derived per account; snippets are settings. |
| Spelling | Marks on the screen only; own words are a record of the account. |
| Word count | Derived. |
| Tidy rules | Settings. The result is a normal edit with preview and one undo step; off by default. |
| Pop-up editing | Two views of one open note. |
| Export to PDF and Word | Made from the derived tree on demand, with an export record. |
| AI suggestion while typing | On the screen only: not in text, log, draft, autosave, search or the view of others. Accepting makes an edit by the person that names the model and the run. |
| VS Code functions | Change nothing in the form of a note. Languages and debuggers run as helper programs through one adapter. Inline errors, blame and icons are marks on the screen. Git history stays in Git. CSV is a file or attachment. EditorConfig is only for files on disk. Output of a run is in a panel and enters a note only when a person inserts it. |

## Five points in the text core from the start

1. A layer for things that are shown but not stored: AI text, spelling, errors, results.
2. One action over many notes, saved together or not at all, and undone as one.
3. Derived rows with a position that moves with the text: tasks, headings, blocks, links, table formulas.
4. One open document with many views.
5. An edit that names two parties: who accepted it, and which model run proposed it.

## Risks

- A query or a completion can reveal hidden notes: calculate with the rights of the viewer.
- A query written by a model and opened by someone with wider rights must not flow back to the model.
- A repeat or formula could run twice: the backend does it once, tied to the revision.

## Not verified

Selection numbers against our PDF reader; the exact `.md` form of Excalidraw; formula syntax and cell results of Advanced Tables; stock syntax for six highlight colours.

## Sources

Tasks Emoji Format documentation; PDF++ README; Advanced Tables help; docs.excalidraw.com JSON schema; Obsidian Bases syntax; `obsidian-plugins.json` and `vscode-extensions.json` in this folder.

</topic>
