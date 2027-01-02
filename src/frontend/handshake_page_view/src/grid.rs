//! Lists and tables: of any number of rows only those in view are asked for and drawn.

use std::sync::Arc;

use kumihimo_text::editor::TextEdit;
use kumihimo_ui::controls::scroll::{scroll_bar, Scroll, ScrollDrag};
use kumihimo_ui::controls::Key;
use kumihimo_ui::design::{Design, MetricToken as M};
use kumihimo_ui::display::{DisplayList, Prim};
use kumihimo_ui::geom::{Point, Rect};
use kumihimo_ui::text::Text;
use kumihimo_ui::tokens::{ColorToken, StyleKind, TextToken};
use kumihimo_ui::tree::{Action, Axis, Builder, LayoutSpec, Node, Paint, Role, Size};

use crate::block::{Lanes, List, Look, Row, Table};
use crate::draw::{self, style};

/// A column does not become narrower; what does not fit beside it comes in view with the arrow keys.
const COLUMN: f32 = 120.0;
/// How far a level moves a row to the right.
const LEVEL: f32 = 16.0;

/// What a list or table remembers between drawings.
#[derive(Default)]
pub(crate) struct Grid {
    rows: usize,
    columns: usize,
    shown: usize,
    columns_shown: usize,
    /// Rows and columns that are scrolled away.
    first: usize,
    first_column: usize,
    /// The row that the keys are at, and the column.
    pub at: Option<usize>,
    pub column: usize,
    /// What the page said last was selected, so that the row only moves when it says something new.
    given: Option<Option<usize>>,
    /// The cell that is typed in.
    pub editing: Option<(usize, usize)>,
    pub drag: ScrollDrag,
    row_height: f32,
}

/// What is drawn of a list.
pub(crate) struct ListPart {
    list: List,
    rows: Vec<(usize, Row, Vec<f32>)>,
    width: f32,
}

/// What is drawn of a table.
pub(crate) struct TablePart {
    table: Table,
    rows: Vec<(usize, Vec<String>)>,
    width: f32,
}

impl Grid {
    fn resize(&mut self, rows: usize, columns: usize, shown: usize, columns_shown: usize) {
        (self.rows, self.columns, self.shown, self.columns_shown) = (rows, columns, shown.max(1), columns_shown.max(1));
        self.at = self.at.filter(|_| rows > 0).map(|at| at.min(rows - 1));
        self.column = self.column.min(columns.saturating_sub(1));
        self.scroll_to(self.first);
        self.first_column = self.first_column.min(columns.saturating_sub(self.columns_shown));
    }

    fn scroll_to(&mut self, first: usize) {
        self.first = first.min(self.rows.saturating_sub(self.shown));
    }

    fn follow(&mut self) {
        if let Some(at) = self.at {
            self.scroll_to(self.first.clamp((at + 1).saturating_sub(self.shown), at));
        }
        let least = (self.column + 1).saturating_sub(self.columns_shown);
        self.first_column = self.first_column.clamp(least, self.column);
    }

    pub fn go(&mut self, row: usize, column: usize) {
        self.at = (self.rows > 0).then(|| row.min(self.rows.saturating_sub(1)));
        self.column = column.min(self.columns.saturating_sub(1));
        self.follow();
    }

    /// Moves with a key. False: the key is not for a list. `sideways`: no field needs the other keys.
    pub fn key(&mut self, key: Key, sideways: bool) -> bool {
        let (last, at) = (self.rows.saturating_sub(1), self.at);
        let (row, column) = match key {
            Key::Up => (at.map_or(last, |at| at.saturating_sub(1)), self.column),
            Key::Down => (at.map_or(0, |at| at + 1), self.column),
            Key::PageUp => (at.unwrap_or(0).saturating_sub(self.shown), self.column),
            Key::PageDown => (at.unwrap_or(0) + self.shown, self.column),
            Key::Home if sideways => (0, self.column),
            Key::End if sideways => (last, self.column),
            Key::Left if sideways && self.columns > 1 => (at.unwrap_or(0), self.column.saturating_sub(1)),
            Key::Right if sideways && self.columns > 1 => (at.unwrap_or(0), self.column + 1),
            _ => return false,
        };
        self.go(row, column);
        true
    }

