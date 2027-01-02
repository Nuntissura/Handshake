//! Keys, text and the pointer.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use handshake_code_documents::{Actor, FileInfo};
use handshake_code_editor_explorer::{Keys, Kind, Move, Row};
use handshake_shell_part::{OpenTarget, PartContext, Spot};
use handshake_shell_window::Origin;
use kumihimo_text::editor::Outcome;
use kumihimo_ui::controls::{Key, Mods};
use kumihimo_ui::geom::Point;

use crate::foot::{MESSAGE, NO, YES};
use crate::lines::{lines, Line};
use crate::part::{actor, ExplorerPart, Typing};

/// So far the pointer goes before a press becomes dragging.
const DRAG_STARTS: f32 = 4.0;
/// Dragged files stay so long over a closed folder before it opens.
const OPENS_AFTER: Duration = Duration::from_millis(500);

/// A press on a row, which may become dragging.
pub(crate) struct Dragged {
    from: Point,
    pub path: PathBuf,
    pub active: bool,
    pub at: Point,
    /// The folder under the pointer, and since when.
    pub over: Option<(PathBuf, Instant)>,
}

impl ExplorerPart {
    pub(crate) fn row_of(&mut self, line: Line) -> Option<Row> {
        let Line::Row(number) = line else { return None };
        self.explorer.rows().get(number).cloned()
    }

    pub(crate) fn line_of(&mut self, path: &Path) -> Option<usize> {
        let number = self.explorer.rows().iter().position(|row| row.path == path && row.kind != Kind::Note)?;
        self.lines.iter().position(|line| *line == Line::Row(number))
    }

    /// The place of the line with the keyboard.
    pub(crate) fn key_line(&mut self) -> Option<usize> {
        if let Some(at) = self.at {
            return self.lines.iter().position(|line| *line == at);
        }
        let focus = self.explorer.focus()?.to_owned();
        self.line_of(&focus)
    }

    pub(crate) fn show_line(&mut self, line: usize) {
        let (top, row, view) = (line as f64 * f64::from(self.row), f64::from(self.row), f64::from(self.view_height()));
        if top < self.offset {
            self.offset = top;
        } else if top + row > self.offset + view {
            self.offset = top + row - view;
        }
    }

    /// The line under a point of the part.
    fn line_at(&self, at: Point) -> Option<Line> {
        let inside = at.y >= self.head && at.y < self.head + self.view_height() && at.x >= 0.0 && at.x < self.size.0 - self.lane;
        let line = ((f64::from(at.y - self.head) + self.offset) / f64::from(self.row)) as usize;
        self.lines.get(line).copied().filter(|_| inside)
    }

    pub(crate) fn open(&self, path: PathBuf, context: &mut PartContext<'_>) {
        context.open(match self.explorer.record(&path) {
            Some((kind, id)) => OpenTarget::Record { kind, id },
            None => OpenTarget::File { path: self.explorer.disk_path(&path).unwrap_or(path), line: None, column: None },
        });
    }

    /// One click shows a file in a tab that gives way to the next one. A double click or Enter keeps it.
    fn open_or_look(&self, path: PathBuf, context: &mut PartContext<'_>) {
        if self.looks && !self.explorer.is_in_place(&path) {
            self.files.open_preview(&path);
            context.show("text");
        } else {
            self.open(path, context);
        }
    }

    /// Whether a folder or a place is open.
    pub(crate) fn has_tree(&self) -> bool {
        self.explorer.roots().next().is_some()
    }

    /// A click or Enter on a line.
    pub(crate) fn press(&mut self, line: Line, keys: Keys, context: &mut PartContext<'_>) {
        self.error = None;
        self.at = Some(line);
        match line {
            Line::Row(_) => {
                let Some(row) = self.row_of(line).filter(|row| row.kind != Kind::Note) else { return };
                self.at = None;
                self.explorer.click(&row.path, keys);
                if matches!(row.kind, Kind::File { .. }) && keys == Keys::default() {
                    self.open_or_look(row.path, context);
                }
            }
            Line::Open(file) => match self.around.open.get(file) {
                Some(FileInfo { path: Some(path), .. }) => self.open_or_look(path.clone(), context),
                Some(file) => self.files.set_front(Some(file.id)),
                None => {}
            },
            Line::OpenHead => self.open_shown = !self.open_shown,
            Line::ChooseFolder => self.choose_folder(false, context.origin),
            Line::Recent(folder) => {
                if let Some(folder) = self.around.recent_folders.get(folder) {
                    self.error = self.files.open_folder(folder.clone(), actor(context.origin)).err();
                }
            }
            Line::FoldersHead | Line::NoFolder | Line::New { .. } | Line::NothingFound => {}
        }
    }

