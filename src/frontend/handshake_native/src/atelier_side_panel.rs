//! CKC / Atelier side panel (WP-KERNEL-012 MT-033, cluster E5 — CKC embeds / drag-in).
//!
//! ## What this is
//!
//! [`AtelierSidePanel`] is the native egui side panel that lists CKC/Atelier intake batches (expandable
//! into draggable media rows), characters (each with its moodboard documents) and the command corpus,
//! fetched LIVE from the EXISTING WP-KERNEL-005 atelier backend via
//! [`crate::backend_client::AtelierClient`] (NO mocks — the rows come from real
//! `GET /atelier/intake/batches` + `.../items`, `/atelier/characters` + `.../documents` and
//! `/atelier/command-corpus`). It is the native peer of the React `app/src/components/AtelierPanel.tsx`.
//!
//! Each media, character and moodboard row is an egui `dnd_drag_source` whose payload is a
//! [`crate::interop::DragPayload::AtelierRef`]: dragging a row and releasing it over the rich-text editor
//! inserts a CKC `hsLink` embed atom, or over the canvas places a `loom://` block reference. The panel
//! itself performs NO embed/placement — it only EMITS the drag payload; the drop targets (rich editor,
//! canvas) consume it.
//!
//! ## Backend reuse only (verified, typed-blocker on a gap)
//!
//! The reads were VERIFIED READ-ONLY against `src/backend/handshake_core/src/api/atelier*.rs`
//! (WP-KERNEL-005). The atelier backend EXISTS, so this is real wiring, not a typed blocker. If the
//! backend is DOWN/unreachable the panel shows a typed error (never a blank panel, never faked items —
//! RISK-5 / MC-5: a spinner only while a fetch is genuinely in flight, then either rows or an error).
//!
//! ## AccessKit (HBR-SWARM)
//!
//! - the panel container: author_id [`PANEL_AUTHOR_ID`] (`atelier-side-panel`), Role::List.
//! - each media, character and moodboard row: author_id `atelier-item-{hex_ref}` (Role::ListItem), with
//!   `atelier-item-insert-{hex_ref}` / `atelier-item-canvas-{hex_ref}` buttons, and a description carrying
//!   `draggable` + the resolved ref so an out-of-process agent can read the draggable reference by stable
//!   id. AccessKit 0.21.1 has no `StartDrag` action, so the row advertises `Click` as an executable
//!   model fallback that inserts the same item through the active editor route.
//!   The refresh button: author_id [`REFRESH_AUTHOR_ID`], Role::Button.

use std::sync::{Arc, Mutex};

use egui::accesskit;

use crate::backend_client::{
    AtelierCharacterRow, AtelierCkcCharacterDocumentRow, AtelierClient, AtelierCorpusRow,
    AtelierItemRow, AtelierItemsCell, AtelierLaneCounts, AtelierMoodboardsCell,
    AtelierSidePanelCell,
};
use crate::interop::{AtelierItemKind, AtelierRef, DragPayload};
use crate::theme::HsPalette;

/// Stable AccessKit author_id for the panel container (Role::List).
pub const PANEL_AUTHOR_ID: &str = "atelier-side-panel";
/// Stable AccessKit author_id for the panel's refresh button (Role::Button).
pub const REFRESH_AUTHOR_ID: &str = "atelier-side-panel.refresh";
/// Author_id prefix for one draggable item row. The full id is `atelier-item-{hex_item_id}`.
pub const ITEM_AUTHOR_ID_PREFIX: &str = "atelier-item-";
pub const ITEM_INSERT_AUTHOR_ID_PREFIX: &str = "atelier-item-insert-";
pub const ITEM_CANVAS_AUTHOR_ID_PREFIX: &str = "atelier-item-canvas-";
pub const BATCH_AUTHOR_ID_PREFIX: &str = "atelier-batch-";
pub const CORPUS_AUTHOR_ID_PREFIX: &str = "atelier-corpus-";
pub const ITEMS_RETRY_AUTHOR_ID_PREFIX: &str = "atelier-items-retry-";
/// Author_id prefix for the button that opens or closes one character's moodboards.
pub const CHARACTER_MOODBOARDS_AUTHOR_ID_PREFIX: &str = "atelier-character-moodboards-";

/// The stable AccessKit author_id for one draggable item row. Hex-encoding the raw UTF-8 bytes keeps the
/// suffix in `[0-9a-f]` while remaining injective (`a/b` and `a:b` can never collapse to one node id).
pub fn item_author_id(item_id: &str) -> String {
    format!("{ITEM_AUTHOR_ID_PREFIX}{}", stable_hex(item_id))
}

pub fn item_insert_author_id(item_id: &str) -> String {
    format!("{ITEM_INSERT_AUTHOR_ID_PREFIX}{}", stable_hex(item_id))
}

pub fn item_canvas_author_id(item_id: &str) -> String {
    format!("{ITEM_CANVAS_AUTHOR_ID_PREFIX}{}", stable_hex(item_id))
}

pub fn character_moodboards_author_id(character_internal_id: &str) -> String {
    format!(
        "{CHARACTER_MOODBOARDS_AUTHOR_ID_PREFIX}{}",
        stable_hex(character_internal_id)
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AtelierPanelAction {
    InsertIntoActiveEditor(AtelierRef),
    PlaceOnActiveCanvas(AtelierRef),
}

pub fn batch_author_id(batch_id: &str) -> String {
    format!("{BATCH_AUTHOR_ID_PREFIX}{}", stable_hex(batch_id))
}

pub fn corpus_author_id(entry_id: &str) -> String {
    format!("{CORPUS_AUTHOR_ID_PREFIX}{}", stable_hex(entry_id))
}

fn stable_hex(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len() * 2);
    for byte in value.as_bytes() {
        use std::fmt::Write as _;
        let _ = write!(encoded, "{byte:02x}");
    }
    encoded
}

/// Whether a section is expanded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LoadState {
    /// No load has been requested yet (initial state — the panel triggers a load on first render).
    Idle,
    /// A side-panel load is in flight (spinner shown ONLY in this state — RISK-5 / MC-5).
    Loading,
    /// The load resolved (rows present, possibly empty).
    Loaded,
    /// The load failed; the panel shows the error text.
    Failed,
}

