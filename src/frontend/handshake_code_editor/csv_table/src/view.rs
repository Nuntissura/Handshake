//! Which rows are shown, and in which order.

use std::cmp::Ordering;

use crate::Table;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Order {
    pub column: usize,
    pub descending: bool,
}

/// Rows in which a cell contains `text`. Capitals do not count.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Filter {
    /// `None` looks in every column.
    pub column: Option<usize>,
    pub text: String,
}

/// The rows of a table to show.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct View {
    /// The first row holds the names of the columns and stays on top.
    pub header: bool,
    pub order: Option<Order>,
    /// A row has to fit all of them.
    pub filters: Vec<Filter>,
}

/// Numbers come before text, by their value. Empty cells come last in both directions.
enum Key {
    Number(f64),
    Text(String),
    Empty,
}

impl Key {
    fn of(value: &str) -> Self {
        let value = value.trim();
        if value.is_empty() {
            return Self::Empty;
        }
        match value.parse::<f64>() {
            // Words such as `nan` and `inf` are text.
            Ok(number) if number.is_finite() => Self::Number(number),
            _ => Self::Text(value.to_lowercase()),
        }
    }

    fn compare(&self, other: &Self, descending: bool) -> Ordering {
        let order = match (self, other) {
            (Self::Empty, Self::Empty) => return Ordering::Equal,
            (Self::Empty, _) => return Ordering::Greater,
            (_, Self::Empty) => return Ordering::Less,
            (Self::Number(one), Self::Number(two)) => one.total_cmp(two),
            (Self::Text(one), Self::Text(two)) => one.cmp(two),
            (Self::Number(_), Self::Text(_)) => Ordering::Less,
            (Self::Text(_), Self::Number(_)) => Ordering::Greater,
        };
        if descending { order.reverse() } else { order }
    }
}

impl View {
    /// The rows to show, by their number in the table. Rows that are equal keep the order of the file. Large
    /// tables take some time, so this is asked again only when the table or the view changes.
    pub fn rows(&self, table: &Table) -> Vec<usize> {
        let first = usize::from(self.header && table.row_count() > 0);
        let filters: Vec<_> =
            self.filters.iter().map(|filter| (filter.column, filter.text.to_lowercase())).collect();
        let fits = |row: usize| {
            let holds = |column: usize, text: &str| table.value(row, column).to_lowercase().contains(text);
            filters.iter().all(|(column, text)| match column {
                _ if text.is_empty() => true,
                Some(column) => holds(*column, text),
                None => (0..table.ranges(row).count()).any(|column| holds(column, text)),
            })
        };
        let mut rows: Vec<usize> = (first..table.row_count()).filter(|row| fits(*row)).collect();
        if let Some(order) = self.order {
            let mut keyed: Vec<_> =
                rows.into_iter().map(|row| (Key::of(&table.value(row, order.column)), row)).collect();
            keyed.sort_by(|one, two| one.0.compare(&two.0, order.descending));
            rows = keyed.into_iter().map(|(_, row)| row).collect();
        }
        // The names of the columns stay on top.
        rows.splice(0..0, 0..first);
        rows
    }
}