    /// A button or a line with this id.
    pub(crate) fn press_id(&mut self, id: &str, keys: Keys, context: &mut PartContext<'_>) {
        match id {
            YES => self.answer(true, context.origin),
            NO => self.answer(false, context.origin),
            MESSAGE => self.error = None,
            _ => {
                if let Some(line) = self.line_with(id) {
                    self.press(line, keys, context);
                }
            }
        }
    }

    pub(crate) fn key(&mut self, key: Key, mods: Mods, context: &mut PartContext<'_>) {
        if self.question.is_some() {
            return match key {
                Key::Enter => self.answer(true, context.origin),
                Key::Escape => self.answer(false, context.origin),
                _ => {}
            };
        }
        if let Some(typing) = self.typing {
            return self.key_in_field(typing, key, mods, context);
        }
        if mods.command || mods.alt {
            return;
        }
        let keys = Keys { ctrl: false, shift: mods.shift };
        let page = ((self.view_height() / self.row) as isize - 1).max(1);
        let step = match key {
            Key::Up => Move::Up,
            Key::Down => Move::Down,
            Key::Left => Move::Left,
            Key::Right => Move::Right,
            Key::Home => Move::First,
            Key::End => Move::Last,
            Key::PageUp => Move::By(-page),
            Key::PageDown => Move::By(page),
            Key::Enter => {
                if let Some(line) = self.key_line().and_then(|at| self.lines.get(at).copied()) {
                    self.press(line, Keys::default(), context);
                }
                return;
            }
            Key::Menu => return self.menu_at_key(context),
            Key::Escape => {
                if self.error.take().is_none() {
                    self.clear_filter();
                }
                return;
            }
            _ => return,
        };
        self.step(step, keys);
        self.reveal_key_line();
    }

    /// Delete on a line of the open files closes the file.
    pub(crate) fn close_open_file(&mut self) -> bool {
        let Some(Line::Open(file)) = self.at else { return false };
        if let Some(file) = self.around.open.get(file) {
            self.error = self.files.close(file.id).err();
        }
        true
    }

    // The fields.

    fn key_in_field(&mut self, typing: Typing, key: Key, mods: Mods, context: &mut PartContext<'_>) {
        let Some(field) = self.field() else { return self.typing = None };
        let composing = field.edit.composing();
        match (typing, key) {
            (Typing::Name, Key::Escape) if !composing => return self.cancel_name(),
            (Typing::Filter, Key::Escape) if !composing => return self.clear_filter(),
            (Typing::Filter, Key::Down | Key::Enter) if !composing => {
                self.typing = None;
                self.at = None;
                if self.key_line().is_none() {
                    self.explorer.step(Move::First, Keys::default());
                }
                return self.reveal_key_line();
            }
            _ => {}
        }
        let outcome = field.key(context.design, context.text, key, mods);
        self.typed(outcome, context);
    }

    pub(crate) fn field(&mut self) -> Option<&mut crate::field::Field> {
        match self.typing? {
            Typing::Filter => self.filter.as_mut(),
            Typing::Name => self.name.as_mut(),
        }
    }

    /// Text was typed. In the tree it begins the filter.
    pub(crate) fn text(&mut self, text: &str, context: &mut PartContext<'_>) {
        if self.question.is_some() {
            return;
        }
        if self.typing.is_none() {
            if text.trim().is_empty() || !self.has_tree() {
                return;
            }
            self.typing = Some(Typing::Filter);
        }
        if let Some(field) = self.field() {
            let outcome = field.edit.insert(text);
            self.typed(outcome, context);
        }
    }