/// The CKC / Atelier side panel state. Held by the host pane; mutated in place by [`Self::show`]. The
/// backend reads run off the UI thread through [`AtelierClient`]; this state holds only the resolved
/// projection + ephemeral UI state (which batch is expanded, the in-flight cells).
pub struct AtelierSidePanel {
    /// The atelier read client (off-thread fetches). `None` in a headless test that injects rows
    /// directly via [`Self::with_rows`] (so a kittest never needs a live backend / runtime).
    client: Option<AtelierClient>,
    /// The batch rows (top-level "Media / Characters / Moodboards" section source).
    batches: Vec<crate::backend_client::AtelierBatchRow>,
    characters: Vec<AtelierCharacterRow>,
    /// Why the character list is missing; shown in its section.
    characters_error: Option<String>,
    /// The character whose moodboards are open, and the load result once it arrives.
    moodboards: Option<(
        String,
        Option<Result<Vec<AtelierCkcCharacterDocumentRow>, String>>,
    )>,
    moodboards_cell: AtelierMoodboardsCell,
    /// The command-corpus rows (the "Command Corpus" section).
    corpus: Vec<AtelierCorpusRow>,
    /// The currently-expanded batch id + its loaded item rows (one batch expanded at a time, keeping the
    /// panel compact). `None` => no batch expanded.
    expanded: Option<(String, Vec<AtelierItemRow>)>,
    expanded_counts: Option<(String, AtelierLaneCounts)>,
    /// The side-panel load state (drives the spinner/error/rows — no perpetual spinner).
    state: LoadState,
    /// The per-batch items-load state for the currently-expanding batch (a spinner while in flight).
    items_loading: Option<String>,
    /// Error text from a failed load (shown instead of rows; never a blank panel — RISK-5 / MC-5).
    error: Option<String>,
    /// Error for the expanded batch's item request. Kept separate from the top-level load so an item
    /// failure renders an explicit Retry surface instead of masquerading as a valid empty batch.
    items_error: Option<(String, String)>,
    /// In-flight side-panel load delivery cell (drained at the top of `show`).
    panel_cell: AtelierSidePanelCell,
    /// In-flight per-batch items delivery cell (drained at the top of `show`).
    items_cell: AtelierItemsCell,
    /// Monotonic identity of the newest top-level load. Older completions are discarded.
    load_generation: u64,
    /// Monotonic identity of the newest per-batch items load. Older completions are discarded.
    items_generation: u64,
    pending_actions: std::collections::VecDeque<AtelierPanelAction>,
    /// MT-033: an intake item a canvas card asked to open, and the next batch to look in.
    reveal: Option<(String, usize)>,
    /// The found item, marked in the open batch, and whether it still has to be scrolled to.
    revealed: Option<(String, bool)>,
    /// Why the asked item is not shown.
    reveal_error: Option<String>,
}

impl AtelierSidePanel {
    /// A fresh panel bound to the production atelier client (the shell's wiring point). The first
    /// [`Self::show`] triggers the initial load.
    pub fn production(runtime: tokio::runtime::Handle) -> Self {
        Self::with_client(Some(AtelierClient::production(runtime)))
    }

    /// A panel with an explicit (or no) client. `None` is the headless test path — the panel renders no
    /// rows until [`Self::with_rows`] injects them, and never touches the network.
    pub fn with_client(client: Option<AtelierClient>) -> Self {
        Self {
            client,
            batches: Vec::new(),
            characters: Vec::new(),
            characters_error: None,
            moodboards: None,
            moodboards_cell: Arc::new(Mutex::new(std::collections::VecDeque::new())),
            corpus: Vec::new(),
            expanded: None,
            expanded_counts: None,
            state: LoadState::Idle,
            items_loading: None,
            error: None,
            items_error: None,
            panel_cell: Arc::new(Mutex::new(std::collections::VecDeque::new())),
            items_cell: Arc::new(Mutex::new(std::collections::VecDeque::new())),
            load_generation: 0,
            items_generation: 0,
            pending_actions: std::collections::VecDeque::new(),
            reveal: None,
            revealed: None,
            reveal_error: None,
        }
    }

    /// TEST SEAM: a panel pre-seeded with batches + corpus + an expanded batch's items, in the `Loaded`
    /// state (no client, no network). Used by the kittest drag + AccessKit proofs so a headless render
    /// shows real rows without a backend.
    pub fn with_rows(
        batches: Vec<crate::backend_client::AtelierBatchRow>,
        corpus: Vec<AtelierCorpusRow>,
        expanded: Option<(String, Vec<AtelierItemRow>)>,
    ) -> Self {
        let mut p = Self::with_client(None);
        p.batches = batches;
        p.corpus = corpus;
        p.expanded = expanded;
        p.state = LoadState::Loaded;
        p
    }

    /// TEST SEAM: seed rows into an ALREADY-constructed panel (e.g. the one the live `HandshakeApp`
    /// mounts), moving it to the `Loaded` state so a live-shell render shows real draggable item nodes
    /// without a backend. Mirrors [`Self::with_rows`] but mutates in place rather than constructing.
    pub fn seed_rows(
        &mut self,
        batches: Vec<crate::backend_client::AtelierBatchRow>,
        corpus: Vec<AtelierCorpusRow>,
        expanded: Option<(String, Vec<AtelierItemRow>)>,
    ) {
        self.invalidate_items();
        self.batches = batches;
        self.corpus = corpus;
        self.expanded = expanded;
        self.state = LoadState::Loaded;
        self.error = None;
        self.items_error = None;
    }

    /// TEST SEAM: seed the character rows of a panel built [`Self::with_rows`].
    pub fn with_characters(mut self, characters: Vec<AtelierCharacterRow>) -> Self {
        self.characters = characters;
        self
    }

    /// Rebind a headless or stale shell panel to a live backend client. In-flight generations and
    /// projections are invalidated so the next mounted frame loads exclusively from the new endpoint.
    pub fn bind_client(&mut self, client: AtelierClient) {
        self.rebind_client(Some(client));
    }

