//! What the editor asks its host to do.

use handshake_rich_document_model::node::HsLinkNode;


/// An editor event enqueued into `RichEditorState.pending_events` for the WP-011 host shell to drain
/// and route (E11/MT-069). This MT only ENQUEUES; routing (open the Loom block / navigate to the
/// document) is owned by the parent shell (`app.rs` + `event_bus.rs` + `command_registry.rs`).
///
/// EXPECTED EVENT SHAPE (documented per MT impl note): the shell matches on the variant and uses the
/// carried `ref_kind`/`ref_value` (for a wikilink) or `source_document_id` (for a backlink) to route
/// through the existing navigation bus. The events are intentionally small value types (no borrows)
/// so they survive being parked across frames.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditorEvent {
    NoteEmbedActivated {
        embed: serde_json::Value,
        context: handshake_rich_editor_document_state::EditorSaveContext,
    },
    /// WP-KERNEL-012 MT-043: the operator or an AccessKit agent selected one exact rich-note code
    /// block for editing in the native code editor. `block_path` is the stable document-model path
    /// captured from the rendered block; the shell binds that exact path and original text to the
    /// code panel so `editor.code.save` can reject a stale/replaced block instead of overwriting the
    /// first code block it happens to find.
    CodeBlockOpenRequested {
        /// The SurrealDB-backed rich document that owns the code block.
        document_id: String,
        /// Exact owning-document structural snapshot captured with the block path. The save bridge
        /// rejects any intervening document change, including identical-text positional drift.
        document_snapshot: serde_json::Value,
        /// Exact child-index path from the document root to the selected code block.
        block_path: Vec<usize>,
        /// Optional Tiptap `attrs.language` value used to seed native syntax highlighting.
        language: String,
        /// Exact code snapshot displayed when the native code panel was opened.
        code: String,
    },
    /// A wikilink chip was clicked. The shell routes `ref_kind`/`ref_value` to Loom or the document
    /// viewer (e.g. `ref_kind="wp"` -> open the WP record; `ref_kind="note"` -> open the document).
    WikilinkActivated {
        /// The backend ref kind (`wp`, `file`, `note`, … or `unknown`).
        ref_kind: String,
        /// The target value the shell resolves.
        ref_value: String,
        /// Whether the link resolved to a known kind (an unknown link still emits the event so the
        /// shell can show a "cannot resolve" toast rather than silently doing nothing).
        resolved: bool,
    },
    /// A persisted block or heading reference retains its full typed identity.
    NoteReferenceActivated { reference: HsLinkNode },
    /// A backlink entry was clicked. The shell navigates to `source_document_id`.
    BacklinkActivated {
        /// The document that links to the current one (the navigation target).
        source_document_id: String,
    },
    /// A transclusion's "Open block" button was clicked. The shell opens the referenced LoomBlock.
    TransclusionOpenRequested {
        /// The transcluded block id.
        ref_value: String,
    },
    /// WP-KERNEL-012 MT-057: the operator confirmed "Create note \"{title}\"" on an UNRESOLVED
    /// wikilink. This is the COMMAND-BUS intent the click handler emits INSTEAD of calling
    /// `POST /knowledge/documents` inline on the egui frame (RISK-007 / MC-007 — frame-freeze
    /// avoidance). The async intent handler ([`super::runtime::WikilinkRuntime::dispatch_create_note`])
    /// performs the create, then rewrites the originating mark Unresolved -> Resolved (AC-002).
    CreateNote {
        /// The (trimmed) title of the unresolved link to create.
        title: String,
    },
    /// WP-KERNEL-012 MT-058: an inline `#tag` chip was clicked. The shell routes the tag onto the
    /// WP-011 navigation/command bus (`command_registry` + `event_bus`) so the MT-023 tag hub for the
    /// tag opens — the chip NEVER opens the hub directly (RISK-005 / MC-005, mirroring the wikilink
    /// navigation-request pattern). Carries the persisted hub ID, or a legacy typed-tag name,
    /// and the original display name.
    TagActivated {
        /// Preserve the typed discriminator and exact persisted value/label across frames.
        reference: HsLinkNode,
    },
}

/// WP-KERNEL-012 MT-057: the editor command-bus intent vocabulary is carried on [`EditorEvent`]
/// (the events the shell drains from `RichEditorState.pending_events`). The MT contract names the
/// create intent `EditorIntent::CreateNote`; this alias makes that name available without forking a
/// second event enum, so `EditorIntent::CreateNote { title }` and `EditorEvent::CreateNote { title }`
/// are the SAME value type (one command bus, one drain path — REUSE-NOT-FORK).
pub type EditorIntent = EditorEvent;
