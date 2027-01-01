//! tree-sitter syntax-highlight pipeline for the native code editor (WP-KERNEL-012 MT-001).
//!
//! [`Highlighter`] parses a source buffer with tree-sitter and projects the syntax tree into a flat
//! list of [`HighlightSpan`]s (byte range + semantic [`HighlightScope`]). The panel maps each scope
//! to a theme color via [`scope_to_color`] (no hardcoded hex — theme layer owns the palette).
//!
//! ## Why a query, not the C `highlights.scm` highlighter API
//!
//! tree-sitter ships a `tree_sitter_highlight` crate, but it pulls a separate config + injection
//! machinery this MT does not need. Instead we run a small per-language `Query` of node patterns and
//! map each capture name to a [`HighlightScope`]. The capture-name vocabulary (`keyword`, `string`,
//! `comment`, `number`, `function`, `type`, `operator`) is the standard tree-sitter highlight
//! capture set, so the queries here are a minimal subset of each grammar's own `highlights.scm`.
//!
//! ## Full re-parse, NOT incremental (MT-001 Wave-B correctness fix)
//!
//! [`Highlighter`] caches the previous `Tree` for [`tree`](Highlighter::tree) consumers (folding,
//! outline) but does NOT hand it to `Parser::parse`: tree-sitter's incremental contract requires
//! `Tree::edit(InputEdit)` for every edit before reuse, and this API receives only the full new
//! source. Reusing an un-edited tree can return wrong trees/spans. Every call is a full parse;
//! O(edit) incremental re-parse is a deferred follow-up gated on the caller supplying `InputEdit`s.
//!
//! ## Send + Sync `Language` (RISK-005)
//!
//! tree-sitter `Language` is `Send + Sync` in the 0.25 line, but the egui event loop may move work
//! across threads; to be robust against a grammar/version where that is not guaranteed, the language
//! is wrapped behind [`SafeLanguage`] (an `Arc`-shareable newtype) so the highlighter is `Send`. The
//! `Parser` itself is NOT `Sync` (it holds mutable parse state), which is correct: a `Highlighter`
//! owns its parser and is used from one place at a time.
//!
//! ## tree-sitter 0.25 + `tree-sitter-language` LanguageFn shim (research-corrected stack)
//!
//! Grammars are loaded through the `tree-sitter-language` `LanguageFn` shim: each grammar crate
//! exports `LANGUAGE: LanguageFn`, converted to a [`Language`] via `LANGUAGE.into()` — NOT the
//! deprecated `tree_sitter_*::language()` fn. The shim decouples grammar version from the single
//! pinned `tree-sitter` 0.25 core (PT-005), which is what lets more Monaco-parity languages be added
//! later without a duplicate-core/ABI wall. In 0.25 `QueryCursor::matches` returns a
//! [`StreamingIterator`] (the C cursor mutates on each step), so spans are collected with a
//! `while let Some(m) = matches.next()` loop rather than a plain `for`.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;

use tree_sitter::{Language, Parser, Query, QueryCursor, StreamingIterator, Tree};

use crate::theme::{SyntaxPaletteEntry, MUTED_PALETTE, STANDARD_PALETTE};

/// Semantic highlight class for a span of source text. The panel maps each variant to a theme color
/// (`theme::HsSyntaxTokens`) — variants are deliberately a small, stable set rather than raw
/// tree-sitter capture strings so the renderer's color table is exhaustive and theme-driven.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HighlightScope {
    Keyword,
    String,
    Comment,
    Number,
    Function,
    Type,
    Operator,
    Other,
}

impl HighlightScope {
    /// Map a tree-sitter capture name (e.g. `"keyword"`, `"string.special"`, `"function.method"`)
    /// to a scope. Matches on the leading dotted segment so sub-captures
    /// (`function.method`, `string.escape`) fold into their base scope. Unknown captures -> `Other`.
    pub fn from_capture_name(name: &str) -> Self {
        let base = name.split('.').next().unwrap_or(name);
        match base {
            "keyword" => HighlightScope::Keyword,
            "string" => HighlightScope::String,
            "comment" => HighlightScope::Comment,
            "number" => HighlightScope::Number,
            // tree-sitter uses both "function" and "constructor"/"method" sub-captures for callables.
            "function" | "constructor" | "method" => HighlightScope::Function,
            "type" => HighlightScope::Type,
            "operator" => HighlightScope::Operator,
            _ => HighlightScope::Other,
        }
    }

