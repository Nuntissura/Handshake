//! How long each kind of request may take. When the time is over only that request is cancelled.

use std::time::Duration;

pub(crate) fn time_limit(method: &str) -> Duration {
    Duration::from_secs(match method {
        "completionItem/resolve" | "textDocument/signatureHelp" | "textDocument/hover" => 15,
        // The first one can take long: ty reads all packages for it. A newer one replaces it anyway.
        "textDocument/completion" => 30,
        // Code lists, colours and hints: late is better than never, but the person does not wait for them.
        "textDocument/documentSymbol" | "textDocument/inlayHint" | "textDocument/codeAction" => 30,
        "textDocument/codeLens" | "codeLens/resolve" | "codeAction/resolve" => 30,
        "textDocument/documentColor" | "textDocument/colorPresentation" | "textDocument/documentLink" => 30,
        "textDocument/formatting" | "textDocument/rangeFormatting" => 30,
        // These may first have to read the whole project.
        "initialize" | "textDocument/diagnostic" => 120,
        // Its edit waits for a person.
        "workspace/executeCommand" => 15 * 60,
        _ => return crate::REQUEST_TIMEOUT,
    })
}
