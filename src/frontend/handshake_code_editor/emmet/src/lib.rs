//! Emmet: short names that become HTML and CSS, and actions on the tags of a text.
//!
//! The rules and the files in `tables` are those of Emmet by Sergey Chikuyonok, whose licence is [`LICENCE`].

mod abbreviation;
mod css;
mod extract;
mod html;
mod look;
mod lorem;
mod pieces;
mod resolve;
mod suggest;
mod tags;
mod template;
mod tree;

use std::collections::BTreeMap;

use handshake_code_editor_snippets::Snippet;

pub use css::Place;
pub use extract::{extract, Extracted, Filters};
pub use suggest::Suggestion;
pub use tags::{Edit, Tag, Tags};

/// The licence of Emmet, for the list of licences.
pub const LICENCE: &str = include_str!("../tables/EMMET-LICENSE.txt");

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Syntax {
    Html,
    Xml,
    Xsl,
    Jsx,
    Vue,
    Pug,
    Haml,
    Slim,
    Css,
    Scss,
    Less,
    Sass,
    Stylus,
}

/// How an element without content ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Closing {
    /// `<br>`
    Html,
    /// `<br />`
    Xhtml,
    /// `<br/>`
    Xml,
}

impl Syntax {
    /// By the name that VS Code gives a language; `None` for one without Emmet.
    pub fn of_language(language: &str) -> Option<Self> {
        Some(match language {
            "html" | "handlebars" | "php" | "razor" | "svelte" | "twig" | "jinja" | "jinja-html" | "erb" => Self::Html,
            "xml" => Self::Xml,
            "xsl" => Self::Xsl,
            "javascriptreact" | "typescriptreact" => Self::Jsx,
            "vue" | "vue-html" => Self::Vue,
            "pug" | "jade" => Self::Pug,
            "haml" => Self::Haml,
            "slim" => Self::Slim,
            "css" => Self::Css,
            "scss" => Self::Scss,
            "less" => Self::Less,
            "sass" => Self::Sass,
            "stylus" => Self::Stylus,
            _ => return None,
        })
    }

    /// By the name that Emmet itself gives a syntax, as in the profiles of VS Code.
    pub fn named(name: &str) -> Option<Self> {
        match name {
            "jsx" => Some(Self::Jsx),
            "html" | "xml" | "xsl" | "vue" | "pug" | "haml" | "slim" | "css" | "scss" | "less" | "sass" | "stylus" => {
                Self::of_language(name)
            }
            _ => None,
        }
    }

    pub fn is_style(self) -> bool {
        matches!(self, Self::Css | Self::Scss | Self::Less | Self::Sass | Self::Stylus)
    }

    fn closing(self) -> Closing {
        match self {
            Self::Jsx => Closing::Xhtml,
            Self::Xml | Self::Xsl => Closing::Xml,
            _ => Closing::Html,
        }
    }
}

/// How the letters of a name are written.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Case {
    #[default]
    AsTyped,
    Lower,
    Upper,
}

/// What is different for one syntax. `None`: as in [`Settings`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Profile {
    pub tag_case: Case,
    pub attribute_case: Case,
    pub single_quotes: bool,
    /// No line breaks between elements or properties.
    pub one_line: bool,
    pub inline_break: Option<usize>,
    pub short_booleans: Option<bool>,
    pub closing: Option<Closing>,
    /// These filters always work.
    pub filters: Filters,
    /// Other names for attributes, over those of JSX and Vue. `class*` is a class that comes from two dots.
    pub attribute_names: BTreeMap<String, String>,
    /// The object that the value of an attribute is a part of, such as `styles` for `class*` in JSX.
    pub value_prefixes: BTreeMap<String, String>,
}

/// The comment that the filter `c` adds to an element. `[#ID]` is the value of `id` with a `#` before it, and nothing
/// when there is none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Comment {
    /// An element with one of these attributes gets it.
    pub triggers: Vec<String>,
    pub before: String,
    pub after: String,
}