    pub fn rebind_client(&mut self, client: Option<AtelierClient>) {
        self.client = client;
        self.batches.clear();
        self.characters.clear();
        self.characters_error = None;
        self.moodboards = None;
        self.moodboards_cell = Arc::new(Mutex::new(std::collections::VecDeque::new()));
        self.corpus.clear();
        self.expanded = None;
        self.expanded_counts = None;
        self.state = LoadState::Idle;
        self.items_loading = None;
        self.error = None;
        self.items_error = None;
        self.load_generation = self.load_generation.wrapping_add(1);
        self.items_generation = self.items_generation.wrapping_add(1);
        self.panel_cell = Arc::new(Mutex::new(std::collections::VecDeque::new()));
        self.items_cell = Arc::new(Mutex::new(std::collections::VecDeque::new()));
        self.pending_actions.clear();
        self.reveal = None;
        self.revealed = None;
        self.reveal_error = None;
    }

    /// Trigger a side-panel load (batches + corpus) if a client is present. Sets [`LoadState::Loading`]
    /// so the spinner shows ONLY while the fetch is genuinely in flight.
    pub fn request_load(&mut self) {
        if let Some(client) = self.client.clone() {
            self.invalidate_items();
            self.expanded = None;
            self.moodboards = None;
            self.load_generation = self.load_generation.wrapping_add(1);
            self.state = LoadState::Loading;
            self.error = None;
            client.fetch_side_panel(self.load_generation, Arc::clone(&self.panel_cell));
        }
    }

    /// Reload the batches and show this one opened.
    pub fn open_batch(&mut self, batch_id: &str) {
        self.request_load();
        self.expand_batch(batch_id);
    }

    fn invalidate_items(&mut self) {
        self.items_generation = self.items_generation.wrapping_add(1);
        self.expanded_counts = None;
        if let Some((_, items)) = &mut self.expanded {
            items.clear();
        }
        self.items_loading = None;
        self.items_error = None;
    }

    /// Expand a batch: collapse any other, then trigger its items load (or no-op in the headless path).
    fn expand_batch(&mut self, batch_id: &str) {
        let collapse = self.expanded.as_ref().map(|(id, _)| id.as_str()) == Some(batch_id);
        self.invalidate_items();
        if collapse {
            self.expanded = None;
            return;
        }
        self.expanded = Some((batch_id.to_owned(), Vec::new()));
        if let Some(client) = &self.client {
            self.items_loading = Some(batch_id.to_owned());
            client.fetch_items(
                self.items_generation,
                batch_id,
                Arc::clone(&self.items_cell),
            );
        }
    }

    /// MT-033: shows `item_id` in its intake batch, looking through the batches until it is found.
    pub fn reveal_item(&mut self, item_id: &str) {
        self.reveal = Some((item_id.to_owned(), 0));
        self.revealed = None;
        self.reveal_error = None;
    }

    /// One step of [`Self::reveal_item`], once the batches and the open batch's items are here.
    fn advance_reveal(&mut self, ctx: &egui::Context) {
        if self.state != LoadState::Loaded || self.items_loading.is_some() {
            return;
        }
        let Some((item_id, next)) = self.reveal.take() else {
            return;
        };
        let open = self.expanded.as_ref().map(|(batch_id, _)| batch_id.clone());
        let is_open_here = self
            .expanded
            .as_ref()
            .is_some_and(|(_, items)| items.iter().any(|item| item.item_id == item_id));
        if is_open_here {
            self.revealed = Some((item_id, true));
            return;
        }
        let unopened = self
            .batches
            .iter()
            .enumerate()
            .skip(next)
            .find(|(_, batch)| Some(&batch.batch_id) != open.as_ref())
            .map(|(index, batch)| (index, batch.batch_id.clone()));
        match unopened {
            Some((index, batch_id)) => {
                self.reveal = Some((item_id, index + 1));
                self.expand_batch(&batch_id);
                ctx.request_repaint();
            }
            None => {
                self.reveal_error = Some(
                    "The item of that canvas card is in no intake batch that could be loaded; \
                     refresh the panel and open it again."
                        .to_owned(),
                );
            }
        }
    }

    /// Drain the off-thread delivery cells into the panel state (called at the top of `show`).
    fn drain_cells(&mut self) {
        if let Ok(mut slot) = self.panel_cell.lock() {
            while let Some((generation, result)) = slot.pop_front() {
                if generation == self.load_generation {
                    match result {
                        Ok(data) => {
                            self.batches = data.batches;
                            (self.characters, self.characters_error) = match data.characters {
                                Ok(rows) => (rows, None),
                                Err(message) => (Vec::new(), Some(message)),
                            };
                            self.characters.retain(|row| !row.character_ref.is_empty());
                            self.corpus = data.corpus;
                            self.state = LoadState::Loaded;
                            self.error = None;
                        }
                        Err(msg) => {
                            self.state = LoadState::Failed;
                            self.error = Some(msg);
                            self.expanded = None;
                            self.expanded_counts = None;
                            self.items_generation = self.items_generation.wrapping_add(1);
                            self.items_loading = None;
                            self.items_error = None;
                        }
                    }
                }
            }
        }
        if let Ok(mut slot) = self.moodboards_cell.lock() {
            while let Some((character_id, result)) = slot.pop_front() {
                if let Some((open_id, loaded)) = &mut self.moodboards {
                    if *open_id == character_id {
                        *loaded = Some(result);
                    }
                }
            }
        }
        if let Ok(mut slot) = self.items_cell.lock() {
            while let Some((generation, batch_id, result)) = slot.pop_front() {
                if generation == self.items_generation {
                    // Only apply if this is still the expanded batch (a stale response for a
                    // since-collapsed batch is discarded — no dangling item rows).
                    if self.expanded.as_ref().map(|(id, _)| id.as_str()) == Some(batch_id.as_str())
                    {
                        match result {
                            Ok(projection) => {
                                self.expanded = Some((batch_id.clone(), projection.items));
                                self.expanded_counts = Some((batch_id.clone(), projection.lane_counts));
                                self.items_error = None;
                            }
                            Err(msg) => {
                                self.expanded_counts = None;
                                self.expanded = Some((batch_id.clone(), Vec::new()));
                                self.items_error = Some((batch_id.clone(), msg));
                            }
                        }
                    }
                    if self.items_loading.as_deref() == Some(batch_id.as_str()) {
                        self.items_loading = None;
                    }
                }
            }
        }
    }

    /// True when a load is in flight (the spinner shows only here — RISK-5 / MC-5).
    pub fn is_loading(&self) -> bool {
        self.state == LoadState::Loading
    }

