//! Persistent Handpick field with attached Notes and grouped graph/command results.
//! Shared Handpick owns request fences and picker state. This host owns authorization,
//! offset paging and the existing typed navigation bus; native Notes retains writing ownership.
//!
//! Public legacy controls retain NodeIds 22 (input), 23 (clear), 24 (Loom) and their
//! bottom-rail.* author IDs. The nine scope IDs remain reachable through the scope menu.
//! RailQuerySlot receives explicit Search/Enter/Loom intents and clears on Clear or context retirement.
//! Project/file graph providers run off-frame with the authenticated account, session/workspace
//! fences, cancellation and a post-body active check. Other providers report their missing binding.
//! Each page supplies loaded rows; the API supplies no canonical total or snapshot revision.
//! Errors retain the literal query; access denial discards result content. No writing/save is faked.
use crate::diagnostics::gui_events::{record_gui_observation, GuiDiagnosticOperation as GuiOp, GuiDiagnosticPhase as GuiPhase};
mod composition;

use std::fmt;
use std::sync::{Arc, Mutex};

use egui::accesskit;

use crate::accessibility::emit_interactive_node;

/// Fixed AccessKit/egui `NodeId` of the rail QUERY input (Role::TextInput). Fresh band slot 22.
pub const RAIL_INPUT_NODE_ID: u64 = 22;
/// Fixed AccessKit/egui `NodeId` of the rail CLEAR (`x`) button (Role::Button). Fresh band slot 23.
pub const RAIL_CLEAR_NODE_ID: u64 = 23;
/// Fixed AccessKit/egui `NodeId` of the rail LOOM shortcut button (Role::Button). Fresh band slot 24.
pub const RAIL_LOOM_NODE_ID: u64 = 24;

/// Stable out-of-process author_id for the rail query input.
pub const RAIL_INPUT_AUTHOR_ID: &str = "bottom-rail.input";
/// Stable out-of-process author_id for the rail clear button.
pub const RAIL_CLEAR_AUTHOR_ID: &str = "bottom-rail.clear";
/// Stable out-of-process author_id for the rail Loom shortcut button.
pub const RAIL_LOOM_AUTHOR_ID: &str = "bottom-rail.loom";

/// The author_id PREFIX for a scope pill: `bottom-rail.scope.{scope_name}` (Role::Button).
pub const SCOPE_AUTHOR_ID_PREFIX: &str = "bottom-rail.scope.";

/// Persistent header height in logical pixels.
pub const RAIL_HEIGHT: f32 = 44.0;

// ===========================================================================
// Scope enum (the nine fixed rail scopes).
// ===========================================================================

/// The nine fixed search scopes the rail's pill strip exposes (the contract's
/// `project: file: pane: window: stash: trace: terminal: stage: layout:`). The scope narrows WHAT a
/// query searches; the active scope is set by clicking a pill OR by typing its colon-prefix into the
/// input (`project:foo`). The scope is part of the emitted [`RailQuery`] intent â€” a downstream consumer
/// decides how to apply it when it executes the search.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SearchScope {
    /// Whole-project Loom search (the default + the Loom shortcut).
    #[default]
    Project,
    /// File / annotated-file blocks.
    File,
    /// The active pane's content.
    Pane,
    /// The active window's surfaces.
    Window,
    /// The stash shelf (pinned/stashed blocks).
    Stash,
    /// Trace / flight-recorder entries.
    Trace,
    /// Terminal scrollback / sessions.
    Terminal,
    /// Stage entities.
    Stage,
    /// Saved layouts.
    Layout,
}

impl SearchScope {
    /// All nine scopes in the fixed left-to-right pill order.
    pub fn all() -> &'static [SearchScope] {
        &[
            SearchScope::Project,
            SearchScope::File,
            SearchScope::Pane,
            SearchScope::Window,
            SearchScope::Stash,
            SearchScope::Trace,
            SearchScope::Terminal,
            SearchScope::Stage,
            SearchScope::Layout,
        ]
    }

    /// The bare scope keyword (no colon): `"project"`, `"file"`, ... Used for the author_id suffix and
    /// the typed-prefix match.
    pub fn keyword(self) -> &'static str {
        match self {
            SearchScope::Project => "project",
            SearchScope::File => "file",
            SearchScope::Pane => "pane",
            SearchScope::Window => "window",
            SearchScope::Stash => "stash",
            SearchScope::Trace => "trace",
            SearchScope::Terminal => "terminal",
            SearchScope::Stage => "stage",
            SearchScope::Layout => "layout",
        }
    }

    /// Parse a bare scope keyword (no colon) back to a [`SearchScope`]. `None` for an unknown keyword.
    pub fn from_keyword(keyword: &str) -> Option<SearchScope> {
        SearchScope::all()
            .iter()
            .copied()
            .find(|s| s.keyword() == keyword)
    }

    /// The stable author_id for this scope's pill (`bottom-rail.scope.{keyword}`).
    pub fn author_id(self) -> String {
        format!("{SCOPE_AUTHOR_ID_PREFIX}{}", self.keyword())
    }

    /// The `content_type` facet this scope maps onto, if any (for the downstream consumer that will
    /// execute the search). A scope with no direct `content_type` (the cross-surface scopes â€”
    /// pane/window/trace/terminal/stage/layout, plus stash which has no distinct content_type) returns
    /// `None` and the consumer searches the whole graph with the typed query. `Project` is whole-project
    /// (no content_type filter). This is the rail's HONEST scope->facet mapping carried on the intent; it
    /// is NOT a backend request â€” the rail makes no backend call.
    pub fn content_type(self) -> Option<&'static str> {
        match self {
            // file / annotated_file blocks.
            SearchScope::File => Some("file"),
            // Project + stash + every cross-surface scope: no content_type facet (whole-graph query).
            _ => None,
        }
    }
}

impl fmt::Display for SearchScope {
    /// The colon-suffixed pill label (`"project:"`, `"file:"`, ...), per the contract.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:", self.keyword())
    }
}

// ===========================================================================
// Query parser (port of the React parseLoomSearchOperators).
// ===========================================================================

/// A parsed rail query: the residual free-text plus the resolved scope and the extracted operator
/// facets. Produced by [`parse_rail_query`]; this IS the search INTENT the rail emits and a downstream
/// pane/overlay consumes (the contract's `RailQuery`). The rail only PRODUCES this struct â€” it does not
/// execute a search.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RailQuery {
    /// The free-text remaining after every operator/scope prefix is stripped.
    pub free_text: String,
    /// The resolved scope: the typed colon-prefix wins over the pill selection (`project:foo` forces
    /// `Project` even if `File` was the active pill).
    pub scope: SearchScope,
    /// Tag-hub block ids from `tag:` / `mention:` operators (a downstream consumer sends as `tag_ids`).
    pub tag_ids: Vec<String>,
    /// Path filter from a `path:` / `folder:` operator (a downstream consumer decides how to apply it;
    /// the verified `search-v2` body has no dedicated path field, so the consumer folds it into the query
    /// â€” see [`effective_query`](Self::effective_query)).
    pub path: Option<String>,
    /// Content-kind filters from a `kind:` operator. A value that is a recognized `content_type`
    /// promotes to the resolved content_type (see [`resolved_content_type`](Self::resolved_content_type));
    /// an unrecognized value is captured in [`kind_errors`](Self::kind_errors) without panicking
    /// (PROOF-022-1e).
    pub kind_filters: Vec<String>,
    /// `kind:` values that did NOT match a known `content_type` (surfaced as a soft error, never a
    /// panic). Empty when every `kind:` value was valid.
    pub kind_errors: Vec<String>,
}

impl RailQuery {
    /// The `content_type` the emitted intent resolves to (for the downstream consumer): a valid `kind:`
    /// operator wins (most specific), else the active scope's mapping. `None` => whole-graph query. A
    /// pure helper over the parsed intent â€” no backend call.
    pub fn resolved_content_type(&self) -> Option<String> {
        // The first VALID kind: filter wins over the scope's mapping.
        for k in &self.kind_filters {
            if is_known_content_type(k) {
                return Some(k.clone());
            }
        }
        self.scope.content_type().map(str::to_owned)
    }

    /// The effective query string a downstream consumer would search with: the free-text plus any
    /// `path:` term folded in (the verified `search-v2` body has no path field, so the path narrows the
    /// FTS query honestly rather than a fabricated parameter). Empty path => just the free-text. A pure
    /// helper over the parsed intent â€” no backend call.
    pub fn effective_query(&self) -> String {
        match &self.path {
            Some(p) if !p.is_empty() => {
                if self.free_text.is_empty() {
                    p.clone()
                } else {
                    format!("{} {}", self.free_text, p)
                }
            }
            _ => self.free_text.clone(),
        }
    }
}

/// The lock-guarded shared slot the rail writes its emitted [`RailQuery`] intent into and a downstream
/// consumer / concurrent swarm reader clones-and-reads off the same lock (the contract's
/// `app_state.search_rail_query: Arc<Mutex<Option<RailQuery>>>`, HBR-SWARM). `None` until the first fire
/// (and reset to `None` by the clear button).
pub type RailQuerySlot = Arc<Mutex<Option<RailQuery>>>;

