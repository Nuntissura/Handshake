//! All shown parts as one frame, within the memory that the window has.

use std::time::Duration;

use handshake_shell_part::PartFrame;
use handshake_vulkan_renderer::RecordAborted;
use handshake_window_painter::PreparedFrame;
use kumihimo_ui::display::{DisplayList, IconId, ImageId, Prim};
use kumihimo_ui::geom::{Point, Rect, Scale};
use kumihimo_ui::icons::IconSet;
use kumihimo_ui::paint::{IconMask, ImageRef, Resources};
use kumihimo_ui::tokens::{ColorToken, TextToken};
use kumihimo_vulkan::prepare::{prepare_frame, FrameCaps};
use kumihimo_vulkan::UiLimits;

use crate::state::{Slot, State, FOOT};

/// A picture's number is the part's own in the low bits and the part in the high ones.
const PICTURE: u32 = 24;
/// Memory of the window's claim that is left alone: what the driver rounds up.
const SPARE: u64 = 24 << 20;
const INSTANCES: u64 = 16 << 20;
const TOO_MUCH: &str = "This part shows more than fits in the window's graphics memory. Close something in it.";

struct Pictures<'a> {
    icons: &'a mut IconSet,
    slots: &'a [Slot],
}

impl Resources for Pictures<'_> {
    fn icon(&mut self, icon: IconId, px: u32) -> Option<IconMask> {
        self.icons.icon(icon, px)
    }

    fn image(&self, image: ImageId) -> Option<ImageRef<'_>> {
        let slot = self.slots.get((image.0 >> PICTURE) as usize)?;
        slot.part.image(ImageId(image.0 & ((1 << PICTURE) - 1)))
    }
}

/// What a frame may take: the picture itself, and everything else twice, once to send it and once on the card.
fn allowance(reserved: u64, (width, height): (u32, u32)) -> FrameCaps {
    let target = u64::from(width) * u64::from(height) * 4;
    let rest = reserved.saturating_sub(target + INSTANCES + SPARE) / 2;
    let rest = usize::try_from(rest).unwrap_or(usize::MAX);
    let all = FrameCaps::default();
    FrameCaps {
        max_upload_bytes: rest.min(all.max_upload_bytes),
        max_instance_bytes: INSTANCES as usize,
        max_image_bytes: rest.min(all.max_image_bytes),
        max_page_bytes: rest.min(all.max_page_bytes),
        ..all
    }
}

impl State {
    /// Draw every shown part into a frame of `extent` pixels.
    pub(crate) fn frame(&mut self, reserved: u64, extent: (u32, u32)) -> Result<(PreparedFrame, [u8; 4]), RecordAborted> {
        let scale = Scale::new(self.scale as f32).unwrap_or(Scale::ONE);
        self.lay_out((extent.0 as f32 / scale.get(), extent.1 as f32 / scale.get()));
        let ground = self.design.color(ColorToken::SurfacePanel);
        let mut lists = Vec::new();
        for part in self.shown() {
            lists.push(self.part_list(part, scale));
            let slot = &self.slots[part];
            if slot.place.is_corner() && (slot.part.height() - slot.area.h()).abs() > 0.5 {
                // It knows its height once it was drawn.
                self.todo.again = Some(Duration::ZERO);
            }
        }
        let around = self.around();
        let caps = allowance(reserved, extent);
        let all: Vec<&DisplayList> = lists.iter().chain([&around]).collect();
        let frame = match self.prepared(extent, &all, scale, caps) {
            Some(frame) => frame,
            None => {
                // One part is too much: the others are shown, and in its place it is said.
                let mut kept: Vec<DisplayList> = Vec::new();
                for (list, part) in lists.into_iter().zip(self.shown()) {
                    kept.push(list);
                    let all: Vec<&DisplayList> = kept.iter().chain([&around]).collect();
                    if self.prepared(extent, &all, scale, caps).is_none() {
                        kept.pop();
                        kept.push(self.too_much(part));
                    }
                }
                let all: Vec<&DisplayList> = kept.iter().chain([&around]).collect();
                self.prepared(extent, &all, scale, caps).ok_or(RecordAborted)?
            }
        };
        self.drawn = true;
        Ok((frame, [ground.r, ground.g, ground.b, 255]))
    }

    fn prepared(&mut self, extent: (u32, u32), lists: &[&DisplayList], scale: Scale, caps: FrameCaps) -> Option<PreparedFrame> {
        let mut pictures = Pictures { icons: &mut self.icons, slots: &self.slots };
        prepare_frame(extent, lists, scale, &mut self.text, &mut pictures, UiLimits::default(), caps, false).ok()
    }

