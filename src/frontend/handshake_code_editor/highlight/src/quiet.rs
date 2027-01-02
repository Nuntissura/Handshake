//! Which parts of a text are comments and strings, so that typing treats brackets and quotes in them as text.

use std::ops::Range;

use tree_sitter::{Node, Tree};

use crate::scan::scan_quiet;
use crate::Language;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuietKind {
    String,
    /// Up to the end of its line.
    LineComment,
    BlockComment,
}

/// A comment or a string. The code inside a string, as in `${}`, splits it into several.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Quiet {
    pub range: Range<usize>,
    pub kind: QuietKind,
    /// Where a caret stands inside: behind the opening mark and before the closing one.
    pub carets: Range<usize>,
}

impl Quiet {
    /// `closed` says whether a caret at the end is outside.
    pub(crate) fn whole(range: Range<usize>, kind: QuietKind, closed: bool) -> Self {
        let carets = range.start + 1..range.end + usize::from(!closed);
        Self {
            range,
            kind,
            carets,
        }
    }

    /// A stretch of a string between its marks and the code in it. `first` says whether it starts with the mark.
    pub(crate) fn piece(range: Range<usize>, first: bool, closed: bool) -> Self {
        let mut part = Self::whole(range, QuietKind::String, closed);
        part.carets.start -= usize::from(!first);
        part
    }
}

impl Language {
    /// The comments and strings that reach into `within`, in order. `tree` counts when it covers exactly `source`
    /// and has no error there; otherwise the text is read from its start by the marks of the language.
    pub fn quiet_parts(
        &self,
        source: &str,
        tree: Option<&Tree>,
        within: Range<usize>,
    ) -> Vec<Quiet> {
        tree.filter(|tree| tree.root_node().end_byte() == source.len())
            .and_then(|tree| from_tree(self, source, tree, &within))
            .unwrap_or_else(|| {
                let mut parts = scan_quiet(self, &source[..within.end]);
                parts.retain(|part| part.range.end >= within.start);
                parts
            })
    }
}

enum Class {
    String,
    Comment,
    /// Code inside a string.
    Hole,
    /// Text in a language of its own: a script or a style sheet.
    Embedded,
}

/// The names that the grammars give their nodes.
fn class(node: &Node, source: &str) -> Option<Class> {
    if !node.is_named() {
        return None;
    }
    let kind = node.kind();
    let has = |part| kind.contains(part);
    if kind.starts_with("keyword_") || has("statement") {
        return None;
    }
    match kind {
        "interpolated_expression"
        | "interpolation_expression"
        | "template_substitution"
        | "command_substitution"
        | "format_string_eval" => return Some(Class::Hole),
        "raw_text" => return Some(Class::Embedded),
        // Strings beside each other, lists of them, and text without quotes.
        "concatenated_string"
        | "chained_string"
        | "string_array"
        | "json_string_array"
        | "unquoted_string"
        | "string_scalar"
        | "info_string"
        | "escape_interpolation" => return None,
        "literal" => {
            let text = &source[node.byte_range()];
            return text.starts_with(['\'', '"']).then_some(Class::String);
        }
        "char_literal"
        | "character_literal"
        | "rune_literal"
        | "regex"
        | "regex_literal"
        | "regex_lit"
        | "str_lit"
        | "heredoc_body"
        | "heredoc_content"
        | "nowdoc"
        | "block_scalar"
        | "command_literal"
        | "AttValue"
        | "double_quote_scalar"
        | "single_quote_scalar" => return Some(Class::String),
        _ => {}
    }
    if kind.ends_with("interpolation") {
        Some(Class::Hole)
    } else if has("comment") || has("Comment") {
        Some(Class::Comment)
    } else if has("string") || (has("quoted") && !has("unquoted")) {
        Some(Class::String)
    } else {
        None
    }
}

/// A string whose end was not reached yet, or code inside it.
struct Open {
    end: usize,
    /// Where the piece of the string since the last code starts, and whether the string starts there. `None` for
    /// code.
    piece: Option<(usize, bool)>,
    /// Whether a caret at the end is outside.
    closed: bool,
}

/// `None` when the tree has an error inside `within`.
fn from_tree(
    language: &Language,
    source: &str,
    tree: &Tree,
    within: &Range<usize>,
) -> Option<Vec<Quiet>> {
    let mut parts = Vec::new();
    let mut open: Vec<Open> = Vec::new();
    let mut cursor = tree.walk();
    loop {
        let node = cursor.node();
        let range = node.byte_range();
        let reaches = range.end >= within.start && range.start <= within.end;
        if reaches && (node.is_error() || node.is_missing()) {
            return None;
        }
        while let Some(done) = open.pop_if(|held| held.end <= range.start) {
            finish(done, &mut parts);
        }
        let in_string = open.last().is_some_and(|held| held.piece.is_some());
        let mut enter = reaches;
        match reaches.then(|| class(&node, source)).flatten() {
            Some(Class::Comment) => {
                let text = source[range.clone()].trim_end_matches(['\n', '\r']);
                let block = language.comments.block;
                let block = block.is_some_and(|(mark, _)| text.starts_with(mark))
                    || !language
                        .comments
                        .line
                        .iter()
                        .any(|mark| text.starts_with(mark));
                let kind = if block {
                    QuietKind::BlockComment
                } else {
                    QuietKind::LineComment
                };
                parts.push(Quiet::whole(
                    range.start..range.start + text.len(),
                    kind,
                    block,
                ));
                enter = false;
            }
            Some(Class::Embedded) => {
                let script = Language::by_id("javascript").unwrap_or(language);
                let inside = scan_quiet(script, &source[range.clone()]);
                parts.extend(inside.into_iter().map(|part| {
                    let shifted =
                        |held: Range<usize>| held.start + range.start..held.end + range.start;
                    Quiet {
                        range: shifted(part.range),
                        carets: shifted(part.carets),
                        ..part
                    }
                }));
                enter = false;
            }
            Some(Class::String) if !in_string => open.push(Open {
                end: range.end,
                piece: Some((range.start, true)),
                closed: !node.kind().starts_with("heredoc") && node.kind() != "block_scalar",
            }),
            Some(Class::Hole) if in_string => {
                if let Some(held) = open.last_mut() {
                    if let Some((start, first)) = held.piece {
                        parts.push(Quiet::piece(start..range.start, first, false));
                    }
                    held.piece = Some((range.end, false));
                }
                open.push(Open {
                    end: range.end,
                    piece: None,
                    closed: true,
                });
            }
            _ => {}
        }
        if enter && cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                while let Some(done) = open.pop() {
                    finish(done, &mut parts);
                }
                parts.sort_by_key(|part| part.range.start);
                return Some(parts);
            }
        }
    }
}

fn finish(done: Open, parts: &mut Vec<Quiet>) {
    if let Some((start, first)) = done.piece {
        parts.push(Quiet::piece(start..done.end, first, done.closed));
    }
}
