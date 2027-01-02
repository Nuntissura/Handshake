//! The opened folders and what a person does in their tree.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use cabinet::{name_stem, EntryKind, Navigation};
use handshake_app_state_code_folder::{Directory, Tree};
use handshake_code_editor_explorer_rules::{Hidden, Nesting};
use handshake_code_editor_files::plain;
use handshake_code_editor_folder_search::{Names, Scope};

use crate::background::{Answer, Background};
use crate::choices::Choices;
use crate::picked::without_covered;
use crate::place::{self, Place, Read};
use crate::rows::{inside, root_name, Build};
use crate::shown::{Draft, Line, Lines, Shown, What};
use crate::{filter, Back, Done, Keys, Kind, OpenFile, Row, Work};

/// How long a change on disk can stay unseen.
const LOOK_EVERY: Duration = Duration::from_secs(2);

/// What the settings say about the tree.
#[derive(Debug, Clone, Default)]
pub struct View {
    pub hidden: Hidden,
    pub nesting: Nesting,
    /// Folders that hold only one folder are on one line with it.
    pub compact: bool,
    /// Files that Git leaves out are not shown at all.
    pub hide_ignored: bool,
    /// Patterns that the filter leaves out, as the search does.
    pub hidden_from_filter: Vec<String>,
}

/// A name that is being typed in the tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Edit {
    NewFile { dir: PathBuf },
    NewFolder { dir: PathBuf },
    Rename { path: PathBuf },
}

/// A step with the keyboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Move {
    Up,
    Down,
    /// Closes a folder, or goes to the one above.
    Left,
    /// Opens a folder, or goes into it.
    Right,
    First,
    Last,
    /// So many rows; the screen knows how many fit.
    By(isize),
}

pub struct Explorer {
    /// The places first, then the folders on disk.
    roots: Vec<Tree>,
    places: BTreeMap<PathBuf, Arc<dyn Place>>,
    view: View,
    choices: Choices,
    wake: Arc<dyn Fn() + Send + Sync>,
    background: Background,
    ignored: HashSet<PathBuf>,
    /// The opened folders, and beside them what the filter found.
    all: Shown,
    found: Shown,
    typed: String,
    /// The files of each folder while a filter is typed.
    names: Vec<(PathBuf, Option<Names>)>,
    names_run: u64,
    /// Shown paler until they are put somewhere.
    cut: HashSet<PathBuf>,
    /// Open the folders down to the first of these, and select them all as soon as they are read.
    reveal: Vec<PathBuf>,
    scroll_to: Option<PathBuf>,
    working: usize,
    done: Vec<Done>,
    /// The last work at the end.
    to_undo: Vec<Vec<Back>>,
    rows: Vec<Row>,
    /// Something else was read than `rows` shows.
    stale: bool,
    /// Something was opened or closed since `rows`.
    turned: bool,
    next_look: Option<Instant>,
}

impl Explorer {
    pub fn new(wake: Arc<dyn Fn() + Send + Sync>, view: View) -> Self {
        Self {
            roots: Vec::new(),
            places: BTreeMap::new(),
            view,
            choices: Choices::default(),
            background: Background::new(Arc::clone(&wake)),
            wake,
            ignored: HashSet::new(),
            all: Shown::default(),
            found: Shown::default(),
            typed: String::new(),
            names: Vec::new(),
            names_run: 0,
            cut: HashSet::new(),
            reveal: Vec::new(),
            scroll_to: None,
            working: 0,
            done: Vec::new(),
            to_undo: Vec::new(),
            rows: Vec::new(),
            stale: true,
            turned: true,
            next_look: None,
        }
    }

    // The folders.

