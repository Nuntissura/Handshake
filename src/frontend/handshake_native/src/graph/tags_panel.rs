//! Draws the tags of a workspace: the list, and the page of one tag. What they hold is in `handshake_app_state_tags`;
//! only what is typed and unfolded here is kept in [`TagsView`].
//!
//! Every row and button has a fixed name for programs: `tags.search`, `tags.row.<id>`, `tag-hub.title.<id>`,
//! `tag-hub.member.<id>` and `tag-hub.add-tag.<id>`.

use egui::accesskit;
use egui::{Color32, Sense, Vec2};

use crate::mcp::action::{
    serialize_observer_click_state, serialize_observer_click_target, ClickCompletionState,
};
use crate::theme::HsPalette;
use handshake_app_state_tags::{Act, Hub, Member, Tag, Tags};

/// AccessKit author_id for the tags-panel search box (Role::TextInput).
pub const SEARCH_AUTHOR_ID: &str = "tags.search";

/// AccessKit author_id prefix for a tag row: `tags.row.{sanitized_block_id}`.
pub const TAG_ROW_AUTHOR_ID_PREFIX: &str = "tags.row.";

/// AccessKit author_id prefix for the hub-page title label: `tag-hub.title.{sanitized_block_id}`.
pub const HUB_TITLE_AUTHOR_ID_PREFIX: &str = "tag-hub.title.";

/// AccessKit author_id prefix for a hub-page member row: `tag-hub.member.{sanitized_block_id}`.
pub const HUB_MEMBER_AUTHOR_ID_PREFIX: &str = "tag-hub.member.";

/// AccessKit author_id prefix for the hub-page add-tag button: `tag-hub.add-tag.{sanitized_block_id}`.
pub const HUB_ADD_TAG_AUTHOR_ID_PREFIX: &str = "tag-hub.add-tag.";

/// AccessKit author_id prefix for an add-tag popup search result row: `tag-hub.add-result.{sanitized}`.
pub const HUB_ADD_RESULT_AUTHOR_ID_PREFIX: &str = "tag-hub.add-result.";

/// AccessKit author_id for the add-tag popup search box (Role::TextInput).
pub const HUB_ADD_SEARCH_AUTHOR_ID: &str = "tag-hub.add-search";

/// AccessKit author_id for the tags-panel error-banner Retry button.
pub const RETRY_AUTHOR_ID: &str = "tags.retry";

/// AccessKit author_id for the hub-page error-banner Retry button.
pub const HUB_RETRY_AUTHOR_ID: &str = "tag-hub.retry";

/// Durable observer used by the canonical action channel to acknowledge a tag-row click only after
/// the exact workspace/tag hub's authoritative membership query has completed.
pub const TAG_NAVIGATION_OBSERVER_AUTHOR_ID: &str = "tags.navigation-status";

const TAG_NAVIGATION_EFFECT: &str = "tags.open-authoritative-hub";
const TAG_NAVIGATION_COMPLETION_KIND: &str = "authoritative-hub-membership-query-complete";

/// Size of the colored tag chip's leading swatch (px). Cosmetic.
pub const CHIP_SWATCH_SIZE: f32 = 12.0;

