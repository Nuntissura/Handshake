//! The tree as Cabinet holds it: what is open, selected and has the keyboard, and which rows follow from that.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use cabinet::{
    Cabinet, ChildrenState, Entry, EntryId, EntryKind, Navigation, Operation, SelectionModifiers, VisibleRow,
};
use cabinet_host::State;

use crate::{Edit, Keys, Kind, Row, Work};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum What {
    /// One of several opened folders.
    Root,
    Folder,
    /// `nests`: other files are shown under it.
    File { nests: bool },
}

/// What Cabinet does not keep about an entry.
#[derive(Debug)]
pub(crate) struct Line {
    pub what: What,
    pub path: PathBuf,
    /// The folders of the line, which are read while it is open.
    pub dirs: Vec<PathBuf>,
    pub ignored: bool,
    /// Bytes of the name at which the letters of the filter start.
    pub found: Vec<usize>,
}

/// Everything that was read, as entries for Cabinet.
#[derive(Default)]
pub(crate) struct Lines {
    entries: Vec<Entry>,
    lines: HashMap<EntryId, Line>,
    ids: HashMap<PathBuf, EntryId>,
    /// The state of the only opened folder, which has no row of its own.
    top: Option<(PathBuf, ChildrenState)>,
}

impl Lines {
    /// Adds a line under another one; the answer is its place. The line keeps its identity while folders join it.
    pub fn add(&mut self, under: Option<usize>, name: String, line: Line) -> usize {
        let first = line.dirs.first().unwrap_or(&line.path);
        // Debug writes what is no Unicode in such a way that two names stay two.
        let mut id = first.to_str().map_or_else(|| format!("{first:?}"), str::to_owned);
        while self.lines.contains_key(&id) {
            id.push('\n');
        }
        let parent = under.map(|under| self.entries[under].id.clone());
        // Cabinet shows entries with others under them first. Files can have files under them here, so for Cabinet
        // everything is a folder, and the order is the one in which the lines come.
        let mut entry = Entry::new(id.clone(), parent, name, EntryKind::Folder);
        entry.order = self.entries.len() as i64;
        let is_file = matches!(line.what, What::File { .. });
        entry.capabilities.accept_children = !is_file;
        entry.capabilities.create = !is_file;
        let is_root = line.what == What::Root;
        (entry.capabilities.move_entry, entry.capabilities.rename, entry.capabilities.delete) = (!is_root, !is_root, !is_root);
        if is_root {
            self.ids.insert(line.path.clone(), id.clone());
        }
        for path in line.dirs.iter().chain([&line.path]) {
            self.ids.entry(path.clone()).or_insert_with(|| id.clone());
        }
        self.lines.insert(id, line);
        self.entries.push(entry);
        self.entries.len() - 1
    }

    /// Why nothing is shown in the folder of this line; without a line, in the only opened folder.
    pub fn state(&mut self, of: Option<usize>, dir: &Path, state: ChildrenState) {
        match of {
            Some(of) => self.entries[of].children = state,
            None => self.top = Some((dir.to_owned(), state)),
        }
    }
}

#[derive(Default)]
pub(crate) struct Shown {
    cabinet: State,
    lines: Lines,
    revision: u64,
    /// Nothing has the keyboard. Cabinet always keeps the last one.
    nowhere: bool,
    /// What Cabinet's draft stands for, and for something new the name to begin with.
    edit: Option<(Edit, &'static str)>,
}

/// Where a name is being typed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Draft {
    /// Something new stands before this row; a renamed entry is this row.
    pub row: usize,
    pub depth: usize,
}

const ONLY: SelectionModifiers = SelectionModifiers { toggle: false, range: false };
const TOGGLE: SelectionModifiers = SelectionModifiers { toggle: true, range: false };
const RANGE: SelectionModifiers = SelectionModifiers { toggle: false, range: true };

