//! The window for a proposal to memory: the command, the dialog and the names of its controls.
//!
//! The state is in `handshake_app_state_memory_proposals`, the calls in `handshake_backend_memory_proposals`.

use std::sync::Arc;

use handshake_app_state_memory_proposals::proposal::{MemoryClass, Proposal};
use handshake_app_state_memory_proposals::Act;
use serde_json::Value;

use crate::accessibility::emit_interactive_node;
use crate::rich_editor::save::canonical_hash::canonical_content_sha256;
use crate::theme::HsPalette;

/// AccessKit author_id for the proposal confirmation dialog root (`Role::Dialog`, modal).
pub const FEMS_PROPOSE_DIALOG_AUTHOR_ID: &str = "fems-propose-dialog";

/// AccessKit author_id for the confirm button (`Role::Button`).
pub const FEMS_PROPOSE_CONFIRM_AUTHOR_ID: &str = "fems-propose-confirm";

/// AccessKit author_id for the cancel button (`Role::Button`).
pub const FEMS_PROPOSE_CANCEL_AUTHOR_ID: &str = "fems-propose-cancel";

/// AccessKit author_id for the mounted proposal outcome (`Role::Status`). Its value is a stable
/// semicolon-delimited machine projection containing `state`, `outcome`, and correlation ids.
pub const FEMS_PROPOSE_STATUS_AUTHOR_ID: &str = "fems-propose-status";

/// AccessKit author_id for the operator approval control shown after a proposal is durably queued.
pub const FEMS_REVIEW_APPROVE_AUTHOR_ID: &str = "fems-review-approve";

/// AccessKit author_id for the operator rejection control shown after a proposal is durably queued.
pub const FEMS_REVIEW_REJECT_AUTHOR_ID: &str = "fems-review-reject";

/// AccessKit author_id for the structured terminal/pending review status.
pub const FEMS_REVIEW_STATUS_AUTHOR_ID: &str = "fems-review-status";
/// AccessKit author_id for retrying a failed canonical pending-review list refresh.
pub const FEMS_REVIEW_REFRESH_RETRY_AUTHOR_ID: &str = "fems-review-refresh-retry";

/// AccessKit author_id PREFIX for a class radio (`fems-class-{episodic|semantic|procedural}`,
/// `Role::RadioButton`). The full id is built by [`fems_class_author_id`].
pub const FEMS_CLASS_AUTHOR_PREFIX: &str = "fems-class-";

/// AccessKit author_id for the durable class-selection state (`Role::Status`). The snapshot for models does not
/// carry the selected state of a radio button, so this node names the class.
pub const FEMS_PROPOSE_CLASS_STATE_AUTHOR_ID: &str = "fems-propose-class-state";


/// Fixed AccessKit/egui `NodeId` of the proposal dialog root (`Role::Dialog`, modal). Fresh band slot 25.
pub const FEMS_PROPOSE_DIALOG_NODE_ID: u64 = 25;

/// The dispatch id of the "Propose to Memory" command registered into the WP-011 command registry
/// (`fems.propose_to_memory`; palette-driven, no keybind — does NOT steal a VS Code binding, RISK-010).
pub const FEMS_PROPOSE_COMMAND_ID: &str = "fems.propose_to_memory";

/// The operator/model-facing label for the command + dialog title.
pub const FEMS_PROPOSE_COMMAND_LABEL: &str = "Propose to Memory";
pub fn fems_class_author_id(class: MemoryClass) -> String {
    format!("{FEMS_CLASS_AUTHOR_PREFIX}{}", class.wire())
}

/// The same hash as a Loom block with this text has.
pub fn content_hash_of_selection(content: &str) -> String {
    canonical_content_sha256(&Value::String(content.to_owned()))
}

pub const PROPOSE_TO_MEMORY_COMMAND: crate::command_registry::AppCommand =
    crate::command_registry::AppCommand {
        id: FEMS_PROPOSE_COMMAND_ID,
        kind: crate::command_registry::CommandKind::App,
        label: FEMS_PROPOSE_COMMAND_LABEL,
        description: "Propose the current selection as a review-gated FEMS memory write (never a direct commit).",
        keywords: &["memory", "fems", "propose", "pillar 12", "review", "episodic", "semantic", "procedural"],
        stable_id: "hs-fems-palette-propose-to-memory",
        disabled: false,
    };