/// Return an AccessKit-safe, injective suffix for arbitrary UTF-8 ids. This intentionally mirrors the
/// proven graph-node encoding without changing the shared lossy `stable_part` helper's semantics.
fn collision_safe_tag_part(block_id: &str) -> String {
    let canonical = !block_id.is_empty()
        && !block_id.starts_with("u8-")
        && block_id
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        && crate::project_tree::stable_part(block_id) == block_id;
    if canonical {
        return block_id.to_owned();
    }

    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut encoded = String::with_capacity(3 + block_id.len() * 2);
    encoded.push_str("u8-");
    for byte in block_id.as_bytes() {
        encoded.push(char::from(HEX[usize::from(byte >> 4)]));
        encoded.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    encoded
}

/// The stable AccessKit author_id for a tag row: `tags.row.{encoded_block_id}`.
pub fn tag_row_author_id(block_id: &str) -> String {
    format!(
        "{TAG_ROW_AUTHOR_ID_PREFIX}{}",
        collision_safe_tag_part(block_id)
    )
}

/// The stable AccessKit author_id for the hub-page title label: `tag-hub.title.{sanitized_block_id}`.
pub fn hub_title_author_id(block_id: &str) -> String {
    format!(
        "{HUB_TITLE_AUTHOR_ID_PREFIX}{}",
        collision_safe_tag_part(block_id)
    )
}

/// The stable AccessKit author_id for a hub-page member row: `tag-hub.member.{sanitized_block_id}`.
pub fn hub_member_author_id(block_id: &str) -> String {
    format!(
        "{HUB_MEMBER_AUTHOR_ID_PREFIX}{}",
        collision_safe_tag_part(block_id)
    )
}

/// The stable AccessKit author_id for the hub-page add-tag button:
/// `tag-hub.add-tag.{sanitized_block_id}`.
pub fn hub_add_tag_author_id(block_id: &str) -> String {
    format!(
        "{HUB_ADD_TAG_AUTHOR_ID_PREFIX}{}",
        collision_safe_tag_part(block_id)
    )
}

/// The stable AccessKit author_id for an add-tag popup result row:
/// `tag-hub.add-result.{sanitized_block_id}`.
pub fn hub_add_result_author_id(block_id: &str) -> String {
    format!(
        "{HUB_ADD_RESULT_AUTHOR_ID_PREFIX}{}",
        collision_safe_tag_part(block_id)
    )
}

/// A 12-color palette of distinct, evenly-spaced hues for tag chips (RISK-3 / MC-3: >= 12 colors so
/// title-hash collisions stay rare). Each hue is a saturated, mid-lightness color that reads clearly on
/// both the dark and light backgrounds; the colors are purely cosmetic UI state (NEVER persisted to the
/// backend — the implementation_notes are explicit on this). Built once at first use.
///
/// NOTE the no-hardcode-theme-token invariant: these are CHIP-IDENTITY colors derived from a tag's title
/// hash, not semantic theme tokens — they intentionally do not come from [`HsPalette`] (a tag's identity
/// hue must be stable across themes so the same tag always looks the same). The identity-hue `Color32`
/// literals therefore live in the sanctioned `theme/palette.rs`; colours live only in `palette.rs`/`syntax.rs`.
/// `TAG_CHIP_PALETTE_LEN == 12`.
fn tag_chip_palette() -> [Color32; TAG_CHIP_PALETTE_LEN] {
    crate::theme::palette::tag_chip_palette()
}

/// Number of distinct tag-chip colors (RISK-3: >= 12).
pub const TAG_CHIP_PALETTE_LEN: usize = 12;

/// Compile-time guarantee of the MC-3 ">= 12 distinct chip colors" invariant. A `const` assertion is
/// evaluated by the compiler (it fails the build if the palette ever shrinks below 12), unlike a runtime
/// `assert!` over a const — which the optimizer elides to a no-op (clippy `assertions_on_constants`).
const _: () = assert!(
    TAG_CHIP_PALETTE_LEN >= 12,
    "RISK-3 / MC-3: >= 12 distinct chip colors required"
);

/// Deterministically map a tag title to one of the [`TAG_CHIP_PALETTE_LEN`] chip colors. The hash is a
/// djb2 variant XOR-folded over the title bytes (the contract's "djb2 hash … XOR multiple hash words for
/// better distribution", RISK-3 / MC-3). Pure + stable: the same title always yields the same color, so a
/// tag's identity hue is consistent across renders and themes. Cosmetic only — never persisted.
pub fn tag_chip_color(title: &str) -> Color32 {
    tag_chip_palette()[tag_chip_color_index(title)]
}

/// The palette index a title hashes to (split out so the collision-rate proof, PROOF1 / MC-3, can test
/// the distribution without constructing colors). djb2 with a final XOR-fold of the 32-bit hash's halves
/// to spread the low bits before the modulo (a uniform-ish bucket assignment for short tag titles).
pub fn tag_chip_color_index(title: &str) -> usize {
    let mut hash: u32 = 5381;
    for b in title.bytes() {
        // djb2: hash * 33 + byte, with XOR (the "XOR multiple hash words" variant) for better mixing.
        hash = (hash.wrapping_mul(33)) ^ (b as u32);
    }
    // Fold the two 16-bit halves together so the high bits influence the bucket too (short titles
    // otherwise vary mostly in the low byte -> clustering).
    let folded = (hash ^ (hash >> 16)) as usize;
    folded % TAG_CHIP_PALETTE_LEN
}

/// What the person or a model did here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TagsEvent {
    Act(Act),
    OpenMember(String),
}