impl Shown {
    /// Takes in what was read. What was there stays open, selected and focused; `opens` says which new lines are open.
    pub fn set(&mut self, mut lines: Lines, opens: impl Fn(&Line) -> bool) -> Result<(), String> {
        let is_new = |id: &&EntryId| !self.lines.lines.contains_key(*id);
        let new: Vec<EntryId> = lines.lines.keys().filter(is_new).filter(|id| opens(&lines.lines[*id])).cloned().collect();
        self.revision += 1;
        let entries = std::mem::take(&mut lines.entries);
        self.cabinet.sync("files".to_owned(), 0, self.revision, entries, false)?;
        self.lines = lines;
        for id in &new {
            self.cabinet.projection_expand(id, true)?;
        }
        let bare = |(id, line): (&EntryId, &Line)| (line.what == What::File { nests: false }).then(|| id.clone());
        let bare: Vec<EntryId> = self.lines.lines.iter().filter_map(bare).filter(|id| self.is_open(id)).collect();
        bare.iter().try_for_each(|id| self.cabinet.projection_expand(id, false))?;
        // What is in the folder can have become known only now.
        if let Some((name, kind, parent)) = self.new_name() {
            let free = self.model().map(|model| model.free_name(parent.as_deref(), name, kind));
            *self.cabinet.edit_text_mut() = free.unwrap_or_default();
        }
        Ok(())
    }

    /// Something new that is being named: the name to begin with, its kind and its folder.
    fn new_name(&self) -> Option<(&'static str, EntryKind, Option<EntryId>)> {
        match (self.cabinet.edit()?, &self.edit) {
            (cabinet::interaction::Edit::Create { parent, kind }, Some((_, name))) => Some((*name, *kind, parent.clone())),
            _ => None,
        }
    }

    /// A name is typed in the tree. `name` is the one to begin with for something new; what is free there is then
    /// [`Self::proposed`].
    pub fn begin(&mut self, edit: Edit, name: &'static str) -> Result<(), String> {
        let id = |path: &Path| self.lines.ids.get(path).cloned();
        match &edit {
            // The only opened folder has no line.
            Edit::NewFile { dir } => self.cabinet.begin_new(id(dir), EntryKind::Leaf, name)?,
            Edit::NewFolder { dir } => self.cabinet.begin_new(id(dir), EntryKind::Folder, name)?,
            Edit::Rename { path } => {
                let id = id(path).ok_or("It is not in the tree any more.")?;
                self.cabinet.begin_rename(id, None)?;
            }
        }
        self.edit = Some((edit, name));
        Ok(())
    }

    /// `None` also when the entry or its folder went away while its name was typed.
    pub fn editing(&self) -> Option<&Edit> {
        self.cabinet.edit()?;
        self.edit.as_ref().map(|(edit, _)| edit)
    }

    pub fn proposed(&self) -> Option<&str> {
        self.new_name().map(|_| self.cabinet.edit_text())
    }

    /// Why typing ended by itself.
    pub fn edit_error(&self) -> Option<&str> {
        self.cabinet.last_error()
    }

    pub fn cancel_edit(&mut self) {
        self.edit = None;
        self.cabinet.cancel_edit();
    }

    /// The typed name as work. Cabinet refuses it when the entry became another one meanwhile.
    pub fn finish_edit(&mut self, name: &str) -> Result<Option<Work>, String> {
        *self.cabinet.edit_text_mut() = name.to_owned();
        let finished = self.cabinet.finish_edit();
        let edit = self.edit.take();
        self.cabinet.cancel_edit();
        let (Some(finished), Some((edit, _))) = (finished?, edit) else { return Ok(None) };
        Ok(match (finished.operation, edit) {
            (Operation::Create { name, .. }, Edit::NewFile { dir }) => Some(Work::NewFile { dir, name }),
            (Operation::Create { name, .. }, Edit::NewFolder { dir }) => Some(Work::NewFolder { dir, name }),
            (Operation::Rename { name, .. }, Edit::Rename { path }) => Some(Work::Rename { path, name }),
            _ => None,
        })
    }

    /// `rows` are those of [`Self::rows`], which has more of them than Cabinet: why a folder shows nothing.
    pub fn draft(&self, rows: &[Row]) -> Option<Draft> {
        let draft = self.cabinet.draft_row()?;
        let at = if draft.is_new { draft.index.checked_sub(1) } else { Some(draft.index) };
        let Some(at) = at else { return Some(Draft { row: 0, depth: draft.depth }) };
        let path = &self.line(&self.visible().get(at)?.id)?.path;
        let row = rows.iter().position(|row| row.kind != Kind::Note && row.path == *path)?;
        Some(Draft { row: row + usize::from(draft.is_new), depth: draft.depth })
    }

