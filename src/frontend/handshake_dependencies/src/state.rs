use std::path::Path;

use serde::Serialize;

use crate::choices::Choices;
use crate::folder::{Contents, Installed};
use crate::{item, locate, Item, Order, Origin, Places, LIST};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Present,
    Missing,
    /// Files of ours are gone or have another content.
    Damaged,
    /// Ours has another version than the list names.
    TooOld,
}

/// Holds no path, so it can go into a report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ItemState {
    pub id: &'static str,
    pub name: &'static str,
    /// What does not work without it.
    pub needed_for: &'static [String],
    /// Comes with the first installation. One that does not may well be missing.
    pub expected: bool,
    pub state: State,
    /// Only known for ours.
    pub version: Option<String>,
    pub origin: Option<Origin>,
    /// What a person can do, in one sentence. Nothing when all is well.
    pub advice: Option<&'static str>,
}

/// The whole list. It looks at every file of ours and starts nothing; do not call it where a window is drawn.
pub fn states(places: &Places) -> Vec<ItemState> {
    LIST.iter().map(|item| state(item, places, Contents::Sizes)).collect()
}

/// Like [`states`] for one item, but it compares every byte of ours with what was installed.
pub fn check(id: &str, places: &Places) -> Option<ItemState> {
    Some(state(item(id)?, places, Contents::Bytes))
}

fn state(item: &'static Item, places: &Places, contents: Contents) -> ItemState {
    let choices = places.folder.as_deref().map(Choices::read).unwrap_or_default();
    let located = item.programs.first().and_then(|program| locate(&program.name, places));
    let origin = located.as_ref().map(|located| located.origin);
    let ours = places.folder.as_deref().and_then(|folder| ours(item, folder, contents));
    let (state, advice) = match (origin, ours) {
        (Some(Origin::Chosen), _) => (State::Present, None),
        (_, Some(State::Damaged)) => (State::Damaged, Some("Repair it in Settings > Notes > Dependencies.")),
        (_, Some(State::TooOld)) if choices.held.contains(&item.id) => {
            (State::TooOld, Some("You went back to this version; update it in Settings > Notes > Dependencies."))
        }
        (_, Some(State::TooOld)) => (State::TooOld, Some("Update it in Settings > Notes > Dependencies.")),
        (Some(_), _) if choices.own.contains_key(&item.id) => {
            (State::Present, Some("The copy that you chose is gone, so another one is used."))
        }
        (Some(_), _) => (State::Present, None),
        (None, _) if !item.can_be_fetched() => {
            (State::Missing, Some("Handshake cannot fetch it yet, because its checksum is not fixed."))
        }
        (None, _) => (State::Missing, Some("Download it in Settings > Notes > Dependencies.")),
    };
    ItemState {
        id: &item.id,
        name: &item.name,
        needed_for: &item.needed_for,
        expected: item.first_install,
        state,
        version: located.and_then(|located| located.version),
        origin,
        advice,
    }
}

/// The state of our own copy, if there is one.
fn ours(item: &Item, folder: &Path, contents: Contents) -> Option<State> {
    let installed = Installed::read(folder, &item.id)?;
    Some(if !installed.is_whole(&folder.join(&item.id), contents) {
        State::Damaged
    } else if installed.version != item.version {
        State::TooOld
    } else {
        State::Present
    })
}

/// What Handshake fetches by itself, in the order of installing: all of the first installation that is not here as the list
/// names it. A program that is on this computer anyway changes nothing, because its version is not ours to choose. Left out
/// is what the person decided (an own copy, an earlier version, removed) and what has no fixed checksum.
pub fn to_do(folder: &Path) -> Vec<Order> {
    let choices = Choices::read(folder);
    let wanted = |item: &&Item| {
        let own = choices.own.get(&item.id).is_some_and(|file| file.is_file());
        let state = ours(item, folder, Contents::Sizes);
        let held = choices.held.contains(&item.id) && state == Some(State::TooOld);
        let decided = own || held || choices.removed.contains(&item.id);
        item.first_install && item.can_be_fetched() && !decided && state != Some(State::Present)
    };
    LIST.iter().filter(wanted).map(|item| Order(item.clone())).collect()
}