    /// The currently-expanded batch id + its item rows (test/peek accessor).
    pub fn expanded(&self) -> Option<&(String, Vec<AtelierItemRow>)> {
        self.expanded.as_ref()
    }

    pub fn expanded_batch_summary(&self) -> Option<AtelierLaneCounts> {
        let (batch_id, _) = self.expanded.as_ref()?;
        let (counts_batch, counts) = self.expanded_counts.as_ref()?;
        (counts_batch == batch_id && self.items_loading.is_none() && self.items_error.is_none())
            .then(|| counts.clone())
    }

    /// Drain stable executable actions emitted by item-row buttons. Drag remains available for humans;
    /// these actions are the deterministic model/operator path when AccessKit cannot express StartDrag.
    pub fn take_action(&mut self) -> Option<AtelierPanelAction> {
        self.pending_actions.pop_front()
    }

    /// Queue an action from another Atelier surface (the CastKit selected-media buttons) so the shell
    /// handles it on the same route as a row button.
    pub fn push_action(&mut self, action: AtelierPanelAction) {
        self.pending_actions.push_back(action);
    }

    /// Render the panel into `ui`. The panel:
    /// - triggers the initial load on the first render (Idle -> Loading) when a client is present,
    /// - shows a spinner ONLY while loading, an error chip on failure, else the two sections,
    /// - makes each item row a `dnd_drag_source` whose payload is a `DragPayload::AtelierRef`,
    /// - emits the AccessKit List container + per-row ListItem nodes (HBR-SWARM).
    pub fn show(&mut self, ui: &mut egui::Ui, palette: &HsPalette) {
        self.drain_cells();

        // First-render load trigger (Idle -> Loading) when a client is present (the headless path stays
        // Loaded with injected rows and never enters Loading).
        if self.state == LoadState::Idle && self.client.is_some() {
            self.request_load();
        }

        // ── Header strip: title + refresh ───────────────────────────────────────────────────────────
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new("Atelier / CastKit")
                    .strong()
                    .color(palette.text),
            );
            let refresh = ui.button("⟳");
            emit_button_node(ui, refresh.id, REFRESH_AUTHOR_ID, "Refresh atelier");
            if refresh.clicked() {
                self.request_load();
            }
        });
        ui.separator();

        // ── Panel container: a Role::List node so a swarm agent reads the whole panel by stable id ────
        let panel_id = egui::Id::new(PANEL_AUTHOR_ID);
        let panel_resp = ui
            .scope_builder(egui::UiBuilder::new().id_salt(panel_id), |ui| {
                self.show_body(ui, palette);
            })
            .response;
        emit_list_container_node(
            ui,
            panel_resp.id,
            PANEL_AUTHOR_ID,
            "Atelier / CastKit items",
        );
    }

    /// The panel body (inside the List container scope): spinner / error / the two sections.
    fn show_body(&mut self, ui: &mut egui::Ui, palette: &HsPalette) {
        self.advance_reveal(ui.ctx());
        if let Some(message) = &self.reveal_error {
            ui.colored_label(palette.error_text, message);
        }
        match self.state {
            LoadState::Loading => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(egui::RichText::new("Loading atelier…").color(palette.text_subtle));
                });
                // A genuine in-flight fetch animates; the spinner stops as soon as the cell delivers.
                ui.ctx().request_repaint();
                return;
            }
            LoadState::Failed => {
                let msg = self.error.as_deref().unwrap_or("atelier load failed");
                ui.colored_label(palette.error_text, format!("Atelier unavailable: {msg}"));
                ui.label(
                    egui::RichText::new("Is the Handshake backend running? Click ⟳ to retry.")
                        .color(palette.text_subtle),
                );
                return;
            }
            LoadState::Idle | LoadState::Loaded => {}
        }

        egui::ScrollArea::vertical().show(ui, |ui| {
            // ── Section 1: Media / Characters / Moodboards (intake batches -> draggable item rows) ────
            ui.label(
                egui::RichText::new("Media / Characters / Moodboards")
                    .strong()
                    .color(palette.text),
            );
            ui.label(
                egui::RichText::new("Media available through intake batches.")
                    .color(palette.text_subtle),
            );
            if self.batches.is_empty() {
                ui.label(egui::RichText::new("No intake batches yet.").color(palette.text_subtle));
            }
            // Clone the batch list so we can mutate `self.expanded` while iterating (small list — the
            // backend caps at 200; a clone of {id,label,status} strings is cheap and avoids a borrow
            // conflict with the per-row expand/drag handlers).
            let batches = self.batches.clone();
            for batch in &batches {
                let expanded_here = self.expanded.as_ref().map(|(id, _)| id.as_str())
                    == Some(batch.batch_id.as_str());
                let marker = if expanded_here { "▼" } else { "▶" };
                let label = format!("{marker} {}  ({})", batch.source_label, batch.status);
                let batch_button = ui.add(egui::Button::new(&label).frame(false));
                emit_button_node(
                    ui,
                    batch_button.id,
                    &batch_author_id(&batch.batch_id),
                    &label,
                );
                if batch_button.clicked() || accesskit_click_requested(ui, batch_button.id) {
                    self.expand_batch(&batch.batch_id);
                }
                if expanded_here {
                    self.show_expanded_items(ui, palette);
                }
            }

            ui.separator();
            self.show_characters(ui, palette);
            ui.separator();

            // ── Section 2: Command Corpus ─────────────────────────────────────────────────────────────
            ui.label(
                egui::RichText::new("Command Corpus")
                    .strong()
                    .color(palette.text),
            );
            if self.corpus.is_empty() {
                ui.label(
                    egui::RichText::new("No command-corpus entries.").color(palette.text_subtle),
                );
            }
            for entry in &self.corpus {
                let response = ui.label(
                    egui::RichText::new(format!(
                        "• {}  [{} · {}]",
                        entry.action_id, entry.execution_class, entry.owner
                    ))
                    .color(palette.text_subtle),
                );
                emit_list_item_plain_node(
                    ui,
                    response.id,
                    &corpus_author_id(&entry.entry_id),
                    &entry.action_id,
                    "Atelier command-corpus entry",
                );
            }
        });
    }

    /// Render the expanded batch's item rows as draggable `dnd_drag_source`s.
    fn show_expanded_items(&mut self, ui: &mut egui::Ui, palette: &HsPalette) {
        if self.items_loading.is_some() {
            ui.horizontal(|ui| {
                ui.add_space(16.0);
                ui.spinner();
                ui.label(egui::RichText::new("Loading items…").color(palette.text_subtle));
            });
            ui.ctx().request_repaint();
            return;
        }
        let expanded_batch_id = self.expanded.as_ref().map(|(id, _)| id.clone());
        if let (Some(batch_id), Some((failed_batch, message))) =
            (expanded_batch_id.as_ref(), self.items_error.as_ref())
        {
            if batch_id == failed_batch {
                let message = message.clone();
                ui.horizontal(|ui| {
                    ui.add_space(16.0);
                    ui.vertical(|ui| {
                        ui.colored_label(
                            palette.error_text,
                            format!("Items unavailable: {message}"),
                        );
                        let retry = ui.button("Retry items");
                        emit_button_node(
                            ui,
                            retry.id,
                            &format!("{ITEMS_RETRY_AUTHOR_ID_PREFIX}{}", stable_hex(batch_id)),
                            "Retry items",
                        );
                        if retry.clicked() {
                            self.retry_items(batch_id);
                        }
                    });
                });
                return;
            }
        }
        let items = match &self.expanded {
            Some((_, items)) => items.clone(),
            None => return,
        };
        if items.is_empty() {
            ui.horizontal(|ui| {
                ui.add_space(16.0);
                ui.label(
                    egui::RichText::new("(no items in this batch)").color(palette.text_subtle),
                );
            });
            return;
        }
        for item in &items {
            let scroll = match &mut self.revealed {
                Some((id, scroll)) if *id == item.item_id => Some(std::mem::take(scroll)),
                _ => None,
            };
            let row = ui.indent(("atelier-item", item.item_id.as_str()), |ui| {
                let mut detail = format!(
                    "{} · source metadata only (no preview loaded)",
                    item.source_path
                );
                if scroll.is_some() {
                    detail.insert_str(0, "Opened from its canvas card · ");
                }
                if let Some(action) = draw_item_row(ui, &item_reference(item), &detail, palette) {
                    self.pending_actions.push_back(action);
                }
            });
            if let Some(scroll) = scroll {
                ui.painter().rect_stroke(
                    row.response.rect,
                    4.0,
                    egui::Stroke::new(2.0_f32, palette.accent),
                    egui::StrokeKind::Outside,
                );
                if scroll {
                    row.response.scroll_to_me(Some(egui::Align::Center));
                }
            }
        }
    }

    /// The character rows, each draggable, with its moodboard documents loaded when opened.
    fn show_characters(&mut self, ui: &mut egui::Ui, palette: &HsPalette) {
        ui.label(
            egui::RichText::new("Characters")
                .strong()
                .color(palette.text),
        );
        if let Some(message) = &self.characters_error {
            ui.colored_label(
                palette.error_text,
                format!("Characters unavailable: {message}. Refresh the panel to try again."),
            );
        } else if self.characters.is_empty() {
            ui.label(egui::RichText::new("No characters yet.").color(palette.text_subtle));
        }
        for character in &self.characters.clone() {
            ui.indent(
                ("atelier-character", character.internal_id.as_str()),
                |ui| {
                    let reference = AtelierRef::new(
                        character.character_ref.clone(),
                        AtelierItemKind::Character,
                        character.display_name.clone(),
                    );
                    if let Some(action) =
                        draw_item_row(ui, &reference, &character.public_id, palette)
                    {
                        self.pending_actions.push_back(action);
                    }
                    let open = self
                        .moodboards
                        .as_ref()
                        .is_some_and(|(id, _)| *id == character.internal_id);
                    let label = if open {
                        "Hide moodboards"
                    } else {
                        "Show moodboards"
                    };
                    let toggle = ui.button(label);
                    emit_button_node(
                        ui,
                        toggle.id,
                        &character_moodboards_author_id(&character.internal_id),
                        label,
                    );
                    if toggle.clicked() || accesskit_click_requested(ui, toggle.id) {
                        self.toggle_moodboards(&character.internal_id);
                    } else if open {
                        self.show_moodboards(ui, palette);
                    }
                },
            );
        }
    }

    fn toggle_moodboards(&mut self, character_internal_id: &str) {
        let close = self
            .moodboards
            .as_ref()
            .is_some_and(|(id, _)| id == character_internal_id);
        self.moodboards = None;
        if close {
            return;
        }
        let loading = match &self.client {
            Some(client) => {
                client.fetch_moodboards(character_internal_id, Arc::clone(&self.moodboards_cell));
                None
            }
            None => Some(Err("backend client unavailable".to_owned())),
        };
        self.moodboards = Some((character_internal_id.to_owned(), loading));
    }

    fn show_moodboards(&mut self, ui: &mut egui::Ui, palette: &HsPalette) {
        let documents = match self
            .moodboards
            .as_ref()
            .and_then(|(_, loaded)| loaded.clone())
        {
            None => {
                ui.spinner();
                ui.ctx().request_repaint();
                return;
            }
            Some(Err(message)) => {
                ui.colored_label(
                    palette.error_text,
                    format!("Moodboards unavailable: {message}"),
                );
                return;
            }
            Some(Ok(documents)) => documents,
        };
        if documents.is_empty() {
            ui.label(egui::RichText::new("(no moodboards)").color(palette.text_subtle));
        }
        for document in &documents {
            ui.indent(("atelier-moodboard", document.document_id.as_str()), |ui| {
                let reference = AtelierRef::new(
                    document.document_ref.clone(),
                    AtelierItemKind::Moodboard,
                    document.title.clone(),
                );
                if let Some(action) = draw_item_row(ui, &reference, "moodboard document", palette) {
                    self.pending_actions.push_back(action);
                }
            });
        }
    }

    fn retry_items(&mut self, batch_id: &str) {
        if self.expanded.as_ref().map(|(id, _)| id.as_str()) != Some(batch_id) {
            return;
        }
        self.invalidate_items();
        self.items_loading = Some(batch_id.to_owned());
        if let Some(client) = &self.client {
            client.fetch_items(
                self.items_generation,
                batch_id,
                Arc::clone(&self.items_cell),
            );
        } else {
            self.items_loading = None;
            self.items_error = Some((batch_id.to_owned(), "backend client unavailable".to_owned()));
        }
    }
}

