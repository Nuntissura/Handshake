//! Syntax highlighting: one tree-sitter parse per text, projected to byte ranges with a semantic scope.
//!
//! Every call parses the whole text. tree-sitter reuses an old tree only after `Tree::edit` for every edit, and
//! this interface gets the new text without the edits.

use std::ops::Range;
use std::sync::Arc;

use tree_sitter::{Parser, QueryCursor, StreamingIterator, Tree};

use crate::grammars::{self, Compiled, Grammar};
use crate::languages::Language;

/// Text in a language, in a text, in a text: a script in HTML in Markdown.
const EMBEDDED_DEPTH: u8 = 2;

/// What a piece of text is. The screen gives each a colour, so this is a small set that does not change per
/// language.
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
    /// The scope of a capture name of a highlight query, such as `keyword` or `function.method`. The grammars
    /// use the names of tree-sitter and of nvim-treesitter.
    pub fn from_capture_name(name: &str) -> Self {
        match name {
            "constant.builtin" => return HighlightScope::Keyword,
            "text.title" => return HighlightScope::Keyword,
            "text.literal" => return HighlightScope::String,
            "text.uri" => return HighlightScope::Function,
            _ => {}
        }
        match name.split('.').next().unwrap_or(name) {
            "keyword" | "tag" | "boolean" | "conditional" | "storageclass" | "repeat"
            | "include" | "exception" | "preproc" => HighlightScope::Keyword,
            "string" | "escape" | "character" => HighlightScope::String,
            "comment" => HighlightScope::Comment,
            "number" | "float" => HighlightScope::Number,
            "function" | "constructor" | "method" => HighlightScope::Function,
            "type" | "attribute" => HighlightScope::Type,
            "operator" => HighlightScope::Operator,
            _ => HighlightScope::Other,
        }
    }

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

    /// The name under which the person's own colour of this scope is stored.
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

    pub fn from_scope_key(key: &str) -> Option<Self> {
        HighlightScope::ALL
            .iter()
            .copied()
            .find(|scope| scope.scope_key() == key)
    }
}

/// A byte range of the text and what it is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HighlightSpan {
    pub byte_range: Range<usize>,
    pub scope: HighlightScope,
}

/// The parser of one document and its last syntax tree.
pub struct Highlighter {
    parser: Parser,
    compiled: Arc<Compiled>,
    tree: Option<Tree>,
    language_id: &'static str,
}

impl Highlighter {
    /// `None` for a language without a grammar.
    pub fn for_language(language: &Language) -> Option<Self> {
        let compiled = language.grammar()?.compiled()?;
        let mut parser = Parser::new();
        parser.set_language(&compiled.language).ok()?;
        Some(Self {
            parser,
            compiled,
            tree: None,
            language_id: language.id,
        })
    }

    /// The tree of the last parse, for folding, the outline and growing a selection.
    pub fn tree(&self) -> Option<&Tree> {
        self.tree.as_ref()
    }

    pub fn language_id(&self) -> &'static str {
        self.language_id
    }

    /// Parses `source` and returns its spans, in order and without overlap.
    pub fn highlight(&mut self, source: &[u8]) -> Vec<HighlightSpan> {
        self.highlight_range(source, 0..source.len())
    }

    /// Parses all of `source` and returns the spans that reach into `range`.
    pub fn highlight_range(&mut self, source: &[u8], range: Range<usize>) -> Vec<HighlightSpan> {
        self.tree = self.parser.parse(source, None);
        self.captures_for_current_range(source, range)
    }

    /// The spans that reach into `range`, from the last parse.
    pub fn captures_for_current_range(
        &self,
        source: &[u8],
        range: Range<usize>,
    ) -> Vec<HighlightSpan> {
        let spans = |tree| self.captures_for_tree_cancellable(tree, source, range, || false);
        self.tree.as_ref().and_then(spans).unwrap_or_default()
    }

    /// The spans of a tree that was parsed elsewhere. `None` when `cancelled` became true.
    pub(crate) fn captures_for_tree_cancellable(
        &self,
        tree: &Tree,
        source: &[u8],
        range: Range<usize>,
        mut cancelled: impl FnMut() -> bool,
    ) -> Option<Vec<HighlightSpan>> {
        spans_of(
            &self.compiled,
            tree,
            source,
            range,
            EMBEDDED_DEPTH,
            &mut cancelled,
        )
    }
}

fn spans_of(
    compiled: &Compiled,
    tree: &Tree,
    source: &[u8],
    range: Range<usize>,
    depth: u8,
    cancelled: &mut dyn FnMut() -> bool,
) -> Option<Vec<HighlightSpan>> {
    let mut flat = Flat::default();
    let mut cursor = QueryCursor::new();
    cursor.set_byte_range(range.clone());
    let mut captures = cursor.captures(&compiled.query, tree.root_node(), source);
    while let Some((found, index)) = captures.next() {
        if cancelled() {
            return None;
        }
        if let Some(capture) = found.captures.get(*index) {
            let scope = compiled
                .scopes
                .get(capture.index as usize)
                .copied()
                .flatten();
            flat.open(capture.node.byte_range(), scope);
        }
    }
    let mut spans = flat.finish();

    if depth == 0 {
        return Some(spans);
    }
    let mut embedded = Vec::new();
    for (grammar, part) in embedded_parts(compiled, tree, source, range.clone()) {
        if cancelled() {
            return None;
        }
        let Some(compiled) = grammar.compiled() else {
            continue;
        };
        let mut parser = Parser::new();
        let whole = tree_sitter::Range {
            start_byte: part.start_byte(),
            end_byte: part.end_byte(),
            start_point: part.start_position(),
            end_point: part.end_position(),
        };
        if parser.set_language(&compiled.language).is_err()
            || parser.set_included_ranges(&[whole]).is_err()
        {
            continue;
        }
        let Some(tree) = parser.parse(source, None) else {
            continue;
        };
        let inside = range.start.max(whole.start_byte)..range.end.min(whole.end_byte);
        embedded.extend(spans_of(
            &compiled,
            &tree,
            source,
            inside,
            depth - 1,
            cancelled,
        )?);
    }
    if !embedded.is_empty() {
        embedded.sort_by_key(|span| span.byte_range.start);
        spans = overlay(spans, embedded);
    }
    Some(spans)
}

