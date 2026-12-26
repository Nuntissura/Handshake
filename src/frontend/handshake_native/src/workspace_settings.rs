//! Workspace settings state + persistence for the native Handshake shell (WP-KERNEL-011 MT-018).
//!
//! ## What this module owns
//!
//! The Rust port of `app/src/lib/workspaceSettings.ts` (+ the genuinely-wired descriptors from
//! `app/src/lib/globalSettings.ts`): the [`WorkspaceSettingsState`] schema, the
//! [`APP_KEYBINDING_ACTIONS`] catalog, the chord-normalization / conflict-detection helpers, the
//! settings-search term matcher, and the `not yet wired` descriptors the settings dialog renders.
//!
//! ## Persistence (CX-503S / Data Posture — SurrealDB-authoritative, NO local-file authority)
//!
//! Settings persist THROUGH the running `handshake_core` backend's SurrealDB-authoritative REST
//! surface `GET`/`PUT /workspaces/:workspace_id/settings` (verified live in
//! `src/backend/handshake_core/src/api/workspaces.rs`). The durable authority behind that surface is
//! the embedded SurrealDB store `handshake_core` opens in-process at startup (RocksDB engine,
//! namespace `handshake` / database `primary`); there is no external database server and no
//! connection string. The HTTP transport is abstracted behind the
//! synchronous [`SettingsTransport`] seam so the load/save logic stays directly unit-testable with a
//! stub; the production [`SettingsClient`] bridges async reqwest onto the app's tokio runtime handle
//! (the MT-009 `WorkbenchLayoutClient` pattern). There is NO local JSON file, NO SQLite, and NO
//! alternate on-disk authority.
//!
//! ## Theme mapping
//!
//! [`WorkspaceTheme`] (`Light`/`Dark`) is the persisted, workspace-scoped theme. The in-memory shell
//! base theme [`crate::theme::HsTheme`] maps 1:1 to it via [`WorkspaceTheme::to_hs_theme`] /
//! [`WorkspaceTheme::from_hs_theme`], so the existing MT-003 theme flag is now BACKED by persisted
//! settings (the contract's "back the existing in-memory theme/view_mode flags with persisted
//! settings where they map").

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;

use crate::theme::HsTheme;

/// Schema id stamped into every persisted settings blob, mirroring the React
/// `WORKSPACE_SETTINGS_SCHEMA_ID`. A blob whose `schema_id` differs is treated as foreign and the
/// fallback ([`default_workspace_settings_state`]) is used on load (red-team R6 / MC6).
pub const WORKSPACE_SETTINGS_SCHEMA_ID: &str = "hsk.workspace_settings_state@1";

/// Per-request timeout for the settings endpoint. A save/load must surface a slow/absent backend as a
/// transient error, never hang the worker thread. Matches the layout transport's 5s bound.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// The workspace-scoped shell theme. Port of the React `WorkspaceTheme` (`"light" | "dark"`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceTheme {
    /// Light shell theme.
    Light,
    /// Dark shell theme (the desktop production default).
    Dark,
}

impl WorkspaceTheme {
    /// The persisted string form (React parity: `"light"` / `"dark"`).
    pub fn as_str(self) -> &'static str {
        match self {
            WorkspaceTheme::Light => "light",
            WorkspaceTheme::Dark => "dark",
        }
    }

    /// Parse the persisted string form; `None` for any other value (so the caller can fall back).
    pub fn from_str_opt(value: &str) -> Option<Self> {
        match value {
            "light" => Some(WorkspaceTheme::Light),
            "dark" => Some(WorkspaceTheme::Dark),
            _ => None,
        }
    }

    /// Map to the in-memory shell base theme ([`HsTheme`]). The two enums are 1:1; this is the bridge
    /// that lets the persisted theme drive the MT-003 `current_theme` flag.
    pub fn to_hs_theme(self) -> HsTheme {
        match self {
            WorkspaceTheme::Light => HsTheme::Light,
            WorkspaceTheme::Dark => HsTheme::Dark,
        }
    }

    /// Map from the in-memory shell base theme ([`HsTheme`]) to the persisted theme.
    pub fn from_hs_theme(theme: HsTheme) -> Self {
        match theme {
            HsTheme::Light => WorkspaceTheme::Light,
            HsTheme::Dark => WorkspaceTheme::Dark,
        }
    }
}

/// The persisted content-presentation mode. Mirrors the React `ViewMode` (`"NSFW" | "SFW"`). Kept as
/// a distinct persisted enum (rather than reusing `crate::app::ViewMode`) so this module has no
/// dependency cycle back into `app`; the dialog maps between the two at the seam.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsViewMode {
    /// Adult content surfaces shown (the production default).
    Nsfw,
    /// Adult content surfaces hidden.
    Sfw,
}

impl SettingsViewMode {
    /// The persisted string form (React parity: `"NSFW"` / `"SFW"`).
    pub fn as_str(self) -> &'static str {
        match self {
            SettingsViewMode::Nsfw => "NSFW",
            SettingsViewMode::Sfw => "SFW",
        }
    }

    /// Parse the persisted string form; `None` for any other value (so the caller can fall back).
    pub fn from_str_opt(value: &str) -> Option<Self> {
        match value {
            "NSFW" => Some(SettingsViewMode::Nsfw),
            "SFW" => Some(SettingsViewMode::Sfw),
            _ => None,
        }
    }
}

/// A keybinding action descriptor. Port of the React `AppKeybindingDescriptor`.
#[derive(Debug, Clone, Copy)]
pub struct AppKeybindingAction {
    /// Stable id (`app.quick_switcher.open` / `app.command_palette.open`).
    pub id: &'static str,
    /// Display label shown in the keybindings section.
    pub label: &'static str,
    /// One-line description shown under the label.
    pub description: &'static str,
    /// The default chord, in canonical form.
    pub default_chord: &'static str,
    /// Search keywords for the settings search filter.
    pub keywords: &'static [&'static str],
}

/// The app-level keybinding actions, in the React `APP_KEYBINDING_ACTIONS` order. Currently two:
/// the quick switcher (`Mod-p`) and the command palette (`Mod-Shift-p`).
pub const APP_KEYBINDING_ACTIONS: &[AppKeybindingAction] = &[
    AppKeybindingAction {
        id: "app.quick_switcher.open",
        label: "Quick Switcher",
        description: "Open the workspace-wide quick switcher.",
        default_chord: "Mod-p",
        keywords: &["quick", "switcher", "open", "workspace", "search"],
    },
    AppKeybindingAction {
        id: "app.command_palette.open",
        label: "Command Palette",
        description: "Open app-level commands.",
        default_chord: "Mod-Shift-p",
        keywords: &["command", "palette", "commands", "open"],
    },
];

/// One keybinding chord assignment (action id -> chord). The settings state stores one per action in
/// `APP_KEYBINDING_ACTIONS` order. A `Vec` (not a map) keeps deterministic order for serialization +
/// rendering; lookups are by the small fixed action set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Keybinding {
    /// The action id this binding is for (one of `APP_KEYBINDING_ACTIONS[*].id`).
    pub action_id: String,
    /// The currently-assigned chord (canonical form once normalized).
    pub chord: String,
}

// ===========================================================================
// WP-KERNEL-012 MT-072 — editor-specific settings (EditorPrefs + SyntaxPalette
// + editor keybinding overrides). These are NEW NESTED FIELDS appended into the
// SAME WorkspaceSettingsState the WP-011 dialog already serializes through the
// existing SurrealDB-backed GET/PUT /workspaces/:id/settings surface. No new
// persistence system, no SQLite, no new endpoint (AC-009).
//
// PERSISTENCE-AUTHORITY NOTE (the load-bearing extensibility question — RISK-001):
// the backend carries `settings_state` as an opaque JSON `Value` end to end
// (`SaveWorkspaceSettingsRequest` in src/backend/handshake_core/src/api/workspaces.rs ->
// `WorkspaceSettingsStateInput` in src/backend/handshake_core/src/storage/mod.rs) and NEVER
// rejects EXTRA top-level keys. So `editor_prefs` and `syntax_palette`,
// emitted as NEW TOP-LEVEL keys, ride that opaque settings_state JSON through PUT
// and reach the embedded SurrealDB authority verbatim (verified read-only against the
// backend API + storage contract). The `keybindings` map, however, is a SHARED WP-011 surface whose
// key set is contractually exactly ["app.quick_switcher.open", "app.command_palette.open"], and an
// earlier storage layer hard-rejected any other key in it. Editor keybinding OVERRIDES are therefore
// kept in a SEPARATE top-level `editor_keybindings` list, NOT written into the shared `keybindings`
// map, so the wire shape stays safe if the SurrealDB storage layer re-asserts that deny-unknown
// constraint (RISK-001). See the MT handoff typed blocker for the
// editor-keybindings-into-shared-map path.
// ===========================================================================

/// The editor word-wrap mode. Port of the VS Code `editor.wordWrap` setting
/// (`off` | `on` | `wordWrapColumn`). `BoundedColumn(n)` wraps at a fixed column `n`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WordWrapMode {
    /// No wrapping (long lines scroll horizontally). Default.
    Off,
    /// Wrap at the viewport edge.
    On,
    /// Wrap at a fixed column.
    BoundedColumn(u16),
}

impl WordWrapMode {
    /// The default editor wrap mode (Off — VS Code parity).
    pub const fn default_mode() -> Self {
        WordWrapMode::Off
    }

    /// Serialize to the persisted JSON value. `Off`/`On` are strings; `BoundedColumn` is
    /// `{"boundedColumn": n}` so the column round-trips.
    pub fn to_json(self) -> Value {
        match self {
            WordWrapMode::Off => Value::String("off".to_owned()),
            WordWrapMode::On => Value::String("on".to_owned()),
            WordWrapMode::BoundedColumn(n) => {
                serde_json::json!({ "boundedColumn": n })
            }
        }
    }

    /// Parse from the persisted JSON value; `None` for an unrecognized shape so the caller falls back.
    pub fn from_json(value: &Value) -> Option<Self> {
        match value {
            Value::String(s) => match s.as_str() {
                "off" => Some(WordWrapMode::Off),
                "on" => Some(WordWrapMode::On),
                _ => None,
            },
            Value::Object(map) => map
                .get("boundedColumn")
                .and_then(Value::as_u64)
                .map(|n| WordWrapMode::BoundedColumn(n.min(u16::MAX as u64) as u16)),
            _ => None,
        }
    }
}

/// Whether the code editor draws whitespace glyphs. Port of VS Code `editor.renderWhitespace`
/// (`none` | `boundary` | `all`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenderWhitespaceMode {
    /// Never draw whitespace glyphs. Default.
    None,
    /// Draw whitespace at word boundaries (between words, not inside indentation runs).
    Boundary,
    /// Draw every whitespace glyph.
    All,
}