/// Draws the dialog. Nothing is stored in memory by it: it only sends a proposal for review.
pub fn show_dialog(ui: &mut egui::Ui, palette: &HsPalette, proposal: &mut Proposal) -> Option<Act> {
    let mut act = None;
    ui.vertical(|ui| {
        ui.label(egui::RichText::new(FEMS_PROPOSE_COMMAND_LABEL).color(palette.text).strong());
        ui.label(
            egui::RichText::new("Review-gated proposal — the editor never commits memory directly.")
                .color(palette.text_subtle),
        );
        ui.horizontal(|ui| {
            for class in MemoryClass::ORDER {
                let author_id = fems_class_author_id(class);
                // Without a scope of its own, a radio button can lose its node to another control of the window.
                let response =
                    ui.push_id(&author_id, |ui| ui.radio_value(&mut proposal.class, class, class.label())).inner;
                if is_pressed(ui, &response, &author_id) {
                    proposal.class = class;
                }
                let selected = proposal.class == class;
                ui.ctx().accesskit_node_builder(response.id, move |node| node.set_selected(selected));
            }
        });

        let (class, hash) = (proposal.class, &proposal.source.content_hash);
        let is = |other| class == other;
        let value = format!(
            "selected_class={0};proposal_class={0};episodic={1};semantic={2};procedural={3};content_hash={hash}",
            class.wire(),
            is(MemoryClass::Episodic),
            is(MemoryClass::Semantic),
            is(MemoryClass::Procedural)
        );
        ui.ctx().accesskit_node_builder(egui::Id::new(FEMS_PROPOSE_CLASS_STATE_AUTHOR_ID), move |node| {
            node.set_role(egui::accesskit::Role::Status);
            node.set_author_id(FEMS_PROPOSE_CLASS_STATE_AUTHOR_ID.to_owned());
            node.set_label("Propose to Memory class selection".to_owned());
            node.set_value(value);
        });

        ui.separator();
        ui.label(egui::RichText::new(start_of(&proposal.content)).color(palette.text));
        let short: String = hash.chars().take(8).collect();
        ui.label(egui::RichText::new(format!("hash {short} · {}", class.label())).color(palette.text_subtle));

        ui.separator();
        ui.horizontal(|ui| {
            for (label, author_id, choice) in [
                ("Propose", FEMS_PROPOSE_CONFIRM_AUTHOR_ID, Act::Send),
                ("Cancel", FEMS_PROPOSE_CANCEL_AUTHOR_ID, Act::Cancel),
            ] {
                let button = ui.button(label);
                if is_pressed(ui, &button, author_id) {
                    act = Some(choice);
                }
            }
        });
    });

    // SAFETY: a fixed id, unique by `accessibility::registry::DECLARED_IDENTITIES`.
    let dialog = unsafe { egui::Id::from_high_entropy_bits(FEMS_PROPOSE_DIALOG_NODE_ID) };
    ui.ctx().accesskit_node_builder(dialog, |node| {
        node.set_role(egui::accesskit::Role::Dialog);
        node.set_author_id(FEMS_PROPOSE_DIALOG_AUTHOR_ID.to_owned());
        node.set_label(FEMS_PROPOSE_COMMAND_LABEL.to_owned());
        node.set_modal();
    });
    act
}

/// By a person, or by a model that asks for the control by name.
fn is_pressed(ui: &egui::Ui, control: &egui::Response, author_id: &str) -> bool {
    emit_interactive_node(ui.ctx(), control.id, author_id);
    ui.ctx().accesskit_node_builder(control.id, |node| node.clear_disabled());
    let click = egui::accesskit::Action::Click;
    control.clicked() || ui.input(|input| input.accesskit_action_requests(control.id, click).next().is_some())
}

fn start_of(content: &str) -> String {
    const MOST: usize = 200;
    match content.char_indices().nth(MOST) {
        Some((end, _)) => format!("{}…", &content[..end]),
        None => content.to_owned(),
    }
}

/// The command that a menu, a model or another window uses. It notes what is selected; the app opens the dialog.
pub fn register_propose_to_memory_command(bus: &mut crate::interop::InteractionBus) {
    bus.register_command(crate::interop::CommandDescriptor {
        id: FEMS_PROPOSE_COMMAND_ID,
        name: "ProposeToMemory",
        label: FEMS_PROPOSE_COMMAND_LABEL.to_owned(),
        keywords: ["memory", "fems", "propose", "review"].map(str::to_owned).to_vec(),
        keybind: None,
        handler: Arc::new(|ctx: &egui::Context, bus: &mut crate::interop::InteractionBus| {
            bus.request_memory_proposal();
            ctx.request_repaint();
        }),
    });
}