#[derive(Debug, Clone)]
struct TagNavigationObserver {
    context: String,
    workspace_epoch: u64,
    generation: u64,
    state: ClickCompletionState,
    pending_target: Option<String>,
    semantic_value: Option<String>,
}

impl Default for TagNavigationObserver {
    fn default() -> Self {
        Self {
            context: "tags-navigation:unbound".to_owned(),
            workspace_epoch: 0,
            generation: 0,
            state: ClickCompletionState::Ready,
            pending_target: None,
            semantic_value: None,
        }
    }
}

/// What is typed and unfolded here, and the click that a model waits for.
#[derive(Debug, Default)]
pub struct TagsView {
    filter: String,
    /// The page that the fields below belong to.
    hub: String,
    search: String,
    popup_open: bool,
    navigation_observer: TagNavigationObserver,
}

impl TagsView {
    /// A click counts for one visit to a workspace.
    pub(crate) fn observe(&mut self, workspace: &str, visit: u64) {
        let context = format!("tags-navigation:{workspace}:epoch:{visit}");
        if self.navigation_observer.context != context {
            let navigation_observer =
                TagNavigationObserver { context, workspace_epoch: visit, ..TagNavigationObserver::default() };
            *self = Self { navigation_observer, ..Self::default() };
        }
    }

    fn navigation_semantic(&self, workspace: &str, block_id: &str, completion_generation: u64) -> String {
        serde_json::json!({
            "source_tag_id": block_id,
            "destination_tag_hub_id": block_id,
            "workspace_id": workspace,
            "workspace_generation": self.navigation_observer.workspace_epoch,
            "completion_generation": completion_generation,
            "completion_kind": TAG_NAVIGATION_COMPLETION_KIND,
        })
        .to_string()
    }

    fn navigation_declaration(&self, workspace: &str, block_id: &str) -> Option<(String, String, u64)> {
        if self.navigation_observer.state == ClickCompletionState::Pending {
            return None;
        }
        let completion_generation = self.navigation_observer.generation.checked_add(1)?;
        let semantic = self.navigation_semantic(workspace, block_id, completion_generation);
        let token = serialize_observer_click_target(
            TAG_NAVIGATION_EFFECT,
            &self.navigation_observer.context,
            self.navigation_observer.generation,
            TAG_NAVIGATION_OBSERVER_AUTHOR_ID,
            &semantic,
        )?;
        Some((token, semantic, completion_generation))
    }

    fn begin_navigation(&mut self, workspace: &str, block_id: &str) -> Option<u64> {
        let (_, semantic, completion_generation) = self.navigation_declaration(workspace, block_id)?;
        self.navigation_observer.generation = completion_generation;
        self.navigation_observer.state = ClickCompletionState::Pending;
        self.navigation_observer.pending_target = Some(tag_row_author_id(block_id));
        self.navigation_observer.semantic_value = Some(semantic);
        Some(completion_generation)
    }

    /// The page of the clicked tag is here.
    pub(crate) fn reached(&mut self, action: u64) {
        if self.navigation_observer.generation == action
            && self.navigation_observer.state == ClickCompletionState::Pending
        {
            self.navigation_observer.state = ClickCompletionState::Applied;
        }
    }

    /// The page did not load or was left. The next click counts again.
    pub(crate) fn left(&mut self, action: u64) {
        if self.navigation_observer.generation == action {
            self.navigation_observer.state = ClickCompletionState::Ready;
            self.navigation_observer.pending_target = None;
            self.navigation_observer.semantic_value = None;
        }
    }