    /// All eight scope variants, in declaration order. Lets a palette-completeness test iterate every
    /// scope (AC-004) without re-listing the variants.
    pub const ALL: &'static [HighlightScope] = &[
        HighlightScope::Keyword,
        HighlightScope::String,
        HighlightScope::Comment,
        HighlightScope::Number,
        HighlightScope::Function,
        HighlightScope::Type,
        HighlightScope::Operator,
        HighlightScope::Other,
    ];

    /// The stable lowercase string key for this scope, used in the persisted
    /// `syntax_palette.custom` map (see `crate::workspace_settings::SYNTAX_SCOPE_KEYS`). Round-trips
    /// with [`from_scope_key`](HighlightScope::from_scope_key).
    pub fn scope_key(self) -> &'static str {
        match self {
            HighlightScope::Keyword => "keyword",
            HighlightScope::String => "string",
            HighlightScope::Comment => "comment",
            HighlightScope::Number => "number",
            HighlightScope::Function => "function",
            HighlightScope::Type => "type",
            HighlightScope::Operator => "operator",
            HighlightScope::Other => "other",
        }
    }

    /// Parse a scope key (the [`scope_key`](HighlightScope::scope_key) form) back to a scope; `None`
    /// for an unknown key.
    pub fn from_scope_key(key: &str) -> Option<Self> {
        HighlightScope::ALL
            .iter()
            .copied()
            .find(|s| s.scope_key() == key)
    }

    /// Index a built-in [`SyntaxPaletteEntry`] color by this scope (MT-072). The mapping is total —
    /// every variant resolves to a concrete field, so there is NO missing scope and NO panic on lookup
    /// (AC-004).
    pub fn builtin_color(self, entry: &SyntaxPaletteEntry) -> egui::Color32 {
        match self {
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
        SyntaxPaletteMode::Muted => scope.builtin_color(&MUTED_PALETTE),
        SyntaxPaletteMode::Standard => scope.builtin_color(&STANDARD_PALETTE),
        SyntaxPaletteMode::Custom => match palette.custom_for(scope.scope_key()) {
            // A Custom override: sRGBA [u8;4] -> Color32 (the sanctioned RGBA construction form).
            Some([r, g, b, a]) => egui::Color32::from_rgba_unmultiplied(r, g, b, a),
            // No override for this scope -> fall back to Standard (no missing scope — AC-004).
            None => scope.builtin_color(&STANDARD_PALETTE),
        },
    }
}

/// One highlighted span: a half-open BYTE range and its semantic scope. Byte-addressed so it aligns
/// directly with tree-sitter (which is byte-native) and with [`super::buffer::TextBuffer`]'s public
/// byte API; the renderer converts to char offsets via `TextBuffer::byte_to_char` before slicing
/// (RISK-002).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HighlightSpan {
    pub byte_range: Range<usize>,
    pub scope: HighlightScope,
}

/// A `Send + Sync` wrapper over a tree-sitter `Language` (RISK-005). `Language` is `Clone` and cheap
/// to clone (it is an `Arc`-like handle internally); wrapping it in `Arc` here makes the registry and
/// highlighter trivially shareable across threads even if a future grammar/version weakens the
/// auto-trait guarantees.
#[derive(Clone)]
pub struct SafeLanguage(Arc<Language>);

impl SafeLanguage {
    pub fn new(language: Language) -> Self {
        Self(Arc::new(language))
    }

    /// The underlying tree-sitter language (cloned cheaply for `Parser::set_language`).
    pub fn language(&self) -> Language {
        (*self.0).clone()
    }
}

// `Language` is already Send + Sync in tree-sitter 0.25; the explicit wrapper + Arc keeps the
// highlighter Send-robust without relying on that holding in every grammar version (RISK-005).

/// Maps a file extension (or language id) to a tree-sitter language + its highlight query source.
/// Keyed on the lowercased extension; built once at startup and shared. Adding a language is a single
/// `register` call (extensible seam for the wider language set ported from the React registry).
pub struct LanguageRegistry {
    by_ext: HashMap<String, RegisteredLanguage>,
}

/// A stable, language-family id used by downstream syntax-tree consumers (MT-005 folding's
/// per-language foldable-node table) to select language-specific behavior without re-deriving it from
/// the file extension. Maps the bundled grammars to the tree-sitter grammar family name (`"rust"` /
/// `"javascript"`).
pub fn language_id_for_extension(ext: &str) -> Option<&'static str> {
    match ext.to_ascii_lowercase().as_str() {
        "rs" => Some("rust"),
        "js" | "jsx" | "mjs" | "cjs" => Some("javascript"),
        _ => None,
    }
}