/// What the person can set. The start values are those of VS Code.
#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    /// Own names for HTML, each for an abbreviation.
    pub html_snippets: BTreeMap<String, String>,
    /// Own names for style sheets: `property: value|value`, or code with fields.
    pub css_snippets: BTreeMap<String, String>,
    /// For `${name}`.
    pub variables: BTreeMap<String, String>,
    /// `None`: as the language has it.
    pub closing: Option<Closing>,
    /// `<input disabled>` in the place of `disabled="disabled"`.
    pub short_booleans: bool,
    /// So many inline elements beside each other get lines of their own. 0: never.
    pub inline_break: usize,
    /// How well a short name of a style must fit, from 0 to 1.
    pub least_score: f64,
    pub whole_unit: String,
    pub float_unit: String,
    /// Short names of units.
    pub units: BTreeMap<String, String>,
    /// The attributes that are typed come before those of a snippet.
    pub typed_attributes_first: bool,
    /// The content of these elements is not indented.
    pub not_indented: Vec<String>,
    /// These elements get a line for their content also when they are empty.
    pub always_opened: Vec<String>,
    /// Between the block and the element in a class of the BEM method.
    pub element_separator: String,
    pub modifier_separator: String,
    pub comment: Comment,
    /// `#fff` in the place of `#ffffff`.
    pub short_colors: bool,
    /// Between the name and the value of a style, where it is not as the language has it.
    pub value_separators: BTreeMap<Syntax, String>,
    pub property_ends: BTreeMap<Syntax, String>,
    pub profiles: BTreeMap<Syntax, Profile>,
}

impl Default for Settings {
    fn default() -> Self {
        let pairs = |pairs: &[(&str, &str)]| {
            pairs.iter().map(|(name, value)| ((*name).to_owned(), (*value).to_owned())).collect()
        };
        Self {
            html_snippets: BTreeMap::new(),
            css_snippets: BTreeMap::new(),
            variables: pairs(&[("lang", "en"), ("locale", "en-US"), ("charset", "UTF-8")]),
            closing: None,
            short_booleans: false,
            inline_break: 0,
            least_score: 0.3,
            whole_unit: "px".to_owned(),
            float_unit: "em".to_owned(),
            units: pairs(&[("e", "em"), ("p", "%"), ("x", "ex"), ("r", "rem")]),
            typed_attributes_first: false,
            not_indented: vec!["html".to_owned()],
            always_opened: vec!["body".to_owned()],
            element_separator: "__".to_owned(),
            modifier_separator: "_".to_owned(),
            comment: Comment {
                triggers: vec!["id".to_owned(), "class".to_owned()],
                before: String::new(),
                after: "\n<!-- /[#ID][.CLASS] -->".to_owned(),
            },
            short_colors: true,
            value_separators: BTreeMap::new(),
            property_ends: BTreeMap::new(),
            profiles: BTreeMap::new(),
        }
    }
}

/// The names with what they stand for. Several names of one snippet have `|` between them.
fn table(data: &str, own: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let data: BTreeMap<String, String> = serde_json::from_str(data).unwrap_or_default();
    // An own name can stand for finished code.
    let code = |text: &str| if text.starts_with('<') && text.ends_with('>') { format!("{{{text}}}") } else { text.to_owned() };
    data.iter()
        .chain(own)
        .flat_map(|(names, text)| names.split('|').map(move |name| (name.to_owned(), code(text))))
        .collect()
}

/// Expands abbreviations with one set of settings. Making it reads the tables, so keep it.
#[derive(Debug, Clone)]
pub struct Emmet {
    settings: Settings,
    html: BTreeMap<String, String>,
    xsl: BTreeMap<String, String>,
    pug: BTreeMap<String, String>,
    css: css::Snippets,
}

impl Default for Emmet {
    fn default() -> Self {
        Self::new(Settings::default())
    }
}

