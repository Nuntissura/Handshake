//! The two scroll bars.

use kumihimo_ui::controls::scroll::{Scroll, ScrollDrag};
use kumihimo_ui::design::Design;
use kumihimo_ui::display::{DisplayList, Prim};
use kumihimo_ui::geom::{Point, Rect};
use kumihimo_ui::tokens::ColorToken;
use kumihimo_ui::tree::Axis;

const THICK: f32 = 8.0;

/// One bar over the edge of the text. It is there only when there is something to scroll to.
pub struct Bar {
    scroll: Scroll,
    lane: Rect,
    drag: ScrollDrag,
}

impl Bar {
    pub fn new(axis: Axis) -> Self {
        let scroll = Scroll { axis, content: 0.0, view: 0.0, lane: 0.0, step: 1.0 };
        Self { scroll, lane: Rect::default(), drag: ScrollDrag::default() }
    }

    /// `lane` is where it stands; `step` is one line or a few letters.
    pub fn place(&mut self, lane: Rect, content: f64, view: f32, step: f32) {
        let long = if self.scroll.axis == Axis::Column { lane.h() } else { lane.w() };
        self.lane = lane;
        self.scroll = Scroll { axis: self.scroll.axis, content, view: view.into(), lane: long, step: step.into() };
    }

    pub fn draw(&self, design: &Design, offset: f64, list: &mut DisplayList) {
        let Some((start, length)) = self.scroll.thumb(design, offset) else { return };
        let (lane, column) = (self.lane, self.scroll.axis == Axis::Column);
        let inset = ((if column { lane.w() } else { lane.h() }) - THICK).max(0.0) / 2.0;
        let rect = if column {
            Rect::xywh(lane.x0 + inset, lane.y0 + start, THICK, length)
        } else {
            Rect::xywh(lane.x0 + start, lane.y0 + inset, length, THICK)
        };
        let token = if self.drag.dragging() { ColorToken::TextTertiary } else { ColorToken::SurfaceControlHover };
        list.push(Prim::RRect { rect, radius: THICK / 2.0, fill: design.color(token), border: None });
    }

    /// The new place after a press, when it was on the bar.
    pub fn press(&mut self, design: &Design, at: Point, offset: f64) -> Option<f64> {
        self.drag.press(&self.scroll, design, self.lane, at, offset)
    }

    /// The new place while the thumb is held.
    pub fn drag(&self, design: &Design, at: Point, offset: f64) -> Option<f64> {
        self.drag.drag(&self.scroll, design, self.lane, at, offset)
    }

    pub fn release(&mut self) {
        self.drag.end();
    }

    pub fn contains(&self, design: &Design, at: Point) -> bool {
        self.lane.contains(at) && self.scroll.thumb(design, 0.0).is_some()
    }
}
