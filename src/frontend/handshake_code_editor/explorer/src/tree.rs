//! The opened folders and what a person does in their tree.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use handshake_app_state_code_folder::{Directory, Tree};
use handshake_code_editor_explorer_rules::{Hidden, Nesting};
use handshake_code_editor_files::plain;
use handshake_code_editor_folder_search::{Names, Scope};

use crate::background::{Answer, Background};
use crate::picked::Picked;
use crate::place::{self, Place, Read};
use crate::rows::{inside, root_name, Build};
use crate::{filter, Done, Keys, Kind, OpenFile, Row, Work};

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
    closed_roots: HashSet<PathBuf>,
    view: View,
    wake: Arc<dyn Fn() + Send + Sync>,
    background: Background,
    nests: HashSet<PathBuf>,
    ignored: HashSet<PathBuf>,
    picked: Picked,
    typed: String,
    /// The files of each folder while a filter is typed.
    names: Vec<(PathBuf, Option<Names>)>,
    names_run: u64,
    edit: Option<Edit>,
    /// Shown paler until they are put somewhere.
    cut: HashSet<PathBuf>,
    /// Open the folders down to this file, and show it.
    reveal: Option<PathBuf>,
    scroll_to: Option<PathBuf>,
    working: usize,
    done: Vec<Done>,
    rows: Vec<Row>,
    stale: bool,
    next_look: Option<Instant>,
}