impl RenderWhitespaceMode {
    /// The default render-whitespace mode (None).
    pub const fn default_mode() -> Self {
        RenderWhitespaceMode::None
    }

    /// The persisted string form.
    pub fn as_str(self) -> &'static str {
        match self {
            RenderWhitespaceMode::None => "none",
            RenderWhitespaceMode::Boundary => "boundary",
            RenderWhitespaceMode::All => "all",
        }
    }

    /// Parse the persisted string form; `None` for an unrecognized value.
    pub fn from_str_opt(value: &str) -> Option<Self> {
        match value {
            "none" => Some(RenderWhitespaceMode::None),
            "boundary" => Some(RenderWhitespaceMode::Boundary),
            "all" => Some(RenderWhitespaceMode::All),
            _ => None,
        }
    }

    /// Whether this mode draws ANY whitespace glyphs (the boolean the code editor's existing
    /// `set_render_whitespace` slot consumes — Boundary and All both enable drawing).
    pub fn draws_whitespace(self) -> bool {
        !matches!(self, RenderWhitespaceMode::None)
    }
}

/// User-configurable editor text preferences, distinct from the UI/chrome appearance the
/// Appearance section manages. Editor text surfaces read these; the app chrome does NOT.
///
/// `editor_font_size` is DELIBERATELY a separate field from the WP-011 chrome/UI font size
/// (RISK-002 / AC-002): mutating the editor font size MUST NOT resize the app chrome and vice
/// versa. (The WP-011 shell has no persisted chrome-font field today — chrome uses egui's default
/// text styles — so "separate field" is satisfied structurally: `editor_font_size` lives ONLY
/// under `editor_prefs` and feeds ONLY the editor text surfaces.)
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EditorPrefs {
    /// Point size used ONLY by editor text surfaces. Clamped to 6.0..=48.0 by the UI.
    pub editor_font_size: f32,
    /// Columns per tab (indent unit). Clamped to 1..=16 by the UI. Default 4.
    pub tab_size: u8,
    /// Tabs-vs-spaces: `true` inserts `tab_size` spaces, `false` keeps hard tabs. Default `true`.
    pub insert_spaces: bool,
    /// The default editor word-wrap mode. Default `Off`.
    pub word_wrap: WordWrapMode,
    /// Whether the code editor draws whitespace glyphs. Default `None`.
    pub render_whitespace: RenderWhitespaceMode,
    /// WP-KERNEL-012 MT-035: show the code editor minimap. Default `true` (the minimap was always on).
    pub minimap_enabled: bool,
    /// WP-KERNEL-012 MT-035: show the code editor sticky-scroll pinned-header band. Default `true`.
    pub sticky_scroll: bool,
    /// WP-KERNEL-012 MT-035: show the code editor gutter line numbers. Default `true`.
    pub line_numbers: bool,
    /// WP-KERNEL-012 MT-035 wave-7: the row-height MULTIPLIER applied to the code editor's measured line
    /// height (clamped to [`EDITOR_LINE_HEIGHT_RANGE`]). `1.0` = single-spaced (default); larger values
    /// space lines further apart. Threaded live to `CodeEditorPanel::set_line_height`.
    pub line_height: f32,
    /// WP-KERNEL-012 MT-035 wave-7: highlight the bracket matching the one the caret is on/next to.
    /// Default `true` (the matching-bracket highlight was always on before this toggle existed). Threaded
    /// live to `CodeEditorPanel::set_bracket_matching_enabled`.
    pub bracket_matching: bool,
    /// WP-KERNEL-012 MT-035 wave-7: draw vertical indent-guide lines at each indent level in the code
    /// editor body. Default `true` (indent guides were always on before this toggle existed). Threaded
    /// live to `CodeEditorPanel::set_indent_guides_enabled`.
    pub indent_guides: bool,
    /// WP-KERNEL-012 MT-035 wave-7: seed a freshly-opened rich document into Reading (read-only) view
    /// instead of Edit. Default `false` (documents open editable). Threaded live to
    /// `RichEditorState::set_reading_mode_default`; a document the operator has already toggled keeps its
    /// remembered per-document choice.
    pub reading_mode_default: bool,
}

impl Default for EditorPrefs {
    fn default() -> Self {
        Self {
            editor_font_size: DEFAULT_EDITOR_FONT_SIZE,
            tab_size: 4,
            insert_spaces: true,
            word_wrap: WordWrapMode::default_mode(),
            render_whitespace: RenderWhitespaceMode::default_mode(),
            minimap_enabled: true,
            sticky_scroll: true,
            line_numbers: true,
            line_height: DEFAULT_EDITOR_LINE_HEIGHT,
            bracket_matching: true,
            indent_guides: true,
            reading_mode_default: false,
        }
    }
}

/// The default editor font point size. Matches the code editor's current `MONO_FONT_SIZE` (13.0)
/// so a fresh workspace renders editor text at the same size as before this MT.
pub const DEFAULT_EDITOR_FONT_SIZE: f32 = 13.0;

/// The inclusive editor-font-size clamp range (the UI `DragValue` enforces it; the loader clamps a
/// stored value too, so a hand-edited out-of-range SurrealDB record cannot smuggle an invalid size).
pub const EDITOR_FONT_SIZE_RANGE: std::ops::RangeInclusive<f32> = 6.0..=48.0;

/// The inclusive tab-size clamp range.
pub const TAB_SIZE_RANGE: std::ops::RangeInclusive<u8> = 1..=16;

/// WP-KERNEL-012 MT-035 wave-7: the inclusive editor line-height MULTIPLIER clamp range. `1.0` is the
/// natural single-spaced row height the font measures; `2.0` is double-spaced. The UI `DragValue`
/// enforces it and the loader clamps a stored value too, so a hand-edited out-of-range SurrealDB
/// record cannot smuggle an invalid multiplier.
pub const EDITOR_LINE_HEIGHT_RANGE: std::ops::RangeInclusive<f32> = 1.0..=2.0;

/// The default editor line-height multiplier (single-spaced — the font's natural row height).
pub const DEFAULT_EDITOR_LINE_HEIGHT: f32 = 1.0;

impl EditorPrefs {
    /// Serialize to the persisted JSON object.
    pub fn to_json(&self) -> Value {
        serde_json::json!({
            "editor_font_size": self.editor_font_size,
            "tab_size": self.tab_size,
            "insert_spaces": self.insert_spaces,
            "word_wrap": self.word_wrap.to_json(),
            "render_whitespace": self.render_whitespace.as_str(),
            "minimap_enabled": self.minimap_enabled,
            "sticky_scroll": self.sticky_scroll,
            "line_numbers": self.line_numbers,
            "line_height": self.line_height,
            "bracket_matching": self.bracket_matching,
            "indent_guides": self.indent_guides,
            "reading_mode_default": self.reading_mode_default,
        })
    }

    /// Parse from the persisted JSON value, using `fallback` for any missing/invalid field. A non-object
    /// or absent `editor_prefs` key yields `fallback` wholesale (AC-006 legacy compat — a WP-011-era row
    /// has no `editor_prefs` key, so the defaults are used and the dialog opens normally).
    pub fn from_json(value: Option<&Value>, fallback: &EditorPrefs) -> EditorPrefs {
        let Some(obj) = value.and_then(Value::as_object) else {
            return *fallback;
        };
        let editor_font_size = obj
            .get("editor_font_size")
            .and_then(Value::as_f64)
            .map(|v| {
                (v as f32).clamp(
                    *EDITOR_FONT_SIZE_RANGE.start(),
                    *EDITOR_FONT_SIZE_RANGE.end(),
                )
            })
            .unwrap_or(fallback.editor_font_size);
        let tab_size = obj
            .get("tab_size")
            .and_then(Value::as_u64)
            .map(|v| (v as u8).clamp(*TAB_SIZE_RANGE.start(), *TAB_SIZE_RANGE.end()))
            .unwrap_or(fallback.tab_size);
        let insert_spaces = obj
            .get("insert_spaces")
            .and_then(Value::as_bool)
            .unwrap_or(fallback.insert_spaces);
        let word_wrap = obj
            .get("word_wrap")
            .and_then(WordWrapMode::from_json)
            .unwrap_or(fallback.word_wrap);
        let render_whitespace = obj
            .get("render_whitespace")
            .and_then(Value::as_str)
            .and_then(RenderWhitespaceMode::from_str_opt)
            .unwrap_or(fallback.render_whitespace);
        let minimap_enabled = obj
            .get("minimap_enabled")
            .and_then(Value::as_bool)
            .unwrap_or(fallback.minimap_enabled);
        let sticky_scroll = obj
            .get("sticky_scroll")
            .and_then(Value::as_bool)
            .unwrap_or(fallback.sticky_scroll);
        let line_numbers = obj
            .get("line_numbers")
            .and_then(Value::as_bool)
            .unwrap_or(fallback.line_numbers);
        let line_height = obj
            .get("line_height")
            .and_then(Value::as_f64)
            .map(|v| {
                (v as f32).clamp(
                    *EDITOR_LINE_HEIGHT_RANGE.start(),
                    *EDITOR_LINE_HEIGHT_RANGE.end(),
                )
            })
            .unwrap_or(fallback.line_height);
        let bracket_matching = obj
            .get("bracket_matching")
            .and_then(Value::as_bool)
            .unwrap_or(fallback.bracket_matching);
        let indent_guides = obj
            .get("indent_guides")
            .and_then(Value::as_bool)
            .unwrap_or(fallback.indent_guides);
        let reading_mode_default = obj
            .get("reading_mode_default")
            .and_then(Value::as_bool)
            .unwrap_or(fallback.reading_mode_default);
        EditorPrefs {
            editor_font_size,
            tab_size,
            insert_spaces,
            word_wrap,
            render_whitespace,
            minimap_enabled,
            sticky_scroll,
            line_numbers,
            line_height,
            bracket_matching,
            indent_guides,
            reading_mode_default,
        }
    }
}

/// The syntax color-scheme palette mode. `Custom` exposes a per-scope swatch editor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyntaxPaletteMode {
    /// The muted built-in palette.
    Muted,
    /// The standard (VS-Code-like) built-in palette. Default.
    Standard,
    /// User-edited per-scope colors (falling back to Standard for any un-overridden scope).
    Custom,
}

impl SyntaxPaletteMode {
    /// The persisted string form.
    pub fn as_str(self) -> &'static str {
        match self {
            SyntaxPaletteMode::Muted => "muted",
            SyntaxPaletteMode::Standard => "standard",
            SyntaxPaletteMode::Custom => "custom",
        }
    }

    /// Parse the persisted string form; `None` for an unrecognized value.
    pub fn from_str_opt(value: &str) -> Option<Self> {
        match value {
            "muted" => Some(SyntaxPaletteMode::Muted),
            "standard" => Some(SyntaxPaletteMode::Standard),
            "custom" => Some(SyntaxPaletteMode::Custom),
            _ => None,
        }
    }
}