/// The reference an intake item row carries: `item_kind = Media` (intake items are media assets), the
/// file name as label, the source file for a later import, and `loom_block_id` only when the Atelier API
/// returned one, because the panel must not fabricate backend resolution.
fn item_reference(item: &AtelierItemRow) -> AtelierRef {
    let reference = match &item.loom_block_id {
        Some(block_id) => AtelierRef::with_loom_block(
            item.item_id.clone(),
            AtelierItemKind::Media,
            item.file_name.clone(),
            block_id.clone(),
        ),
        None => AtelierRef::new(
            item.item_id.clone(),
            AtelierItemKind::Media,
            item.file_name.clone(),
        ),
    };
    reference.with_source_path(item.source_path.clone())
}

/// Draw one draggable media, character or moodboard row, its buttons and its ListItem AccessKit node.
fn draw_item_row(
    ui: &mut egui::Ui,
    atelier_ref: &AtelierRef,
    detail: &str,
    palette: &HsPalette,
) -> Option<AtelierPanelAction> {
    let payload = DragPayload::AtelierRef(atelier_ref.clone());
    let body_payload = payload.clone();
    let mut action = None;
    let drag_id = egui::Id::new(item_author_id(&atelier_ref.item_id));
    // The row is the drag SOURCE: dragging it produces the AtelierRef the rich-text / canvas drop zones
    // consume (egui::DragAndDrop, egui 0.33 — the same `dnd_drag_source` the tab bar / canvas use).
    let inner = ui
        .dnd_drag_source(drag_id, payload, |ui| {
            let body = ui.vertical(|ui| {
                let badge = atelier_ref.item_kind.badge();
                ui.label(
                    egui::RichText::new(format!("[{badge}] {}", atelier_ref.label))
                        .color(palette.text),
                );
                ui.label(
                    egui::RichText::new(detail)
                        .small()
                        .color(palette.text_subtle),
                );
            });
            // The nested labels own their AccessKit bounds. Give that exact body a click+drag
            // interaction and stage the same typed payload when it starts dragging; otherwise a
            // pointer at the model-addressable ListItem can be claimed by the child scope while the
            // outer dnd_drag_source never sees the gesture.
            let response = ui.interact(
                body.response.rect,
                drag_id.with("addressable-body"),
                egui::Sense::click_and_drag(),
            );
            response.dnd_set_drag_payload(body_payload.clone());
            response
        })
        .inner;
    // Emit the ListItem AccessKit node (the dynamic per-row address). AccessKit 0.21.1 has no
    // StartDrag action, so Click is the executable model fallback and inserts the same item while
    // pointer users retain typed drag-and-drop.
    emit_list_item_node(ui, inner.id, atelier_ref);
    let accesskit_clicked = accesskit_click_requested(ui, inner.id);
    if inner.clicked() || accesskit_clicked {
        action = Some(AtelierPanelAction::InsertIntoActiveEditor(
            atelier_ref.clone(),
        ));
    }
    ui.horizontal_wrapped(|ui| {
        let insert = ui.button("Insert in editor");
        emit_button_node(
            ui,
            insert.id,
            &item_insert_author_id(&atelier_ref.item_id),
            "Insert Atelier item into active rich editor",
        );
        if insert.clicked() || accesskit_click_requested(ui, insert.id) {
            action = Some(AtelierPanelAction::InsertIntoActiveEditor(
                atelier_ref.clone(),
            ));
        }
        let canvas = ui.button("Place on Canvas");
        emit_button_node(
            ui,
            canvas.id,
            &item_canvas_author_id(&atelier_ref.item_id),
            "Place Atelier item on active Canvas",
        );
        if canvas.clicked() || accesskit_click_requested(ui, canvas.id) {
            action = Some(AtelierPanelAction::PlaceOnActiveCanvas(atelier_ref.clone()));
        }
    });
    action
}