/// The recognized `content_type` keywords (mirror the backend `LoomBlockContentType` snake_case
/// serialization). Used to validate a `kind:` operator value and to map a scope.
pub fn is_known_content_type(value: &str) -> bool {
    matches!(
        value,
        "note" | "file" | "annotated_file" | "tag_hub" | "journal" | "canvas" | "view_def"
    )
}

/// Parse a raw rail query into a [`RailQuery`], resolving the scope and extracting operator facets.
///
/// A faithful port of the React `parseLoomSearchOperators` (`app/src/lib/loom_search_query.ts`) onto
/// Rust, plus the nine scope-prefix operators:
/// - tokenize on whitespace honoring double-quoted runs (so `path:"a b"` is one token);
/// - a token matching `^[A-Za-z_][A-Za-z0-9_]*:(.*)$` is an OPERATOR; dispatch by its lowercase name:
///   - `tag` / `mention` -> append the value to `tag_ids` (comma/space split);
///   - `path` / `folder`  -> set `path`;
///   - `kind`             -> append the value to `kind_filters` (and to `kind_errors` if unknown);
///   - one of the nine SCOPE keywords with an EMPTY value (`project:`) -> override the scope and drop
///     the token; with a NON-empty value (`project:foo`) -> override the scope AND keep `foo` as
///     free-text (so `project:hello world` -> scope=Project, free_text="hello world");
/// - any other token (non-operator, or an unrecognized operator) stays as free-text.
///
/// The `scope` argument is the pill-selected scope used UNLESS a typed scope-prefix overrides it
/// (typed prefix wins â€” AC-022-4). Never panics on malformed input (PROOF-022-1e).
pub fn parse_rail_query(raw: &str, scope: SearchScope) -> RailQuery {
    parse_rail_query_text(raw, scope, false)
}

fn parse_rail_query_text(raw: &str, scope: SearchScope, preserve_quotes: bool) -> RailQuery {
    let mut out = RailQuery {
        scope,
        ..RailQuery::default()
    };
    let mut free_parts: Vec<String> = Vec::new();

    for token in split_query_tokens(raw) {
        match split_operator(&token) {
            Some((op, value)) => {
                let op_lower = op.to_ascii_lowercase();
                // Scope-prefix operators take priority over the standard operator set so a scope
                // keyword is never misread as a content operator.
                if let Some(scope_override) = SearchScope::from_keyword(&op_lower) {
                    out.scope = scope_override;
                    // `project:foo` keeps `foo` as free-text; bare `project:` is just a scope selector.
                    let value = if preserve_quotes { value } else { value.replace('"', "") };
                    let v = value.trim();
                    if !v.is_empty() {
                        free_parts.push(v.to_owned());
                    }
                    continue;
                }
                match op_lower.as_str() {
                    "tag" | "mention" => {
                        for v in split_operator_values(&value.replace('"', "")) {
                            out.tag_ids.push(v);
                        }
                    }
                    "path" | "folder" => {
                        let value = value.replace('"', "");
                        let v = value.trim();
                        if !v.is_empty() {
                            out.path = Some(v.to_owned());
                        }
                    }
                    "kind" => {
                        for v in split_operator_values(&value.replace('"', "")) {
                            if !is_known_content_type(&v) {
                                out.kind_errors.push(v.clone());
                            }
                            out.kind_filters.push(v);
                        }
                    }
                    // An unrecognized operator (e.g. `foo:bar`) is NOT a known facet; keep the whole
                    // token as free-text (React parity: unknown operators fall through to the query).
                    _ => free_parts.push(if preserve_quotes { token } else { token.replace('"', "") }),
                }
            }
            // A plain token (no `name:` operator shape) is free-text.
            None => free_parts.push(if preserve_quotes { token } else { token.replace('"', "") }),
        }
    }

    out.free_text = free_parts.join(" ");
    out
}

/// Split a raw query into tokens on whitespace, honoring double-quoted runs (port of the React
/// `splitQueryTokens` state machine). Quotes remain available to the receiving parser;
/// whitespace inside quotes is preserved. Unterminated quotes consume to end-of-string. Never panics.
fn split_query_tokens(raw: &str) -> Vec<String> {
    let mut tokens: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut have_token = false;

    for ch in raw.chars() {
        match ch {
            '"' => {
                in_quotes = !in_quotes;
                current.push(ch);
                have_token = true; // a `""` is an (empty) token, matching the TS source.
            }
            c if c.is_whitespace() && !in_quotes => {
                if have_token {
                    tokens.push(std::mem::take(&mut current));
                    have_token = false;
                }
            }
            c => {
                current.push(c);
                have_token = true;
            }
        }
    }
    if have_token {
        tokens.push(current);
    }
    tokens
}

/// Split a token into `(operator_name, value)` IFF it matches `^[A-Za-z_][A-Za-z0-9_]*:(.*)$` (the
/// React `OPERATOR_PATTERN`), without a regex dependency (implementation note: prefer no-regex). The
/// value may be empty (`project:`). Returns `None` for a non-operator token.
fn split_operator(token: &str) -> Option<(String, String)> {
    let (name, value) = token.split_once(':')?;
    if name.is_empty() {
        return None;
    }
    let mut chars = name.chars();
    let first = chars.next()?;
    if !(first.is_ascii_alphabetic() || first == '_') {
        return None;
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return None;
    }
    Some((name.to_owned(), value.to_owned()))
}

