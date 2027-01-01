---
file_id: wp-kernel-012-spec-changes-draft
file_kind: spec_change_proposal
updated_at: 2027-01-01
---

<topic id="summary" status="draft" wp="WP-KERNEL-012" summary="What the Operator is asked to approve">

## What changes

Draft for the approval of the Operator. The Master Spec (v02.235) was not edited.

- A note is stored as its exact Markdown text. Today the spec stores a tree in the form of the old web editor.
- Everything else about a note (blocks, links, tags, properties, search) is derived from that text.
- Notes and code use one editor in Rust. Tiptap, BlockNote and Monaco were parts of the old web app.
- Markdown becomes the main export, without loss. HTML stays as a second export.
- The database stays the only truth. A file is an export, and changing it changes nothing.

</topic>

<topic id="general-rule" status="draft" wp="WP-KERNEL-012" summary="One rule that covers the other mentions">

## New general rule, in 7.1.1.8

> **[NOTE-TEXT-001]** The authority of a note is its exact text (Markdown, UTF-8, line endings included) with its edit log and snapshots in SurrealDB. Block tree, links, tags, properties, tasks and search rows are derived, carry the text revision they came from, and MUST be rebuildable. Where another section names ProseMirror, Tiptap, BlockNote or Monaco as the form or editor of notes or code, this rule goes first.

This covers the other mentions, which stand in spec files 00, 02 to 08 and 10 to 12, so that those do not each need a change. They were found by search and not read one by one. The ID is a proposal.

</topic>

<topic id="per-rule" status="draft" wp="WP-KERNEL-012" summary="Present and proposed text per rule">

## Per rule

### 2.2.1.1, file 02, line 334

- **Now:** "`content` (RichText / JSON / payload): the RawContent payload (e.g. ProseMirror JSON for text, or a small structured record)."
- **New:** "`content` (text / JSON / payload): the RawContent payload (exact Markdown text for a note, or a small structured record)."

File 02, line 347, one sentence more:

- **Now:** "All AI operations reference entities by stable IDs (block ID, row ID, node ID, etc.), never by text offsets."
- **New:** the same, plus: "Exception: an edit of note text names the note ID, the exact text revision and a range in that revision. The backend refuses it when the revision is no longer current."

### 2.3.9, file 02, line 1756

- **Now:** "Documents are sequences/trees of CRDT blocks."
- **New:** "A note is one CRDT text. Its blocks are derived from that text. Other documents MAY be sequences or trees of CRDT blocks."

### 2.3.13.11, file 02, lines 2719 and 2720

- **Now:** "`RichDocument`: a versioned ProseMirror/Tiptap document JSON authority record, with schema version, CRDT snapshot refs, EventLedger promotion refs, and projection refs."
- **New:** "`RichDocument`: the versioned authority record of a note: exact Markdown text, text revision, edit log and snapshot refs, EventLedger promotion refs, and projection refs."
- **Now:** "`EditorCodeNode`: a Monaco-backed code block embedded in a RichDocument, with language id, worker/bundling requirements, source mapping, lint diagnostics, and round-trip hash."
- **New:** "`EditorCodeNode`: a code block in the text of a RichDocument, derived with language id, source range and diagnostics."

### 2.3.13.11.1, file 02, line 2737

- **Now:** "HTML is the PRIMARY file projection for RichDocument records. ... Markdown stays a deliberately lossy extractor; HTML import MUST sanitize fail-closed. Export files are projections and never authority."
- **New:** "Markdown is the PRIMARY file projection for RichDocument records and MUST give back the exact stored text. HTML is a second projection, self-contained or reference-linked, and carries data-hs-* attributes. HTML import MUST sanitize fail-closed. Export files are projections and never authority; changing one changes nothing in the database."

### 7.1.1.3, 7.1.1.4 and 7.1.1.6, file 07

- **Now:** "Recommendation: TIPTAP with BLOCKNOTE components"; "Tiptap + BlockNote is the recommended stack"; headings H1 to H3, tables and callouts optional.
- **New:** "Superseded by 7.1.1.8." Headings 1 to 6, tables and callouts are required.

### 7.1.1.7, file 07

