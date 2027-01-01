//! The editor preferences: each has its own record at the backend, with a stable id, a source and a revision. This maps
//! them to the values in the settings and back.

use std::collections::HashMap;

use serde::Deserialize;
use serde_json::{json, Value};

use crate::model::{
    EditorPrefs, RenderWhitespaceMode, SyntaxPalette, SyntaxPaletteMode, WordWrapMode,
    WorkspaceSettingsState, EDITOR_FONT_SIZE_RANGE, EDITOR_LINE_HEIGHT_RANGE, SYNTAX_SCOPE_KEYS,
    TAB_SIZE_RANGE,
};

// ── Stable editor preference ids (SET-REC-004) — MUST mirror the backend registry ─────────────────
// Source of truth: src/backend/handshake_core/src/preferences/mod.rs (PREF_EDITOR_* consts). Cited by
// the dialog, the mapping below, the AccessKit ids, the UserManual, tests, and audits.

/// Editor text point size (distinct from chrome font — AC-002). `float`, 6.0..=48.0.
pub const PREF_EDITOR_FONT_SIZE: &str = "view-defaults.editor.font-size";
/// Columns per tab. `int`, 1..=16.
pub const PREF_EDITOR_TAB_SIZE: &str = "view-defaults.editor.tab-size";
/// Tabs-vs-spaces toggle. `bool`.
pub const PREF_EDITOR_INSERT_SPACES: &str = "view-defaults.editor.insert-spaces";
/// Word-wrap mode. `enum` off | on | bounded.
pub const PREF_EDITOR_WORD_WRAP: &str = "view-defaults.editor.word-wrap";
/// Bounded word-wrap column (used when word-wrap = bounded). `int`, 20..=400.
pub const PREF_EDITOR_WORD_WRAP_COLUMN: &str = "view-defaults.editor.word-wrap-column";
/// Whitespace rendering mode. `enum` none | boundary | all.
pub const PREF_EDITOR_RENDER_WHITESPACE: &str = "view-defaults.editor.render-whitespace";
/// Minimap visibility. `bool`.
pub const PREF_EDITOR_MINIMAP_ENABLED: &str = "view-defaults.editor.minimap-enabled";
/// Sticky-scroll band visibility. `bool`.
pub const PREF_EDITOR_STICKY_SCROLL: &str = "view-defaults.editor.sticky-scroll";
/// Gutter line-number visibility. `bool`.
pub const PREF_EDITOR_LINE_NUMBERS: &str = "view-defaults.editor.line-numbers";
/// Editor line-height multiplier. `float`, 1.0..=2.0.
pub const PREF_EDITOR_LINE_HEIGHT: &str = "view-defaults.editor.line-height";
/// Matching-bracket highlight. `bool`.
pub const PREF_EDITOR_BRACKET_MATCHING: &str = "view-defaults.editor.bracket-matching";
/// Indent-guide lines. `bool`.
pub const PREF_EDITOR_INDENT_GUIDES: &str = "view-defaults.editor.indent-guides";
/// Open rich documents in Reading view by default. `bool`.
pub const PREF_EDITOR_READING_MODE_DEFAULT: &str = "view-defaults.editor.reading-mode-default";
/// Syntax palette mode. `enum` muted | standard | custom.
pub const PREF_EDITOR_SYNTAX_PALETTE_MODE: &str = "view-defaults.editor.syntax-palette-mode";
/// Custom per-scope syntax colors. `json-object` { scope: [r,g,b,a] }.
pub const PREF_EDITOR_SYNTAX_CUSTOM_COLORS: &str = "view-defaults.editor.syntax-custom-colors";
/// Editor keybinding overrides. `json-object` { action_id: chord }.
pub const PREF_EDITOR_KEYBINDING_OVERRIDES: &str = "view-defaults.editor.keybinding-overrides";

// ── Wire shapes (subset of the backend JSON the frontend consumes) ────────────────────────────────