/// A language + the highlight query text used to derive spans for it.
#[derive(Clone)]
struct RegisteredLanguage {
    language: SafeLanguage,
    /// tree-sitter highlight query source (a minimal subset of the grammar's `highlights.scm`).
    query_src: Arc<str>,
    /// The stable language-family id ([`language_id_for_extension`]) so consumers that need the
    /// language (folding's node-type table — MT-005) can read it off the highlighter.
    language_id: &'static str,
}

impl LanguageRegistry {
    /// Build the latency-critical first-emission highlighter for a large document. The parser still
    /// completes a full-document syntax tree; only the capture query is reduced to the semantic
    /// ranges needed for an immediately useful first viewport. The complete bundled query is run by
    /// the panel's bounded initial-highlight worker and replaces these spans atomically.
    pub fn initial_highlighter_for_extension(&self, ext: &str) -> Option<Highlighter> {
        let entry = self.get(ext)?;
        let query = match entry.language_id {
            "rust" => {
                "(line_comment) @comment\n(block_comment) @comment\n(string_literal) @string\n(function_item name: (identifier) @function)\n(type_identifier) @type"
            }
            "javascript" => {
                "(comment) @comment\n(string) @string\n(function_declaration name: (identifier) @function\n)\n(class_declaration name: (identifier) @type)"
            }
            _ => entry.query_src.as_ref(),
        };
        Highlighter::with_language_id(entry.language.clone(), query, entry.language_id)
    }

    /// An empty registry. Use [`with_bundled_languages`](Self::with_bundled_languages) for the
    /// default Rust + JavaScript set.
    pub fn new() -> Self {
        Self {
            by_ext: HashMap::new(),
        }
    }

    /// The default registry bundling `tree-sitter-rust` and `tree-sitter-javascript`, mapped to the
    /// extensions the React language registry used for those languages (`rs`; `js`/`jsx`/`mjs`/`cjs`).
    /// More languages plug in later through [`register`](Self::register).
    ///
    /// Grammars are loaded through the `tree-sitter-language` LanguageFn shim: each grammar crate
    /// exports `LANGUAGE: LanguageFn`, converted to a [`Language`] via `LANGUAGE.into()` (the
    /// research-corrected 0.25 stack — NOT the deprecated `tree_sitter_*::language()` fn).
    ///
    /// Each language uses the grammar crate's OWN shipped `highlights.scm`
    /// (`tree_sitter_rust::HIGHLIGHTS_QUERY` / `tree_sitter_javascript::HIGHLIGHT_QUERY`) rather than a
    /// hand-listed token query. The shipped query is guaranteed to compile against the exact grammar
    /// version pinned in `Cargo.lock` (a hand-listed anonymous-token query breaks across versions — e.g.
    /// `tree-sitter-rust` represents `mut` as a named `mutable_specifier`, not an anonymous token,
    /// so `"mut"` in a literal-keyword list would fail `Query::new` with a `NodeType` error). The shipped
    /// queries use the standard tree-sitter capture vocabulary ([`HighlightScope::from_capture_name`]
    /// maps `keyword`/`string`/`function`/`type`/... and folds the rest to [`HighlightScope::Other`]).
    pub fn with_bundled_languages() -> Self {
        let mut reg = Self::new();
        reg.register(
            &["rs"],
            SafeLanguage::new(tree_sitter_rust::LANGUAGE.into()),
            tree_sitter_rust::HIGHLIGHTS_QUERY,
        );
        reg.register(
            &["js", "jsx", "mjs", "cjs"],
            SafeLanguage::new(tree_sitter_javascript::LANGUAGE.into()),
            tree_sitter_javascript::HIGHLIGHT_QUERY,
        );
        reg
    }

    /// Register `language` (with its highlight `query_src`) for one or more file extensions.
    /// Extensions are stored lowercased so lookup is case-insensitive. The language-family id is
    /// derived from the first extension via [`language_id_for_extension`] (falling back to `""` for an
    /// unmapped extension), so the highlighter can report its language to folding (MT-005) without a
    /// second lookup.
    pub fn register(&mut self, extensions: &[&str], language: SafeLanguage, query_src: &str) {
        let language_id = extensions
            .first()
            .and_then(|ext| language_id_for_extension(ext))
            .unwrap_or("");
        let entry = RegisteredLanguage {
            language,
            query_src: Arc::from(query_src),
            language_id,
        };
        for ext in extensions {
            self.by_ext.insert(ext.to_ascii_lowercase(), entry.clone());
        }
    }

