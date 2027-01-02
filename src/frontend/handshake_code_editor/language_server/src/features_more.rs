//! What belongs together: calls and types, how often something is used, colours and links in the text, and what has to
//! change elsewhere when a file moves.

use std::path::Path;
use std::sync::Arc;

use lsp_types::{
    CallHierarchyIncomingCall, CallHierarchyItem, CallHierarchyOutgoingCall, CodeAction, CodeLens, Color,
    ColorInformation, ColorPresentation, Command, DocumentLink, Location, Position, Range, SymbolKind, TextEdit,
    TypeHierarchyItem, Url, WorkspaceEdit,
};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};

use crate::connection::lock;
use crate::features::{action_key, at, join_all, read};
use crate::limits::time_limit;
use crate::server::{Server, Session};
use crate::{LspClient, LspError};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Calls {
    /// Who calls it.
    Incoming,
    /// What it calls.
    Outgoing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Family {
    /// What it is made of: base classes and interfaces.
    Above,
    /// What is made of it.
    Below,
}

/// A function or type in a tree of calls or types.
#[derive(Clone)]
pub struct RelatedItem {
    pub name: String,
    pub detail: Option<String>,
    pub kind: SymbolKind,
    /// Its name, where it is defined.
    pub place: Location,
    /// Where the calls stand, in the file of the caller. Empty for the root of a tree and for types.
    pub calls: Vec<Range>,
    /// What the server sent, for the next question about it.
    sent: Value,
    server: Arc<Server>,
}

/// Words above a line, such as "3 references".
#[derive(Clone)]
pub struct CodeCount {
    pub range: Range,
    /// `None`: [`LspClient::resolve_count`] asks for it, for the lines in sight.
    pub command: Option<Command>,
    lens: CodeLens,
    server: Arc<Server>,
}

impl CodeCount {
    /// The places that it counted, when it opens a list of them.
    pub fn places(&self) -> Option<Vec<Location>> {
        let command = self.command.as_ref()?;
        if !command.command.to_lowercase().ends_with("showreferences") {
            return None;
        }
        serde_json::from_value(command.arguments.as_ref()?.get(2)?.clone()).ok()
    }
}

async fn request<T: DeserializeOwned>(session: &Session, method: &str, params: Value) -> Result<Option<T>, LspError> {
    let answer = session.connection.request(method, params, time_limit(method)).await;
    read(answer.map_err(LspError::from)?)
}

async fn ask<T: DeserializeOwned>(server: &Server, method: &str, params: Value) -> Result<Vec<T>, LspError> {
    let session = server.session().ok_or(LspError::Ended)?;
    Ok(request::<Vec<T>>(&session, method, params).await?.unwrap_or_default())
}

fn sent(item: &impl serde::Serialize) -> Value {
    serde_json::to_value(item).unwrap_or_default()
}

impl LspClient {
    fn caller(&self, item: CallHierarchyItem, calls: Vec<Range>, server: &Arc<Server>) -> RelatedItem {
        RelatedItem {
            sent: sent(&item),
            name: item.name,
            detail: item.detail,
            kind: item.kind,
            place: Location::new(self.shared.documents.spelling(&item.uri), item.selection_range),
            calls,
            server: Arc::clone(server),
        }
    }

    fn relative(&self, item: TypeHierarchyItem, server: &Arc<Server>) -> RelatedItem {
        RelatedItem {
            sent: sent(&item),
            name: item.name,
            detail: item.detail,
            kind: item.kind,
            place: Location::new(self.shared.documents.spelling(&item.uri), item.selection_range),
            calls: Vec::new(),
            server: Arc::clone(server),
        }
    }

    /// The function at `position`, to ask for its [`calls`](Self::calls).
    pub async fn call_roots(&self, uri: &str, position: Position) -> Vec<RelatedItem> {
        let method = "textDocument/prepareCallHierarchy";
        let answers = self.ask_all::<Vec<CallHierarchyItem>>(uri, method, at(uri, position)).await;
        let items = answers.into_iter().flat_map(|(ready, items)| {
            items.into_iter().map(move |item| (item, Arc::clone(&ready.server)))
        });
        items.map(|(item, server)| self.caller(item, Vec::new(), &server)).collect()
    }

    pub async fn calls(&self, item: &RelatedItem, which: Calls) -> Result<Vec<RelatedItem>, LspError> {
        let params = json!({ "item": item.sent });
        Ok(match which {
            Calls::Incoming => {
                let calls = ask(&item.server, "callHierarchy/incomingCalls", params).await?;
                let item = |call: CallHierarchyIncomingCall| self.caller(call.from, call.from_ranges, &item.server);
                calls.into_iter().map(item).collect()
            }
            Calls::Outgoing => {
                let calls = ask(&item.server, "callHierarchy/outgoingCalls", params).await?;
                let item = |call: CallHierarchyOutgoingCall| self.caller(call.to, call.from_ranges, &item.server);
                calls.into_iter().map(item).collect()
            }
        })
    }

    /// The type at `position`, to ask for its [`family`](Self::family).
    pub async fn type_roots(&self, uri: &str, position: Position) -> Vec<RelatedItem> {
        let method = "textDocument/prepareTypeHierarchy";
        let answers = self.ask_all::<Vec<TypeHierarchyItem>>(uri, method, at(uri, position)).await;
        let items = answers.into_iter().flat_map(|(ready, items)| {
            items.into_iter().map(move |item| (item, Arc::clone(&ready.server)))
        });
        items.map(|(item, server)| self.relative(item, &server)).collect()
    }

    pub async fn family(&self, item: &RelatedItem, which: Family) -> Result<Vec<RelatedItem>, LspError> {
        let method = match which {
            Family::Above => "typeHierarchy/supertypes",
            Family::Below => "typeHierarchy/subtypes",
        };
        let found = ask(&item.server, method, json!({ "item": item.sent })).await?;
        Ok(found.into_iter().map(|found| self.relative(found, &item.server)).collect())
    }

    /// What to show above the lines of a document. Some still need [`resolve_count`](Self::resolve_count).
    pub async fn code_counts(&self, uri: &str) -> Vec<CodeCount> {
        let params = json!({ "textDocument": { "uri": uri } });
        let work = self.ask_all::<Vec<CodeLens>>(uri, "textDocument/codeLens", params);
        let answers = self.newest_only("counts", uri, work).await;
        let counts = answers.into_iter().flat_map(|(ready, lenses)| {
            lenses.into_iter().map(move |lens| CodeCount {
                range: lens.range,
                command: lens.command.clone(),
                lens,
                server: Arc::clone(&ready.server),
            })
        });
        let mut counts: Vec<CodeCount> = counts.collect();
        counts.sort_by_key(|count| count.range.start);
        counts
    }

    /// The same with its words. Without words when the server has none for it.
    pub async fn resolve_count(&self, count: &CodeCount) -> CodeCount {
        let mut count = count.clone();
        if count.command.is_some() {
            return count;
        }
        if let Some(session) = count.server.session() {
            let found = request::<CodeLens>(&session, "codeLens/resolve", sent(&count.lens)).await;
            count.command = found.ok().flatten().and_then(|lens| lens.command);
        }
        count
    }

    /// The colours that are written in a document.
    pub async fn colours(&self, uri: &str) -> Vec<ColorInformation> {
        let params = json!({ "textDocument": { "uri": uri } });
        let work = self.ask_all::<Vec<ColorInformation>>(uri, "textDocument/documentColor", params);
        let answers = self.newest_only("swatches", uri, work).await;
        answers.into_iter().map(|(_, colours)| colours).find(|colours| !colours.is_empty()).unwrap_or_default()
    }

    /// The ways to write `colour` in place of `range`, such as `#ff0000` and `rgb(255, 0, 0)`.
    pub async fn ways_to_write(&self, uri: &str, range: Range, colour: Color) -> Vec<(String, Vec<TextEdit>)> {
        let params = json!({ "textDocument": { "uri": uri }, "color": colour, "range": range });
        let mut all = Vec::new();
        for ready in self.ready(uri, "textDocument/documentColor") {
            let answer = ready.request("textDocument/colorPresentation", params.clone()).await;
            let ways = answer.and_then(read::<Option<Vec<ColorPresentation>>>).ok().flatten().unwrap_or_default();
            if !self.is_current(&ready) {
                return Vec::new();
            }
            all.extend(ways.into_iter().map(|way| {
                let edit = way.text_edit.unwrap_or_else(|| TextEdit::new(range, way.label.clone()));
                let edits = std::iter::once(edit).chain(way.additional_text_edits.unwrap_or_default());
                (way.label, edits.collect())
            }));
        }
        all
    }

    /// The links of a document: addresses, and files that it names, such as an import.
    pub async fn links(&self, uri: &str) -> Vec<DocumentLink> {
        let params = json!({ "textDocument": { "uri": uri } });
        let work = async {
            let answers = self.ask_all::<Vec<DocumentLink>>(uri, "textDocument/documentLink", params).await;
            let asked = answers.into_iter().flat_map(|(ready, links)| {
                let session = Arc::clone(&ready.session);
                links.into_iter().map(move |link| (link, Arc::clone(&session)))
            });
            let asked = asked.map(|(link, session)| async move {
                if link.target.is_some() {
                    return link;
                }
                let found = request::<DocumentLink>(&session, "documentLink/resolve", sent(&link)).await;
                found.ok().flatten().unwrap_or(link)
            });
            join_all(asked.collect()).await
        };
        self.newest_only("links", uri, work).await
    }

    /// The same action with its edit, for a server that makes the edit only when the action is chosen.
    pub async fn resolve_action(&self, action: CodeAction) -> Result<CodeAction, LspError> {
        let Some(data) = action.data.as_ref().filter(|_| action.edit.is_none()) else { return Ok(action) };
        let Some(server) = lock(&self.commands).get(&action_key(data)).cloned() else { return Ok(action) };
        let session = server.session().ok_or(LspError::Ended)?;
        let options = session.offers("textDocument/codeAction").unwrap_or_default();
        if options["resolveProvider"] != json!(true) {
            return Ok(action);
        }
        let mut resolved = request::<CodeAction>(&session, "codeAction/resolve", sent(&action)).await?.unwrap_or(action);
        if let Some(edit) = resolved.edit.take() {
            resolved.edit = Some(self.shared.check_edit(edit)?.0);
        }
        if let Some(command) = &resolved.command {
            let arguments = command.arguments.as_deref().unwrap_or_default();
            let key = crate::features::command_key(&command.command, arguments);
            lock(&self.commands).insert(key, server);
        }
        Ok(resolved)
    }

    /// What has to change in other files, such as imports, when these files or folders move: from, to. Ask before they
    /// move. One edit of each server that has any.
    pub async fn before_move(&self, moves: &[(&Path, &Path)]) -> Vec<WorkspaceEdit> {
        let method = "workspace/willRenameFiles";
        let Some(params) = renames(moves) else { return Vec::new() };
        let offering = self.running().into_iter().filter(|(_, session)| session.offers(method).is_some());
        let asked = offering.map(|(_, session)| {
            let params = params.clone();
            async move { request::<WorkspaceEdit>(&session, method, params).await.ok().flatten() }
        });
        let edits = join_all(asked.collect()).await;
        edits.into_iter().flatten().filter_map(|edit| Some(self.shared.check_edit(edit).ok()?.0)).collect()
    }

    /// Tell this after they moved.
    pub fn moved(&self, moves: &[(&Path, &Path)]) {
        let method = "workspace/didRenameFiles";
        let Some(params) = renames(moves) else { return };
        for (_, session) in self.running() {
            if session.offers(method).is_some() {
                session.connection.notify(method, params.clone());
            }
        }
    }
}

fn renames(moves: &[(&Path, &Path)]) -> Option<Value> {
    let files = moves.iter().map(|(from, to)| {
        Some(json!({ "oldUri": Url::from_file_path(from).ok()?, "newUri": Url::from_file_path(to).ok()? }))
    });
    Some(json!({ "files": files.collect::<Option<Vec<_>>>()? }))
}
