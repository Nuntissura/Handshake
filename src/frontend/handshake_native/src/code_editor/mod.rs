//! Native code-editor surface (WP-KERNEL-012 E1 — VS Code parity).
//!
//! MT-001 lays the foundation every later E1 microtask builds on:
//! - [`buffer::TextBuffer`] — the rope-backed, byte-addressed document buffer (sole text owner).
//! - [`highlight`] — the tree-sitter highlight pipeline ([`Highlighter`], [`HighlightScope`],
//!   [`HighlightSpan`], [`LanguageRegistry`]).
//! - [`panel::CodeEditorPanel`] — the egui widget that renders highlighted lines and exposes the
//!   AccessKit nodes a swarm agent addresses.
//!
//! MT-002 adds [`virtual_lines::VirtualLineLayout`] — the viewport-line virtualization calculator —
//! and rewires the panel to paint only the visible line window via `egui::ScrollArea::show_rows`, so
//! a 100k-line file stays under the per-frame budget.
//!
//! MT-003 adds [`cursor::CursorSet`] — the multi-cursor + column/box selection model (the Helix
//! `Selection` shape: a `Vec` of `(anchor, head)` byte-offset [`cursor::Cursor`]s) — and wires
//! Alt+Click / Ctrl+Alt+Up/Down / Alt+Shift drag / Ctrl+D into the panel, painting every caret +
//! selection over the virtualized rows and emitting a capped set of `Role::Caret` AccessKit nodes
//! (`code_editor_cursor_{n}`; the contract named `Role::TextCursor`, which does not exist in accesskit
//! 0.21 — `Caret` is the field-correct caret role) a swarm agent addresses.
//!
//! MT-005 adds [`folding`] — tree-sitter-derived code folding ([`FoldProvider`], [`FoldRegion`],
//! [`FoldSet`], [`FoldableNodeTypes`]). Foldable regions are identified from the SAME parse tree the
//! highlighter builds (exposed via [`highlight::Highlighter::tree`]); a folded region collapses to a
//! single summary line, the panel skips the hidden lines in the virtualized layout, and each foldable
//! region surfaces a `Role::TreeItem` AccessKit node (`code_editor_fold_{start_line}`) with
//! Expand/Collapse actions so a swarm agent can fold/unfold by id.
//!
//! MT-006 adds the three navigation aids that port the React editor workbench chrome into the native
//! editor: [`minimap`] (a scaled-down whole-file overview with a viewport indicator + click-to-scroll —
//! `Role::ScrollBar` node `code_editor_minimap`), [`outline`] (the tree-sitter symbol tree with
//! click-to-scroll — `Role::Tree` node `code_editor_outline`), and a go-to-line palette (Ctrl+G —
//! `Role::TextInput` node `code_editor_goto_line`). The outline reuses the SAME tree-sitter tree + the
//! same `TreeCursor` pre-order walk pattern as [`folding`] (MC-002), and all three navigation actions
//! map through the MT-002-corrected positioning units + the MT-005 fold-aware visible<->buffer line
//! mapping so navigation lands on the correct line when folds are active.
//!
//! MT-007 adds the [`gutter`] — the left-margin strip rendering line numbers, diagnostic severity
//! icons, fold triangles (MT-005 fold state), and breakpoint toggles ([`breakpoints::BreakpointSet`]).
//! It aligns row-for-row with the editor body via the SAME painted-row geometry (`RowGeometry`) +
//! MT-005 fold-aware visible<->buffer mapping, recomputes its width every frame from the live line
//! count (RISK-001), and surfaces a `Role::Group` strip node (`code_editor_gutter`), a
//! `Role::CheckBox` toggle per breakpoint line (`code_editor_breakpoint_{line}`), and a `Role::Label`
//! per diagnostic line (`code_editor_diagnostic_{line}`) — the field-correct accesskit 0.21.1 roles for
//! the contract's `Role::ToggleButton`/`StaticText`, the same documented-deviation pattern MT-003
//! (`TextCursor`->`Caret`) used. A toggled breakpoint publishes a [`breakpoints::BreakpointEvent`] onto
//! an unbounded `std::sync::mpsc` channel for the future debug-adapter MT (RISK-003: non-blocking
//! `send().ok()`). `CodeEditorPanel::push_diagnostics` is the slot MT-008's LSP client fills.
//!
//! Later E1 MTs add the LSP client (MT-008), the diff editor (MT-009), and the Monaco-parity keymap
//! (MT-010) on top of these primitives. They REUSE the WP-011 shell modules (`pane_registry`,
//! `split_layout`, `theme/*`, `accessibility/*`, `backend_client`), which these MTs also reuse rather
//! than re-creating.