fn accesskit_click_requested(ui: &egui::Ui, id: egui::Id) -> bool {
    ui.input(|input| {
        input
            .accesskit_action_requests(id, accesskit::Action::Click)
            .next()
            .is_some()
    })
}

/// Emit the panel container's Role::List AccessKit node (author_id `atelier-side-panel`).
fn emit_list_container_node(ui: &egui::Ui, id: egui::Id, author_id: &str, label: &str) {
    let author = author_id.to_owned();
    let label = label.to_owned();
    ui.ctx().accesskit_node_builder(id, move |node| {
        node.set_role(accesskit::Role::List);
        node.set_author_id(author.clone());
        node.set_label(label.clone());
    });
}

/// Emit one item row's Role::ListItem AccessKit node with a `draggable` description carrying the
/// Atelier ref so an out-of-process agent reads the draggable reference by stable id.
fn emit_list_item_node(ui: &egui::Ui, id: egui::Id, atelier_ref: &AtelierRef) {
    let author = item_author_id(&atelier_ref.item_id);
    let label = atelier_ref.label.clone();
    let description = format!(
        "draggable; atelier-ref {}:{}",
        atelier_ref.ref_kind(),
        atelier_ref.item_id
    );
    ui.ctx().accesskit_node_builder(id, move |node| {
        node.set_role(accesskit::Role::ListItem);
        node.set_author_id(author.clone());
        node.set_label(label.clone());
        node.set_description(description.clone());
        node.add_action(accesskit::Action::Click);
    });
}

fn emit_list_item_plain_node(
    ui: &egui::Ui,
    id: egui::Id,
    author_id: &str,
    label: &str,
    description: &str,
) {
    let author = author_id.to_owned();
    let label = label.to_owned();
    let description = description.to_owned();
    ui.ctx().accesskit_node_builder(id, move |node| {
        node.set_role(accesskit::Role::ListItem);
        node.set_author_id(author.clone());
        node.set_label(label.clone());
        node.set_description(description.clone());
    });
}

