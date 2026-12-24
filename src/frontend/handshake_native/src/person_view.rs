//! What a person set in the window apart from its layout: which notes are read and which written, widths of
//! side panels, which sections are open, where popped-out windows were, what the chats use.
//! It is held in egui's memory, which every sign-in empties, and in the stored layout of that person and
//! workspace, which brings it back.

use crate::operator_chat_pane::OperatorChatLaunchSelection;
use crate::popout_window::PopOutGeometry;
use crate::rich_editor::reading_mode::{reading_mode_store, write_reading_mode_store, ViewMode};
use handshake_layout_snapshot::{ChatChoice, ViewState};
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
        view.window_places.extend(stored.window_places.clone());
        view.chats.extend(stored.chats.clone());
        view.switches.extend(stored.switches.clone());
        view.numbers.extend(stored.numbers.clone());
        view.texts.extend(stored.texts.clone());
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
    kept_section(ctx, section).unwrap_or(default)
}

/// How a section was left, if it was opened or closed by hand.
pub fn kept_section(ctx: &egui::Context, section: &str) -> Option<bool> {
    change(ctx, |view| view.sections_open.get(section).copied())
}

pub fn keep_section(ctx: &egui::Context, section: &str, open: bool) {
    change(ctx, |view| keep(&mut view.sections_open, section, open));
}

/// How an option of a panel was left, if the person set it.
pub fn kept_switch(ctx: &egui::Context, name: &str) -> Option<bool> {
    change(ctx, |view| view.switches.get(name).copied())
}

pub fn keep_switch(ctx: &egui::Context, name: &str, on: bool) {
    change(ctx, |view| keep(&mut view.switches, name, on));
}

pub fn kept_number(ctx: &egui::Context, name: &str) -> Option<i64> {
    change(ctx, |view| view.numbers.get(name).copied())
}

pub fn keep_number(ctx: &egui::Context, name: &str, value: i64) {
    change(ctx, |view| keep(&mut view.numbers, name, value));
}

pub fn forget_number(ctx: &egui::Context, name: &str) {
    change(ctx, |view| view.numbers.remove(name));
}

pub fn kept_text(ctx: &egui::Context, name: &str) -> Option<String> {
    change(ctx, |view| view.texts.get(name).cloned())
}

pub fn keep_text(ctx: &egui::Context, name: &str, text: &str) {
    change(ctx, |view| keep(&mut view.texts, name, text.to_owned()));
}

pub fn window_place(ctx: &egui::Context, pane: &str) -> Option<PopOutGeometry> {
    change(ctx, |view| view.window_places.get(pane).copied()).map(|[left, top, width, height]| PopOutGeometry {
        pos: egui::pos2(left as f32, top as f32),
        size: egui::vec2(width as f32, height as f32),
    })
}

pub fn keep_window_place(ctx: &egui::Context, pane: &str, place: PopOutGeometry) {
    let place = [place.pos.x, place.pos.y, place.size.x, place.size.y].map(|value| value.round() as i32);
    change(ctx, |view| keep(&mut view.window_places, pane, place));
}

/// What is kept for a chat; empty when nothing was chosen in it.
pub fn chat(ctx: &egui::Context, chat: &str) -> ChatChoice {
    change(ctx, |view| view.chats.get(chat).cloned().unwrap_or_default())
}

/// The model of a kept choice and the name it was chosen under.
pub fn chat_model(choice: &ChatChoice) -> Option<(OperatorChatLaunchSelection, String)> {
    serde_json::from_str(&choice.model).ok()
}

/// The answer is what is kept for the chat now.
pub fn keep_chat_model(
    ctx: &egui::Context,
    chat: &str,
    model: &OperatorChatLaunchSelection,
    label: &str,
) -> ChatChoice {
    let model = serde_json::to_string(&(model, label)).unwrap_or_default();
    change(ctx, |view| {
        let kept = view.chats.entry(chat.to_owned()).or_default();
        kept.model = model;
        kept.clone()
    })
}

/// The answer is what is kept for the chat now.
pub fn keep_chat_folder(ctx: &egui::Context, chat: &str, folder: &str) -> ChatChoice {
    change(ctx, |view| {
        let kept = view.chats.entry(chat.to_owned()).or_default();
        kept.folder = folder.to_owned();
        kept.clone()
    })
}