    fn model(&self) -> Option<&Cabinet> {
        self.cabinet.model()
    }

    fn is_open(&self, id: &str) -> bool {
        self.model().is_some_and(|model| model.expanded(id))
    }

    fn visible(&self) -> Vec<VisibleRow> {
        self.model().map(Cabinet::rows).unwrap_or_default()
    }

    fn line(&self, id: &str) -> Option<&Line> {
        self.lines.lines.get(id)
    }

    pub fn has(&self, path: &Path) -> bool {
        self.lines.ids.contains_key(path)
    }

    pub fn what(&self, path: &Path) -> Option<What> {
        Some(self.line(self.lines.ids.get(path)?)?.what)
    }

    pub fn rows(&self) -> Vec<Row> {
        let mut rows: Vec<Row> = self.lines.top.iter().filter_map(|(dir, state)| note(dir, state, 0)).collect();
        let Some(model) = self.model() else { return rows };
        for VisibleRow { id, depth } in self.visible() {
            let (Some(entry), Some(line)) = (model.entry(&id), self.line(&id)) else { continue };
            let open = model.expanded(&id);
            let kind = match line.what {
                What::Root => Kind::Root { open },
                What::Folder => Kind::Folder { open },
                What::File { nests } => Kind::File { nested: nests.then_some(open) },
            };
            let (path, name, found) = (line.path.clone(), entry.label.clone(), line.found.clone());
            rows.push(Row { kind, path, name, depth, ignored: line.ignored, found });
            if open {
                rows.extend(note(&line.path, &entry.children, depth + 1));
            }
        }
        rows
    }

    /// The folders of every line, and whether the line is open.
    pub fn folders(&self) -> impl Iterator<Item = (&Path, bool)> {
        self.lines.lines.iter().flat_map(|(id, line)| {
            let open = self.is_open(id);
            line.dirs.iter().map(move |dir| (dir.as_path(), open))
        })
    }

    /// False: nothing changed.
    pub fn open(&mut self, path: &Path, open: bool) -> bool {
        let Some(id) = self.lines.ids.get(path) else { return false };
        self.is_open(id) != open && self.cabinet.projection_expand(id, open).is_ok()
    }

    pub fn turn(&mut self, path: &Path) {
        if let Some(id) = self.lines.ids.get(path) {
            let open = !self.is_open(id);
            let _ = self.cabinet.projection_expand(id, open);
        }
    }

    /// Closes everything but the opened folders themselves.
    pub fn close_all(&mut self) {
        let open = |(id, line): (&EntryId, &Line)| (line.what != What::Root && self.is_open(id)).then(|| id.clone());
        let open: Vec<EntryId> = self.lines.lines.iter().filter_map(open).collect();
        for id in open {
            let _ = self.cabinet.projection_expand(&id, false);
        }
    }

    fn select(&mut self, id: &str, how: SelectionModifiers) -> bool {
        let selected = self.cabinet.select(id, how).is_ok();
        self.nowhere &= !selected;
        selected
    }

    /// The row gets the keyboard, and the selection stays.
    fn focus_on(&mut self, id: &str) -> bool {
        // Cabinet moves both together; twice turned is the selection of before.
        self.select(id, TOGGLE) && self.select(id, TOGGLE)
    }

    pub fn pick(&mut self, path: &Path, keys: Keys) {
        if let Some(id) = self.lines.ids.get(path).cloned() {
            self.select(&id, SelectionModifiers { toggle: keys.ctrl, range: keys.shift && !self.nowhere });
        }
    }

    pub fn point(&mut self, path: Option<&Path>) {
        match path {
            Some(path) if self.is_picked(path) => {
                if let Some(id) = self.lines.ids.get(path).cloned() {
                    self.focus_on(&id);
                }
            }
            Some(path) => self.pick(path, Keys::default()),
            None => {
                if let Some(first) = self.visible().first() {
                    self.select(&first.id, ONLY);
                    self.select(&first.id, TOGGLE);
                }
                self.nowhere = true;
            }
        }
    }

