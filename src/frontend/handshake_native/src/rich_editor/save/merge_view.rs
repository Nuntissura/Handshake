//! Joins the two versions of a note after a save conflict: per difference the person takes one text or both.

use std::sync::{Mutex, Weak};

use handshake_code_editor_view_model::two_versions::{Part, TwoVersions};
use handshake_diff_merge::MergeChoice;
use serde_json::Value;

use crate::code_editor::DiffEditorPanel;
use crate::rich_editor::document_model::{doc_json, node::BlockNode};
use crate::rich_editor::renderer::rich_editor_widget::RichEditorState;
use crate::theme::HsPalette;

/// Puts the joined text into the note.
pub const MERGE_SAVE_AUTHOR_ID: &str = "diff-merge-save";
/// Says what is still to be chosen, or why nothing was saved.
pub const MERGE_STATUS_AUTHOR_ID: &str = "diff-merge-status";

pub struct NoteMergeView {
    /// Gone when the note is closed or another account signs in.
    note: Weak<Mutex<RichEditorState>>,
    stored: Value,
    local: Value,
    merge: TwoVersions<BlockNode>,
    problem: Option<String>,
}

fn blocks(content: &Value) -> Result<Vec<BlockNode>, String> {
    let document = doc_json::from_json_value(content).map_err(|error| error.to_string())?;
    Ok(document.children.iter().filter_map(|child| child.as_block().cloned()).collect())
}

fn text(blocks: &[BlockNode]) -> String {
    super::export::export_markdown(&BlockNode::doc(blocks.to_vec())).trim_end().to_owned()
}

fn named(ui: &egui::Ui, response: &egui::Response, author: String) {
    ui.ctx().accesskit_node_builder(response.id, move |node| node.set_author_id(author));
}

impl NoteMergeView {
    /// Fails when one of the two versions cannot be read as a note.
    pub fn new(note: Weak<Mutex<RichEditorState>>, stored: Value, local: Value) -> Result<Self, String> {
        let merge = TwoVersions::new(blocks(&stored)?, blocks(&local)?, |block| {
            doc_json::to_content_json_value(&BlockNode::doc(vec![block.clone()])).to_string()
        });
        Ok(Self { note, stored, local, merge, problem: None })
    }

    /// Returns what to say in place of the merge, once it has ended.
    pub fn show(&mut self, ui: &mut egui::Ui, palette: &HsPalette) -> Option<&'static str> {
        let Some(note) = self.note.upgrade() else { return Some("The note of this merge is closed.") };
        let current = {
            let note = note.lock().unwrap_or_else(|error| error.into_inner());
            let same = note.conflict_versions() == Some((&self.stored, &self.local));
            if !same && self.problem.is_none() {
                return Some("This conflict is settled. Nothing is left to merge.");
            }
            same && note.server_version_needed() == (false, false)
        };
        ui.label(egui::RichText::new("Two versions of one note").strong());
        ui.add(egui::Label::new("Choose for each difference. Local is your version, Remote the one on the server.").wrap());
        let open = self.merge.open();
        let mut save = false;
        ui.horizontal_wrapped(|ui| {
            let button = ui.add_enabled(current && open == 0, egui::Button::new("Save the merged note"));
            named(ui, &button, MERGE_SAVE_AUTHOR_ID.to_owned());
            save = button.clicked();
            let (line, color) = match (&self.problem, current, open) {
                (Some(problem), ..) => (problem.clone(), palette.error_text),
                (None, false, _) => (
                    "You typed on in the note. Press Read current server document there, then open the merge again.".to_owned(),
                    palette.error_text,
                ),
                (None, true, 0) => ("Every difference has a choice.".to_owned(), palette.text_subtle),
                (None, true, 1) => ("1 difference still needs a choice.".to_owned(), palette.text_subtle),
                (None, true, open) => (format!("{open} differences still need a choice."), palette.text_subtle),
            };
            let label = ui.add(egui::Label::new(egui::RichText::new(line).color(color)).wrap());
            named(ui, &label, MERGE_STATUS_AUTHOR_ID.to_owned());
        });
        ui.separator();
        let mut chosen_now = None;
        egui::ScrollArea::vertical().id_salt("note-merge").auto_shrink([false, false]).show(ui, |ui| {
            let mut number = 0;
            for (place, part) in self.merge.parts().iter().enumerate() {
                let (stored, local, chosen) = match part {
                    Part::Same(local) => {
                        ui.add(egui::Label::new(text(self.merge.local(local))).wrap());
                        continue;
                    }
                    Part::Differs { stored, local, chosen } => (stored, local, *chosen),
                };
                let (yours, servers) = (text(self.merge.local(local)), text(self.merge.stored(stored)));
                egui::Frame::group(ui.style()).fill(palette.surface).show(ui, |ui| {
                    ui.columns(2, |sides| {
                        for (side, head, body, all) in [
                            (0, "Local (yours)", &yours, local.len()),
                            (1, "Remote (server)", &servers, stored.len()),
                        ] {
                            let side = &mut sides[side];
                            side.label(egui::RichText::new(head).strong());
                            let empty = if all == 0 { "(not in this version)" } else { "(no text)" };
                            side.add(egui::Label::new(if body.is_empty() { empty } else { body.as_str() }).wrap());
                        }
                    });
                    if yours == servers {
                        ui.colored_label(palette.text_subtle, "The texts are the same; what differs is not visible in them.");
                    }
                    ui.horizontal_wrapped(|ui| {
                        for (choice, label, author) in [
                            (MergeChoice::Local, "Accept Local", DiffEditorPanel::accept_local_author_id(number)),
                            (MergeChoice::Remote, "Accept Remote", DiffEditorPanel::accept_remote_author_id(number)),
                            (MergeChoice::Both, "Accept Both", DiffEditorPanel::accept_both_author_id(number)),
                        ] {
                            let button = ui.add(egui::Button::new(label).selected(chosen == Some(choice)));
                            named(ui, &button, author);
                            if button.clicked() {
                                chosen_now = Some((place, choice));
                            }
                        }
                    });
                });
                number += 1;
            }
        });
        if let Some((place, choice)) = chosen_now {
            self.merge.choose(place, choice);
            ui.ctx().request_repaint();
        }
        if !save {
            return None;
        }
        let merged = self.merge.merged()?;
        let mut note = note.lock().unwrap_or_else(|error| error.into_inner());
        match note.save_merge((&self.stored, &self.local), merged) {
            Ok(()) => {
                ui.ctx().request_repaint();
                Some("The merged text is in the note. Its tab shows whether it is saved.")
            }
            Err(problem) => {
                self.problem = Some(problem);
                None
            }
        }
    }
}