pub use handshake_gutter::breakpoints;
pub use handshake_text_mechanics::buffer;
// WP-KERNEL-012 MT-049 (E1 — VS Code parity): Code actions / quick fixes. The lightbulb that turns a
// read-only diagnostic into an actionable fix. Owns the code-action request lifecycle, the action-list +
// menu state, the gutter-lightbulb decision, and the apply call — which DELEGATES to the MT-048
// WorkspaceEdit apply path (`rename::apply_text_edits_to_buffer`), never re-implementing it. Builds on the
// MT-007 gutter diagnostic store (the cursor-rest trigger), the MT-008 LSP transport (`code_action`), and
// the MT-048 multi-file/atomic apply (so cross-file fixes apply, not silently dropped).
pub mod code_actions;
pub mod code_nav;
pub use handshake_text_mechanics::cursor;
pub mod diff_editor_panel;
pub use handshake_diff_merge as diff_engine;
pub mod editor_view;
// WP-KERNEL-012 MT-071 (E11 — VS Code status-bar parity): EOL / indent / encoding / render-whitespace
// file-metadata model. Pure, egui-free logic over the document text; the per-document STATE hangs off
// the MT-010 doc model (panel.rs), and the status-bar segments (top_menu_bar.rs) read it. EOL convert
// is ONE undo step via the panel's whole-buffer `set_text` (the MT-035/050 single-undo pattern).
pub mod file_meta;
pub use handshake_find_replace as find_replace;
pub use handshake_code_structure::folding;
// WP-KERNEL-012 MT-071 (E11 — VS Code status-bar parity): language-mode detection + per-document
// override. Strict precedence UserOverride > Shebang > Content > Extension layered ABOVE the MT-001
// extension-only highlight.rs path; `available_languages()` is sourced from the MT-001 LanguageRegistry
// so the picker set matches the highlighter. The override slot hangs off the MT-010 doc model (panel.rs).
pub mod language_mode;
// WP-KERNEL-012 MT-050 (E1 — VS Code parity): Format Document (Alt+Shift+F) + Format Selection. Owns the
// LSP-TextEdit-to-buffer applier (descending-offset, UTF-16-correct), the single-undo grouping at the
// panel boundary, the formatter-capability gate, and the menu descriptors. DELEGATES the descending-offset
// apply discipline to the same pattern MT-048's `rename::apply_text_edits_to_buffer` established; binds the
// MT-008 LSP transport (`format_document`/`format_range`) additively — no second transport.
pub mod formatting;
pub use handshake_gutter::gutter;
pub mod highlight;
// WP-KERNEL-012 MT-052 (E1 — VS Code parity): jump history (the Navigate Back / Forward stack behind
// Alt+Left / Alt+Right). Pure, egui-free, in-memory session state recording cross-file cursor positions
// at the four navigation-jump sites (goto-def / references / outline / goto-line). VS Code semantics:
// forward-tail truncation on a new jump, cross-file path retention, coalescing, cap at 50. No persistence.
pub mod jump_history;
pub mod keymap;
pub mod keymap_settings;
// WP-KERNEL-012 MT-051 (E1 — VS Code parity): Line-edit buffer transforms behind the MT-010 keymap. The
// real handlers for ToggleComment / DuplicateLine / MoveLineUp/Down / DeleteLine / IndentLine /
// DedentLine / InsertTab — pure functions on the MT-001 TextBuffer + MT-003 CursorSet (no backend). Each
// transform applies per-affected-line in DESCENDING order (RISK-001), is UTF-8 correct via
// line_to_byte/byte_to_line (RISK-002), and is recorded as ONE undo entry at the panel/factory bus
// boundary (the MT-035/050 single-undo pattern, RISK-003).
pub use handshake_text_mechanics::line_ops;
pub mod lsp_client;
pub mod minimap;
// WP-KERNEL-012 MT-052 (E1 — VS Code parity): diagnostic traversal (the F8 / Shift+F8 core behind Go to
// Next/Previous Problem). Pure functions over the MT-007 gutter `GutterMarker` store (REUSED, never a
// parallel marker type) with strict before/after comparison + wraparound; ordering matches
// ProblemsView.tsx so F8 order equals the Problems-list order.
pub mod navigation;
// WP-KERNEL-012 MT-034 (E5 — code<->note cross-refs): the "Notes mentioning this symbol" side panel.
// The native-only reverse-direction surface (the React CodeSymbolPanel has only the definition + file
// lens). Lists rich docs that reference the focused symbol via interop::find_notes_referencing_symbol;
// clicking a row dispatches the shared open-document command on the MT-031 bus.
pub mod note_refs_panel;
pub use handshake_code_structure::outline;
pub mod panel;
// WP-KERNEL-012 MT-054 (E1 — VS Code parity): editor-chrome decoration math. Pure, egui-free functions
// over the MT-001 TextBuffer: matching-bracket highlight (VS Code cursor adjacency, BOUNDED scan —
// RISK-003), bracket-pair colorization (shared-depth color index, same-family match), and indent-guide
// geometry (level + x). Render/decoration ONLY — no buffer mutation (AC-007). Colors come THROUGH the
// theme/palette.rs tokens (no hardcoded hex in this file — CONTROL-4).
pub use handshake_text_mechanics::render_decorations;
// WP-KERNEL-012 MT-054 (E1 — VS Code parity): word-wrap visible-row layout math. The SINGLE source of
// the wrap-aware VisualRow list that drives BOTH the egui::ScrollArea::show_rows row count + scroll math
// AND the per-row paint (RISK-001 / MC-001), with a strict 1:1 fast path when wrap is OFF so the MT-002
// baseline render is unchanged (RISK-006 / MC-006). Pure over the MT-001 TextBuffer.
pub use handshake_text_mechanics::word_wrap;
// WP-KERNEL-012 MT-048 (E1 — VS Code parity): Rename Symbol (F2). The rename state machine, the inline
// rename input widget, the multi-file WorkspaceEdit preview model, and the descending-offset/atomic-write
// apply logic. Builds on the MT-001 tree-sitter highlight tree (identifier resolution) + ropey TextBuffer
// (apply) + the MT-008 LSP transport (textDocument/rename). A pure addition; mutates the operator's source
// files, so descending-offset apply (RISK-001) + atomic temp+rename disk writes (RISK-002) are the bar.
pub mod rename;
// WP-KERNEL-012 MT-047 (E1 — VS Code parity): LSP signature help (parameter hints) + the code-nav
// fallback signature, rendered as a floating popup above the cursor with the active parameter
// emphasized. A pure addition on the MT-008 LSP transport + code-nav client.
pub mod signature_help;
// WP-KERNEL-012 MT-053 (E1 — VS Code parity): the in-file "Go to Symbol" palette (Ctrl+Shift+O). A pure
// reuse layer over the MT-006 OutlineItem tree (flattened to FileSymbol) — no re-parse, no backend. The
// file-scoped quick-outline, STRICTLY DISTINCT from MT-030's global Ctrl+P/Ctrl+T quick-switcher.
pub use handshake_code_structure::symbol_palette;
// WP-KERNEL-012 MT-053 (E1 — VS Code parity): sticky scroll. Pins enclosing-scope declaration lines at
// the top of the viewport while scrolling inside a nested scope. A pure reuse layer over the MT-005
// FoldRegion list + the MT-002 buffer (literal declaration lines) — no re-parse, no backend.
pub use handshake_code_structure::sticky_scroll;
pub use handshake_text_mechanics::virtual_lines;