/// The stable string key for a [`crate::code_editor::HighlightScope`] used in the persisted
/// `syntax_palette.custom` map. A small fixed vocabulary (one per HighlightScope variant) so the
/// Custom swatch map round-trips through JSON object keys. Mirrors the variant names lowercased.
pub const SYNTAX_SCOPE_KEYS: &[&str] = &[
    "keyword", "string", "comment", "number", "function", "type", "operator", "other",
];

/// The syntax color-scheme palette: the mode plus, for `Custom`, a per-scope sRGBA override map keyed
/// by [`SYNTAX_SCOPE_KEYS`]. Stored as `[u8; 4]` sRGBA so it round-trips through JSON as a 4-element
/// array and converts to `egui::Color32` via `Color32::from_rgba_unmultiplied` for live use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyntaxPalette {
    /// The active palette mode.
    pub mode: SyntaxPaletteMode,
    /// Per-scope sRGBA overrides (only consulted when `mode == Custom`). Keyed by [`SYNTAX_SCOPE_KEYS`].
    /// Absent scopes fall back to the Standard built-in palette (no missing scope — AC-004).
    pub custom: std::collections::HashMap<String, [u8; 4]>,
}

impl Default for SyntaxPalette {
    fn default() -> Self {
        Self {
            mode: SyntaxPaletteMode::Standard,
            custom: std::collections::HashMap::new(),
        }
    }
}

impl SyntaxPalette {
    /// The sRGBA override for `scope_key` if the user has set one in Custom mode (always `None` when
    /// the key is absent — the caller falls back to a built-in palette table).
    pub fn custom_for(&self, scope_key: &str) -> Option<[u8; 4]> {
        self.custom.get(scope_key).copied()
    }

    /// Set (or replace) the Custom override for `scope_key`.
    pub fn set_custom(&mut self, scope_key: &str, rgba: [u8; 4]) {
        self.custom.insert(scope_key.to_owned(), rgba);
    }

    /// Serialize to the persisted JSON object: `{ "mode": "...", "custom": { "keyword": [r,g,b,a], ... } }`.
    /// Custom entries are emitted in [`SYNTAX_SCOPE_KEYS`] order for deterministic output.
    pub fn to_json(&self) -> Value {
        let mut custom = serde_json::Map::new();
        for key in SYNTAX_SCOPE_KEYS {
            if let Some(rgba) = self.custom.get(*key) {
                custom.insert(
                    (*key).to_owned(),
                    Value::Array(rgba.iter().map(|c| Value::from(*c)).collect()),
                );
            }
        }
        serde_json::json!({
            "mode": self.mode.as_str(),
            "custom": Value::Object(custom),
        })
    }

    /// Parse from the persisted JSON value, using `fallback` for a missing/invalid mode. A non-object or
    /// absent `syntax_palette` key yields `fallback` wholesale (AC-006 legacy compat). Only well-formed
    /// `[u8;4]` entries keyed by a known [`SYNTAX_SCOPE_KEYS`] scope are taken into `custom`.
    pub fn from_json(value: Option<&Value>, fallback: &SyntaxPalette) -> SyntaxPalette {
        let Some(obj) = value.and_then(Value::as_object) else {
            return fallback.clone();
        };
        let mode = obj
            .get("mode")
            .and_then(Value::as_str)
            .and_then(SyntaxPaletteMode::from_str_opt)
            .unwrap_or(fallback.mode);
        let mut custom = std::collections::HashMap::new();
        if let Some(custom_obj) = obj.get("custom").and_then(Value::as_object) {
            for key in SYNTAX_SCOPE_KEYS {
                if let Some(arr) = custom_obj.get(*key).and_then(Value::as_array) {
                    if arr.len() == 4 {
                        let mut rgba = [0u8; 4];
                        let mut ok = true;
                        for (i, c) in arr.iter().enumerate() {
                            match c.as_u64() {
                                Some(v) if v <= 255 => rgba[i] = v as u8,
                                _ => {
                                    ok = false;
                                    break;
                                }
                            }
                        }
                        if ok {
                            custom.insert((*key).to_owned(), rgba);
                        }
                    }
                }
            }
        }
        SyntaxPalette { mode, custom }
    }
}

/// One editor keybinding OVERRIDE (action id -> chord). Stored in a SEPARATE top-level
/// `editor_keybindings` list, NOT in the WP-011 `keybindings` map (which the backend validates with a
/// fixed action-id allowlist — RISK-001). The action id is a code-editor action `name()`
/// (snake_case, e.g. `"open_find"`) or a rich-editor `command_id()` (e.g. `"toggle_bold"`); the chord
/// is the human-readable form (`"Ctrl+Shift+P"`). Default-vs-custom is resolved by
/// "custom if present in this list else the built-in default" (AC-005).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditorKeybinding {
    /// The editor action id this override is for.
    pub action_id: String,
    /// The chord the user bound it to.
    pub chord: String,
}

/// The full persisted workspace settings state. Port of the React `WorkspaceSettingsState`.
///
/// `PartialEq` only (not `Eq`) since MT-072's [`EditorPrefs::editor_font_size`] is an `f32`.
#[derive(Debug, Clone)]
pub struct WorkspaceSettingsState {
    /// Workspace-scoped shell theme (wired: drives `HsTheme`).
    pub theme: WorkspaceTheme,
    pub reduce_motion: bool,
    /// Per-action keybinding chords, in `APP_KEYBINDING_ACTIONS` order.
    pub keybindings: Vec<Keybinding>,
    /// Content-presentation mode (wired).
    pub view_mode: SettingsViewMode,
    /// Whether the Swarm Board opens on launch (wired).
    pub swarm_board_default_open: bool,
    /// Whether the Swarm Lane Diagnostics page opens on launch.
    pub swarm_lane_diagnostics_default_open: bool,
    /// Whether the Operator Chat / Launch page opens on launch.
    pub operator_chat_default_open: bool,
    /// Whether the app samples its own CPU and memory use once a second.
    pub resource_sampling_enabled: bool,
    /// How many actions of models one screen frame takes; `None` is the built-in most. A run limit.
    pub swarm_max_actions_per_frame: Option<usize>,
    /// Desired model-session cap; `None` leaves the live coordinator cap unchanged.
    /// A persisted choice is not proof of the cap currently in force.
    pub swarm_model_sessions_max_concurrent: Option<usize>,
    /// IANA tzdb identifier used to project Calendar local-date views.
    pub calendar_view_tzid: String,
    /// MT-072 editor text preferences (font size, tab size, tabs-vs-spaces, word wrap, whitespace).
    /// A NEW nested field: rides the SAME serialized struct through the existing PUT/GET surface.
    pub editor_prefs: EditorPrefs,
    /// MT-072 syntax color-scheme palette (Muted | Standard | Custom + per-scope overrides).
    pub syntax_palette: SyntaxPalette,
    /// MT-072 editor keybinding OVERRIDES (kept SEPARATE from the WP-011 `keybindings` map — the
    /// backend deny-unknown-validates that map's keys, so editor bindings live here; RISK-001).
    pub editor_keybindings: Vec<EditorKeybinding>,
    /// The `settings_state` as it was loaded, `null` when nothing was. A save replaces the stored object, so
    /// [`Self::to_settings_state`] writes this document with only the changed values laid over it. That keeps
    /// what this build does not edit, such as custom theme tokens and the run limits under `settings`.
    pub loaded: Value,
}

/// A limit on model runs that Settings > Swarm offers. An empty field means that no limit is set.
pub struct SwarmLimit {
    /// The key under `settings` in `settings_state`; the backend reads the same key.
    pub key: &'static str,
    pub label: &'static str,
    /// The stored whole number is the typed number times this.
    pub unit: u64,
    pub help: &'static str,
    /// Shown under the closed "Advanced" header.
    pub advanced: bool,
}

pub const SWARM_LIMITS: [SwarmLimit; 6] = [
    SwarmLimit {
        key: "swarm_max_committed_memory_bytes",
        label: "Memory for models on this computer (GB)",
        unit: 1 << 30,
        help: "A model that would not fit is not started. A model whose size cannot be told is not started either.",
        advanced: false,
    },
    SwarmLimit {
        key: "swarm_max_total_tokens",
        label: "Tokens the models write, in total",
        unit: 1,
        help: "Counted per run of the app: the count starts again at 0 after a restart. An answer starts only when its longest allowed length still fits.",
        advanced: false,
    },
    SwarmLimit {
        key: "swarm_max_total_cost_micros",
        label: "Cost in total, in your provider's currency",
        unit: 1_000_000,
        help: "No provider reports what a call costs, so while this is set no paid cloud model that uses your key is started or asked. Command-line tools are not counted.",
        advanced: false,
    },
    SwarmLimit {
        key: "swarm_max_lifetime_spawns",
        label: "Model sessions started in total",
        unit: 1,
        help: "Counted per run of the app: the count starts again at 0 after a restart. It can only lower the built-in ceiling.",
        advanced: false,
    },
    SwarmLimit {
        key: "swarm_max_concurrent_cold_starts",
        label: "Models starting up at the same time",
        unit: 1,
        help: "A further start is refused while this many models are starting.",
        advanced: true,
    },
    SwarmLimit {
        key: "swarm_max_concurrent_work_units",
        label: "Microtasks worked on at the same time",
        unit: 1,
        help: "A chat that belongs to no microtask is not counted.",
        advanced: true,
    },
];

impl SwarmLimit {
    /// The text of the field for a stored value.
    pub fn shown(&self, stored: Option<&Value>) -> String {
        match stored.and_then(Value::as_u64) {
            Some(whole) if self.unit == 1 => whole.to_string(),
            Some(scaled) => format!("{:.6}", scaled as f64 / self.unit as f64)
                .trim_end_matches('0')
                .trim_end_matches('.')
                .to_owned(),
            None => stored.map(Value::to_string).unwrap_or_default(),
        }
    }

    /// The value to store for a typed text; `Ok(None)` for an empty field, which sets no limit.
    pub fn parse(&self, typed: &str) -> Result<Option<u64>, &'static str> {
        let typed = typed.trim();
        if typed.is_empty() {
            return Ok(None);
        }
        let number = if self.unit == 1 {
            typed.parse::<u64>().ok()
        } else {
            typed
                .bytes()
                .all(|byte| byte.is_ascii_digit() || byte == b'.')
                .then(|| typed.parse::<f64>().ok())
                .flatten()
                .map(|number| number * self.unit as f64)
                .filter(|scaled| *scaled < i64::MAX as f64)
                .map(|scaled| scaled.round() as u64)
        };
        number
            .filter(|number| (1..=i64::MAX as u64).contains(number))
            .map(Some)
            .ok_or(if self.unit == 1 {
                "Type a whole number above zero, or leave the field empty for no limit."
            } else {
                "Type a number above zero, or leave the field empty for no limit."
            })
    }
}

