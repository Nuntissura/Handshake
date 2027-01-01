use std::path::Path;

use dprint_plugin_markdown::configuration::ConfigurationBuilder;
use dprint_plugin_markdown::{format_text, ArenaPool};
use percent_encoding::percent_decode_str;
use pulldown_cmark::{BrokenLink, CowStr, Event, LinkType, Options, Parser, Tag, TagEnd};

use crate::place::Lines;
use crate::{same, FormatError, FormatOptions, Problem, Severity};

fn rules() -> Options {
    Options::ENABLE_TABLES
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_YAML_STYLE_METADATA_BLOCKS
        | Options::ENABLE_MATH
        | Options::ENABLE_WIKILINKS
}

pub(crate) fn format(text: &str, options: &FormatOptions) -> Result<String, FormatError> {
    // Long lines stay long and code, HTML and the properties at the top stay as they are.
    let configuration = ConfigurationBuilder::new()
        .line_width(options.line_width as u32)
        .code_block_skip_format(true)
        .html_skip_format(true)
        .front_matter_skip_format(true)
        .build();
    let formatted = format_text(text, &configuration, &ArenaPool::default(), |_, _, _| Ok(None))
        .map_err(|error| FormatError::Syntax(error.to_string()))?
        .unwrap_or_else(|| text.to_owned());
    // Callouts, marked text, comments and block names of notes are no Markdown: a formatter that does not know them
    // puts a backslash before their signs, which ends their meaning.
    same(text, formatted, |text| Some((meaning(text), text.matches('\\').count())))
}

/// What is shown, with every row of spaces in running text as one.
fn meaning(text: &str) -> Vec<String> {
    let mut all = Vec::new();
    let mut words = String::new();
    let mut exact = false;
    for event in Parser::new_ext(text, rules()) {
        match &event {
            Event::Text(text) => {
                words.push_str(text);
                continue;
            }
            Event::SoftBreak => {
                words.push('\n');
                continue;
            }
            _ => {}
        }
        if !words.is_empty() {
            all.push(if exact { words.clone() } else { words.split_whitespace().collect::<Vec<_>>().join(" ") });
            // A space at the edge separates it from what comes next.
            if !exact {
                all.push(format!("{} {}", words.starts_with(char::is_whitespace), words.ends_with(char::is_whitespace)));
            }
            words.clear();
        }
        match &event {
            Event::Start(Tag::CodeBlock(_) | Tag::MetadataBlock(_)) => exact = true,
            Event::End(TagEnd::CodeBlock | TagEnd::MetadataBlock(_)) => exact = false,
            _ => {}
        }
        all.push(format!("{event:?}"));
    }
    all
}

pub(crate) fn check(text: &str, file: Option<&Path>) -> Vec<Problem> {
    let lines = Lines::of(text);
    let mut problems = Vec::new();
    let mut without_target = |link: BrokenLink<'_>| -> Option<(CowStr<'_>, CowStr<'_>)> {
        // `[text]` alone is mostly just text in brackets.
        if link.link_type == LinkType::Reference {
            let message = format!("there is no line \"[{}]: ...\" with the address", link.reference);
            problems.push(lines.problem(link.span, Severity::Warning, message));
        }
        None
    };
    let mut links = Vec::new();
    for (event, range) in
        Parser::new_with_broken_link_callback(text, rules(), Some(&mut without_target)).into_offset_iter()
    {
        if let Event::Start(Tag::Link { link_type, dest_url, .. } | Tag::Image { link_type, dest_url, .. }) = event {
            if !matches!(link_type, LinkType::WikiLink { .. } | LinkType::Autolink | LinkType::Email) {
                links.push((dest_url.into_string(), range));
            }
        }
    }
    if let Some(folder) = file.and_then(Path::parent) {
        for (target, range) in links {
            if !is_there(folder, &target) {
                let message = format!("there is no file \"{target}\"");
                problems.push(lines.problem(range, Severity::Warning, message));
            }
        }
    }
    problems.sort_by_key(|problem| problem.start);
    problems
}

/// True as well for everything that is not a file beside this one, such as an address on the web.
fn is_there(folder: &Path, target: &str) -> bool {
    let target = target.split(['#', '?']).next().unwrap_or_default();
    if target.is_empty() || target.contains(':') || target.starts_with(['/', '\\']) {
        return true;
    }
    folder.join(&*percent_decode_str(target).decode_utf8_lossy()).exists()
}