pub use breakpoints::{BreakpointAction, BreakpointEvent, BreakpointSet};
pub use buffer::{BufferError, TextBuffer};
pub use code_actions::{
    draw_lightbulb, lightbulb_color, normalize_code_actions, quickfix_item_author_id,
    quickfix_lightbulb_author_id, render_menu, AppliedAction, CodeActionController,
    CodeActionError, CodeActionItem, CodeActionResult, CodeActionState, LspCommand, MenuAction,
    CODE_EDITOR_QUICKFIX_ITEM_AUTHOR_PREFIX, CODE_EDITOR_QUICKFIX_LIGHTBULB_AUTHOR_PREFIX,
    CODE_EDITOR_QUICKFIX_MENU_AUTHOR_ID, MAX_QUICKFIX_NODES, NO_ACTIONS_TEXT,
};
pub use code_nav::{
    code_symbol_staleness_label, markdown_for_symbol, staleness_marker_for, symbol_file_path,
    CodeFileLensResponse, CodeNavCache, CodeNavClient, CodeStaleness, CodeSymbolDefinition,
    CodeSymbolNavProjection, CodeSymbolReferencesResponse, CodeSymbolResponse, CompletionItem,
    CompletionKind, HoverResult as CodeNavHoverResult, Location as CodeNavLocation,
    COMPLETION_DEBOUNCE_MS, HOVER_DWELL_MS, LOOKUP_CACHE_TTL, SYMBOL_LOOKUP_LIMIT,
};
pub use cursor::{
    byte_to_line_col, find_next_occurrence, line_col_to_byte, word_at, Cursor, CursorSet, MoveDir,
    MAX_ACCESSKIT_CURSORS,
};
pub use diff_editor_panel::{
    build_line_map, left_line_for_right_line, right_line_for_left_line, DiffEditorPaneFactory,
    DiffEditorPanel, DiffMode, Side, SyncRow, SyncScrollState, DIFF_BLOCK_ACCEPT_LOCAL_PREFIX,
    DIFF_EDITOR_PANEL_AUTHOR_ID, DIFF_MODE_TOGGLE_AUTHOR_ID,
};
pub use diff_engine::{
    diff_json_blocks, DiffBlock, DiffEngine, DiffStatus, MergeBlock, MergeChoice, MergeEngine,
    MergeStatus,
};
pub use editor_view::{
    CompletionOutcome, CompletionPopup, CompletionState, HoverOutcome, HoverState, HoverTooltip,
    CODE_EDITOR_COMPLETION_ITEM_AUTHOR_PREFIX, CODE_EDITOR_COMPLETION_POPUP_AUTHOR_ID,
    CODE_EDITOR_HOVER_AUTHOR_ID, CODE_EDITOR_HOVER_GOTODEF_AUTHOR_ID,
};
pub use file_meta::{detect_indent, Encoding, Eol, IndentKind, IndentStyle, RenderWhitespace};
pub use find_replace::{FindEngine, FindQuery, Match, MAX_PATTERN_LEN, REPLACE_ALL_CAP};
pub use folding::{FoldProvider, FoldRegion, FoldSet, FoldableNodeTypes};
pub use formatting::{
    apply_text_edits, apply_text_edits_to_string as apply_format_edits_to_string,
    byte_to_lsp_position, default_formatting_options, formatter_available, lsp_range_to_byte_range,
    menu_descriptors as format_menu_descriptors, range_formatter_available, resolve_format_outcome,
    selection_range_for, FormatApplyError, FormatMenuDescriptor, FormatOutcome,
    FORMAT_DOCUMENT_CTX_AUTHOR_ID, FORMAT_DOCUMENT_MENU_AUTHOR_ID, FORMAT_SELECTION_CTX_AUTHOR_ID,
    NO_FORMATTER_TOOLTIP,
};
pub use gutter::{
    breakpoint_color, diagnostic_tokens_for, DiagnosticSeverity, Gutter, GutterConfig,
    GutterGeometry, GutterMarker, GutterMarkerKind, GutterResponse,
};
pub use highlight::{
    language_id_for_extension, resolve_scope_color, HighlightScope, HighlightSpan, Highlighter,
    LanguageRegistry, SafeLanguage,
};
pub use jump_history::{
    JumpEntry, JumpHistory, COALESCE_LINE_TOLERANCE, MAX_ENTRIES as MAX_JUMP_ENTRIES,
};
pub use keymap::{mod_chord, mod_is_ctrl, CodeEditorAction, KeyBinding, KeyChord, Keymap};
pub use keymap_settings::{
    key_from_str, keymap_settings_path, KeymapOverride, KeymapSettings, KeymapSettingsError,
};
pub use language_mode::{
    available_languages, detect_language, DetectionSource, LanguageDetection, LanguageId,
};
pub use line_ops::{
    affected_lines, dedent_line, delete_line as line_ops_delete_line, duplicate_line, indent_line,
    insert_tab, line_comment_token, move_line_down, move_line_up, toggle_comment, LineEditContext,
};
pub use lsp_client::{
    published_diagnostics_from_lsp, HoverResult as LspHoverResult, LspClient, LspCompletionItem,
    LspDiagnostic, LspError, LspServerConfig, PublishedDiagnostics, REQUEST_TIMEOUT,
    SHUTDOWN_TIMEOUT,
};
pub use minimap::{Minimap, MinimapResponse, DEFAULT_MINIMAP_WIDTH};
pub use navigation::{next_diagnostic, prev_diagnostic, BufferPosition, DiagnosticNavigator};
pub use note_refs_panel::{
    render_note_refs_panel, row_author_id as note_ref_row_author_id, NoteRefsState,
    PANEL_AUTHOR_ID as NOTE_REFS_PANEL_AUTHOR_ID,
};
pub use outline::{OutlineItem, OutlineKind, OutlineProvider};
pub use panel::CODE_EDITOR_CTX_COPY_NOTE_REF_AUTHOR_ID;
pub use panel::{
    scope_to_color, CodeEditorPaneFactory, CodeEditorPanel, FindState, GotoLineState, PerfStats,
    CODE_EDITOR_BREAKPOINT_AUTHOR_PREFIX, CODE_EDITOR_COMMAND_AUTHOR_PREFIX,
    CODE_EDITOR_CURSOR_AUTHOR_PREFIX, CODE_EDITOR_DIAGNOSTIC_AUTHOR_PREFIX,
    CODE_EDITOR_DIAGNOSTIC_NOTE_REF_AUTHOR_PREFIX, CODE_EDITOR_FIND_BAR_AUTHOR_ID,
    CODE_EDITOR_FIND_NEXT_AUTHOR_ID, CODE_EDITOR_FIND_PREV_AUTHOR_ID,
    CODE_EDITOR_GOTO_LINE_AUTHOR_ID, CODE_EDITOR_GUTTER_AUTHOR_ID, CODE_EDITOR_MINIMAP_AUTHOR_ID,
    CODE_EDITOR_OUTLINE_AUTHOR_ID, CODE_EDITOR_PANEL_AUTHOR_ID, CODE_EDITOR_REPLACE_BAR_AUTHOR_ID,
    CODE_EDITOR_SCROLL_AREA_AUTHOR_ID, CODE_EDITOR_STICKY_HEADER_AUTHOR_PREFIX,
    CODE_EDITOR_STICKY_SCROLL_AUTHOR_ID, CODE_EDITOR_SYMBOL_PALETTE_AUTHOR_ID,
    CODE_EDITOR_SYMBOL_PALETTE_SEARCH_AUTHOR_ID, CODE_EDITOR_SYMBOL_ROW_AUTHOR_PREFIX,
    CODE_EDITOR_TEXT_AUTHOR_ID, MAX_ACCESSKIT_SYMBOL_ROWS, TWO_CHORD_TIMEOUT,
};
pub use panel::{CODE_EDITOR_WRAP_TOGGLE_AUTHOR_ID, EDITOR_WRAP_TOGGLE_NODE_ID};
pub use rename::{
    apply_preview, apply_text_edits_to_buffer, apply_text_edits_to_string, begin_rename,
    identifier_occurrences, identifier_range_at, is_identifier_kind,
    references_lack_precise_ranges, render_inline_input, render_no_lsp_banner, render_preview,
    write_file_atomic, FileEditPreview, LspRange, PreviewAction, PreviewHunk, RenameApplyReport,
    RenameError, RenameState, TextEdit as RenameTextEdit, WorkspaceEditPreview,
    CODE_EDITOR_CTX_RENAME_SYMBOL_AUTHOR_ID, CODE_EDITOR_RENAME_APPLY_AUTHOR_ID,
    CODE_EDITOR_RENAME_CANCEL_AUTHOR_ID, CODE_EDITOR_RENAME_INPUT_AUTHOR_ID,
    CODE_EDITOR_RENAME_NO_LSP_BANNER_AUTHOR_ID, NO_LSP_BANNER_TEXT,
};
pub use render_decorations::{
    bracket_pair_colors, bracket_pair_colors_in_segments, depth_color_index, find_matching_bracket,
    indent_guide_x, indent_level_of, BracketMatch, BRACKET_SCAN_CAP_BYTES,
};
pub use signature_help::{
    active_parameter_from_commas, render_signature_popup, signature_from_code_nav_symbol,
    signature_label_runs, ParamSpan, SignatureHelpState, SignatureInfo, SignatureSource,
    CODE_EDITOR_SIGNATURE_HELP_AUTHOR_ID, SIGNATURE_HELP_TRIGGER_CHARS,
};
pub use sticky_scroll::{StickyHeader, StickyScroll, StickyScrollConfig};
pub use symbol_palette::{
    flatten_outline, FileSymbol, SymbolPalette, SymbolPaletteAction, MAX_FILE_SYMBOLS,
};
pub use virtual_lines::{VirtualLineLayout, OVERSCAN_LINES};
pub use word_wrap::{layout_visual_rows, VisualRow, WrapConfig};

