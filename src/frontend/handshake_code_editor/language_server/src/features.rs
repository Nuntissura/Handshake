//! What the editor can ask about a document. Every answer belongs to the text that the servers had; when that has
//! changed meanwhile, there is no answer.

use std::sync::Arc;

use handshake_code_editor_builtin_languages as builtin_languages;
use handshake_code_editor_panels_model::formatting::{FormattingOptions, LspRange, LspTextEdit};
use handshake_code_editor_snippets::{Facts, Layout, Snippet};
use handshake_lsp_wire::protocol::{hover_contents_to_string, HoverResult, LspCompletionItem};
use lsp_types::{
    CodeAction, CodeActionContext, CodeActionOrCommand, CompletionItem, CompletionItemTag, CompletionResponse, CompletionTextEdit, Documentation,
    GotoDefinitionResponse, Hover, InlayHint, InsertTextFormat, Location, Position,
    PrepareRenameResponse, Range, SignatureHelp, TextEdit, Url, WorkspaceEdit,
};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};

use crate::client::Ready;
use crate::connection::lock;
use crate::server::Server;
use crate::text::{byte_at, change_between, line_of};
use crate::{schemas, LspClient, LspError};

/// One suggestion of a server, or by a schema.
#[derive(Debug, Clone)]
pub struct Completion {
    pub label: String,
    pub detail: Option<String>,
    /// The number of `CompletionItemKind` in the protocol.
    pub kind: Option<i32>,
    pub documentation: Option<String>,
    /// What to replace by what when it is chosen.
    pub edit: TextEdit,
    /// Further edits elsewhere in the document, such as an import.
    pub additional_edits: Vec<TextEdit>,
    /// The same text with stops to fill in, as a snippet has them, when the server sent it so. In `edit` it is plain.
    pub template: Option<String>,
    /// It should no longer be used.
    pub deprecated: bool,
    /// What the typed word is compared with.
    pub filter_text: String,
    /// The server that can say more about it, and what it sent.
    pub(crate) from: Option<(CompletionItem, Arc<Server>)>,
}

#[derive(Debug, Clone, Default)]
pub struct Completions {
    pub items: Vec<Completion>,
    /// Ask again after the next character.
    pub incomplete: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaceKind {
    Definition,
    Declaration,
    TypeDefinition,
    Implementation,
}

pub(crate) fn read<T: DeserializeOwned>(answer: Value) -> Result<T, LspError> {
    serde_json::from_value(answer).map_err(|_| LspError::Parse)
}

pub(crate) fn at(uri: &str, position: Position) -> Value {
    json!({ "textDocument": { "uri": uri }, "position": position })
}

impl LspClient {
    /// The answers of all servers that offer `method`, in the order of the servers. A server that fails is left out.
    pub(crate) async fn ask_all<T: DeserializeOwned>(&self, uri: &str, method: &str, params: Value) -> Vec<(Ready, T)> {
        let asked: Vec<_> = self.ready(uri, method).into_iter().map(|ready| {
            let params = params.clone();
            async move {
                let answer = ready.request(method, params).await.and_then(read::<Option<T>>);
                Some((answer.ok().flatten()?, ready))
            }
        }).collect();
        let answers = join_all(asked).await;
        let current = answers.into_iter().flatten().filter(|(_, ready)| self.is_current(ready));
        current.map(|(answer, ready)| (ready, answer)).collect()
    }

    /// The first server that offers `method` decides. `None` when there is none.
    async fn ask_first<T: DeserializeOwned>(
        &self,
        uri: &str,
        method: &str,
        params: Value,
    ) -> Option<Result<Option<T>, LspError>> {
        let ready = self.ready(uri, method).into_iter().next()?;
        let answer = ready.request(method, params).await.and_then(read);
        Some(if self.is_current(&ready) { answer } else { Err(LspError::Stale) })
    }

    // Completion.

