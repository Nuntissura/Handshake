//! Colours by the grammars of Visual Studio Code, for languages without a good tree-sitter grammar.
//!
//! The text is coloured line by line. What every line starts with is kept, so after an edit only the lines that can
//! have changed are read.

use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use ferriki_textmate::{parse_raw_grammar, Grammar, StateStack, SyncRegistry, Token};

use crate::worker::Job;
use crate::{HighlightScope, HighlightSpan};

/// A longer line stays plain, as in Visual Studio Code.
const LONGEST_LINE: usize = 20_000;
/// After this long a line gets no further colours. One search for one pattern is not broken off.
const LINE_LIMIT: Duration = Duration::from_millis(100);
/// With more such lines the grammar does not suit the text, and the word scan takes over.
const MOST_SLOW_LINES: usize = 20;

macro_rules! files {
    ($($file:literal)*) => {
        /// The grammars. Those from `sassdoc` on are there because others contain
        /// them.
        const FILES: &[&str] = &[
            $(include_str!(concat!("../textmate/", $file, ".tmLanguage.json")),)*
        ];
    };
}

files! {
    "scss"
    "less"
    "perl"
    "perl6"
    "groovy"
    "dotenv"
    "ignore"
    "git-commit"
    "git-rebase"
    "log"
    "asp-vb-net"
    "cshtml"
    "Handlebars"
    "pug"
    "coffeescript"
    "LaTeX"
    "TeX"
    "Bibtex"
    "shaderlab"
    "sassdoc"
    "hlsl"
    "html"
    "html-derivative"
    "css"
    "JavaScript"
    "csharp"
    "diff"
}

struct Line {
    text: Box<str>,
    /// What the line starts in. `None` while the line was not read yet.
    start: Option<Arc<StateStack>>,
    /// What the next line starts in.
    end: Arc<StateStack>,
    /// Places count from the start of the line.
    spans: Box<[HighlightSpan]>,
    slow: bool,
}

/// The colours of one document.
pub(crate) struct TextMate {
    scope: &'static str,
    grammar: Option<Rc<Grammar>>,
    lines: Vec<Line>,
}

impl TextMate {
    pub fn new(scope: &'static str) -> Self {
        Self {
            scope,
            grammar: None,
            lines: Vec::new(),
        }
    }

    /// The colours of `text`, or `None` when the job was over before. An error when the grammar cannot be used.
    pub fn colour(
        &mut self,
        text: &str,
        job: &Job,
    ) -> Result<Option<Vec<HighlightSpan>>, &'static str> {
        let grammar = match &self.grammar {
            Some(grammar) => grammar,
            None => {
                let grammar = grammar(self.scope).ok_or("it does not load")?;
                self.grammar.insert(grammar)
            }
        };
        fit(&mut self.lines, text);
        let seen = job.seen();
        // Where the seen lines start: in the text and in `lines`.
        let (mut seen_from, mut near) = ((0, 0), None);
        let mut state = StateStack::null();
        let (mut at, mut slow) = (0, 0);
        for index in 0..self.lines.len() {
            let line = &mut self.lines[index];
            let start = line.start.as_ref();
            if !start.is_some_and(|start| start.equals(&state)) {
                if job.is_over() {
                    return Ok(None);
                }
                if !read(grammar, line, &state) {
                    return Err("it has a wrong pattern");
                }
            }
            slow += usize::from(line.slow);
            if slow > MOST_SLOW_LINES {
                return Err("it takes too long");
            }
            state = Arc::clone(&line.end);
            if at <= seen.start {
                seen_from = (at, index);
            }
            at += line.text.len();
            if near.is_none() && at >= seen.end.min(text.len()) {
                let (from, first) = seen_from;
                near = Some(from..at);
                job.give_near(from..at, together(&self.lines[first..=index], from));
            }
        }
        Ok(Some(together(&self.lines, 0)))
    }
}

/// The spans of `lines`, the first of which starts at byte `at` of the text.
fn together(lines: &[Line], mut at: usize) -> Vec<HighlightSpan> {
    let mut spans = Vec::with_capacity(lines.iter().map(|line| line.spans.len()).sum());
    for line in lines {
        spans.extend(line.spans.iter().map(|span| HighlightSpan {
            byte_range: at + span.byte_range.start..at + span.byte_range.end,
            scope: span.scope,
        }));
        at += line.text.len();
    }
    spans
}

/// The grammar of `scope`, with the ones that it contains and the ones in them.
fn grammar(scope: &str) -> Option<Rc<Grammar>> {
    let name = |source: &'static str| {
        let (_, rest) = source.split_once("\"scopeName\": \"")?;
        rest.split('"').next()
    };
    let mut needed = vec![*FILES.iter().find(|source| name(source) == Some(scope))?];
    let mut next = 0;
    while let Some(held) = needed.get(next).copied() {
        next += 1;
        for source in FILES {
            let contains = name(source).is_some_and(|name| {
                held.contains(&format!("\"{name}\"")) || held.contains(&format!("\"{name}#"))
            });
            if contains && !needed.iter().any(|known| std::ptr::eq(*known, *source)) {
                needed.push(source);
            }
        }
    }
    let mut registry = SyncRegistry::new(None, None).ok()?;
    for source in needed {
        // In a set, Oniguruma reads `\p` without a brace as the letter; this engine refuses it. Log files have it.
        let source = source.replace(r"\\p]", "p]");
        // The name says that it is JSON.
        let grammar = parse_raw_grammar(&source, Some("grammar.json")).ok()?;
        registry.add_grammar(grammar, Vec::new());
    }
    registry
        .grammar_for_scope_name(scope, Default::default())
        .ok()?
}