use std::sync::Arc;

/// Construct a diff editor surface for two documents and wrap it in a [`DiffEditorPaneFactory`] so it
/// mounts in the WP-011 docking split layout through the EXISTING `pane_registry` + `split_layout`
/// (no new shell layout system — MT-009 contract). Returns the factory ready to register against a
/// pane record; the caller (the shell) adds it to its factory set the same way it registers
/// [`CodeEditorPaneFactory`]. `extension` selects the grammar for both panes.
///
/// MT contract: `open_diff(left: TextBuffer, right: TextBuffer)`.
pub fn open_diff(left: TextBuffer, right: TextBuffer, extension: &str) -> DiffEditorPaneFactory {
    DiffEditorPaneFactory::new(DiffEditorPanel::diff(left, right, extension))
}

/// Construct a three-way merge editor surface (local/base/remote) wrapped in a
/// [`DiffEditorPaneFactory`] for the same EXISTING pane registry + split layout. The merge view opens
/// with the local/remote panes plus per-conflict accept controls (MT step 5).
///
/// MT contract: `open_merge(base, local, remote: TextBuffer)`.
pub fn open_merge(
    base: TextBuffer,
    local: TextBuffer,
    remote: TextBuffer,
    extension: &str,
) -> DiffEditorPaneFactory {
    DiffEditorPaneFactory::new(DiffEditorPanel::merge(base, local, remote, extension))
}