/// Split an operator VALUE into individual entries on commas and whitespace, dropping blanks (port of
/// the React `splitOperatorValues`). `tag:a,b c` -> `["a", "b", "c"]`.
fn split_operator_values(value: &str) -> Vec<String> {
    value
        .split([',', ' ', '\t'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

// ===========================================================================
// Rail rendering.
// ===========================================================================

/// What the rail wants the shell to do after a frame. The rail owns its small transient UI state
/// (query text, active pill, focus); the shell owns the emitted-intent slot. The rail signals
/// scope/clear/fire changes through this outcome so the shell writes/clears the slot.
#[derive(Debug, Clone, PartialEq)]
pub enum RailOutcome {
    /// No explicit action this frame; the header host observes live input.
    None,
    /// Search or Enter emits the selected/typed scope; Loom explicitly searches the whole project.
    /// The shell writes the intent into [`RailQuerySlot`]. The rail makes no backend call. Loom forces
    /// the `project:` scope.
    Fire(Box<RailQuery>),
    /// The `x` clear button was pressed: reset the rail (the shell writes `None` into the slot).
    Clear,
}

/// Inputs the shell hands the rail each frame.
pub struct RailView {
    /// Whether a workspace is selected (an empty/absent workspace disables firing + shows a hint).
    pub has_workspace: bool,
    /// Theme-token colors so the rail flips dark<->light with the rest of the shell.
    pub colors: RailVisuals,
}

/// The theme tokens the rail paints with (from the active palette).
#[derive(Debug, Clone, Copy)]
pub struct RailVisuals {
    /// The active pill's fill.
    pub active_pill_bg: egui::Color32,
    /// An inactive pill's (ghost) fill.
    pub inactive_pill_bg: egui::Color32,
    /// Primary text.
    pub text: egui::Color32,
    /// Accent (the Loom shortcut highlight).
    pub accent: egui::Color32,
}

/// The result of rendering a frame: the outcome PLUS the current parsed query + active scope, so the
/// shell can observe the live intent without owning the egui memory.
pub struct RailFrame {
    pub literal: String,
    pub input_changed: bool,
    pub anchor: egui::Rect,
    pub focused: bool,
    pub select_current: bool,
    pub composing: bool,
    /// What the shell should do (fire / clear / nothing).
    pub outcome: RailOutcome,
    /// The CURRENT parsed query this frame (free-text + scope + facets).
    pub query: RailQuery,
}

/// Per-frame transient UI state stored in egui memory keyed to the rail id. The query text + the
/// pill-selected scope live here so they survive between frames without the shell owning egui memory.
#[derive(Debug, Clone, Default)]
struct RailUiState {
    /// The current raw query text in the input.
    query: String,
    composing: bool,
    /// The pill-selected scope (overridden by a typed colon-prefix at parse time). Defaults to
    /// [`SearchScope::Project`] (the rail's default scope).
    active_scope: SearchScope,
    /// A Loom submission overrides typed scope until the next edit, scope choice or generic search.
    project_shortcut: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RailSubmission {
    Search,
    Activate,
    Loom,
}

/// The egui-memory key for the rail's transient UI state.
fn state_id() -> egui::Id {
    egui::Id::new("bottom-rail.state")
}

/// Render the persistent field and legacy controls inside the host header panel.
pub fn show(ui: &mut egui::Ui, view: RailView) -> RailFrame {
    show_with_composition(ui, view, false)
}

fn show_with_composition(ui: &mut egui::Ui, view: RailView, owner_composing: bool) -> RailFrame {
    let mut state: RailUiState = ui
        .ctx()
        .data_mut(|d| d.get_temp::<RailUiState>(state_id()))
        .unwrap_or_default();

    let mut anchor = egui::Rect::NOTHING;
    let mut focused = false;
    let mut composing_frame = false;
    let mut input_changed = false;
    let mut outcome = RailOutcome::None;
    let mut submission = None;
    let mut clear = false;
    let ime_frame = owner_composing
        || ui.input(|input| input.events.iter().any(|event| matches!(event, egui::Event::Ime(_))));

    let input_egui_id = unsafe { egui::Id::from_high_entropy_bits(RAIL_INPUT_NODE_ID) };
    let clear_egui_id = unsafe { egui::Id::from_high_entropy_bits(RAIL_CLEAR_NODE_ID) };
    let loom_egui_id = unsafe { egui::Id::from_high_entropy_bits(RAIL_LOOM_NODE_ID) };

    ui.horizontal_centered(|ui| {
        // Compact scope menu preserves the original scope identities.
        let menu = ui.menu_button(state.active_scope.to_string(), |ui| {
            for &scope in SearchScope::all() {
                if scope_pill(ui, scope, state.active_scope == scope, &view.colors).clicked() && !state.composing && !ime_frame {
                    input_changed |= state.active_scope != scope || state.project_shortcut;
                    state.active_scope = scope;
                    state.project_shortcut = false;
                    ui.close();
                }
            }
        });
        ui.ctx().accesskit_node_builder(menu.response.id, |node| node.set_author_id("handpick.scopes"));

        ui.separator();

        // â”€â”€ The Loom shortcut + clear button, right-aligned so the input fills the middle. â”€â”€
        // Laid out right-to-left so the input's `desired_width(INFINITY)` fills the gap to the left of
        // these fixed-size buttons (egui right_to_left reserves them first â€” so the input is ALWAYS
        // visible regardless of how many pills render to the left â€” RISK-022-B).
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if rail_button(ui, RailButton {
                id: egui::Id::new("handpick.search"),
                author_id: "handpick.search",
                text: "Search",
                label: "Search selected writing or the field in its selected or typed scope",
                hover: "Search now, in the scope chosen at the left of the field. With text selected in the attached note: search for that text.",
                on: None,
                color: view.colors.accent,
            }) {
                submission = Some(RailSubmission::Search);
            }

            // Loom shortcut at its FIXED id (NodeId 24): forces project: scope + emits (one click from
            // any surface). Uses the codebase's fixed-id button pattern (allocate + interact at the fixed
            // id + manual paint + widget_info + node) so its AccessKit NodeId is stable across frames /
            // restarts (RISK-022-F), matching its DECLARED_IDENTITIES entry.
            if rail_button(ui, RailButton {
                id: loom_egui_id,
                author_id: RAIL_LOOM_AUTHOR_ID,
                text: "Loom",
                label: "Search the whole project (Loom)",
                hover: "Search the whole project, whatever scope is chosen or typed. Stays on until you change the text or the scope, or press Search.",
                on: Some(state.project_shortcut),
                color: view.colors.accent,
            }) {
                submission = Some(RailSubmission::Loom);
            }

            // Clear (x) button at its FIXED id (NodeId 23).
            if fixed_id_button(
                ui,
                clear_egui_id,
                RAIL_CLEAR_AUTHOR_ID,
                "x",
                "Clear the search",
                view.colors.text,
                view.colors.inactive_pill_bg,
            ) {
                clear = true;
            }

            // â”€â”€ The free-text input fills the remaining middle width at its FIXED id (NodeId 22). â”€â”€
            let edit = egui::TextEdit::singleline(&mut state.query)
                .id(input_egui_id)
                .hint_text("Search your workspace…")
                .desired_width(f32::INFINITY);
            let edit_response = ui.add(edit);
            if edit_response.changed() {
                input_changed = true;
                state.project_shortcut = false;
            }
            anchor = edit_response.rect;
            focused = edit_response.gained_focus();
            if edit_response.has_focus() || edit_response.lost_focus() {
                ui.input(|input| {
                    for event in &input.events {
                        if let egui::Event::Ime(ime) = event {
                            match ime {
                                egui::ImeEvent::Enabled | egui::ImeEvent::Preedit(_) => state.composing = true,
                                egui::ImeEvent::Commit(_) | egui::ImeEvent::Disabled => state.composing = false,
                            }
                        }
                    }
                });
            }
            composing_frame = state.composing || ime_frame;
            if edit_response.lost_focus() { state.composing = false; }
            emit_interactive_node(ui.ctx(), input_egui_id, RAIL_INPUT_AUTHOR_ID);
            ui.ctx().accesskit_node_builder(input_egui_id, |node| {
                node.add_action(egui::accesskit::Action::SetValue);
            });
            if let Some(replacement) = crate::mcp::accesskit_string_set_value(ui, input_egui_id).filter(|_| !state.composing && !ime_frame) {
                input_changed |= state.query != replacement || state.project_shortcut;
                state.query = replacement;
                state.project_shortcut = false;
                ui.ctx().request_repaint();
            }
            if !composing_frame && edit_response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                submission = Some(RailSubmission::Activate);
            }
        });
    });

    let submission = submission.filter(|_| !composing_frame);
    let select_current = submission == Some(RailSubmission::Activate);
    if let Some(submission) = submission {
        let project_shortcut = submission == RailSubmission::Loom;
        input_changed |= state.project_shortcut != project_shortcut;
        state.project_shortcut = project_shortcut;
        if project_shortcut {
            input_changed |= state.active_scope != SearchScope::Project;
            state.active_scope = SearchScope::Project;
        }
    }

    let mut parsed = parse_rail_query(&state.query, state.active_scope);
    if state.project_shortcut {
        parsed.scope = SearchScope::Project;
    }

    // â”€â”€ Clear: empty the input, reset the scope to default, signal the shell to clear the slot. â”€â”€
    if clear && !composing_frame {
        input_changed |= !state.query.is_empty() || state.active_scope != SearchScope::default()
            || state.project_shortcut;
        state.query.clear();
        state.active_scope = SearchScope::default();
        state.project_shortcut = false;
        parsed = parse_rail_query(&state.query, state.active_scope);
        outcome = RailOutcome::Clear;
    } else if submission.is_some() {
        outcome = RailOutcome::Fire(Box::new(parsed.clone()));
    }

    // Persist the transient state.
    ui.ctx()
        .data_mut(|d| d.insert_temp(state_id(), state.clone()));

    RailFrame {
        literal: state.query.clone(),
        input_changed,
        anchor,
        focused,
        select_current,
        composing: composing_frame,
        outcome,
        query: parsed,
    }
}

/// Render one scope pill as a selectable button carrying its stable author_id (Role::Button). The
/// active pill is filled with the accent-soft background; inactive pills are ghost. The pill label is
/// the colon-suffixed scope string (`"project:"`).
fn scope_pill(
    ui: &mut egui::Ui,
    scope: SearchScope,
    selected: bool,
    colors: &RailVisuals,
) -> egui::Response {
    let fill = if selected {
        colors.active_pill_bg
    } else {
        colors.inactive_pill_bg
    };
    let label = egui::RichText::new(scope.to_string())
        .color(colors.text)
        .small();
    let resp = ui.add(
        egui::Button::new(label)
            .fill(fill)
            .small()
            .selected(selected),
    );
    // Stable author_id + Button role + selected state on the SAME live node egui built for the pill.
    let author_id = scope.author_id();
    let aria = format!("Scope {}", scope);
    ui.ctx().accesskit_node_builder(resp.id, move |node| {
        node.set_role(accesskit::Role::Button);
        node.set_author_id(author_id);
        node.set_label(aria);
        if selected {
            node.set_selected(true);
        }
    });
    resp
}

/// One of the two actions at the end of the field. `on` is the state of a button that stays on.
struct RailButton<'a> {
    id: egui::Id,
    author_id: &'a str,
    text: &'a str,
    label: &'a str,
    hover: &'a str,
    on: Option<bool>,
    color: egui::Color32,
}

/// Render a [`RailButton`] with the frame of an ordinary button, at its fixed id. Returns `true` if clicked.
fn rail_button(ui: &mut egui::Ui, button: RailButton<'_>) -> bool {
    let text = ui.painter().layout_no_wrap(
        button.text.to_owned(),
        egui::FontId::proportional(13.0),
        button.color,
    );
    let size = egui::vec2(text.size().x + 12.0, (RAIL_HEIGHT - 8.0).max(16.0));
    let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
    let resp = ui
        .interact(rect, button.id, egui::Sense::click())
        .on_hover_text(button.hover);
    if ui.is_rect_visible(rect) {
        let look = ui.style().interact_selectable(&resp, button.on == Some(true));
        ui.painter().rect(
            rect.shrink2(egui::vec2(0.0, 5.0)),
            look.corner_radius,
            look.weak_bg_fill,
            look.bg_stroke,
            egui::StrokeKind::Inside,
        );
        ui.painter().galley(rect.center() - text.size() * 0.5, text, button.color);
    }
    resp.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Button, ui.is_enabled(), button.label)
    });
    ui.ctx().accesskit_node_builder(button.id, |node| {
        node.set_role(accesskit::Role::Button);
        node.set_author_id(button.author_id.to_owned());
        node.set_label(button.label.to_owned());
        if let Some(on) = button.on {
            node.set_toggled(accesskit::Toggled::from(on));
        }
    });
    resp.clicked()
}

