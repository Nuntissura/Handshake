//! What a person does in the lists and tables of a page.

use document_state::Actor;
use kumihimo_text::editor::{EditKind, TextEdit};
use kumihimo_ui::controls::Key;
use kumihimo_ui::design::Design;
use kumihimo_ui::geom::Point;
use kumihimo_ui::tokens::TextToken;

use crate::block::{Act, Block, Button};
use crate::grid::{cell_edit, Grid};
use crate::view::PageView;

impl PageView {
    /// The list or table at this point.
    pub(crate) fn grid_at(&mut self, at: Point) -> Option<(String, &mut Grid)> {
        let here = |id: &&String| self.bounds(id).is_some_and(|bounds| bounds.contains(at));
        let id = self.held.grids.keys().find(here)?.clone();
        let grid = self.held.grids.get_mut(&id)?;
        Some((id, grid))
    }

    /// A press on the scroll bar of a list. True: it was there.
    pub(crate) fn press_grid_bar(&mut self, at: Point, design: &Design) -> bool {
        let Some((id, _)) = self.grid_at(at) else { return false };
        let bar = self.bounds(&format!("{id}.scroll")).filter(|bar| bar.contains(at));
        let (Some(bar), Some(grid)) = (bar, self.held.grids.get_mut(&id)) else { return false };
        let (scroll, offset) = (grid.scroll(), grid.offset());
        if let Some(offset) = grid.drag.press(&scroll, design, bar, at, offset) {
            grid.set_offset(offset);
        }
        true
    }

    /// The pointer moved while it holds the scroll bar of a list. False: it holds none.
    pub(crate) fn drag_grid_bar(&mut self, at: Point, design: &Design) -> bool {
        let held = self.held.grids.iter().find(|(_, grid)| grid.drag.dragging()).map(|(id, _)| id.clone());
        let Some(id) = held else { return false };
        let bar = self.bounds(&format!("{id}.scroll"));
        if let (Some(bar), Some(grid)) = (bar, self.held.grids.get_mut(&id)) {
            if let Some(offset) = grid.drag.drag(&grid.scroll(), design, bar, at, grid.offset()) {
                grid.set_offset(offset);
            }
        }
        true
    }

    /// A key for the list or table `id`, or for the list that belongs to the field `id`.
    pub(crate) fn grid_key(&mut self, id: &str, key: Key, by: Actor) -> bool {
        let blocks = self.page.blocks();
        let Some(block) = find_grid(&blocks, id) else { return false };
        let (grid_id, own, edits) = match block {
            Block::List(list) => (list.id.clone(), list.id == id, false),
            Block::Table(table) => (table.id.clone(), true, table.edits),
            _ => return false,
        };
        let Some(grid) = self.held.grids.get_mut(&grid_id) else { return false };
        let (before, column) = (grid.at, grid.column);
        if grid.key(key, own) {
            if let Some(at) = grid.at.filter(|at| Some(*at) != before) {
                self.act(Act::Move(grid_id, at), by);
            }
            return true;
        }
        let Some(row) = before else { return false };
        match (key, block) {
            (Key::Enter | Key::F(2), _) if edits => self.edit_cell(&grid_id, row, column),
            (Key::Enter, _) => self.act(Act::Pick(grid_id, row), by),
            (Key::Space, Block::List(list)) if own => {
                let Some(on) = (list.row)(row).tick else { return false };
                self.act(Act::Tick(grid_id, row, !on), by);
            }
            _ => return false,
        }
        true
    }

    /// The table, row and column of the cell with this id.
    pub(crate) fn cell(&self, id: &str) -> Option<(String, usize, usize)> {
        let (table, cell) = id.rsplit_once(".cell-")?;
        let (row, column) = cell.split_once('-')?;
        let table = self.held.grids.contains_key(table).then(|| table.to_owned())?;
        Some((table, row.parse().ok()?, column.parse().ok()?))
    }