/// Two states are equal when a save of either writes the same document.
impl PartialEq for WorkspaceSettingsState {
    fn eq(&self, other: &Self) -> bool {
        self.to_settings_state() == other.to_settings_state()
    }
}

/// `target` with what `edited` changed from `baseline`: objects key by key, arrays and scalars as a whole. A key
/// that neither of the two has stays as it is.
fn overlay_changes(target: Value, baseline: &Value, edited: &Value) -> Value {
    if baseline == edited {
        return target;
    }
    match (target, baseline, edited) {
        (Value::Object(mut target), Value::Object(baseline), Value::Object(edited)) => {
            let keys: std::collections::BTreeSet<_> = baseline.keys().chain(edited.keys()).collect();
            for key in keys {
                if baseline.get(key) == edited.get(key) {
                    continue;
                }
                match (baseline.get(key), edited.get(key)) {
                    (_, None) => {
                        target.remove(key);
                    }
                    (None, Some(edited_value)) => {
                        target.insert(key.clone(), edited_value.clone());
                    }
                    (Some(baseline_value), Some(edited_value)) => {
                        let value = target.remove(key).unwrap_or(Value::Null);
                        target.insert(key.clone(), overlay_changes(value, baseline_value, edited_value));
                    }
                }
            }
            Value::Object(target)
        }
        (_, _, edited) => edited.clone(),
    }
}

impl WorkspaceSettingsState {
    /// The stored value of a run limit, `None` when no limit is set. A value that is not a whole number is
    /// returned as it is, so that it can be seen and corrected.
    pub fn swarm_limit_value(&self, key: &str) -> Option<&Value> {
        self.loaded_setting(key).filter(|value| !value.is_null())
    }

    fn loaded_setting(&self, key: &str) -> Option<&Value> {
        self.loaded.get("settings")?.get(key)
    }

    /// Set a run limit, or with `None` take it away. Taking it away stores `null`, so that the change is not lost
    /// when the settings are loaded again.
    pub fn set_swarm_limit(&mut self, key: &str, value: Option<u64>) {
        if !self.loaded.is_object() {
            self.loaded = self.written_by_this_build();
        }
        let Some(loaded) = self.loaded.as_object_mut() else {
            return;
        };
        let settings = loaded
            .entry("settings")
            .or_insert_with(|| Value::Object(serde_json::Map::new()));
        if let Some(settings) = settings.as_object_mut() {
            settings.insert(key.to_owned(), value.map_or(Value::Null, Value::from));
        }
    }

    /// The chord currently assigned to `action_id`, if present.
    pub fn chord_for(&self, action_id: &str) -> Option<&str> {
        self.keybindings
            .iter()
            .find(|b| b.action_id == action_id)
            .map(|b| b.chord.as_str())
    }

    /// Set (or insert) the chord for `action_id`, preserving `APP_KEYBINDING_ACTIONS` order.
    pub fn set_chord(&mut self, action_id: &str, chord: String) {
        if let Some(existing) = self
            .keybindings
            .iter_mut()
            .find(|b| b.action_id == action_id)
        {
            existing.chord = chord;
        } else {
            self.keybindings.push(Keybinding {
                action_id: action_id.to_owned(),
                chord,
            });
        }
    }

    /// MT-072: the custom editor-keybinding override for `action_id`, if the user has set one. `None`
    /// means "use the action's built-in default" (default-vs-custom resolution — AC-005).
    pub fn editor_chord_override(&self, action_id: &str) -> Option<&str> {
        self.editor_keybindings
            .iter()
            .find(|b| b.action_id == action_id)
            .map(|b| b.chord.as_str())
    }

    /// MT-072: set (or replace) the editor-keybinding override for `action_id`. Writes into the
    /// SEPARATE `editor_keybindings` list (NOT the WP-011 `keybindings` map — RISK-001), so the custom
    /// binding overrides the default for that action without touching the backend-validated map.
    pub fn set_editor_chord(&mut self, action_id: &str, chord: String) {
        if let Some(existing) = self
            .editor_keybindings
            .iter_mut()
            .find(|b| b.action_id == action_id)
        {
            existing.chord = chord;
        } else {
            self.editor_keybindings.push(EditorKeybinding {
                action_id: action_id.to_owned(),
                chord,
            });
        }
    }

    /// MT-072: remove the editor-keybinding override for `action_id` (revert to the built-in default).
    /// Returns `true` if an override was removed.
    pub fn clear_editor_chord(&mut self, action_id: &str) -> bool {
        let before = self.editor_keybindings.len();
        self.editor_keybindings.retain(|b| b.action_id != action_id);
        self.editor_keybindings.len() != before
    }

    /// MT-072 (PreferenceRecord migration): drop every editor-keybinding override. Used when
    /// [`crate::preference_client::apply_projection`] hydrates the override map from the canonical
    /// `view-defaults.editor.keybinding-overrides` preference so the local list mirrors SurrealDB
    /// authority exactly (no stale local override survives a projection load).
    pub fn clear_all_editor_chords(&mut self) {
        self.editor_keybindings.clear();
    }

    /// The `settings_state` to store: the loaded document with the values changed since then laid over it, or,
    /// when nothing was loaded, this state as a whole.
    pub fn to_settings_state(&self) -> Value {
        let written = self.written_by_this_build();
        match parse_settings_state(&self.loaded, &default_workspace_settings_state()) {
            Some(unchanged) => overlay_changes(
                self.loaded.clone(),
                &unchanged.written_by_this_build(),
                &written,
            ),
            None => written,
        }
    }

    /// The fields of this state in the backend JSON shape (React `WorkspaceSettingsState` JSON).
    /// `keybindings` is emitted as a JSON object keyed by action id (React parity), `settings` is the
    /// nested object the React schema uses for view_mode + swarm_board_default_open.
    fn written_by_this_build(&self) -> Value {
        let mut keybindings = serde_json::Map::new();
        for binding in &self.keybindings {
            keybindings.insert(
                binding.action_id.clone(),
                Value::String(binding.chord.clone()),
            );
        }
        // MT-072: editor keybinding overrides emit as a separate top-level array (NOT into the
        // backend-validated `keybindings` map — RISK-001). Each entry is `{action, chord}`.
        let editor_keybindings: Vec<Value> = self
            .editor_keybindings
            .iter()
            .map(|b| serde_json::json!({ "action": b.action_id, "chord": b.chord }))
            .collect();
        serde_json::json!({
            "schema_id": WORKSPACE_SETTINGS_SCHEMA_ID,
            "theme": self.theme.as_str(),
            "custom_theme_tokens": {},
            "keybindings": Value::Object(keybindings),
            "settings": {
                "view_mode": self.view_mode.as_str(),
                "reduce_motion": self.reduce_motion,
                "swarm_board_default_open": self.swarm_board_default_open,
                "swarm_lane_diagnostics_default_open": self.swarm_lane_diagnostics_default_open,
                "operator_chat_default_open": self.operator_chat_default_open,
                "resource_sampling_enabled": self.resource_sampling_enabled,
                "swarm_model_sessions_max_concurrent": self.swarm_model_sessions_max_concurrent,
                "swarm_max_actions_per_frame": self.swarm_max_actions_per_frame,
                "calendar_view_tzid": self.calendar_view_tzid,
            },
            // MT-072 NEW top-level keys (the backend stores settings_state as an opaque JSON object and
            // does NOT reject unknown top-level keys — verified read-only against the backend validator).
            "editor_prefs": self.editor_prefs.to_json(),
            "syntax_palette": self.syntax_palette.to_json(),
            "editor_keybindings": Value::Array(editor_keybindings),
        })
    }
}

/// The default settings state for a fresh workspace. Port of `defaultWorkspaceSettingsState`. The
/// React default theme is `"light"`; the native desktop default is Dark (mirroring the shell's
/// `HsTheme::Dark` default and the React app's dark desktop default), so the native default theme is
/// Dark. The keybindings default to each action's `default_chord`.
pub fn default_workspace_settings_state() -> WorkspaceSettingsState {
    WorkspaceSettingsState {
        theme: WorkspaceTheme::Dark,
        reduce_motion: false,
        keybindings: APP_KEYBINDING_ACTIONS
            .iter()
            .map(|action| Keybinding {
                action_id: action.id.to_owned(),
                chord: action.default_chord.to_owned(),
            })
            .collect(),
        view_mode: SettingsViewMode::Nsfw,
        swarm_board_default_open: false,
        swarm_lane_diagnostics_default_open: false,
        operator_chat_default_open: false,
        resource_sampling_enabled: true,
        swarm_model_sessions_max_concurrent: None,
        swarm_max_actions_per_frame: None,
        calendar_view_tzid: default_calendar_view_tzid(),
        // MT-072 editor settings default to the built-in editor prefs + Standard syntax palette + no
        // editor keybinding overrides (every editor action keeps its built-in default chord).
        editor_prefs: EditorPrefs::default(),
        syntax_palette: SyntaxPalette::default(),
        editor_keybindings: Vec::new(),
        loaded: Value::Null,
    }
}

/// Merge a completed remote settings load with edits made locally while that GET was in flight.
/// Values unchanged from `load_baseline` accept the remote result; values changed by the operator are
/// overlaid onto it. Arrays/scalars replace atomically, while object fields merge recursively so an
/// editor preference changed after a failed-load Retry does not discard unrelated remote settings.
pub fn merge_loaded_settings_preserving_local_changes(
    remote: &Value,
    load_baseline: &WorkspaceSettingsState,
    local_now: &WorkspaceSettingsState,
) -> WorkspaceSettingsState {
    let fallback = default_workspace_settings_state();
    let remote = normalize_workspace_settings_state(remote, &fallback).to_settings_state();
    let merged = overlay_changes(
        remote,
        &load_baseline.written_by_this_build(),
        &local_now.written_by_this_build(),
    );
    let mut merged = normalize_workspace_settings_state(&merged, &fallback);
    // A run limit has no field: it is changed in the loaded document.
    for limit in &SWARM_LIMITS {
        if let Some(value) = local_now.loaded_setting(limit.key) {
            if load_baseline.loaded_setting(limit.key) != Some(value) {
                merged.set_swarm_limit(limit.key, value.as_u64());
            }
        }
    }
    merged
}