/// Render a small text button at a FIXED `egui::Id` so its AccessKit `NodeId` is stable across frames
/// and process restarts (the codebase's `left_rail::activity_button` pattern: allocate -> interact at
/// the fixed id -> manual paint -> widget_info -> node). Returns `true` if clicked this frame. Used for
/// the rail's two fixed-band controls (Loom shortcut, clear button) so they match their
/// `DECLARED_IDENTITIES` node_ids (RISK-022-F: no per-frame hashed ids for the declared controls).
fn fixed_id_button(
    ui: &mut egui::Ui,
    id: egui::Id,
    author_id: &str,
    glyph: &str,
    tooltip: &str,
    text_color: egui::Color32,
    bg: egui::Color32,
) -> bool {
    let g = ui.painter().layout_no_wrap(
        glyph.to_owned(),
        egui::FontId::proportional(13.0),
        text_color,
    );
    let size = egui::vec2(g.size().x + 12.0, (RAIL_HEIGHT - 8.0).max(16.0));
    let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
    let resp = ui
        .interact(rect, id, egui::Sense::click())
        .on_hover_text(tooltip);
    if ui.is_rect_visible(rect) {
        let fill = if resp.hovered() {
            bg
        } else {
            egui::Color32::TRANSPARENT
        };
        ui.painter().rect_filled(rect, 3.0, fill);
        let g2 = ui.painter().layout_no_wrap(
            glyph.to_owned(),
            egui::FontId::proportional(13.0),
            text_color,
        );
        ui.painter().galley(
            egui::pos2(
                rect.center().x - g2.size().x * 0.5,
                rect.center().y - g2.size().y * 0.5,
            ),
            g2,
            text_color,
        );
    }
    resp.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Button, ui.is_enabled(), tooltip)
    });
    let author_id = author_id.to_owned();
    let label = tooltip.to_owned();
    ui.ctx().accesskit_node_builder(id, move |node| {
        node.set_role(accesskit::Role::Button);
        node.set_author_id(author_id);
        node.set_label(label);
    });
    resp.clicked()
}


type Hit = crate::quick_switcher::LoomGraphSearchHit;
enum HeaderFetchError {
    Denied,
    Retired,
    Message(String),
}
impl From<String> for HeaderFetchError {
    fn from(message: String) -> Self { Self::Message(message) }
}
impl From<&str> for HeaderFetchError {
    fn from(message: &str) -> Self { Self::Message(message.to_owned()) }
}
type HeaderPage = (Arc<()>, handpick::Fence, Result<Vec<Hit>, HeaderFetchError>);

struct AdmittedHeaderQuery {
    parsed: RailQuery,
    draft_revision: u64,
}

/// Account-bound host state; shared Handpick owns query fences and grouped presentation.
#[derive(Default)]
pub struct HandpickHost {
    notes: composition::MountedNotes,
    account: Option<Arc<crate::local_account::AuthenticatedContext>>,
    workspace: String,
    backend: String,
    binding: Arc<()>,
    input_seen: bool,
    pub binding_changed: bool,
    session: Option<handpick::Session>,
    picker: handpick::Picker,
    rows: Vec<Hit>,
    commands: Vec<&'static crate::command_registry::AppCommand>,
    command_context: Option<crate::command_registry::EditorMenuEnableContext>,
    command_action: Option<&'static str>,
    delivery: Arc<Mutex<Option<HeaderPage>>>,
    task: Option<tokio::task::JoinHandle<()>>,
    query: Option<AdmittedHeaderQuery>,
    due: Option<std::time::Instant>,
    error: Option<String>,
    open: bool,
    results_presentation: Option<(egui::Context, egui::ViewportId, u64)>,
    exhausted: bool,
    skip_focus_open: bool,
    lookup_from_notes: bool,
    observations: bool,
}

impl Drop for HandpickHost {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
            if self.observations { record_gui_observation(GuiOp::HandpickRetrieval, GuiPhase::Stale); }
        }
        if let Some(session) = &mut self.session { session.revoke(); }
    }
}

impl HandpickHost {
    pub fn set_command_context(&mut self, context: crate::command_registry::EditorMenuEnableContext) {
        self.command_context = Some(context);
    }

