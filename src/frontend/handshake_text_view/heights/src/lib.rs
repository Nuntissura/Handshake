//! Where the rows stand, when some are higher than others or have room above them.

/// A row that is not as high as a line, or that has room above it for something else: a picture, a table, a message.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Special {
    pub row: usize,
    pub room_above: f32,
    pub height: f32,
}

#[derive(Clone, Copy, Debug)]
struct Placed {
    row: usize,
    /// The top of the room above it.
    top: f64,
    room: f64,
    height: f64,
}

impl Placed {
    fn end(&self) -> f64 {
        self.top + self.room + self.height
    }
}

/// The places of all rows, in logical pixels from the top of the text. Costs nothing for rows of the usual height.
#[derive(Clone, Debug)]
pub struct Heights {
    line: f64,
    rows: usize,
    special: Vec<Placed>,
    room_below: f64,
}

impl Heights {
    /// `special` is in the order of the rows, each row once. `room_below` is under the last row.
    pub fn new(line: f32, rows: usize, special: &[Special], room_below: f32) -> Self {
        let line = f64::from(line.max(1.0));
        let mut made = Self { line, rows, special: Vec::new(), room_below: f64::from(room_below.max(0.0)) };
        for one in special.iter().filter(|one| one.row < rows) {
            let top = made.place(one.row).0;
            let (room, height) = (f64::from(one.room_above.max(0.0)), f64::from(one.height.max(1.0)));
            made.special.push(Placed { row: one.row, top, room, height });
        }
        made
    }

    pub fn rows(&self) -> usize {
        self.rows
    }

    /// The top of the room above this row, the top of the row, and its height.
    pub fn place(&self, row: usize) -> (f64, f64, f64) {
        let next = self.special.partition_point(|one| one.row <= row);
        let top = match next.checked_sub(1).map(|last| self.special[last]) {
            Some(one) if one.row == row => return (one.top, one.top + one.room, one.height),
            Some(one) => one.end() + (row - one.row - 1) as f64 * self.line,
            None => row as f64 * self.line,
        };
        (top, top, self.line)
    }

    /// The height of all rows, with the room below them.
    pub fn total(&self) -> f64 {
        self.place(self.rows).0 + self.room_below
    }

    /// The row at this height, with the room above it. Beyond the text it is the first or the last one.
    pub fn row_at(&self, y: f64) -> usize {
        let y = y.max(0.0);
        let next = self.special.partition_point(|one| one.top <= y);
        let row = match next.checked_sub(1).map(|last| self.special[last]) {
            Some(one) if y < one.end() => one.row,
            Some(one) => one.row + 1 + ((y - one.end()) / self.line) as usize,
            None => (y / self.line) as usize,
        };
        row.min(self.rows.saturating_sub(1))
    }

    /// The rows that are seen in a view of this height.
    pub fn in_view(&self, scroll: f64, height: f32) -> std::ops::Range<usize> {
        if self.rows == 0 {
            return 0..0;
        }
        self.row_at(scroll)..self.row_at(scroll + f64::from(height)) + 1
    }
}
