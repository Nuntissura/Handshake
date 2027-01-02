//! Line drawing, blocks and shades (U+2500 to U+259F) as shapes that fill the cell to its edges.

use kumihimo_ui::display::{DisplayList, Prim};
use kumihimo_ui::geom::{Point, Rect, Rgba8};

/// The arms of each character from U+2500: left, right, up, down. 0 is none, 1 light, 2 heavy, 3 double. Those drawn in
/// another way are `-`.
const ARMS: [&str; 128] = [
    "1100", "2200", "0011", "0022", "-", "-", "-", "-", "-", "-", "-", "-", "0101", "0201", "0102", "0202", //
    "1001", "2001", "1002", "2002", "0110", "0210", "0120", "0220", "1010", "2010", "1020", "2020", "0111", "0211",
    "0121", "0112", //
    "0122", "0221", "0212", "0222", "1011", "2011", "1021", "1012", "1022", "2021", "2012", "2022", "1101", "2101",
    "1201", "2201", //
    "1102", "2102", "1202", "2202", "1110", "2110", "1210", "2210", "1120", "2120", "1220", "2220", "1111", "2111",
    "1211", "2211", //
    "1121", "1112", "1122", "2121", "1221", "2112", "1212", "2221", "2212", "2122", "1222", "2222", "-", "-", "-",
    "-", //
    "3300", "0033", "0301", "0103", "0303", "3001", "1003", "3003", "0310", "0130", "0330", "3010", "1030", "3030",
    "0311", "0133", //
    "0333", "3011", "1033", "3033", "3301", "1103", "3303", "3310", "1130", "3330", "3311", "1133", "3333", "-", "-",
    "-", //
    "-", "-", "-", "-", "1000", "0010", "0100", "0001", "2000", "0020", "0200", "0002", "1200", "0012", "2100",
    "0021", //
];

/// A cell in pixels of the screen, with its place in logical ones.
struct Cell<'a> {
    list: &'a mut DisplayList,
    corner: Point,
    scale: f32,
    width: f32,
    height: f32,
    color: Rgba8,
}

impl Cell<'_> {
    fn rect(&mut self, x0: f32, y0: f32, x1: f32, y1: f32) {
        self.shade(x0, y0, x1, y1, self.color);
    }

    fn shade(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, color: Rgba8) {
        let (from, to) = (self.point(x0.round(), y0.round()), self.point(x1.round(), y1.round()));
        let rect = Rect::new(from.x, from.y, to.x, to.y);
        if rect.w() > 0.0 && rect.h() > 0.0 {
            self.list.push(Prim::Rect { rect, color });
        }
    }

    fn point(&self, x: f32, y: f32) -> Point {
        Point::new(self.corner.x + x / self.scale, self.corner.y + y / self.scale)
    }

    fn line(&mut self, from: (f32, f32), to: (f32, f32), width: f32) {
        let (a, b) = (self.point(from.0, from.1), self.point(to.0, to.1));
        self.list.push(Prim::Line { a, b, width: width / self.scale, color: self.color });
    }
}

/// Draws `ch` in the cell at `corner`. False when it is not one of these characters.
pub(crate) fn draw(list: &mut DisplayList, corner: Point, size: (f32, f32), scale: f32, font: f32, ch: char, color: Rgba8) -> bool {
    let code = ch as u32;
    if !(0x2500..=0x259F).contains(&code) {
        return false;
    }
    let (width, height) = ((size.0 * scale).round(), (size.1 * scale).round());
    let light = (font * scale / 14.0).round().max(1.0);
    let mut cell = Cell { list, corner, scale, width, height, color };
    match code {
        0x2504..=0x250B => {
            let at = code - 0x2504;
            dashes(&mut cell, if at < 4 { 3 } else { 4 }, at % 4 >= 2, if at % 2 == 1 { 2.0 * light } else { light });
        }
        0x254C..=0x254F => {
            let at = code - 0x254C;
            dashes(&mut cell, 2, at >= 2, if at % 2 == 1 { 2.0 * light } else { light });
        }
        0x256D..=0x2570 => curve(&mut cell, code, light),
        0x2571..=0x2573 => {
            if code != 0x2572 {
                cell.line((0.0, height), (width, 0.0), light);
            }
            if code != 0x2571 {
                cell.line((0.0, 0.0), (width, height), light);
            }
        }
        0x2580.. => block(&mut cell, code),
        _ => arms(&mut cell, ARMS[(code - 0x2500) as usize].as_bytes(), light),
    }
    true
}

fn dashes(cell: &mut Cell<'_>, count: u32, upright: bool, thick: f32) {
    let (along, across) = if upright { (cell.height, cell.width) } else { (cell.width, cell.height) };
    let side = ((across - thick) / 2.0).round();
    let step = along / count as f32;
    for index in 0..count {
        let from = (index as f32 + 0.2) * step;
        let to = (from + 0.6 * step).max(from + 1.0);
        if upright {
            cell.rect(side, from, side + thick, to);
        } else {
            cell.rect(from, side, to, side + thick);
        }
    }
}