    /// `typed` is the character that caused it, when a character did.
    pub async fn completions(&self, uri: &str, position: Position, typed: Option<char>) -> Completions {
        let mut params = at(uri, position);
        params["context"] = match typed.filter(|typed| self.completes_after(*typed)) {
            Some(typed) => json!({ "triggerKind": 2, "triggerCharacter": typed }),
            None => json!({ "triggerKind": 1 }),
        };
        let by_schema = async {
            let Some(document) = self.document(uri) else { return Vec::new() };
            let Some(builtin) = self.builtin(&document.language_id, uri) else { return Vec::new() };
            schemas::complete(&self.shared, builtin, &document, position).await
        };
        let asked = self.ask_all::<CompletionResponse>(uri, "textDocument/completion", params);
        let work = async { tokio::join!(asked, by_schema) };
        let (answers, by_schema) = self.newest_only("completion", uri, work).await;
        let mut all = Completions { items: by_schema, incomplete: false };
        for (ready, answer) in answers {
            let (items, incomplete) = match answer {
                CompletionResponse::Array(items) => (items, false),
                CompletionResponse::List(list) => (list.items, list.is_incomplete),
            };
            all.incomplete |= incomplete;
            let word = word_before(&ready.document.text, position);
            let mut found: Vec<_> = items
                .into_iter()
                .filter_map(|item| completion(item, &ready, position, &word))
                .filter_map(|found| Some((rank(&found.filter_text, &word)?, found)))
                .collect();
            let sort_text = |found: &Completion| {
                let sent = found.from.as_ref().and_then(|(item, _)| item.sort_text.clone());
                sent.unwrap_or_else(|| found.label.clone())
            };
            found.sort_by_cached_key(|(rank, found)| (*rank, sort_text(found)));
            all.items.extend(found.into_iter().map(|(_, found)| found));
        }
        all
    }

    /// Whether typing this character should ask for completions.
    pub fn completes_after(&self, typed: char) -> bool {
        if self.by_schema() && matches!(typed, '"' | ' ') {
            return true;
        }
        let options = self.offers("textDocument/completion");
        let mut characters = options.iter().filter_map(|options| options["triggerCharacters"].as_array()).flatten();
        characters.any(|character| character.as_str().is_some_and(|character| character.starts_with(typed)))
    }

    /// Adds the documentation and details that a server gives only for the chosen line.
    pub async fn resolve_completion(&self, completion: &Completion) -> Completion {
        let mut resolved = completion.clone();
        let Some((item, server)) = &completion.from else { return resolved };
        let Some(session) = server.session() else { return resolved };
        let options = session.offers("textDocument/completion").unwrap_or_default();
        if options["resolveProvider"] != json!(true) {
            return resolved;
        }
        let method = "completionItem/resolve";
        let limit = crate::limits::time_limit(method);
        let Ok(params) = serde_json::to_value(item) else { return resolved };
        let answer = session.connection.request(method, params, limit).await;
        if let Some(item) = answer.ok().and_then(|answer| read::<CompletionItem>(answer).ok()) {
            resolved.detail = item.detail.or(resolved.detail);
            if let Some(edits) = item.additional_text_edits {
                resolved.additional_edits = edits;
            }
            resolved.documentation = item.documentation.map(documentation).or(resolved.documentation);
        }
        resolved
    }

    /// Only suggestions that can be inserted in place of the word before the caret.
    pub async fn completion(&self, uri: &str, position: Position) -> Vec<LspCompletionItem> {
        let found = self.completions(uri, position, None).await;
        let Some(document) = self.document(uri) else { return Vec::new() };
        let word = word_before(&document.text, position);
        let plain = found.items.into_iter().filter_map(|found| {
            Some(LspCompletionItem {
                insert_text: instead_of_word(&document.text, &found.edit, position, &word)?,
                label: found.label,
                detail: found.detail,
                kind: found.kind,
            })
        });
        plain.collect()
    }

    pub async fn completion_after_sync(&self, uri: &str, position: Position) -> Vec<LspCompletionItem> {
        self.completion(uri, position).await
    }

    // Reading.

    pub async fn hover(&self, uri: &str, position: Position) -> Option<HoverResult> {
        let work = self.ask_all::<Hover>(uri, "textDocument/hover", at(uri, position));
        let answers = self.newest_only("hover", uri, work).await;
        let texts = answers.into_iter().map(|(_, hover)| hover_contents_to_string(hover.contents));
        let texts: Vec<String> = texts.filter(|text| !text.trim().is_empty()).collect();
        (!texts.is_empty()).then(|| HoverResult { value: texts.join("\n\n---\n\n") })
    }

    pub async fn hover_after_sync(&self, uri: &str, position: Position) -> Option<HoverResult> {
        self.hover(uri, position).await
    }