    pub(crate) fn typed(&mut self, mut outcome: Outcome, context: &mut PartContext<'_>) {
        let Some(typing) = self.typing else { return };
        let Some(field) = self.field() else { return };
        if outcome.paste {
            if let Ok(Some(text)) = context.paste() {
                // A name has one line.
                let lines: Vec<_> = text.split(['\r', '\n']).filter(|line| !line.is_empty()).collect();
                outcome = field.edit.insert(&lines.join(" "));
            }
        }
        if outcome.changed && actor(context.origin) != Actor::Person {
            field.by_model = true;
        }
        let text = field.edit.text().to_owned();
        if outcome.copy.as_ref().is_some_and(|text| context.copy(text).is_err()) {
            self.error = Some("This could not be copied. Another program may be using the clipboard.".to_owned());
        }
        match typing {
            Typing::Filter if outcome.changed => {
                self.explorer.filter(&text);
                self.offset = 0.0;
            }
            Typing::Name if outcome.submit => self.finish_name(context.origin),
            _ => {}
        }
    }

    pub(crate) fn clear_filter(&mut self) {
        self.typing = None;
        if let Some(filter) = &mut self.filter {
            // The tree is told below.
            let _ = filter.edit.set_text("");
        }
        if !self.explorer.typed().is_empty() {
            self.explorer.filter("");
        }
    }

    // The arrow keys.

    /// The lines above the tree and the tree itself are one list for the arrow keys.
    fn step(&mut self, step: Move, keys: Keys) {
        let can_stop = |line: &Line| {
            !matches!(line, Line::FoldersHead | Line::NoFolder | Line::NothingFound | Line::New { .. })
        };
        let Some(here) = self.key_line() else {
            self.at = self.lines.iter().copied().find(can_stop).filter(|line| !matches!(line, Line::Row(_)));
            if self.at.is_none() {
                self.explorer.step(Move::First, keys);
            }
            return;
        };
        let first_row = self.lines.iter().position(|line| matches!(line, Line::Row(_)));
        let in_tree = matches!(self.lines[here], Line::Row(_));
        if in_tree && !(step == Move::Up && first_row == Some(here)) {
            return self.explorer.step(step, keys);
        }
        if let (Line::OpenHead, Move::Left | Move::Right) = (self.lines[here], step) {
            return self.open_shown = step == Move::Right;
        }
        let to = match step {
            Move::Up => self.lines[..here].iter().rposition(can_stop),
            Move::Down => self.lines[here + 1..].iter().position(can_stop).map(|more| here + 1 + more),
            Move::First => self.lines.iter().position(can_stop),
            Move::Last => self.lines.iter().rposition(can_stop),
            Move::By(rows) => {
                let to = here.saturating_add_signed(rows).min(self.lines.len() - 1);
                self.lines[..=to].iter().rposition(can_stop)
            }
            Move::Left | Move::Right => None,
        };
        if let Some(line) = to.map(|to| self.lines[to]) {
            self.go_to(line);
        }
    }

    pub(crate) fn go_to(&mut self, line: Line) {
        self.at = Some(line);
        if let Some(row) = self.row_of(line) {
            self.at = None;
            self.explorer.point(Some(&row.path));
        }
    }

    fn reveal_key_line(&mut self) {
        self.lines = lines(&mut self.explorer, &self.around, self.open_shown);
        if let Some(at) = self.key_line() {
            self.show_line(at);
        }
        self.interaction.focus_visible = true;
    }

    // The pointer.

    pub(crate) fn pointer_down(&mut self, at: Point, clicks: u32, mods: Mods, context: &mut PartContext<'_>) {
        if self.bar().contains(at) {
            let (scroll, bar) = (self.scroll(), self.bar());
            if let Some(offset) = self.drag.press(&scroll, context.design, bar, at, self.offset) {
                self.offset = offset;
            }
            return;
        }
        for typing in [Typing::Name, Typing::Filter] {
            let field = if typing == Typing::Name { self.name.as_mut() } else { self.filter.as_mut() };
            if let Some(field) = field.filter(|field| field.area.contains(at)) {
                field.press(context.design, at, clicks, mods.shift);
                self.typing = Some(typing);
                return;
            }
        }
        if self.name.is_some() {
            // As in VS Code, a click elsewhere takes the name.
            self.finish_name(context.origin);
        }
        self.typing = None;
        self.interaction.pointer_down(self.panel.tree(), at);
        self.dragged = None;
        self.looks = clicks < 2;
        let row = self.line_at(at).and_then(|line| self.row_of(line));
        if let Some(row) = row.filter(|row| self.can_drag(row.kind) && !mods.command && !mods.shift) {
            self.dragged = Some(Dragged { from: at, path: row.path, active: false, at, over: None });
        }
    }

