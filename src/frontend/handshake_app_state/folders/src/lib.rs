//! The folders of a workspace as a tree, with the blocks in them.
//!
//! A change is shown only when the database has it. After every change, also a refused one, the list is read again: an
//! answer that got lost does not tell whether the change was written. The blocks of a folder are read when it opens.

pub mod color;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

pub use cabinet::{Navigation, SelectionModifiers, VisibleRow};
use cabinet::{ChildrenState, Entry, EntryKind, Operation, Placement};
use handshake_app_state_newest::Newest;

use color::Color;

/// A folder as the backend sends it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listed {
    pub id: String,
    pub parent: Option<String>,
    pub name: String,
    pub color: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block {
    pub id: String,
    pub title: String,
    pub content_type: String,
}

#[derive(Debug, Clone, Default)]
pub struct Folder {
    pub id: String,
    pub parent: Option<String>,
    pub name: String,
    pub color: Option<Color>,
    /// `None` until they were read.
    pub blocks: Option<Vec<Block>>,
    pub loading: bool,
    /// Why the last reading of the blocks failed. Blocks read before stay.
    pub error: Option<String>,
    pub opening: Opening,
    /// The blocks that were just read are to be brought into view.
    reveal: bool,
}

/// What a program that opened a folder waits for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Opening {
    /// Counts how often the folder was opened by its name.
    pub count: u64,
    /// The question that belongs to the last time.
    pub asked: Option<u64>,
    /// Equal to `asked` when it is answered.
    pub answered: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpeningState {
    Never,
    Busy,
    Done,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Act {
    /// `row` is the id of a row in [`Folders::rows`].
    Select { row: String, how: SelectionModifiers },
    Navigate { row: String, to: Navigation, how: SelectionModifiers },
    /// Opens the folder, chooses it and reads its blocks again.
    Open(String),
    Unfold(String),
    Fold(String),
    Create { parent: Option<String>, name: String },
    Rename { folder: String, name: String },
    Move { folder: String, parent: Option<String> },
    Delete(String),
    Color { folder: String, color: Color },
    ReadBlocks(String),
    Reload,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Question {
    Folders,
    Blocks(String),
    Create { parent: Option<String>, name: String },
    Rename { folder: String, name: String },
    Move { folder: String, parent: Option<String> },
    Delete(String),
    Color { folder: String, color: Color },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ask {
    pub number: u64,
    pub workspace: String,
    pub question: Question,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Found {
    Folders(Vec<Listed>),
    Blocks(Vec<Block>),
    Changed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer {
    pub number: u64,
    pub result: Result<Found, String>,
}

#[derive(Debug, Clone, Copy)]
pub struct Inputs<'a> {
    pub workspace: &'a str,
    /// Some pane holds the folders, maybe behind another tab.
    pub open: bool,
    /// The block of the active tab. Its row is unfolded and shown once.
    pub block: Option<&'a str>,
}

/// What happened to the reading of the blocks of a folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reading {
    Started,
    Done,
    Failed,
}

/// Nothing here waits for time. The next update is due when there is an act, an answer or another input.
#[derive(Debug, Default)]
pub struct Update {
    pub asks: Vec<Ask>,
    pub readings: Vec<Reading>,
    pub changed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Place {
    List,
    Blocks(String),
    /// One at a time, with the words for when it fails.
    Change(&'static str),
}

#[derive(Debug, Default)]
pub struct Folders {
    /// In the order of the backend.
    folders: Vec<Folder>,
    places: HashMap<String, usize>,
    tree: cabinet_host::State,
    /// The folder that was opened last.
    chosen: Option<String>,
    pub loading: bool,
    pub error: Option<String>,
    /// Why the last change failed. A fresh list does not take it away.
    pub refusal: Option<String>,
    workspace: String,
    generation: u64,
    revision: u64,
    asked: Newest<Place>,
    has_list: bool,
    block: Option<String>,
    /// The revision in which the row of `block` was not found.
    missed: Option<u64>,
    shown: bool,
}

pub fn folder_row(folder: &str) -> String {
    format!("folder:{folder}")
}

/// A block may be in several folders. The length keeps two pairs of ids apart.
pub fn block_row(folder: &str, block: &str) -> String {
    format!("member:{}:{folder}{block}", folder.len())
}

fn placement(parent: Option<&str>) -> Placement {
    Placement::Into(parent.map(folder_row))
}

impl Folders {
    pub fn workspace(&self) -> &str {
        &self.workspace
    }

    pub fn all(&self) -> &[Folder] {
        &self.folders
    }

    pub fn folder(&self, id: &str) -> Option<&Folder> {
        self.places.get(id).map(|place| &self.folders[*place])
    }

    fn folder_mut(&mut self, id: &str) -> Option<&mut Folder> {
        self.places.get(id).map(|place| &mut self.folders[*place])
    }

    /// What is unfolded, from top to bottom.
    pub fn rows(&self) -> Arc<[VisibleRow]> {
        self.tree.model().map_or_else(|| Arc::from([]), |tree| tree.projected_rows())
    }

    /// The folder of a row, and the block when the row is one.
    pub fn at(&self, row: &str) -> Option<(&Folder, Option<&Block>)> {
        let entry = self.tree.model()?.entry(row)?;
        if entry.kind == EntryKind::Folder {
            return Some((self.folder(&entry.resource_id)?, None));
        }
        let folder = self.folder(entry.parent.as_deref()?.strip_prefix("folder:")?)?;
        let block = folder.blocks.as_ref()?.iter().find(|block| block.id == entry.resource_id)?;
        Some((folder, Some(block)))
    }

    pub fn is_unfolded(&self, folder: &str) -> bool {
        self.tree.model().is_some_and(|tree| tree.expanded(&folder_row(folder)))
    }

    pub fn is_selected(&self, row: &str) -> bool {
        self.tree.model().is_some_and(|tree| tree.is_selected(row))
    }

    pub fn is_chosen(&self, folder: &str) -> bool {
        self.chosen.as_deref() == Some(folder)
    }

    /// `false` while a change is on its way.
    pub fn can_navigate(&self) -> bool {
        self.tree.navigation_available()
    }

    pub fn can_read_blocks(&self, folder: &str) -> bool {
        self.tree.host_operation().is_none()
            && self.tree.model().is_some_and(|tree| tree.pending().is_none())
            && self.folder(folder).is_some_and(|folder| !folder.loading)
    }

    pub fn can_move(&self, folder: &str, under: &str) -> bool {
        let Some(tree) = self.tree.model() else { return false };
        tree.validate_move(&[folder_row(folder)], &placement(Some(under))).is_ok()
    }

    pub fn first_failed(&self) -> Option<&Folder> {
        self.folders.iter().find(|folder| folder.error.is_some())
    }

    fn above<'a>(&'a self, folder: &'a Folder) -> impl Iterator<Item = &'a Folder> {
        let next = move |folder: &&'a Folder| self.folder(folder.parent.as_deref()?);
        std::iter::successors(Some(folder), next).skip(1).take(self.folders.len())
    }

    /// How many folders go along when this one is deleted.
    pub fn count_below(&self, id: &str) -> usize {
        self.folders.iter().filter(|folder| self.above(folder).any(|above| above.id == id)).count()
    }

    /// The names from the top to this folder, with `/` between them.
    pub fn path(&self, folder: &Folder) -> String {
        let mut path = folder.name.clone();
        for above in self.above(folder) {
            path = format!("{}/{path}", above.name);
        }
        path
    }

    pub fn opening_state(&self, folder: &Folder) -> OpeningState {
        let Opening { count, asked, answered } = folder.opening;
        let has_end = folder.blocks.is_some() || folder.error.is_some();
        if count == 0 {
            OpeningState::Never
        } else if asked.is_some()
            && asked == answered
            && has_end
            && !folder.loading
            && self.is_chosen(&folder.id)
            && self.is_unfolded(&folder.id)
        {
            OpeningState::Done
        } else {
            OpeningState::Busy
        }
    }

    /// Whether this row is to get the keyboard. Asked once per frame, when the row is drawn.
    pub fn take_focus(&mut self, row: &str) -> bool {
        self.tree.take_focus_target(row)
    }

    pub fn take_scroll(&mut self, row: &str) -> bool {
        self.tree.take_scroll_target(row)
    }

    /// Whether the blocks of this folder have just come and are to be brought into view.
    pub fn take_reveal(&mut self, folder: &str) -> bool {
        self.folder_mut(folder).is_some_and(|folder| std::mem::take(&mut folder.reveal))
    }

    pub fn update(&mut self, inputs: Inputs, acts: Vec<Act>, answers: Vec<Answer>) -> Update {
        let mut update = Update::default();
        if inputs.workspace != self.workspace {
            let mut asked = std::mem::take(&mut self.asked);
            asked.clear();
            let generation = self.generation + 1;
            *self = Self { workspace: inputs.workspace.to_owned(), generation, asked, ..Self::default() };
            update.changed = true;
        }
        if inputs.open && !self.has_list {
            self.load(&mut update);
        }
        for answer in answers {
            self.take(answer, &mut update);
        }
        for act in acts {
            update.changed = true;
            self.act(act, &mut update);
        }
        if self.block.as_deref() != inputs.block {
            self.block = inputs.block.map(str::to_owned);
            self.shown = false;
            self.missed = None;
        }
        self.show_block(&mut update);
        update
    }

    fn show_block(&mut self, update: &mut Update) {
        let Some(block) = self.block.as_ref().filter(|_| !self.shown && self.missed != Some(self.revision)) else {
            return;
        };
        let has_it = |folder: &&Folder| folder.blocks.iter().flatten().any(|row| row.id == *block);
        let row = self.folders.iter().find(has_it).map(|folder| block_row(&folder.id, block));
        self.shown = row.is_some_and(|row| self.tree.reveal(&row).is_ok());
        self.missed = Some(self.revision);
        update.changed |= self.shown;
    }

    fn ask(&mut self, place: Place, question: Question, update: &mut Update) -> u64 {
        let number = self.asked.ask(place, ());
        update.asks.push(Ask { number, workspace: self.workspace.clone(), question });
        number
    }

    fn load(&mut self, update: &mut Update) {
        self.has_list = true;
        self.loading = true;
        self.error = None;
        update.changed = true;
        self.ask(Place::List, Question::Folders, update);
    }

    fn act(&mut self, act: Act, update: &mut Update) {
        match act {
            Act::Select { row, how } => drop(self.tree.select(&row, how)),
            Act::Navigate { row, to, how } => self.navigate(&row, to, how, update),
            Act::Open(folder) => self.open(folder, update),
            Act::Unfold(folder) => self.unfold(folder, update),
            Act::Fold(folder) => {
                if let Err(error) = self.tree.expand(&folder_row(&folder), false) {
                    self.refusal = Some(error);
                }
                if let Some(folder) = self.folder_mut(&folder) {
                    folder.reveal = false;
                }
            }
            Act::ReadBlocks(folder) => {
                if self.can_read_blocks(&folder) {
                    self.read(folder, false, update);
                }
            }
            Act::Reload => {
                self.refusal = None;
                self.load(update);
            }
            Act::Create { parent, name } => {
                let kind = EntryKind::Folder;
                let operation = Operation::Create { parent: parent.as_deref().map(folder_row), name: name.clone(), kind };
                self.change("Folder create failed", operation, Question::Create { parent, name }, update);
            }
            Act::Rename { folder, name } => {
                let operation = Operation::Rename { id: folder_row(&folder), name: name.clone() };
                self.change("Folder rename failed", operation, Question::Rename { folder, name }, update);
            }
            Act::Move { folder, parent } => {
                let operation = Operation::Move { ids: vec![folder_row(&folder)], placement: placement(parent.as_deref()) };
                self.change("Folder move failed", operation, Question::Move { folder, parent }, update);
            }
            Act::Delete(folder) => {
                let operation = Operation::Delete { ids: vec![folder_row(&folder)] };
                self.change("Folder delete failed", operation, Question::Delete(folder), update);
            }
            Act::Color { folder, color } => {
                let operation = Operation::SetColor { id: folder_row(&folder), color: Some(color) };
                self.change("Folder color was not saved", operation, Question::Color { folder, color }, update);
            }
        }
    }

    fn navigate(&mut self, row: &str, to: Navigation, how: SelectionModifiers, update: &mut Update) {
        if !self.tree.navigate(row, to, how) {
            self.refusal = self.tree.last_error().map(str::to_owned);
        }
        for (row, unfolded) in self.tree.take_navigation_changes() {
            let Some(folder) = row.strip_prefix("folder:").and_then(|folder| self.folder_mut(folder)) else { continue };
            folder.reveal &= unfolded;
            if unfolded && folder.blocks.is_none() {
                let folder = folder.id.clone();
                self.ask_blocks(folder, false, update);
            }
        }
    }

    fn unfold(&mut self, folder: String, update: &mut Update) {
        match self.tree.expand(&folder_row(&folder), true) {
            Err(error) => self.refusal = Some(error),
            Ok(()) => {
                if self.folder(&folder).is_some_and(|folder| folder.blocks.is_none()) {
                    self.ask_blocks(folder, false, update);
                }
            }
        }
    }

    fn open(&mut self, folder: String, update: &mut Update) {
        let _ = self.tree.select(&folder_row(&folder), SelectionModifiers::default());
        self.read(folder, true, update);
    }

    /// Unfolds the folder and reads its blocks, also when they are known already.
    fn read(&mut self, folder: String, by_name: bool, update: &mut Update) {
        match self.tree.load_children_and_expand(&folder_row(&folder)) {
            Err(error) => self.refusal = Some(error),
            Ok(_) => {
                if by_name {
                    self.chosen = Some(folder.clone());
                }
                self.ask_blocks(folder, by_name, update);
            }
        }
    }

    fn ask_blocks(&mut self, id: String, by_name: bool, update: &mut Update) {
        let number = self.ask(Place::Blocks(id.clone()), Question::Blocks(id.clone()), update);
        // The tree did not change since it made the request, so it always agrees.
        self.tree.bind(self.generation, number);
        update.readings.push(Reading::Started);
        let Some(folder) = self.folder_mut(&id) else { return };
        folder.loading = true;
        folder.error = None;
        folder.reveal = false;
        if by_name {
            folder.opening = Opening { count: folder.opening.count + 1, asked: Some(number), answered: None };
        }
    }

    fn change(&mut self, failure: &'static str, operation: Operation, question: Question, update: &mut Update) {
        self.refusal = None;
        match self.tree.request(operation) {
            Err(error) => self.refusal = Some(format!("{failure}: {error}")),
            Ok(_) => {
                let number = self.ask(Place::Change(failure), question, update);
                self.tree.bind(self.generation, number);
            }
        }
    }

    fn take(&mut self, answer: Answer, update: &mut Update) {
        let Some((place, ())) = self.asked.answered(answer.number) else { return };
        update.changed = true;
        match (place, answer.result) {
            (Place::List, Ok(Found::Folders(listed))) => {
                self.loading = false;
                self.error = None;
                self.fill(listed);
            }
            (Place::List, Err(error)) => {
                self.loading = false;
                self.error = Some(error);
            }
            (Place::Blocks(folder), Ok(Found::Blocks(blocks))) => {
                self.take_blocks(answer.number, &folder, Ok(blocks), update);
            }
            (Place::Blocks(folder), Err(error)) => self.take_blocks(answer.number, &folder, Err(error), update),
            (Place::Change(failure), result) => {
                self.tree.terminal(self.generation, answer.number, result.as_ref().map(drop).map_err(Clone::clone));
                if let Err(error) = result {
                    self.refusal = Some(format!("{failure}: {error}"));
                }
                self.load(update);
            }
            (Place::List | Place::Blocks(_), Ok(_)) => {}
        }
    }

    fn take_blocks(&mut self, number: u64, id: &str, result: Result<Vec<Block>, String>, update: &mut Update) {
        update.readings.push(if result.is_ok() { Reading::Done } else { Reading::Failed });
        if self.tree.terminal(self.generation, number, result.as_ref().map(drop).map_err(Clone::clone)) {
            self.tree.canonical_refetch();
        }
        let unfolded = self.is_unfolded(id);
        let Some(folder) = self.folder_mut(id) else { return };
        folder.loading = false;
        if folder.opening.asked == Some(number) {
            folder.opening.answered = Some(number);
        }
        match result {
            Ok(blocks) => {
                folder.blocks = Some(blocks);
                folder.error = None;
                folder.reveal = unfolded;
            }
            Err(error) => folder.error = Some(error),
        }
        self.sync();
    }

    /// A folder that is still there keeps its blocks: no change of folders moves a block.
    fn fill(&mut self, listed: Vec<Listed>) {
        let mut old: HashMap<String, Folder> =
            std::mem::take(&mut self.folders).into_iter().map(|folder| (folder.id.clone(), folder)).collect();
        let ids: HashSet<String> = listed.iter().map(|folder| folder.id.clone()).collect();
        for Listed { id, parent, name, color } in listed {
            let parent = parent.filter(|parent| ids.contains(parent));
            let color = color.as_deref().and_then(color::parse);
            let before = old.remove(&id).unwrap_or_default();
            self.places.insert(id.clone(), self.folders.len());
            self.folders.push(Folder { id, parent, name, color, ..before });
        }
        self.places.retain(|id, _| ids.contains(id));
        self.chosen = self.chosen.take().filter(|id| ids.contains(id));
        self.tree.canonical_refetch();
        self.sync();
    }

    /// Hands the folders and the blocks that are known to the tree, which keeps what is unfolded and selected.
    fn sync(&mut self) {
        self.revision += 1;
        let mut entries = Vec::new();
        for (order, folder) in self.folders.iter().enumerate() {
            let row = folder_row(&folder.id);
            let mut entry = Entry::new(row.clone(), folder.parent.as_deref().map(folder_row), &folder.name, EntryKind::Folder);
            entry.resource_id = folder.id.clone();
            entry.order = order as i64;
            entry.color = folder.color;
            entry.capabilities = cabinet_host::capabilities(true, true, true);
            entry.children = match (&folder.blocks, &folder.error) {
                (Some(_), _) => ChildrenState::Loaded,
                (None, Some(error)) => ChildrenState::Failed(error.clone()),
                (None, None) => ChildrenState::Unloaded,
            };
            entries.push(entry);
            for (order, block) in folder.blocks.iter().flatten().enumerate() {
                let id = block_row(&folder.id, &block.id);
                let mut entry = Entry::new(id, Some(row.clone()), &block.title, EntryKind::Leaf);
                entry.resource_id = block.id.clone();
                entry.order = order as i64;
                entry.capabilities = cabinet_host::capabilities(true, false, false);
                // With its folder. Nothing moves or deletes the block itself.
                entry.capabilities.delete = true;
                entry.capabilities.move_entry = true;
                entries.push(entry);
            }
        }
        let scope = format!("loom-folders:{}", self.workspace);
        if let Err(error) = self.tree.sync(scope, self.generation, self.revision, entries, true) {
            self.refusal = Some(format!("The folders can't be shown: {error}"));
        }
    }
}
