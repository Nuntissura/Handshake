//! Looks, fetches and changes, away from the window.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc;

use document_state::Actor;
use handshake_dependencies as store;
use handshake_dependencies::{Installed, Item, ItemState, Order, Origin, Places, State};
use tokio::runtime::Handle;
use tokio::task::AbortHandle;

use crate::text::failure;
use crate::{Action, Wake};

/// How one program was at the last look.
pub(crate) struct Found {
    pub item: &'static Item,
    pub state: ItemState,
    /// The program that is used.
    pub place: Option<PathBuf>,
    /// A copy on this computer that the person could choose instead.
    pub other: Option<PathBuf>,
    /// Whether there is one of ours, used or not.
    pub installed: bool,
    /// The version to go back to.
    pub previous: Option<String>,
    /// How much of a download that was cut off is here.
    pub fetched: u64,
}

pub(crate) struct Download {
    pub item: &'static Item,
    pub bytes: u64,
}

enum Answer {
    Looked(Vec<Found>, Vec<&'static Item>),
    Checked(String, Option<ItemState>),
    /// The number says for which change it is: one that was stopped can still have sent something.
    Progress(u64, Download),
    /// One program is done, with what the person should read about it.
    Done(u64, String, Option<String>),
    Ended(u64),
}

/// The programs that Handshake fetches. Call [`update`](Self::update) whenever the page is drawn.
pub struct Dependencies {
    runtime: Handle,
    wake: Wake,
    opened: Vec<PathBuf>,
    places: Places,
    sender: mpsc::Sender<Answer>,
    answers: mpsc::Receiver<Answer>,
    pub(crate) found: Vec<Found>,
    to_fetch: Vec<&'static Item>,
    pub(crate) checking: BTreeSet<String>,
    /// What came of the last change or check of a program.
    pub(crate) notes: BTreeMap<String, String>,
    /// The download that goes on now.
    pub(crate) work: Option<Download>,
    running: Option<AbortHandle>,
    change: u64,
}

impl Dependencies {
    /// `opened`: the folders that are open; a program in one of them is never used.
    pub fn new(runtime: Handle, wake: Wake, opened: Vec<PathBuf>) -> Self {
        let (sender, answers) = mpsc::channel();
        let dependencies = Self {
            runtime,
            wake,
            places: Places::of_this_computer(opened.clone()),
            opened,
            sender,
            answers,
            found: Vec::new(),
            to_fetch: Vec::new(),
            checking: BTreeSet::new(),
            notes: BTreeMap::new(),
            work: None,
            running: None,
            change: 0,
        };
        dependencies.look();
        dependencies
    }

    /// The folders that are open now. Looks again when they are others than before.
    pub fn opened(&mut self, folders: Vec<PathBuf>) {
        if folders != self.opened {
            self.places = Places::of_this_computer(folders.clone());
            self.opened = folders;
            self.look();
        }
    }

    /// Does what a button says. Ask the person first when it has a question. Only a person can change something.
    pub fn press(&mut self, action: Action, by: Actor) -> Result<(), String> {
        match action {
            Action::Look => self.look(),
            Action::Check(id) => self.check(id),
            _ if by == Actor::Model => {
                return Err("Only a person can change the programs that Handshake uses.".to_owned());
            }
            Action::Stop => self.stop(),
            Action::ChooseFile(_) => return Err("Choose a file first.".to_owned()),
            Action::FetchMissing => {
                let orders = self.to_fetch.iter().filter_map(|item| Order::listed(&item.id)).collect();
                return self.fetch(orders);
            }
            Action::Fetch(id) => {
                let orders = self.with_needs(&id).into_iter().cloned().map(Order::agreed).collect();
                return self.fetch(orders);
            }
            Action::GoBack(id) => return self.change(id, |id, folder| store::roll_back(id, folder).map(drop)),
            Action::UseOwn(id, file) => {
                return self.change(id, move |id, folder| store::choose_own(id, &file, folder).map_err(Into::into));
            }
            Action::ForgetOwn(id) => {
                return self.change(id, |id, folder| store::forget_own(id, folder).map_err(Into::into));
            }
            Action::Remove(id) => return self.change(id, |id, folder| store::remove(id, folder)),
        }
        Ok(())
    }

    /// True when programs were added or removed: then the language servers have to be looked for again.
    pub fn update(&mut self) -> bool {
        let mut changed = false;
        while let Ok(answer) = self.answers.try_recv() {
            match answer {
                Answer::Looked(found, to_fetch) => (self.found, self.to_fetch) = (found, to_fetch),
                Answer::Checked(id, state) => {
                    self.checking.remove(&id);
                    let Some(state) = state else { continue };
                    match (state.state, state.origin) {
                        (State::Present, Some(Origin::Handshake)) => {
                            self.notes.insert(id, "Every file is as it was installed.".to_owned());
                        }
                        (State::Present, _) => {
                            self.notes.insert(id, "It is not from Handshake, so its files cannot be compared.".to_owned());
                        }
                        _ => {
                            self.notes.remove(&id);
                        }
                    }
                    if let Some(found) = self.found.iter_mut().find(|found| found.state.id == state.id) {
                        found.state = state;
                    }
                }
                Answer::Progress(change, download) => {
                    if change == self.change && self.running.is_some() {
                        self.work = Some(download);
                    }
                }
                Answer::Done(change, id, note) => {
                    match note {
                        Some(note) => self.notes.insert(id, note),
                        None => self.notes.remove(&id),
                    };
                    if change == self.change {
                        self.work = None;
                    }
                    self.look();
                    changed = true;
                }
                Answer::Ended(change) => {
                    if change == self.change {
                        (self.work, self.running) = (None, None);
                    }
                }
            }
        }
        changed
    }

