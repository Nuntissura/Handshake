use handshake_terminal_appearance::{Appearance, Color, CursorShape, Ink, Rgb};
use handshake_terminal_screen::{Cell, Hit, Place, Progress, Screen, Underline, Width};
use kumihimo_ui::display::{Border, DisplayList, Prim};
use kumihimo_ui::geom::{Point, Rect, Rgba8};
use kumihimo_ui::text::{ShapedGlyph, Text};

use crate::boxes;
use crate::glyphs::{Glyphs, Letter};
use crate::grid::{BAR, GUTTER, Grid};

/// Behind text that was searched for.
const HIT: Rgb = Rgb(98, 76, 16);

/// What is shown of a terminal.
pub struct Scene<'a> {
    pub look: &'a Appearance,
    pub screen: &'a Screen,
    pub grid: Grid,
    pub focused: bool,
    /// False in the dark half of blinking.
    pub cursor_lit: bool,
    pub hits: &'a [Hit],
    /// The link under the mouse, from its first cell to its last.
    pub link: Option<(Place, Place)>,
    /// What an input method is writing and has not finished.
    pub composing: &'a str,
}

fn solid(Rgb(r, g, b): Rgb) -> Rgba8 {
    Rgba8 { r, g, b, a: 255 }
}

/// Letters of one colour and size on a row, put in the list together.
struct Run {
    size: f32,
    color: Rgba8,
    glyphs: Vec<ShapedGlyph>,
}

struct Painter<'a> {
    scene: &'a Scene<'a>,
    list: &'a mut DisplayList,
    text: &'a mut Text,
    glyphs: &'a mut Glyphs,
    run: Option<Run>,
    /// Thickness of underlines and bars, a whole number of screen pixels.
    thin: f32,
}

/// Draws the terminal. Returns the cell of the cursor, for the window of an input method.
pub fn draw(scene: &Scene<'_>, text: &mut Text, glyphs: &mut Glyphs, list: &mut DisplayList) -> Rect {
    let grid = scene.grid;
    let back = scene.screen.background().unwrap_or(scene.look.theme.background);
    let all = grid.area;
    list.push(Prim::PushScissor(all));
    list.push(Prim::Rect { rect: all, color: solid(back) });
    let thin = (scene.look.font_size * grid.scale / 14.0).round().max(1.0) / grid.scale;
    let mut painter = Painter { scene, list, text, glyphs, run: None, thin };
    let top = scene.screen.view_top();
    for row in 0..usize::from(grid.rows) {
        painter.row(row, top + row as u64, back);
    }
    painter.marks(top);
    painter.scroll_bar(top);
    let cursor = painter.composing(top);
    list.push(Prim::PopScissor);
    cursor
}