impl Explorer {
    pub fn new(wake: Arc<dyn Fn() + Send + Sync>, view: View) -> Self {
        Self {
            roots: Vec::new(),
            places: BTreeMap::new(),
            closed_roots: HashSet::new(),
            view,
            background: Background::new(Arc::clone(&wake)),
            wake,
            nests: HashSet::new(),
            ignored: HashSet::new(),
            picked: Picked::default(),
            typed: String::new(),
            names: Vec::new(),
            names_run: 0,
            edit: None,
            cut: HashSet::new(),
            reveal: None,
            scroll_to: None,
            working: 0,
            done: Vec::new(),
            rows: Vec::new(),
            stale: true,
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

    /// Shows the file that is this record, as [`reveal`](Self::reveal) does.
    pub fn reveal_record(&mut self, kind: &str, id: &str) {
        if let Some(path) = self.places.values().find_map(|place| place.path_of(kind, id)) {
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
        while std::mem::take(&mut self.stale) {
            if !self.typed.is_empty() {
                self.rows = filter::rows(&self.names, &self.typed, |root| self.name_of(root));
                break;
            }
            let several = self.roots.len() > 1;
            let (mut rows, mut to_open) = (Vec::new(), Vec::new());
            for tree in &self.roots {
                let (view, nests, ignored) = (&self.view, &self.nests, &self.ignored);
                let on_disk = !self.places.contains_key(tree.root());
                let mut build = Build { view, tree, on_disk, nests, ignored, rows, to_open };
                let open = !self.closed_roots.contains(tree.root());
                if several {
                    let path = tree.root().to_owned();
                    let (kind, name) = (Kind::Root { open }, self.name_of(&path));
                    build.rows.push(Row { kind, top: path.clone(), path, name, depth: 0, ignored: false, found: Vec::new() });
                }
                if open || !several {
                    build.directory(tree.root(), usize::from(several), false);
                }
                (rows, to_open) = (build.rows, build.to_open);
            }
            self.rows = rows;
            for path in to_open {
                if let Some(tree) = self.tree_of(&path) {
                    tree.toggle(&path);
                    self.stale = true;
                }
            }
        }
        &self.rows
    }

    fn name_of(&self, root: &Path) -> String {
        self.places.get(root).map_or_else(|| root_name(root), |place| place.name())
    }

    /// The row that has to come into view. It is said once.
    pub fn take_scroll_to(&mut self) -> Option<PathBuf> {
        self.scroll_to.take()
    }

    pub fn is_picked(&self, path: &Path) -> bool {
        self.picked.paths.contains(path)
    }

    pub fn is_cut(&self, path: &Path) -> bool {
        self.cut.contains(path)
    }

    pub fn focus(&self) -> Option<&Path> {
        self.picked.focus.as_deref()
    }

    // What a person does.

    /// A click on a row. Opening a file is for the app: one click for a look, two to keep it open.
    pub fn click(&mut self, path: &Path, keys: Keys) {
        self.rows();
        self.picked.pick(path, keys, &self.rows);
        if keys == Keys::default() {
            self.toggle(path);
        }
    }

    /// The pointer or a model went to a row, for example for its menu. A row that is selected already leaves the
    /// selection as it is; without a row nothing is selected.
    pub fn point(&mut self, path: Option<&Path>) {
        match path {
            Some(path) if self.is_picked(path) => self.picked.focus = Some(path.to_owned()),
            Some(path) => self.picked.only(path.to_owned()),
            None => self.picked = Picked::default(),
        }
    }

    /// Opens or closes a folder. A file is left alone.
    pub fn toggle(&mut self, path: &Path) {
        let Some(row) = self.rows.iter().find(|row| row.path == path) else { return };
        let (kind, top) = (row.kind, row.top.clone());
        if !self.typed.is_empty() {
            return;
        }
        match kind {
            Kind::Root { open: true } => drop(self.closed_roots.insert(top)),
            Kind::Root { open: false } => drop(self.closed_roots.remove(&top)),
            Kind::Folder { .. } => {
                if let Some(tree) = self.tree_of(&top) {
                    tree.toggle(&top);
                }
            }
            Kind::File { .. } | Kind::Note => return,
        }
        self.stale = true;
    }

    /// Shows or hides the files under a file.
    pub fn toggle_nested(&mut self, path: &Path) {
        if !self.nests.remove(path) {
            self.nests.insert(path.to_owned());
        }
        self.stale = true;
    }

    pub fn close_all(&mut self) {
        for tree in &mut self.roots {
            let open: Vec<PathBuf> = tree.opened().map(Path::to_owned).collect();
            open.iter().for_each(|dir| tree.toggle(dir));
        }
        self.nests.clear();
        self.stale = true;
    }

    pub fn step(&mut self, step: Move, keys: Keys) {
        self.rows();
        let Some(last) = self.rows.len().checked_sub(1) else { return };
        let at = self.picked.focus.as_ref().and_then(|focus| self.rows.iter().position(|row| row.path == *focus));
        let here = at.unwrap_or(0);
        let to = match step {
            _ if at.is_none() => 0,
            Move::Up => here.saturating_sub(1),
            Move::Down => here + 1,
            Move::First => 0,
            Move::Last => last,
            Move::By(rows) => here.saturating_add_signed(rows),
            Move::Left | Move::Right => {
                let (row, right) = (&self.rows[here], step == Move::Right);
                let path = row.path.clone();
                match row.kind {
                    Kind::Folder { open } | Kind::Root { open } if open != right && self.typed.is_empty() => {
                        return self.toggle(&path);
                    }
                    Kind::File { nested: Some(open) } if open != right => return self.toggle_nested(&path),
                    _ if right => here + usize::from(!matches!(row.kind, Kind::File { nested: None } | Kind::Note)),
                    _ => self.rows[..here].iter().rposition(|above| above.depth < row.depth).unwrap_or(here),
                }
            }
        };
        let path = self.rows[to.min(last)].path.clone();
        self.picked.pick(&path, Keys { ctrl: false, ..keys }, &self.rows);
        self.scroll_to = Some(path);
    }

    pub fn pick_all(&mut self) {
        self.rows();
        self.picked.all(&self.rows);
    }

    /// Opens the folders down to a file and selects it, as when its tab comes to the front.
    pub fn reveal(&mut self, path: &Path) {
        self.reveal = self.root_of(path).is_some().then(|| path.to_owned());
        self.go_on_revealing();
    }

    fn go_on_revealing(&mut self) {
        let Some(path) = self.reveal.clone() else { return };
        let Some(root) = self.root_of(&path).map(Path::to_owned) else { return self.reveal = None };
        if self.closed_roots.remove(&root) {
            self.stale = true;
        }
        let mut above: Vec<PathBuf> = path.ancestors().skip(1).take_while(|dir| *dir != root).map(Path::to_owned).collect();
        above.reverse();
        let Some(tree) = self.tree_of(&path) else { return };
        for dir in &above {
            if !tree.is_open(dir) {
                tree.toggle(dir);
                self.stale = true;
                return;
            }
            if tree.directory(dir) == Directory::Loading {
                return;
            }
        }
        self.reveal = None;
        self.picked.only(path.clone());
        self.scroll_to = Some(path);
    }

    // The filter.

    pub fn typed(&self) -> &str {
        &self.typed
    }

    /// Shows only the files whose name fits. An empty text shows the whole tree again.
    pub fn filter(&mut self, typed: &str) {
        let typed = typed.trim();
        let starts = self.typed.is_empty() && !typed.is_empty();
        self.typed = typed.to_owned();
        self.stale = true;
        if starts {
            self.read_names();
        } else if typed.is_empty() {
            self.background.stop_names();
            self.names.clear();
            self.names_run += 1;
        }
    }

    fn read_names(&mut self) {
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

    /// Opens the field for a name in the tree.
    pub fn edit(&mut self, edit: Edit) {
        if let Edit::NewFile { dir } | Edit::NewFolder { dir } = &edit {
            if let Some(tree) = self.tree_of(dir).filter(|tree| tree.root() != dir && !tree.is_open(dir)) {
                tree.toggle(dir);
                self.stale = true;
            }
        }
        self.edit = Some(edit);
    }

    pub fn editing(&self) -> Option<&Edit> {
        self.edit.as_ref()
    }

    pub fn cancel_edit(&mut self) {
        self.edit = None;
    }

    /// The typed name as work for [`Explorer::start`]. `None` when nothing changes.
    pub fn finish_edit(&mut self, name: &str) -> Option<Work> {
        let name = name.trim().to_owned();
        match self.edit.take()? {
            _ if name.is_empty() => None,
            Edit::NewFile { dir } => Some(Work::NewFile { dir, name }),
            Edit::NewFolder { dir } => Some(Work::NewFolder { dir, name }),
            Edit::Rename { path } if path.file_name().is_some_and(|old| old == name.as_str()) => None,
            Edit::Rename { path } => Some(Work::Rename { path, name }),
        }
    }

    /// What a command on this row is about: the selection when the row is in it, else only the row.
    pub fn meant(&self, at: Option<&Path>) -> Vec<PathBuf> {
        self.picked.meant(at)
    }

    /// The two files to compare, in the order of the tree.
    pub fn pair(&self) -> Option<(PathBuf, PathBuf)> {
        let files = |row: &&Row| matches!(row.kind, Kind::File { .. }) && self.is_picked(&row.path);
        let mut picked = self.rows.iter().filter(files).map(|row| row.path.clone());
        let pair = (picked.next()?, picked.next()?);
        (picked.next().is_none() && self.picked.paths.len() == 2).then_some(pair)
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

    /// Files that were dragged to a row. From another program they are always copied; inside the tree they move,
    /// unless Ctrl is down.
    pub fn drop_on(&self, from: Vec<PathBuf>, from_outside: bool, keys: Keys, at: Option<&Path>) -> Option<Work> {
        let into = self.target(at)?;
        Some(if from_outside || keys.ctrl { Work::Copy { from, into } } else { Work::Move { from, into } })
    }

    /// The paths as text, one on each line.
    pub fn paths_as_text(&self, at: Option<&Path>, relative: bool) -> String {
        let text = |path: PathBuf| match self.root_of(&path).filter(|_| relative) {
            Some(root) => inside(root, &path),
            None => plain(&path),
        };
        self.meant(at).into_iter().map(text).collect::<Vec<_>>().join("\n")
    }

    /// Only for a person. `open` are the files in the tabs: one with unsaved text stays where it is.
    pub fn start(&mut self, work: Work, open: Vec<OpenFile>) -> Result<(), String> {
        let paths = place::paths(&work);
        let of_place = paths.iter().find_map(|path| self.root_of(path).filter(|root| self.places.contains_key(*root)));
        if let Some(root) = of_place {
            if paths.iter().any(|path| self.root_of(path) != Some(root)) {
                return Err(format!("Nothing can be copied or moved between {} and another folder.", self.name_of(root)));
            }
            let place = Arc::clone(&self.places[root]);
            self.background.start_in(work, place)?;
        } else {
            self.background.start(work, open, self.roots_on_disk())?;
        }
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
        self.picked.follow(&done.moved);
        let new: Vec<PathBuf> = done.made.iter().chain(done.moved.iter().filter_map(|(_, to)| to.as_ref())).cloned().collect();
        if let Some(first) = new.first().cloned() {
            self.picked.only(first.clone());
            self.picked.paths.extend(new);
            self.scroll_to = Some(first);
        }
        self.refresh();
        self.done.push(done);
    }
}