    pub(crate) fn is_busy(&self) -> bool {
        self.running.is_some()
    }

    /// What is missing, damaged or old and should be there.
    pub(crate) fn missing(&self) -> Vec<&Item> {
        self.to_fetch.clone()
    }

    /// It, after what is missing of what it needs.
    pub(crate) fn with_needs(&self, id: &str) -> Vec<&'static Item> {
        let mut wanted = Vec::new();
        self.collect(id, &mut wanted);
        wanted
    }

    fn collect(&self, id: &str, wanted: &mut Vec<&'static Item>) {
        let Some(item) = store::item(id) else { return };
        for need in &item.needs {
            if !self.found.iter().any(|found| found.item.id == *need && found.state.state == State::Present) {
                self.collect(need, wanted);
            }
        }
        if !wanted.iter().any(|known| known.id == item.id) {
            wanted.push(item);
        }
    }

    fn look(&self) {
        let (places, sender, wake) = (self.places.clone(), self.sender.clone(), self.wake.clone());
        self.runtime.spawn_blocking(move || {
            let found = store::states(&places).into_iter().filter_map(|state| find(state, &places)).collect();
            let orders = places.folder.as_deref().map(store::to_do).unwrap_or_default();
            let to_fetch = orders.iter().filter_map(|order| store::item(&order.item().id)).collect();
            let _ = sender.send(Answer::Looked(found, to_fetch));
            wake();
        });
    }

    fn check(&mut self, id: String) {
        self.checking.insert(id.clone());
        let (places, sender, wake) = (self.places.clone(), self.sender.clone(), self.wake.clone());
        self.runtime.spawn_blocking(move || {
            let state = store::check(&id, &places);
            let _ = sender.send(Answer::Checked(id, state));
            wake();
        });
    }

    /// The folder to change, when nothing else is being changed.
    fn start(&mut self) -> Result<PathBuf, String> {
        if self.is_busy() {
            return Err("Wait until the other change is done, or stop it.".to_owned());
        }
        let folder = self.places.folder.clone().ok_or("This computer has no folder for the data of Handshake.")?;
        self.change += 1;
        Ok(folder)
    }

    /// One after another. One that fails does not stop the others.
    fn fetch(&mut self, orders: Vec<Order>) -> Result<(), String> {
        let folder = self.start()?;
        let Some(first) = orders.first().and_then(|order| store::item(&order.item().id)) else { return Ok(()) };
        self.work = Some(Download { item: first, bytes: 0 });
        let (sender, wake, change) = (self.sender.clone(), self.wake.clone(), self.change);
        let task = self.runtime.spawn(async move {
            for order in &orders {
                let Some(item) = store::item(&order.item().id) else { continue };
                let progress = |progress: store::Progress| {
                    let _ = sender.send(Answer::Progress(change, Download { item, bytes: progress.bytes }));
                    wake();
                };
                let note = match store::install(order, &folder, progress).await {
                    Ok(_) => None,
                    Err(error) => Some(failure(item, &error, store::fetched(item, &folder))),
                };
                let _ = sender.send(Answer::Done(change, item.id.clone(), note));
                wake();
            }
            let _ = sender.send(Answer::Ended(change));
            wake();
        });
        self.running = Some(task.abort_handle());
        Ok(())
    }

    /// What needs no download.
    fn change(
        &mut self,
        id: String,
        change: impl FnOnce(&str, &Path) -> Result<(), store::InstallError> + Send + 'static,
    ) -> Result<(), String> {
        let item = store::item(&id).ok_or("There is no such program in the list.")?;
        let folder = self.start()?;
        let (sender, wake, number) = (self.sender.clone(), self.wake.clone(), self.change);
        let task = self.runtime.spawn_blocking(move || {
            let note = change(&id, &folder).err().map(|error| failure(item, &error, 0));
            let _ = sender.send(Answer::Done(number, id, note));
            let _ = sender.send(Answer::Ended(number));
            wake();
        });
        self.running = Some(task.abort_handle());
        Ok(())
    }

    /// Only a download can be stopped; the other changes take a moment.
    fn stop(&mut self) {
        if self.work.take().is_some() {
            if let Some(running) = self.running.take() {
                running.abort();
            }
            self.look();
        }
    }
}

fn find(state: ItemState, places: &Places) -> Option<Found> {
    let item = store::item(state.id)?;
    let located = item.programs.first().and_then(|program| store::locate(&program.name, places));
    let place = located.map(|located| located.file);
    let folder = places.folder.as_deref();
    let installed = folder.and_then(|folder| Installed::read(folder, &item.id));
    Some(Found {
        item,
        state,
        other: store::on_this_computer(&item.id, places).filter(|other| place.as_ref() != Some(other)),
        place,
        previous: installed.as_ref().and_then(|installed| installed.previous.as_ref()).map(|before| before.version.clone()),
        installed: installed.is_some(),
        fetched: folder.map_or(0, |folder| store::fetched(item, folder)),
    })
}