    /// Presses something in a list or table. False: it is not in one.
    pub(crate) fn activate_in_grid(&mut self, id: &str, by: Actor) -> bool {
        if let Some((table, row, column)) = self.cell(id) {
            if let Some(grid) = self.held.grids.get_mut(&table) {
                grid.go(row, column);
            }
            self.interaction.focused = Some(table.clone());
            self.act(Act::Move(table, row), by);
            return true;
        }
        let Some((grid_id, rest)) = id.rsplit_once('.') else { return false };
        let Some(grid) = self.held.grids.get_mut(grid_id) else { return false };
        let Some((what, number)) = rest.split_once('-') else { return false };
        let Ok(number) = number.parse::<usize>() else { return false };
        let grid_id = grid_id.to_owned();
        let act = match what {
            "row" => {
                let column = grid.column;
                grid.go(number, column);
                Act::Pick(grid_id.clone(), number)
            }
            "tick" => {
                let blocks = self.page.blocks();
                let Some(Block::List(list)) = find_grid(&blocks, &grid_id) else { return false };
                let on = number < list.rows && (list.row)(number).tick == Some(true);
                Act::Tick(grid_id.clone(), number, !on)
            }
            "head" => {
                self.act(Act::Sort(grid_id, number), by);
                return true;
            }
            _ => return false,
        };
        self.focus_grid(&grid_id);
        self.act(act, by);
        true
    }

    /// The list gets the focus, or stays with the field that it belongs to.
    fn focus_grid(&mut self, id: &str) {
        let field = match find_grid(&self.page.blocks(), id) {
            Some(Block::List(list)) => list.field.clone(),
            _ => None,
        };
        self.interaction.focused = Some(field.unwrap_or_else(|| id.to_owned()));
    }

    /// The button with this id at the end of a row in view.
    pub(crate) fn row_button(&self, id: &str) -> Option<Button> {
        let blocks = self.page.blocks();
        self.held.grids.iter().find_map(|(grid_id, grid)| {
            let Block::List(list) = find_grid(&blocks, grid_id)? else { return None };
            let rows = grid.in_view().take_while(|row| *row < list.rows);
            rows.filter_map(|row| (list.row)(row).button).find(|button| button.id == id)
        })
    }

    pub(crate) fn edit_cell(&mut self, table: &str, row: usize, column: usize) {
        let blocks = self.page.blocks();
        let Some(Block::Table(data)) = find_grid(&blocks, table) else { return };
        if !data.edits || row >= data.rows || column >= data.heads.len() {
            return;
        }
        let Some(edit) = TextEdit::new(EditKind::Line, &(data.cell)(row, column), TextToken::Body) else {
            self.refused = Some("This value is too long or has more than one line. It cannot be changed here.".to_owned());
            return;
        };
        if let Some(grid) = self.held.grids.get_mut(table) {
            grid.go(row, column);
            grid.editing = Some((row, column));
            let id = cell_edit(table);
            self.held.edits.insert(id.clone(), edit);
            self.interaction.focused = Some(id);
        }
    }

    /// The table with a cell that is typed in.
    pub(crate) fn edited_table(&self) -> Option<String> {
        self.held.grids.iter().find(|(_, grid)| grid.editing.is_some()).map(|(id, _)| id.clone())
    }

    /// A press elsewhere keeps what was typed in a cell.
    pub(crate) fn leave_cell(&mut self, pressed: Option<&str>, by: Actor) {
        let Some(table) = self.edited_table().filter(|table| Some(cell_edit(table).as_str()) != pressed) else { return };
        self.end_cell_edit(&table, true, by);
        if let Some(pressed) = pressed {
            self.interaction.focused = Some(pressed.to_owned());
        }
    }

    pub(crate) fn end_cell_edit(&mut self, table: &str, keep: bool, by: Actor) {
        let cell = self.held.grids.get_mut(table).and_then(|grid| grid.editing.take());
        let edit = self.held.edits.remove(&cell_edit(table));
        self.interaction.focused = Some(table.to_owned());
        if let (Some((row, column)), Some(edit), true) = (cell, edit, keep) {
            self.act(Act::Edit(table.to_owned(), row, column, edit.text().to_owned()), by);
        }
    }
}

/// The list or table with this id, or the list that belongs to the field with this id.
fn find_grid<'a>(blocks: &'a [Block], wanted: &str) -> Option<&'a Block> {
    blocks.iter().find_map(|block| match block {
        Block::Card(card) => find_grid(&card.blocks, wanted),
        Block::List(list) if list.id == wanted || list.field.as_deref() == Some(wanted) => Some(block),
        Block::Table(table) if table.id == wanted => Some(block),
        _ => None,
    })
}
