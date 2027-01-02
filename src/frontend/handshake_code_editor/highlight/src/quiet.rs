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
    /// The comments and strings that reach into `source`, in order. `source` is the stretch from byte `from` on of a
    /// document, and the places count from the start of that document. `tree` is that of the whole document. Without
    /// one, or when it has an error there, `source` is read by the marks of the language.
    pub fn quiet_parts(&self, source: &str, from: usize, tree: Option<&Tree>) -> Vec<Quiet> {
        let whole = Stretch { source, from };
        tree.and_then(|tree| from_tree(self, &whole, tree))
            .unwrap_or_else(|| whole.scan(self, from..from + source.len()))
    }
}

/// A part of a document.
struct Stretch<'a> {
    source: &'a str,
    from: usize,
}

impl Stretch<'_> {
    /// What of `range` lies in this part.
    fn text(&self, range: &Range<usize>) -> &str {
        let inside = |at: usize| at.saturating_sub(self.from).min(self.source.len());
        let text = self.source.get(inside(range.start)..inside(range.end));
        text.unwrap_or_default()
    }

    fn scan(&self, language: &Language, range: Range<usize>) -> Vec<Quiet> {
        let start = range.start.max(self.from);
        let shifted = |held: Range<usize>| held.start + start..held.end + start;
        let parts = scan_quiet(language, self.text(&range)).into_iter();
        let parts = parts.map(|part| Quiet {
            range: shifted(part.range),
            carets: shifted(part.carets),
            ..part
        });
        parts.collect()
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
fn class(node: &Node, whole: &Stretch) -> Option<Class> {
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
            let text = whole.text(&node.byte_range());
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

/// `None` when the tree has an error in this part.
fn from_tree(language: &Language, whole: &Stretch, tree: &Tree) -> Option<Vec<Quiet>> {
    let within = whole.from..whole.from + whole.source.len();
    // What ends right before this part is needed too: a caret can stand in it.
    let first = within.start.saturating_sub(1);
    let mut parts = Vec::new();
    let mut open: Vec<Open> = Vec::new();
    let mut cursor = tree.walk();
    loop {
        let node = cursor.node();
        let range = node.byte_range();
        let behind = range.start > within.end;
        let reaches = range.end >= within.start && !behind;
        if reaches && (node.is_error() || node.is_missing()) {
            return None;
        }
        while let Some(done) = open.pop_if(|held| held.end <= range.start) {
            finish(done, &mut parts);
        }
        let in_string = open.last().is_some_and(|held| held.piece.is_some());
        let mut enter = reaches;
        match reaches.then(|| class(&node, whole)).flatten() {
            Some(Class::Comment) => {
                let text = whole.text(&range);
                let breaks = match range.end <= within.end {
                    true => text.len() - text.trim_end_matches(['\n', '\r']).len(),
                    false => 0,
                };
                // Of a comment that starts above this part the mark is not seen; only a block comment does that.
                let above = range.start < within.start;
                let block = language.comments.block;
                let block = above
                    || block.is_some_and(|(mark, _)| text.starts_with(mark))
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
                parts.push(Quiet::whole(range.start..range.end - breaks, kind, block));
                enter = false;
            }
            Some(Class::Embedded) => {
                let script = Language::by_id("javascript").unwrap_or(language);
                parts.extend(whole.scan(script, range.clone()));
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
        if enter && cursor.goto_first_child_for_byte(first).is_some() {
            continue;
        }
        while behind || !cursor.goto_next_sibling() {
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