/// A shared handle to a [`DiffEditorPanel`] for callers (and tests) that need to drive the panel
/// (accept a merge choice, toggle mode, scroll) after [`open_diff`] / [`open_merge`] mounts it. The
/// factory keeps an `Arc` to the same panel it renders, so this clone observes the live state.
pub fn diff_panel_handle(factory: &DiffEditorPaneFactory) -> Arc<DiffEditorPanel> {
    factory.panel()
}

/// MT-031 (E5 melt-together): the code editor's thin adapter into the shared
/// [`crate::interop::InteractionBus`]. The code editor routes its Copy/Cut/Paste/SelectAll/Find
/// through the ONE shared command + clipboard surface instead of owning ad-hoc per-pane clipboard
/// state — the contract's "no per-pane ad-hoc clipboard" rule (AC-7). The functions here are the
/// concrete `bus.register_command` + `bus.clipboard_write` call sites for the code surface.
pub mod interop_adapter {
    use crate::code_editor::panel::CodeEditorPanel;
    use crate::interop::adapters::{
        copy_selection_to_clipboard, register_standard_commands, text_range_selection,
    };
    use crate::interop::interaction_bus::{
        default_keybind_for, ClipboardCommand, EditorSurfaceKind, InteractionBus, SharedSelection,
        CMD_COPY, CMD_CUT, CMD_PASTE,
    };
    use crate::pane_registry::PaneId;
    use crate::rich_editor::properties::metadata_client::ClipboardSink;