    pub fn take_command_action(&mut self) -> Option<&'static str> {
        self.command_action.take()
    }

    fn command_enabled(&self, command: &crate::command_registry::AppCommand) -> bool {
        self.account.as_ref().is_some_and(|account| account.is_active())
            && !crate::command_registry::effective_disabled(command,
                self.command_context.unwrap_or(crate::command_registry::EditorMenuEnableContext::unavailable()))
    }

    fn activate_command(&mut self, key: &handpick::ResultKey) -> bool {
        if key.provider.as_str() != "native.commands" { return false; }
        let command = self.commands.iter().copied().find(|command| command.id == key.result.as_str());
        let Some(command) = command.filter(|command| self.command_enabled(command)) else { return false; };
        if let Some(session) = &mut self.session {
            if let Err(error) = session.select(key.clone()) {
                self.error = Some(error.to_string());
                return false;
            }
        } else { return false; }
        self.command_action = Some(command.id);
        true
    }

    pub fn matches_context(&self, workspace: &str,
        account: Option<&Arc<crate::local_account::AuthenticatedContext>>, base: &str) -> bool {
        self.workspace == workspace && self.backend == base && match (&self.account, account) {
            (Some(previous), Some(current)) => Arc::ptr_eq(previous, current) && current.is_active(),
            (None, None) => true,
            _ => false,
        }
    }

    pub fn retained_note_bindings(&self) -> Vec<(String, String)> {
        self.notes.retained_bindings()
    }

    pub fn visible_note_binding(&self) -> Option<(String, String)> {
        self.notes.visible_binding()
    }

    pub fn focused_note_binding(&self) -> Option<(String, String)> {
        self.notes.focused_binding()
    }

    pub fn take_released_note_bindings(&mut self) -> Vec<(String, String)> {
        self.notes.take_released_bindings()
    }

    fn bind(&mut self, ctx: &egui::Context, workspace: &str,
        account: Option<Arc<crate::local_account::AuthenticatedContext>>, base: &str) {
        let same = self.matches_context(workspace, account.as_ref(), base);
        self.binding_changed = !same;
        if same { return; }
        let mut notes = std::mem::take(&mut self.notes);
        notes.retire_session();
        let command_context = self.command_context;
        *self = Self::default();
        self.command_context = command_context;
        self.notes = notes;
        self.binding_changed = true;
        ctx.data_mut(|data| data.remove::<RailUiState>(state_id()));
        let input = unsafe { egui::Id::from_high_entropy_bits(RAIL_INPUT_NODE_ID) };
        egui::TextEdit::store_state(ctx, input, egui::text_edit::TextEditState::default());
        ctx.memory_mut(|memory| memory.surrender_focus(input));
        self.workspace = workspace.to_owned();
        self.backend = base.to_owned();
        self.account = account.filter(|account| account.is_active());
        if let Some(account) = &self.account {
            match handpick::ContextId::new(account.session_id.clone()) {
                Ok(context) => self.session = Some(handpick::Session::new(context, handpick::Limits {
                    max_text_bytes: 65536, max_pins: 0, max_items: 1024,
                    max_item_bytes: 65536, max_actions_per_item: 1,
                })),
                Err(_) => self.error = Some("Invalid authenticated search context".into()),
            }
        }
    }

    fn replace_input(&mut self, frame: &RailFrame) {
        let changed = frame.input_changed || !self.input_seen;
        if !changed { return; }
        self.input_seen = true;
        // Retire all prior admission and delivery before attempting the exact new literal.
        self.query = None;
        if let Some(task) = self.task.take() {
            task.abort();
            if self.observations { record_gui_observation(GuiOp::HandpickRetrieval, GuiPhase::Stale); }
        }
        self.delivery = Arc::new(Mutex::new(None));
        self.rows.clear();
        self.commands.clear();
        self.command_action = None;
        self.picker = handpick::Picker::new();
        self.error = None;
        self.exhausted = false;
        self.open = !frame.literal.trim().is_empty();
        self.due = None;
        if let Some(session) = &mut self.session {
            if let Err(error) = session.begin().and_then(|_| session.set_draft(frame.literal.clone())) {
                self.error = Some(error.to_string());
                if self.observations && frame.input_changed { record_gui_observation(GuiOp::HandpickInput, GuiPhase::Rejected); }
                return;
            }
            let mut parsed = parse_rail_query_text(&frame.literal, frame.query.scope, true);
            // The rail already resolved selected, typed and explicit Loom scope precedence.
            parsed.scope = frame.query.scope;
            self.query = Some(AdmittedHeaderQuery {
                parsed,
                draft_revision: session.draft_revision(),
            });
        }
        if self.observations && frame.input_changed { record_gui_observation(GuiOp::HandpickInput, GuiPhase::Accepted); }
        if self.open {
            self.due = Some(std::time::Instant::now() + std::time::Duration::from_millis(150));
        }
    }

    fn admitted_query(&self, literal: &str) -> Option<&AdmittedHeaderQuery> {
        self.query.as_ref().filter(|admitted| self.session.as_ref().is_some_and(|session|
            session.draft() == literal && session.draft_revision() == admitted.draft_revision))
    }

    fn fence_legacy_intent(&self, frame: &mut RailFrame) {
        if matches!(&frame.outcome, RailOutcome::Fire(_)) && self.admitted_query(&frame.literal).is_none() {
            frame.outcome = RailOutcome::None;
        }
    }

    fn request(&mut self, ctx: &egui::Context, runtime: Option<&tokio::runtime::Handle>, literal: &str) {
        self.due = None;
        if self.task.is_some() { return; }
        let Some(admitted) = self.admitted_query(literal) else {
            if self.observations { record_gui_observation(GuiOp::HandpickRetrieval, GuiPhase::Rejected); }
            self.error = Some("Current input has not been admitted; edit the query before searching".into());
            return;
        };
        let mut query = admitted.parsed.clone();
        if !query.kind_errors.is_empty() {
            if self.observations { record_gui_observation(GuiOp::HandpickRetrieval, GuiPhase::Rejected); }
            self.error = Some("Unsupported kind filter; query retained".into()); return;
        }
        use unicode_normalization::UnicodeNormalization;
        let normalized: String = query.free_text.nfc().collect();
        let parsed = match handpick::parse_query(&normalized) {
            Ok(parsed) => parsed,
            Err(error) => { self.error = Some(error.to_string()); return; }
        };
        if parsed.incomplete || !parsed.unsupported.is_empty() {
            self.error = Some("This query mode needs its native provider; query retained".into()); return;
        }
        if matches!(parsed.purpose, handpick::QueryPurpose::Commands | handpick::QueryPurpose::Settings) {
            if query.scope != SearchScope::Project || !query.tag_ids.is_empty() || query.path.is_some()
                || !query.kind_filters.is_empty() || has_legacy_filters(literal)
                || parsed.tag.is_some() || parsed.area.is_some() || parsed.task.is_some()
                || parsed.result_type.as_deref().is_some_and(|kind| !matches!(kind, "command" | "settings")) {
                self.error = Some("These filters are not supported by the command owner; query retained".into());
                return;
            }
            if let Err(error) = self.present_commands(&parsed) { self.error = Some(error); }
            return;
        }
        let source_kind = graph_source_kind(parsed.result_type.as_deref());
        if !matches!(query.scope, SearchScope::Project | SearchScope::File) {
            if self.observations { record_gui_observation(GuiOp::HandpickRetrieval, GuiPhase::Unavailable); }
            self.error = Some("This scope has no graph provider yet. Its existing search intent remains available.".into());
            return;
        }
        if parsed.words.is_empty() {
            if self.observations { record_gui_observation(GuiOp::HandpickRetrieval, GuiPhase::Rejected); }
            self.error = Some("Enter search text to query the graph".into()); return;
        }
        if (parsed.result_type.is_some() && source_kind.is_none()) || parsed.area.is_some() || parsed.task.is_some() {
            if self.observations { record_gui_observation(GuiOp::HandpickRetrieval, GuiPhase::Unavailable); }
            self.error = Some("This query mode needs its native provider; query retained".into()); return;
        }
        // Preserve token spelling and quoting. The type travels through source_kinds, never q.
        let tokens = split_query_tokens(&normalized);
        if tokens.iter().any(|token| token.contains('"') && token.chars().any(char::is_whitespace)) {
            // The current graph owner strips quotes then splits words; it cannot promise a phrase.
            self.error = Some("Exact phrase search needs its graph provider; query retained".into()); return;
        }
        query.free_text = tokens.into_iter().filter(|token|
            !split_operator(token).is_some_and(|(name, _)| name.eq_ignore_ascii_case("type")))
            .collect::<Vec<_>>().join(" ");
        let query = HeaderGraphQuery { intent: query, source_kind };
        let (Some(account), Some(runtime), Some(session)) = (&self.account, runtime, &mut self.session) else {
            if self.observations { record_gui_observation(GuiOp::HandpickRetrieval, GuiPhase::Unavailable); }
            self.error = Some("Connect an authenticated workspace to search".into()); return;
        };
        if !account.is_active() || self.workspace.is_empty() {
            if self.observations { record_gui_observation(GuiOp::HandpickRetrieval, GuiPhase::Rejected); }
            return;
        }
        let fence = match session.begin() {
            Ok(fence) => fence,
            Err(error) => {
                if self.observations { record_gui_observation(GuiOp::HandpickRetrieval, GuiPhase::Rejected); }
                self.error = Some(error.to_string()); return;
            }
        };
        if self.observations { record_gui_observation(GuiOp::HandpickRetrieval, GuiPhase::Accepted); }
        self.error = None;
        let offset = self.rows.len();
        let account = account.clone();
        let workspace = self.workspace.clone();
        let base = self.backend.clone();
        let binding = self.binding.clone();
        let delivery = self.delivery.clone();
        let repaint = ctx.clone();
        self.task = Some(runtime.spawn(async move {
            let result = fetch_header_page(&base, &workspace, account, &query, offset).await;
            if let Ok(mut slot) = delivery.lock() { *slot = Some((binding, fence, result)); }
            repaint.request_repaint();
        }));
        if self.observations { record_gui_observation(GuiOp::HandpickRetrieval, GuiPhase::Pending); }
    }

    fn restart(&mut self, ctx: &egui::Context, runtime: Option<&tokio::runtime::Handle>, literal: &str) {
        if let Some(task) = self.task.take() {
            task.abort();
            if self.observations { record_gui_observation(GuiOp::HandpickRetrieval, GuiPhase::Stale); }
        }
        self.delivery = Arc::new(Mutex::new(None));
        self.rows.clear();
        self.commands.clear();
        self.command_action = None;
        self.picker = handpick::Picker::new();
        self.exhausted = false;
        self.request(ctx, runtime, literal);
    }

    fn present_commands(&mut self, parsed: &handpick::ParsedQuery) -> Result<(), String> {
        if !self.account.as_ref().is_some_and(|account| account.is_active()) {
            return Err("Connect an authenticated workspace to use commands".into());
        }
        let commands: Vec<_> = crate::command_registry::filtered_commands(
            parsed.words.first().map_or("", String::as_str)).into_iter()
            .filter(|command| parsed.words.iter().skip(1).all(|term|
                crate::command_registry::matches_query(command, term)))
            .filter(|command| parsed.purpose != handpick::QueryPurpose::Settings || command.id.starts_with("settings."))
            .collect();
        let descriptors = commands.iter().map(|command| Ok(handpick::SearchItem {
            key: handpick::ResultKey {
                provider: handpick::ProviderId::new("native.commands").map_err(str::to_owned)?,
                result: handpick::ResultId::new(command.id).map_err(str::to_owned)?,
            },
            label: command.label.into(), detail: Some(command.description.into()),
            actions: vec![handpick::Action {
                id: handpick::ActionId::new(command.id).map_err(str::to_owned)?,
                kind: if parsed.purpose == handpick::QueryPurpose::Settings {
                    handpick::ActionKind::RevealSetting
                } else { handpick::ActionKind::RunCommand },
            }],
        })).collect::<Result<Vec<_>, String>>()?;
        let session = self.session.as_mut().ok_or("Search session unavailable")?;
        let fence = session.begin().map_err(|error| error.to_string())?;
        session.deliver(&fence, handpick::Channel::Search, handpick::DeliveryStatus::Complete, descriptors.clone())
            .map_err(|error| error.to_string())?;
        let loaded = descriptors.len() as u32;
        self.picker.set_results(descriptors.into_iter().map(|item| handpick::PickerItem {
            item, category: handpick::ResultCategory::Actions, location: None,
            highlights: Vec::new(), preview: None,
        }).collect(), vec![handpick::PickerCoverage {
            category: handpick::ResultCategory::Actions, status: handpick::DeliveryStatus::Complete,
            loaded, total: Some(loaded),
        }]).map_err(|error| error.to_string())?;
        self.rows.clear();
        self.commands = commands;
        self.exhausted = true;
        self.error = None;
        if self.observations { record_gui_observation(GuiOp::HandpickRetrieval, GuiPhase::Completed); }
        Ok(())
    }

    fn drain(&mut self) {
        let delivery = self.delivery.lock().ok().and_then(|mut slot| slot.take());
        let Some((binding, fence, result)) = delivery else { return; };
        let Some(session) = &mut self.session else {
            if self.observations { record_gui_observation(GuiOp::HandpickRetrieval, GuiPhase::Stale); }
            return;
        };
        if !Arc::ptr_eq(&self.binding, &binding)
            || !self.account.as_ref().is_some_and(|account| account.is_active())
            || !self.query.as_ref().is_some_and(|admitted| admitted.draft_revision == session.draft_revision())
            || session.fence() != fence {
            if self.observations { record_gui_observation(GuiOp::HandpickRetrieval, GuiPhase::Stale); }
            return;
        }
        self.task = None;
        let page = match result {
            Ok(page) => page,
            Err(error) => {
                if self.observations {
                    let phase = match &error {
                        HeaderFetchError::Denied => GuiPhase::Rejected,
                        HeaderFetchError::Retired => GuiPhase::Stale,
                        HeaderFetchError::Message(_) => GuiPhase::Failed,
                    };
                    record_gui_observation(GuiOp::HandpickRetrieval, phase);
                }
                self.error = Some(match error {
                    HeaderFetchError::Denied | HeaderFetchError::Retired => {
                        self.rows.clear();
                        self.picker = handpick::Picker::new();
                        let _ = session.deliver(&fence, handpick::Channel::Search, handpick::DeliveryStatus::Failed, Vec::new());
                        "Search access denied or account retired; reconnect or change workspace".to_owned()
                    }
                    HeaderFetchError::Message(message) => message,
                });
                return;
            }
        };
        let exhausted = page.len() < 50;
        let mut rows = self.rows.clone();
        rows.extend(page);
        let descriptors = match rows.iter().map(header_item).collect::<Result<Vec<_>, _>>() {
            Ok(items) => items,
            Err(error) => {
                if self.observations { record_gui_observation(GuiOp::HandpickRetrieval, GuiPhase::Rejected); }
                self.error = Some(error); return;
            }
        };
        let status = if exhausted { handpick::DeliveryStatus::Complete } else { handpick::DeliveryStatus::Partial };
        if let Err(error) = session.deliver(&fence, handpick::Channel::Search, status, descriptors.clone()) {
            if self.observations { record_gui_observation(GuiOp::HandpickRetrieval, GuiPhase::Rejected); }
            self.error = Some(format!("Search admission failed ({error}); restart the search or narrow the query"));
            return;
        }
        // `rows` keeps every loaded hit for the paging offset; the list shows each note once.
        let items: Vec<_> = descriptors.into_iter().zip(&rows)
            .filter(|(_, hit)| !crate::quick_switcher::is_doubled_note(hit, &rows))
            .map(|(item, hit)| handpick::PickerItem {
                item, category: header_category(hit), location: header_location(hit), highlights: Vec::new(), preview: None,
            }).collect();
        let coverage = handpick::ResultCategory::ALL.into_iter().filter_map(|category| {
            let loaded = items.iter().filter(|row| row.category == category).count() as u32;
            (loaded > 0).then_some(handpick::PickerCoverage { category, status, loaded,
                total: exhausted.then_some(loaded) })
        }).collect();
        if let Err(error) = self.picker.set_results(items, coverage) {
            if self.observations { record_gui_observation(GuiOp::HandpickRetrieval, GuiPhase::Rejected); }
            self.error = Some(error.to_string()); return;
        }
        // The list scrolls, so every loaded row of an open group is shown.
        for group in self.picker.view().groups.iter().filter(|group| !group.collapsed) {
            for _ in 0..(group.loaded - group.shown).div_ceil(3) { self.picker.show_more(group.category); }
        }
        self.rows = rows;
        self.exhausted = exhausted;
        // Accepted transport/projection transition only; this says nothing about corpus coverage.
        if self.observations { record_gui_observation(GuiOp::HandpickRetrieval, GuiPhase::Completed); }
    }
}