    /// Where the thing at `position` is defined, or its type, or what implements it.
    pub async fn places(&self, uri: &str, position: Position, kind: PlaceKind) -> Vec<Location> {
        let method = match kind {
            PlaceKind::Definition => "textDocument/definition",
            PlaceKind::Declaration => "textDocument/declaration",
            PlaceKind::TypeDefinition => "textDocument/typeDefinition",
            PlaceKind::Implementation => "textDocument/implementation",
        };
        let answers = self.ask_all::<GotoDefinitionResponse>(uri, method, at(uri, position)).await;
        let locations = answers.into_iter().flat_map(|(_, answer)| match answer {
            GotoDefinitionResponse::Scalar(location) => vec![location],
            GotoDefinitionResponse::Array(locations) => locations,
            GotoDefinitionResponse::Link(links) => {
                links.into_iter().map(|link| Location::new(link.target_uri, link.target_selection_range)).collect()
            }
        });
        self.spelled(locations)
    }

    pub async fn goto_definition(&self, uri: &str, position: Position) -> Option<Location> {
        self.places(uri, position, PlaceKind::Definition).await.into_iter().next()
    }

    pub async fn goto_definition_after_sync(&self, uri: &str, position: Position) -> Option<Location> {
        self.goto_definition(uri, position).await
    }

    pub async fn references(&self, uri: &str, position: Position) -> Vec<Location> {
        let mut params = at(uri, position);
        params["context"] = json!({ "includeDeclaration": true });
        let answers = self.ask_all::<Vec<Location>>(uri, "textDocument/references", params).await;
        self.spelled(answers.into_iter().flat_map(|(_, locations)| locations))
    }

    pub async fn references_after_sync(&self, uri: &str, position: Position) -> Vec<Location> {
        self.references(uri, position).await
    }

    /// With the addresses of the host, and each place once.
    pub(crate) fn spelled(&self, locations: impl Iterator<Item = Location>) -> Vec<Location> {
        let mut all: Vec<Location> = Vec::new();
        for mut location in locations {
            location.uri = self.shared.documents.spelling(&location.uri);
            if !all.contains(&location) {
                all.push(location);
            }
        }
        all
    }

    pub fn supports_signature_help(&self) -> bool {
        !self.offers("textDocument/signatureHelp").is_empty()
    }

    pub fn signature_help_trigger_chars(&self) -> Vec<char> {
        let options = self.offers("textDocument/signatureHelp");
        let characters = options.iter().filter_map(|options| options["triggerCharacters"].as_array()).flatten();
        let characters: Vec<char> = characters.filter_map(|character| character.as_str()?.chars().next()).collect();
        if characters.is_empty() { vec!['(', ','] } else { characters }
    }

    pub async fn signature_help(&self, uri: &str, position: Position) -> Option<SignatureHelp> {
        let work = self.ask_all::<SignatureHelp>(uri, "textDocument/signatureHelp", at(uri, position));
        let answers = self.newest_only("signature", uri, work).await;
        answers.into_iter().map(|(_, help)| help).find(|help| !help.signatures.is_empty())
    }

    /// Names and types to show between the letters of `range`.
    pub async fn inlay_hints(&self, uri: &str, range: Range) -> Vec<InlayHint> {
        let params = json!({ "textDocument": { "uri": uri }, "range": range });
        let work = self.ask_all::<Vec<InlayHint>>(uri, "textDocument/inlayHint", params);
        let answers = self.newest_only("hints", uri, work).await;
        let mut hints: Vec<InlayHint> = answers.into_iter().flat_map(|(_, hints)| hints).collect();
        hints.sort_by_key(|hint| hint.position);
        hints
    }

    // Changing. Nothing here changes a text; the host applies what comes back.

    /// `None` when no server renames here. Otherwise the name that can be changed, when the server says so.
    pub async fn prepare_rename(&self, uri: &str, position: Position) -> Option<Result<Option<Range>, LspError>> {
        let ready = self.ready(uri, "textDocument/rename").into_iter().next()?;
        let options = ready.session.offers("textDocument/rename")?;
        if options["prepareProvider"] != json!(true) {
            return Some(Ok(None));
        }
        let answer = ready.request("textDocument/prepareRename", at(uri, position)).await.and_then(read);
        Some(match answer {
            Ok(Some(PrepareRenameResponse::Range(range))) => Ok(Some(range)),
            Ok(Some(PrepareRenameResponse::RangeWithPlaceholder { range, .. })) => Ok(Some(range)),
            Ok(Some(PrepareRenameResponse::DefaultBehavior { .. })) => Ok(None),
            Ok(None) => Err(LspError::Refused("this cannot be renamed".to_owned())),
            Err(error) => Err(error),
        })
    }