    /// Emit the durable status node every mounted frame, including while the hub page replaces the tag
    /// list. Its identity is stable; only its strict completion token advances.
    pub(crate) fn emit_navigation_observer(&self, ctx: &egui::Context) {
        let observer = &self.navigation_observer;
        let value = serialize_observer_click_state(
            TAG_NAVIGATION_EFFECT,
            &observer.context,
            observer.generation,
            observer.state,
            observer.pending_target.as_deref(),
            observer.semantic_value.as_deref(),
        )
        .expect("tag navigation observer fields are bounded and valid");
        let node_id = egui::Id::new("tags-navigation-observer");
        ctx.accesskit_node_builder(node_id, move |node| {
            node.set_role(accesskit::Role::Status);
            node.set_author_id(TAG_NAVIGATION_OBSERVER_AUTHOR_ID.to_owned());
            node.set_label("Tag hub navigation status".to_owned());
            node.set_value(value.clone());
        });
    }

    /// By the start of the title, with or without its `#`.
    fn filtered<'a>(&self, tags: &'a [Tag]) -> Vec<&'a Tag> {
        let start = self.filter.trim().to_lowercase();
        tags.iter().filter(|tag| tag.title.trim_start_matches('#').to_lowercase().starts_with(&start)).collect()
    }

    pub fn show(&mut self, ui: &mut egui::Ui, palette: &HsPalette, tags: &Tags) -> Option<TagsEvent> {
        match &tags.hub {
            Some(hub) => self.show_hub(ui, palette, hub),
            None => self.show_list(ui, palette, tags),
        }
    }

    fn show_list(&mut self, ui: &mut egui::Ui, palette: &HsPalette, tags: &Tags) -> Option<TagsEvent> {
        let (workspace, list) = (tags.workspace(), &tags.list);
        let mut event = None;

        // ── Error banner (robustness) ───────────────────────────────────────────────────────────────
        if let Some(err) = &list.error {
            // The button comes first: a long error wraps below it and cannot push it out of the pane.
            let retry = ui.button("Retry");
            emit_button_accesskit(ui, retry.id, RETRY_AUTHOR_ID, "Retry");
            if retry.clicked() {
                event = Some(TagsEvent::Act(Act::ReloadList));
            }
            ui.add(
                egui::Label::new(egui::RichText::new(format!("⚠ {err}")).color(palette.error_text))
                    .wrap(),
            );
            ui.separator();
        }

        // ── Search box (AC2 client-side filter) ───────────────────────────────────────────────────────
        let search = ui.add(
            egui::TextEdit::singleline(&mut self.filter)
                .hint_text("Filter tags...")
                .desired_width(f32::INFINITY),
        );
        emit_text_input_accesskit(
            ui,
            search.id,
            SEARCH_AUTHOR_ID,
            "Filter tags",
            &self.filter,
        );
        // egui's stock TextEdit advertises a text-input node but does not apply an AccessKit
        // `SetValue` payload to its backing String. Drain that model-facing action explicitly so the
        // mounted production pane, not only direct widget tests, supports deterministic headless input.
        consume_text_input_set_value(ui, search.id, &mut self.filter);
        ui.separator();

        // ── Top-level loading spinner (bounded: only while the initial fetch is in flight) ─────────────
        if list.loading {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Loading tags…");
            });
            ui.ctx().request_repaint();
            return event;
        }

        // ── Empty state (AC8: no tag_hub blocks -> "No tags", no panic) ────────────────────────────────
        if list.tags.is_empty() {
            ui.weak("No tags");
            return event;
        }

        // ── The filtered tag list ───────────────────────────────────────────────────────────────────
        let visible = self.filtered(&list.tags);
        if visible.is_empty() {
            // A non-empty tag set but the filter matched nothing: an honest "no matches", not "No tags".
            ui.weak("No tags match the filter");
            return event;
        }

        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for tag in visible {
                    let declaration = self.navigation_declaration(workspace, &tag.id);
                    let token = declaration.as_ref().map(|(token, _, _)| token.as_str());
                    if show_tag(tag, ui, palette, token) {
                        let action = self.begin_navigation(workspace, &tag.id);
                        event = Some(TagsEvent::Act(Act::Open { id: tag.id.clone(), action }));
                    }
                }
            });

        event
    }

    fn show_hub(&mut self, ui: &mut egui::Ui, palette: &HsPalette, hub: &Hub) -> Option<TagsEvent> {
        // Always a way back. Leaving goes before anything else that is clicked in the same frame.
        let back = ui.button(egui::RichText::new("< All tags").color(palette.text));
        emit_button_accesskit(ui, back.id, "tags.back-to-list", "All tags");
        if back.clicked() {
            return Some(TagsEvent::Act(Act::Back));
        }
        if self.hub != hub.id {
            self.hub = hub.id.clone();
            self.search.clear();
            self.popup_open = false;
        }
        let mut event = None;

        // ── Error banner ───────────────────────────────────────────────────────────────────────────
        if let Some(err) = &hub.error {
            // The button comes first: a long error wraps below it and cannot push it out of the pane.
            let retry = ui.button("Retry");
            emit_button_accesskit(ui, retry.id, HUB_RETRY_AUTHOR_ID, "Retry");
            if retry.clicked() {
                event = Some(TagsEvent::Act(Act::ReloadHub));
            }
            ui.add(
                egui::Label::new(egui::RichText::new(format!("⚠ {err}")).color(palette.error_text))
                    .wrap(),
            );
            ui.separator();
        }

        // ── Hub title (H1) — AC4 / AccessKit tag-hub.title.{id} ───────────────────────────────────────
        let display_title = if hub.title.trim().is_empty() {
            format!("#{}", hub.id)
        } else if hub.title.starts_with('#') {
            hub.title.clone()
        } else {
            format!("#{}", hub.title)
        };
        let title_resp = ui.add(
            egui::Label::new(
                egui::RichText::new(&display_title)
                    .heading()
                    .color(palette.text),
            )
            .sense(Sense::hover()),
        );
        emit_label_accesskit(
            ui,
            title_resp.id,
            &hub_title_author_id(&hub.id),
            &display_title,
        );

        // ── Add-tag button + popup (AC6) ──────────────────────────────────────────────────────────────
        if let Some(ev) = self.add_tag_control(ui, hub) {
            event = Some(ev);
        }
        ui.separator();

        // ── Loading spinner (bounded) ───────────────────────────────────────────────────────────────
        if hub.loading {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Loading members…");
            });
            ui.ctx().request_repaint();
            return event;
        }

        // ── Members header + list ───────────────────────────────────────────────────────────────────
        ui.colored_label(
            palette.text_subtle,
            format!(
                "{} member{}",
                hub.members.len(),
                if hub.members.len() == 1 { "" } else { "s" }
            ),
        );
        if hub.members.is_empty() {
            ui.weak("No blocks tagged with this hub");
            return event;
        }

        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for member in &hub.members {
                    if show_member(member, ui, palette) {
                        event = Some(TagsEvent::OpenMember(member.id.clone()));
                    }
                }
            });

        event
    }

    /// The popup is drawn inside the window, so it never takes the focus from another program.
    fn add_tag_control(&mut self, ui: &mut egui::Ui, hub: &Hub) -> Option<TagsEvent> {
        let mut event = None;
        let add_label = if hub.adding {
            "Adding tag…"
        } else {
            "➕ Add tag to block"
        };
        let add_btn = ui.add_enabled(!hub.adding, egui::Button::new(add_label));
        emit_button_accesskit_enabled(
            ui,
            add_btn.id,
            &hub_add_tag_author_id(&hub.id),
            "Add tag to block",
            !hub.adding,
        );

        let add_button_clicked = add_btn.clicked() && !hub.adding;
        if add_button_clicked {
            if self.popup_open {
                self.popup_open = false;
                self.search.clear();
                            } else {
                self.popup_open = true;
            }
        }
        let mut popup_open = self.popup_open;
        let mut accesskit_search_changed = false;

        egui::Popup::from_response(&add_btn)
            .open_bool(&mut popup_open)
            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
            .show(|ui| {
                ui.set_min_width(240.0);
                ui.label("Tag a block with this hub");
                // The popup search box (its own AccessKit id). A change fires AddTagSearch so the host
                // queries candidate blocks.
                let search = ui.add(
                    egui::TextEdit::singleline(&mut self.search)
                        .hint_text("Search for a block…")
                        .desired_width(f32::INFINITY),
                );
                emit_text_input_accesskit(
                    ui,
                    search.id,
                    HUB_ADD_SEARCH_AUTHOR_ID,
                    "Search for a block",
                    &self.search,
                );
                let accesskit_changed =
                    consume_text_input_set_value(ui, search.id, &mut self.search);
                accesskit_search_changed |= accesskit_changed;
                if search.changed() || accesskit_changed {
                    event = Some(TagsEvent::Act(Act::Search(self.search.clone())));
                }
                ui.separator();
                // The candidate results: each is a selectable, addressable row. Selecting one fires
                // AddTagSelected (the host POSTs the tag edge then re-queries members on the response).
                egui::ScrollArea::vertical()
                    .max_height(200.0)
                    .show(ui, |ui| {
                        if hub.candidates.is_empty() || self.search.is_empty() {
                            ui.weak("Type to search for a block to tag");
                        }
                        for cand in hub.candidates.iter().filter(|_| !self.search.is_empty()) {
                            let resp = ui.add_enabled(
                                !hub.adding,
                                egui::Label::new(&cand.title).sense(Sense::click()),
                            );
                            emit_list_item_accesskit(
                                ui,
                                resp.id,
                                &hub_add_result_author_id(&cand.id),
                                &cand.title,
                                "Tag this block with the hub",
                                !hub.adding,
                                None,
                            );
                            if resp.clicked() {
                                event = Some(TagsEvent::Act(Act::Add { block: cand.id.clone() }));
                            }
                        }
                    });
            });

        // AccessKit `SetValue` is a text edit inside this popup, not an outside click. Some headless
        // event paths lack pointer containment metadata, so preserve the mounted result list explicitly.
        if !add_button_clicked && (accesskit_search_changed || !self.search.trim().is_empty()) {
            popup_open = true;
        }
        if matches!(event, Some(TagsEvent::Act(Act::Add { .. }))) {
            popup_open = false;
        }
        self.popup_open = popup_open;

        event
    }
}