    /// Shows a place that is not on the disk before the opened folders. `root` begins its paths and is no path on a disk.
    pub fn add_place(&mut self, root: PathBuf, place: Arc<dyn Place>) {
        self.remove_place(&root);
        let wake = Arc::clone(&self.wake);
        let at = self.roots.iter().take_while(|tree| self.places.contains_key(tree.root())).count();
        self.roots.insert(at, Tree::of(root.clone(), Read(Arc::clone(&place)), move || wake()));
        self.places.insert(root, place);
        self.roots_changed();
    }

    pub fn remove_place(&mut self, root: &Path) {
        if self.places.remove(root).is_some() {
            self.roots.retain(|tree| tree.root() != root);
            self.roots_changed();
        }
    }

    fn roots_changed(&mut self) {
        self.stale = true;
        if !self.typed.is_empty() {
            self.read_names();
        }
    }

    fn place_of(&self, path: &Path) -> Option<&Arc<dyn Place>> {
        self.places.get(self.root_of(path)?)
    }

    /// Whether this is a path of a place, and not of the disk.
    pub fn is_in_place(&self, path: &Path) -> bool {
        self.place_of(path).is_some()
    }

    /// For a file of a place, the kind and id by which the app opens it.
    pub fn record(&self, path: &Path) -> Option<(String, String)> {
        self.place_of(path)?.record(path)
    }

    /// The file of a place that is this record.
    pub fn path_of_record(&self, kind: &str, id: &str) -> Option<PathBuf> {
        self.places.values().find_map(|place| place.path_of(kind, id))
    }

    /// Shows the file that is this record, as [`reveal`](Self::reveal) does.
    pub fn reveal_record(&mut self, kind: &str, id: &str) {
        if let Some(path) = self.path_of_record(kind, id) {
            self.reveal(&path);
        }
    }

    /// The opened folders on disk in their order. Those that stay keep what is open in them.
    pub fn set_roots(&mut self, roots: &[PathBuf]) {
        let old = std::mem::take(&mut self.roots);
        let (places, mut old): (Vec<Tree>, Vec<Tree>) = old.into_iter().partition(|tree| self.places.contains_key(tree.root()));
        self.roots = places;
        for root in roots {
            if self.roots.iter().any(|tree| tree.root() == root) {
                continue;
            }
            let tree = old.iter().position(|tree| tree.root() == root).map(|at| old.swap_remove(at));
            self.roots.push(tree.unwrap_or_else(|| {
                let wake = Arc::clone(&self.wake);
                Tree::new(root.clone(), move || wake())
            }));
        }
        self.roots_changed();
    }

    pub fn roots(&self) -> impl Iterator<Item = &Path> {
        self.roots.iter().map(Tree::root)
    }

    pub fn choices(&self) -> Choices {
        self.choices
    }

    pub fn set_choices(&mut self, choices: Choices) {
        self.choices = choices;
        self.stale = true;
    }

    pub fn set_view(&mut self, view: View) {
        self.view = view;
        self.stale = true;
    }

    /// The opened folder that holds this path: the innermost when one lies in another.
    pub fn root_of(&self, path: &Path) -> Option<&Path> {
        self.roots().filter(|root| path.starts_with(root)).max_by_key(|root| root.as_os_str().len())
    }

    fn tree_of(&mut self, path: &Path) -> Option<&mut Tree> {
        let root = self.root_of(path)?.to_owned();
        self.roots.iter_mut().find(|tree| tree.root() == root)
    }

