//! What the Kumihimo checks of the gate share.

#![allow(dead_code)] // Each test target uses a part.

use handshake_shell_gate::kumihimo_frame::FrameSlot;
use handshake_vulkan_renderer::{Extent, MAX_WAIT};
use kumihimo_ui::gallery::Scene;
use kumihimo_ui::geom::{Rect, Scale};
use kumihimo_ui::text::{BoxText, Text};
use kumihimo_ui::tokens::Theme;
use kumihimo_ui::tree::{Interaction, Panel};

// Keep the same bounded cleanup on an early test failure. A refused drain still keeps the slot.
pub struct DrainOnExit(pub &'static FrameSlot);

impl Drop for DrainOnExit {
    fn drop(&mut self) {
        if let Err(error) = self.0.drain(MAX_WAIT) {
            eprintln!("Kumihimo pass still held at exit: {error}");
        }
    }
}

pub fn largest_difference(a: &[u8], b: &[u8]) -> u8 {
    assert_eq!(a.len(), b.len());
    a.iter()
        .zip(b)
        .map(|(a, b)| a.abs_diff(*b))
        .max()
        .expect("texels")
}

pub fn panel(scene: Scene, size: Extent) -> (Panel, Text, Scale) {
    let scale = Scale::new(1.0).unwrap();
    let mut text = Text::new(Box::new(BoxText));
    let mut panel = Panel::default();
    let viewport = Rect::xywh(0.0, 0.0, size.width as f32, size.height as f32);
    panel.update(1, &Interaction::default(), viewport, scale, Theme::Dark, &mut text,
        |builder| scene.build(builder)).expect("build gallery scene");
    (panel, text, scale)
}
