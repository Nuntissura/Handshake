//! Which schema belongs to a document.

use std::ops::Range;

use lsp_types::Url;

use crate::cursor::json::Tokens;
use crate::Language;

/// By the end of the path, in small letters. A `*` stands for a part of a name. The first that fits counts.
/// The addresses for JSON are those of VS Code, and those for YAML are in the catalogue of schemastore.org.
const JSON: &[(&str, &str)] = &[
    (".schema.json", "http://json-schema.org/draft-07/schema"),
    ("/package.json", "https://www.schemastore.org/package"),
    ("/tsconfig.json", "https://www.schemastore.org/tsconfig"),
    ("/tsconfig.*.json", "https://www.schemastore.org/tsconfig"),
    ("/tsconfig-*.json", "https://www.schemastore.org/tsconfig"),
    ("/jsconfig.json", "https://www.schemastore.org/jsconfig"),
    ("/jsconfig.*.json", "https://www.schemastore.org/jsconfig"),
    ("/.babelrc", "https://www.schemastore.org/babelrc"),
    ("/.babelrc.json", "https://www.schemastore.org/babelrc"),
    ("/babel.config.json", "https://www.schemastore.org/babelrc"),
    ("/bower.json", "https://www.schemastore.org/bower"),
    ("/.bowerrc", "https://www.schemastore.org/bowerrc"),
    ("/composer.json", "https://getcomposer.org/schema.json"),
    ("/.swcrc", "https://swc.rs/schema.json"),
    ("/typedoc.json", "https://typedoc.org/schema.json"),
    ("/devcontainer.json", DEV_CONTAINER),
    ("/.devcontainer.json", DEV_CONTAINER),
    (".css-data.json", "https://raw.githubusercontent.com/microsoft/vscode-css-languageservice/master/docs/customData.schema.json"),
    (".html-data.json", "https://raw.githubusercontent.com/microsoft/vscode-html-languageservice/master/docs/customData.schema.json"),
];

const DEV_CONTAINER: &str =
    "https://raw.githubusercontent.com/devcontainers/spec/main/schemas/devContainer.schema.json";
const COMPOSE: &str = "https://raw.githubusercontent.com/compose-spec/compose-spec/main/schema/compose-spec.json";

const YAML: &[(&str, &str)] = &[
    ("/.github/workflows/*.yml", "https://www.schemastore.org/github-workflow.json"),
    ("/.github/workflows/*.yaml", "https://www.schemastore.org/github-workflow.json"),
    ("/action.yml", "https://www.schemastore.org/github-action.json"),
    ("/action.yaml", "https://www.schemastore.org/github-action.json"),
    ("/compose.yml", COMPOSE),
    ("/compose.yaml", COMPOSE),
    ("/compose.*.yml", COMPOSE),
    ("/compose.*.yaml", COMPOSE),
    ("/docker-compose.yml", COMPOSE),
    ("/docker-compose.yaml", COMPOSE),
    ("/docker-compose.*.yml", COMPOSE),
    ("/docker-compose.*.yaml", COMPOSE),
];

/// Where the schema of a document is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Address {
    /// Without a part after `#`.
    pub url: Url,
    /// Where the document itself names it, in bytes of the text. Nothing when it follows from the name of the file.
    pub named: Option<Range<usize>>,
}

pub fn address_for(language: Language, document: &Url, text: &str) -> Option<Address> {
    let own = match language {
        Language::Json => Tokens::of(text).top_value("$schema"),
        Language::Yaml => in_comment(text),
    };
    let own = own.and_then(|(own, place)| Some(Address { url: document.join(&own).ok()?, named: Some(place) }));
    let path = document.path().to_ascii_lowercase();
    let table = if language == Language::Json { JSON } else { YAML };
    let known = || {
        let (_, address) = table.iter().find(|(end, _)| fits(&path, end))?;
        Some(Address { url: Url::parse(address).ok()?, named: None })
    };
    let mut address = own.or_else(known)?;
    address.url.set_fragment(None);
    Some(address)
}

/// `# yaml-language-server: $schema=<address>`, which the other editors read too.
fn in_comment(text: &str) -> Option<(String, Range<usize>)> {
    let comments = text.lines().map(str::trim).take_while(|line| line.is_empty() || line.starts_with(['#', '%', '-']));
    let named = comments.filter_map(|line| line.strip_prefix('#')?.trim().strip_prefix("yaml-language-server:"));
    let address = named.filter_map(|line| line.split_once("$schema=")?.1.split_whitespace().next()).next()?;
    let start = text.find(&format!("$schema={address}"))? + "$schema=".len();
    Some((address.to_owned(), start..start + address.len()))
}

fn fits(path: &str, end: &str) -> bool {
    let Some((start, end)) = end.split_once('*') else { return path.ends_with(end) };
    path.strip_suffix(end).and_then(|path| path.rfind(start).map(|at| &path[at + start.len()..]))
        .is_some_and(|between| !between.is_empty() && !between.contains('/'))
}
