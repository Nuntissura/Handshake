//! What the code index knows about symbols, and the choice of the symbol that an identifier means.

use std::time::{Duration, Instant};

use serde::Deserialize;

/// How long a `lookup_symbols(prefix)` result is reused before a fresh backend round-trip (RISK-002 /
/// implementation note 4). Short enough that new index state is picked up quickly; long enough that a
/// burst of completion triggers for the same prefix hits the backend once.
pub const LOOKUP_CACHE_TTL: Duration = Duration::from_secs(2);

/// The default lookup cap mirrored from the React `SYMBOL_LOOKUP_LIMIT` (the completion list length).
pub const SYMBOL_LOOKUP_LIMIT: usize = 20;

/// A symbol projection returned by the lookup + hover endpoints — the native equivalent of the React
/// `CodeSymbolNavProjection`. Deserialized from the backend's `symbol_to_json` shape via
/// `serde_json::Value` (only the fields the editor reads are modeled; unknown fields are ignored).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct CodeSymbolNavProjection {
    /// The symbol's stable entity id (the key for `get_symbol` / `get_references`).
    #[serde(default)]
    pub symbol_entity_id: String,
    /// The symbol's full key (`<kind>:<path>#<name>`-ish), used for the file-path extraction.
    #[serde(default)]
    pub symbol_key: String,
    /// The human display name (the completion label + hover heading).
    #[serde(default)]
    pub display_name: String,
    /// The symbol kind string (`function`/`struct`/...), mapped to a [`CompletionKind`] for the icon.
    #[serde(default)]
    pub symbol_kind: String,
    /// The definition span (line range), present when the symbol is indexed; `None` otherwise.
    #[serde(default)]
    pub definition: Option<CodeSymbolDefinition>,
    /// The served-staleness flag (`{state, fresh, ...}`) — drives the AC-007 staleness gutter marker.
    #[serde(default)]
    pub staleness: Option<CodeStaleness>,
}

/// Select the symbol that represents `identifier` from a prefix lookup response.
///
/// The backend orders prefix matches by entity key, so `lookup_symbols("add")` may return a sibling
/// such as `address` before the exact `add` symbol. Semantic actions must bind the identifier under the
/// caret, not whichever prefix sibling sorts first. A prefix-only response is therefore a miss. When
/// multiple files define the exact same display name, this path has no source context with which to
/// disambiguate them, so it also returns a miss instead of binding an arbitrary backend-order winner.
pub fn preferred_symbol_for_identifier(
    symbols: Vec<CodeSymbolNavProjection>,
    identifier: &str,
) -> Option<CodeSymbolNavProjection> {
    preferred_symbol_for_identifier_in_file(symbols, identifier, "")
}

/// Select one exact symbol for a semantic action, using the active document path to disambiguate
/// same-name definitions when possible. Backend symbol keys carry repo-relative paths while a mounted
/// editor may hold an absolute path, so a component-boundary suffix match is intentional. If zero or
/// multiple candidates still match, return `None` rather than present an arbitrary correlation as fact.
pub fn preferred_symbol_for_identifier_in_file(
    symbols: Vec<CodeSymbolNavProjection>,
    identifier: &str,
    current_file_path: &str,
) -> Option<CodeSymbolNavProjection> {
    let exact_matches: Vec<_> = symbols
        .into_iter()
        .filter(|symbol| symbol.display_name == identifier)
        .collect();
    if exact_matches.len() == 1 {
        return exact_matches.into_iter().next();
    }
    // A Rust type and its inherent `impl` projection intentionally share a display name and source
    // file. The backend exposes the latter with `symbol_kind = "impl"`; a bare identifier names the
    // declaration, while the impl is a fallback only when no declaration projection exists. Duplicate
    // declarations remain ambiguous and continue through the fail-closed file matching below.
    let declaration_matches: Vec<_> = exact_matches
        .iter()
        .filter(|symbol| !symbol.symbol_kind.eq_ignore_ascii_case("impl"))
        .cloned()
        .collect();
    let candidates = if declaration_matches.is_empty() {
        exact_matches
    } else {
        declaration_matches
    };
    if candidates.len() == 1 {
        return candidates.into_iter().next();
    }
    let mut current = current_file_path.replace('\\', "/");
    while let Some(stripped) = current.strip_prefix("./") {
        current = stripped.to_owned();
    }
    #[cfg(windows)]
    current.make_ascii_lowercase();
    let mut same_file = candidates.into_iter().filter(|symbol| {
        let Some(mut candidate) = symbol_file_path(&symbol.symbol_key) else {
            return false;
        };
        candidate = candidate.replace('\\', "/");
        #[cfg(windows)]
        candidate.make_ascii_lowercase();
        current == candidate || current.ends_with(&format!("/{candidate}"))
    });
    let selected = same_file.next()?;
    same_file.next().is_none().then_some(selected)
}

