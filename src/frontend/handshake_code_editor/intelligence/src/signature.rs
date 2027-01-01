//! Signature help: the parameters of the call being typed.

use std::sync::{Arc, Mutex, MutexGuard};

use handshake_signature_help::model::{SignatureHelpState, SignatureInfo, SignatureSource};
use handshake_signature_help::scanner::top_level_paren_args;
use lsp_types::Position;

use crate::symbols::CodeSymbolNavProjection;
use crate::{CodeNavigation, LanguageServer};

/// The trigger characters that initiate / retrigger a signature-help request while typing a call. The
/// open-paren OPENS the popup at a new call site; the comma UPDATES the active parameter of the popup
/// already open at that call site (keyed by the open-paren byte — see the panel). Named + documented as
/// the MT contract requires; the server's declared `triggerCharacters` override these when present.
pub const SIGNATURE_HELP_TRIGGER_CHARS: [char; 2] = ['(', ','];

/// Build the FALLBACK state from a Handshake backend code-nav symbol projection (AC-003). The label
/// and parameters are derived from the REAL backend fields (`display_name` and any parenthesized
/// parameter list it carries) — see [`signature_from_code_nav_symbol`]. `active_parameter` is the
/// locally-computed top-level comma count (the panel passes it). Returns `None` when the symbol
/// yields no usable signature label (the popup then shows nothing — never a panic, AC-008).
pub fn from_code_nav(
    symbol: &CodeSymbolNavProjection,
    anchor_byte: usize,
    active_parameter: usize,
) -> Option<SignatureHelpState> {
    let signature = signature_from_code_nav_symbol(symbol)?;
    let mut state = SignatureHelpState {
        signatures: vec![signature],
        active_signature: 0,
        active_parameter,
        anchor_byte,
        source: SignatureSource::CodeNavFallback,
    };
    state.clamp_active_parameter();
    Some(state)
}

/// Build a synthetic [`SignatureInfo`] from a backend code-nav symbol projection for the fallback path
/// (AC-003).
///
/// REAL-SHAPE DISCLOSURE (Spec-Realism Gate sub-rule 2 — verify-over-prose): the backend
/// `CodeSymbolNavProjection` has NO literal `params` field AND its `display_name` is a BARE identifier,
/// not a signature. The backend sets `display_name: symbol.name.clone()`
/// (`knowledge_code_index/engine.rs:781`) and `ExtractedSymbol.name` is documented as "Simple
/// identifier, e.g. `render`" (`knowledge_code_index/symbols.rs:79-80`); neither
/// `GET /knowledge/code/symbols/:entity_id` nor `.../spans` returns a parameter signature or the source
/// text to derive one. So against the CURRENT real backend this function ALWAYS takes the bare-name
/// branch: the fallback popup shows the call target with ZERO parameters (better than nothing — it still
/// names what is being called), and the parameter-hint behavior is the code-nav
/// `NEEDS_MANAGED_RESOURCE_PROOF` gap (a parameter-bearing fallback needs a NEW backend route, which is a
/// typed blocker, NOT a frontend-faked signature).
///
/// FORWARD-COMPAT (no-cost): if `display_name` ever DOES carry a parenthesized parameter list (e.g. a
/// future server/adapter that emits `add(a: i32, b: i32)` or `fn add(a: i32, b: i32) -> i32`), the
/// parameter spans are parsed from it via the same depth-aware argument split the comma scanner uses
/// (generics/nested types do not split a parameter). This branch is retained purely as a forward path;
/// it is NOT asserted to fire against the current real backend. Returns `None` only for an empty name.
pub fn signature_from_code_nav_symbol(symbol: &CodeSymbolNavProjection) -> Option<SignatureInfo> {
    let name = symbol.display_name.trim();
    if name.is_empty() {
        return None;
    }
    let label = name.to_owned();
    // Find the FIRST top-level '(' and its matching ')' in the display name; the content between them
    // is the parameter list (split at top-level commas). Absent -> a bare-name signature.
    let params = match top_level_paren_args(&label) {
        Some(args) => args,
        None => {
            return Some(SignatureInfo {
                label,
                parameters: Vec::new(),
                documentation: None,
            })
        }
    };
    Some(SignatureInfo::from_label_and_param_strings(label, params))
}

/// The call the caret is in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Call {
    /// The byte offset of its open parenthesis.
    pub open_paren: usize,
    /// The name that is called.
    pub target: String,
    pub active_parameter: usize,
}

type Known = Option<(String, usize, CodeSymbolNavProjection)>;

/// The symbol of the last call that the code index was asked for, so a comma in that call does not ask again.
#[derive(Clone, Default)]
pub struct CalledSymbol(Arc<Mutex<Known>>);

impl CalledSymbol {
    fn slot(&self) -> MutexGuard<'_, Known> {
        self.0.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn get(&self, call: &Call) -> Option<CodeSymbolNavProjection> {
        self.slot()
            .as_ref()
            .filter(|(target, paren, _)| *target == call.target && *paren == call.open_paren)
            .map(|(_, _, symbol)| symbol.clone())
    }

    pub fn clear(&self) {
        *self.slot() = None;
    }
}

/// The language server comes first; the code index answers when it has nothing.
pub async fn resolve(
    server: Option<(&impl LanguageServer, &str, Position)>,
    index: &impl CodeNavigation,
    workspace_id: &str,
    call: &Call,
    known: &CalledSymbol,
) -> Option<SignatureHelpState> {
    if let Some((server, uri, position)) = server {
        let help = server.signature_help(uri, position).await;
        let state = help.and_then(|help| SignatureHelpState::from_lsp(&help, call.open_paren));
        if state.is_some() {
            return state;
        }
    }
    let symbol = match known.get(call) {
        Some(symbol) => symbol,
        None if workspace_id.is_empty() || call.target.is_empty() => return None,
        None => {
            let found = index
                .lookup_symbols(workspace_id, &call.target, 5)
                .await
                .unwrap_or_default();
            // The lookup goes by prefix: `add` also finds `address`. The exact name comes first.
            let symbol = found
                .iter()
                .find(|symbol| symbol.display_name == call.target)
                .or(found.first())?
                .clone();
            *known.slot() = Some((call.target.clone(), call.open_paren, symbol.clone()));
            symbol
        }
    };
    from_code_nav(&symbol, call.open_paren, call.active_parameter)
}