/// Normalize a keybinding chord to canonical form. Verbatim port of the React `normalizeChordInput`:
/// split on `-`, trim + drop empties, classify each modifier (Mod/Cmd/Command/Meta/Ctrl/Control ->
/// `Mod`, Shift -> `Shift`, Alt/Option -> `Alt`), reassemble in the canonical `Mod-Alt-Shift-key`
/// order, lowercasing a single-character key. An empty/blank input normalizes to `""`.
pub fn normalize_chord_input(chord: &str) -> String {
    let parts: Vec<&str> = chord
        .split('-')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .collect();
    if parts.is_empty() {
        return String::new();
    }

    let key = parts[parts.len() - 1];
    let mut has_mod = false;
    let mut has_shift = false;
    let mut has_alt = false;
    for part in &parts[..parts.len() - 1] {
        match part.to_lowercase().as_str() {
            "mod" | "cmd" | "command" | "meta" | "ctrl" | "control" => has_mod = true,
            "shift" => has_shift = true,
            "alt" | "option" => has_alt = true,
            _ => {}
        }
    }

    let mut ordered: Vec<String> = Vec::new();
    if has_mod {
        ordered.push("Mod".to_owned());
    }
    if has_alt {
        ordered.push("Alt".to_owned());
    }
    if has_shift {
        ordered.push("Shift".to_owned());
    }
    let normalized_key = if key.chars().count() == 1 {
        key.to_lowercase()
    } else {
        key.to_owned()
    };
    ordered.push(normalized_key);
    ordered.join("-")
}

/// One keybinding conflict: a chord shared by two or more actions. Port of the React
/// `KeybindingConflict`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeybindingConflict {
    /// The shared (normalized) chord.
    pub chord: String,
    /// The labels of the actions that share it, in `APP_KEYBINDING_ACTIONS` order.
    pub action_labels: Vec<String>,
}

/// Find every chord shared by two or more keybindings. Port of the React `findKeybindingConflicts`:
/// normalize each action's chord, group by the normalized chord (skipping empties), and return the
/// groups with more than one action. Iterates `APP_KEYBINDING_ACTIONS` so the action-label order in a
/// conflict is deterministic.
pub fn find_keybinding_conflicts(settings: &WorkspaceSettingsState) -> Vec<KeybindingConflict> {
    // Preserve first-seen chord order so the conflict list is deterministic.
    let mut order: Vec<String> = Vec::new();
    let mut labels_by_chord: std::collections::HashMap<String, Vec<String>> =
        std::collections::HashMap::new();
    for action in APP_KEYBINDING_ACTIONS {
        let chord = normalize_chord_input(settings.chord_for(action.id).unwrap_or(""));
        if chord.is_empty() {
            continue;
        }
        if !labels_by_chord.contains_key(&chord) {
            order.push(chord.clone());
        }
        labels_by_chord
            .entry(chord)
            .or_default()
            .push(action.label.to_owned());
    }
    order
        .into_iter()
        .filter_map(|chord| {
            let labels = labels_by_chord.remove(&chord).unwrap_or_default();
            if labels.len() > 1 {
                Some(KeybindingConflict {
                    chord,
                    action_labels: labels,
                })
            } else {
                None
            }
        })
        .collect()
}

/// Format the action labels in a conflict for display. Port of the React `keybindingLabelForConflict`:
/// `"A"` for one, `"A and B"` for two, `"A, B and C"` for three+ (note the Oxford-comma-free join with
/// a trailing " and " before the last label — matching the React implementation exactly).
pub fn keybinding_label_for_conflict(labels: &[String]) -> String {
    match labels.len() {
        0 => String::new(),
        1 => labels[0].clone(),
        _ => {
            let head = labels[..labels.len() - 1].join(", ");
            format!("{head} and {}", labels[labels.len() - 1])
        }
    }
}

/// True when `query` (already lowercased + trimmed by the caller) matches the joined `terms`. Port of
/// the React `settingMatchesQuery`: an empty query matches everything; otherwise the space-joined,
/// lowercased terms must contain the query substring.
pub fn setting_matches_query(query: &str, terms: &[&str]) -> bool {
    if query.is_empty() {
        return true;
    }
    terms.join(" ").to_lowercase().contains(query)
}

/// Parse a backend `settings_state` blob into a [`WorkspaceSettingsState`], using `fallback` for any
/// missing/invalid field. Port of the React `normalizeWorkspaceSettingsState`:
/// - a non-object, or a `schema_id` mismatch, returns the fallback wholesale (red-team R6 / MC6);
/// - each keybinding is taken from the blob only when it normalizes to a non-empty chord, else the
///   fallback's chord for that action is kept;
/// - theme / view_mode / swarm_board_default_open fall back per-field on an invalid value.
pub fn normalize_workspace_settings_state(
    value: &Value,
    fallback: &WorkspaceSettingsState,
) -> WorkspaceSettingsState {
    let Some(mut state) = parse_settings_state(value, fallback) else {
        return fallback.clone();
    };
    state.loaded = value.clone();
    state
}

/// The fields of a `settings_state`, `None` for a value that is not one.
fn parse_settings_state(
    value: &Value,
    fallback: &WorkspaceSettingsState,
) -> Option<WorkspaceSettingsState> {
    let obj = value.as_object()?;
    if obj.get("schema_id").and_then(Value::as_str) != Some(WORKSPACE_SETTINGS_SCHEMA_ID) {
        return None;
    }

    let raw_keybindings = obj.get("keybindings").and_then(Value::as_object);
    let mut keybindings: Vec<Keybinding> = Vec::with_capacity(APP_KEYBINDING_ACTIONS.len());
    for action in APP_KEYBINDING_ACTIONS {
        let fallback_chord = fallback
            .chord_for(action.id)
            .unwrap_or(action.default_chord)
            .to_owned();
        let chord = raw_keybindings
            .and_then(|m| m.get(action.id))
            .and_then(Value::as_str)
            .map(normalize_chord_input)
            .filter(|c| !c.is_empty())
            .unwrap_or(fallback_chord);
        keybindings.push(Keybinding {
            action_id: action.id.to_owned(),
            chord,
        });
    }

    let theme = obj
        .get("theme")
        .and_then(Value::as_str)
        .and_then(WorkspaceTheme::from_str_opt)
        .unwrap_or(fallback.theme);

    let raw_settings = obj.get("settings").and_then(Value::as_object);
    let reduce_motion = raw_settings
        .and_then(|m| m.get("reduce_motion"))
        .and_then(Value::as_bool)
        .unwrap_or(fallback.reduce_motion);
    let view_mode = raw_settings
        .and_then(|m| m.get("view_mode"))
        .and_then(Value::as_str)
        .and_then(SettingsViewMode::from_str_opt)
        .unwrap_or(fallback.view_mode);
    let swarm_board_default_open = raw_settings
        .and_then(|m| m.get("swarm_board_default_open"))
        .and_then(Value::as_bool)
        .unwrap_or(fallback.swarm_board_default_open);
    let swarm_lane_diagnostics_default_open = raw_settings
        .and_then(|m| m.get("swarm_lane_diagnostics_default_open"))
        .and_then(Value::as_bool)
        .unwrap_or(fallback.swarm_lane_diagnostics_default_open);
    let operator_chat_default_open = raw_settings
        .and_then(|m| m.get("operator_chat_default_open"))
        .and_then(Value::as_bool)
        .unwrap_or(fallback.operator_chat_default_open);
    let resource_sampling_enabled = raw_settings
        .and_then(|m| m.get("resource_sampling_enabled"))
        .and_then(Value::as_bool)
        .unwrap_or(fallback.resource_sampling_enabled);
    let swarm_max_actions_per_frame = raw_settings
        .and_then(|m| m.get("swarm_max_actions_per_frame"))
        .and_then(Value::as_u64)
        .map(|value| crate::mcp::clamp_admission_budget(usize::try_from(value).unwrap_or(usize::MAX)))
        .or(fallback.swarm_max_actions_per_frame);
    let swarm_model_sessions_max_concurrent = raw_settings
        .and_then(|m| m.get("swarm_model_sessions_max_concurrent"))
        .and_then(Value::as_u64)
        .and_then(|value| usize::try_from(value).ok())
        .map(|value| value.max(1))
        .or(fallback.swarm_model_sessions_max_concurrent);
    let calendar_view_tzid = raw_settings
        .and_then(|m| m.get("calendar_view_tzid"))
        .and_then(Value::as_str)
        .filter(|value| value.parse::<chrono_tz::Tz>().is_ok())
        .map(str::to_owned)
        .unwrap_or_else(|| fallback.calendar_view_tzid.clone());

    // MT-072: the three new top-level keys parse with a per-field fallback so a WP-011-era stored
    // document (which lacks them entirely) deserializes cleanly to the defaults (AC-006 legacy compat —
    // this is the manual-round-trip analogue of #[serde(default)]; the struct uses an explicit
    // normalize, not serde-derive, so "absent => fallback" is implemented here per field).
    let editor_prefs = EditorPrefs::from_json(obj.get("editor_prefs"), &fallback.editor_prefs);
    let syntax_palette =
        SyntaxPalette::from_json(obj.get("syntax_palette"), &fallback.syntax_palette);
    let editor_keybindings = match obj.get("editor_keybindings").and_then(Value::as_array) {
        Some(arr) => arr
            .iter()
            .filter_map(|entry| {
                let o = entry.as_object()?;
                let action_id = o.get("action").and_then(Value::as_str)?.to_owned();
                let chord = o.get("chord").and_then(Value::as_str)?.to_owned();
                if action_id.is_empty() || chord.is_empty() {
                    return None;
                }
                Some(EditorKeybinding { action_id, chord })
            })
            .collect(),
        None => fallback.editor_keybindings.clone(),
    };

    Some(WorkspaceSettingsState {
        theme,
        reduce_motion,
        keybindings,
        view_mode,
        swarm_board_default_open,
        swarm_lane_diagnostics_default_open,
        operator_chat_default_open,
        resource_sampling_enabled,
        swarm_model_sessions_max_concurrent,
        swarm_max_actions_per_frame,
        calendar_view_tzid,
        editor_prefs,
        syntax_palette,
        editor_keybindings,
        loaded: Value::Null,
    })
}

/// Resolve the operating-system timezone to an IANA tzdb identifier, with a
/// deterministic UTC fallback on platforms where discovery is unavailable.
pub fn default_calendar_view_tzid() -> String {
    iana_time_zone::get_timezone()
        .ok()
        .filter(|value| value.parse::<chrono_tz::Tz>().is_ok())
        .unwrap_or_else(|| "UTC".to_owned())
}

/// A setting that exists in the UI but has no backing setter yet. Port of the React
/// `NotYetWiredSetting`. Rendered as a disabled/read-only row with a visible note.
#[derive(Debug, Clone, Copy)]
pub struct NotYetWiredSetting {
    /// Stable id used to derive the row's stable author_id.
    pub id: &'static str,
    /// Display label.
    pub label: &'static str,
    /// The fixed value the control is pinned to.
    pub fixed_value: &'static str,
    /// The "not yet wired" note shown under the label.
    pub note: &'static str,
}