    /// The wheel, in logical pixels. False: there is nothing more that way.
    pub fn wheel(&mut self, x: f32, y: f32) -> bool {
        let before = (self.first, self.first_column);
        let rows = (y.abs() / self.row_height.max(1.0)).ceil() as usize;
        self.scroll_to(if y > 0.0 { self.first + rows } else { self.first.saturating_sub(rows) });
        if x != 0.0 {
            let most = self.columns.saturating_sub(self.columns_shown);
            self.first_column = if x > 0.0 { (self.first_column + 1).min(most) } else { self.first_column.saturating_sub(1) };
        }
        before != (self.first, self.first_column)
    }

    pub fn scroll(&self) -> Scroll {
        let row = f64::from(self.row_height);
        let view = self.shown as f64 * row;
        Scroll { axis: Axis::Column, content: self.rows as f64 * row, view, lane: view as f32, step: row }
    }

    pub fn offset(&self) -> f64 {
        self.first as f64 * f64::from(self.row_height)
    }

    pub fn set_offset(&mut self, offset: f64) {
        self.scroll_to((offset / f64::from(self.row_height.max(1.0))).round() as usize);
    }

    pub fn in_view(&self) -> std::ops::Range<usize> {
        self.first..(self.first + self.shown).min(self.rows)
    }
}

/// `room`: the rows that fit, for a list that takes the room that is left.
pub(crate) fn lay_list(list: List, width: f32, room: usize, design: &Design, text: &mut Text, grid: &mut Grid) -> ListPart {
    grid.row_height = design.metric(M::SizeMenuItemH);
    grid.resize(list.rows, 1, if list.shown == 0 { room } else { list.shown }, 1);
    if grid.given != Some(list.selected) {
        grid.given = Some(list.selected);
        match list.selected {
            Some(row) => grid.go(row, 0),
            None => grid.at = None,
        }
    }
    let rows = grid.in_view().map(|at| {
        let row = (list.row)(at);
        let widths = row.words.iter().map(|words| text.measure(&words.text, style(words.look).0, 0)).collect();
        (at, row, widths)
    });
    ListPart { rows: rows.collect(), list, width }
}

pub(crate) fn lay_table(table: Table, width: f32, room: usize, design: &Design, grid: &mut Grid) -> TablePart {
    grid.row_height = design.metric(M::SizeMenuItemH);
    let columns_shown = ((width / COLUMN) as usize).clamp(1, table.heads.len().max(1));
    grid.resize(table.rows, table.heads.len(), if table.shown == 0 { room } else { table.shown }, columns_shown);
    let columns = grid.first_column..(grid.first_column + columns_shown).min(table.heads.len());
    if grid.given != Some(table.selected) {
        grid.given = Some(table.selected);
        if let Some(row) = table.selected {
            grid.go(row, grid.column);
        }
    }
    let rows = grid.in_view().map(|at| (at, columns.clone().map(|column| (table.cell)(at, column)).collect()));
    TablePart { rows: rows.collect(), table, width }
}

impl ListPart {
    pub fn id(&self) -> &str {
        &self.list.id
    }
}

impl TablePart {
    pub fn id(&self) -> &str {
        &self.table.id
    }

    pub fn column_width(&self, grid: &Grid, design: &Design) -> f32 {
        (self.width - design.metric(M::SizeDockScrollLaneW)).max(1.0) / grid.columns_shown.max(1) as f32
    }
}

fn frame(id: &str, name: &str, rows: usize, size: (f32, f32), focused: bool, design: &Design) -> Node {
    let border = Some(if focused { ColorToken::FocusRing } else { ColorToken::EdgeSubtle });
    Node::new(id, Role::Tree)
        .label(name)
        .value(format!("{rows} rows"))
        .actions(&[Action::Focus])
        .flags(|flags| flags.clip = true)
        .size(Size::Fixed(size.0), Size::Fixed(size.1))
        .paint(Paint::Round { fill: Some(ColorToken::SurfaceField), radius: design.metric(M::RadiusR2Field), border })
}

