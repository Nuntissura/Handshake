use std::path::PathBuf;
use std::sync::mpsc;

use handshake_dependencies as store;
use handshake_dependencies::{Item, ItemState, Order, Places, State};
use serde::Serialize;
use tokio::runtime::Handle;
use tokio::task::AbortHandle;

use crate::{By, Wake};

/// One line of the page: what it is, how it is, and where.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Row {
    /// Purpose, version in the list, makers, sizes, checksums and licence.
    pub item: &'static Item,
    pub state: ItemState,
    /// Of its downloads.
    pub bytes: u64,
    /// The program that is used now.
    pub place: Option<PathBuf>,
    /// A copy on this computer that the person could choose instead.
    pub other: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    /// Everything that [`Dependencies::to_fetch`] names.
    FetchMissing,
    /// Fetch, repair or update it, with what it needs itself.
    Fetch(String),
    /// Use the version before this one.
    GoBack(String),
    /// Use the program that the person chose.
    ChooseOwn(String, PathBuf),
    ForgetOwn(String),
    Remove(String),
}

/// What is going on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Work {
    pub id: String,
    pub name: String,
    pub bytes: u64,
    /// 0 when it is no download.
    pub of: u64,
}

enum Answer {
    Looked(Vec<Row>, Vec<String>),
    Checked(Option<ItemState>),
    Progress(Work),
    Ended(Vec<String>),
}

/// The page Settings > Notes > Dependencies. Everything runs away from the window; call [`update`](Self::update) when it
/// is drawn.
pub struct Dependencies {
    runtime: Handle,
    wake: Wake,
    places: Places,
    sender: mpsc::Sender<Answer>,
    answers: mpsc::Receiver<Answer>,
    rows: Vec<Row>,
    to_fetch: Vec<String>,
    work: Option<Work>,
    running: Option<AbortHandle>,
    told: Vec<String>,
}

impl Dependencies {
    /// `opened`: the folders that are open; a program in one of them is never used.
    pub fn new(runtime: Handle, wake: Wake, opened: Vec<PathBuf>) -> Self {
        let (sender, answers) = mpsc::channel();
        let places = Places::of_this_computer(opened);
        let page = Self {
            runtime,
            wake,
            places,
            sender,
            answers,
            rows: Vec::new(),
            to_fetch: Vec::new(),
            work: None,
            running: None,
            told: Vec::new(),
        };
        page.look();
        page
    }

    /// Empty until the first look is done.
    pub fn rows(&self) -> &[Row] {
        &self.rows
    }

    /// What is missing, damaged or old and should be there, and how many bytes that is. Show this before fetching.
    pub fn to_fetch(&self) -> (&[String], u64) {
        (&self.to_fetch, self.to_fetch.iter().filter_map(|id| store::item(id)).map(Item::bytes).sum())
    }

