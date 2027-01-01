//! Definitions and references.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use lsp_types::{Position, Range, Url};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use crate::symbols::{
    preferred_symbol_for_identifier_in_file, symbol_file_path, CodeSymbolNavProjection,
};
use crate::{CodeNavigation, LanguageServer, RequestIdentity, Sender};

/// The list shows no more references, so no more are looked up.
pub const SHOWN_REFERENCES: usize = 20;
const LOOKUPS_AT_ONCE: usize = 4;
/// How soon a dismissed list stops its lookups.
const DISMISS_CHECK: Duration = Duration::from_millis(25);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodeNavigationLocation {
    pub uri: String,
    /// The file. A relative path of the code index stays relative, so the host can place it in its workspace.
    pub path: Option<String>,
    pub range: Range,
}

/// Where the code index says that `symbol` is defined. The key of the symbol names the file; `source_id` is used
/// for a key without a path. Never the open document by default.
pub fn location_of_symbol(
    symbol: &CodeSymbolNavProjection,
    current_file_path: &str,
) -> Option<CodeNavigationLocation> {
    let definition = symbol.definition.as_ref()?;
    let start_line = definition.line_start?.checked_sub(1)? as u32;
    let end_line = definition
        .line_end
        .and_then(|line| line.checked_sub(1))
        .unwrap_or(start_line as i64) as u32;
    let target = symbol_file_path(&symbol.symbol_key).or_else(|| {
        definition
            .source_id
            .clone()
            .filter(|source| !source.trim().is_empty())
    })?;
    let target = PathBuf::from(target);
    let current = PathBuf::from(current_file_path);
    let resolved = if target.is_absolute() {
        target
    } else if !current_file_path.trim().is_empty() && current.ends_with(&target) {
        current
    } else {
        current
            .ancestors()
            .skip(1)
            .map(|ancestor| ancestor.join(&target))
            .find(|candidate| candidate.exists())
            .unwrap_or(target)
    };
    let uri = if resolved.is_absolute() {
        Url::from_file_path(&resolved).ok()?.to_string()
    } else {
        let path = resolved.to_string_lossy().replace('\\', "/");
        format!("file:///{}", path.trim_start_matches('/'))
    };
    Some(CodeNavigationLocation {
        uri,
        path: Some(resolved.to_string_lossy().into_owned()),
        range: Range::new(Position::new(start_line, 0), Position::new(end_line, 0)),
    })
}

async fn find_symbol(
    index: &impl CodeNavigation,
    request: &RequestIdentity,
    current_file_path: &str,
) -> Option<CodeSymbolNavProjection> {
    if request.workspace_id.is_empty() || request.query.is_empty() {
        return None;
    }
    let symbols = index
        .lookup_symbols(&request.workspace_id, &request.query, 5)
        .await
        .ok()?;
    preferred_symbol_for_identifier_in_file(symbols, &request.query, current_file_path)
}

/// The language server comes first; the code index answers when it has nothing.
pub async fn resolve_definition(
    server: Option<&impl LanguageServer>,
    index: &impl CodeNavigation,
    request: &RequestIdentity,
    position: Position,
    current_file_path: &str,
) -> Option<CodeNavigationLocation> {
    if let Some((server, uri)) = server.zip(request.document_uri.as_deref()) {
        let target = server.definition(uri, position).await;
        if target.is_some() {
            return target;
        }
    }
    let symbol = find_symbol(index, request, current_file_path).await?;
    location_of_symbol(&symbol, current_file_path)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodeReferenceItem {
    pub label: String,
    pub target: CodeNavigationLocation,
}

/// The language server comes first; the code index answers when it has nothing. Sends nothing once the request
/// is dismissed.
pub async fn resolve_references(
    server: Option<&impl LanguageServer>,
    index: &impl CodeNavigation,
    request: RequestIdentity,
    position: Position,
    current_file_path: &str,
    replies: Sender<Vec<CodeReferenceItem>>,
) {
    if let Some((server, uri)) = server.zip(request.document_uri.as_deref()) {
        let locations = server.references(uri, position).await;
        if !locations.is_empty() {
            let items = locations
                .into_iter()
                .map(|target| CodeReferenceItem {
                    label: target.path.clone().unwrap_or_else(|| target.uri.clone()),
                    target,
                })
                .collect();
            return replies.send(request, items);
        }
    }
    let items = references_from_index(index, &request, current_file_path, &replies).await;
    if let Some(items) = items {
        replies.send(request, items);
    }
}

/// None when the request was dismissed.
async fn references_from_index(
    index: &impl CodeNavigation,
    request: &RequestIdentity,
    current_file_path: &str,
    replies: &Sender<Vec<CodeReferenceItem>>,
) -> Option<Vec<CodeReferenceItem>> {
    let Some(symbol) = find_symbol(index, request, current_file_path)
        .await
        .filter(|symbol| !symbol.symbol_entity_id.is_empty())
    else {
        return Some(Vec::new());
    };
    let references = index
        .references(&symbol.symbol_entity_id)
        .await
        .unwrap_or_default();
    let limiter = Arc::new(Semaphore::new(LOOKUPS_AT_ONCE));
    let mut lookups = JoinSet::new();
    for (place, reference) in references
        .callers
        .into_iter()
        .chain(references.callees)
        .filter(|reference| !reference.symbol_entity_id.is_empty())
        .take(SHOWN_REFERENCES)
        .enumerate()
    {
        let index = index.clone();
        let limiter = Arc::clone(&limiter);
        let current_file_path = current_file_path.to_owned();
        lookups.spawn(async move {
            let _permit = limiter.acquire_owned().await.ok()?;
            let symbol = index.symbol(&reference.symbol_entity_id).await.ok()?;
            let target = location_of_symbol(&symbol, &current_file_path)?;
            let label = if reference.display_name.is_empty() {
                symbol.display_name
            } else {
                reference.display_name
            };
            Some((place, CodeReferenceItem { label, target }))
        });
    }
    let mut found = Vec::new();
    while !lookups.is_empty() {
        tokio::select! {
            lookup = lookups.join_next() => {
                if let Some(Ok(Some(item))) = lookup {
                    found.push(item);
                }
            }
            () = tokio::time::sleep(DISMISS_CHECK) => {}
        }
        // Dropping the set stops the lookups that still run or wait.
        if !replies.is_newest(request) {
            return None;
        }
    }
    found.sort_by_key(|(place, _)| *place);
    Some(found.into_iter().map(|(_, item)| item).collect())
}