/// Returns whether the person opened it, with either button.
fn show_tag(tag: &Tag, ui: &mut egui::Ui, palette: &HsPalette, click_completion_value: Option<&str>) -> bool {
    let chip_color = tag_chip_color(&tag.title);

    let resp = ui
        .horizontal(|ui| {
            // The colored swatch (cosmetic identity hue from the title hash).
            let (rect, _) = ui.allocate_exact_size(Vec2::splat(CHIP_SWATCH_SIZE), Sense::hover());
            if ui.is_rect_visible(rect) {
                ui.painter().rect_filled(rect, 3.0, chip_color);
            }
            // The tag title (the primary clickable). `#`-prefixed for the Obsidian tag look.
            let label = if tag.title.starts_with('#') {
                tag.title.clone()
            } else {
                format!("#{}", tag.title)
            };
            let title_resp = ui.add(
                egui::Label::new(egui::RichText::new(label).color(palette.text))
                    .sense(Sense::click()),
            );
            // The member-count badge (right-aligned subtle text).
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.colored_label(palette.text_subtle, tag.members.map_or_else(|| "—".to_owned(), |count| count.to_string()));
            });
            title_resp
        })
        .inner;

    // The whole row is the addressable ListItem; the title response is the primary click target.
    let desc = match tag.members {
        Some(n) => format!("{n} blocks tagged"),
        None => "member count not yet loaded".to_owned(),
    };
    if !resp.clicked() {
        emit_list_item_accesskit(
            ui,
            resp.id,
            &tag_row_author_id(&tag.id),
            &tag.title,
            &desc,
            click_completion_value.is_some(),
            click_completion_value,
        );
    }

    resp.clicked() || resp.secondary_clicked() || crate::context_menu::requested_by_model(ui.ctx(), resp.id)
}