/// Mount the persistent field and attached grouped dropdown without owning native Notes drafts.
pub fn show_header(ctx: &egui::Context, view: RailView, host: &mut HandpickHost,
    workspace: &str, account: Option<Arc<crate::local_account::AuthenticatedContext>>,
    runtime: Option<&tokio::runtime::Handle>, base: &str, observations: bool,
    current_note: Option<Arc<Mutex<crate::rich_editor::renderer::rich_editor_widget::RichEditorState>>>,
    notes_store: &crate::editor_pane_factories::RichEditorDocumentStore,
    notes_mount: &crate::editor_pane_factories::RichEditorPaneMount) -> (RailFrame, Option<Hit>) {
    host.observations = observations;
    host.bind(ctx, workspace, account, base);
    let results_were_presented = host.results_presentation.take().is_some_and(|(context, viewport, frame)|
        &context == ctx && viewport == ctx.viewport_id()
            && frame.checked_add(1) == Some(ctx.cumulative_frame_nr()));
    host.observations = observations;
    host.drain();
    host.notes.prepare(ctx, workspace, host.account.as_ref(), base, current_note,
        notes_store, runtime, observations);
    let input_id = unsafe { egui::Id::from_high_entropy_bits(RAIL_INPUT_NODE_ID) };
    let native_popup_open = egui::Popup::is_any_open(ctx);
    let composing = ctx.data_mut(|data| data.get_temp::<RailUiState>(state_id()))
        .is_some_and(|state| state.composing)
        || host.notes.composing()
        || ctx.input(|input| input.events.iter().any(|event| matches!(event, egui::Event::Ime(_))));
    host.notes.completion_before_input(ctx, workspace, host.account.as_ref(), base, runtime, composing);
    let mut selection_moved = false;
    if host.open && !native_popup_open && !composing && ctx.memory(|memory| memory.has_focus(input_id)) {
        for (key, delta) in [(egui::Key::ArrowDown, 1), (egui::Key::ArrowUp, -1)] {
            if ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, key)) {
                host.picker.move_selection(delta);
                selection_moved = true;
            }
        }
    }
    let selected_query = host.notes.take_selected_query(ctx, composing);
    if let Some(text) = &selected_query {
        ctx.data_mut(|data| {
            let mut state = data.get_temp::<RailUiState>(state_id()).unwrap_or_default();
            state.query = text.clone();
            state.project_shortcut = false;
            data.insert_temp(state_id(), state);
        });
        host.input_seen = false;
        host.open = true;
        host.lookup_from_notes = true;
        ctx.memory_mut(|memory| memory.request_focus(input_id));
    }
    host.notes.prepare_search_button(ctx, composing);
    let mut expand_id = None;
    let mut notes_close_rect = None;
    let header = egui::TopBottomPanel::top("handshake_handpick_header")
        .resizable(false).show(ctx, |ui| {
            let field = egui::Frame::new().fill(view.colors.inactive_pill_bg)
                .inner_margin(4.0).show(ui, |ui| {
                    let frame = ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let expand = ui.add_enabled(host.account.as_ref().is_some_and(|account| account.is_active()),
                            egui::Button::new(if host.notes.expanded() { "Compact" } else { "Expand" }));
                        expand_id = Some(expand.id);
                        ctx.accesskit_node_builder(expand.id, |node| {
                            node.set_author_id("handpick.notes.open");
                            node.set_expanded(host.notes.expanded());
                        });
                        if expand.clicked() && !composing { host.notes.toggle(); }
                        crate::context_menu::offer_to_model(&expand);
                        expand.on_hover_text("Expand or compact the attached note. Right-click to attach the current Notes editor.")
                            .context_menu(|ui| {
                                let attach = ui.add_enabled(!composing && !host.notes.composing(), egui::Button::new("Attach current note"));
                                ctx.accesskit_node_builder(attach.id, |node| node.set_author_id("handpick.notes.attach-current"));
                                if attach.clicked() { host.notes.request_attach_current(); ui.close(); }
                            });
                        let (closed, close_rect) = host.notes.controls(ui, workspace, host.account.as_ref(), base, composing);
                        notes_close_rect = close_rect;
                        let mut frame = show_with_composition(ui, view, composing);
                        if closed {
                            let scope = ctx.data_mut(|data| {
                                let mut state = data.get_temp::<RailUiState>(state_id()).unwrap_or_default();
                                state.query.clear();
                                state.project_shortcut = false;
                                let scope = state.active_scope;
                                data.insert_temp(state_id(), state);
                                scope
                            });
                            frame.literal.clear();
                            frame.query = parse_rail_query(&frame.literal, scope);
                            frame.input_changed = true;
                            frame.select_current = false;
                            frame.outcome = RailOutcome::Clear;
                            host.lookup_from_notes = false;
                            ctx.request_repaint();
                        }
                        frame
                    }).inner;
                    host.notes.body(ui, notes_mount);
                    frame
                });
            if let Some(account) = host.account.as_ref() {
                let rim = egui::Rect::from_min_max(
                    egui::pos2(field.inner.anchor.left(), field.response.rect.top()),
                    egui::pos2(field.inner.anchor.right(), field.inner.anchor.top()),
                );
                host.notes.bookmarks_on_rim(ui, rim, workspace, base, account);
            }
            field.inner
        });
    host.notes.completion_after_input(ctx, workspace, host.account.as_ref(), base, runtime, composing);
    let notes_completion_open = host.notes.completion_open();
    let popup_anchor = egui::pos2(header.inner.anchor.left(), header.response.rect.bottom());
    let mut frame = header.inner;
    frame.composing |= composing;
    let mut writing_search_error = None;
    if ctx.read_response(egui::Id::new("handpick.search")).is_some_and(|response| response.clicked())
        && !frame.composing && matches!(&frame.outcome, RailOutcome::Fire(_)) {
        match host.notes.take_search_button_input(ctx, workspace, host.account.as_ref(), base, composing) {
            Ok(Some(text)) => {
                let scope = ctx.data_mut(|data| {
                    let mut state = data.get_temp::<RailUiState>(state_id()).unwrap_or_default();
                    state.query = text.clone();
                    state.project_shortcut = false;
                    let scope = state.active_scope;
                    data.insert_temp(state_id(), state);
                    scope
                });
                frame.literal = text;
                frame.query = parse_rail_query(&frame.literal, scope);
                frame.input_changed = true;
                frame.outcome = RailOutcome::Fire(Box::new(frame.query.clone()));
                host.lookup_from_notes = true;
                ctx.memory_mut(|memory| memory.request_focus(input_id));
            }
            Ok(None) => {}
            Err(error) => {
                frame.outcome = RailOutcome::None;
                frame.input_changed = true;
                writing_search_error = Some(error);
            }
        }
    }
    if host.notes.space_limited {
        let message = "The attached Notes editor needs more room. Compact Notes or enlarge the window; the editor is retained.";
        if let Some(id) = expand_id {
            ctx.accesskit_node_builder(id, |node| node.set_description(message));
            if let Some(response) = ctx.read_response(id) { response.on_hover_text(message); }
        }
    }
    let input_replaced = frame.input_changed || !host.input_seen;
    host.replace_input(&frame);
    let source_form = host.session.as_ref()
        .filter(|session| session.draft() == frame.literal.as_str())
        .and_then(|session| match session.input_state(&session.fence(), frame.composing) {
            Ok(handpick::InputState::Source { form, .. }) => Some(form),
            _ => None,
        });
    let source_activate = source_form.is_some() && frame.select_current;
    if source_form.is_some() && input_replaced
        && selected_query.as_deref() != Some(frame.literal.as_str()) {
        host.due = None;
    }
    if let Some(error) = writing_search_error {
        host.due = None;
        host.error = Some(error);
        host.open = true;
    }
    if let Ok(parsed) = handpick::parse_query(&frame.literal) {
        host.notes.set_query_purpose(parsed.purpose);
    }
    ctx.accesskit_node_builder(input_id, |node| node.set_expanded(host.open));
    let skip_focus_open = std::mem::take(&mut host.skip_focus_open);
    if frame.focused && !skip_focus_open && !frame.literal.trim().is_empty() { host.open = true; }
    let mut picked = None;
    let mut escape_dismissed = false;
    if host.open && !frame.composing && !native_popup_open && !notes_completion_open && !egui::Popup::is_any_open(ctx) {
        if ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
            host.open = false;
            host.skip_focus_open = true;
            if std::mem::take(&mut host.lookup_from_notes) {
                host.notes.focus_editor();
                ctx.request_repaint();
            } else { ctx.memory_mut(|memory| memory.request_focus(input_id)); }
            escape_dismissed = true;
        }
    }
    if matches!(&frame.outcome, RailOutcome::Clear) {
        host.open = false;
    } else if matches!(&frame.outcome, RailOutcome::Fire(_)) && !frame.composing {
        if host.open && frame.select_current {
            if let Some(key) = host.picker.view().selected {
                if key.provider.as_str() == "native.commands" {
                    host.activate_command(&key);
                }
                picked = host.rows.iter().find(|hit| header_key(hit).ok().as_ref() == Some(&key)
                    && crate::quick_switcher::resolve_open_target(hit).enabled()).cloned();
            }
        }
        if picked.is_none() && host.command_action.is_none() && !source_activate {
            host.restart(ctx, runtime, &frame.literal);
            host.open = true;
            if frame.literal.trim().is_empty() { ctx.memory_mut(|memory| memory.request_focus(input_id)); }
        }
    }
    if !frame.composing && host.due.is_some_and(|due| std::time::Instant::now() >= due) {
        host.request(ctx, runtime, &frame.literal);
    }
    if let Some(due) = host.due { ctx.request_repaint_after(due.saturating_duration_since(std::time::Instant::now())); }
    let show_popup = host.open && !egui::Popup::is_any_open(ctx);
    let popup_frame = egui::Frame::popup(&ctx.style());
    let popup_height = results_height(ctx, popup_anchor.y, popup_frame.total_margin().sum().y);
    if show_popup && popup_height.is_none() {
        let message = "Search results need more room. Compact Notes or enlarge the window; the query and results are retained.";
        ctx.accesskit_node_builder(input_id, |node| node.set_description(message));
        if let Some(response) = ctx.read_response(input_id) { response.on_hover_text(message); }
    }
    let mut results_presented = false;
    if let (true, Some(popup_height)) = (show_popup, popup_height) {
        let popup = egui::Area::new(egui::Id::new("handpick.results"))
            .order(egui::Order::Foreground).fixed_pos(popup_anchor).constrain(false)
            .show(ctx, |ui| popup_frame.show(ui, |ui| {
                let free_width = ctx.content_rect().right() - popup_anchor.x - popup_frame.total_margin().sum().x;
                ui.set_width(frame.anchor.width().clamp(480.0, 720.0).min(free_width).max(0.0));
                // An Area keeps the height of its last frame, here the one line "Searching…".
                ui.set_max_height(popup_height);
                ctx.accesskit_node_builder(ui.id(), |node| {
                    node.set_role(accesskit::Role::ListBox);
                    node.set_author_id("handpick.results");
                    node.set_label("Workspace search results");
                });
                egui::ScrollArea::vertical().min_scrolled_height(0.0).max_height(popup_height)
                    .show(ui, |ui| {
                        if let Some(form) = source_form {
                            ui.label(match form { handpick::SourceForm::Prefix => "Source address prefix", handpick::SourceForm::Url => "Source address" });
                            let source = ui.add_enabled(false, egui::Button::new("Add source"));
                            let unavailable = "Adding sources is unavailable here. Your text is retained.";
                            ctx.accesskit_node_builder(source.id, |node| {
                                node.set_author_id("handpick.source.add");
                                node.set_description(unavailable);
                            });
                            source.on_disabled_hover_text(unavailable);
                            ui.label(unavailable);
                        }
                        if host.task.is_some() || host.due.is_some() { ui.label("Searching…"); }
                        if frame.literal.trim().is_empty() {
                            ui.label("Type what you want to find in the field above.");
                        } else if let Some(error) = &host.error {
                            ui.colored_label(ui.visuals().error_fg_color, error);
                            if host.task.is_none() {
                                let retry = ui.button("Retry");
                                ctx.accesskit_node_builder(retry.id, |node| node.set_author_id("handpick.retry"));
                                if retry.clicked() { host.request(ctx, runtime, &frame.literal); }
                            }
                        }
                        let view = host.picker.view();
                        if host.exhausted && host.rows.is_empty() && host.commands.is_empty() { ui.label("No matches"); }
                        for group in view.groups {
                            let label = category_label(group.category);
                            let name = if group.category == handpick::ResultCategory::Actions && host.commands.is_empty() {
                                "Manual and more"
                            } else { label };
                            let heading = ui.button(group.total.map_or_else(
                                || format!("{name} ({} or more)", group.loaded), |total| format!("{name} ({total})")));
                            ctx.accesskit_node_builder(heading.id, |node| {
                                node.set_author_id(format!("handpick.group.{label}"));
                                node.set_expanded(!group.collapsed);
                            });
                            if heading.clicked() { host.picker.toggle(group.category); }
                            for row in group.items {
                                let selected = view.selected.as_ref() == Some(&row.item.key);
                                if let Some(command) = host.commands.iter().copied().find(|command|
                                    row.item.key.provider.as_str() == "native.commands" && command.id == row.item.key.result.as_str()) {
                                    let response = ui.push_id(command.stable_id, |ui| ui.add_enabled(
                                        host.command_enabled(command) && !frame.composing,
                                        egui::Button::new(command.label).selected(selected))).inner;
                                    ctx.accesskit_node_builder(response.id, |node| {
                                        node.set_role(accesskit::Role::ListBoxOption);
                                        node.set_author_id(format!("handpick.command.{}", command.stable_id));
                                        node.set_selected(selected);
                                    });
                                    if response.clicked() { host.activate_command(&row.item.key); }
                                    ui.small(command.description);
                                    continue;
                                }
                                if let Some(hit) = host.rows.iter().find(|hit| header_key(hit).ok().as_ref() == Some(&row.item.key)) {
                                    let supported = crate::quick_switcher::resolve_open_target(hit).enabled();
                                    let response = ui.push_id(
                                        (row.item.key.provider.as_str(), row.item.key.result.as_str()),
                                        |ui| ui.add_enabled(supported && !frame.composing,
                                            egui::Button::new(&row.item.label).selected(selected)),
                                    ).inner;
                                    ctx.accesskit_node_builder(response.id, |node| {
                                        node.set_role(accesskit::Role::ListBoxOption);
                                        node.set_author_id(format!("handpick.result.{}:{}", row.item.key.provider.as_str(), row.item.key.result.as_str()));
                                        node.set_selected(selected);
                                    });
                                    // A click selects the result. Open, Enter or a double click opens it. The double
                                    // click counts only on the selected row: egui times clicks, not their target.
                                    if response.clicked() {
                                        if (selected && response.double_clicked())
                                            || response.has_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter)) {
                                            picked = Some(hit.clone());
                                        } else {
                                            // The row is on screen, so the picker knows it.
                                            let _ = host.picker.select(row.item.key.clone());
                                            ctx.memory_mut(|memory| memory.request_focus(input_id));
                                            ctx.request_repaint();
                                        }
                                    }
                                    if selected && selection_moved { response.scroll_to_me(None); }
                                    crate::context_menu::offer_to_model(&response);
                                    response.context_menu(|ui| {
                                        if ui.add_enabled(supported && !frame.composing, egui::Button::new("Open")).clicked() {
                                            picked = Some(hit.clone());
                                            ui.close();
                                        }
                                        if let Some(location) = &row.location { ui.small(location); }
                                        if !hit.excerpt.is_empty() { ui.label(&hit.excerpt); }
                                    });
                                    // Open shares the line under the result, so selecting a row moves no other row.
                                    ui.horizontal(|ui| {
                                        if selected {
                                            let open = ui.add_enabled(supported && !frame.composing,
                                                egui::Button::new("Open").small());
                                            ctx.accesskit_node_builder(open.id, |node| node.set_author_id("handpick.open"));
                                            if open.clicked() { picked = Some(hit.clone()); }
                                        }
                                        ui.add(egui::Label::new(egui::RichText::new(result_line(hit)).small()).truncate());
                                    });
                                }
                            }
                            if group.has_more {
                                let more = ui.button(format!("Show more {label}"));
                                ctx.accesskit_node_builder(more.id, |node| node.set_author_id(format!("handpick.more.{label}")));
                                if more.clicked() { host.picker.show_more(group.category); }
                            }
                        }
                        if !host.rows.is_empty() && !host.exhausted && host.task.is_none() {
                            let next = ui.button("Load more results");
                            ctx.accesskit_node_builder(next.id, |node| node.set_author_id("handpick.next-page"));
                            if next.clicked() { host.request(ctx, runtime, &frame.literal); }
                            next.on_hover_text("If the project changed in the meantime, search again.");
                        }
                    });
                results_presented = ui.is_rect_visible(ui.min_rect());
            })).response;
        // Search and Loom keep the list open: they fill it again.
        let on_action = [egui::Id::new("handpick.search"), unsafe { egui::Id::from_high_entropy_bits(RAIL_LOOM_NODE_ID) }]
            .into_iter().any(|id| ctx.read_response(id).is_some_and(|response| response.contains_pointer()));
        if ctx.input(|input| input.pointer.any_pressed()) && !popup.contains_pointer() && !on_action
            && !frame.anchor.contains(ctx.input(|input| input.pointer.interact_pos().unwrap_or(egui::Pos2::ZERO)))
            && !notes_close_rect.is_some_and(|rect|
                rect.contains(ctx.input(|input| input.pointer.interact_pos().unwrap_or(egui::Pos2::ZERO)))) {
            host.open = false;
            host.lookup_from_notes = false;
        }
    }
    if !host.account.as_ref().is_some_and(|account| account.is_active()) {
        if picked.is_some() && host.observations {
            record_gui_observation(GuiOp::HandpickNavigation, GuiPhase::Rejected);
        }
        picked = None;
    }
    if picked.is_some() || host.command_action.is_some() { host.open = false; }
    if escape_dismissed && !host.open && host.observations && results_were_presented {
        record_gui_observation(GuiOp::HandpickNavigation, GuiPhase::Dismissed);
    }
    if host.open && results_presented {
        host.results_presentation = Some((ctx.clone(), ctx.viewport_id(), ctx.cumulative_frame_nr()));
    }
    ctx.accesskit_node_builder(input_id, |node| node.set_expanded(host.open));
    if source_activate && matches!(&frame.outcome, RailOutcome::Fire(_)) {
        frame.outcome = RailOutcome::None;
    }
    host.fence_legacy_intent(&mut frame);
    (frame, picked)
}