    /// Takes in what was read, and looks for changes on disk. The answer is when to call again at the latest.
    pub fn update(&mut self, now: Instant) -> Instant {
        for tree in &mut self.roots {
            if tree.take_listings() {
                self.stale = true;
                if self.places.contains_key(tree.root()) {
                    continue;
                }
                let listed = |dir: &Path| match tree.directory(dir) {
                    Directory::Ready(entries) => {
                        Some((dir.to_owned(), entries.iter().map(|entry| (entry.path.clone(), entry.is_dir)).collect()))
                    }
                    _ => None,
                };
                let listed = std::iter::once(tree.root()).chain(tree.opened()).filter_map(listed).collect();
                self.background.look_for_ignored(tree.root().to_owned(), listed);
            }
        }
        while let Ok(answer) = self.background.answers.try_recv() {
            self.stale = true;
            match answer {
                Answer::Ignored { root, ignored } => {
                    self.ignored.retain(|path| !path.starts_with(&root));
                    self.ignored.extend(ignored);
                }
                Answer::Names { root, run, names } if run == self.names_run => match names {
                    Ok(names) => {
                        if let Some(place) = self.names.iter_mut().find(|(known, _)| *known == root) {
                            place.1 = Some(names);
                        }
                    }
                    Err(why) => self.done.push(Done { failed: vec![why], ..Done::default() }),
                },
                Answer::Names { .. } => {}
                Answer::Done(done) => self.take_done(done),
            }
        }
        self.go_on_revealing();
        match self.next_look {
            Some(next) if next > now => next,
            _ => {
                self.roots.iter_mut().for_each(Tree::look_for_changes);
                self.next_look = Some(now + LOOK_EVERY);
                now + LOOK_EVERY
            }
        }
    }

    /// Reads everything again that is shown, also the rules about files that Git leaves out.
    pub fn refresh(&mut self) {
        self.roots.iter_mut().for_each(Tree::refresh);
        if !self.typed.is_empty() {
            self.read_names();
        }
    }

    // The rows.

    pub fn rows(&mut self) -> &[Row] {
        if std::mem::take(&mut self.stale) {
            let filtered = !self.typed.is_empty();
            let lines = if filtered {
                filter::lines(&self.names, &self.typed, |root| self.name_of(root))
            } else {
                self.lines_of_folders()
            };
            let roots = &self.roots;
            let opens = |line: &Line| match line.what {
                What::Root => true,
                What::File { .. } => false,
                What::Folder => filtered || line.dirs.first().is_some_and(|dir| roots.iter().any(|tree| tree.is_open(dir))),
            };
            let shown = if filtered { &mut self.found } else { &mut self.all };
            if let Err(why) = shown.set(lines, opens) {
                self.done.push(Done { failed: vec![format!("The files cannot be shown: {why}")], ..Done::default() });
            }
            self.turned = true;
        }
        if std::mem::take(&mut self.turned) {
            self.read_what_is_open();
            self.rows = self.shown().rows();
        }
        &self.rows
    }

    fn shown(&self) -> &Shown {
        if self.typed.is_empty() {
            &self.all
        } else {
            &self.found
        }
    }

    fn shown_mut(&mut self) -> &mut Shown {
        if self.typed.is_empty() {
            &mut self.all
        } else {
            &mut self.found
        }
    }

    fn lines_of_folders(&self) -> Lines {
        let mut lines = Lines::default();
        let several = self.roots.len() > 1;
        for tree in &self.roots {
            let path = tree.root().to_owned();
            let on_disk = !self.places.contains_key(&path);
            let root = Line { what: What::Root, path: path.clone(), dirs: Vec::new(), ignored: false, found: Vec::new() };
            let under = several.then(|| lines.add(None, self.name_of(&path), root));
            let mut build = Build { view: &self.view, choices: self.choices, tree, on_disk, ignored: &self.ignored, lines: &mut lines };
            build.directory(&path, under, false);
        }
        lines
    }

    /// Cabinet says what is open; the folders on disk are read and watched accordingly.
    fn read_what_is_open(&mut self) {
        let folders: Vec<(PathBuf, bool)> = self.all.folders().map(|(dir, open)| (dir.to_owned(), open)).collect();
        for (dir, open) in folders {
            if let Some(tree) = self.tree_of(&dir).filter(|tree| tree.root() != dir && tree.is_open(&dir) != open) {
                tree.toggle(&dir);
            }
        }
    }

    fn name_of(&self, root: &Path) -> String {
        self.places.get(root).map_or_else(|| root_name(root), |place| place.name())
    }

