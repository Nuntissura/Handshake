//! Copy, cut and paste between the editors and the system clipboard.

use super::*;

impl HandshakeApp {
    pub(super) fn dispatch_clipboard_editor_command(
        &mut self,
        ctx: &egui::Context,
        pane_id: &PaneId,
        command_id: &str,
    ) -> bool {
        use crate::command_registry as cr;
        match (self.editor_target_for_pane(pane_id), command_id) {
            (Some(ActiveEditorTarget::Code), cr::CMD_EDITOR_EDIT_COPY) => {
                self.copy_code_selection_to_bus(ctx, pane_id, false)
            }
            (Some(ActiveEditorTarget::Code), cr::CMD_EDITOR_EDIT_CUT) => {
                self.copy_code_selection_to_bus(ctx, pane_id, true)
            }
            (Some(ActiveEditorTarget::Rich), cr::CMD_EDITOR_EDIT_COPY) => {
                self.copy_rich_selection_to_bus(ctx, pane_id, false)
            }
            (Some(ActiveEditorTarget::Rich), cr::CMD_EDITOR_EDIT_CUT) => {
                self.copy_rich_selection_to_bus(ctx, pane_id, true)
            }
            (Some(_), cr::CMD_EDITOR_EDIT_PASTE) => self.request_system_paste(ctx, pane_id),
            _ => false,
        }
    }

    /// EDIT > Paste and the palette Paste. An app may only read the system clipboard through the window,
    /// which answers with a `Paste` event in the next frame, so the pane that asked is remembered and
    /// [`Self::apply_requested_system_paste`] completes the paste.
    pub(super) fn request_system_paste(&mut self, ctx: &egui::Context, pane_id: &PaneId) -> bool {
        let asked: PastePending = (Some(pane_id.clone()), ctx.cumulative_frame_nr());
        ctx.data_mut(|data| data.insert_temp(paste_pending_id(), asked));
        ctx.send_viewport_cmd(egui::ViewportCommand::RequestPaste);
        ctx.request_repaint();
        true
    }

    /// Complete a paste asked for in an earlier frame, unless the operator has gone to another editor
    /// pane in between. Without a real window nobody answers the request (headless runs); the clip
    /// copied inside Handshake is then the clipboard.
    pub(super) fn apply_requested_system_paste(&mut self, ctx: &egui::Context) {
        let pending = ctx.data(|data| data.get_temp::<PastePending>(paste_pending_id()));
        let Some((asked_by, _)) = pending.filter(|(_, frame)| *frame < ctx.cumulative_frame_nr())
        else {
            return;
        };
        ctx.data_mut(|data| data.remove::<PastePending>(paste_pending_id()));
        let text = ctx.input_mut(|input| {
            let index = input.events.iter().position(|event| matches!(event, egui::Event::Paste(_)))?;
            match input.events.remove(index) {
                egui::Event::Paste(text) => Some(text),
                _ => None,
            }
        });
        let has_window = ctx.input(|input| input.viewport().native_pixels_per_point.is_some());
        if text.is_none() && has_window {
            return; // the system clipboard is empty or holds no text
        }
        if self.clipboard_pane(ctx) == asked_by {
            self.paste_into_clipboard_target(ctx, text.as_deref());
        }
    }

    /// Paste into the editor that holds the caret; `system_text` is what the system clipboard holds, when
    /// that is known.
    pub(super) fn paste_into_clipboard_target(&mut self, ctx: &egui::Context, system_text: Option<&str>) {
        let Some(pane_id) = self.clipboard_pane(ctx) else {
            return;
        };
        let pasted = match self.editor_target_for_pane(&pane_id) {
            Some(ActiveEditorTarget::Code) => self.paste_bus_into_code(ctx, &pane_id, system_text),
            Some(ActiveEditorTarget::Rich) => self.paste_bus_into_rich(ctx, &pane_id, system_text),
            None => false,
        };
        if pasted {
            ctx.request_repaint();
        }
    }

    pub(super) fn copy_code_selection_to_bus(
        &mut self,
        ctx: &egui::Context,
        pane_id: &PaneId,
        cut: bool,
    ) -> bool {
        let panel = self.code_panel_in(Some(pane_id)).1;
        let sink = crate::rich_editor::properties::metadata_client::EguiClipboard::new(ctx.clone());
        let bus = crate::interop::InteractionBus::get_or_init(ctx);
        let copied = crate::interop::InteractionBus::with_try_lock(&bus, |b| {
            crate::code_editor::interop_adapter::register(b);
            crate::code_editor::interop_adapter::copy_to_bus(b, &panel, pane_id.clone(), &sink)
        })
        .unwrap_or(false);
        if !copied || !cut {
            return copied;
        }

        panel.run_command(handshake_code_editor_typing::Command::Cut);
        copied
    }

    pub(super) fn paste_bus_into_code(
        &mut self,
        ctx: &egui::Context,
        pane_id: &PaneId,
        system_text: Option<&str>,
    ) -> bool {
        let panel = self.code_panel_in(Some(pane_id)).1;
        let bus = crate::interop::InteractionBus::get_or_init(ctx);
        crate::interop::InteractionBus::with_try_lock(
            &bus, crate::code_editor::interop_adapter::register);
        crate::interop::InteractionBus::text_to_paste(&bus, system_text)
            .is_some_and(|text| panel.paste(&text) > 0)
    }

    pub(super) fn copy_rich_selection_to_bus(
        &mut self,
        ctx: &egui::Context,
        pane_id: &PaneId,
        cut: bool,
    ) -> bool {
        let view = self.note_view_in(pane_id);
        if cut && !self.note_takes_edits(view.clone()) {
            return false;
        }
        let text = {
            let rich_state = self.rich_state_of(view.clone());
            let Ok(state) = rich_state.lock() else {
                return false;
            };
            state.selected_text().map(|(_, _, _, text)| text)
        };
        let Some(text) = text else {
            return false;
        };
        let sink = crate::rich_editor::properties::metadata_client::EguiClipboard::new(ctx.clone());
        let bus = crate::interop::InteractionBus::get_or_init(ctx);
        let copied = crate::interop::InteractionBus::with_try_lock(&bus, |b| {
            crate::rich_editor::interop_adapter::register(b);
            crate::rich_editor::interop_adapter::copy_text_to_bus(b, &text, &sink)
        })
        .unwrap_or(false);
        if copied && cut {
            let rich_state = self.rich_state_of(view);
            if let Ok(mut state) = rich_state.lock() {
                let _ = state.delete_selection_for_host();
            };
        }
        copied
    }

    pub(super) fn paste_bus_into_rich(
        &mut self,
        ctx: &egui::Context,
        pane_id: &PaneId,
        system_text: Option<&str>,
    ) -> bool {
        let view = self.note_view_in(pane_id);
        if !self.note_takes_edits(view.clone()) {
            return false;
        }
        let bus = crate::interop::InteractionBus::get_or_init(ctx);
        crate::interop::InteractionBus::with_try_lock(
            &bus, crate::rich_editor::interop_adapter::register);
        let Some(text) = crate::interop::InteractionBus::text_to_paste(&bus, system_text) else {
            return false;
        };
        let rich_state = self.rich_state_of(view);
        let Ok(mut state) = rich_state.lock() else {
            return false;
        };
        crate::rich_editor::interop_adapter::paste_into_rich_state(&mut state, &text)
    }
}