    /// Look up a language by file extension (case-insensitive). Returns `None` for an unknown
    /// extension so the panel can fall back to plain (unhighlighted) text rather than guessing.
    fn get(&self, ext: &str) -> Option<&RegisteredLanguage> {
        self.by_ext.get(&ext.to_ascii_lowercase())
    }

    /// Build a [`Highlighter`] for `ext`, or `None` if the extension is unregistered or the language
    /// fails to load into a parser (never panics — a bad grammar degrades to no highlighting).
    pub fn highlighter_for_extension(&self, ext: &str) -> Option<Highlighter> {
        let entry = self.get(ext)?;
        Highlighter::with_language_id(entry.language.clone(), &entry.query_src, entry.language_id)
    }
}

impl Default for LanguageRegistry {
    fn default() -> Self {
        Self::with_bundled_languages()
    }
}

/// Owns a tree-sitter `Parser` + compiled highlight `Query` for one language, plus the cached
/// previous `Tree` for incremental re-parse. Created via [`LanguageRegistry::highlighter_for_extension`]
/// or [`Highlighter::new`] directly.
pub struct Highlighter {
    parser: Parser,
    query: Query,
    /// Capture-index to semantic-scope projection, computed once when the query is compiled. Resolving
    /// dotted capture-name strings inside the per-token loop made large first loads spend substantial
    /// time repeatedly splitting the same handful of names.
    capture_scopes: Vec<HighlightScope>,
    /// Cached previous parse tree, exposed via [`tree`](Highlighter::tree) so MT-005 folding can
    /// derive fold regions from the SAME syntax tree (no second parse). NOT handed back to
    /// `Parser::parse` — see [`highlight`](Highlighter::highlight) (MT-001 Wave-B: an un-edited old
    /// tree violates the tree-sitter incremental contract and can produce wrong spans).
    old_tree: Option<Tree>,
    /// The stable language-family id ([`language_id_for_extension`]) this highlighter parses, so a
    /// consumer that needs the language (folding's foldable-node table — MT-005) can read it off the
    /// highlighter rather than re-deriving it from the extension. `""` when the language is unmapped.
    language_id: &'static str,
}

impl Highlighter {
    /// Build a highlighter from a language + its highlight query source. Returns `None` (never
    /// panics) if the language cannot be set on the parser or the query fails to compile against the
    /// grammar — a defensive boundary so a grammar/query mismatch degrades to "no highlighting"
    /// rather than aborting (AC-006 spirit: fallible setup returns Option). The language id is unknown
    /// (`""`) on this path; use [`with_language_id`](Highlighter::with_language_id) to carry it.
    pub fn new(language: SafeLanguage, query_src: &str) -> Option<Self> {
        Self::with_language_id(language, query_src, "")
    }

    /// Like [`new`](Highlighter::new) but records the language-family id so folding (MT-005) can read
    /// it via [`language_id`](Highlighter::language_id).
    pub fn with_language_id(
        language: SafeLanguage,
        query_src: &str,
        language_id: &'static str,
    ) -> Option<Self> {
        let lang = language.language();
        let mut parser = Parser::new();
        parser.set_language(&lang).ok()?;
        let query = Query::new(&lang, query_src).ok()?;
        let capture_scopes = query
            .capture_names()
            .iter()
            .map(|name| HighlightScope::from_capture_name(name))
            .collect();
        Some(Self {
            parser,
            query,
            capture_scopes,
            old_tree: None,
            language_id,
        })
    }

    /// The most recent parse [`Tree`], or `None` before the first [`highlight`](Highlighter::highlight)
    /// call. MT-005 folding reads this to derive fold regions from the SAME tree the highlighter built
    /// (no second parse — the fold provider walks this tree with a `TreeCursor`).
    pub fn tree(&self) -> Option<&Tree> {
        self.old_tree.as_ref()
    }