    /// Register the code surface's melt-together command set into the shared bus (AC-4). Called once
    /// when the code pane mounts. The Copy/Cut/Paste edit commands stay addressable + keybind-matchable;
    /// the pane wires their buffer-specific behavior through the keybind path + [`copy_to_bus`].
    pub fn register(bus: &mut InteractionBus) {
        register_standard_commands(bus, EditorSurfaceKind::Code);
    }

    /// Materialize the panel's PRIMARY selection as a [`SharedSelection::TextRange`] (the code pane
    /// publishes this to the bus when its selection changes). Returns [`SharedSelection::None`] for a
    /// bare caret (no selected text). The selected text is sliced from the buffer BY BYTE RANGE
    /// (O(selection-length) via [`CodeEditorPanel::selected_primary_text`]) — it NEVER `.to_string()`s the
    /// whole document, so publishing on each selection change in a multi-MB file stays cheap (the
    /// perf-lens cap / RISK-003). The range is clamped defensively (a stale range never panics — RISK-4).
    pub fn selection_for(panel: &CodeEditorPanel, pane_id: PaneId) -> SharedSelection {
        match panel.selected_primary_text() {
            Some((start, end, text)) => {
                text_range_selection(pane_id, EditorSurfaceKind::Code, start, end, text)
            }
            None => SharedSelection::None,
        }
    }

    /// Publish the code pane's current selection to the shared bus + run the keybind dispatch — the LIVE
    /// per-frame wiring [`CodeEditorPaneFactory::render`] calls so a MOUNTED code pane is a real bus
    /// consumer (not test-only dead code). On the first call it registers the code surface's command set
    /// (idempotent — last-registration-wins by id). `has_focus` gates focus ownership so a background pane
    /// never clobbers the focused pane's selection (impl note 6/7). All bus access is via `with_try_lock`
    /// so it never blocks the egui frame thread (RISK-1 / MC-1).
    pub fn drive_bus_in_render(
        bus: &std::sync::Arc<std::sync::Mutex<InteractionBus>>,
        panel: &CodeEditorPanel,
        pane_id: PaneId,
        has_focus: bool,
        already_registered: &mut bool,
    ) {
        let registered = *already_registered;
        InteractionBus::with_try_lock(bus, |b| {
            if !registered {
                register(b);
            }
            if has_focus {
                b.set_focus_owner(pane_id.clone());
                let selection = selection_for(panel, pane_id.clone());
                b.set_selection(selection);
            }
        });
        *already_registered = true;
    }

    /// Copy the code pane's current selection to the shared clipboard through the bus (Ctrl+C path).
    /// Returns `true` when text was copied. The OS write goes through the mockable [`ClipboardSink`]
    /// (headless-safe — MT-017 precedent), and the bus caches the variant for a cross-pane Paste.
    pub fn copy_to_bus(
        bus: &mut InteractionBus,
        panel: &CodeEditorPanel,
        pane_id: PaneId,
        sink: &dyn ClipboardSink,
    ) -> bool {
        let selection = selection_for(panel, pane_id);
        copy_selection_to_clipboard(bus, &selection, sink)
    }

    /// MT-046: write a staged `[[code:…]]` note reference to the SHARED clipboard through the bus —
    /// the 'Copy as note reference' command's REAL clipboard write. Drains the panel's staged ref
    /// ([`CodeEditorPanel::take_pending_copy_note_reference`]) and routes it through the SAME
    /// `bus.clipboard_write` path Ctrl+C uses (in-memory richest-variant cache + the mockable
    /// [`ClipboardSink`] OS write — headless-safe, MT-017 precedent), so a cross-pane note Paste
    /// recovers the ref. Returns the written ref, or `None` when nothing was staged.
    pub fn copy_note_reference_to_bus(
        bus: &mut InteractionBus,
        panel: &CodeEditorPanel,
        sink: &dyn ClipboardSink,
    ) -> Option<String> {
        let reference = panel.take_pending_copy_note_reference()?;
        bus.clipboard_write(
            crate::interop::interaction_bus::ClipboardPayload::PlainText(reference.clone()),
            sink,
        );
        Some(reference)
    }

    /// Paste the shared clipboard's text into the code pane at its cursors (Ctrl+V path). Reads the
    /// richest cross-pane variant from the bus (so a `loom://` ref pastes its URI text). Returns the
    /// number of insertions applied.
    pub fn paste_from_bus(bus: &InteractionBus, panel: &CodeEditorPanel) -> usize {
        match bus.clipboard_read_text() {
            Some(text) if !text.is_empty() => panel.insert_text(&text),
            _ => 0,
        }
    }