fn row_node(id: String, name: String, (at, rows): (usize, usize), selected: bool, size: (f32, f32)) -> Node {
    let (w, h) = (Size::Fixed(size.0), Size::Fixed(size.1));
    Node::new(id, Role::TreeItem)
        .label(name)
        .value(format!("{} of {rows}", at + 1))
        .actions(&[Action::Click])
        .flags(|flags| flags.selected = selected)
        .layout(LayoutSpec { axis: Axis::Row, w, h, ..LayoutSpec::default() })
        .paint(Paint::Surface { kind: StyleKind::Row, radius: 0.0 })
}

fn bar(b: &mut Builder<'_>, id: &str, grid: &Grid, x: f32, y: f32, lane: f32) {
    b.begin(Node::deco().at(Rect::xywh(x, y, lane, grid.shown as f32 * grid.row_height)));
    scroll_bar(b, &format!("{id}.scroll"), "Scroll", &grid.scroll(), grid.offset());
    b.end();
}

pub(crate) fn draw_list(b: &mut Builder<'_>, part: &ListPart, grid: &Grid) {
    let d = b.design();
    let (list, height) = (&part.list, grid.row_height);
    let lane = d.metric(M::SizeDockScrollLaneW);
    let wide = (part.width - lane).max(1.0);
    let gap = d.metric(M::SpacingS3);
    let focused = b.interaction().focused.as_deref() == Some(list.id.as_str());
    b.begin(frame(&list.id, &list.name, list.rows, (part.width, grid.shown as f32 * height), focused, d));
    for (line, (at, row, widths)) in part.rows.iter().enumerate() {
        let name: String = row.words.iter().map(|words| words.text.as_str()).collect();
        let id = format!("{}.row-{at}", list.id);
        b.begin(Node::deco().at(Rect::xywh(0.0, line as f32 * height, wide, height)));
        b.begin(row_node(id, name.clone(), (*at, list.rows), grid.at == Some(*at), (wide, height)));
        b.leaf(Node::deco().size(Size::Fixed(gap + f32::from(row.level) * LEVEL), Size::Fixed(0.0)));
        if let Some(lanes) = &row.lanes {
            draw_lanes(b, lanes, height);
        }
        if let Some(on) = row.tick {
            draw::tick(b, &format!("{}.tick-{at}", list.id), &name, on, false);
            b.leaf(Node::deco().size(Size::Fixed(gap), Size::Fixed(0.0)));
        }
        for (words, width) in row.words.iter().zip(widths) {
            let (token, color) = style(words.look);
            let mut node = Node::deco().size(Size::Fixed(*width), Size::Fixed(height));
            if words.look == Look::Found {
                node = node.paint(Paint::Fill(ColorToken::AccentRowTint));
            }
            b.begin(node);
            b.leaf(draw::label(&words.text, token, Some(color)).size(Size::Fixed(*width), Size::Fixed(height)));
            if words.look == Look::Old {
                b.leaf(Node::deco().at(Rect::xywh(0.0, height / 2.0, *width, 1.0)).paint(Paint::Fill(color)));
            }
            b.end();
        }
        b.leaf(Node::deco().size(Size::Fill, Size::Fixed(0.0)));
        if let Some(button) = &row.button {
            draw::button(b, button, StyleKind::Ghost);
        }
        b.end();
        b.end();
    }
    bar(b, &list.id, grid, wide, 0.0, lane);
    b.end();
}

/// A piece of a graph, as high as the row, so that it goes on in the rows above and under it.
fn draw_lanes(b: &mut Builder<'_>, lanes: &Lanes, height: f32) {
    const LANE: f32 = 12.0;
    const DOT: f32 = 8.0;
    const COLORS: [ColorToken; 6] = [
        ColorToken::AccentBase,
        ColorToken::StatusSuccess,
        ColorToken::StatusWarning,
        ColorToken::StatusInfo,
        ColorToken::StatusError,
        ColorToken::TextSecondary,
    ];
    let d = b.design();
    let color = |number: u8| COLORS[usize::from(number) % COLORS.len()];
    let middle = |lane: u8| (f32::from(lane) + 0.5) * LANE;
    let mut list = DisplayList::default();
    for (lines, top) in [(&lanes.above, 0.0), (&lanes.below, height / 2.0)] {
        for (from, to, number) in lines {
            let (a, b) = (Point::new(middle(*from), top), Point::new(middle(*to), top + height / 2.0));
            list.push(Prim::Line { a, b, width: 2.0, color: d.color(color(*number)) });
        }
    }
    let width = f32::from(lanes.width) * LANE;
    b.begin(Node::deco().size(Size::Fixed(width + d.metric(M::SpacingS3)), Size::Fixed(height)));
    b.leaf(Node::deco().at(Rect::xywh(0.0, 0.0, width, height)).paint(Paint::Drawn(Arc::new(list))));
    let (lane, number) = lanes.dot;
    let dot = Rect::xywh(middle(lane) - DOT / 2.0, (height - DOT) / 2.0, DOT, DOT);
    b.leaf(Node::deco().at(dot).paint(Paint::Round { fill: Some(color(number)), radius: DOT / 2.0, border: None }));
    b.end();
}