/// A symbol's definition span (1-based line range), as the backend's `definition` object carries it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct CodeSymbolDefinition {
    /// The 1-based first line of the definition (the editor converts to 0-based for navigation).
    #[serde(default)]
    pub line_start: Option<i64>,
    /// The 1-based last line of the definition.
    #[serde(default)]
    pub line_end: Option<i64>,
    /// The source id (file) the definition lives in (used for go-to-definition cross-file routing).
    #[serde(default)]
    pub source_id: Option<String>,
}

/// The served-staleness flag attached to every nav result (`served_staleness` in the backend). `fresh`
/// is the load-bearing field: a not-fresh symbol gets a warning gutter marker (AC-007), mirroring the
/// React `refreshHandshakeCodeIntelligenceMarkers` staleness path.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct CodeStaleness {
    /// The staleness state string (`fresh`/`marked_stale`/`unindexed`/`unknown`/...).
    #[serde(default)]
    pub state: Option<String>,
    /// Whether the index is provably fresh for this symbol. `false`/absent => stale warning marker.
    #[serde(default)]
    pub fresh: bool,
    /// The indexed content hash (used as a `get_file_lens` input when present).
    #[serde(default)]
    pub indexed_content_hash: Option<String>,
    /// The indexed parser version (used as a `get_file_lens` input when present).
    #[serde(default)]
    pub indexed_parser_version: Option<String>,
}

/// The lookup endpoint's response wrapper (`{ "matches": [...] }`).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct CodeSymbolLookupResponse {
    /// The matched symbol projections (capped at the request `limit`).
    #[serde(default)]
    pub matches: Vec<CodeSymbolNavProjection>,
}

/// The single-symbol endpoint's response wrapper (`{ "symbol": {...} }`).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct CodeSymbolResponse {
    /// The symbol projection, or a default (empty) projection when absent.
    #[serde(default)]
    pub symbol: CodeSymbolNavProjection,
}

/// One caller/callee reference returned by the references endpoint.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct CodeSymbolReference {
    /// The referencing symbol's entity id.
    #[serde(default)]
    pub symbol_entity_id: String,
    /// The referencing symbol's display name.
    #[serde(default)]
    pub display_name: String,
}

/// The references endpoint's response wrapper (`{ "callers": [...], "callees": [...] }`).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct CodeSymbolReferencesResponse {
    /// Symbols that reference (call) the queried symbol.
    #[serde(default)]
    pub callers: Vec<CodeSymbolReference>,
    /// Symbols the queried symbol references (calls).
    #[serde(default)]
    pub callees: Vec<CodeSymbolReference>,
}

impl CodeSymbolReferencesResponse {
    /// The total reference count (callers + callees) — AC-003 asserts at least one.
    pub fn total(&self) -> usize {
        self.callers.len() + self.callees.len()
    }
}

/// One file-lens entry (doc + staleness for a symbol), from the file-lens endpoint.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct CodeFileLensEntry {
    /// The entry's symbol entity id.
    #[serde(default)]
    pub symbol_entity_id: String,
    /// The rendered documentation for the symbol (shown in the hover tooltip when present).
    #[serde(default)]
    pub doc: Option<String>,
}

/// The file-lens endpoint's response wrapper (`{ "entries": [...] }`).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct CodeFileLensResponse {
    /// The per-symbol lens entries for the file.
    #[serde(default)]
    pub entries: Vec<CodeFileLensEntry>,
}

