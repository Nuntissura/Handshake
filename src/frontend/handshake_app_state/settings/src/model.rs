//! The settings of one workspace: their values, defaults and stored form, the app's key bindings, and what belongs to
//! showing them. The stored form is one document at the backend; the editor preferences in it have records of their own,
//! see [`crate::preferences`].

use serde_json::Value;

/// Schema id stamped into every persisted settings blob, mirroring the React
/// `WORKSPACE_SETTINGS_SCHEMA_ID`. A blob whose `schema_id` differs is treated as foreign and the
/// fallback ([`default_workspace_settings_state`]) is used on load (red-team R6 / MC6).
pub const WORKSPACE_SETTINGS_SCHEMA_ID: &str = "hsk.workspace_settings_state@1";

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
}

/// The persisted content-presentation mode. Mirrors the React `ViewMode` (`"NSFW" | "SFW"`). Kept as
/// a distinct persisted enum of its own; the host maps it to what it shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsViewMode {
    /// Adult content surfaces shown (the production default).
    Nsfw,
    /// Adult content surfaces hidden.
    Sfw,
}

impl SettingsViewMode {
    /// The other mode: the View Mode menu and its command toggle between the two.
    pub fn toggled(self) -> Self {
        match self {
            SettingsViewMode::Nsfw => SettingsViewMode::Sfw,
            SettingsViewMode::Sfw => SettingsViewMode::Nsfw,
        }
    }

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
        id: crate::shortcut::QUICK_SWITCHER,
        label: "Quick Switcher",
        description: "Open the workspace-wide quick switcher.",
        default_chord: "Mod-p",
        keywords: &["quick", "switcher", "open", "workspace", "search"],
    },
    AppKeybindingAction {
        id: crate::shortcut::COMMAND_PALETTE,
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

// The editor settings. The backend keeps the document as it is, with keys it does not know. The shared `keybindings`
// map may hold only the keys of the app itself, so the editors' own key bindings are a list beside it.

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
    /// show the code editor minimap. Default `true` (the minimap was always on).
    pub minimap_enabled: bool,
    /// show the code editor sticky-scroll pinned-header band. Default `true`.
    pub sticky_scroll: bool,
    /// show the code editor gutter line numbers. Default `true`.
    pub line_numbers: bool,
    /// the row-height MULTIPLIER applied to the code editor's measured line
    /// height (clamped to [`EDITOR_LINE_HEIGHT_RANGE`]). `1.0` = single-spaced (default); larger values
    /// space lines further apart. Threaded live to `CodeEditorPanel::set_line_height`.
    pub line_height: f32,
    /// highlight the bracket matching the one the caret is on/next to.
    /// Default `true` (the matching-bracket highlight was always on before this toggle existed). Threaded
    /// live to `CodeEditorPanel::set_bracket_matching_enabled`.
    pub bracket_matching: bool,
    /// draw vertical indent-guide lines at each indent level in the code
    /// editor body. Default `true` (indent guides were always on before this toggle existed). Threaded
    /// live to `CodeEditorPanel::set_indent_guides_enabled`.
    pub indent_guides: bool,
    /// seed a freshly-opened rich document into Reading (read-only) view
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

/// the inclusive editor line-height MULTIPLIER clamp range. `1.0` is the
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

/// The stable string key for a highlight scope used in the persisted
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
    /// The person's own shortcuts as the text of `keybindings.json`. Empty until the first change in the list of
    /// shortcuts; until then `keybindings` and `editor_keybindings` count.
    pub shortcuts: String,
    /// The id of the page that opens at the start. Empty until it is chosen; until then the three switches count.
    pub start_page: String,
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

    /// the custom editor-keybinding override for `action_id`, if the user has set one. `None`
    /// means "use the action's built-in default" (default-vs-custom resolution — AC-005).
    pub fn editor_chord_override(&self, action_id: &str) -> Option<&str> {
        self.editor_keybindings
            .iter()
            .find(|b| b.action_id == action_id)
            .map(|b| b.chord.as_str())
    }

    /// set (or replace) the editor-keybinding override for `action_id`. Writes into the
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

    /// remove the editor-keybinding override for `action_id` (revert to the built-in default).
    /// Returns `true` if an override was removed.
    pub fn clear_editor_chord(&mut self, action_id: &str) -> bool {
        let before = self.editor_keybindings.len();
        self.editor_keybindings.retain(|b| b.action_id != action_id);
        self.editor_keybindings.len() != before
    }

    /// drop every editor-keybinding override. Used when
    /// [`crate::preferences::apply_projection`] hydrates the override map from the canonical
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
        // editor keybinding overrides emit as a separate top-level array (NOT into the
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
                "start_page": self.start_page,
            },
            // MT-072 NEW top-level keys (the backend stores settings_state as an opaque JSON object and
            // does NOT reject unknown top-level keys — verified read-only against the backend validator).
            "editor_prefs": self.editor_prefs.to_json(),
            "syntax_palette": self.syntax_palette.to_json(),
            "editor_keybindings": Value::Array(editor_keybindings),
            "shortcuts": self.shortcuts,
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
        shortcuts: String::new(),
        start_page: String::new(),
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

fn text_or(value: Option<&Value>, fallback: &str) -> String {
    value.and_then(Value::as_str).unwrap_or(fallback).to_owned()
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
        .map(|value| action_port::clamp_admission_budget(usize::try_from(value).unwrap_or(usize::MAX)))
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

    // the three new top-level keys parse with a per-field fallback so a WP-011-era stored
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
        shortcuts: text_or(obj.get("shortcuts"), &fallback.shortcuts),
        start_page: text_or(raw_settings.and_then(|m| m.get("start_page")), &fallback.start_page),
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