/// Makes `lines` those of `text`, and keeps the ones before and behind the change.
fn fit(lines: &mut Vec<Line>, text: &str) {
    let now: Vec<&str> = text.split_inclusive('\n').collect();
    let same = |(line, text): &(&Line, &&str)| *line.text == ***text;
    let before = lines.iter().zip(&now).take_while(same).count();
    let (old_rest, new_rest) = (&lines[before..], &now[before..]);
    let behind = old_rest.iter().rev().zip(new_rest.iter().rev());
    let behind = behind.take_while(same).count();
    let changed = now[before..now.len() - behind].iter().map(|text| Line {
        text: Box::from(*text),
        start: None,
        end: StateStack::null(),
        spans: Box::default(),
        slow: false,
    });
    let old = before..lines.len() - behind;
    lines.splice(old, changed);
}

/// Colours `line`, which starts in `state`. `false` when the grammar cannot be used.
fn read(grammar: &Grammar, line: &mut Line, state: &Arc<StateStack>) -> bool {
    line.start = Some(Arc::clone(state));
    line.end = Arc::clone(state);
    line.spans = Box::default();
    let text = line.text.trim_end_matches(['\n', '\r']);
    if text.len() > LONGEST_LINE {
        return true;
    }
    let limit = LINE_LIMIT.as_millis() as u64;
    // The first time a line can be slow because its patterns are prepared.
    for _ in 0..2 {
        let Ok(result) = grammar.tokenize_line(text, Some(Arc::clone(state)), limit) else {
            return false;
        };
        line.slow = result.stopped_early;
        line.spans = spans(text, &result.tokens).into();
        // The state within a line that was not read to its end says nothing about the next line.
        if !line.slow {
            line.end = result.rule_stack;
            break;
        }
    }
    true
}

/// The tokens count in UTF-16 units.
fn spans(text: &str, tokens: &[Token]) -> Vec<HighlightSpan> {
    let mut spans: Vec<HighlightSpan> = Vec::new();
    let mut characters = text.char_indices();
    let (mut units, mut at) = (0, 0);
    let mut byte_of = |unit: usize| {
        while units < unit {
            let Some((start, character)) = characters.next() else {
                break;
            };
            units += character.len_utf16();
            at = start + character.len_utf8();
        }
        at
    };
    for token in tokens {
        let byte_range = byte_of(token.start_index)..byte_of(token.end_index);
        let Some(scope) = scope_of(&token.scopes).filter(|_| !byte_range.is_empty()) else {
            continue;
        };
        match spans.last_mut() {
            Some(last) if last.scope == scope && last.byte_range.end == byte_range.start => {
                last.byte_range.end = byte_range.end;
            }
            _ => spans.push(HighlightSpan { byte_range, scope }),
        }
    }
    spans
}

/// The innermost scope that says something counts.
fn scope_of(scopes: &[String]) -> Option<HighlightScope> {
    use HighlightScope::*;
    // A longer name stands before the shorter one that it starts with.
    const NAMES: &[(&str, Option<HighlightScope>)] = &[
        ("log.error", Some(Keyword)),
        ("log.warning", Some(Number)),
        ("log.info", Some(Function)),
        ("log.debug", Some(Type)),
        ("comment", Some(Comment)),
        // Code inside a string, or a language inside another one.
        ("meta.embedded", None),
        ("meta.interpolation", None),
        ("meta.template.expression", None),
        ("source", None),
        ("string", Some(String)),
        ("constant.character", Some(String)),
        ("constant.numeric", Some(Number)),
        ("constant.other.color", Some(Number)),
        ("constant.regexp", Some(String)),
        ("constant", Some(Keyword)),
        ("keyword.operator", Some(Operator)),
        ("keyword.other.unit", Some(Number)),
        ("keyword", Some(Keyword)),
        ("storage", Some(Keyword)),
        ("entity.name.function", Some(Function)),
        ("entity.name.tag", Some(Keyword)),
        ("entity.name.section", Some(Keyword)),
        ("entity", Some(Type)),
        ("support.function", Some(Function)),
        ("support.constant", Some(Keyword)),
        ("support.variable", Some(Other)),
        ("support", Some(Type)),
        ("variable", Some(Other)),
        ("markup.heading", Some(Keyword)),
        ("markup.inserted", Some(String)),
        ("markup.deleted", Some(Keyword)),
        ("markup.changed", Some(Type)),
        ("markup.inline.raw", Some(String)),
        ("markup.underline.link", Some(Function)),
    ];
    for scope in scopes.iter().rev() {
        let fits = |name: &str| {
            scope
                .strip_prefix(name)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
        };
        if let Some((_, found)) = NAMES.iter().find(|(name, _)| fits(name)) {
            return *found;
        }
    }
    None
}