    /// The row that has to come into view. It is said once.
    pub fn take_scroll_to(&mut self) -> Option<PathBuf> {
        self.scroll_to.take()
    }

    pub fn is_picked(&self, path: &Path) -> bool {
        self.shown().is_picked(path)
    }

    pub fn is_cut(&self, path: &Path) -> bool {
        self.cut.contains(path)
    }

    pub fn focus(&self) -> Option<&Path> {
        self.shown().focus()
    }

    // What a person does.

    /// A click on a row. Opening a file is for the app: one click for a look, two to keep it open.
    pub fn click(&mut self, path: &Path, keys: Keys) {
        self.by_hand().pick(path, keys);
        if keys == Keys::default() {
            self.toggle(path);
        }
    }

    /// The pointer or a model went to a row, for example for its menu. A row that is selected already leaves the
    /// selection as it is; without a row nothing is selected.
    pub fn point(&mut self, path: Option<&Path>) {
        self.by_hand().point(path);
    }

    /// The tree as it is now, for a person who goes somewhere: what was still to be revealed is not any more.
    fn by_hand(&mut self) -> &mut Shown {
        self.rows();
        self.reveal.clear();
        self.shown_mut()
    }

    /// Opens or closes a folder. A file is left alone.
    pub fn toggle(&mut self, path: &Path) {
        let shown = self.by_hand();
        if matches!(shown.what(path), Some(What::Root | What::Folder)) {
            shown.turn(path);
            self.turned = true;
        }
    }

    /// Shows or hides the files under a file.
    pub fn toggle_nested(&mut self, path: &Path) {
        let shown = self.by_hand();
        if shown.what(path) == Some(What::File { nests: true }) {
            shown.turn(path);
            self.turned = true;
        }
    }

    pub fn close_all(&mut self) {
        self.by_hand().close_all();
        self.turned = true;
    }

    pub fn step(&mut self, step: Move, keys: Keys) {
        let shown = self.by_hand();
        let to = match step {
            Move::Up => Navigation::Up,
            Move::Down => Navigation::Down,
            Move::Left => Navigation::Left,
            Move::Right => Navigation::Right,
            Move::First => Navigation::Home,
            Move::Last => Navigation::End,
            // Cabinet knows no steps of more than one row.
            Move::By(rows) => {
                let at = shown.start().or_else(|| shown.go_by(rows, keys.shift));
                return self.scroll_to = at;
            }
        };
        self.scroll_to = shown.start().or_else(|| shown.go(to, keys.shift));
        self.turned = true;
    }

    pub fn pick_all(&mut self) {
        self.by_hand().pick_all();
    }

    /// Opens the folders down to a file and selects it, as when its tab comes to the front.
    pub fn reveal(&mut self, path: &Path) {
        self.reveal = self.root_of(path).map(|_| path.to_owned()).into_iter().collect();
        self.go_on_revealing();
    }

    /// Cabinet reveals only what was read, so the folders above are opened one after the other until it was.
    fn go_on_revealing(&mut self) {
        let Some(first) = self.reveal.first().cloned() else { return };
        self.rows();
        let paths = std::mem::take(&mut self.reveal);
        if self.shown_mut().show(&paths) {
            self.scroll_to = Some(first);
            self.turned = true;
            return;
        }
        self.reveal = paths;
        for dir in first.ancestors().skip(1) {
            let opened = self.shown_mut().open(dir, true);
            self.turned |= opened;
        }
        if self.turned {
            self.rows();
        }
    }

    // The filter.

    pub fn typed(&self) -> &str {
        &self.typed
    }

    /// Shows only the files whose name fits. An empty text shows the whole tree again.
    pub fn filter(&mut self, typed: &str) {
        let typed = typed.trim();
        self.rows();
        let picked = self.shown().picked();
        let starts = self.typed.is_empty() && !typed.is_empty();
        self.typed = typed.to_owned();
        self.stale = true;
        if starts {
            self.read_names();
        } else if typed.is_empty() {
            self.background.stop_names();
            self.names.clear();
            self.names_run += 1;
            self.found = Shown::default();
        }
        if (starts || typed.is_empty()) && !picked.is_empty() {
            self.reveal = picked;
        }
    }

