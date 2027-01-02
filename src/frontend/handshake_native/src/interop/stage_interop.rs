//! The command "Embed Stage Capture" on the shared command bus. What it does is in `app/stage.rs`.

fn embed_stage_capture_descriptor() -> crate::interop::CommandDescriptor {
    crate::interop::CommandDescriptor {
        id: crate::interop::CMD_EMBED_STAGE_CAPTURE,
        name: "EmbedStageCapture",
        label: "Embed Stage Capture".to_owned(),
        keywords: vec![
            "embed".to_owned(),
            "stage".to_owned(),
            "capture".to_owned(),
            "provenance".to_owned(),
        ],
        keybind: None,
        handler: std::sync::Arc::new(
            |ctx: &egui::Context, _bus: &mut crate::interop::InteractionBus| {
                ctx.request_repaint();
            },
        ),
    }
}

pub fn register_embed_stage_capture_command(bus: &mut crate::interop::InteractionBus) {
    bus.register_command(embed_stage_capture_descriptor());
}