/// Swarm board auto-reconcile cadence — port of `SWARM_RECONCILE_INTERVAL_SETTING`.
pub const SWARM_RECONCILE_INTERVAL_SETTING: NotYetWiredSetting = NotYetWiredSetting {
    id: "swarm-reconcile-interval",
    label: "Swarm board auto-reconcile interval",
    fixed_value: "10s",
    note: "Not yet wired - fixed at 10s",
};

/// Swarm resource poll cadence — port of `SWARM_RESOURCE_POLL_INTERVAL_SETTING`.
pub const SWARM_RESOURCE_POLL_INTERVAL_SETTING: NotYetWiredSetting = NotYetWiredSetting {
    id: "swarm-resource-poll-interval",
    label: "Swarm resource poll interval",
    fixed_value: "1.5s",
    note: "Not yet wired - fixed at 1.5s",
};

/// Terminal default shell — port of `TERMINAL_DEFAULT_SHELL_SETTING`.
pub const TERMINAL_DEFAULT_SHELL_SETTING: NotYetWiredSetting = NotYetWiredSetting {
    id: "terminal-default-shell",
    label: "Terminal default shell",
    fixed_value: "System default (backend-chosen)",
    note: "Not yet wired - backend picks the shell",
};

/// Terminal max scrollback — port of `TERMINAL_MAX_SCROLLBACK_SETTING`.
pub const TERMINAL_MAX_SCROLLBACK_SETTING: NotYetWiredSetting = NotYetWiredSetting {
    id: "terminal-max-scrollback",
    label: "Terminal max scrollback",
    fixed_value: "5000 lines",
    note: "Not yet wired - fixed at 5000 lines",
};

/// Terminal output-logging policy — port of `TERMINAL_OUTPUT_LOGGING_SETTING`.
pub const TERMINAL_OUTPUT_LOGGING_SETTING: NotYetWiredSetting = NotYetWiredSetting {
    id: "terminal-output-logging",
    label: "Terminal output logging policy",
    fixed_value: "Capture to Flight Recorder (redacted)",
    note: "Not yet wired - backend redacts + records captured output",
};

/// The app name shown in the About section. Port of `ABOUT_INFO.appName`.
pub const ABOUT_APP_NAME: &str = "Handshake";

/// The app version shown in the About section. UPGRADED from the React `ABOUT_INFO.version` ("n/a"):
/// the native shell reports the real Cargo package version (compile-time `CARGO_PKG_VERSION`), not a
/// placeholder, per the MT contract (AC11).
pub const ABOUT_VERSION: &str = env!("CARGO_PKG_VERSION");

// ===========================================================================
// Async transport seam (MT-009 pattern): a SYNCHRONOUS trait for unit-testing,
// with a reqwest implementation that bridges async onto the app's tokio runtime.
// ===========================================================================

#[derive(Debug)]
pub struct SettingsLoadDelivery {
    pub workspace_id: String,
    pub generation: u64,
    pub result: Result<Option<Value>, String>,
}

/// The async delivery cell a spawned settings-LOAD task writes into. Workspace/generation identity is
/// part of the producer payload so a late workspace-A result cannot be consumed by workspace B.
pub type SettingsLoadCell = Arc<Mutex<Option<SettingsLoadDelivery>>>;

#[derive(Debug)]
pub struct SettingsSaveDelivery {
    pub workspace_id: String,
    pub saved_state: WorkspaceSettingsState,
    pub result: Result<(), SettingsSaveError>,
}

/// The async delivery cell a spawned settings-SAVE task writes into. The exact saved snapshot lets a
/// completion clear only that version; edits made while the PUT was in flight remain queued.
pub type SettingsSaveCell = Arc<Mutex<Option<SettingsSaveDelivery>>>;

/// A transient settings-transport failure (network down, non-success status, parse error). Surfaced on
/// the dialog's status row so a save/load failure degrades visibly without a crash. Distinct from
/// "no settings stored yet" (which is `Ok(None)` on load).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsTransportError(pub String);

impl std::fmt::Display for SettingsTransportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone)]
pub enum SettingsSaveError {
    Transport(SettingsTransportError),
    ReloadRequired(String),
    Rejected(String),
}

impl std::fmt::Display for SettingsSaveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transport(error) => write!(f, "{error}"),
            Self::ReloadRequired(message) | Self::Rejected(message) => f.write_str(message),
        }
    }
}

/// The synchronous settings transport seam the app's background tasks drive. Synchronous so the
/// load/save bridge stays a pure, directly-unit-testable seam with a stub (no live server). The
/// production [`SettingsClient`] bridges this onto reqwest + the app's tokio runtime (HBR-QUIET: the
/// egui thread never calls these directly — the app spawns them off-thread).
pub trait SettingsTransport: Send + Sync {
    /// `GET /workspaces/{workspace_id}/settings` → the stored `settings_state` blob, or `None` when no
    /// settings have been saved yet (first run).
    fn load(&self, workspace_id: &str) -> Result<Option<Value>, SettingsTransportError>;

    /// `PUT /workspaces/{workspace_id}/settings` with `{ settings_state }` → the persisted blob.
    fn save(&self, workspace_id: &str, settings_state: Value)
        -> Result<(), SettingsTransportError>;

    fn save_attempt(&self, workspace_id: &str, settings_state: Value) -> Result<(), SettingsSaveError> {
        self.save(workspace_id, settings_state).map_err(SettingsSaveError::Transport)
    }
}

/// Production transport: the backend's SurrealDB-authoritative workspace-settings REST surface
/// (`GET`/`PUT /workspaces/:workspace_id/settings`), bridged onto the app's tokio runtime handle (the
/// MT-009 `WorkbenchLayoutClient` pattern). reqwest is async; this holds a runtime [`Handle`] and
/// bridges with `Handle::block_on` so the transport stays a synchronous seam, and the app calls it
/// ONLY from a short-lived tokio task off the egui UI thread.
///
/// [`Handle`]: tokio::runtime::Handle
#[derive(Clone)]
pub struct SettingsClient {
    client: reqwest::Client,
    base_url: String,
    runtime: tokio::runtime::Handle,
    authenticated_context: Option<std::sync::Arc<crate::local_account::AuthenticatedContext>>,
    revisions: Arc<Mutex<std::collections::BTreeMap<String, SettingsRevision>>>,
}

struct SettingsRevision {
    observed_generation: i64,
    pending: Option<SettingsWriteAttempt>,
}

#[derive(Clone)]
struct SettingsWriteAttempt {
    settings_state: Value,
    expected_generation: i64,
    idempotency_key: String,
}

impl SettingsClient {
    pub fn with_authenticated_context(
        mut self,
        context: Option<std::sync::Arc<crate::local_account::AuthenticatedContext>>,
    ) -> Self {
        self.authenticated_context = context;
        self.revisions = Arc::new(Mutex::new(std::collections::BTreeMap::new()));
        self
    }

    /// Build a client against `base_url` (e.g. [`crate::backend_client::BACKEND_BASE_URL`]) bridging
    /// onto `runtime`.
    pub fn new(base_url: impl Into<String>, runtime: tokio::runtime::Handle) -> Self {
        Self {
            client: crate::backend_client::shared_http_client(),
            base_url: base_url.into(),
            runtime,
            authenticated_context: None,
            revisions: Arc::new(Mutex::new(std::collections::BTreeMap::new())),
        }
    }

    /// The production client: the hardcoded backend base URL, bridging onto the app's runtime handle.
    pub fn production(runtime: tokio::runtime::Handle) -> Self {
        Self::new(crate::backend_client::BACKEND_BASE_URL, runtime)
    }

    fn settings_url(&self, workspace_id: &str) -> String {
        format!(
            "{}/workspaces/{}/settings",
            self.base_url,
            urlencode(workspace_id)
        )
    }
}

/// Minimal percent-encoding for a path segment (defensive: a stray space/slash cannot break the URL).
fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

