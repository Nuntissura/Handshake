use handshake_terminal_screen::Place;
use kumihimo_ui::geom::{Point, Rect, Scale};

/// Room for the marks of commands, left of the text.
pub const GUTTER: f32 = 16.0;
/// Room for the scroll bar, right of the text.
pub const BAR: f32 = 12.0;
const MARGIN: f32 = 4.0;

/// A cell takes whole pixels of the screen, so that neighbours touch without a seam.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CellSize {
    pub width: f32,
    pub height: f32,
    /// From the top of the cell to the line the letters stand on.
    pub baseline: f32,
}

/// Where the cells are in the area of a terminal.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Grid {
    pub area: Rect,
    pub cell: CellSize,
    pub scale: f32,
    pub rows: u16,
    pub columns: u16,
}

/// A cell under the mouse. Rows count from the first line shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Spot {
    pub row: usize,
    pub column: usize,
    pub right_half: bool,
}

impl Grid {
    /// As many cells as fit in `area`, which is in logical pixels; at least one.
    pub fn new(area: Rect, cell: CellSize, scale: Scale) -> Self {
        let fit = |room: f32, each: f32| (room / each).floor().clamp(1.0, 2_000.0) as u16;
        Self {
            area,
            cell,
            scale: scale.get(),
            rows: fit(area.h() - 2.0 * MARGIN, cell.height),
            columns: fit(area.w() - GUTTER - BAR, cell.width),
        }
    }

    /// The size of a cell in pixels of the screen.
    pub fn cell_pixels(&self) -> (u16, u16) {
        ((self.cell.width * self.scale).round() as u16, (self.cell.height * self.scale).round() as u16)
    }

    /// Top left corner of a cell.
    pub fn corner(&self, row: usize, column: usize) -> Point {
        let whole = |value: f32| (value * self.scale).round() / self.scale;
        Point::new(
            whole(self.area.x0 + GUTTER) + column as f32 * self.cell.width,
            whole(self.area.y0 + MARGIN) + row as f32 * self.cell.height,
        )
    }

    /// Cells next to each other in a row.
    pub fn cells(&self, row: usize, column: usize, count: usize) -> Rect {
        let corner = self.corner(row, column);
        Rect::xywh(corner.x, corner.y, count as f32 * self.cell.width, self.cell.height)
    }

    /// The nearest cell to a point.
    pub fn spot(&self, point: Point) -> Spot {
        let corner = self.corner(0, 0);
        let (x, y) = ((point.x - corner.x) / self.cell.width, (point.y - corner.y) / self.cell.height);
        let last = self.columns.saturating_sub(1);
        Spot {
            row: y.clamp(0.0, f32::from(self.rows.saturating_sub(1))) as usize,
            column: x.clamp(0.0, f32::from(last)) as usize,
            right_half: x >= f32::from(self.columns) || (x > 0.0 && x.fract() >= 0.5),
        }
    }

    /// Over the scroll bar.
    pub fn on_bar(&self, point: Point) -> bool {
        self.area.contains(point) && point.x >= self.area.x1 - BAR
    }

    /// Over the marks of commands.
    pub fn on_marks(&self, point: Point) -> bool {
        self.area.contains(point) && point.x < self.area.x0 + GUTTER
    }

    /// The row of a line, when it is in view.
    pub fn row_of(&self, place: Place, top: u64) -> Option<usize> {
        let row = usize::try_from(place.line.checked_sub(top)?).ok()?;
        (row < usize::from(self.rows)).then_some(row)
    }
}