/// The parts of the text in another language, as nodes of this tree.
fn embedded_parts<'tree>(
    compiled: &Compiled,
    tree: &'tree Tree,
    source: &[u8],
    range: Range<usize>,
) -> Vec<(&'static Grammar, tree_sitter::Node<'tree>)> {
    let mut parts = Vec::new();
    let Some(query) = &compiled.embedded else {
        return parts;
    };
    let mut cursor = QueryCursor::new();
    cursor.set_byte_range(range);
    let mut matches = cursor.matches(query, tree.root_node(), source);
    while let Some(found) = matches.next() {
        let mut named = None;
        for capture in found.captures {
            let grammar = match query.capture_names()[capture.index as usize] {
                "language" => {
                    named = std::str::from_utf8(&source[capture.node.byte_range()])
                        .ok()
                        .and_then(Language::by_any_name);
                    continue;
                }
                "content" => named.and_then(Language::grammar),
                "markdown_inline" => Some(&grammars::MARKDOWN_INLINE),
                id => Language::by_id(id).and_then(Language::grammar),
            };
            if let Some(grammar) = grammar.filter(|_| !capture.node.byte_range().is_empty()) {
                parts.push((grammar, capture.node));
            }
        }
    }
    parts
}

/// Turns captures, which come in the order of the text and lie inside each other, into spans that follow each
/// other. The innermost one counts.
#[derive(Default)]
struct Flat {
    open: Vec<(Range<usize>, Option<HighlightScope>)>,
    spans: Vec<HighlightSpan>,
    /// Everything before this is in `spans`.
    at: usize,
}

impl Flat {
    fn open(&mut self, range: Range<usize>, scope: Option<HighlightScope>) {
        if range.is_empty() {
            return;
        }
        if let Some((last, held)) = self.open.last_mut().filter(|(last, _)| *last == range) {
            // Two patterns name the same text: the later one counts, but a plain name never hides a better one.
            if scope != Some(HighlightScope::Other)
                || matches!(held, None | Some(HighlightScope::Other))
            {
                *held = scope;
            }
            debug_assert_eq!(*last, range);
            return;
        }
        self.close_until(range.start);
        self.paint_until(range.start);
        self.open.push((range, scope));
    }

    fn close_until(&mut self, start: usize) {
        while let Some(end) = self
            .open
            .last()
            .map(|(range, _)| range.end)
            .filter(|end| *end <= start)
        {
            self.paint_until(end);
            self.open.pop();
        }
    }

    /// Everything up to `end` has the scope of the innermost open capture.
    fn paint_until(&mut self, end: usize) {
        if let Some((range, scope)) = self.open.last() {
            let painted = self.at.max(range.start)..end.min(range.end);
            if let Some(scope) = scope.filter(|_| !painted.is_empty()) {
                push_span(&mut self.spans, painted, scope);
            }
        }
        self.at = self.at.max(end);
    }

    fn finish(mut self) -> Vec<HighlightSpan> {
        self.close_until(usize::MAX);
        self.spans
    }
}

fn push_span(spans: &mut Vec<HighlightSpan>, byte_range: Range<usize>, scope: HighlightScope) {
    match spans.last_mut() {
        Some(last) if last.scope == scope && last.byte_range.end == byte_range.start => {
            last.byte_range.end = byte_range.end;
        }
        _ => spans.push(HighlightSpan { byte_range, scope }),
    }
}

/// `top` painted over `base`. Both are in order and without overlap, and so is the result.
fn overlay(base: Vec<HighlightSpan>, top: Vec<HighlightSpan>) -> Vec<HighlightSpan> {
    let mut result = Vec::with_capacity(base.len() + top.len());
    let mut top = top.into_iter().peekable();
    for span in base {
        let mut at = span.byte_range.start;
        while let Some(over) = top.next_if(|over| over.byte_range.start < span.byte_range.end) {
            if at < over.byte_range.start {
                push_span(&mut result, at..over.byte_range.start, span.scope);
            }
            at = at.max(over.byte_range.end);
            push_span(&mut result, over.byte_range, over.scope);
        }
        // The last one on top can reach over the start of this span.
        let covered = result.last().map_or(0, |last| last.byte_range.end);
        at = at.max(covered);
        if at < span.byte_range.end {
            push_span(&mut result, at..span.byte_range.end, span.scope);
        }
    }
    for over in top {
        push_span(&mut result, over.byte_range, over.scope);
    }
    result
}