/// A structured validation failure surfaced to the UI (SET-REC-002). Mirrors the backend
/// `PreferenceValidationError` JSON `{ preference_id, code, message }`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct PreferenceValidationError {
    /// The preference id that failed validation.
    pub preference_id: String,
    /// A stable machine code for the failure class (e.g. `out_of_range`, `unknown_enum_member`).
    pub code: String,
    /// A human-readable explanation naming the constraint and the offending value.
    pub message: String,
}

/// A resolved preference record returned by GET/PUT/reset (the fields the frontend reads).
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct PreferenceRecord {
    /// Stable `<namespace>.<key>` id.
    pub preference_id: String,
    /// The typed current value.
    pub value: Value,
    /// The registry default value.
    #[serde(default)]
    pub default_value: Value,
    /// Provenance of the current value (`default` | `operator` | ...).
    #[serde(default)]
    pub source: String,
    /// Monotonically increasing per (preference_id, scope). 0 = resolved to default (never set).
    #[serde(default)]
    pub revision: i64,
}

/// A redacted projection row (SET-PROJ-002 — the read-only view the dialog hydrates from).
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct PreferenceProjectionRow {
    /// Stable id.
    pub preference_id: String,
    /// Effective value (redacted for non-public records; all editor prefs are public).
    pub value: Value,
    /// Registry default.
    #[serde(default)]
    pub default_value: Value,
    /// Provenance.
    #[serde(default)]
    pub source: String,
    /// Current revision.
    #[serde(default)]
    pub revision: i64,
}

/// A preference transport failure, kept typed so the UI can distinguish a structured validation
/// rejection (operator's value was bad) from an unreachable backend (degrade visibly, no freeze).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreferenceError {
    /// The backend rejected the value with a structured 400 (SET-REC-002). Surface `message` inline.
    Validation(PreferenceValidationError),
    /// The preference id is not a defined editor preference (404) — a programming error, not operator.
    UnknownPreference(String),
    /// The backend is unreachable, returned a non-success status, or the body failed to parse. The UI
    /// keeps the optimistic local value and shows a retryable error (graceful degradation).
    Unavailable(String),
}

impl std::fmt::Display for PreferenceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PreferenceError::Validation(err) => {
                write!(f, "{}: {}", err.preference_id, err.message)
            }
            PreferenceError::UnknownPreference(id) => {
                write!(f, "unknown preference '{id}'")
            }
            PreferenceError::Unavailable(msg) => {
                write!(f, "settings backend unavailable: {msg}")
            }
        }
    }
}

impl std::error::Error for PreferenceError {}

/// What to do with an editor preference. The edit itself is in the settings at once; this waits for its turn.
#[derive(Debug, Clone, PartialEq)]
pub enum PreferenceWriteKind {
    /// `PUT` a typed value for `preference_id` (SET-REC-002).
    Set {
        /// The stable `view-defaults.editor.*` id.
        preference_id: String,
        /// The typed JSON value (already mapped to the backend encoding).
        value: Value,
    },
    /// `POST .../reset` `preference_id` back to its registry default (SET-UI-002).
    Reset {
        /// The stable id to reset.
        preference_id: String,
    },
    /// `GET` the projection and hydrate the render-layer settings from canonical state (SET-REC-003).
    Hydrate,
}

/// A queued write bound to the workspace it applies to (the binding may change between enqueue + flush).
#[derive(Debug, Clone, PartialEq)]
pub struct PreferenceWrite {
    /// The workspace whose preferences this write targets.
    pub workspace_id: String,
    /// What to do.
    pub kind: PreferenceWriteKind,
}

/// The resolved `source` + `revision` of each editor preference, projected from the canonical
/// PreferenceRecord surface (`GET /workspaces/:id/preferences`).
///
/// This is a READ-ONLY display projection: it never becomes a second settings authority. When a
/// preference has not been resolved yet (no projection has landed for this workspace), the chip says so
/// honestly rather than implying a revision the client has not actually read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EditorPreferenceProvenance {
    by_id: std::collections::BTreeMap<String, (String, i64)>,
}

