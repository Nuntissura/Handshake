//! The colours of the syntax scopes. The highlighting itself is in `handshake_code_editor_highlight`.

pub use handshake_code_editor_highlight::{
    language_id_for_extension, HighlightScope, HighlightSpan, Highlighter, LanguageRegistry, SafeLanguage,
};

use crate::theme::{SyntaxPaletteEntry, MUTED_PALETTE, STANDARD_PALETTE};

/// Index a built-in [`SyntaxPaletteEntry`] color by this scope (MT-072). The mapping is total —
/// every variant resolves to a concrete field, so there is NO missing scope and NO panic on lookup
/// (AC-004).
fn builtin_color(scope: HighlightScope, entry: &SyntaxPaletteEntry) -> egui::Color32 {
    match scope {
        HighlightScope::Keyword => entry.keyword,
        HighlightScope::String => entry.string,
        HighlightScope::Comment => entry.comment,
        HighlightScope::Number => entry.number,
        HighlightScope::Function => entry.function,
        HighlightScope::Type => entry.type_name,
        HighlightScope::Operator => entry.operator,
        HighlightScope::Other => entry.other,
    }
}

/// Resolve the color the code editor should paint for `scope` given the active [`SyntaxPalette`]
/// (WP-KERNEL-012 MT-072). This is the LIVE palette path: the code editor calls it every frame, so a
/// Custom swatch edit takes effect in the SAME frame with no restart (AC-003).
///
/// Resolution:
/// - `Muted`    -> the [`MUTED_PALETTE`] built-in color for the scope;
/// - `Standard` -> the [`STANDARD_PALETTE`] built-in color for the scope;
/// - `Custom`   -> the user's per-scope sRGBA override if present (converted via
///   `Color32::from_rgba_unmultiplied` — the CONTROL-4-sanctioned RGBA form), ELSE the
///   [`STANDARD_PALETTE`] color for that scope (so an un-overridden scope is never missing — AC-004).
///
/// Every mode resolves EVERY scope to a concrete color: there is no gap and no panic on any
/// `HighlightScope` lookup (AC-004 — a test iterates all variants for all three modes).
///
/// LIVE RENDER NOTE (wave-6 hardening): the mounted code-panel body and minimap now install the active
/// [`SyntaxPalette`] from the shell and call this resolver for Custom-mode scope colors. A Custom swatch
/// edit therefore repaints the running code body and minimap rows instead of proving only this seam.
///
/// (Contrast: editor PREFS — tab size / insert-spaces / render-whitespace / word-wrap — and the CODE
/// keybinding overrides ARE wired into the live editor in `app.rs` via the panel's existing public
/// `set_indent_settings` / `set_render_whitespace` / `set_wrap_*` / `reload_keymap_from_settings`
/// setters, so those are live-proven. Rich keybinding overrides still have no live rich keymap seam.)
pub fn resolve_scope_color(
    scope: HighlightScope,
    palette: &crate::workspace_settings::SyntaxPalette,
) -> egui::Color32 {
    use crate::workspace_settings::SyntaxPaletteMode;
    match palette.mode {
        SyntaxPaletteMode::Muted => builtin_color(scope, &MUTED_PALETTE),
        SyntaxPaletteMode::Standard => builtin_color(scope, &STANDARD_PALETTE),
        SyntaxPaletteMode::Custom => match palette.custom_for(scope.scope_key()) {
            // A Custom override: sRGBA [u8;4] -> Color32 (the sanctioned RGBA construction form).
            Some([r, g, b, a]) => egui::Color32::from_rgba_unmultiplied(r, g, b, a),
            // No override for this scope -> fall back to Standard (no missing scope — AC-004).
            None => builtin_color(scope, &STANDARD_PALETTE),
        },
    }
}
