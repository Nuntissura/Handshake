//! JSON and YAML by their schema: what does not fit, and what may stand at the caret.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use handshake_code_editor_builtin_languages::Builtin;
use handshake_code_editor_panels_model::path_from_lsp_uri;
use handshake_code_editor_schemas::{address_for, Address, Language, Schema, Suggestion, SuggestionKind};
use lsp_types::{CompletionItemKind, Diagnostic, DiagnosticSeverity, Position, Range, TextEdit, Url};

use crate::documents::Document;
use crate::features::{rank, Completion};
use crate::server::Shared;
use crate::spec::project_root;
use crate::text::{byte_at, position_after};

pub(crate) fn has_schemas(builtin: Builtin) -> Option<Language> {
    match builtin {
        Builtin::Json | Builtin::JsonWithComments => Some(Language::Json),
        Builtin::Yaml => Some(Language::Yaml),
        _ => None,
    }
}

/// Nothing when it has none, or when one would have to be read and the person has not trusted the folder.
async fn schema_of(
    shared: &Shared,
    language: Language,
    document: &Document,
) -> Option<(Address, Result<Arc<Schema>, String>)> {
    let uri = Url::parse(&document.uri).ok()?;
    let address = address_for(language, &uri, &document.text)?;
    let path: Option<PathBuf> = path_from_lsp_uri(&uri).filter(|path| path.is_absolute());
    let trusted = path.is_some_and(|path: PathBuf| shared.trust.is_trusted(&project_root(Path::new(&path), &[])));
    let schema = shared.schemas.schema(&address.url, trusted).await?;
    Some((address, schema))
}

pub(crate) async fn check(shared: &Shared, builtin: Builtin, document: &Document) -> Vec<Diagnostic> {
    let Some(language) = has_schemas(builtin) else { return Vec::new() };
    let Some((address, schema)) = schema_of(shared, language, document).await else { return Vec::new() };
    let text = Arc::clone(&document.text);
    let found = tokio::task::spawn_blocking(move || {
        let report = |severity, range: std::ops::Range<usize>, message| {
            let start = position_after(Position::default(), &text[..range.start]);
            Diagnostic {
                range: Range::new(start, position_after(start, &text[range])),
                severity: Some(severity),
                source: Some("Handshake".to_owned()),
                message,
                ..Diagnostic::default()
            }
        };
        match schema {
            Ok(schema) => {
                let found = schema.check(language, &text).into_iter();
                found.map(|found| report(DiagnosticSeverity::WARNING, found.range, found.message)).collect()
            }
            Err(why) => match address.named {
                Some(place) => vec![report(DiagnosticSeverity::WARNING, place, why)],
                None => vec![report(DiagnosticSeverity::INFORMATION, 0..0, why)],
            },
        }
    });
    found.await.unwrap_or_default()
}

/// The best first.
pub(crate) async fn complete(
    shared: &Shared,
    builtin: Builtin,
    document: &Document,
    position: Position,
) -> Vec<Completion> {
    let Some(language) = has_schemas(builtin) else { return Vec::new() };
    let Some((_, Ok(schema))) = schema_of(shared, language, document).await else { return Vec::new() };
    let text = Arc::clone(&document.text);
    let found = tokio::task::spawn_blocking(move || {
        let lines = text.split_inclusive('\n').take(position.line as usize).map(str::len).sum::<usize>();
        let line = text[lines..].split(['\r', '\n']).next().unwrap_or_default();
        let found = schema.complete(language, &text, lines + byte_at(line, position.character));
        let mut found: Vec<_> = found
            .into_iter()
            .filter_map(|found| Some((rank(&found.label, &found.typed)?, completion(&text, found))))
            .collect();
        found.sort_by_key(|(rank, _)| *rank);
        found.into_iter().map(|(_, found)| found).collect()
    });
    found.await.unwrap_or_default()
}

fn completion(text: &str, found: Suggestion) -> Completion {
    let start = position_after(Position::default(), &text[..found.replace.start]);
    let end = position_after(start, &text[found.replace.clone()]);
    let also = found.also.map(|(at, more)| {
        let place = position_after(Position::default(), &text[..at]);
        TextEdit::new(Range::new(place, place), more)
    });
    let kind = match found.kind {
        SuggestionKind::Name => CompletionItemKind::PROPERTY,
        SuggestionKind::Value => CompletionItemKind::VALUE,
    };
    Completion {
        filter_text: found.label.clone(),
        label: found.label,
        detail: found.detail,
        kind: serde_json::to_value(kind).ok().and_then(|kind| kind.as_i64()).map(|kind| kind as i32),
        documentation: found.documentation,
        edit: TextEdit::new(Range::new(start, end), found.text),
        additional_edits: also.into_iter().collect(),
        template: None,
        deprecated: false,
        from: None,
    }
}