fn results_height(ctx: &egui::Context, anchor_y: f32, margin: f32) -> Option<f32> {
    let remaining = ctx.content_rect().bottom() - anchor_y - margin;
    (remaining >= ctx.style().spacing.interact_size.y).then_some(remaining)
}

/// What stands under the title of a result: its kind and a short piece of its text.
fn result_line(hit: &Hit) -> String {
    let kind = match hit.source_kind.as_str() {
        "loom_block" => "Note",
        "tag_hub" => "Tag",
        "user_manual_page" => "Manual page",
        kind => crate::quick_switcher::source_label(kind),
    };
    let text = hit.excerpt.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.is_empty() { kind.to_owned() } else { format!("{kind} · {text}") }
}

fn header_key(hit: &Hit) -> Result<handpick::ResultKey, String> {
    Ok(handpick::ResultKey {
        provider: handpick::ProviderId::new(hit.source_kind.clone()).map_err(str::to_owned)?,
        result: handpick::ResultId::new(hit.ref_id.clone()).map_err(str::to_owned)?,
    })
}
fn header_item(hit: &Hit) -> Result<handpick::SearchItem, String> {
    Ok(handpick::SearchItem { key: header_key(hit)?, label: hit.title.clone(),
        detail: (!hit.excerpt.is_empty()).then(|| hit.excerpt.clone()),
        actions: if crate::quick_switcher::resolve_open_target(hit).enabled() {
            vec![handpick::Action { id: handpick::ActionId::new("open").map_err(str::to_owned)?,
                kind: handpick::ActionKind::Open }]
        } else { Vec::new() } })
}
fn header_location(hit: &Hit) -> Option<String> {
    ["rich_document_id", "document_id", "page_slug", "work_packet_id", "entity_key"].into_iter()
        .find_map(|key| hit.metadata.get(key).and_then(serde_json::Value::as_str)
            .map(str::trim).filter(|value| !value.is_empty())
            .map(|value| value.chars().take(256).collect()))
}
fn has_legacy_filters(literal: &str) -> bool {
    split_query_tokens(literal).iter().any(|token| split_operator(token).is_some_and(|(name, _)|
        matches!(name.to_ascii_lowercase().as_str(), "tag" | "mention" | "path" | "folder" | "kind")))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HeaderSourceKind { File, TagHub, LoomBlock, UserManualPage }
impl HeaderSourceKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::File => "file", Self::TagHub => "tag_hub",
            Self::LoomBlock => "loom_block", Self::UserManualPage => "user_manual_page",
        }
    }
}