    /// An empty edit when no server renames here.
    pub async fn rename(&self, uri: &str, position: Position, new_name: &str) -> Result<WorkspaceEdit, LspError> {
        Url::parse(uri).map_err(|_| LspError::BadUri)?;
        let mut params = at(uri, position);
        params["newName"] = json!(new_name);
        match self.ask_first::<WorkspaceEdit>(uri, "textDocument/rename", params).await {
            None | Some(Ok(None)) => Ok(WorkspaceEdit::default()),
            Some(Ok(Some(edit))) => Ok(self.shared.check_edit(edit)?.0),
            Some(Err(error)) => Err(error),
        }
    }

    /// The actions of all servers. Those that only the whole editor could do, with files to create, are left out.
    pub async fn code_action(
        &self,
        uri: &str,
        range: Range,
        context: CodeActionContext,
    ) -> Vec<CodeActionOrCommand> {
        let method = "textDocument/codeAction";
        let Ok(url) = Url::parse(uri) else { return Vec::new() };
        let asked: Vec<_> = self.ready(uri, method).into_iter().map(|ready| {
            // A server knows its own reports again; what the host shows has lost their exact places and codes.
            let mut context = context.clone();
            context.diagnostics = self.shared.reports.of_server(&url, ready.server.number, range);
            let params = json!({ "textDocument": { "uri": uri }, "range": range, "context": context });
            async move {
                let answer = ready.request(method, params).await.and_then(read::<Option<Vec<CodeActionOrCommand>>>);
                (ready, answer.ok().flatten().unwrap_or_default())
            }
        }).collect();
        let mut all = Vec::new();
        lock(&self.commands).clear();
        for (ready, actions) in join_all(asked).await {
            if !self.is_current(&ready) {
                continue;
            }
            for mut action in actions {
                let command = match &mut action {
                    CodeActionOrCommand::Command(command) => Some(&*command),
                    CodeActionOrCommand::CodeAction(action) => {
                        if action.disabled.is_some() {
                            continue;
                        }
                        if let Some(edit) = action.edit.take() {
                            let Ok((edit, _)) = self.shared.check_edit(edit) else { continue };
                            action.edit = Some(edit);
                        }
                        action.command.as_ref()
                    }
                };
                if let Some(command) = command {
                    let arguments = command.arguments.as_deref().unwrap_or_default();
                    let key = command_key(&command.command, arguments);
                    lock(&self.commands).insert(key, Arc::clone(&ready.server));
                }
                if let CodeActionOrCommand::CodeAction(CodeAction { edit: None, data: Some(data), .. }) = &action {
                    lock(&self.commands).insert(action_key(data), Arc::clone(&ready.server));
                }
                all.push(action);
            }
        }
        all
    }

    /// Runs a command of a quick fix at the server that offered it. Its changes come as
    /// [`EditProposed`](crate::ServerEvent::EditProposed). True when the server did it.
    pub async fn execute_command(&self, command: &str, arguments: &[Value]) -> bool {
        let offered = lock(&self.commands).get(&command_key(command, arguments)).cloned();
        let session = offered.and_then(|server| server.session()).or_else(|| {
            let knows = |options: &Value| {
                options["commands"].as_array().is_some_and(|commands| commands.iter().any(|known| known == command))
            };
            let mut running = self.running().into_iter().map(|(_, session)| session);
            running.find(|session| session.offers("workspace/executeCommand").as_ref().is_some_and(knows))
        });
        let Some(session) = session else { return false };
        let method = "workspace/executeCommand";
        let params = json!({ "command": command, "arguments": arguments });
        session.connection.request(method, params, crate::limits::time_limit(method)).await.is_ok()
    }

    pub fn supports_document_formatting(&self) -> bool {
        self.formats_itself() || !self.offers("textDocument/formatting").is_empty()
    }

    pub fn supports_document_range_formatting(&self) -> bool {
        !self.offers("textDocument/rangeFormatting").is_empty()
    }

    /// Whether a server formats whole documents. Otherwise Handshake does it itself, for the languages that it knows.
    pub fn is_formatted_by_server(&self) -> bool {
        !self.offers("textDocument/formatting").is_empty()
    }

    /// Whether a server wants to format after this character.
    pub fn formats_after(&self, typed: char) -> bool {
        self.offers("textDocument/onTypeFormatting").iter().any(|options| {
            let first = options["firstTriggerCharacter"].as_str();
            let more = options["moreTriggerCharacter"].as_array().into_iter().flatten().filter_map(Value::as_str);
            first.into_iter().chain(more).any(|trigger| trigger.chars().eq([typed]))
        })
    }