    /// Consume the live code pane's Ctrl/Cmd+C/X/V shortcuts and route them through the shared bus.
    /// This is the keyboard counterpart to the host menu/palette dispatch: Copy/Cut write the pane's real
    /// selection to the bus + egui clipboard sink, and Paste inserts the bus payload into this panel.
    pub fn drive_clipboard_shortcuts_in_render(
        ui: &egui::Ui,
        bus: &std::sync::Arc<std::sync::Mutex<InteractionBus>>,
        panel: &std::sync::Arc<CodeEditorPanel>,
        pane_id: PaneId,
        has_focus: bool,
    ) -> bool {
        // MT-031: an explicitly PUBLISHED bus focus owner outranks this pane's egui focus.
        //
        // `has_focus` is egui-local and can be stale: an AccessKit-driven click into another editor
        // moves the shared focus owner without necessarily clearing egui focus here, so a code pane
        // holding a leftover selection would keep consuming Ctrl+V and paste into a buffer the caret
        // left. That is silent corruption of a file the operator is not editing, so the check runs
        // BEFORE the `has_focus` gate rather than beside it.
        //
        // Only an owner naming a DIFFERENT pane suppresses consumption. With no owner published, the
        // egui-focus behaviour below is unchanged.
        let owner_is_another_pane =
            InteractionBus::with_try_lock(bus, |b| b.focus_owner().cloned())
                .flatten()
                .is_some_and(|owner| owner != pane_id);
        if owner_is_another_pane {
            return false;
        }
        if !has_focus {
            return false;
        }

        let consume = |command_id: &str| {
            default_keybind_for(command_id)
                .is_some_and(|shortcut| ui.input_mut(|i| i.consume_shortcut(&shortcut)))
        };
        let sink =
            crate::rich_editor::properties::metadata_client::EguiClipboard::new(ui.ctx().clone());

        if let Some(command) =
            InteractionBus::with_try_lock(bus, |b| b.take_clipboard_command_for(&pane_id)).flatten()
        {
            match command {
                ClipboardCommand::Copy => {
                    return InteractionBus::with_try_lock(bus, |b| {
                        register(b);
                        copy_to_bus(b, panel, pane_id.clone(), &sink)
                    })
                    .unwrap_or(false);
                }
                ClipboardCommand::Cut => {
                    let copied = InteractionBus::with_try_lock(bus, |b| {
                        register(b);
                        copy_to_bus(b, panel, pane_id.clone(), &sink)
                    })
                    .unwrap_or(false);
                    if !copied {
                        return false;
                    }
                    let before = panel.buffer();
                    let deleted = panel.delete_text();
                    if deleted > 0 {
                        let after = panel.buffer();
                        InteractionBus::with_try_lock(bus, |b| {
                            push_code_edit_undo(
                                b,
                                pane_id.clone(),
                                panel,
                                before,
                                after,
                                "code: cut",
                            );
                        });
                    }
                    return true;
                }
                ClipboardCommand::Paste => {
                    let before = panel.buffer();
                    let applied = InteractionBus::with_try_lock(bus, |b| {
                        register(b);
                        paste_from_bus(b, panel)
                    })
                    .unwrap_or(0);
                    if applied == 0 {
                        return false;
                    }
                    let after = panel.buffer();
                    InteractionBus::with_try_lock(bus, |b| {
                        push_code_edit_undo(
                            b,
                            pane_id.clone(),
                            panel,
                            before,
                            after,
                            "code: paste",
                        );
                    });
                    return true;
                }
            }
        }

        // The keys an operator presses never arrive as Key events: egui-winit turns Ctrl+C/X/V into
        // Copy/Cut/Paste events. The Key forms below stay for model-driven input.
        let system = ui.input_mut(crate::interop::adapters::take_clipboard_event);
        let asked = |command: ClipboardCommand, command_id: &str| {
            system.as_ref().is_some_and(|(asked, _)| *asked == command) || consume(command_id)
        };

        if asked(ClipboardCommand::Copy, CMD_COPY) {
            return InteractionBus::with_try_lock(bus, |b| {
                register(b);
                copy_to_bus(b, panel, pane_id.clone(), &sink)
            })
            .unwrap_or(false);
        }

        if asked(ClipboardCommand::Cut, CMD_CUT) {
            let copied = InteractionBus::with_try_lock(bus, |b| {
                register(b);
                copy_to_bus(b, panel, pane_id.clone(), &sink)
            })
            .unwrap_or(false);
            if !copied {
                return false;
            }
            let before = panel.buffer();
            let deleted = panel.delete_text();
            if deleted > 0 {
                let after = panel.buffer();
                InteractionBus::with_try_lock(bus, |b| {
                    push_code_edit_undo(b, pane_id, panel, before, after, "code: cut");
                });
            }
            return true;
        }

        if asked(ClipboardCommand::Paste, CMD_PASTE) {
            let before = panel.buffer();
            InteractionBus::with_try_lock(bus, register);
            let system_text = system.as_ref().and_then(|(_, text)| text.as_deref());
            let applied = InteractionBus::text_to_paste(bus, system_text)
                .map_or(0, |text| panel.insert_text(&text));
            if applied == 0 {
                return false;
            }
            let after = panel.buffer();
            InteractionBus::with_try_lock(bus, |b| {
                push_code_edit_undo(b, pane_id, panel, before, after, "code: paste");
            });
            return true;
        }

        false
    }

