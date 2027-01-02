//! A picture: as large as there is room, or larger with the wheel and Ctrl, and then moved with the pointer.

use std::path::Path;

use handshake_media_files::{PictureFile, Wake};
use handshake_shell_part::{PartAction, PartFrame, PartInput, PartTree};
use handshake_shell_window::PointerButton;
use kumihimo_ui::controls::Key;
use kumihimo_ui::display::{ImageId, Prim};
use kumihimo_ui::geom::{Point, Rect};
use kumihimo_ui::paint::ImageRef;
use kumihimo_ui::tokens::ColorToken;

use super::shown::Shown;
use super::strip::{Did, Item, Strip};
use super::{message, name_node, STRIP};

const OUT: &str = "text.view.smaller";
const IN: &str = "text.view.larger";
const OWN: &str = "text.view.own-size";
const FIT: &str = "text.view.fit";
const ABOUT: &str = "text.view.about";

const STEP: f32 = 1.25;
const SMALLEST: f32 = 0.02;
const LARGEST: f32 = 64.0;

pub(crate) struct PictureView {
    file: PictureFile,
    shown: Shown,
    strip: Strip,
    /// Pixels of the screen for one of the picture; `None`: as large as there is room, and never larger than it is.
    zoom: Option<f32>,
    /// How far the middle of the picture is from the middle of the room.
    moved: (f32, f32),
    dragged: Option<Point>,
    area: Rect,
    scale: f32,
}

impl PictureView {
    pub fn open(path: &Path, wake: Wake) -> Self {
        Self {
            file: PictureFile::open(path, wake),
            shown: Shown::default(),
            strip: Strip::default(),
            zoom: None,
            moved: (0.0, 0.0),
            dragged: None,
            area: Rect::default(),
            scale: 1.0,
        }
    }

    fn fitting(&self, own: (u32, u32)) -> f32 {
        let wide = self.area.w() * self.scale / own.0 as f32;
        let high = self.area.h() * self.scale / own.1 as f32;
        wide.min(high).min(1.0)
    }

    fn zoom(&self, own: (u32, u32)) -> f32 {
        self.zoom.unwrap_or_else(|| self.fitting(own))
    }

    pub fn draw(&mut self, area: Rect, name: &str, frame: &mut PartFrame<'_>) {
        let foot = (area.y1 - STRIP).max(area.y0);
        self.area = Rect::new(area.x0, area.y0, area.x1, foot);
        self.scale = frame.scale.get();
        let own = match self.file.own() {
            None => {
                message("Opening the picture", self.area, frame);
                None
            }
            Some(Err(why)) => {
                message(&format!("{name} cannot be shown. {why}"), self.area, frame);
                None
            }
            Some(Ok(own)) => Some(own),
        };
        let mut items = vec![
            Item::Button(OUT, "Smaller".to_owned()),
            Item::Button(IN, "Larger".to_owned()),
            Item::Button(OWN, "Own size".to_owned()),
            Item::Button(FIT, "Fit".to_owned()),
        ];
        if let Some(own) = own {
            let zoom = self.zoom(own);
            let pixels = (own.0 as f32 * zoom, own.1 as f32 * zoom);
            self.file.want(pixels.0.round() as u32, pixels.1.round() as u32);
            let (wide, high) = (pixels.0 / self.scale, pixels.1 / self.scale);
            // It is never moved out of sight.
            let room = |size: f32, room: f32| ((size - room) / 2.0).max(0.0);
            let limit = (room(wide, self.area.w()), room(high, self.area.h()));
            self.moved = (self.moved.0.clamp(-limit.0, limit.0), self.moved.1.clamp(-limit.1, limit.1));
            let left = self.area.x0 + (self.area.w() - wide) / 2.0 + self.moved.0;
            let top = self.area.y0 + (self.area.h() - high) / 2.0 + self.moved.1;
            let place = Rect::xywh(left, top, wide, high);
            if let Some(pixels) = self.file.pixels() {
                let image = self.shown.show(pixels);
                let color = |token| frame.design.color(token);
                let (a, b) = (color(ColorToken::SurfaceRaised), color(ColorToken::SurfaceStrip));
                frame.list.push(Prim::PushScissor(self.area));
                frame.list.push(Prim::Checker { rect: place, a, b, cell: 8.0 });
                frame.list.push(Prim::Image { rect: place, image });
                frame.list.push(Prim::PopScissor);
            }
            items.push(Item::Words(ABOUT, format!("{} x {} pixels, {:.0} %", own.0, own.1, zoom * 100.0)));
        }
        self.strip.take(items);
        self.strip.draw(Rect::new(area.x0, foot, area.x1, area.y1), frame);
    }