    /// The edits after `typed`, which stands right before `position`, when the servers have exactly `text`.
    pub async fn format_typed(
        &self,
        uri: &str,
        text: &str,
        position: Position,
        typed: char,
        options: FormattingOptions,
    ) -> Result<Vec<LspTextEdit>, LspError> {
        if self.document(uri).is_none_or(|document| *document.text != *text) {
            return Err(LspError::Stale);
        }
        let mut params = at(uri, position);
        params["ch"] = json!(typed);
        params["options"] = json!(options.to_lsp());
        let answer = self.ask_first::<Vec<TextEdit>>(uri, "textDocument/onTypeFormatting", params).await;
        let edits = answer.transpose()?.flatten().unwrap_or_default();
        Ok(edits.into_iter().map(LspTextEdit::from_lsp).collect())
    }

    /// The edits for the text that was given last for this document. Use [`format_text`](Self::format_text) when that
    /// may not be the text on the screen.
    pub async fn format_document(&self, uri: &str, options: FormattingOptions) -> Result<Vec<LspTextEdit>, LspError> {
        Url::parse(uri).map_err(|_| LspError::BadUri)?;
        let params = json!({ "textDocument": { "uri": uri }, "options": options.to_lsp() });
        if let Some(answer) = self.ask_first::<Vec<TextEdit>>(uri, "textDocument/formatting", params).await {
            return Ok(answer?.unwrap_or_default().into_iter().map(LspTextEdit::from_lsp).collect());
        }
        let Some(document) = self.document(uri) else { return Ok(Vec::new()) };
        let Some(builtin) = self.builtin(&document.language_id, uri) else { return Ok(Vec::new()) };
        let text = Arc::clone(&document.text);
        let options = builtin_languages::FormatOptions {
            tab_size: options.tab_size as usize,
            insert_spaces: options.insert_spaces,
            ..Default::default()
        };
        let formatted = tokio::task::spawn_blocking(move || builtin_languages::format(builtin, &text, &options)).await;
        let formatted = formatted
            .map_err(|_| LspError::Refused("the formatter failed on this text".to_owned()))?
            .map_err(|error| LspError::Refused(error.to_string()))?;
        if self.document(uri).is_none_or(|newest| newest.generation != document.generation) {
            return Err(LspError::Stale);
        }
        let change = change_between(&document.text, &formatted);
        Ok(change.into_iter().map(|change| LspTextEdit::from_lsp(TextEdit::new(change.range, change.text))).collect())
    }

    pub async fn format_range(
        &self,
        uri: &str,
        range: LspRange,
        options: FormattingOptions,
    ) -> Result<Vec<LspTextEdit>, LspError> {
        Url::parse(uri).map_err(|_| LspError::BadUri)?;
        let params = json!({ "textDocument": { "uri": uri }, "range": range.to_lsp(), "options": options.to_lsp() });
        let answer = self.ask_first::<Vec<TextEdit>>(uri, "textDocument/rangeFormatting", params).await;
        let edits = answer.transpose()?.flatten().unwrap_or_default();
        Ok(edits.into_iter().map(LspTextEdit::from_lsp).collect())
    }

