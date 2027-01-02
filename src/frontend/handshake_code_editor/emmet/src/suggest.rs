//! What is offered while the person types.

use std::ops::Range;

use handshake_code_editor_snippets::Snippet;

use crate::extract::{extract, Filters};
use crate::{Emmet, Place, Syntax};

/// The elements of HTML, which are offered by their own names.
const ELEMENTS: &[&str] = &[
    "html", "head", "title", "base", "link", "meta", "style", "body", "article", "section", "nav", "aside", "h1", "h2",
    "h3", "h4", "h5", "h6", "header", "footer", "address", "main", "p", "hr", "pre", "blockquote", "ol", "ul", "li",
    "dl", "dt", "dd", "figure", "figcaption", "div", "a", "em", "strong", "small", "s", "cite", "q", "dfn", "abbr",
    "ruby", "rb", "rt", "rp", "time", "code", "var", "samp", "kbd", "sub", "sup", "i", "b", "u", "mark", "bdi", "bdo",
    "span", "br", "wbr", "ins", "del", "picture", "img", "iframe", "embed", "object", "param", "video", "audio",
    "source", "track", "map", "area", "table", "caption", "colgroup", "col", "tbody", "thead", "tfoot", "tr", "td", "th",
    "form", "label", "input", "button", "select", "datalist", "optgroup", "option", "textarea", "output", "progress",
    "meter", "fieldset", "legend", "details", "summary", "dialog", "script", "noscript", "template", "canvas", "slot",
    "data", "hgroup", "menu", "search", "lorem",
];

/// A suggestion in the place of the typed abbreviation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Suggestion {
    /// The bytes in the line that it takes the place of.
    pub range: Range<usize>,
    /// Shown in the list.
    pub label: String,
    pub snippet: Snippet,
}

/// Whether the text can be meant as an abbreviation, as VS Code judges it. Else every word would be one.
fn is_meant(typed: &str, syntax: Syntax) -> bool {
    let starts = |more: &str| typed.starts_with(|ch: char| ch.is_ascii_alphabetic() || more.contains(ch));
    if syntax.is_style() {
        let first = typed.strip_prefix('-').unwrap_or(typed);
        if let Some(color) = typed.strip_prefix('#') {
            return (1..=6).contains(&color.len()) && color.chars().all(|ch| ch.is_ascii_hexdigit());
        }
        // `div#` is the start of a rule.
        let element = typed.split_once('#').is_some_and(|(name, _)| ELEMENTS.contains(&name));
        return !element && first.starts_with(|ch: char| ch.is_ascii_alphabetic() || matches!(ch, '!' | '@'));
    }
    if typed.starts_with('!') {
        return typed.chars().all(|ch| ch == '!');
    }
    // `(a remark)` is text. A group stands beside a sign.
    let group = |at: usize| {
        let before = typed[..at].chars().next_back();
        let end = typed[at..].find(')').map(|end| at + end + 1);
        before.is_some_and(|ch| ">+*^".contains(ch))
            || end.is_some_and(|end| typed[end..].starts_with(['>', '+', '*', '^']))
    };
    let (mut depth, mut is_text) = (0_usize, false);
    for (at, ch) in typed.char_indices() {
        match ch {
            '{' | '[' => depth += 1,
            '}' | ']' => depth = depth.saturating_sub(1),
            '(' if depth == 0 => is_text |= !group(at),
            _ => {}
        }
    }
    let mark = if syntax == Syntax::Jsx { "!([#." } else { "!([#.{" };
    let other = ["{%", "{#", "{{"].iter().any(|start| typed.starts_with(start));
    !is_text && !other && starts(mark) && typed.contains(|ch: char| ch.is_ascii_alphabetic() || ch == '.')
}

impl Emmet {
    /// A word that only becomes a tag or a property of its own name.
    fn is_noise(&self, typed: &str, snippet: &Snippet, syntax: Syntax) -> bool {
        if syntax.is_style() {
            let plain = |text: &str| text.replace(char::is_whitespace, "");
            let (between, after) = crate::css::signs(syntax, &self.settings);
            let name = typed.trim_end_matches(':');
            return snippet.body == format!("{name}{between}${{0}}{after}")
                || plain(&snippet.body) == plain(&format!("{typed}{after}"));
        }
        let small = typed.to_lowercase();
        if ELEMENTS.contains(&small.as_str()) {
            return syntax == Syntax::Xml;
        }
        if self.names(syntax).contains_key(typed) && syntax != Syntax::Xml || typed == "." {
            return false;
        }
        let named = typed.contains(['-', ':']) && !typed.contains("--") && !typed.contains("::") && !typed.ends_with(':');
        if named {
            return false;
        }
        if typed.chars().all(|ch| ch == '.') {
            return true;
        }
        // The end of a sentence is no class.
        if let Some(word) = typed.strip_suffix('.').filter(|word| word.chars().all(|ch| ch.is_ascii_alphanumeric())) {
            return !ELEMENTS.contains(&word);
        }
        let component = syntax == Syntax::Jsx
            && typed.starts_with(|ch: char| ch.is_ascii_uppercase())
            && typed.chars().all(|ch| ch.is_ascii_alphanumeric());
        !component && snippet.body.eq_ignore_ascii_case(&format!("<{typed}>${{0}}</{typed}>"))
    }

