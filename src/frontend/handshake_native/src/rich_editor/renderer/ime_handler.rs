//! Turns egui's input-method events into the ones both editors take.

pub use handshake_rich_editor_composition::*;

pub fn composition_event(event: &egui::ImeEvent) -> Composition {
    match event {
        egui::ImeEvent::Enabled => Composition::Enabled,
        egui::ImeEvent::Preedit(text) => Composition::Preedit { text: text.clone(), cursor: None },
        egui::ImeEvent::Commit(text) if text.is_empty() => Composition::Cancel,
        egui::ImeEvent::Commit(text) => Composition::Commit(text.clone()),
        egui::ImeEvent::Disabled => Composition::Disabled,
    }
}