    /// The stable language-family id this highlighter parses (`"rust"` / `"javascript"`, or `""` when
    /// unmapped). Selects folding's foldable-node set (MT-005).
    pub fn language_id(&self) -> &'static str {
        self.language_id
    }

    /// Parse `source` (UTF-8 bytes) and return its highlight spans in source order. The parse is a
    /// FULL parse (`old_tree` is NOT handed to `Parser::parse`): tree-sitter's incremental-reparse
    /// contract requires every edit to be applied to the old tree via `Tree::edit(InputEdit)` first,
    /// and this API only receives the full new source — no edit deltas — so a reused un-edited tree
    /// can silently return WRONG trees/spans (stale nodes at stale byte offsets) on the panel's
    /// primary edit path (MT-001 Wave-B remediation; fold regions and the outline derive from this
    /// same tree, so a wrong tree corrupts those too). Incremental re-parse returns only when the
    /// caller can supply `InputEdit`s (tracked as MT-001 deferred perf follow-up). The new tree is
    /// still cached for [`tree`](Highlighter::tree) consumers. Returns an empty `Vec` (never panics)
    /// if the parse fails.
    pub fn highlight(&mut self, source: &[u8]) -> Vec<HighlightSpan> {
        let tree = match self.parser.parse(source, None) {
            Some(t) => t,
            None => return Vec::new(),
        };

        let spans = self.collect_captures(&tree, source, None);
        self.old_tree = Some(tree);
        spans
    }

    /// Complete a FULL tree-sitter parse, then emit only captures intersecting `byte_range`. This is
    /// the large-file first-paint path: parsing is never deferred, while document-wide capture
    /// projection can finish on a bounded worker after the first visible syntax ranges are available.
    pub fn highlight_range(
        &mut self,
        source: &[u8],
        byte_range: std::ops::Range<usize>,
    ) -> Vec<HighlightSpan> {
        let tree = match self.parser.parse(source, None) {
            Some(tree) => tree,
            None => return Vec::new(),
        };
        let spans = self.collect_captures(&tree, source, Some(byte_range));
        self.old_tree = Some(tree);
        spans
    }

    /// Project captures for `byte_range` from the already parsed current tree without reparsing. Used
    /// while a large file's document-wide background projection is still in flight so scrolling remains
    /// immediately and correctly highlighted.
    pub fn captures_for_current_range(
        &self,
        source: &[u8],
        byte_range: std::ops::Range<usize>,
    ) -> Vec<HighlightSpan> {
        self.old_tree
            .as_ref()
            .map(|tree| self.collect_captures(tree, source, Some(byte_range)))
            .unwrap_or_default()
    }

    /// Project captures from a completed tree while cooperatively observing cancellation between
    /// capture iterations. This is the large-document worker seam: cancellation does not wait for an
    /// entire document-wide query projection to finish, and no parser is invoked here.
    pub(crate) fn captures_for_tree_cancellable(
        &self,
        tree: &Tree,
        source: &[u8],
        byte_range: std::ops::Range<usize>,
        mut cancelled: impl FnMut() -> bool,
    ) -> Option<Vec<HighlightSpan>> {
        self.collect_captures_cancellable(tree, source, Some(byte_range), &mut cancelled)
    }

    fn collect_captures(
        &self,
        tree: &Tree,
        source: &[u8],
        byte_range: Option<std::ops::Range<usize>>,
    ) -> Vec<HighlightSpan> {
        self.collect_captures_cancellable(tree, source, byte_range, &mut || false)
            .expect("non-cancellable capture projection cannot be cancelled")
    }

    fn collect_captures_cancellable(
        &self,
        tree: &Tree,
        source: &[u8],
        byte_range: Option<std::ops::Range<usize>>,
        cancelled: &mut impl FnMut() -> bool,
    ) -> Option<Vec<HighlightSpan>> {
        if cancelled() {
            return None;
        }
        // Syntax-heavy source commonly yields roughly one capture per 4 source bytes. A bounded
        // estimate avoids repeated Vec growth/copies during the first large-file load while keeping
        // small files small and respecting the separate LC-05 memory gate.
        let projected_bytes = byte_range
            .as_ref()
            .map(|range| range.end.saturating_sub(range.start))
            .unwrap_or(source.len());
        let mut spans: Vec<HighlightSpan> =
            Vec::with_capacity((projected_bytes / 4).clamp(64, 1_000_000));
        let mut cursor = QueryCursor::new();
        if let Some(range) = byte_range {
            cursor.set_byte_range(range);
        }
        // `QueryCursor::captures` yields the individual captures in source order directly. The older
        // match-order path collected every match and then sorted tens of thousands of spans in Rust;
        // that redundant O(n log n) sort dominated debug first-load latency on large generated files.
        // The underlying C cursor mutates, so this remains a StreamingIterator.
        let mut captures = cursor.captures(&self.query, tree.root_node(), source);
        while let Some((query_match, capture_index)) = captures.next() {
            if cancelled() {
                return None;
            }
            let Some(cap) = query_match.captures.get(*capture_index) else {
                continue;
            };
            let scope = self
                .capture_scopes
                .get(cap.index as usize)
                .copied()
                .unwrap_or(HighlightScope::Other);
            let node = cap.node;
            spans.push(HighlightSpan {
                byte_range: node.start_byte()..node.end_byte(),
                scope,
            });
        }

        Some(spans)
    }
}