/// The human staleness label, the native port of `codeSymbolStalenessLabel`
/// (`app/src/lib/monaco/code_intelligence.ts:46`): `"{state} ({fresh|not fresh})"`.
pub fn code_symbol_staleness_label(staleness: Option<&CodeStaleness>) -> String {
    match staleness {
        None => "unknown".to_owned(),
        Some(s) => {
            let state = s.state.as_deref().unwrap_or("unknown");
            let fresh = if s.fresh { "fresh" } else { "not fresh" };
            format!("{state} ({fresh})")
        }
    }
}

/// The hover/completion markdown for a symbol — the native port of `markdownForSymbol`
/// (`app/src/lib/monaco/code_intelligence.ts:234`): a bold name, the kind, the key, the staleness, and
/// an optional doc body.
pub fn markdown_for_symbol(symbol: &CodeSymbolNavProjection, doc: Option<&str>) -> String {
    let mut lines = vec![
        format!("**{}**", symbol.display_name),
        String::new(),
        format!("Kind: `{}`", symbol.symbol_kind),
        format!("Symbol: `{}`", symbol.symbol_key),
        format!(
            "Staleness: `{}`",
            code_symbol_staleness_label(symbol.staleness.as_ref())
        ),
    ];
    if let Some(doc) = doc.filter(|d| !d.is_empty()) {
        lines.push(String::new());
        lines.push(doc.to_owned());
    }
    lines.join("\n")
}

/// Extract the file path from a symbol key (`<kind>:<path>#<name>`), the port of `symbolFilePath`
/// (`code_intelligence.ts:127`). Returns `None` when the key has no `:` separator.
pub fn symbol_file_path(symbol_key: &str) -> Option<String> {
    let before_hash = symbol_key.split('#').next().unwrap_or("");
    let separator = before_hash.find(':')?;
    let path = before_hash[separator + 1..].trim();
    if path.is_empty() {
        None
    } else {
        Some(path.to_owned())
    }
}

/// The line and the warning for a symbol whose index is not fresh. None for a fresh one and for one without a place.
pub fn stale_symbol(symbol: &CodeSymbolNavProjection) -> Option<(usize, String)> {
    let staleness = symbol
        .staleness
        .as_ref()
        .filter(|staleness| !staleness.fresh)?;
    let first_line = symbol.definition.as_ref()?.line_start?;
    let line = usize::try_from(first_line.checked_sub(1)?).ok()?;
    let label = code_symbol_staleness_label(Some(staleness));
    Some((
        line,
        format!(
            "Stale code intelligence: {} is {label}",
            symbol.display_name
        ),
    ))
}

/// A short-lived cache of `lookup_symbols(workspace_id, prefix)` results keyed by the exact workspace
/// and prefix, with a [`LOOKUP_CACHE_TTL`] expiry (RISK-002 / MC-004). A single-entry cache (the editor
/// only ever has one active prefix at a time) keeps it trivial + lock-cheap. Stored behind a `Mutex` by
/// the panel.
#[derive(Debug, Clone, Default)]
pub struct CodeNavCache {
    /// The cached `(workspace_id, prefix, matches, fetched_at)`. `None` until first populated.
    entry: Option<(String, String, Vec<CodeSymbolNavProjection>, Instant)>,
}

impl CodeNavCache {
    /// An empty cache.
    pub fn new() -> Self {
        Self::default()
    }

    /// Return cached matches iff both workspace and prefix match and the entry has not expired.
    pub fn get(&self, workspace_id: &str, prefix: &str) -> Option<Vec<CodeSymbolNavProjection>> {
        match &self.entry {
            Some((workspace, p, matches, at))
                if workspace == workspace_id && p == prefix && at.elapsed() < LOOKUP_CACHE_TTL =>
            {
                Some(matches.clone())
            }
            _ => None,
        }
    }

    /// Store matches for one workspace + prefix, stamped now. Replaces the single previous entry.
    pub fn put(
        &mut self,
        workspace_id: impl Into<String>,
        prefix: impl Into<String>,
        matches: Vec<CodeSymbolNavProjection>,
    ) {
        self.entry = Some((workspace_id.into(), prefix.into(), matches, Instant::now()));
    }

    /// Invalidate the cached backend response, for example when the panel swaps CodeNav clients.
    pub fn clear(&mut self) {
        self.entry = None;
    }
}