    use crate::undo_stack::{UndoAction, UndoResult};
    use std::sync::{Arc, Weak};

    fn code_edit_undo_action(
        panel: &Arc<CodeEditorPanel>,
        before: crate::code_editor::TextBuffer,
        after: crate::code_editor::TextBuffer,
        description: impl Into<String>,
    ) -> UndoAction {
        let weak: Weak<CodeEditorPanel> = Arc::downgrade(panel);
        let undo_weak = weak.clone();
        let before_snapshot = before.clone();
        let after_snapshot = after.clone();
        let undo_fn: crate::undo_stack::UndoFn = Arc::new(move || match undo_weak.upgrade() {
            Some(p) => {
                p.set_buffer_snapshot(before_snapshot.clone());
                p.reset_text_edit_undo_batch();
                UndoResult::ok()
            }
            None => UndoResult::pane_dropped(),
        });
        let redo_fn: crate::undo_stack::UndoFn = Arc::new(move || match weak.upgrade() {
            Some(p) => {
                p.set_buffer_snapshot(after_snapshot.clone());
                p.reset_text_edit_undo_batch();
                UndoResult::ok()
            }
            None => UndoResult::pane_dropped(),
        });
        UndoAction::sync(description, undo_fn, redo_fn)
    }

    /// MT-035 (E5 unified undo): record a LOCAL code-edit undo action on the shared scope for `pane_id`
    /// (POLICY-1). `before` is the rope snapshot taken BEFORE the edit (ropey clones are O(1) — impl note
    /// 1/2, safe to clone per edit), `after` is the snapshot AFTER. The undo_fn restores `before`; the
    /// redo_fn re-applies `after`. Both capture a `Weak<CodeEditorPanel>` back-ref (RISK-3 / MC-3): they
    /// upgrade only during invocation and report [`UndoResult::pane_dropped`] (a benign no-op) if the
    /// code pane was closed, so a stale undo never panics and never forms a retain cycle with the
    /// panel the host holds. The MT-001 `TextBuffer` deliberately has NO per-editor undo stack (it routes
    /// Ctrl+Z to the bus), so THIS is the integration point that makes Ctrl+Z real for the code pane —
    /// no second parallel undo stack is added (the wrap-not-fork discipline).
    pub fn push_code_edit_undo(
        bus: &mut InteractionBus,
        pane_id: PaneId,
        panel: &Arc<CodeEditorPanel>,
        before: crate::code_editor::TextBuffer,
        after: crate::code_editor::TextBuffer,
        description: impl Into<String>,
    ) {
        // A prior frame may still own staged typing or Replace entries after bus contention.
        // Publish those first under this same lock, including both Cut/Paste dispatch paths.
        panel.drain_text_edit_undo_to_bus(bus, pane_id.clone());
        let document = panel.undo_key();
        bus.show_undo_document(&pane_id, Some(document.clone()));
        bus.push_undo_local(
            document,
            code_edit_undo_action(panel, before, after, description),
        );
        // WP-KERNEL-012 MT-035 FIX A (undo-history corruption): a NON-typing code-edit undo entry (format /
        // line-op / cut / paste ALL route through this function) just became the pane's local undo tail.
        // Clear the typing coalescer's timing so the next live keystroke does NOT `replace_tail` over this
        // entry — without this, a `type -> format -> type` sequence inside the 500ms window silently drops
        // the format entry from history (the coalesced 2nd type replaces it). Timing-only reset: a typing
        // entry still staged this frame is preserved (see `reset_text_edit_undo_batch_timing`).
        panel.reset_text_edit_undo_batch_timing();
    }

    /// MT-035 live typing coalescing: push a fresh code-edit undo action, or replace the focused pane's
    /// local tail when this edit continues the same 500ms text-edit burst. If no tail exists (for example,
    /// the first burst edit and a continuation were staged before the first drain), it falls back to a
    /// fresh push so the undo entry is never dropped.
    pub fn push_or_coalesce_code_edit_undo(
        bus: &mut InteractionBus,
        pane_id: PaneId,
        panel: &Arc<CodeEditorPanel>,
        before: crate::code_editor::TextBuffer,
        after: crate::code_editor::TextBuffer,
        description: impl Into<String>,
        replace_tail: bool,
    ) {
        let action = code_edit_undo_action(panel, before, after, description);
        let document = panel.undo_key();
        bus.show_undo_document(&pane_id, Some(document.clone()));
        if replace_tail && bus.replace_undo_local_tail(&document, action.clone()) {
            return;
        }
        bus.push_undo_local(document, action);
    }
}