    fn read_names(&mut self) {
        // The rows go away until the names are read again; what was selected comes back with them.
        if self.reveal.is_empty() {
            self.reveal = self.found.picked();
        }
        self.background.stop_names();
        self.names_run += 1;
        self.names = self.roots().map(|root| (root.to_owned(), None)).collect();
        for (root, _) in &self.names {
            if let Some(place) = self.places.get(root) {
                if let Err(why) = self.background.read_names_of(self.names_run, root.clone(), Arc::clone(place)) {
                    self.done.push(Done { failed: vec![why], ..Done::default() });
                }
                continue;
            }
            let (root, hidden) = (root.clone(), self.view.hidden_from_filter.clone());
            let scope = Scope { root, hidden, ..Scope::default() };
            if let Err(why) = self.background.read_names(self.names_run, scope) {
                self.done.push(Done { failed: vec![why], ..Done::default() });
            }
        }
    }

    // Names, copies and moves.

    /// The folder that something new or pasted goes into.
    pub fn target(&self, at: Option<&Path>) -> Option<PathBuf> {
        let row = at.or(self.focus()).and_then(|at| self.rows.iter().find(|row| row.path == at));
        match row {
            Some(row) if matches!(row.kind, Kind::File { .. }) => row.path.parent().map(Path::to_owned),
            Some(row) => Some(row.path.clone()),
            None => self.roots().next().map(Path::to_owned),
        }
    }

    /// Begins a name in the tree, on a row of its own for something new. The folder of it opens.
    pub fn edit(&mut self, edit: Edit) -> Result<(), String> {
        let name = match &edit {
            Edit::NewFile { dir } => self.place_of(dir).map_or("New file.txt", |place| place.new_file()),
            Edit::NewFolder { .. } => "New folder",
            Edit::Rename { .. } => "",
        };
        self.cancel_edit();
        self.by_hand().begin(edit, name)?;
        self.turned = true;
        Ok(())
    }

    /// `None` also when the entry or its folder went away while its name was typed; then [`Self::edit_error`] says so.
    pub fn editing(&self) -> Option<&Edit> {
        self.shown().editing()
    }

    pub fn edit_error(&self) -> Option<&str> {
        self.shown().edit_error()
    }

    /// A name for something new that is free in its folder. It can become another one when the folder is read.
    pub fn proposed(&self) -> Option<&str> {
        self.shown().proposed()
    }

    /// How many bytes of a name that is being typed stand before its ending; all of them for a folder.
    pub fn stem(&self, name: &str) -> usize {
        let folder = match self.editing() {
            Some(Edit::NewFolder { .. }) => true,
            Some(Edit::Rename { path }) => matches!(self.shown().what(path), Some(What::Folder)),
            _ => false,
        };
        name_stem(name, if folder { EntryKind::Folder } else { EntryKind::Leaf })
    }

    /// Where the name is typed among [`Self::rows`]. `None` also while that row is not shown.
    pub fn draft(&mut self) -> Option<Draft> {
        self.rows();
        self.shown().draft(&self.rows)
    }

    pub fn cancel_edit(&mut self) {
        self.all.cancel_edit();
        self.found.cancel_edit();
    }

    /// The typed name as work for [`Explorer::start`]. `None` when nothing changes.
    pub fn finish_edit(&mut self, name: &str) -> Result<Option<Work>, String> {
        let name = name.trim();
        let same = match self.editing() {
            Some(Edit::Rename { path }) => path.file_name().is_some_and(|old| old == name),
            _ => false,
        };
        if same || name.is_empty() {
            self.cancel_edit();
            return Ok(None);
        }
        self.shown_mut().finish_edit(name)
    }