impl EditorPreferenceProvenance {
    /// Build the provenance projection from a resolved preference projection.
    pub fn from_projection(rows: &[PreferenceProjectionRow]) -> Self {
        Self {
            by_id: rows
                .iter()
                .map(|row| {
                    (
                        row.preference_id.clone(),
                        (row.source.clone(), row.revision),
                    )
                })
                .collect(),
        }
    }

    /// Record the provenance a single set/reset response reported, so a just-changed control shows its
    /// new revision without waiting for the next full projection.
    pub fn record(&mut self, preference_id: &str, source: &str, revision: i64) {
        self.by_id
            .insert(preference_id.to_owned(), (source.to_owned(), revision));
    }

    /// `(source, revision)` for `preference_id`, if a canonical projection/record has been resolved.
    pub fn get(&self, preference_id: &str) -> Option<(&str, i64)> {
        self.by_id
            .get(preference_id)
            .map(|(source, revision)| (source.as_str(), *revision))
    }

    /// The operator-facing chip text for `preference_id`.
    pub fn chip_text(&self, preference_id: &str) -> String {
        match self.get(preference_id) {
            Some(("default", revision)) => {
                format!("default · rev {revision}")
            }
            Some((source, revision)) => format!("custom ({source}) · rev {revision}"),
            None => "not resolved yet".to_owned(),
        }
    }

    /// True when nothing has been resolved yet (the honest "no projection read" state).
    pub fn is_empty(&self) -> bool {
        self.by_id.is_empty()
    }
}

// ── Mapping: render-layer editor types <-> stable per-id preference values ─────────────────────────

/// The full canonical (preference_id → value) set for the scalar editor prefs. Value encodings MUST
/// satisfy the backend registry constraints (`crate::preferences::editor_preference_registry`):
/// * `word_wrap` splits into the `word-wrap` enum + a separate `word-wrap-column` int (the backend
///   models the column as its own preference; a `BoundedColumn(n)` therefore writes BOTH ids).
pub fn editor_prefs_value_map(prefs: &EditorPrefs) -> Vec<(&'static str, Value)> {
    let (wrap_mode, wrap_col): (&str, Option<u16>) = match prefs.word_wrap {
        WordWrapMode::Off => ("off", None),
        WordWrapMode::On => ("on", None),
        WordWrapMode::BoundedColumn(n) => ("bounded", Some(n)),
    };
    let mut out = vec![
        (PREF_EDITOR_FONT_SIZE, json!(prefs.editor_font_size)),
        (PREF_EDITOR_TAB_SIZE, json!(prefs.tab_size)),
        (PREF_EDITOR_INSERT_SPACES, json!(prefs.insert_spaces)),
        (PREF_EDITOR_WORD_WRAP, json!(wrap_mode)),
        (
            PREF_EDITOR_RENDER_WHITESPACE,
            json!(prefs.render_whitespace.as_str()),
        ),
        (PREF_EDITOR_MINIMAP_ENABLED, json!(prefs.minimap_enabled)),
        (PREF_EDITOR_STICKY_SCROLL, json!(prefs.sticky_scroll)),
        (PREF_EDITOR_LINE_NUMBERS, json!(prefs.line_numbers)),
        (PREF_EDITOR_LINE_HEIGHT, json!(prefs.line_height)),
        (PREF_EDITOR_BRACKET_MATCHING, json!(prefs.bracket_matching)),
        (PREF_EDITOR_INDENT_GUIDES, json!(prefs.indent_guides)),
        (
            PREF_EDITOR_READING_MODE_DEFAULT,
            json!(prefs.reading_mode_default),
        ),
    ];
    if let Some(n) = wrap_col {
        out.push((PREF_EDITOR_WORD_WRAP_COLUMN, json!(n)));
    }
    out
}