impl SettingsTransport for SettingsClient {
    fn load(&self, workspace_id: &str) -> Result<Option<Value>, SettingsTransportError> {
        let url = self.settings_url(workspace_id);
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.block_on(async move {
            let response = crate::local_account::AuthenticatedRequest::new(
                client.clone(),
                account.clone(),
                client.get(&url).timeout(REQUEST_TIMEOUT),
            )
            .send()
            .await
            .map_err(SettingsTransportError)?;
            if !response.status().is_success() {
                return Err(SettingsTransportError(format!(
                    "GET settings non-success status {}", response.status()
                )));
            }
            let body: Value = response.json().await
                .map_err(|error| SettingsTransportError(error.to_string()))?;
            if !account.as_ref().is_some_and(|context| context.is_active()) {
                return Err(SettingsTransportError("Account session is no longer active".into()));
            }
            let generation = body.get("generation").and_then(Value::as_i64)
                .filter(|generation| *generation >= 0)
                .ok_or_else(|| SettingsTransportError("Settings response has no durable generation".into()))?;
            if body.get("workspace_id").and_then(Value::as_str) != Some(workspace_id) {
                return Err(SettingsTransportError("Settings response workspace mismatch".into()));
            }
            let state = body.get("settings_state").filter(|value| !value.is_null()).cloned();
            self.revisions.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).insert(
                workspace_id.to_owned(),
                SettingsRevision { observed_generation: generation, pending: None },
            );
            Ok(state)
        })
    }

    fn save(&self, workspace_id: &str, settings_state: Value) -> Result<(), SettingsTransportError> {
        self.save_attempt(workspace_id, settings_state)
            .map_err(|error| SettingsTransportError(error.to_string()))
    }

    fn save_attempt(&self, workspace_id: &str, settings_state: Value) -> Result<(), SettingsSaveError> {
        let attempt = {
            let mut revisions = self.revisions.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let revision = revisions.get_mut(workspace_id).ok_or_else(||
                SettingsSaveError::ReloadRequired("Load the current settings before saving".into()))?;
            match &revision.pending {
                Some(pending) if pending.settings_state == settings_state => pending.clone(),
                Some(_) => return Err(SettingsSaveError::ReloadRequired(
                    "Resolve the previous settings save before saving newer edits".into())),
                None => {
                    let attempt = SettingsWriteAttempt {
                        settings_state,
                        expected_generation: revision.observed_generation,
                        idempotency_key: uuid::Uuid::new_v4().to_string(),
                    };
                    revision.pending = Some(attempt.clone());
                    attempt
                }
            }
        };
        let url = self.settings_url(workspace_id);
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        self.runtime.block_on(async move {
            let request_body = serde_json::json!({
                "settings_state": attempt.settings_state.clone(),
                "expected_generation": attempt.expected_generation,
                "idempotency_key": attempt.idempotency_key.clone(),
            });
            let response = crate::local_account::AuthenticatedRequest::new(
                client.clone(),
                account.clone(),
                client.put(&url).timeout(REQUEST_TIMEOUT).json(&request_body),
            )
            .send()
            .await
            .map_err(|error| SettingsSaveError::Transport(SettingsTransportError(error)))?;
            let status = response.status();
            if status == reqwest::StatusCode::CONFLICT {
                self.revisions.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).remove(workspace_id);
                return Err(SettingsSaveError::ReloadRequired(
                    "Settings changed remotely; reload and merge before saving".into()));
            }
            if status == reqwest::StatusCode::BAD_REQUEST {
                if let Some(revision) = self.revisions.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).get_mut(workspace_id) {
                    revision.pending = None;
                }
                return Err(SettingsSaveError::Rejected("Settings save was rejected as invalid".into()));
            }
            if !status.is_success() {
                return Err(SettingsSaveError::Transport(SettingsTransportError(format!(
                    "PUT settings non-success status {status}"
                ))));
            }
            let body: Value = response.json().await
                .map_err(|error| SettingsSaveError::Transport(SettingsTransportError(error.to_string())))?;
            if !account.as_ref().is_some_and(|context| context.is_active()) {
                return Err(SettingsSaveError::Transport(SettingsTransportError(
                    "Account session is no longer active".into())));
            }
            let generation = body.get("generation").and_then(Value::as_i64)
                .filter(|generation| *generation > attempt.expected_generation);
            if body.get("workspace_id").and_then(Value::as_str) != Some(workspace_id)
                || body.get("settings_state") != Some(&attempt.settings_state)
                || generation.is_none()
                || !body.get("event_ledger_event_id").and_then(Value::as_str).is_some_and(|id| !id.is_empty())
            {
                self.revisions.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).remove(workspace_id);
                return Err(SettingsSaveError::ReloadRequired(
                    "Settings save readback changed; reload before retrying".into()));
            }
            if let Some(revision) = self.revisions.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).get_mut(workspace_id) {
                if revision.pending.as_ref().is_some_and(|pending| pending.idempotency_key == attempt.idempotency_key) {
                    revision.observed_generation = generation.expect("validated durable generation");
                    revision.pending = None;
                }
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Test 1 (contract): normalize_chord_input canonicalizes modifier names + order.
    #[test]
    fn normalize_chord_input_canonicalizes_modifiers_and_order() {
        assert_eq!(normalize_chord_input("Ctrl-Shift-P"), "Mod-Shift-p");
        assert_eq!(normalize_chord_input("Cmd-p"), "Mod-p");
        // Modifier order is normalized to Mod-Alt-Shift regardless of input order.
        assert_eq!(normalize_chord_input("Shift-Alt-Mod-k"), "Mod-Alt-Shift-k");
        // Command/Control/Meta all collapse to Mod; Option collapses to Alt.
        assert_eq!(normalize_chord_input("Command-Option-x"), "Mod-Alt-x");
        // A multi-char key (e.g. a named key) is NOT lowercased.
        assert_eq!(normalize_chord_input("Mod-Enter"), "Mod-Enter");
        // Blank / empty -> "".
        assert_eq!(normalize_chord_input(""), "");
        assert_eq!(normalize_chord_input("  -  "), "");
    }

    // Test 2 (contract): find_keybinding_conflicts returns a conflict when two actions share a chord.
    #[test]
    fn find_keybinding_conflicts_detects_shared_chord() {
        let mut settings = default_workspace_settings_state();
        // Defaults are distinct (Mod-p vs Mod-Shift-p) -> no conflict.
        assert!(find_keybinding_conflicts(&settings).is_empty());

        // Point both actions at the same chord -> one conflict naming both labels.
        settings.set_chord("app.quick_switcher.open", "Mod-Alt-p".to_owned());
        settings.set_chord("app.command_palette.open", "Mod-Alt-p".to_owned());
        let conflicts = find_keybinding_conflicts(&settings);
        assert_eq!(conflicts.len(), 1, "exactly one shared-chord conflict");
        assert_eq!(conflicts[0].chord, "Mod-Alt-p");
        assert_eq!(
            conflicts[0].action_labels,
            vec!["Quick Switcher".to_owned(), "Command Palette".to_owned()],
        );

        // The conflict label format ("A and B").
        assert_eq!(
            keybinding_label_for_conflict(&conflicts[0].action_labels),
            "Quick Switcher and Command Palette",
        );
        // Three-label format ("A, B and C").
        assert_eq!(
            keybinding_label_for_conflict(&["A".to_owned(), "B".to_owned(), "C".to_owned()]),
            "A, B and C",
        );
    }

    // Test 3 (contract): setting_matches_query matches the joined term list.
    #[test]
    fn setting_matches_query_matches_terms() {
        // Empty query matches everything.
        assert!(setting_matches_query("", &["anything"]));
        // Substring of a joined term matches.
        assert!(setting_matches_query(
            "theme",
            &["appearance", "theme", "dark"]
        ));
        assert!(setting_matches_query(
            "dar",
            &["appearance", "theme", "dark"]
        ));
        // A term not present does not match.
        assert!(!setting_matches_query(
            "terminal",
            &["appearance", "theme", "dark"]
        ));
        // Case-insensitive (caller lowercases the query; terms are lowercased here).
        assert!(setting_matches_query("view", &["View", "Mode", "NSFW"]));
    }

    // Red-team MC6: an empty / foreign backend response falls back to defaults (never empty chords).
    #[test]
    fn normalize_falls_back_on_empty_or_foreign_blob() {
        let fallback = default_workspace_settings_state();

        // Empty object (no schema_id) -> whole fallback.
        let got = normalize_workspace_settings_state(&serde_json::json!({}), &fallback);
        assert_eq!(got, fallback, "empty object falls back wholesale");

        // Non-object -> whole fallback.
        let got = normalize_workspace_settings_state(&serde_json::json!("nope"), &fallback);
        assert_eq!(got, fallback, "non-object falls back wholesale");

        // Foreign schema_id -> whole fallback.
        let got = normalize_workspace_settings_state(
            &serde_json::json!({ "schema_id": "something.else@1", "theme": "light" }),
            &fallback,
        );
        assert_eq!(got, fallback, "foreign schema_id falls back wholesale");

        // Right schema, but missing keybindings -> defaults kept (NOT empty chords).
        let got = normalize_workspace_settings_state(
            &serde_json::json!({ "schema_id": WORKSPACE_SETTINGS_SCHEMA_ID, "theme": "light" }),
            &fallback,
        );
        assert_eq!(got.theme, WorkspaceTheme::Light, "valid theme parsed");
        assert_eq!(
            got.chord_for("app.quick_switcher.open"),
            Some("Mod-p"),
            "missing keybinding falls back to default, never empty"
        );
        assert_eq!(
            got.chord_for("app.command_palette.open"),
            Some("Mod-Shift-p"),
        );
    }

    #[test]
    fn a_save_keeps_the_limits_and_the_keys_this_build_does_not_edit() {
        let fallback = default_workspace_settings_state();
        let stored = serde_json::json!({
            "schema_id": WORKSPACE_SETTINGS_SCHEMA_ID,
            "later_feature": { "on": true },
            "custom_theme_tokens": { "accent": "#ff8800" },
            "settings": { "swarm_max_total_tokens": 5000, "later_choice": "x" },
        });
        let mut state = normalize_workspace_settings_state(&stored, &fallback);
        state.theme = WorkspaceTheme::Light;
        let saved = state.to_settings_state();
        assert_eq!(saved["theme"], "light");
        assert_eq!(saved["later_feature"], stored["later_feature"]);
        assert_eq!(saved["custom_theme_tokens"], stored["custom_theme_tokens"]);
        assert_eq!(saved["settings"]["later_choice"], "x");
        assert_eq!(saved["settings"]["swarm_max_total_tokens"], 5000);

        // A change made while the settings were still loading keeps what the store holds.
        let mut early = fallback.clone();
        early.theme = WorkspaceTheme::Light;
        let merged = merge_loaded_settings_preserving_local_changes(&stored, &fallback, &early);
        assert_eq!(merged.to_settings_state()["settings"]["swarm_max_total_tokens"], 5000);

        state.set_swarm_limit("swarm_max_total_tokens", None);
        let merged = merge_loaded_settings_preserving_local_changes(&stored, &fallback, &state);
        assert_eq!(merged.swarm_limit_value("swarm_max_total_tokens"), None);
    }

    #[test]
    fn a_limit_field_takes_only_a_number_above_zero_or_nothing() {
        let memory = &SWARM_LIMITS[0];
        let tokens = &SWARM_LIMITS[1];
        assert_eq!(memory.parse(" "), Ok(None));
        assert_eq!(memory.parse("2.5"), Ok(Some(5 << 29)));
        assert_eq!(memory.shown(Some(&Value::from(5_u64 << 29))), "2.5");
        for nonsense in ["0", "-1", "lots", "1e9", "1.2.3", "."] {
            assert!(memory.parse(nonsense).is_err(), "{nonsense}");
        }
        assert!(tokens.parse("1.5").is_err());
        assert_eq!(tokens.parse("5000"), Ok(Some(5000)));
    }

    #[test]
    fn round_trips_through_settings_state_json() {
        let mut settings = default_workspace_settings_state();
        settings.theme = WorkspaceTheme::Light;
        settings.view_mode = SettingsViewMode::Sfw;
        settings.swarm_board_default_open = true;
        settings.set_chord("app.quick_switcher.open", "Mod-Alt-q".to_owned());

        let json = settings.to_settings_state();
        let back = normalize_workspace_settings_state(&json, &default_workspace_settings_state());
        assert_eq!(
            back, settings,
            "settings round-trip through the backend JSON shape"
        );
    }

    #[test]
    fn theme_maps_to_and_from_hs_theme() {
        assert_eq!(WorkspaceTheme::Dark.to_hs_theme(), HsTheme::Dark);
        assert_eq!(WorkspaceTheme::Light.to_hs_theme(), HsTheme::Light);
        assert_eq!(
            WorkspaceTheme::from_hs_theme(HsTheme::Dark),
            WorkspaceTheme::Dark
        );
        assert_eq!(
            WorkspaceTheme::from_hs_theme(HsTheme::Light),
            WorkspaceTheme::Light
        );
    }

    #[test]
    fn about_version_is_real_cargo_version_not_placeholder() {
        // AC11: the About version is the real package version, never the React "n/a" placeholder.
        assert_ne!(ABOUT_VERSION, "n/a");
        assert_eq!(ABOUT_VERSION, env!("CARGO_PKG_VERSION"));
        assert_eq!(ABOUT_APP_NAME, "Handshake");
    }

    // ── MT-072 editor settings serde round-trip + legacy compat (AC-001/002/006/009) ─────────────────

    /// AC-001 (shape side): editor prefs + syntax palette + editor keybindings round-trip through the
    /// SAME `to_settings_state` / `normalize_workspace_settings_state` path the existing PUT/GET uses.
    #[test]
    fn editor_settings_round_trip_through_settings_state_json() {
        let mut settings = default_workspace_settings_state();
        settings.editor_prefs = EditorPrefs {
            editor_font_size: 17.5,
            tab_size: 8,
            insert_spaces: false,
            word_wrap: WordWrapMode::BoundedColumn(100),
            render_whitespace: RenderWhitespaceMode::All,
            // MT-035: flip the visibility toggles off so the round-trip proves the new fields serialize.
            minimap_enabled: false,
            sticky_scroll: false,
            line_numbers: false,
            // MT-035 wave-7: non-default values so the round-trip proves the new fields serialize too.
            line_height: 1.5,
            bracket_matching: false,
            indent_guides: false,
            reading_mode_default: true,
        };
        settings.syntax_palette = SyntaxPalette {
            mode: SyntaxPaletteMode::Custom,
            custom: std::collections::HashMap::from([("keyword".to_owned(), [10, 20, 30, 255])]),
        };
        settings.set_editor_chord("code.open_find", "Mod+Alt+F".to_owned());
        settings.set_editor_chord("rich.toggle_bold", "Mod+Shift+B".to_owned());

        let json = settings.to_settings_state();
        let back = normalize_workspace_settings_state(&json, &default_workspace_settings_state());
        assert_eq!(
            back, settings,
            "editor settings round-trip through the backend JSON shape"
        );

        // The new fields are NEW TOP-LEVEL keys (NOT inside the backend-validated `keybindings` map).
        let obj = json.as_object().unwrap();
        assert!(
            obj.contains_key("editor_prefs"),
            "editor_prefs is a top-level key"
        );
        assert!(
            obj.contains_key("syntax_palette"),
            "syntax_palette is a top-level key"
        );
        assert!(
            obj.contains_key("editor_keybindings"),
            "editor_keybindings is a top-level key"
        );
        // RISK-001 guard: the editor bindings did NOT leak into the backend-validated `keybindings` map.
        let kb = obj.get("keybindings").and_then(Value::as_object).unwrap();
        assert!(
            kb.keys()
                .all(|k| k == "app.quick_switcher.open" || k == "app.command_palette.open"),
            "the WP-011 keybindings map keeps ONLY the two app actions the backend allows (RISK-001); \
             editor bindings live in the separate editor_keybindings list, got {:?}",
            kb.keys().collect::<Vec<_>>()
        );
    }

    #[test]
    fn retried_load_preserves_local_editor_edit_and_accepts_unrelated_remote_values() {
        let baseline = default_workspace_settings_state();
        let mut local = baseline.clone();
        local.editor_prefs.editor_font_size = 21.0;

        let mut remote = baseline.clone();
        remote.view_mode = SettingsViewMode::Sfw;
        remote.editor_prefs.tab_size = 8;
        let merged = merge_loaded_settings_preserving_local_changes(
            &remote.to_settings_state(),
            &baseline,
            &local,
        );

        assert_eq!(merged.editor_prefs.editor_font_size, 21.0);
        assert_eq!(merged.editor_prefs.tab_size, 8);
        assert_eq!(merged.view_mode, SettingsViewMode::Sfw);
    }

    #[test]
    fn reloaded_settings_keep_local_palette_deletion_and_unrelated_remote_changes() {
        let mut baseline = default_workspace_settings_state();
        baseline.syntax_palette.mode = SyntaxPaletteMode::Custom;
        baseline.syntax_palette.set_custom("keyword", [1, 2, 3, 255]);
        baseline.syntax_palette.set_custom("string", [4, 5, 6, 255]);
        let mut local = baseline.clone();
        local.syntax_palette.custom.remove("keyword");
        let mut remote = baseline.clone();
        remote.syntax_palette.set_custom("keyword", [20, 30, 40, 255]);
        remote.syntax_palette.set_custom("string", [50, 60, 70, 255]);
        remote.syntax_palette.set_custom("comment", [80, 90, 100, 255]);
        remote.swarm_board_default_open = true;

        let merged = merge_loaded_settings_preserving_local_changes(
            &remote.to_settings_state(), &baseline, &local,
        );

        assert_eq!(merged.syntax_palette.custom_for("keyword"), None);
        assert_eq!(merged.syntax_palette.custom_for("string"), Some([50, 60, 70, 255]));
        assert_eq!(merged.syntax_palette.custom_for("comment"), Some([80, 90, 100, 255]));
        assert!(merged.swarm_board_default_open);
    }

    /// AC-002: `editor_font_size` is a SEPARATE field from the chrome/UI appearance — it lives ONLY under
    /// `editor_prefs`, and mutating it does not touch the theme (the chrome appearance field). The
    /// serialized payload proves the two are distinct keys.
    #[test]
    fn editor_font_size_is_separate_from_chrome_appearance() {
        let mut settings = default_workspace_settings_state();
        let theme_before = settings.theme;
        settings.editor_prefs.editor_font_size = 28.0;

        // Mutating editor font size left the chrome theme untouched.
        assert_eq!(
            settings.theme, theme_before,
            "editor font size change must not alter chrome theme"
        );

        let json = settings.to_settings_state();
        let obj = json.as_object().unwrap();
        // editor_font_size is under editor_prefs, NOT a top-level theme/appearance key.
        let editor_prefs = obj.get("editor_prefs").and_then(Value::as_object).unwrap();
        assert!(editor_prefs.contains_key("editor_font_size"));
        // The top-level appearance key (`theme`) carries NO font size — they are distinct surfaces.
        assert!(
            !obj.contains_key("editor_font_size"),
            "editor font size is NOT a top-level chrome key"
        );
        assert!(
            obj.contains_key("theme"),
            "chrome appearance (theme) is its own top-level key"
        );
    }

    /// AC-006: a legacy WP-011-era settings document WITHOUT any of the new keys deserializes cleanly to
    /// the defaults (the manual-normalize analogue of #[serde(default)] — absent => fallback per field).
    #[test]
    fn legacy_settings_doc_without_editor_fields_deserializes_to_defaults() {
        // A WP-011-era blob: valid schema_id + theme + keybindings + settings, but NO editor_prefs /
        // syntax_palette / editor_keybindings keys at all (exactly what a pre-MT-072 stored record holds).
        let legacy = serde_json::json!({
            "schema_id": WORKSPACE_SETTINGS_SCHEMA_ID,
            "theme": "dark",
            "custom_theme_tokens": {},
            "keybindings": {
                "app.quick_switcher.open": "Mod-p",
                "app.command_palette.open": "Mod-Shift-p",
            },
            "settings": { "view_mode": "NSFW", "swarm_board_default_open": false },
        });
        let fallback = default_workspace_settings_state();
        let got = normalize_workspace_settings_state(&legacy, &fallback);

        // It deserialized without error and the new fields are the DEFAULTS (no panic, no missing key).
        assert_eq!(
            got.editor_prefs,
            EditorPrefs::default(),
            "legacy doc -> default editor prefs"
        );
        assert_eq!(
            got.syntax_palette,
            SyntaxPalette::default(),
            "legacy doc -> default syntax palette"
        );
        assert!(
            got.editor_keybindings.is_empty(),
            "legacy doc -> no editor keybinding overrides"
        );
        // And the existing fields still parsed correctly.
        assert_eq!(got.theme, WorkspaceTheme::Dark);
        assert_eq!(got.chord_for("app.quick_switcher.open"), Some("Mod-p"));
    }

    /// A stored value out of the clamp ranges is clamped on load (a hand-edited SurrealDB record cannot
    /// smuggle an invalid font size / tab size into the live editor).
    #[test]
    fn out_of_range_stored_editor_prefs_are_clamped_on_load() {
        let blob = serde_json::json!({
            "editor_font_size": 999.0,
            "tab_size": 99,
            "insert_spaces": true,
            "word_wrap": "off",
            "render_whitespace": "none",
        });
        let got = EditorPrefs::from_json(Some(&blob), &EditorPrefs::default());
        assert_eq!(
            got.editor_font_size,
            *EDITOR_FONT_SIZE_RANGE.end(),
            "font size clamped to max"
        );
        assert_eq!(
            got.tab_size,
            *TAB_SIZE_RANGE.end(),
            "tab size clamped to max"
        );
    }

    /// `WordWrapMode::BoundedColumn` round-trips its column through JSON.
    #[test]
    fn word_wrap_bounded_column_round_trips() {
        for mode in [
            WordWrapMode::Off,
            WordWrapMode::On,
            WordWrapMode::BoundedColumn(72),
        ] {
            let j = mode.to_json();
            assert_eq!(
                WordWrapMode::from_json(&j),
                Some(mode),
                "wrap mode {mode:?} round-trips"
            );
        }
    }

    /// The editor keybinding override is custom-if-present-else-default (AC-005 resolution).
    #[test]
    fn editor_chord_override_is_custom_if_present_else_none() {
        let mut settings = default_workspace_settings_state();
        assert_eq!(
            settings.editor_chord_override("code.open_find"),
            None,
            "no override => None (default)"
        );
        settings.set_editor_chord("code.open_find", "Mod+Alt+F".to_owned());
        assert_eq!(
            settings.editor_chord_override("code.open_find"),
            Some("Mod+Alt+F")
        );
        assert!(
            settings.clear_editor_chord("code.open_find"),
            "clear removes the override"
        );
        assert_eq!(
            settings.editor_chord_override("code.open_find"),
            None,
            "cleared => back to default"
        );
    }
}