    /// What a command on this row is about: the selection when the row is in it, else only the row.
    pub fn meant(&self, at: Option<&Path>) -> Vec<PathBuf> {
        match at {
            Some(at) if !self.is_picked(at) => vec![at.to_owned()],
            _ => without_covered(self.shown().picked()),
        }
    }

    /// The two files to compare, in the order of the tree.
    pub fn pair(&self) -> Option<(PathBuf, PathBuf)> {
        let picked = self.shown().picked();
        let [old, new] = picked.as_slice() else { return None };
        let is_file = |path: &Path| matches!(self.shown().what(path), Some(What::File { .. }));
        (is_file(old) && is_file(new)).then(|| (old.clone(), new.clone()))
    }

    /// For the clipboard of Windows, which holds the files themselves. `cut` moves them when they are pasted.
    pub fn take_for_clipboard(&mut self, at: Option<&Path>, cut: bool) -> Vec<PathBuf> {
        let paths = self.meant(at);
        self.cut = if cut { paths.iter().cloned().collect() } else { HashSet::new() };
        paths
    }

    /// Nothing is going to move any more. False: nothing was.
    pub fn cancel_cut(&mut self) -> bool {
        let cut = std::mem::take(&mut self.cut);
        !cut.is_empty()
    }

    /// Files from the clipboard. `cut` is what the clipboard says.
    pub fn paste(&mut self, from: Vec<PathBuf>, cut: bool, at: Option<&Path>) -> Option<Work> {
        let into = self.target(at)?;
        self.cut.clear();
        Some(if cut { Work::Move { from, into } } else { Work::Copy { from, into } })
    }

    /// Whether what is dragged from one row can go into this folder: not into itself or below it.
    pub fn may_move(&self, path: &Path, into: &Path) -> bool {
        self.shown().may_move(path, into)
    }

    /// The paths as text, one on each line.
    pub fn paths_as_text(&self, at: Option<&Path>, relative: bool) -> String {
        let text = |path: PathBuf| match self.root_of(&path).filter(|_| relative) {
            Some(root) => self.choices.relative_paths.write(&inside(root, &path)),
            None => self.choices.full_paths.write(&plain(&path)),
        };
        self.meant(at).into_iter().map(text).collect::<Vec<_>>().join("\n")
    }

    /// Where a file is on the disk. `None`: it is only in its place, as a note is.
    pub fn disk_path(&self, path: &Path) -> Option<PathBuf> {
        self.place_of(path).map_or_else(|| Some(path.to_owned()), |place| place.on_disk(path))
    }

    /// The record that stands for the list of what uses this file, when its place knows that.
    pub fn uses(&self, path: &Path) -> Option<(String, String)> {
        self.place_of(path)?.uses(path)
    }

    /// Whether one of them is in a place and the other is not in the same one. Such files are copied, never moved.
    pub fn crosses(&self, path: &Path, into: &Path) -> bool {
        (self.is_in_place(path) || self.is_in_place(into)) && self.root_of(path) != self.root_of(into)
    }

    /// Files that go from the disk into a place, or the other way, are copied from where they are on the disk.
    fn across(&self, work: Work) -> Result<Work, String> {
        let Work::Copy { from, into } = work else { return Ok(work) };
        if !from.iter().any(|path| self.crosses(path, &into)) {
            return Ok(Work::Copy { from, into });
        }
        let can_come = self.place_of(&into).is_none_or(|place| place.takes_files());
        let files: Option<Vec<PathBuf>> = from.iter().map(|path| self.disk_path(path)).collect();
        match files.filter(|_| can_come) {
            Some(from) => Ok(Work::Copy { from, into }),
            None => {
                let places = from.iter().chain([&into]).filter_map(|path| self.root_of(path));
                let place = places.into_iter().find(|root| self.places.contains_key(*root)).unwrap_or(&into);
                Err(format!("Nothing can be copied between {} and another folder.", self.name_of(place)))
            }
        }
    }