/// The (preference_id → value) set for the syntax palette: mode + the custom color map.
pub fn syntax_palette_value_map(palette: &SyntaxPalette) -> Vec<(&'static str, Value)> {
    let mut custom = serde_json::Map::new();
    for key in SYNTAX_SCOPE_KEYS {
        if let Some(rgba) = palette.custom_for(key) {
            custom.insert(
                (*key).to_owned(),
                Value::Array(rgba.iter().map(|c| Value::from(*c)).collect()),
            );
        }
    }
    vec![
        (
            PREF_EDITOR_SYNTAX_PALETTE_MODE,
            json!(palette.mode.as_str()),
        ),
        (PREF_EDITOR_SYNTAX_CUSTOM_COLORS, Value::Object(custom)),
    ]
}

/// The keybinding-overrides preference value: the `{ action_id: chord }` map the editor keybinding
/// table maintains (the SEPARATE editor override store, keyed by action id).
pub fn keybinding_overrides_value(settings: &WorkspaceSettingsState) -> Value {
    let mut map = serde_json::Map::new();
    for binding in &settings.editor_keybindings {
        map.insert(binding.action_id.clone(), json!(binding.chord));
    }
    Value::Object(map)
}

/// The writes that changed between `prev` and `next` scalar editor prefs — only the differing ids, so a
/// single control edit produces a single (or, for a bounded-wrap change, at most two) targeted PUT.
pub fn changed_editor_pref_writes(
    prev: &EditorPrefs,
    next: &EditorPrefs,
) -> Vec<(&'static str, Value)> {
    let before: HashMap<&'static str, Value> = editor_prefs_value_map(prev).into_iter().collect();
    editor_prefs_value_map(next)
        .into_iter()
        .filter(|(id, value)| before.get(id) != Some(value))
        .collect()
}

/// The writes that changed between `prev` and `next` syntax palettes (mode and/or custom map).
pub fn changed_syntax_palette_writes(
    prev: &SyntaxPalette,
    next: &SyntaxPalette,
) -> Vec<(&'static str, Value)> {
    let before: HashMap<&'static str, Value> = syntax_palette_value_map(prev).into_iter().collect();
    syntax_palette_value_map(next)
        .into_iter()
        .filter(|(id, value)| before.get(id) != Some(value))
        .collect()
}

