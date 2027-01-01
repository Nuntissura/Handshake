//! The tree-sitter grammars and what each needs to colour a text.

use std::sync::{Arc, OnceLock};

use tree_sitter::{Language as TreeSitterLanguage, Query};
use tree_sitter_language::LanguageFn;

use crate::highlighter::HighlightScope;

pub(crate) struct Grammar {
    language: LanguageFn,
    /// Highlight queries, joined. Where two name the same text, the later one counts.
    queries: &'static [&'static str],
    /// Finds text in another language. A capture is called after that language, or `content` with the name of
    /// the language in the text under `language`.
    embedded: &'static str,
    /// Names in front of a value are the keys of a data file, so they get a colour of their own.
    keys: bool,
    compiled: OnceLock<Option<Arc<Compiled>>>,
}

/// The queries of a grammar, compiled once for the process.
pub(crate) struct Compiled {
    pub language: TreeSitterLanguage,
    pub query: Query,
    /// The scope of each capture. `None` takes an outer colour away.
    pub scopes: Vec<Option<HighlightScope>>,
    pub embedded: Option<Query>,
}

impl Grammar {
    const fn new(language: LanguageFn, queries: &'static [&'static str]) -> Self {
        Self {
            language,
            queries,
            embedded: "",
            keys: false,
            compiled: OnceLock::new(),
        }
    }

    const fn with_keys(mut self) -> Self {
        self.keys = true;
        self
    }

    const fn with_embedded(mut self, query: &'static str) -> Self {
        self.embedded = query;
        self
    }

    /// `None` when the query does not fit the grammar; the text then stays plain.
    pub fn compiled(&self) -> Option<Arc<Compiled>> {
        self.compiled
            .get_or_init(|| self.compile().map(Arc::new))
            .clone()
    }

    fn compile(&self) -> Option<Compiled> {
        let language: TreeSitterLanguage = self.language.into();
        let failed = |error| tracing::error!(%error, "a highlight query does not fit its grammar");
        let query = Query::new(&language, &self.queries.join("\n"))
            .map_err(failed)
            .ok()?;
        let scopes = query
            .capture_names()
            .iter()
            .map(|name| match *name {
                "none" | "spell" | "embedded" => None,
                "property" if self.keys => Some(HighlightScope::Type),
                name => Some(HighlightScope::from_capture_name(name)),
            })
            .collect();
        let embedded = match self.embedded {
            "" => None,
            source => Some(Query::new(&language, source).map_err(failed).ok()?),
        };
        Some(Compiled {
            language,
            query,
            scopes,
            embedded,
        })
    }
}

pub(crate) static RUST: Grammar = Grammar::new(
    tree_sitter_rust::LANGUAGE,
    &[tree_sitter_rust::HIGHLIGHTS_QUERY],
);

pub(crate) static JAVASCRIPT: Grammar = Grammar::new(
    tree_sitter_javascript::LANGUAGE,
    &[
        tree_sitter_javascript::HIGHLIGHT_QUERY,
        tree_sitter_javascript::JSX_HIGHLIGHT_QUERY,
    ],
);

pub(crate) static TYPESCRIPT: Grammar = Grammar::new(
    tree_sitter_typescript::LANGUAGE_TYPESCRIPT,
    &[
        tree_sitter_javascript::HIGHLIGHT_QUERY,
        tree_sitter_typescript::HIGHLIGHTS_QUERY,
    ],
);

pub(crate) static TSX: Grammar = Grammar::new(
    tree_sitter_typescript::LANGUAGE_TSX,
    &[
        tree_sitter_javascript::HIGHLIGHT_QUERY,
        tree_sitter_javascript::JSX_HIGHLIGHT_QUERY,
        tree_sitter_typescript::HIGHLIGHTS_QUERY,
    ],
);

pub(crate) static PYTHON: Grammar = Grammar::new(
    tree_sitter_python::LANGUAGE,
    &[tree_sitter_python::HIGHLIGHTS_QUERY],
);

pub(crate) static JSON: Grammar = Grammar::new(
    tree_sitter_json::LANGUAGE,
    &[
        tree_sitter_json::HIGHLIGHTS_QUERY,
        "(pair key: (_) @property)",
    ],
)
.with_keys();

pub(crate) static HTML: Grammar = Grammar::new(
    tree_sitter_html::LANGUAGE,
    &[tree_sitter_html::HIGHLIGHTS_QUERY],
)
.with_embedded("(script_element (raw_text) @javascript) (style_element (raw_text) @css)");

pub(crate) static CSS: Grammar = Grammar::new(
    tree_sitter_css::LANGUAGE,
    &[tree_sitter_css::HIGHLIGHTS_QUERY],
)
.with_keys();

pub(crate) static C: Grammar =
    Grammar::new(tree_sitter_c::LANGUAGE, &[tree_sitter_c::HIGHLIGHT_QUERY]);

pub(crate) static CPP: Grammar = Grammar::new(
    tree_sitter_cpp::LANGUAGE,
    &[
        tree_sitter_c::HIGHLIGHT_QUERY,
        tree_sitter_cpp::HIGHLIGHT_QUERY,
    ],
);

pub(crate) static YAML: Grammar = Grammar::new(
    tree_sitter_yaml::LANGUAGE,
    &[tree_sitter_yaml::HIGHLIGHTS_QUERY],
)
.with_keys();

pub(crate) static TOML: Grammar = Grammar::new(
    tree_sitter_toml_ng::LANGUAGE,
    &[tree_sitter_toml_ng::HIGHLIGHTS_QUERY],
)
.with_keys();

pub(crate) static POWERSHELL: Grammar = Grammar::new(
    tree_sitter_powershell::LANGUAGE,
    &[tree_sitter_powershell::HIGHLIGHTS_QUERY],
);

pub(crate) static SQL: Grammar = Grammar::new(
    tree_sitter_sequel::LANGUAGE,
    &[tree_sitter_sequel::HIGHLIGHTS_QUERY],
);

pub(crate) static BASH: Grammar = Grammar::new(
    tree_sitter_bash::LANGUAGE,
    &[tree_sitter_bash::HIGHLIGHT_QUERY],
);

pub(crate) static MARKDOWN: Grammar = Grammar::new(
    tree_sitter_md::LANGUAGE,
    &[
        tree_sitter_md::HIGHLIGHT_QUERY_BLOCK,
        "[(atx_h1_marker) (atx_h2_marker) (atx_h3_marker) (atx_h4_marker) (atx_h5_marker) (atx_h6_marker)
          (setext_h1_underline) (setext_h2_underline)] @keyword
         [(list_marker_plus) (list_marker_minus) (list_marker_star) (list_marker_dot) (list_marker_parenthesis)
          (thematic_break)] @operator
         (block_quote_marker) @comment",
    ],
)
.with_embedded(
    "(inline) @markdown_inline
     (html_block) @html
     (minus_metadata) @yaml
     (plus_metadata) @toml
     (fenced_code_block (info_string (language) @language) (code_fence_content) @content)",
);

/// The words inside a paragraph, a heading or a table of Markdown, which has a grammar of its own.
pub(crate) static MARKDOWN_INLINE: Grammar = Grammar::new(
    tree_sitter_md::INLINE_LANGUAGE,
    &[tree_sitter_md::HIGHLIGHT_QUERY_INLINE],
);