/// Returns whether the person opened it.
fn show_member(member: &Member, ui: &mut egui::Ui, palette: &HsPalette) -> bool {
    let label = format!("{} {}", crate::graph::folder_tree::content_icon(&member.content_type), member.title);
    let row = ui.add(egui::Label::new(egui::RichText::new(label).color(palette.text)).sense(Sense::click()));
    emit_list_item_accesskit(
        ui, row.id, &hub_member_author_id(&member.id), &member.title, &member.content_type, true, None,
    );
    row.clicked()
}

// ── AccessKit emit helpers (HBR-SWARM) ───────────────────────────────────────────────────────────────

/// Emit a generic button's live AccessKit node (Role::Button + Action::Click + author_id).
fn emit_button_accesskit(ui: &egui::Ui, id: egui::Id, author_id: &str, label: &str) {
    emit_button_accesskit_enabled(ui, id, author_id, label, true);
}

fn emit_button_accesskit_enabled(
    ui: &egui::Ui,
    id: egui::Id,
    author_id: &str,
    label: &str,
    enabled: bool,
) {
    let author = author_id.to_owned();
    let label = label.to_owned();
    ui.ctx().accesskit_node_builder(id, move |node| {
        node.set_role(accesskit::Role::Button);
        node.set_author_id(author.clone());
        node.set_label(label.clone());
        if enabled {
            node.add_action(accesskit::Action::Click);
        } else {
            node.set_disabled();
        }
    });
}