/// Apply a projection (the resolved effective values) back onto the render-layer settings so the dialog
/// and live editors show the SurrealDB-authoritative values (SET-REC-003: unset → registry default).
/// Unknown / malformed rows are skipped defensively (the loader also clamps numeric ranges so a
/// hand-edited out-of-range row cannot smuggle an invalid value into the live editor).
pub fn apply_projection(rows: &[PreferenceProjectionRow], settings: &mut WorkspaceSettingsState) {
    let by_id: HashMap<&str, &Value> = rows
        .iter()
        .map(|row| (row.preference_id.as_str(), &row.value))
        .collect();

    let prefs = &mut settings.editor_prefs;
    if let Some(v) = by_id.get(PREF_EDITOR_FONT_SIZE).and_then(|v| v.as_f64()) {
        prefs.editor_font_size = (v as f32).clamp(
            *EDITOR_FONT_SIZE_RANGE.start(),
            *EDITOR_FONT_SIZE_RANGE.end(),
        );
    }
    if let Some(v) = by_id.get(PREF_EDITOR_TAB_SIZE).and_then(|v| v.as_u64()) {
        prefs.tab_size = (v as u8).clamp(*TAB_SIZE_RANGE.start(), *TAB_SIZE_RANGE.end());
    }
    if let Some(v) = by_id
        .get(PREF_EDITOR_INSERT_SPACES)
        .and_then(|v| v.as_bool())
    {
        prefs.insert_spaces = v;
    }
    // word-wrap enum + optional bounded column (resolve the column first so `bounded` can use it).
    let wrap_col = by_id
        .get(PREF_EDITOR_WORD_WRAP_COLUMN)
        .and_then(|v| v.as_u64())
        .map(|n| n.min(u16::MAX as u64) as u16);
    if let Some(mode) = by_id.get(PREF_EDITOR_WORD_WRAP).and_then(|v| v.as_str()) {
        prefs.word_wrap = match mode {
            "on" => WordWrapMode::On,
            "bounded" => WordWrapMode::BoundedColumn(wrap_col.unwrap_or(80)),
            _ => WordWrapMode::Off,
        };
    }
    if let Some(mode) = by_id
        .get(PREF_EDITOR_RENDER_WHITESPACE)
        .and_then(|v| v.as_str())
        .and_then(RenderWhitespaceMode::from_str_opt)
    {
        prefs.render_whitespace = mode;
    }
    if let Some(v) = by_id
        .get(PREF_EDITOR_MINIMAP_ENABLED)
        .and_then(|v| v.as_bool())
    {
        prefs.minimap_enabled = v;
    }
    if let Some(v) = by_id
        .get(PREF_EDITOR_STICKY_SCROLL)
        .and_then(|v| v.as_bool())
    {
        prefs.sticky_scroll = v;
    }
    if let Some(v) = by_id
        .get(PREF_EDITOR_LINE_NUMBERS)
        .and_then(|v| v.as_bool())
    {
        prefs.line_numbers = v;
    }
    if let Some(v) = by_id.get(PREF_EDITOR_LINE_HEIGHT).and_then(|v| v.as_f64()) {
        prefs.line_height = (v as f32).clamp(
            *EDITOR_LINE_HEIGHT_RANGE.start(),
            *EDITOR_LINE_HEIGHT_RANGE.end(),
        );
    }
    if let Some(v) = by_id
        .get(PREF_EDITOR_BRACKET_MATCHING)
        .and_then(|v| v.as_bool())
    {
        prefs.bracket_matching = v;
    }
    if let Some(v) = by_id
        .get(PREF_EDITOR_INDENT_GUIDES)
        .and_then(|v| v.as_bool())
    {
        prefs.indent_guides = v;
    }
    if let Some(v) = by_id
        .get(PREF_EDITOR_READING_MODE_DEFAULT)
        .and_then(|v| v.as_bool())
    {
        prefs.reading_mode_default = v;
    }

    // Syntax palette (mode + custom map).
    let fallback = settings.syntax_palette.clone();
    let mode = by_id
        .get(PREF_EDITOR_SYNTAX_PALETTE_MODE)
        .and_then(|v| v.as_str())
        .and_then(SyntaxPaletteMode::from_str_opt)
        .unwrap_or(fallback.mode);
    let mut custom: HashMap<String, [u8; 4]> = HashMap::new();
    if let Some(obj) = by_id
        .get(PREF_EDITOR_SYNTAX_CUSTOM_COLORS)
        .and_then(|v| v.as_object())
    {
        for key in SYNTAX_SCOPE_KEYS {
            if let Some(arr) = obj.get(*key).and_then(Value::as_array) {
                if arr.len() == 4 {
                    let mut rgba = [0u8; 4];
                    let mut ok = true;
                    for (i, c) in arr.iter().enumerate() {
                        match c.as_u64() {
                            Some(n) if n <= 255 => rgba[i] = n as u8,
                            _ => ok = false,
                        }
                    }
                    if ok {
                        custom.insert((*key).to_owned(), rgba);
                    }
                }
            }
        }
    }
    settings.syntax_palette = SyntaxPalette { mode, custom };

    // Editor keybinding overrides ({ action_id: chord }).
    if let Some(obj) = by_id
        .get(PREF_EDITOR_KEYBINDING_OVERRIDES)
        .and_then(|v| v.as_object())
    {
        settings.clear_all_editor_chords();
        for (action_id, chord) in obj {
            if let Some(chord) = chord.as_str() {
                if !action_id.trim().is_empty() && !chord.trim().is_empty() {
                    settings.set_editor_chord(action_id, chord.to_owned());
                }
            }
        }
    }
}