    /// What a part draws, moved to its place and cut off at its edges.
    fn part_list(&mut self, part: usize, scale: Scale) -> DisplayList {
        let slot = &mut self.slots[part];
        let area = slot.area;
        let mut own = DisplayList::default();
        let mut frame = PartFrame {
            size: (area.w(), area.h()),
            scale,
            design: self.design,
            text: &mut self.text,
            list: &mut own,
            focused: self.keyboard && self.focus == part,
            motion: self.keeper.motion(),
            again: None,
        };
        slot.part.draw(&mut frame);
        if let Some(after) = frame.again {
            self.todo.again = Some(self.todo.again.map_or(after, |before| before.min(after)));
        }
        let mut list = DisplayList::default();
        if self.above == Some(part) || self.slots[part].place.is_corner() {
            let color = self.design.color(ColorToken::SurfaceRaised);
            let mut shade = self.design.color(ColorToken::SurfaceFrame);
            shade.a = 160;
            list.push(Prim::Shadow { rect: area, radius: 6.0, offset_y: 4.0, blur: 16.0, color: shade });
            list.push(Prim::Rect { rect: area, color });
        }
        list.push(Prim::PushScissor(area));
        let mut open = 0u32;
        for item in &own.items {
            match item {
                Prim::PushScissor(_) => open += 1,
                // It ends only what it began.
                Prim::PopScissor if open == 0 => continue,
                Prim::PopScissor => open -= 1,
                _ => {}
            }
            let mut item = item.translated(area.x0, area.y0);
            if let Prim::Image { image, .. } = &mut item {
                image.0 = (image.0 & ((1 << PICTURE) - 1)) | (part as u32) << PICTURE;
            }
            list.push(item);
        }
        for _ in 0..=open {
            list.push(Prim::PopScissor);
        }
        list
    }

    /// The divider, and the line above the part that has the keyboard.
    fn around(&mut self) -> DisplayList {
        let mut list = DisplayList::default();
        if let (Some(x), None) = (self.divider(), self.above) {
            let seam = self.design.color(ColorToken::EdgeSeam);
            list.push(Prim::Rect { rect: Rect::new(x, self.top(), x + 1.0, self.size.1 - FOOT), color: seam });
            let area = self.slots[self.focus].area;
            let color = self.design.color(ColorToken::AccentBase);
            list.push(Prim::Rect { rect: Rect::new(area.x0, self.top(), area.x1, area.y0), color });
        }
        let foot = Rect::new(0.0, (self.size.1 - FOOT).max(0.0), self.size.0, self.size.1);
        list.push(Prim::Rect { rect: foot, color: self.design.color(ColorToken::SurfaceFrame) });
        let text = self.text.ellipsize(&self.foot, TextToken::Body, 0, (foot.w() - 24.0).max(0.0));
        if let Ok(line) = self.text.shape(&text, TextToken::Body, 0) {
            let (origin, color) = (Point::new(12.0, foot.y0 + 16.0), self.design.color(ColorToken::TextPrimary));
            list.push(Prim::Glyphs { origin, token: TextToken::Body, glyphs: line.glyphs, color });
        }
        if let Some(line) = self.keys_of.said.as_ref().and_then(|said| self.text.shape(said, TextToken::Body, 0).ok()) {
            let (width, height) = (line.width + 24.0, 32.0);
            let rect = Rect::xywh(((self.size.0 - width) / 2.0).round().max(0.0), self.size.1 - FOOT - height - 16.0, width, height);
            list.push(Prim::Rect { rect, color: self.design.color(ColorToken::SurfaceRaised) });
            let (origin, color) = (Point::new(rect.x0 + 12.0, rect.y0 + 21.0), self.design.color(ColorToken::TextPrimary));
            list.push(Prim::Glyphs { origin, token: TextToken::Body, glyphs: line.glyphs, color });
        }
        self.draw_menus(&mut list);
        list
    }

    fn too_much(&mut self, part: usize) -> DisplayList {
        let area = self.slots[part].area;
        let mut list = DisplayList::default();
        let text = self.text.ellipsize(TOO_MUCH, TextToken::Body, 0, area.w() - 32.0);
        if let Ok(line) = self.text.shape(&text, TextToken::Body, 0) {
            let color = self.design.color(ColorToken::TextPrimary);
            let origin = Point::new(area.x0 + 16.0, area.y0 + 28.0);
            list.push(Prim::Glyphs { origin, token: TextToken::Body, glyphs: line.glyphs, color });
        }
        list
    }
}
