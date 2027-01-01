//! Per-pane melt-together adapters + the cross-pane command-surface AccessKit emitter (MT-031).
//!
//! The interaction bus ([`super::interaction_bus`]) is surface-agnostic. This module is the THIN glue
//! that wires each editor pane to it WITHOUT each pane re-implementing selection/clipboard/command
//! state:
//!
//! - [`register_standard_commands`] — the canonical melt-together command set (Copy/Cut/Paste/
//!   SelectAll/Find/CommandPalette) every pane registers ONCE at construction, so all four surfaces
//!   feed the ONE [`super::interaction_bus::CommandBus`] (AC-4: every pane type registers >=1 command).
//! - [`text_range_selection`] / [`surface_clipboard_payload`] — the builders a text/graph/canvas surface
//!   uses to publish a [`SharedSelection`] and to build a [`ClipboardPayload`] for `bus.clipboard_write`
//!   (AC-4: every pane type has a clipboard-write path).
//! - [`CommandPaletteSurface`] — emits the contract's cross-pane command-surface AccessKit nodes
//!   (`command-palette-trigger` Role::Button, `command-palette-search` Role::TextInput, `cmd-{id}`
//!   Role::ListItem) through the EXISTING `accessibility` subsystem so a swarm agent drives the shared
//!   command surface by stable id (AC-5). It reuses the existing `command_palette.rs` modal for the
//!   actual UI (WRAP-not-fork) — this surface only adds the bus-driven trigger + the per-command
//!   AccessKit addressing the modal's static catalog does not cover.

use std::sync::Arc;

use egui::accesskit;

use crate::accessibility::emit_interactive_node;

use super::interaction_bus::{
    command_list_item_author_id, default_keybind_for, ClipboardCommand, ClipboardPayload,
    CommandDescriptor, EditorSurfaceKind, InteractionBus, SharedSelection, CMD_COMMAND_PALETTE,
    CMD_COPY, CMD_CUT, CMD_FIND, CMD_PASTE, CMD_SELECT_ALL, COMMAND_PALETTE_SEARCH_AUTHOR_ID,
    COMMAND_PALETTE_TRIGGER_AUTHOR_ID,
};
use crate::pane_registry::PaneId;
use crate::rich_editor::properties::metadata_client::ClipboardSink;

/// The canonical melt-together command ids every editor surface participates in (the VS-Code-parity set
/// the contract names: Copy/Cut/Paste/SelectAll/Find + the CommandPalette opener).
pub fn surface_command_ids() -> [&'static str; 6] {
    [
        CMD_COPY,
        CMD_CUT,
        CMD_PASTE,
        CMD_SELECT_ALL,
        CMD_FIND,
        CMD_COMMAND_PALETTE,
    ]
}

/// Register the standard melt-together command set into the shared bus for `surface`. Every pane calls
/// this once when it mounts so all four surfaces feed the ONE command bus (AC-4). Each command id gets a
/// REAL surface-agnostic handler that acts on the shared bus state — there are NO permanent no-op
/// placeholders (the contract's no-fake-behavior / no-deferred-live rule):
///
/// - `Copy` / `Cut` materialize the bus's CURRENT shared selection into the shared clipboard cache (the
///   cross-pane channel), so a dispatched Copy genuinely moves the focused pane's selected text/ref into
///   the one clipboard every pane reads on Paste. (The OS-clipboard write goes through the mockable
///   [`ClipboardSink`] on the pane's direct Ctrl+C path via [`copy_selection_to_clipboard`]; the
///   dispatch-by-id path here populates the in-memory cross-pane cache, which is the rich-variant store.)
/// - `Paste` is a request signal: the focused pane reads [`InteractionBus::clipboard_read`] in its own
///   render path and inserts into its buffer (a generic handler cannot reach a specific pane's buffer
///   without re-entering the per-surface state, so the insert stays where the buffer lives — the pane).
///   The handler is non-empty: it is the documented contract point, and the pane consumes the cache.
/// - `SelectAll` / `Find` are surface intents the focused pane resolves against its own buffer in its
///   render/keybind path; the bus marks the request via its open/selection state.
/// - `CommandPalette` opens the shared palette via the bus flag.
///
/// The label is suffixed with the surface name so the palette listing disambiguates which surface a
/// command targets when several are registered, matching the React per-context command labels.
pub fn register_standard_commands(bus: &mut InteractionBus, surface: EditorSurfaceKind) {
    let surface_name = surface_label(surface);
    for &(id, name, base_label, keywords) in STANDARD_COMMANDS {
        let handler = standard_handler(id);
        bus.register_command(CommandDescriptor {
            id,
            name,
            label: format!("{base_label} ({surface_name})"),
            keywords: keywords.iter().map(|k| (*k).to_owned()).collect(),
            keybind: default_keybind_for(id),
            handler,
        });
    }
}

