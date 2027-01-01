//! Whether the attached language server can format, and the menu entries for it. The edits themselves are
//! handled in `handshake_code_editor_panels_model::formatting`.

pub use handshake_code_editor_panels_model::formatting::*;

use super::lsp_client::LspError;

/// The stable AccessKit author_ids for the EDIT-menu / context-menu format entries, exactly as the
/// MT-050 contract names them so a swarm agent drives formatting without keystrokes (HBR-SWARM). These
/// are referenced by the menu builders (`top_menu_bar.rs` EDIT menu, the editor body context menu) and by
/// the menu-descriptor helper [`menu_descriptors`].
pub const FORMAT_DOCUMENT_MENU_AUTHOR_ID: &str = "menu.edit.format-document";
pub const FORMAT_DOCUMENT_CTX_AUTHOR_ID: &str = "code_editor_ctx_format_document";
pub const FORMAT_SELECTION_CTX_AUTHOR_ID: &str = "code_editor_ctx_format_selection";

/// Whether a formatter is available for `language_id` over `lsp`: an LSP server must be attached for the
/// buffer's language AND the server must have advertised `documentFormattingProvider` in its `initialize`
/// capabilities (RISK-004 / MC-003). When this is false the EDIT-menu / context-menu "Format Document"
/// item renders disabled and the Alt+Shift+F keymap is a no-op (AC-003). `language_id` is currently used
/// only to gate "an LSP is attached for THIS buffer's language"; a server is launched per-language by the
/// panel, so a configured+running client is, by construction, the server for the open buffer's language —
/// the explicit `language_id` argument keeps the capability surface honest for a future multi-language
/// client and matches the MT contract signature.
pub fn formatter_available(lsp: &super::lsp_client::LspClient, language_id: &str) -> bool {
    // A non-empty language id is required (an unknown/empty language has no server); the panel always
    // passes the buffer's resolved language id. An attached server with the capability gates the action.
    !language_id.trim().is_empty() && lsp.is_running() && lsp.supports_document_formatting()
}

/// Whether RANGE formatting (Format Selection) is available: same as [`formatter_available`] but gated on
/// `documentRangeFormattingProvider` (a server may support whole-document formatting but not range
/// formatting). Format Selection falls back to whole-document formatting only if the contract said so —
/// it does NOT here (the MT is explicit: empty selection sends the current line's range, and a server
/// without range formatting disables the Format Selection entry).
pub fn range_formatter_available(lsp: &super::lsp_client::LspClient, language_id: &str) -> bool {
    !language_id.trim().is_empty() && lsp.is_running() && lsp.supports_document_range_formatting()
}

/// A descriptor for a menu / context-menu format entry the existing menu builders consume (RISK-007 —
/// expose a helper rather than forking a menu file outside this MT's allowed paths). Carries the stable
/// author_id, the human label, whether the entry is currently ENABLED (from [`formatter_available`] /
/// [`range_formatter_available`]), and the disabled-state tooltip. The builder renders an enabled item
/// (dispatching the format action) or a disabled item (greyed, with the tooltip + AccessKit-disabled
/// node) from this descriptor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormatMenuDescriptor {
    pub author_id: &'static str,
    pub label: &'static str,
    pub enabled: bool,
    /// The tooltip shown when the entry is disabled (the no-formatter reason).
    pub disabled_tooltip: &'static str,
}

/// Build the menu descriptors for the EDIT menu + editor body context menu from the current formatter
/// capability (RISK-007: the existing menu builders consume these rather than this MT editing a menu file
/// outside its allowed paths). Returns three descriptors: the EDIT-menu "Format Document", the
/// context-menu "Format Document", and the context-menu "Format Selection". Each reflects the live
/// enabled/disabled state so the menu greys the entry + sets its AccessKit node disabled when no formatter
/// is available (AC-003 / MC-003).
pub fn menu_descriptors(
    lsp: &super::lsp_client::LspClient,
    language_id: &str,
) -> [FormatMenuDescriptor; 3] {
    let doc_enabled = formatter_available(lsp, language_id);
    let sel_enabled = range_formatter_available(lsp, language_id);
    [
        FormatMenuDescriptor {
            author_id: FORMAT_DOCUMENT_MENU_AUTHOR_ID,
            label: "Format Document",
            enabled: doc_enabled,
            disabled_tooltip: NO_FORMATTER_TOOLTIP,
        },
        FormatMenuDescriptor {
            author_id: FORMAT_DOCUMENT_CTX_AUTHOR_ID,
            label: "Format Document",
            enabled: doc_enabled,
            disabled_tooltip: NO_FORMATTER_TOOLTIP,
        },
        FormatMenuDescriptor {
            author_id: FORMAT_SELECTION_CTX_AUTHOR_ID,
            label: "Format Selection",
            enabled: sel_enabled,
            disabled_tooltip: NO_FORMATTER_TOOLTIP,
        },
    ]
}

/// Map an [`LspError`] to the short reason carried by [`FormatOutcome::LspError`] (surfaced as a
/// non-blocking toast — AC-006). Kept here so the panel and tests share one phrasing.
pub fn lsp_error_reason(err: &LspError) -> String {
    format!("Formatting failed: {err}")
}
