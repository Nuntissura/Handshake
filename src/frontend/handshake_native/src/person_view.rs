//! What a person set in the window apart from its layout: which notes are read and which written, widths of
//! side panels, which sections are open. It is held in egui's memory, which every sign-in empties, and in the
//! stored layout of that person and workspace, which brings it back.

use crate::rich_editor::reading_mode::{reading_mode_store, write_reading_mode_store, ViewMode};
use handshake_layout_snapshot::ViewState;
use std::collections::BTreeMap;

/// More entries than this are not kept: the stored layout has a size limit.
const ENTRIES_KEPT: usize = 1000;

fn memory_id() -> egui::Id {
    egui::Id::new("hsk.person-view")
}

pub fn current(ctx: &egui::Context) -> ViewState {
    ctx.data_mut(|data| data.get_temp_mut_or_default::<ViewState>(memory_id()).clone())
}

fn change<R>(ctx: &egui::Context, edit: impl FnOnce(&mut ViewState) -> R) -> R {
    ctx.data_mut(|data| edit(data.get_temp_mut_or_default::<ViewState>(memory_id())))
}

fn keep<V>(entries: &mut BTreeMap<String, V>, name: &str, value: V) {
    entries.insert(name.to_owned(), value);
    while entries.len() > ENTRIES_KEPT {
        let Some(other) = entries.keys().find(|key| key.as_str() != name).cloned() else { break };
        entries.remove(&other);
    }
}

/// Forget everything, when another workspace's layout takes over.
pub fn clear(ctx: &egui::Context) {
    change(ctx, |view| *view = ViewState::default());
}

/// Put back what the stored layout holds. What is not in it stays as it is.
pub fn restore(ctx: &egui::Context, stored: &ViewState) {
    let mut modes = reading_mode_store(ctx);
    for (note, reading) in &stored.reading_views {
        modes.set(note, if *reading { ViewMode::Reading } else { ViewMode::Edit });
    }
    write_reading_mode_store(ctx, &modes);
    // A panel that was shown already takes the stored width only without the width it remembers.
    for panel in stored.panel_widths.keys() {
        forget_shown_width(ctx, panel);
    }
    change(ctx, |view| {
        view.reading_views.extend(stored.reading_views.clone());
        view.panel_widths.extend(stored.panel_widths.clone());
        view.sections_open.extend(stored.sections_open.clone());
    });
}

pub fn keep_reading_view(ctx: &egui::Context, note: &str, reading: bool) {
    change(ctx, |view| keep(&mut view.reading_views, note, reading));
}

/// A new note got its document.
pub fn rename_reading_view(ctx: &egui::Context, from: &str, to: &str) {
    change(ctx, |view| {
        if let Some(reading) = view.reading_views.remove(from) {
            keep(&mut view.reading_views, to, reading);
        }
    });
}

/// Forget the width egui remembers for a panel, so that it starts from its default again.
pub fn forget_shown_width(ctx: &egui::Context, panel: &str) {
    ctx.data_mut(|data| data.remove::<egui::containers::panel::PanelState>(egui::Id::new(panel)));
}

/// The width a panel starts with.
pub fn panel_width(ctx: &egui::Context, panel: &str, default: f32) -> f32 {
    change(ctx, |view| view.panel_widths.get(panel).map_or(default, |width| f32::from(*width)))
}

/// Note the width a panel has now. A panel that was never resized is not listed.
pub fn keep_panel_width(ctx: &egui::Context, panel: &str, width: f32, default: f32) {
    let width = width.round();
    change(ctx, |view| {
        if view.panel_widths.contains_key(panel) || (width - default).abs() >= 1.0 {
            keep(&mut view.panel_widths, panel, width as u16);
        }
    });
}

/// Whether a section starts open.
pub fn section_open(ctx: &egui::Context, section: &str, default: bool) -> bool {
    change(ctx, |view| view.sections_open.get(section).copied().unwrap_or(default))
}

pub fn keep_section(ctx: &egui::Context, section: &str, open: bool) {
    change(ctx, |view| keep(&mut view.sections_open, section, open));
}