    /// The suggestions at a column, in bytes, of a line. The one for what is typed comes first. `place` counts only
    /// for a style sheet; the host knows it from the code around the cursor, and does not ask in a comment or a text.
    pub fn suggest(&self, line: &str, column: usize, syntax: Syntax, place: Place) -> Vec<Suggestion> {
        let Some(found) = extract(line, column, syntax.is_style()) else { return Vec::new() };
        let typed = found.abbreviation.as_str();
        // The name of a tag that is being typed.
        if !syntax.is_style() && line[..found.range.start].ends_with(['<', '/']) {
            return Vec::new();
        }
        let of = |abbreviation: &str, label: String| {
            let snippet = self.expand(abbreviation, syntax, found.filters, place).ok()?;
            (!snippet.body.is_empty()).then(|| Suggestion { range: found.range.clone(), label, snippet })
        };
        let mut all = Vec::new();
        if syntax.is_style() && typed.len() > 1 && "!important".starts_with(typed) {
            // Only the whole word is an abbreviation.
            let label = "!important".to_owned();
            return of("!", label).into_iter().collect();
        }
        if is_meant(typed, syntax) {
            let label = if syntax.is_style() { String::new() } else { line[found.range.clone()].to_owned() };
            all.extend(of(typed, label).filter(|own| !self.is_noise(typed, &own.snippet, syntax)));
        }
        if syntax.is_style() {
            // A long name that is the start of a property is that property.
            if typed.len() > 4 && self.css.starts_property(typed) {
                return Vec::new();
            }
            for own in &mut all {
                own.label = shown(&own.snippet.body);
            }
            // The letters must be in the result: `width` is not `widows`.
            all.retain(|own| {
                typed.contains(|ch: char| ch.is_ascii_digit()) || {
                    let mut rest = own.label.chars().flat_map(char::to_lowercase);
                    typed.to_lowercase().chars().all(|letter| rest.any(|ch| ch == letter))
                }
            });
            // The own names of the person that start like this.
            let own = self.settings.css_snippets.keys().flat_map(|names| names.split('|'));
            let more: Vec<_> = own
                .filter(|name| *name != typed && name.starts_with(typed))
                .filter_map(|name| of(name, name.to_owned()))
                .collect();
            all.extend(more);
            return all;
        }
        if syntax == Syntax::Xml {
            return all;
        }
        // The names that start like the last one.
        let last = typed.rfind(['>', '+']).map_or(0, |at| at + 1);
        let (before, start) = typed.split_at(last);
        if start.is_empty() || !start.chars().all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | ':' | '_' | '!')) {
            return all;
        }
        let elements = ELEMENTS.iter().copied();
        let snippets = self.names(syntax).keys().map(String::as_str).filter(|name| !ELEMENTS.contains(name));
        let small = start.to_lowercase();
        let more = elements.chain(snippets).filter(|name| *name != small && name.starts_with(&small));
        let more: Vec<_> = more.filter_map(|name| of(&format!("{before}{name}"), name.to_owned())).collect();
        // `link:m` is the start of `link:manifest` and not an element with that name.
        let plain = format!("<{typed}>${{0}}</{typed}>");
        if typed.contains(':') && !more.is_empty() {
            all.retain(|own| own.snippet.body != plain);
        }
        all.extend(more);
        all
    }

    /// The abbreviation that a person typed in a field, such as the one for wrapping.
    pub fn read(typed: &str) -> (&str, Filters) {
        crate::extract::filters(typed.trim())
    }
}

/// The body of a snippet as the person sees it.
fn shown(body: &str) -> String {
    let (mut out, mut rest) = (String::new(), body.chars().peekable());
    while let Some(ch) = rest.next() {
        match ch {
            '\\' => out.extend(rest.next()),
            '$' if rest.next_if_eq(&'{').is_some() => {
                while rest.next_if(char::is_ascii_digit).is_some() {}
                rest.next_if_eq(&':');
            }
            // The end of a field; a brace of the text has a `\` before it.
            '}' => {}
            _ => out.push(ch),
        }
    }
    out
}