    /// What [`Change::Fetch`] of this item fetches: itself and what is missing of what it needs.
    pub fn with_needs(&self, id: &str) -> Vec<&'static Item> {
        let mut wanted = Vec::new();
        self.collect(id, &mut wanted);
        wanted
    }

    fn collect(&self, id: &str, wanted: &mut Vec<&'static Item>) {
        let Some(item) = store::item(id) else { return };
        for need in &item.needs {
            let there = self.rows.iter().any(|row| row.item.id == *need && row.state.state == State::Present);
            if !there {
                self.collect(need, wanted);
            }
        }
        if !wanted.iter().any(|known| known.id == item.id) {
            wanted.push(item);
        }
    }

    pub fn work(&self) -> Option<&Work> {
        self.work.as_ref()
    }

    /// What the person should read, once.
    pub fn take_told(&mut self) -> Vec<String> {
        std::mem::take(&mut self.told)
    }

    /// Looks at all items again.
    pub fn look(&self) {
        let (places, sender, wake) = (self.places.clone(), self.sender.clone(), self.wake.clone());
        self.runtime.spawn_blocking(move || {
            let rows = store::states(&places).into_iter().filter_map(|state| row(state, &places)).collect();
            let orders = places.folder.as_deref().map(store::to_do).unwrap_or_default();
            let to_fetch = orders.iter().map(|order| order.item().id.clone()).collect();
            let _ = sender.send(Answer::Looked(rows, to_fetch));
            wake();
        });
    }

    /// Compares every byte of ours with what was installed. It changes nothing, so a model may ask for it too.
    pub fn check(&mut self, id: &str) {
        let (places, sender, wake, id) = (self.places.clone(), self.sender.clone(), self.wake.clone(), id.to_owned());
        self.runtime.spawn_blocking(move || {
            let _ = sender.send(Answer::Checked(store::check(&id, &places)));
            wake();
        });
    }

    /// Only for a person, who saw what it will do. One at a time.
    pub fn change(&mut self, change: Change, by: By) -> Result<(), String> {
        if by == By::Model {
            return Err("Only a person can change the programs that Handshake uses.".to_owned());
        }
        if self.running.is_some() {
            return Err("Wait until the other change is done, or stop it.".to_owned());
        }
        let folder = self.places.folder.clone().ok_or("This computer has no folder for the data of Handshake.")?;
        let orders: Vec<Order> = match &change {
            Change::FetchMissing => self.to_fetch.iter().filter_map(|id| Order::listed(id)).collect(),
            Change::Fetch(id) => self.with_needs(id).into_iter().cloned().map(Order::agreed).collect(),
            _ => Vec::new(),
        };
        let (sender, wake) = (self.sender.clone(), self.wake.clone());
        let task = if let Change::FetchMissing | Change::Fetch(_) = change {
            self.runtime.spawn(async move {
                let progress = |progress: store::Progress| {
                    let name = store::item(progress.id).map(|item| item.name.clone()).unwrap_or_default();
                    let id = progress.id.to_owned();
                    let _ = sender.send(Answer::Progress(Work { id, name, bytes: progress.bytes, of: progress.of }));
                    wake();
                };
                let mut told = Vec::new();
                for (id, outcome) in store::install_all(&orders, &folder, progress).await {
                    let name = store::item(&id).map_or(id.as_str(), |item| item.name.as_str());
                    told.push(match outcome {
                        Ok(installed) => format!("{name} {} is ready.", installed.version),
                        Err(error) => format!("{name}: {error}."),
                    });
                }
                let _ = sender.send(Answer::Ended(told));
                wake();
            })
        } else {
            self.runtime.spawn_blocking(move || {
                let _ = sender.send(Answer::Ended(vec![small(change, &folder)]));
                wake();
            })
        };
        self.running = Some(task.abort_handle());
        Ok(())
    }

    /// Stops a download. What came so far is kept for the next time.
    pub fn stop(&mut self) {
        if let Some(running) = self.running.take() {
            running.abort();
            self.work = None;
            self.look();
        }
    }

    /// True when programs were added or removed: then `LanguageHost::look_again` has something to find.
    pub fn update(&mut self) -> bool {
        let mut changed = false;
        while let Ok(answer) = self.answers.try_recv() {
            match answer {
                Answer::Looked(rows, to_fetch) => (self.rows, self.to_fetch) = (rows, to_fetch),
                Answer::Checked(Some(state)) => {
                    let whole = state.advice.unwrap_or("It is as it should be.");
                    self.told.push(format!("{}: {whole}", state.name));
                    if let Some(row) = self.rows.iter_mut().find(|row| row.state.id == state.id) {
                        row.state = state;
                    }
                }
                Answer::Checked(None) => {}
                Answer::Progress(work) if self.running.is_some() => self.work = Some(work),
                Answer::Progress(_) => {}
                Answer::Ended(told) => {
                    self.told.extend(told);
                    (self.work, self.running) = (None, None);
                    self.look();
                    changed = true;
                }
            }
        }
        changed
    }
}

fn row(state: ItemState, places: &Places) -> Option<Row> {
    let item = store::item(state.id)?;
    let place = item.programs.first().and_then(|program| store::locate(&program.name, places));
    let place = place.map(|located| located.file);
    let other = store::on_this_computer(state.id, places).filter(|other| place.as_ref() != Some(other));
    Some(Row { item, state, bytes: item.bytes(), place, other })
}

/// What needs no download. The result is for the person.
fn small(change: Change, folder: &std::path::Path) -> String {
    let (id, outcome) = match change {
        Change::GoBack(id) => {
            let outcome = store::roll_back(&id, folder).map(|installed| format!("{} is used again", installed.version));
            (id, outcome.map_err(|error| error.to_string()))
        }
        Change::ChooseOwn(id, file) => {
            let outcome = store::choose_own(&id, &file, folder).map(|()| format!("{} is used now", file.display()));
            (id, outcome.map_err(|error| error.to_string()))
        }
        Change::ForgetOwn(id) => {
            let outcome = store::forget_own(&id, folder).map(|()| "your own copy is no longer used".to_owned());
            (id, outcome.map_err(|error| error.to_string()))
        }
        Change::Remove(id) => {
            let outcome = store::remove(&id, folder).map(|()| "removed".to_owned());
            (id, outcome.map_err(|error| error.to_string()))
        }
        Change::FetchMissing | Change::Fetch(_) => return String::new(),
    };
    let name = store::item(&id).map_or(id.as_str(), |item| item.name.as_str()).to_owned();
    format!("{name}: {}.", outcome.unwrap_or_else(|why| why))
}
