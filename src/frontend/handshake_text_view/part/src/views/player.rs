//! Sound and video: play, hold still, go to a place, how loud, how fast, again and again.

use std::path::Path;

use handshake_media_files::{Player, Playing, Wake};
use handshake_shell_part::{PartAction, PartFrame, PartInput, PartTree};
use handshake_shell_window::PointerButton;
use kumihimo_ui::controls::Key;
use kumihimo_ui::display::{ImageId, Prim};
use kumihimo_ui::geom::Rect;
use kumihimo_ui::paint::ImageRef;
use kumihimo_ui::tokens::ColorToken;

use super::shown::Shown;
use super::strip::{Did, Item, Strip};
use super::{message, name_node, STRIP};

const PLAY: &str = "text.view.play";
const PLACE: &str = "text.view.place";
const TIME: &str = "text.view.time";
const MUTE: &str = "text.view.mute";
const VOLUME: &str = "text.view.volume";
const SPEED: &str = "text.view.speed";
const REPEAT: &str = "text.view.repeat";

const SPEEDS: [f64; 7] = [0.5, 0.75, 1.0, 1.25, 1.5, 1.75, 2.0];
/// How far the arrow keys go, in seconds.
const STEP: f64 = 5.0;
const LOUDER: f64 = 0.05;

pub(crate) struct PlayerView {
    player: Player,
    shown: Shown,
    strip: Strip,
    area: Rect,
    is_video: bool,
}

/// `1:02:03`, or `2:03` for less than an hour.
fn clock(seconds: f64) -> String {
    let all = seconds.max(0.0) as u64;
    let (hours, minutes, seconds) = (all / 3600, all / 60 % 60, all % 60);
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

impl PlayerView {
    pub fn open(path: &Path, is_video: bool, wake: Wake) -> Self {
        Self { player: Player::open(path, wake), shown: Shown::default(), strip: Strip::default(), area: Rect::default(), is_video }
    }

    pub fn draw(&mut self, area: Rect, name: &str, frame: &mut PartFrame<'_>) {
        let foot = (area.y1 - STRIP).max(area.y0);
        self.area = Rect::new(area.x0, area.y0, area.x1, foot);
        let now = self.player.now();
        if let Some(why) = &now.failed {
            message(&format!("{name} cannot be played. {why}"), self.area, frame);
        } else if let Some((wide, high)) = now.size {
            let scale = frame.scale.get();
            let by = (self.area.w() * scale / wide as f32).min(self.area.h() * scale / high as f32);
            let pixels = ((wide as f32 * by).round().max(1.0), (high as f32 * by).round().max(1.0));
            self.player.want(pixels.0 as u32, pixels.1 as u32);
            let (wide, high) = (pixels.0 / scale, pixels.1 / scale);
            let left = self.area.x0 + (self.area.w() - wide) / 2.0;
            let top = self.area.y0 + (self.area.h() - high) / 2.0;
            if let Some(picture) = self.player.picture() {
                let image = self.shown.show(picture);
                frame.list.push(Prim::Image { rect: Rect::xywh(left, top, wide, high), image });
            }
        } else if now.ready && self.is_video {
            message(&format!("{name} has sound, but no picture that Windows can show."), self.area, frame);
        } else {
            message(if now.ready { name } else { "Opening the file" }, self.area, frame);
        }
        self.strip.take(items(&now));
        let strip = Rect::new(area.x0, foot, area.x1, area.y1);
        frame.list.push(Prim::Rect { rect: strip, color: frame.design.color(ColorToken::SurfaceStrip) });
        self.strip.draw(strip, frame);
    }

    fn did(&mut self, did: Option<Did>) {
        let now = self.player.now();
        match did {
            Some(Did::Pressed(PLAY)) => self.player.play(!now.plays),
            Some(Did::Pressed(MUTE)) => self.player.mute(!now.muted),
            Some(Did::Pressed(REPEAT)) => self.player.repeat(!now.repeats),
            Some(Did::Pressed(SPEED)) => {
                let next = SPEEDS.iter().find(|speed| **speed > now.speed + 0.01);
                self.player.set_speed(*next.unwrap_or(&SPEEDS[0]));
            }
            Some(Did::Slid(PLACE, to)) => self.player.seek(to),
            Some(Did::Slid(VOLUME, to)) => self.player.set_volume(to),
            _ => {}
        }
    }

    pub fn input(&mut self, input: &PartInput<'_>) {
        let now = self.player.now();
        match input {
            PartInput::Key { key: Some(Key::Space), .. } => self.did(Some(Did::Pressed(PLAY))),
            PartInput::Key { key: Some(Key::Left), .. } => self.player.seek(now.at - STEP),
            PartInput::Key { key: Some(Key::Right), .. } => self.player.seek(now.at + STEP),
            PartInput::Key { key: Some(Key::Up), .. } => self.player.set_volume(now.volume + LOUDER),
            PartInput::Key { key: Some(Key::Down), .. } => self.player.set_volume(now.volume - LOUDER),
            PartInput::Key { key: Some(Key::Home), .. } => self.player.seek(0.0),
            PartInput::Key { key: Some(Key::Char('m')), .. } => self.did(Some(Did::Pressed(MUTE))),
            PartInput::PointerDown { at, button: PointerButton::Primary, .. } if self.area.contains(*at) => {
                self.did(Some(Did::Pressed(PLAY)));
            }
            _ => {
                let did = self.strip.input(input);
                self.did(did);
            }
        }
    }

    /// The pointer belongs to it wherever it is.
    pub fn holds(&self) -> bool {
        self.strip.holds()
    }

    pub fn accessibility(&self, name: &str, tree: &mut PartTree) {
        name_node(if self.is_video { "Video" } else { "Sound" }, name, self.area, tree);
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

fn items(now: &Playing) -> Vec<Item> {
    if now.failed.is_some() {
        return Vec::new();
    }
    let word = |on: bool, yes: &str, no: &str| if on { yes } else { no }.to_owned();
    let time = format!("{} of {}", clock(now.at), clock(now.length));
    let volume = if now.muted { 0.0 } else { now.volume };
    vec![
        Item::Button(PLAY, word(now.plays, "Pause", "Play")),
        Item::Slider { id: PLACE, name: "Place", value: now.at, max: now.length, step: STEP, shown: time.clone(), wide: None },
        Item::Words(TIME, time),
        Item::Button(MUTE, word(now.muted, "Sound on", "Mute")),
        Item::Slider {
            id: VOLUME,
            name: "Volume",
            value: volume,
            max: 1.0,
            step: LOUDER,
            shown: format!("{:.0} %", volume * 100.0),
            wide: Some(96.0),
        },
        Item::Button(SPEED, format!("Speed {}", now.speed)),
        Item::Button(REPEAT, word(now.repeats, "Repeat is on", "Repeat is off")),
    ]
}