pub(crate) fn draw_table(b: &mut Builder<'_>, part: &TablePart, grid: &Grid, edit: Option<&TextEdit>) {
    let d = b.design();
    let (table, height) = (&part.table, grid.row_height);
    let lane = d.metric(M::SizeDockScrollLaneW);
    let wide = (part.width - lane).max(1.0);
    let column_width = part.column_width(grid, d);
    let pad = d.metric(M::SpacingS3);
    let cell = |role, id: String| {
        let (w, h) = (Size::Fixed(column_width), Size::Fixed(height));
        Node::new(id, role).layout(LayoutSpec { w, h, pad: [pad, 0.0, pad, 0.0], ..LayoutSpec::default() })
    };
    let focused = b.interaction().focused.as_deref() == Some(table.id.as_str());
    b.begin(frame(&table.id, &table.name, table.rows, (part.width, (grid.shown + 1) as f32 * height), focused, d));
    b.begin(Node::deco().at(Rect::xywh(0.0, 0.0, wide, height)).paint(Paint::Fill(ColorToken::SurfaceRaised)));
    for (at, head) in table.heads.iter().enumerate().skip(grid.first_column).take(grid.columns_shown) {
        let (sign, sorted) = match head.sorted {
            Some(true) => (" \u{25B4}", "sorted from low to high"),
            Some(false) => (" \u{25BE}", "sorted from high to low"),
            None => ("", "not sorted"),
        };
        let node = cell(Role::Button, format!("{}.head-{at}", table.id))
            .label(head.label.as_str())
            .value(sorted)
            .actions(&[Action::Click, Action::Focus])
            .paint(Paint::Surface { kind: StyleKind::Ghost, radius: 0.0 });
        b.begin(node);
        let words = format!("{}{sign}", head.label);
        b.leaf(draw::label(&words, TextToken::BodyStrong, None).size(Size::Fill, Size::Fill));
        b.end();
    }
    b.end();
    for (line, (at, cells)) in part.rows.iter().enumerate() {
        b.begin(Node::deco().at(Rect::xywh(0.0, (line + 1) as f32 * height, wide, height)));
        let selected = grid.at == Some(*at);
        let id = format!("{}.row-{at}", table.id);
        b.begin(row_node(id, cells.join(", "), (*at, table.rows), selected, (wide, height)));
        for (place, words) in cells.iter().enumerate() {
            let column = grid.first_column + place;
            if let Some(edit) = edit.filter(|_| grid.editing == Some((*at, column))) {
                draw::field(b, edit, &cell_edit(&table.id), &table.heads[column].label, "", column_width);
                continue;
            }
            let border = (selected && focused && grid.column == column).then_some(ColorToken::FocusRing);
            let node = cell(Role::Label, format!("{}.cell-{at}-{column}", table.id))
                .label(words.as_str())
                .actions(&[Action::Click])
                .paint(Paint::Round { fill: None, radius: 0.0, border });
            b.begin(node);
            b.leaf(draw::label(words, TextToken::Body, Some(ColorToken::TextPrimary)).size(Size::Fill, Size::Fill));
            b.end();
        }
        b.end();
        b.end();
    }
    bar(b, &table.id, grid, wide, height, lane);
    b.end();
}

/// The id of the field in the cell that is typed in.
pub(crate) fn cell_edit(table: &str) -> String {
    format!("{table}.cell-edit")
}