impl Emmet {
    pub fn new(settings: Settings) -> Self {
        let html = table(include_str!("../tables/html.json"), &settings.html_snippets);
        let mut xsl = html.clone();
        xsl.extend(table(include_str!("../tables/xsl.json"), &settings.html_snippets));
        let mut pug = html.clone();
        if !settings.html_snippets.contains_key("!!!") {
            pug.insert("!!!".to_owned(), "{doctype html}".to_owned());
        }
        let css = css::Snippets::new(&table(include_str!("../tables/css.json"), &settings.css_snippets));
        Self { settings, html, xsl, pug, css }
    }

    fn names(&self, syntax: Syntax) -> &BTreeMap<String, String> {
        match syntax {
            Syntax::Xsl => &self.xsl,
            Syntax::Pug => &self.pug,
            _ => &self.html,
        }
    }

    /// What an abbreviation stands for, with tabs for its indentation. `place` counts only for a style sheet. The
    /// error is a sentence for the person.
    pub fn expand(&self, abbreviation: &str, syntax: Syntax, filters: Filters, place: Place) -> Result<Snippet, String> {
        let body = if syntax.is_style() {
            let resolver = css::Resolver { snippets: &self.css, settings: &self.settings, place };
            let is_value = matches!(place, Place::ValueOf(_));
            css::write(&resolver.all(css::read(abbreviation, is_value)?), syntax, &self.settings).body()
        } else {
            self.markup(abbreviation, None, syntax, filters)?
        };
        Ok(snippet(abbreviation, body))
    }

    /// The abbreviation around a text, which comes without the indentation that all its lines share. An element with
    /// a bare `*` takes one line each, and `$#` is the place for it.
    pub fn wrap(&self, abbreviation: &str, text: &str, syntax: Syntax, filters: Filters) -> Result<Snippet, String> {
        if syntax.is_style() {
            return Err("Wrapping works in HTML and the languages like it.".to_owned());
        }
        let lines: Vec<String> = text
            .trim_end()
            .lines()
            .map(|line| if filters.trim { without_mark(line).to_owned() } else { line.to_owned() })
            .collect();
        Ok(snippet(abbreviation, self.markup(abbreviation, Some(&lines), syntax, filters)?))
    }

    fn markup(
        &self,
        abbreviation: &str,
        lines: Option<&[String]>,
        syntax: Syntax,
        filters: Filters,
    ) -> Result<String, String> {
        let look = look::Look::new(&self.settings, syntax);
        let filters = Filters {
            comments: filters.comments || look.filters.comments,
            bem: filters.bem || look.filters.bem,
            trim: filters.trim || look.filters.trim,
        };
        let items = abbreviation::read(abbreviation, syntax == Syntax::Jsx)?;
        let variables = &self.settings.variables;
        let nodes = tree::Unroll::new(variables, lines, true).all(&items);
        let none = BTreeMap::new();
        let snippets = if syntax == Syntax::Xml { &none } else { self.names(syntax) };
        let nodes = resolve::Resolver { snippets, settings: &self.settings, syntax, bem: filters.bem }.all(nodes);
        let out = match syntax {
            Syntax::Pug | Syntax::Haml | Syntax::Slim => template::write(&nodes, syntax, &look),
            _ => html::Writer { settings: &self.settings, look, syntax, comments: filters.comments }.all(&nodes),
        };
        Ok(out.body())
    }
}

/// A line of a list without its mark, such as `1.` or `-`.
fn without_mark(line: &str) -> &str {
    let text = line.trim_start();
    let rest = text.trim_start_matches(|ch: char| ch.is_ascii_digit());
    if let Some(rest) = rest.strip_prefix(['.', ')']).filter(|_| rest.len() < text.len()) {
        return rest.trim_start();
    }
    text.trim_start_matches(['-', '*', '\u{2022}', '#', '\u{a0}', ' ', '\t'])
}

fn snippet(name: &str, body: String) -> Snippet {
    Snippet {
        name: name.to_owned(),
        prefixes: vec![name.to_owned()],
        body,
        description: "Emmet Abbreviation".to_owned(),
        languages: Vec::new(),
        is_file_template: false,
    }
}