#[cfg(test)]
mod motion_preference_tests {
    use super::*;

    #[test]
    fn reduce_motion_round_trips_and_retains_local_edits_during_load() {
        let baseline = default_workspace_settings_state();
        assert!(!baseline.reduce_motion);
        let mut local = baseline.clone();
        local.reduce_motion = true;
        let stored = local.to_settings_state();
        assert!(normalize_workspace_settings_state(&stored, &baseline).reduce_motion);
        let mut remote = baseline.clone();
        remote.theme = WorkspaceTheme::Light;
        let merged = merge_loaded_settings_preserving_local_changes(
            &remote.to_settings_state(), &baseline, &local,
        );
        assert!(merged.reduce_motion);
        assert_eq!(merged.theme, WorkspaceTheme::Light);
    }

    #[test]
    fn reduce_motion_missing_or_invalid_uses_fallback_but_false_is_valid() {
        let mut fallback = default_workspace_settings_state();
        fallback.reduce_motion = true;
        let mut stored = fallback.to_settings_state();
        stored["settings"].as_object_mut().unwrap().remove("reduce_motion");
        assert!(normalize_workspace_settings_state(&stored, &fallback).reduce_motion);
        stored["settings"]["reduce_motion"] = serde_json::json!("false");
        assert!(normalize_workspace_settings_state(&stored, &fallback).reduce_motion);
        stored["settings"]["reduce_motion"] = serde_json::json!(false);
        assert!(!normalize_workspace_settings_state(&stored, &fallback).reduce_motion);
    }
}