/// Emit a button's AccessKit node (Role::Button + Action::Click + author_id).
fn emit_button_node(ui: &egui::Ui, id: egui::Id, author_id: &str, label: &str) {
    let author = author_id.to_owned();
    let label = label.to_owned();
    ui.ctx().accesskit_node_builder(id, move |node| {
        node.set_role(accesskit::Role::Button);
        node.set_author_id(author.clone());
        node.set_label(label.clone());
        node.add_action(accesskit::Action::Click);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend_client::{AtelierBatchItemsProjection, AtelierBatchRow};
    use egui_kittest::kittest::{NodeT, Queryable};
    use egui_kittest::Harness;

    fn item(id: &str, name: &str) -> AtelierItemRow {
        AtelierItemRow {
            item_id: id.to_owned(),
            file_name: name.to_owned(),
            source_path: format!("/intake/{name}"),
            lane: "accept".to_owned(),
            loom_block_id: None,
        }
    }

    fn projection(items: Vec<AtelierItemRow>, pending: usize) -> AtelierBatchItemsProjection {
        AtelierBatchItemsProjection {
            items,
            lane_counts: AtelierLaneCounts { pending, ..Default::default() },
        }
    }

    /// The item author_id matches the contract's `atelier-item-{id}` shape with an injective hex suffix.
    #[test]
    fn item_author_id_matches_contract_shape() {
        assert_eq!(item_author_id("abc-123"), "atelier-item-6162632d313233");
        let id = item_author_id("ws:1/item 7#x");
        assert!(id.starts_with(ITEM_AUTHOR_ID_PREFIX));
        let suffix = &id[ITEM_AUTHOR_ID_PREFIX.len()..];
        assert!(
            suffix
                .chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
            "author_id suffix must be lowercase hex; got '{suffix}'"
        );
        assert_ne!(item_author_id("a/b"), item_author_id("a:b"));
    }

    /// An item row drags as a `DragPayload::AtelierRef` whose `refValue` is the item id (the embed
    /// `refValue`) and whose label is the file name.
    #[test]
    fn item_row_drags_as_atelier_ref() {
        let r = item_reference(&item("item-9", "sunset.png"));
        assert_eq!(r.item_id, "item-9");
        assert_eq!(r.item_kind, AtelierItemKind::Media);
        assert_eq!(r.label, "sunset.png");
        assert_eq!(r.ref_kind(), "media");
        // An intake item remains unresolved in the panel; the canvas host performs resolution.
        assert!(r.loom_block_id.is_none());
        assert_eq!(r.source_path.as_deref(), Some("/intake/sunset.png"));
    }

    /// A panel built `with_rows` is in the Loaded state (no client, no spinner) and exposes the rows.
    #[test]
    fn with_rows_is_loaded_not_loading() {
        let panel = AtelierSidePanel::with_rows(
            vec![AtelierBatchRow {
                batch_id: "b-1".to_owned(),
                source_label: "Batch One".to_owned(),
                status: "open".to_owned(),
            }],
            vec![],
            Some(("b-1".to_owned(), vec![item("i-1", "a.png")])),
        );
        assert!(
            !panel.is_loading(),
            "a with_rows panel is Loaded, never Loading (no perpetual spinner)"
        );
        assert_eq!(
            panel
                .expanded()
                .map(|(id, items)| (id.as_str(), items.len())),
            Some(("b-1", 1))
        );
    }

    #[test]
    fn fifo_drain_keeps_newest_generation_when_old_response_arrives_last() {
        let mut panel = AtelierSidePanel::with_client(None);
        panel.load_generation = 2;
        {
            let mut queue = panel.panel_cell.lock().unwrap();
            queue.push_back((
                2,
                Ok(crate::backend_client::AtelierSidePanelData {
                    batches: vec![AtelierBatchRow {
                        batch_id: "01900000-0000-7000-8000-000000000002".to_owned(),
                        source_label: "new".to_owned(),
                        status: "open".to_owned(),
                    }],
                    corpus: vec![],
                    characters: Ok(vec![]),
                }),
            ));
            queue.push_back((1, Err("stale failure".to_owned())));
        }
        panel.drain_cells();
        assert_eq!(panel.batches[0].source_label, "new");
        assert_eq!(panel.state, LoadState::Loaded);
        assert!(panel.error.is_none());

        panel.items_generation = 4;
        panel.expanded = Some(("batch-new".to_owned(), vec![]));
        panel.items_loading = Some("batch-new".to_owned());
        {
            let mut queue = panel.items_cell.lock().unwrap();
            queue.push_back((
                4,
                "batch-new".to_owned(),
                Ok(projection(vec![item(
                    "01900000-0000-7000-8000-000000000004",
                    "new.png",
                )], 7)),
            ));
            queue.push_back((
                3,
                "batch-new".to_owned(),
                Ok(projection(vec![item(
                    "01900000-0000-7000-8000-000000000003",
                    "old.png",
                )], 2)),
            ));
        }
        panel.drain_cells();
        let (_, rows) = panel.expanded().expect("new batch stays expanded");
        assert_eq!(rows[0].file_name, "new.png");
        assert_eq!(panel.expanded_batch_summary().unwrap().pending, 7);
        assert!(panel.items_loading.is_none());
    }

    #[test]
    fn item_http_failure_is_not_empty_state_and_newer_delivery_recovers() {
        let batch_id = "01900000-0000-7000-8000-000000000033";
        let mut panel = AtelierSidePanel::with_client(None);
        panel.state = LoadState::Loaded;
        panel.expanded = Some((batch_id.to_owned(), vec![]));
        panel.items_generation = 1;
        panel.items_loading = Some(batch_id.to_owned());
        panel.items_cell.lock().unwrap().push_back((
            1,
            batch_id.to_owned(),
            Err("HTTP 503 Service Unavailable".to_owned()),
        ));
        panel.drain_cells();
        assert_eq!(
            panel
                .items_error
                .as_ref()
                .map(|(_, message)| message.as_str()),
            Some("HTTP 503 Service Unavailable")
        );
        assert!(
            panel.expanded().is_some_and(|(_, rows)| rows.is_empty()),
            "the row projection stays empty but the separate error prevents an empty-state lie"
        );

        panel.items_generation = 2;
        panel.items_loading = Some(batch_id.to_owned());
        panel.items_cell.lock().unwrap().push_back((
            2,
            batch_id.to_owned(),
            Ok(projection(vec![item(
                "01900000-0000-7000-8000-000000000034",
                "recovered.png",
            )], 9)),
        ));
        panel.drain_cells();
        assert!(panel.items_error.is_none());
        assert_eq!(panel.expanded().unwrap().1[0].file_name, "recovered.png");
        assert_eq!(panel.expanded_batch_summary().unwrap().pending, 9);
        panel.items_cell.lock().unwrap().push_back((
            2, batch_id.to_owned(), Err("current delivery failure".to_owned()),
        ));
        panel.drain_cells();
        assert!(panel.expanded_batch_summary().is_none());
        assert!(panel.expanded().unwrap().1.is_empty());
    }

    #[test]
    fn item_http_failure_renders_retry_not_no_items() {
        let batch_id = "01900000-0000-7000-8000-000000000033";
        let mut state = AtelierSidePanel::with_client(None);
        state.state = LoadState::Loaded;
        state.batches.push(AtelierBatchRow {
            batch_id: batch_id.to_owned(),
            source_label: "Failure batch".to_owned(),
            status: "open".to_owned(),
        });
        state.expanded = Some((batch_id.to_owned(), vec![]));
        state.items_generation = 1;
        state.items_cell.lock().unwrap().push_back((
            1,
            batch_id.to_owned(),
            Err("HTTP 503 Service Unavailable".to_owned()),
        ));
        let panel = Arc::new(Mutex::new(state));
        let mut harness = Harness::builder().build_ui(move |ui| {
            panel
                .lock()
                .unwrap()
                .show(ui, &crate::theme::HsTheme::Dark.palette());
        });
        harness.run();
        assert!(harness
            .get_by_label("Retry items")
            .accesskit_node()
            .data()
            .supports_action(accesskit::Action::Click));
        assert!(
            harness.root().children_recursive().any(|node| node
                .accesskit_node()
                .author_id()
                .is_some_and(|id| { id.starts_with(ITEMS_RETRY_AUTHOR_ID_PREFIX) })),
            "failed item load must expose a stable Retry node"
        );
        assert!(
            !harness.root().children_recursive().any(|node| node
                .accesskit_node()
                .label()
                .as_deref()
                == Some("(no items in this batch)")),
            "transport failure must not render the valid empty-state"
        );
    }

    fn deliver(panel: &mut AtelierSidePanel, batch_id: &str, pending: usize) {
        panel.items_cell.lock().unwrap().push_back((
            panel.items_generation, batch_id.to_owned(),
            Ok(projection(vec![item("i-1", "preview.png")], pending)),
        ));
        panel.drain_cells();
    }

    #[test]
    fn batch_switch_collapse_retry_and_seed_invalidate_rows_and_counts() {
        let mut panel = AtelierSidePanel::with_client(None);
        panel.expand_batch("a");
        deliver(&mut panel, "a", 12);
        assert_eq!(panel.expanded().unwrap().1.len(), 1);
        assert_eq!(panel.expanded_batch_summary().unwrap().total(), Some(12));
        let stale_generation = panel.items_generation;
        panel.expand_batch("a");
        assert!(panel.expanded().is_none());
        assert!(panel.expanded_batch_summary().is_none());
        panel.expand_batch("a");
        panel.items_cell.lock().unwrap().push_back((
            stale_generation, "a".to_owned(), Ok(projection(vec![item("old", "old.png")], 99)),
        ));
        panel.drain_cells();
        assert!(panel.expanded().unwrap().1.is_empty());
        assert!(panel.expanded_batch_summary().is_none());
        deliver(&mut panel, "a", 12);
        panel.expand_batch("b");
        assert!(panel.expanded().unwrap().1.is_empty());
        assert!(panel.expanded_batch_summary().is_none());
        deliver(&mut panel, "a", 99);
        assert!(panel.expanded().unwrap().1.is_empty(), "same generation, wrong batch is discarded");
        deliver(&mut panel, "b", 13);
        assert_eq!(panel.expanded_batch_summary().unwrap().pending, 13);
        panel.retry_items("b");
        assert!(panel.expanded().unwrap().1.is_empty());
        assert!(panel.expanded_batch_summary().is_none());
        deliver(&mut panel, "b", 14);
        panel.seed_rows(vec![], vec![], Some(("b".to_owned(), vec![item("seed", "seed.png")])));
        assert!(panel.expanded_batch_summary().is_none(), "preview seed cannot invent canonical counts");
    }

    #[test]
    fn refresh_failure_and_rebind_discard_old_rows_and_counts() {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let client = AtelierClient::new("http://test.local:1234".to_owned(), runtime.handle().clone());
        let mut panel = AtelierSidePanel::with_client(Some(client.clone()));
        panel.expand_batch("a");
        deliver(&mut panel, "a", 12);
        let old_generation = panel.items_generation;
        panel.request_load();
        assert!(panel.expanded().is_none());
        assert!(panel.expanded_batch_summary().is_none());
        panel.items_cell.lock().unwrap().push_back((
            old_generation, "a".to_owned(), Ok(projection(vec![item("old", "old.png")], 99)),
        ));
        panel.drain_cells();
        assert!(panel.expanded().is_none());
        panel.expand_batch("b");
        deliver(&mut panel, "b", 13);
        panel.panel_cell.lock().unwrap().push_back((panel.load_generation, Err("refresh failed".to_owned())));
        panel.drain_cells();
        assert!(panel.expanded().is_none());
        assert!(panel.expanded_batch_summary().is_none());
        panel.expand_batch("c");
        deliver(&mut panel, "c", 14);
        let old_generation = panel.items_generation;
        panel.bind_client(client);
        panel.expand_batch("c");
        panel.items_cell.lock().unwrap().push_back((
            old_generation, "c".to_owned(), Ok(projection(vec![item("old", "old.png")], 99)),
        ));
        panel.drain_cells();
        assert!(panel.expanded().unwrap().1.is_empty());
        assert!(panel.expanded_batch_summary().is_none());
        deliver(&mut panel, "c", 15);
        assert_eq!(panel.expanded_batch_summary().unwrap().pending, 15);
    }

    /// `request_load` on a no-client panel is a benign no-op (stays Loaded, no panic).
    #[test]
    fn request_load_without_client_is_benign() {
        let mut panel = AtelierSidePanel::with_rows(vec![], vec![], None);
        panel.request_load();
        assert!(
            !panel.is_loading(),
            "no client -> request_load does not enter Loading"
        );
    }
}