    /// Like [`format_document`](Self::format_document) or, with `range`, [`format_range`](Self::format_range), but only
    /// when the servers have exactly `text`. Otherwise the edits would hit the wrong places.
    pub async fn format_text(
        &self,
        uri: &str,
        text: &str,
        range: Option<LspRange>,
        options: FormattingOptions,
    ) -> Result<Vec<LspTextEdit>, LspError> {
        if self.document(uri).is_none_or(|document| *document.text != *text) {
            return Err(LspError::Stale);
        }
        match range {
            Some(range) => self.format_range(uri, range, options).await,
            None => self.format_document(uri, options).await,
        }
    }
}

/// For [`LspClient::resolve_action`].
pub(crate) fn action_key(data: &Value) -> String {
    format!("action {data}")
}

pub(crate) fn command_key(command: &str, arguments: &[Value]) -> String {
    format!("{command} {}", Value::from(arguments))
}

/// All at the same time; the results in the order of the work.
pub(crate) async fn join_all<T>(work: Vec<impl std::future::Future<Output = T>>) -> Vec<T> {
    let mut work: Vec<_> = work.into_iter().map(|work| (Box::pin(work), None)).collect();
    std::future::poll_fn(|context| {
        let mut waits = false;
        for (work, result) in &mut work {
            if result.is_none() {
                match work.as_mut().poll(context) {
                    std::task::Poll::Ready(value) => *result = Some(value),
                    std::task::Poll::Pending => waits = true,
                }
            }
        }
        if waits { std::task::Poll::Pending } else { std::task::Poll::Ready(()) }
    })
    .await;
    work.into_iter().filter_map(|(_, result)| result).collect()
}

fn is_word(letter: char) -> bool {
    letter.is_alphanumeric() || letter == '_'
}

/// The part of a word that ends at the caret.
fn word_before(text: &str, position: Position) -> String {
    let Some(line) = line_of(text, position.line) else { return String::new() };
    let before = &line[..byte_at(line, position.character)];
    let start = before.char_indices().rev().take_while(|(_, letter)| is_word(*letter)).last();
    start.map_or_else(String::new, |(start, _)| before[start..].to_owned())
}

fn completion(item: CompletionItem, ready: &Ready, position: Position, word: &str) -> Option<Completion> {
    let mut edit = match &item.text_edit {
        Some(CompletionTextEdit::Edit(edit)) => edit.clone(),
        Some(CompletionTextEdit::InsertAndReplace(edit)) => TextEdit::new(edit.insert, edit.new_text.clone()),
        None => {
            let start = position.character - word.encode_utf16().count() as u32;
            let range = Range::new(Position::new(position.line, start), position);
            TextEdit::new(range, item.insert_text.clone().unwrap_or_else(|| item.label.clone()))
        }
    };
    let template = (item.insert_text_format == Some(InsertTextFormat::SNIPPET)).then(|| edit.new_text.clone());
    if let Some(template) = &template {
        edit.new_text = without_stops(template.clone());
    }
    Some(Completion {
        // clangd puts a space or a dot before it.
        label: item.label.trim_start_matches([' ', '•']).to_owned(),
        detail: item.detail.clone(),
        kind: item.kind.and_then(|kind| serde_json::to_value(kind).ok()?.as_i64()).map(|kind| kind as i32),
        documentation: item.documentation.clone().map(documentation),
        edit,
        additional_edits: item.additional_text_edits.clone().unwrap_or_default(),
        template,
        deprecated: item.deprecated == Some(true)
            || item.tags.as_ref().is_some_and(|tags| tags.contains(&CompletionItemTag::DEPRECATED)),
        filter_text: item.filter_text.clone().unwrap_or_else(|| item.label.clone()),
        from: Some((item, Arc::clone(&ready.server))),
    })
}

/// The text of a template, with what it holds by default.
fn without_stops(template: String) -> String {
    let snippet = Snippet {
        name: String::new(),
        prefixes: Vec::new(),
        body: template,
        description: String::new(),
        languages: Vec::new(),
        is_file_template: false,
    };
    snippet.insert(&Facts::default(), Layout { indent: "", step: "\t", line_break: "\n" }).text
}

fn documentation(documentation: Documentation) -> String {
    match documentation {
        Documentation::String(text) => text,
        Documentation::MarkupContent(text) => text.value,
    }
}

/// Lower is better; `None` when the word is not in it. Some servers send everything they know.
pub fn rank(candidate: &str, word: &str) -> Option<u8> {
    let (candidate, word) = (candidate.to_lowercase(), word.to_lowercase());
    if candidate.trim_start_matches(|letter: char| !is_word(letter)).starts_with(&word) {
        return Some(0);
    }
    if candidate.contains(&word) {
        return Some(1);
    }
    let mut letters = candidate.chars();
    word.chars().all(|letter| letters.any(|other| other == letter)).then_some(2)
}

/// What to write in place of `word` for the same result as `edit`; `None` when that is not possible.
fn instead_of_word(text: &str, edit: &TextEdit, position: Position, word: &str) -> Option<String> {
    let Range { start, end } = edit.range;
    if start.line != position.line || end != position {
        return None;
    }
    let line = line_of(text, position.line)?;
    let replaced = line.get(byte_at(line, start.character)..byte_at(line, position.character))?;
    if let Some(before_word) = replaced.strip_suffix(word) {
        return edit.new_text.strip_prefix(before_word).map(str::to_owned);
    }
    // It replaces only the last part of the word.
    Some(format!("{}{}", word.strip_suffix(replaced)?, edit.new_text))
}