    pub(crate) fn pointer_moved(&mut self, at: Point, context: &mut PartContext<'_>) {
        if self.drag.dragging() {
            let (scroll, bar) = (self.scroll(), self.bar());
            if let Some(offset) = self.drag.drag(&scroll, context.design, bar, at, self.offset) {
                self.offset = offset;
                context.redraw();
            }
            return;
        }
        if let Some(field) = [&mut self.name, &mut self.filter].into_iter().flatten().find(|field| field.dragging) {
            field.drag(context.design, at);
            return context.redraw();
        }
        if let Some(dragged) = &mut self.dragged {
            dragged.at = at;
            let (x, y) = (at.x - dragged.from.x, at.y - dragged.from.y);
            if !dragged.active && x.hypot(y) >= DRAG_STARTS {
                dragged.active = true;
                // The press is no click any more.
                self.interaction.pressed = None;
            }
            if let Some(dragged) = self.dragged.take_if(|dragged| dragged.active && !(0.0..self.size.0).contains(&at.x)) {
                // Another part can take the files and notes, for example a note.
                let target = |path: PathBuf| match self.explorer.record(&path) {
                    Some((kind, id)) => Some(OpenTarget::Record { kind, id }),
                    // A folder of a place is nothing for another part.
                    None => Some(OpenTarget::File { path: self.explorer.disk_path(&path)?, line: None, column: None }),
                };
                context.carry(self.explorer.meant(Some(&dragged.path)).into_iter().filter_map(target).collect());
                return context.redraw();
            }
            if self.dragged.as_ref().is_some_and(|dragged| dragged.active) {
                let into = self.folder_at(at);
                if let Some(dragged) = &mut self.dragged {
                    if dragged.over.as_ref().map(|(path, _)| path) != into.as_ref() {
                        dragged.over = into.map(|into| (into, Instant::now()));
                    }
                }
                return context.redraw();
            }
        }
        if self.interaction.pointer_move(self.panel.tree(), at) {
            context.redraw();
        }
    }

    pub(crate) fn pointer_up(&mut self, at: Point, mods: Mods, context: &mut PartContext<'_>) {
        self.drag.end();
        for field in [&mut self.name, &mut self.filter].into_iter().flatten() {
            if field.dragging {
                return field.release();
            }
        }
        if let Some(dragged) = self.dragged.take().filter(|dragged| dragged.active) {
            self.interaction.pressed = None;
            if let Some(into) = self.folder_at(at) {
                let paths = self.explorer.meant(Some(&dragged.path));
                self.dropped(paths, into, mods.command, context.origin);
            }
            return;
        }
        if let Some(id) = self.interaction.pointer_up(self.panel.tree(), at) {
            self.press_id(&id, Keys { ctrl: mods.command, shift: mods.shift }, context);
        }
        self.looks = false;
    }

