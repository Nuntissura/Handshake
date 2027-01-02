//! What this editor can do, as told to a server, and what a server can do.

use lsp_types::{SemanticTokenModifier, SemanticTokenType};
use serde_json::{json, Value};

/// Only what is really handled: a server plans its answers by this.
pub(crate) fn of_this_editor(changes_files: bool) -> Value {
    let all_kinds = |last: u32| (1..=last).collect::<Vec<_>>();
    let file_operations: &[&str] = if changes_files { &["create", "rename", "delete"] } else { &[] };
    json!({
        // Every server must know UTF-16, and the editor counts its columns in it.
        "general": {
            "positionEncodings": ["utf-16"],
            "staleRequestSupport": { "cancel": true, "retryOnContentModified": [] },
            "markdown": { "parser": "pulldown-cmark" },
        },
        "window": {
            "workDoneProgress": true,
            "showMessage": { "messageActionItem": { "additionalPropertiesSupport": false } },
            "showDocument": { "support": false },
        },
        "workspace": {
            "applyEdit": true,
            "workspaceEdit": {
                "documentChanges": true,
                "resourceOperations": file_operations,
                "failureHandling": "undo",
            },
            "configuration": true,
            "didChangeConfiguration": { "dynamicRegistration": true },
            "workspaceFolders": true,
            "executeCommand": {},
            "symbol": { "symbolKind": { "valueSet": all_kinds(26) } },
            "semanticTokens": { "refreshSupport": true },
            "inlayHint": { "refreshSupport": true },
            "diagnostics": { "refreshSupport": true },
            "codeLens": { "refreshSupport": true },
            "fileOperations": { "willRename": true, "didRename": true },
        },
        "textDocument": {
            "synchronization": { "didSave": true },
            "completion": {
                "contextSupport": true,
                "completionItem": {
                    "snippetSupport": true,
                    "insertReplaceSupport": false,
                    "documentationFormat": ["markdown", "plaintext"],
                    "deprecatedSupport": true,
                    "labelDetailsSupport": true,
                    "resolveSupport": { "properties": ["documentation", "detail", "additionalTextEdits"] },
                },
                "completionItemKind": { "valueSet": all_kinds(25) },
            },
            "hover": { "contentFormat": ["markdown", "plaintext"] },
            "signatureHelp": {
                "signatureInformation": {
                    "documentationFormat": ["markdown", "plaintext"],
                    "parameterInformation": { "labelOffsetSupport": true },
                    "activeParameterSupport": true,
                },
                "contextSupport": false,
            },
            "definition": { "linkSupport": true },
            "declaration": { "linkSupport": true },
            "typeDefinition": { "linkSupport": true },
            "implementation": { "linkSupport": true },
            "references": {},
            "callHierarchy": {},
            "typeHierarchy": {},
            "codeLens": {},
            "colorProvider": {},
            "documentLink": { "tooltipSupport": true },
            "documentSymbol": {
                "symbolKind": { "valueSet": all_kinds(26) },
                "hierarchicalDocumentSymbolSupport": true,
            },
            "formatting": {},
            "rangeFormatting": {},
            "onTypeFormatting": {},
            "rename": { "prepareSupport": true },
            "codeAction": {
                "isPreferredSupport": true,
                "disabledSupport": true,
                "dataSupport": true,
                "resolveSupport": { "properties": ["edit", "command"] },
                "codeActionLiteralSupport": {
                    "codeActionKind": {
                        "valueSet": [
                            "", "quickfix", "refactor", "refactor.extract", "refactor.inline", "refactor.rewrite",
                            "source", "source.organizeImports", "source.fixAll",
                        ],
                    },
                },
            },
            "publishDiagnostics": {
                "relatedInformation": true,
                "versionSupport": true,
                "codeDescriptionSupport": true,
                "dataSupport": true,
                "tagSupport": { "valueSet": [1, 2] },
            },
            "diagnostic": { "relatedDocumentSupport": true },
            "inlayHint": {},
            "semanticTokens": {
                "requests": { "full": true, "range": true },
                "tokenTypes": token_types(),
                "tokenModifiers": token_modifiers(),
                "formats": ["relative"],
                "augmentsSyntaxTokens": true,
            },
        },
    })
}

fn token_types() -> Vec<SemanticTokenType> {
    use SemanticTokenType as T;
    vec![
        T::NAMESPACE, T::TYPE, T::CLASS, T::ENUM, T::INTERFACE, T::STRUCT, T::TYPE_PARAMETER, T::PARAMETER, T::VARIABLE,
        T::PROPERTY, T::ENUM_MEMBER, T::EVENT, T::FUNCTION, T::METHOD, T::MACRO, T::KEYWORD, T::MODIFIER, T::COMMENT,
        T::STRING, T::NUMBER, T::REGEXP, T::OPERATOR, T::DECORATOR,
    ]
}

fn token_modifiers() -> Vec<SemanticTokenModifier> {
    use SemanticTokenModifier as M;
    vec![
        M::DECLARATION, M::DEFINITION, M::READONLY, M::STATIC, M::DEPRECATED, M::ABSTRACT, M::ASYNC, M::MODIFICATION,
        M::DOCUMENTATION, M::DEFAULT_LIBRARY,
    ]
}

/// The name of a request in the capabilities of a server.
fn provider_of(method: &str) -> Option<&'static str> {
    Some(match method {
        "textDocument/completion" => "completionProvider",
        "textDocument/hover" => "hoverProvider",
        "textDocument/signatureHelp" => "signatureHelpProvider",
        "textDocument/definition" => "definitionProvider",
        "textDocument/declaration" => "declarationProvider",
        "textDocument/typeDefinition" => "typeDefinitionProvider",
        "textDocument/implementation" => "implementationProvider",
        "textDocument/references" => "referencesProvider",
        "textDocument/prepareCallHierarchy" => "callHierarchyProvider",
        "textDocument/prepareTypeHierarchy" => "typeHierarchyProvider",
        "textDocument/codeLens" => "codeLensProvider",
        "textDocument/documentColor" => "colorProvider",
        "textDocument/documentLink" => "documentLinkProvider",
        "textDocument/documentSymbol" => "documentSymbolProvider",
        "textDocument/formatting" => "documentFormattingProvider",
        "textDocument/rangeFormatting" => "documentRangeFormattingProvider",
        "textDocument/onTypeFormatting" => "documentOnTypeFormattingProvider",
        "textDocument/rename" => "renameProvider",
        "textDocument/codeAction" => "codeActionProvider",
        "textDocument/diagnostic" => "diagnosticProvider",
        "textDocument/inlayHint" => "inlayHintProvider",
        "textDocument/semanticTokens" => "semanticTokensProvider",
        "workspace/symbol" => "workspaceSymbolProvider",
        "workspace/executeCommand" => "executeCommandProvider",
        _ => return None,
    })
}

/// The options of a server for a request, when it offers it.
pub(crate) fn offered<'a>(capabilities: &'a Value, method: &str) -> Option<&'a Value> {
    let options = match method {
        "workspace/willRenameFiles" => &capabilities["workspace"]["fileOperations"]["willRename"],
        "workspace/didRenameFiles" => &capabilities["workspace"]["fileOperations"]["didRename"],
        _ => &capabilities[provider_of(method)?],
    };
    (!options.is_null() && options != &Value::Bool(false)).then_some(options)
}