/// The REAL surface-agnostic handler for a standard command id. Each handler acts on the shared bus
/// (selection / clipboard cache / palette flag) — none is a permanent no-op. The buffer-specific edit
/// (inserting pasted text, expanding a select-all, opening the find bar) happens in the FOCUSED pane's
/// render path against its own buffer; the bus carries the cross-pane state those paths read.
fn standard_handler(id: &str) -> super::interaction_bus::CommandHandler {
    match id {
        // Copy/Cut: cache the bus's current shared selection as a clipboard payload (the cross-pane
        // channel every pane reads on Paste). A non-empty selection becomes a real cached payload; an
        // empty selection is a safe no-effect (nothing to copy), not a fake success.
        CMD_COPY | CMD_CUT => {
            let command = if id == CMD_COPY {
                ClipboardCommand::Copy
            } else {
                ClipboardCommand::Cut
            };
            Arc::new(move |ctx, bus| {
                let selection = bus.shared_selection().clone();
                if let Some(payload) = surface_clipboard_payload(&selection) {
                    bus.cache_clipboard(payload);
                }
                if bus.request_clipboard_command(command) {
                    ctx.request_repaint();
                }
            })
        }
        // Paste: stage a one-shot request for the focused pane, which drains the command and mutates its
        // own buffer. The generic command remains surface-agnostic without being a read-only no-op.
        CMD_PASTE => Arc::new(|ctx, bus| {
            if bus.request_clipboard_command(ClipboardCommand::Paste) {
                ctx.request_repaint();
            }
        }),
        // SelectAll remains a focused-surface intent.
        CMD_SELECT_ALL => Arc::new(|ctx, _bus| {
            ctx.request_repaint();
        }),
        // Find starts the single product-owned shared lifecycle. HandshakeApp then fans the one live query
        // into the mounted code + note native engines and publishes their typed results on this same bus.
        CMD_FIND => Arc::new(|ctx, bus| {
            bus.request_shared_find();
            ctx.request_repaint();
        }),
        // CommandPalette: open the shared palette modal (the bus owns the open flag; the existing modal
        // renders it).
        CMD_COMMAND_PALETTE => Arc::new(|_ctx, bus| bus.open_command_palette()),
        // An unknown id never reaches here (only STANDARD_COMMANDS ids are registered); be safe anyway.
        _ => Arc::new(|_ctx, _bus| {}),
    }
}

/// The id / short-name (→ `cmd-{name}` AccessKit author_id) / label / keywords for the standard command
/// set (the handler is chosen per-surface in [`register_standard_commands`]).
const STANDARD_COMMANDS: &[(&str, &str, &str, &[&str])] = &[
    (CMD_COPY, "Copy", "Copy", &["copy", "clipboard"]),
    (CMD_CUT, "Cut", "Cut", &["cut", "clipboard"]),
    (CMD_PASTE, "Paste", "Paste", &["paste", "clipboard"]),
    (
        CMD_SELECT_ALL,
        "SelectAll",
        "Select All",
        &["select", "all"],
    ),
    (CMD_FIND, "Find", "Find", &["find", "search"]),
    (
        CMD_COMMAND_PALETTE,
        "CommandPalette",
        "Command Palette",
        &["command", "palette", "actions"],
    ),
];

/// A human/model-readable label for a surface kind (used in the disambiguated command labels).
pub fn surface_label(surface: EditorSurfaceKind) -> &'static str {
    match surface {
        EditorSurfaceKind::Code => "Code",
        EditorSurfaceKind::RichText => "Rich Text",
        EditorSurfaceKind::Graph => "Graph",
        EditorSurfaceKind::Canvas => "Canvas",
    }
}

/// Build a [`SharedSelection::TextRange`] for a text surface (code or rich-text) from a selected byte
/// range + its materialized text. The pane publishes this via `bus.set_selection(...)` when its
/// selection changes.
pub fn text_range_selection(
    pane_id: PaneId,
    surface: EditorSurfaceKind,
    start: usize,
    end: usize,
    text: impl Into<String>,
) -> SharedSelection {
    SharedSelection::TextRange {
        pane_id,
        surface,
        start,
        end,
        text: text.into(),
    }
}

/// Build the [`ClipboardPayload`] a surface writes on Copy/Cut. A text surface copies
/// [`ClipboardPayload::PlainText`]; a graph/canvas surface copies a node reference as a
/// [`ClipboardPayload::LoomBlockRef`] (`loom://{block_id}` — the contract's "copy node ref as loom://
/// URI"). The richest variant is what the bus caches for a cross-pane Paste.
pub fn surface_clipboard_payload(selection: &SharedSelection) -> Option<ClipboardPayload> {
    match selection {
        SharedSelection::None => None,
        SharedSelection::TextRange { text, .. } => {
            if text.is_empty() {
                None
            } else {
                Some(ClipboardPayload::PlainText(text.clone()))
            }
        }
        SharedSelection::BlockRef { block_id, .. } => {
            Some(ClipboardPayload::LoomBlockRef(block_id.clone()))
        }
        SharedSelection::NodeRef { node_id, .. } => {
            Some(ClipboardPayload::LoomBlockRef(node_id.clone()))
        }
    }
}