- **Now:** tokens "MUST render as interactive UI chips/links (not plain text)" and "MUST resolve targets by UUID (rename-safe)".
- **New:** "Tokens are stored as text (`[[Name]]`, `#tag`) and MUST render as interactive links, except at the cursor and in source mode. A derived link row MUST hold the UUID of the target, so that a rename is safe."
- **Anchor, now:** `source_anchor` with document_id, block_id, offset_start, offset_end.
- **Anchor, new:** the same fields plus `text_revision`; offsets count in the text of that revision. The comment "Character offset in ProseMirror content" (file 02 line 1582, file 11 line 328) becomes "Offset in the note text at text_revision".

### 7.1.1.8, file 07

- **Now:** "the Handshake rich editor stack is locked to ProseMirror/Tiptap for rich-document structure and Monaco for embedded code-node editing. BlockNote MAY remain an implementation convenience ... The authority layer is the versioned RichDocument schema defined in Section 2.3.13.11 and promoted through the CRDT/write-box/EventLedger path."
- **New:** "Notes and code use one native text engine in Rust. The authority layer is the RichDocument record of Section 2.3.13.11, under [NOTE-TEXT-001], promoted through the CRDT/write-box/EventLedger path."
- **Now:** "Monaco-backed code nodes with language id, diagnostics, worker bundling, offline asset proof, and round-trip serialization back into RichDocument;"
- **New:** "code blocks with language id, diagnostics and the same editing functions as the code editor;"
- **Stays:** proposals by a model with preview, provenance and promotion; the ban on authority in hidden Markdown files, browser storage or chat history.

### 7.1.1.9, file 07

- **Now:** "the Tiptap/Monaco rich editor (Section 7.1.1.8)" and "code editing across many coding formats/languages via Monaco-backed code nodes".
- **New:** "the editor of Section 7.1.1.8" and "code editing across many coding formats/languages, for files on disk and for code blocks in notes".
- **Stays:** "no parallel store and no markdown-vault authority". The Markdown text is in the database, not in a folder.

### 7.1.1.10, file 07, line 297

- **Title, now:** "Rich Document Save-to-Format: HTML Primary Projection". **New:** "Save-to-Format: Markdown Primary Projection".
- **Now:** "HTML is the PRIMARY file projection for rich documents. ..." and "Markdown export remains a deliberately lossy extractor for interop. It MUST be documented as lossy and MUST NOT be treated as a round-trip or authority format."
- **New:** "Markdown is the PRIMARY file projection and MUST return the exact stored text. HTML, PDF and Word are made on demand from the derived tree and MAY lose what the format cannot hold; the export says what it left out. No export is authority."
- **Now:** "Plain-text and ProseMirror JSON exports MUST be available through the same save-to-format surface."
- **New:** "Plain-text export MUST be available through the same save-to-format surface."

### LM-LINK-002, file 02 line 1599 and file 11 line 346

- **Now:** "@mentions are embedded in the rich-text editor flow (inline in ProseMirror/Tiptap content). The editor MUST render them as interactive links that navigate to the target block."
- **New:** "@mentions are written in the note text. The editor MUST render them as interactive links that navigate to the target block."

### LM-LINK-003, file 02 line 1600 and file 11 line 348

- **Now:** "@mentions MUST be stable across renames. They reference target blocks by UUID, not by title text. If the target block is renamed, the mention display updates automatically."
- **New:** "@mentions MUST be stable across renames. The derived link row references the target by UUID. A rename corrects the text of every linking note that the person may edit, as one recorded action; in other notes the link still resolves through the UUID and shows the new name."

### LM-NOTES-004, file 11, line 931

- **Now:** "... and the Tiptap/Monaco rich editor (Section 7.1.1.8) form ONE combined work surface ..."
- **New:** "... and the editor of Section 7.1.1.8 form ONE combined work surface ..." The rest stays.

</topic>

<topic id="unchanged" status="draft" wp="WP-KERNEL-012" summary="Rules that stay, and follow-up">

## Stays as it is

LM-NOTES-003, the rules of HSKernel, and the rules about ownership and files of Loom (LM-OWN, LM-FILE).

## Follows after approval

The decision record in the code, `kernel/crdt_adr.rs`, gets the same change.

## Possibly needed, separate question

Section 10.13 gives web pages to Stage. If web pages in a window (MT-317 in the draft) are built in this packet, no text has to change, but a part of Stage is then built early.

</topic>