impl Painter<'_> {
    fn row(&mut self, row: usize, line: u64, back: Rgb) {
        let (scene, grid) = (self.scene, self.scene.grid);
        let Some(held) = scene.screen.row(line) else {
            return;
        };
        let cells = &held.cells[..held.cells.len().min(usize::from(grid.columns))];
        let selected = scene.screen.selected();
        // The hits that touch this line; they are in order.
        let first = scene.hits.partition_point(|hit| hit.to.line < line);
        let hits: Vec<_> = scene.hits[first..].iter().take_while(|hit| hit.from.line <= line).collect();
        let cursor = scene.screen.cursor();
        let block = (cursor.visible && scene.composing.is_empty() && scene.focused && scene.cursor_lit)
            .then_some(cursor)
            .filter(|cursor| cursor.place.line == line && cursor.shape == CursorShape::Block);
        let colors: Vec<(Rgb, Rgb)> = cells
            .iter()
            .enumerate()
            .map(|(column, cell)| {
                let place = Place { line, column };
                let plain = scene.look.colors(cell.style.ink);
                let over = |color: Rgb| {
                    let ink = Ink {
                        foreground: Color::Rgb(plain.0),
                        background: Color::Rgb(color),
                        bold: false,
                        dim: false,
                        inverse: false,
                        hidden: cell.style.ink.hidden,
                    };
                    scene.look.colors(ink)
                };
                let wide = |cursor: &handshake_terminal_screen::Cursor| {
                    let end = cursor.place.column + usize::from(cells.get(cursor.place.column).is_some_and(|cell| cell.width == Width::Two));
                    (cursor.place.column..=end).contains(&column)
                };
                if let Some(cursor) = block.filter(wide) {
                    (plain.1, cursor.color.unwrap_or(scene.look.theme.cursor))
                } else if selected.is_some_and(|selected| selected.holds(place)) {
                    over(scene.look.theme.selection)
                } else if hits.iter().any(|hit| (hit.from..=hit.to).contains(&place)) {
                    over(HIT)
                } else {
                    plain
                }
            })
            .collect();
        let mut column = 0;
        for same in colors.chunk_by(|one, other| one.1 == other.1) {
            if same[0].1 != back {
                self.list.push(Prim::Rect { rect: grid.cells(row, column, same.len()), color: solid(same[0].1) });
            }
            column += same.len();
        }
        let mut column = 0;
        while column < cells.len() {
            column += self.letters(row, column, cells, &colors);
        }
        self.end_run(row);
        for (column, cell) in cells.iter().enumerate().filter(|(_, cell)| !cell.style.ink.hidden) {
            let place = Place { line, column };
            let linked = scene.link.is_some_and(|(from, to)| (from..=to).contains(&place));
            let kind = if linked { Underline::Single } else { cell.style.underline };
            let color = cell.style.underline_color.map_or(colors[column].0, |color| scene.look.theme.color(color));
            self.underline(row, column, kind, solid(color));
            if cell.style.strikeout {
                let corner = grid.corner(row, column);
                let y = corner.y + grid.cell.baseline - scene.look.font_size * 0.28;
                self.bar(Rect::xywh(corner.x, y, grid.cell.width, self.thin), solid(colors[column].0));
            }
        }
        if cursor.visible && scene.composing.is_empty() && cursor.place.line == line && block.is_none() {
            let wide = cells.get(cursor.place.column).is_some_and(|cell| cell.width == Width::Two);
            let rect = grid.cells(row, cursor.place.column, 1 + usize::from(wide));
            self.cursor(rect, cursor.shape, solid(cursor.color.unwrap_or(scene.look.theme.cursor)));
        }
    }

    fn bar(&mut self, rect: Rect, color: Rgba8) {
        self.list.push(Prim::Rect { rect, color });
    }

    /// Adds what a cell shows to the run. Returns the number of cells that were taken.
    fn letters(&mut self, row: usize, column: usize, cells: &[Cell], colors: &[(Rgb, Rgb)]) -> usize {
        let grid = self.scene.grid;
        let cell = &cells[column];
        if cell.width == Width::Rest || cell.style.ink.hidden || cell.ch <= ' ' && cell.marks.is_empty() {
            return 1;
        }
        let color = solid(colors[column].0);
        let size = (grid.cell.width, grid.cell.height);
        let font = self.scene.look.font_size;
        if boxes::draw(self.list, grid.corner(row, column), size, grid.scale, font, cell.ch, color) {
            return 1;
        }
        let bold = cell.style.ink.bold;
        if self.scene.look.ligatures {
            let joins = |at: usize| {
                let next = &cells[at];
                next.ch.is_ascii_graphic()
                    && next.marks.is_empty()
                    && next.style.ink.bold == bold
                    && !next.style.ink.hidden
                    && colors[at].0 == colors[column].0
            };
            let end = (column..cells.len()).take_while(|at| joins(*at)).count();
            if end > 1 {
                let run: String = cells[column..column + end].iter().map(|cell| cell.ch).collect();
                if let Some(letter) = self.glyphs.joined(self.text, &run, bold) {
                    self.add(row, column, end, &letter, color);
                    return end;
                }
            }
        }
        if let Some(letter) = self.glyphs.letter(self.text, cell.ch, &cell.marks, bold) {
            self.add(row, column, if cell.width == Width::Two { 2 } else { 1 }, &letter, color);
        }
        1
    }

    fn add(&mut self, row: usize, column: usize, count: usize, letter: &Letter, color: Rgba8) {
        let cell = self.scene.grid.cell.width;
        // A character from another font can be wider than its cells.
        let room = count as f32 * cell;
        let part = if letter.width > room * 1.05 { room / letter.width } else { 1.0 };
        let size = letter.size * part;
        if !self.run.as_ref().is_some_and(|run| run.size == size && run.color == color) {
            self.end_run(row);
        }
        let run = self.run.get_or_insert_with(|| Run { size, color, glyphs: Vec::new() });
        let x = column as f32 * cell;
        run.glyphs.extend(letter.glyphs.iter().map(|glyph| ShapedGlyph {
            x: x + glyph.x * part,
            y: glyph.y * part,
            advance: glyph.advance * part,
            ..*glyph
        }));
    }

    fn end_run(&mut self, row: usize) {
        if let Some(Run { size, color, glyphs }) = self.run.take() {
            let corner = self.scene.grid.corner(row, 0);
            let origin = Point::new(corner.x, corner.y + self.scene.grid.cell.baseline);
            self.list.push(Prim::GlyphRun { origin, size, glyphs, color });
        }
    }

    fn underline(&mut self, row: usize, column: usize, kind: Underline, color: Rgba8) {
        let grid = self.scene.grid;
        let (corner, thin, width) = (grid.corner(row, column), self.thin, grid.cell.width);
        let lowest = corner.y + grid.cell.height - thin;
        let y = (corner.y + grid.cell.baseline + 2.0 * thin).min(lowest);
        match kind {
            Underline::None => {}
            Underline::Single => self.bar(Rect::xywh(corner.x, y, width, thin), color),
            Underline::Double => {
                self.bar(Rect::xywh(corner.x, y - thin, width, thin), color);
                self.bar(Rect::xywh(corner.x, (y + thin).min(lowest), width, thin), color);
            }
            Underline::Curl => {
                // One wave in each cell, so that it goes on in the next one.
                const STEPS: usize = 8;
                let middle = y.min(lowest - thin);
                let at = |step: usize| {
                    let part = step as f32 / STEPS as f32;
                    Point::new(corner.x + part * width, middle + thin * 1.2 * (part * std::f32::consts::TAU).sin())
                };
                for step in 0..STEPS {
                    self.list.push(Prim::Line { a: at(step), b: at(step + 1), width: thin, color });
                }
            }
            Underline::Dotted | Underline::Dashed => {
                let (count, part) = if kind == Underline::Dotted { (4, 0.5) } else { (2, 0.6) };
                let step = width / count as f32;
                for index in 0..count {
                    self.bar(Rect::xywh(corner.x + index as f32 * step, y, step * part, thin), color);
                }
            }
        }
    }

    fn cursor(&mut self, rect: Rect, shape: CursorShape, color: Rgba8) {
        if !self.scene.focused {
            let border = Some(Border { width: self.thin, color });
            self.list.push(Prim::RRect { rect, radius: 0.0, fill: Rgba8 { r: 0, g: 0, b: 0, a: 0 }, border });
        } else if self.scene.cursor_lit {
            let thick = 2.0 * self.thin;
            match shape {
                CursorShape::Block => self.bar(rect, color),
                CursorShape::Underline => self.bar(Rect::new(rect.x0, rect.y1 - thick, rect.x1, rect.y1), color),
                CursorShape::Bar => self.bar(Rect::new(rect.x0, rect.y0, rect.x0 + thick, rect.y1), color),
            }
        }
    }

    /// A dot beside each command: filled when it is done, red when it failed, a ring while it runs.
    fn marks(&mut self, top: u64) {
        let (theme, grid) = (&self.scene.look.theme, self.scene.grid);
        if self.scene.screen.modes().alternate_screen {
            return;
        }
        for command in self.scene.screen.commands().filter(|command| command.progress != Progress::Typing) {
            let place = command.line().map(|line| Place { line, column: 0 });
            let Some(row) = place.and_then(|place| grid.row_of(place, top)) else {
                continue;
            };
            let color = solid(if command.failed() { theme.basic[9] } else { theme.basic[12] });
            let corner = grid.corner(row, 0);
            let side = 6.0;
            let rect = Rect::xywh(grid.area.x0 + (GUTTER - side) / 2.0, corner.y + (grid.cell.height - side) / 2.0, side, side);
            let (fill, border) = if command.progress == Progress::Running {
                (Rgba8 { a: 0, ..color }, Some(Border { width: 1.0, color }))
            } else {
                (color, None)
            };
            self.list.push(Prim::RRect { rect, radius: side / 2.0, fill, border });
        }
    }

    fn scroll_bar(&mut self, top: u64) {
        if let Some(rect) = thumb(self.scene.screen, &self.scene.grid, top) {
            let color = Rgba8 { a: 90, ..solid(self.scene.look.theme.foreground) };
            self.list.push(Prim::RRect { rect, radius: rect.w() / 2.0, fill: color, border: None });
        }
    }

    /// Text of an input method at the cursor, underlined. Returns where its end is.
    fn composing(&mut self, top: u64) -> Rect {
        let (scene, grid) = (self.scene, self.scene.grid);
        let place = scene.screen.cursor().place;
        let Some(row) = grid.row_of(place, top) else {
            return grid.cells(0, 0, 1);
        };
        let mut column = place.column;
        let color = solid(scene.look.theme.foreground);
        for ch in scene.composing.chars() {
            let Some(letter) = self.glyphs.letter(self.text, ch, &[], false) else {
                continue;
            };
            let count = if letter.width > grid.cell.width * 1.3 { 2 } else { 1 };
            if column + count > usize::from(grid.columns) {
                break;
            }
            self.bar(grid.cells(row, column, count), solid(scene.look.theme.selection));
            self.add(row, column, count, &letter, color);
            self.end_run(row);
            for column in column..column + count {
                self.underline(row, column, Underline::Single, color);
            }
            column += count;
        }
        grid.cells(row, column.min(usize::from(grid.columns) - 1), 1)
    }
}

/// The handle of the scroll bar; none when everything is in view.
fn thumb(screen: &Screen, grid: &Grid, top: u64) -> Option<Rect> {
    let above = screen.top_line() - screen.first_line();
    if above == 0 || screen.modes().alternate_screen {
        return None;
    }
    let all = above as f32 + f32::from(grid.rows);
    let height = (grid.area.h() * f32::from(grid.rows) / all).max(24.0).min(grid.area.h());
    let part = top.saturating_sub(screen.first_line()) as f32 / above as f32;
    let y = grid.area.y0 + part * (grid.area.h() - height);
    Some(Rect::xywh(grid.area.x1 - BAR + 2.0, y, BAR - 4.0, height))
}

/// The first line to show when the middle of the handle of the scroll bar is taken to this height.
pub fn line_at_bar(screen: &Screen, grid: &Grid, y: f32) -> Option<u64> {
    let height = thumb(screen, grid, screen.view_top())?.h();
    let room = (grid.area.h() - height).max(1.0);
    let part = ((y - grid.area.y0 - height / 2.0) / room).clamp(0.0, 1.0);
    let above = screen.top_line() - screen.first_line();
    Some(screen.first_line() + (part * above as f32).round() as u64)
}