    /// The right mouse button, or the menu key at the line with the keyboard.
    pub(crate) fn menu(&mut self, at: Point, context: &mut PartContext<'_>) {
        if self.question.is_some() || !self.has_tree() || at.y < self.head {
            return;
        }
        if self.name.is_some() {
            self.cancel_name();
        }
        self.typing = None;
        let row = match self.line_at(at) {
            Some(line @ Line::Row(_)) => self.row_of(line).filter(|row| row.kind != Kind::Note),
            Some(_) => return,
            None => None,
        };
        self.at = None;
        self.explorer.point(row.as_ref().map(|row| row.path.as_path()));
        let without: &[&str] = match row.map(|row| row.kind) {
            Some(Kind::File { .. }) => {
                &["explorer_new_file", "explorer_new_folder", "explorer_find_in_folder", "add_folder", "remove_folder"]
            }
            Some(Kind::Folder { .. }) => &["explorer_open_to_side", "explorer_select_to_compare", "add_folder", "remove_folder"],
            Some(Kind::Root { .. }) => {
                &["explorer_open_to_side", "explorer_select_to_compare", "explorer_cut", "explorer_rename", "explorer_delete"]
            }
            _ => &[
                "explorer_open_to_side",
                "explorer_select_to_compare",
                "explorer_cut",
                "explorer_copy",
                "explorer_copy_path",
                "explorer_copy_relative_path",
                "explorer_reveal",
                "explorer_rename",
                "explorer_delete",
                "remove_folder",
            ],
        };
        let mut without = without.to_vec();
        if self.explorer.focus().is_some_and(|path| self.explorer.is_in_place(path)) {
            // These are about files on the disk.
            without.extend(["explorer_copy_path", "explorer_copy_relative_path"]);
            if !self.explorer.focus().is_some_and(|path| self.explorer.disk_path(path).is_some()) {
                without.push("explorer_reveal");
            }
            without.extend(["explorer_terminal", "explorer_find_in_folder", "remove_folder"]);
        }
        if !self.explorer.focus().is_some_and(|path| self.explorer.uses(path).is_some()) {
            without.push("explorer_show_uses");
        }
        let file = self.file_to_compare();
        if self.to_compare.is_none() || file.is_none() || self.to_compare == file {
            without.push("explorer_compare_with_selected");
        }
        if self.pair_to_compare().is_none() {
            without.push("explorer_compare_selected");
        }
        if file.is_none() {
            without.push("explorer_select_to_compare");
        }
        context.menu(Spot::FileTree, at, &without);
    }

    fn menu_at_key(&mut self, context: &mut PartContext<'_>) {
        let Some(line) = self.key_line() else { return };
        self.show_line(line);
        let top = (line as f64 * f64::from(self.row) - self.offset) as f32;
        self.menu(Point::new(self.row, self.head + top + self.row / 2.0), context);
    }

    /// The folder that files go into when they are dropped here.
    pub(crate) fn folder_at(&mut self, at: Point) -> Option<PathBuf> {
        let inside = at.x >= 0.0 && at.x < self.size.0 && at.y >= self.head && at.y < self.head + self.view_height();
        if !inside {
            return None;
        }
        match self.line_at(at) {
            Some(line @ Line::Row(_)) => {
                let row = self.row_of(line)?;
                self.explorer.target(Some(&row.path))
            }
            Some(_) => None,
            // The empty room under the tree.
            None => self.explorer.roots().last().map(Path::to_owned),
        }
    }

    /// Files came from another program.
    pub(crate) fn files_dropped(&mut self, at: Point, paths: &[PathBuf], origin: Origin) {
        self.error = None;
        if self.around.folders.is_empty() {
            // As in VS Code, a folder that is dropped on an empty tree is opened.
            for folder in paths.iter().filter(|path| path.is_dir()) {
                if let Err(error) = self.files.add_folder(folder.clone(), actor(origin)) {
                    self.error = Some(error);
                }
            }
        } else if let Some(into) = self.folder_at(at) {
            self.dropped(paths.to_vec(), into, true, origin);
        }
    }

    /// While files are dragged: opens the folder under the pointer after a moment, and scrolls at the edges. Says when
    /// to look again.
    pub(crate) fn go_on_dragging(&mut self, now: Instant) -> Option<Duration> {
        let (top, bottom) = (self.head, self.head + self.view_height());
        let dragged = self.dragged.as_mut().filter(|dragged| dragged.active)?;
        if let Some((folder, since)) = &dragged.over {
            if now.saturating_duration_since(*since) >= OPENS_AFTER {
                let folder = folder.clone();
                let closed = |row: &&Row| row.path == folder && matches!(row.kind, Kind::Folder { open: false } | Kind::Root { open: false });
                dragged.over = Some((folder.clone(), now));
                if self.explorer.rows().iter().any(|row| closed(&row)) {
                    self.explorer.toggle(&folder);
                }
            }
        }
        let y = self.dragged.as_ref()?.at.y;
        let step = f64::from(self.row) / 2.0;
        if y < top + self.row {
            self.offset -= step;
        } else if y > bottom - self.row {
            self.offset += step;
        }
        Some(Duration::from_millis(50))
    }
}