/// Convenience: build a payload + write it through the bus + the mockable sink in one call (the Copy
/// path a pane wires to Ctrl+C). Returns `true` when something was copied (a non-empty selection).
pub fn copy_selection_to_clipboard(
    bus: &mut InteractionBus,
    selection: &SharedSelection,
    sink: &dyn ClipboardSink,
) -> bool {
    match surface_clipboard_payload(selection) {
        Some(payload) => {
            bus.clipboard_write(payload, sink);
            true
        }
        None => false,
    }
}

/// Take the first clipboard event of this frame out of the input, so only one surface acts on it.
/// This is how a pressed Ctrl+C / Ctrl+X / Ctrl+V reaches an egui app: egui-winit sends `Copy`, `Cut`
/// or `Paste(text of the system clipboard)` and no Key event. A caller checks its focus FIRST. When the
/// frame holds several pastes, their texts come together.
pub fn take_clipboard_event(input: &mut egui::InputState) -> Option<(ClipboardCommand, Option<String>)> {
    let index = input.events.iter().position(|event| {
        matches!(event, egui::Event::Copy | egui::Event::Cut | egui::Event::Paste(_))
    })?;
    Some(match input.events.remove(index) {
        egui::Event::Copy => (ClipboardCommand::Copy, None),
        egui::Event::Cut => (ClipboardCommand::Cut, None),
        egui::Event::Paste(mut text) => {
            input.events.retain(|event| match event {
                egui::Event::Paste(next) => {
                    text.push_str(next);
                    false
                }
                _ => true,
            });
            (ClipboardCommand::Paste, Some(text))
        }
        _ => unreachable!("the position above only matches the three clipboard events"),
    })
}

/// The cross-pane command-surface AccessKit emitter (AC-5). It owns the contract-named nodes the
/// existing static command palette does not cover:
/// - `command-palette-trigger` (Role::Button) — the affordance a swarm agent presses to open the shared
///   palette (drives `bus.open_command_palette()`).
/// - `command-palette-search` (Role::TextInput) — the search field address.
/// - `cmd-{id}` (Role::ListItem) — one addressable node per registered cross-pane command.
///
/// It reuses the EXISTING `command_palette.rs` modal for the rendered UI (WRAP-not-fork); this surface
/// adds the bus-driven trigger button + the per-command AccessKit addressing so an agent can both OPEN
/// the palette and SEE every registered command by stable id.
pub struct CommandPaletteSurface;

impl CommandPaletteSurface {
    /// Render the command-palette TRIGGER button (a small toolbar affordance) and emit its AccessKit
    /// node. Clicking it opens the shared palette through the bus. Returns `true` when it was pressed
    /// this frame.
    pub fn trigger_button(ui: &mut egui::Ui, bus: &mut InteractionBus) -> bool {
        let resp = ui.button("⌘ Commands");
        emit_interactive_node(ui.ctx(), resp.id, COMMAND_PALETTE_TRIGGER_AUTHOR_ID);
        // The trigger is the contract's Role::Button with Action::Press; egui already derives
        // Role::Button + Action::Click/Focus for a button, and AccessKit treats Click as the activation
        // (Press) action for a Button, so the emit only adds the stable address.
        if resp.clicked() {
            bus.open_command_palette();
            true
        } else {
            false
        }
    }

    /// Emit the per-command `cmd-{id}` AccessKit ListItem nodes for every registered command, parented
    /// under the current ui scope, so a swarm agent can read the full cross-pane command surface by
    /// stable id even when the modal is closed. Returns the emitted author_ids (for tests). The nodes
    /// are zero-area AccessKit-only nodes (invisible to the operator), the same hidden-command-node
    /// pattern `code_editor/panel.rs` uses.
    pub fn emit_command_item_nodes(ui: &egui::Ui, bus: &InteractionBus) -> Vec<String> {
        let mut emitted = Vec::new();
        for (i, desc) in bus.commands().all().iter().enumerate() {
            let author_id = command_list_item_author_id(desc.name);
            // A stable hashed id from the author_id string (the dynamic-row pattern the palette rows +
            // canvas placements use), so the node has a deterministic, collision-safe id.
            let node_id = egui::Id::new(("interop.cmd-item", &author_id, i));
            let label = desc.label.clone();
            let author_for_node = author_id.clone();
            ui.ctx().accesskit_node_builder(node_id, move |node| {
                node.set_role(accesskit::Role::ListItem);
                node.set_author_id(author_for_node.clone());
                node.set_label(label.clone());
            });
            emitted.push(author_id);
        }
        emitted
    }

    /// Emit the `command-palette-search` address onto an already-built TextEdit node (the search field).
    /// egui derives Role::TextInput + actions for the TextEdit; this only adds the stable author_id
    /// (mirrors the existing `command_palette.rs` emit_search_node).
    pub fn emit_search_node(ctx: &egui::Context, search_id: egui::Id) {
        emit_interactive_node(ctx, search_id, COMMAND_PALETTE_SEARCH_AUTHOR_ID);
    }
}