/// Emit a text-input's live AccessKit node (Role::TextInput + author_id + current value).
fn emit_text_input_accesskit(
    ui: &egui::Ui,
    id: egui::Id,
    author_id: &str,
    label: &str,
    value: &str,
) {
    let author = author_id.to_owned();
    let label = label.to_owned();
    let value = value.to_owned();
    ui.ctx().accesskit_node_builder(id, move |node| {
        node.set_role(accesskit::Role::TextInput);
        node.set_author_id(author.clone());
        node.set_label(label.clone());
        node.set_value(value.clone());
        node.add_action(accesskit::Action::SetValue);
    });
}

/// Apply the model-facing whole-value action and report whether a valid payload was observed. Newer
/// egui versions may copy the value before this hook runs while older paths leave it untouched; action
/// observation (not post-widget string inequality) is therefore the stable signal for popup retention.
fn consume_text_input_set_value(ui: &egui::Ui, id: egui::Id, value: &mut String) -> bool {
    let mut replacement = None;
    ui.input(|input| {
        for request in input.accesskit_action_requests(id, accesskit::Action::SetValue) {
            if let Some(accesskit::ActionData::Value(next)) = &request.data {
                replacement = Some(next.clone());
            }
        }
    });
    let Some(replacement) = replacement else {
        return false;
    };
    if value.as_str() != replacement.as_ref() {
        *value = replacement.into_string();
    }
    true
}

/// Emit a plain label's live AccessKit node (Role::Label + author_id) so the hub title is addressable.
fn emit_label_accesskit(ui: &egui::Ui, id: egui::Id, author_id: &str, label: &str) {
    let author = author_id.to_owned();
    let label = label.to_owned();
    ui.ctx().accesskit_node_builder(id, move |node| {
        node.set_role(accesskit::Role::Label);
        node.set_author_id(author.clone());
        node.set_label(label.clone());
    });
}

/// Emit a list-row's live AccessKit node: Role::ListItem, label = title, author_id, Click default action,
/// plus an accessible description (the member count for a tag row, the content type for a member row).
fn emit_list_item_accesskit(
    ui: &egui::Ui,
    id: egui::Id,
    author_id: &str,
    title: &str,
    desc: &str,
    enabled: bool,
    value: Option<&str>,
) {
    let author = author_id.to_owned();
    let label = title.to_owned();
    let description = desc.to_owned();
    let value = value.map(str::to_owned);
    ui.ctx().accesskit_node_builder(id, move |node| {
        node.set_role(accesskit::Role::ListItem);
        node.set_author_id(author.clone());
        node.set_label(label.clone());
        node.set_description(description.clone());
        if let Some(value) = value.clone() {
            node.set_value(value);
        }
        if enabled {
            node.add_action(accesskit::Action::Click);
        } else {
            node.set_disabled();
        }
    });
}