    /// Only for a person. `open` are the files in the tabs: one with unsaved text stays where it is.
    pub fn start(&mut self, work: Work, open: Vec<OpenFile>) -> Result<(), String> {
        let work = self.across(work)?;
        if let Work::Copy { into, .. } = &work {
            if let Some(place) = self.place_of(into).cloned() {
                self.background.start_in(work, place, false)?;
                self.working += 1;
                return Ok(());
            }
        }
        let paths = place::paths(&work);
        let of_place = paths.iter().find_map(|path| self.root_of(path).filter(|root| self.places.contains_key(*root)));
        if let Some(root) = of_place {
            if paths.iter().any(|path| self.root_of(path) != Some(root)) {
                return Err(format!("Nothing can be moved between {} and another folder.", self.name_of(root)));
            }
            let place = Arc::clone(&self.places[root]);
            self.background.start_in(work, place, false)?;
        } else {
            self.background.start(work, open, self.roots_on_disk())?;
        }
        self.working += 1;
        Ok(())
    }

    /// Does what the person was asked about with [`Done::ask`].
    pub fn start_sure(&mut self, work: Work) -> Result<(), String> {
        let place = place::paths(&work).first().and_then(|path| self.place_of(path)).cloned();
        self.background.start_in(work, place.ok_or("It is not there any more.")?, true)?;
        self.working += 1;
        Ok(())
    }

    /// Deletes files and folders on disk without the Recycle Bin. Only for a person, who was asked and told that it cannot
    /// be undone. As with [`Self::start`], a file with unsaved text stays.
    pub fn delete_for_good(&mut self, paths: Vec<PathBuf>, open: Vec<OpenFile>) -> Result<(), String> {
        if paths.iter().any(|path| self.is_in_place(path)) {
            return Err("Only files on the disk can be deleted for good here.".to_owned());
        }
        self.background.delete_for_good(paths, open, self.roots_on_disk())?;
        self.working += 1;
        Ok(())
    }

    /// Takes back what was done last, in a folder that is still open here. False: there is nothing to take back.
    /// Deleting for good cannot be taken back.
    pub fn undo(&mut self, open: Vec<OpenFile>) -> Result<bool, String> {
        if self.is_working() {
            return Err("The files are still being changed. Undo again after that.".to_owned());
        }
        while let Some(steps) = self.to_undo.pop() {
            let Some(root) = steps.first().and_then(|step| self.root_of(step.path())) else { continue };
            match (self.places.get(root), steps.first()) {
                (Some(place), Some(Back::InPlace { action, .. })) => self.background.undo_in(action.clone(), Arc::clone(place))?,
                _ => self.background.undo(steps, open, self.roots_on_disk())?,
            }
            self.working += 1;
            return Ok(true);
        }
        Ok(false)
    }

    /// What one person did is not taken back by the next one.
    pub fn forget_undo(&mut self) {
        self.to_undo.clear();
    }

    fn roots_on_disk(&self) -> Vec<PathBuf> {
        self.roots().filter(|root| !self.places.contains_key(*root)).map(Path::to_owned).collect()
    }

    pub fn is_working(&self) -> bool {
        self.working > 0
    }

    /// What came of the work, for the tabs, the file history and the person.
    pub fn take_finished(&mut self) -> Vec<Done> {
        std::mem::take(&mut self.done)
    }

    fn take_done(&mut self, done: Done) {
        self.working = self.working.saturating_sub(1);
        let new: Vec<PathBuf> = done.made.iter().chain(done.moved.iter().filter_map(|(_, to)| to.as_ref())).cloned().collect();
        if !new.is_empty() {
            self.reveal = new;
        }
        self.refresh();
        if !done.undo.is_empty() {
            self.to_undo.push(done.undo.clone());
        }
        self.done.push(done);
    }
}