    pub fn pick_all(&mut self) {
        let focus = self.focused().map(str::to_owned);
        let rows = self.visible();
        if let (Some(first), Some(last)) = (rows.first(), rows.last()) {
            self.select(&first.id, ONLY);
            self.select(&last.id, RANGE);
            self.nowhere = !focus.is_some_and(|focus| self.focus_on(&focus));
        }
    }

    /// Opens everything above the first and selects them all. False: the first is not there yet.
    pub fn show(&mut self, paths: &[PathBuf]) -> bool {
        let ids: Vec<EntryId> = paths.iter().filter_map(|path| self.lines.ids.get(path)).cloned().collect();
        let (Some(first), Some(path)) = (ids.first(), paths.first()) else { return false };
        if !self.has(path) || self.cabinet.reveal(first).is_err() {
            return false;
        }
        self.nowhere = false;
        for id in &ids[1..] {
            if id != first {
                self.select(id, TOGGLE);
            }
        }
        true
    }

    /// An arrow key, Home or End. The answer is the row with the keyboard.
    pub fn go(&mut self, to: Navigation, shift: bool) -> Option<PathBuf> {
        let here = self.place()?;
        let id = self.visible()[here].id.clone();
        let bare = self.line(&id).is_some_and(|line| line.what == What::File { nests: false });
        if !(bare && to == Navigation::Right) {
            self.cabinet.navigate(&id, to, if shift { RANGE } else { ONLY });
            // The caller draws the rows again after every step.
            self.cabinet.take_navigation_changes();
        }
        self.focus().map(Path::to_owned)
    }

    /// So many rows up or down.
    pub fn go_by(&mut self, rows: isize, shift: bool) -> Option<PathBuf> {
        let here = self.place()?;
        let all = self.visible();
        let to = here.saturating_add_signed(rows).min(all.len() - 1);
        self.select(&all[to].id, if shift { RANGE } else { ONLY });
        self.focus().map(Path::to_owned)
    }

    /// The first row gets the keyboard when none has it; the answer is then `None`.
    pub fn start(&mut self) -> Option<PathBuf> {
        if self.place().is_some() {
            return None;
        }
        let first = self.visible().first()?.id.clone();
        self.select(&first, ONLY);
        self.focus().map(Path::to_owned)
    }

    fn place(&self) -> Option<usize> {
        let focus = self.focused()?;
        self.visible().iter().position(|row| row.id == focus)
    }

    fn focused(&self) -> Option<&str> {
        self.model()?.focused().filter(|_| !self.nowhere)
    }

    pub fn focus(&self) -> Option<&Path> {
        Some(&self.line(self.focused()?)?.path)
    }

    pub fn is_picked(&self, path: &Path) -> bool {
        let id = self.lines.ids.get(path);
        id.is_some_and(|id| self.model().is_some_and(|model| model.is_selected(id)))
    }

    /// In the order of the tree.
    pub fn picked(&self) -> Vec<PathBuf> {
        let ids = self.model().map(Cabinet::selected).unwrap_or_default();
        ids.iter().filter_map(|id| Some(self.line(id)?.path.clone())).collect()
    }

    /// Whether a line goes into this folder when it is dropped there: not into itself, no opened folder, and not where
    /// it is already.
    pub fn may_move(&self, path: &Path, into: &Path) -> bool {
        let (Some(model), Some(id)) = (self.model(), self.lines.ids.get(path)) else { return false };
        // The only opened folder has no line.
        let into = self.lines.ids.get(into).map(String::as_str);
        // One at a time: together, Cabinet would leave out a file that is only shown under another one.
        matches!(model.plan_drop(std::slice::from_ref(id), into), Ok(Some(_)))
    }
}

fn note(dir: &Path, state: &ChildrenState, depth: usize) -> Option<Row> {
    let name = match state {
        ChildrenState::Loaded => return None,
        ChildrenState::Unloaded | ChildrenState::Loading => "Loading…".to_owned(),
        ChildrenState::Failed(why) => format!("Cannot read this folder: {why}"),
    };
    Some(Row { kind: Kind::Note, path: dir.to_owned(), name, depth, ignored: false, found: Vec::new() })
}