struct HeaderGraphQuery {
    intent: RailQuery,
    source_kind: Option<HeaderSourceKind>,
}
impl HeaderGraphQuery {
    fn params(&self, offset: usize) -> Vec<(&'static str, String)> {
        let mut params = vec![("q", self.intent.free_text.clone()), ("limit", "50".into()), ("offset", offset.to_string())];
        if let Some(source_kind) = self.source_kind { params.push(("source_kinds", source_kind.as_str().into())); }
        if let Some(content_type) = self.intent.resolved_content_type() { params.push(("content_type", content_type)); }
        if !self.intent.tag_ids.is_empty() { params.push(("tag_ids", self.intent.tag_ids.join(","))); }
        if let Some(path) = &self.intent.path { params.push(("path", path.clone())); }
        params
    }
}

fn graph_source_kind(result_type: Option<&str>) -> Option<HeaderSourceKind> {
    match result_type {
        Some("file") => Some(HeaderSourceKind::File),
        Some("tag") => Some(HeaderSourceKind::TagHub),
        Some("block") => Some(HeaderSourceKind::LoomBlock),
        Some("manual") => Some(HeaderSourceKind::UserManualPage),
        _ => None,
    }
}
fn header_category(hit: &Hit) -> handpick::ResultCategory {
    match hit.source_kind.as_str() {
        "file" => handpick::ResultCategory::Files,
        "tag_hub" => handpick::ResultCategory::Tags,
        "document" | "loom_block" => handpick::ResultCategory::Notes,
        _ => handpick::ResultCategory::Actions,
    }
}
fn category_label(category: handpick::ResultCategory) -> &'static str {
    match category {
        handpick::ResultCategory::Notes => "Notes", handpick::ResultCategory::Files => "Files",
        handpick::ResultCategory::Folders => "Folders", handpick::ResultCategory::Tags => "Tags",
        handpick::ResultCategory::Actions => "Actions", handpick::ResultCategory::Tasks => "Tasks",
        handpick::ResultCategory::Feeds => "Feeds",
    }
}

async fn fetch_header_page(base: &str, workspace: &str,
    account: Arc<crate::local_account::AuthenticatedContext>, query: &HeaderGraphQuery, offset: usize)
    -> Result<Vec<Hit>, HeaderFetchError> {
    let mut url = reqwest::Url::parse(base).map_err(|_| "Invalid backend address".to_owned())?;
    {
        let mut segments = url.path_segments_mut().map_err(|_| "Invalid backend address".to_owned())?;
        segments.pop_if_empty().push("workspaces").push(workspace).push("loom").push("graph-search");
    }
    let params = query.params(offset);
    let client = handshake_backend_connection::shared_client();
    let response = handshake_backend_connection::AuthenticatedRequest::new(client.clone(), Some(account.clone()),
        client.get(url).query(&params).timeout(std::time::Duration::from_secs(5)))
        .send().await.map_err(|_| "Search connection failed; query retained".to_owned())?;
    if matches!(response.status().as_u16(), 401 | 403) { return Err(HeaderFetchError::Denied); }
    if !response.status().is_success() {
        return Err(format!("Search failed (HTTP {}); query retained", response.status().as_u16()).into());
    }
    let rows: Vec<Hit> = response.json().await.map_err(|_| "Invalid search response; query retained".to_owned())?;
    if !account.is_active() { return Err(HeaderFetchError::Retired); }
    if rows.len() > 50 { return Err("Search page exceeds the requested limit".into()); }
    Ok(rows)
}