    /// `at` stays where it is on the screen.
    fn resize(&mut self, by: f32, at: Option<Point>) {
        let Some(Ok(own)) = self.file.own() else { return };
        let before = self.zoom(own);
        let after = (before * by).clamp(SMALLEST, LARGEST);
        let middle = Point { x: (self.area.x0 + self.area.x1) / 2.0, y: (self.area.y0 + self.area.y1) / 2.0 };
        let at = at.unwrap_or(middle);
        let (x, y) = (at.x - middle.x, at.y - middle.y);
        self.moved = (x - (x - self.moved.0) * after / before, y - (y - self.moved.1) * after / before);
        self.zoom = Some(after);
    }

    fn did(&mut self, did: Option<Did>) {
        match did {
            Some(Did::Pressed(OUT)) => self.resize(1.0 / STEP, None),
            Some(Did::Pressed(IN)) => self.resize(STEP, None),
            Some(Did::Pressed(OWN)) => (self.zoom, self.moved) = (Some(1.0), (0.0, 0.0)),
            Some(Did::Pressed(FIT)) => (self.zoom, self.moved) = (None, (0.0, 0.0)),
            _ => {}
        }
    }

    pub fn input(&mut self, input: &PartInput<'_>) {
        match input {
            PartInput::Wheel { at, y, mods, .. } if mods.command => {
                self.resize(if *y > 0.0 { 1.0 / STEP } else { STEP }, Some(*at));
            }
            PartInput::Wheel { x, y, .. } => self.moved = (self.moved.0 - x, self.moved.1 - y),
            PartInput::PointerDown { at, button: PointerButton::Primary, clicks, .. } if self.area.contains(*at) => {
                self.dragged = Some(*at);
                if *clicks == 2 {
                    self.did(Some(Did::Pressed(if self.zoom.is_some() { FIT } else { OWN })));
                }
            }
            PartInput::PointerMoved { at, .. } if self.dragged.is_some() => {
                if let Some(before) = self.dragged.replace(*at) {
                    self.moved = (self.moved.0 + at.x - before.x, self.moved.1 + at.y - before.y);
                }
            }
            PartInput::PointerUp { .. } if self.dragged.is_some() => self.dragged = None,
            PartInput::Key { key: Some(Key::Char(key)), .. } => match key {
                '+' | '=' => self.resize(STEP, None),
                '-' => self.resize(1.0 / STEP, None),
                '0' => self.did(Some(Did::Pressed(FIT))),
                '1' => self.did(Some(Did::Pressed(OWN))),
                _ => {}
            },
            _ => {
                let did = self.strip.input(input);
                self.did(did);
            }
        }
    }

    pub fn accessibility(&self, name: &str, tree: &mut PartTree) {
        name_node("Picture", name, self.area, tree);
        self.strip.accessibility(tree);
    }

    pub fn action(&mut self, action: &PartAction<'_>) -> bool {
        let Some(did) = self.strip.action(action) else { return false };
        self.did(did);
        true
    }

    pub fn image(&self, image: ImageId) -> Option<ImageRef<'_>> {
        self.shown.image(image)
    }
}