/// A rounded corner: straight from two edges, with a quarter circle between them.
fn curve(cell: &mut Cell<'_>, code: u32, light: f32) {
    let (right, down) = (matches!(code, 0x256D | 0x2570), matches!(code, 0x256D | 0x256E));
    // The middle of a straight line beside it.
    let middle = |room: f32| ((room - light) / 2.0).round() + light / 2.0;
    let (x, y) = (middle(cell.width), middle(cell.height));
    let radius = x.min(y).min(cell.width - x).min(cell.height - y);
    let (to_x, to_y) = (if right { 1.0 } else { -1.0 }, if down { 1.0 } else { -1.0 });
    let half = light / 2.0;
    if down {
        cell.rect(x - half, y + radius, x + half, cell.height);
    } else {
        cell.rect(x - half, 0.0, x + half, y - radius);
    }
    if right {
        cell.rect(x + radius, y - half, cell.width, y + half);
    } else {
        cell.rect(0.0, y - half, x - radius, y + half);
    }
    const STEPS: u32 = 8;
    let at = |step: u32| {
        let angle = std::f32::consts::FRAC_PI_2 * step as f32 / STEPS as f32;
        (x + to_x * radius * (1.0 - angle.cos()), y + to_y * radius * (1.0 - angle.sin()))
    };
    for step in 0..STEPS {
        cell.line(at(step), at(step + 1), light);
    }
}

/// Lines from the middle to the edges. Double lines open where another double line meets them.
fn arms(cell: &mut Cell<'_>, arms: &[u8], light: f32) {
    if arms.len() != 4 {
        return;
    }
    let thick = |arm: u8| if arm == b'2' { 2.0 * light } else { light };
    // Left, right, up, down; the arms across the first two are the last two, and the other way round.
    for (index, &arm) in arms.iter().enumerate() {
        if arm == b'0' {
            continue;
        }
        let upright = index >= 2;
        let forward = index % 2 == 1;
        let opposite = arms[index ^ 1];
        let (before, after) = if upright { (arms[0], arms[1]) } else { (arms[2], arms[3]) };
        let double = before == b'3' || after == b'3';
        let meets = before != b'0' || after != b'0';
        let (along, across) = if upright { (cell.height, cell.width) } else { (cell.width, cell.height) };
        let middle = |room: f32, thick: f32| ((room - thick) / 2.0).round();
        // Where the lines across begin and end, for a line that is `shift` from the middle of them.
        let across_thick = thick(before).max(thick(after));
        let edge = |shift: f32| {
            let start = middle(along, across_thick) + shift;
            if !meets {
                (along / 2.0).round()
            } else if forward {
                start
            } else {
                start + across_thick
            }
        };
        let direction = if forward { 1.0 } else { -1.0 };
        let mut stroke = |side: f32, thick: f32, start: f32| {
            let (from, to) = if forward { (start, along) } else { (0.0, start) };
            if upright {
                cell.rect(side, from, side + thick, to);
            } else {
                cell.rect(from, side, to, side + thick);
            }
        };
        if arm == b'3' {
            for (rail, near, far) in [(-1.0, before, after), (1.0, after, before)] {
                let shift = if near == b'3' {
                    1.0
                } else if far == b'3' {
                    -1.0
                } else {
                    0.0
                };
                let side = middle(across, light) + rail * light;
                stroke(side, light, edge(shift * direction * light));
            }
        } else {
            let shift = match (double, opposite) {
                (true, b'0') if before != b'0' && after != b'0' => 1.0,
                (true, b'0') => -1.0,
                _ => 0.0,
            };
            let own = thick(arm);
            stroke(middle(across, own), own, edge(shift * direction * light));
        }
    }
}

fn block(cell: &mut Cell<'_>, code: u32) {
    let (width, height) = (cell.width, cell.height);
    let part = |room: f32, eighths: u32| room * eighths as f32 / 8.0;
    match code {
        0x2580 => cell.rect(0.0, 0.0, width, part(height, 4)),
        0x2581..=0x2588 => cell.rect(0.0, height - part(height, code - 0x2580), width, height),
        0x2589..=0x258F => cell.rect(0.0, 0.0, part(width, 0x2590 - code), height),
        0x2590 => cell.rect(part(width, 4), 0.0, width, height),
        0x2591..=0x2593 => {
            let alpha = f32::from(cell.color.a) * (code - 0x2590) as f32 / 4.0;
            let color = Rgba8 { a: alpha.round() as u8, ..cell.color };
            cell.shade(0.0, 0.0, width, height, color);
        }
        0x2594 => cell.rect(0.0, 0.0, width, part(height, 1)),
        0x2595 => cell.rect(width - part(width, 1), 0.0, width, height),
        _ => {
            // Upper left, upper right, lower left, lower right.
            const QUARTERS: [u8; 10] = [4, 8, 1, 13, 9, 7, 11, 2, 6, 14];
            let (x, y) = ((width / 2.0).round(), (height / 2.0).round());
            let quarters = QUARTERS[(code - 0x2596) as usize];
            let places = [(0.0, 0.0, x, y), (x, 0.0, width, y), (0.0, y, x, height), (x, y, width, height)];
            for (bit, (x0, y0, x1, y1)) in places.into_iter().enumerate() {
                if quarters & (1 << bit) != 0 {
                    cell.rect(x0, y0, x1, y1);
                }
            }
        }
    }
}
