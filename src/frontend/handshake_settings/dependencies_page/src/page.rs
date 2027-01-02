//! What stands on the page.

use std::path::PathBuf;

use handshake_dependencies::{Group as Kind, Item, Origin, State};
use handshake_settings_registry::Place;
use serde::Serialize;

use crate::text::{agree, size, NO_CHECKSUM};
use crate::work::{Dependencies, Found};
use crate::Action;

/// What a part of the page is for a screen reader.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Page,
    /// A heading with the list under it.
    Group,
    Row,
    Button,
    ProgressBar,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Tone {
    Good,
    /// Nothing is wrong, but it is not here.
    Quiet,
    Busy,
    Bad,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Page {
    pub id: &'static str,
    pub role: Role,
    pub name: &'static str,
    /// How it is as a whole. To be read aloud when it changes.
    pub summary: String,
    pub buttons: Vec<Button>,
    /// Empty until the first look is done.
    pub groups: Vec<Group>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Group {
    pub id: String,
    pub role: Role,
    pub name: &'static str,
    pub rows: Vec<Row>,
}

/// One program.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Row {
    pub id: String,
    pub role: Role,
    /// Its id in the list of programs and in the search of the settings.
    pub item: &'static str,
    pub name: &'static str,
    pub purpose: &'static str,
    /// What does not work without it.
    pub needed_for: &'static [String],
    /// The one in the list, which Handshake fetches.
    pub version: &'static str,
    /// The one that is used, when it is known.
    pub used_version: Option<String>,
    /// Of its downloads.
    pub size: String,
    pub licence: &'static str,
    pub home: &'static str,
    /// Of each download: where it comes from, and the name of the checksum with the sum.
    pub downloads: Vec<(&'static str, String)>,
    pub state: &'static str,
    pub tone: Tone,
    /// The program that is used.
    pub place: Option<PathBuf>,
    /// What is the matter, or what a person can do.
    pub note: Option<String>,
    pub progress: Option<Bar>,
    pub buttons: Vec<Button>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Bar {
    pub id: String,
    pub role: Role,
    pub name: String,
    pub bytes: u64,
    pub of: u64,
    /// As it is read aloud.
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Button {
    pub id: String,
    pub role: Role,
    /// On the button.
    pub label: &'static str,
    /// For a screen reader, with the program in it.
    pub name: String,
    /// Ask this first, and press only after a yes.
    pub ask: Option<String>,
    /// Why it does not work now.
    pub disabled: Option<&'static str>,
    pub action: Action,
}

const GROUPS: [(Kind, &str, &str); 6] = [
    (Kind::Basics, "basics", "Basics"),
    (Kind::Build, "build", "Compilers and build tools"),
    (Kind::Languages, "languages", "Language helpers"),
    (Kind::Debuggers, "debuggers", "Debuggers"),
    (Kind::Notebooks, "notebooks", "Notebooks"),
    (Kind::Engines, "engines", "Engines"),
];

const WAIT: &str = "Wait until the other change is done, or stop it.";

impl Dependencies {
    pub fn page(&self) -> Page {
        let id = Place::Dependencies.id();
        let groups = GROUPS.iter().filter_map(|(kind, key, name)| {
            let rows: Vec<Row> =
                self.found.iter().filter(|found| found.item.group == *kind).map(|found| self.row(found)).collect();
            let group = Group { id: format!("{id}.group.{key}"), role: Role::Group, name, rows };
            (!group.rows.is_empty()).then_some(group)
        });
        Page {
            id,
            role: Role::Page,
            name: Place::Dependencies.title(),
            summary: self.summary(),
            buttons: self.page_buttons(id),
            groups: groups.collect(),
        }
    }

    fn summary(&self) -> String {
        if let Some(work) = &self.work {
            return format!("{} is being installed: {} of {}.", work.item.name, size(work.bytes), size(work.item.bytes()));
        }
        if self.found.is_empty() {
            return "Looking which programs are here.".to_owned();
        }
        let missing = self.missing();
        if missing.is_empty() {
            return "Handshake has all its programs.".to_owned();
        }
        let bytes = missing.iter().map(|item| item.bytes()).sum();
        let count = match missing.len() {
            1 => "1 program".to_owned(),
            count => format!("{count} programs"),
        };
        format!("Handshake still has to fetch {count} of its own, a download of {}.", size(bytes))
    }

    fn page_buttons(&self, id: &str) -> Vec<Button> {
        let button = |key: &str, label: &'static str, action| Button {
            id: format!("{id}.{key}"),
            role: Role::Button,
            label,
            name: label.to_owned(),
            ask: None,
            disabled: None,
            action,
        };
        let mut buttons = vec![button("look-again", "Look again", Action::Look)];
        let missing = self.missing();
        if !missing.is_empty() {
            let mut all = button("fetch-missing", "Install all", Action::FetchMissing);
            all.ask = Some(agree(&missing));
            all.disabled = self.is_busy().then_some(WAIT);
            buttons.push(all);
        }
        buttons
    }

    fn row(&self, found: &Found) -> Row {
        let item = found.item;
        let id = format!("{}.{}", Place::Dependencies.id(), item.id);
        let work = self.work.as_ref().filter(|work| work.item.id == item.id);
        let (state, tone) = if work.is_some() {
            ("Installing", Tone::Busy)
        } else if self.checking.contains(&item.id) {
            ("Checking", Tone::Busy)
        } else {
            match (found.state.state, found.state.origin) {
                (State::Present, Some(Origin::Chosen)) => ("Your own copy", Tone::Good),
                (State::Present, Some(Origin::Computer)) => ("Here, not from Handshake", Tone::Good),
                (State::Present, _) => ("Installed", Tone::Good),
                (State::Damaged, _) => ("Damaged", Tone::Bad),
                (State::TooOld, _) => ("Old version", Tone::Bad),
                (State::Missing, _) if item.first_install => ("Missing", Tone::Bad),
                (State::Missing, _) => ("Not installed", Tone::Quiet),
            }
        };
        let advice = match found.state.state {
            State::Missing if !item.can_be_fetched() => Some(NO_CHECKSUM),
            State::Missing if found.fetched > 0 => Some("A part of the download is here. Press Continue to go on."),
            State::Missing => None,
            State::Damaged => Some("Files of it are gone or changed."),
            State::TooOld => Some("The list has a newer version."),
            State::Present => found.state.advice,
        };
        let note = self.notes.get(&item.id).cloned().or_else(|| advice.map(str::to_owned));
        let downloads = item.downloads.iter().map(|download| {
            let sum = download.checksum().map(|(kind, sum)| format!("{kind} {sum}"));
            (download.url.as_str(), sum.unwrap_or_else(|| "no checksum".to_owned()))
        });
        Row {
            role: Role::Row,
            item: &item.id,
            name: &item.name,
            purpose: &item.purpose,
            needed_for: &item.needed_for,
            version: &item.version,
            used_version: found.state.version.clone(),
            size: if item.can_be_fetched() { size(item.bytes()) } else { "unknown".to_owned() },
            licence: &item.licence,
            home: &item.home,
            downloads: downloads.collect(),
            state,
            tone,
            place: found.place.clone(),
            note: if work.is_some() { None } else { note },
            progress: work.map(|work| Bar {
                id: format!("{id}.progress"),
                role: Role::ProgressBar,
                name: format!("Download of {}", item.name),
                bytes: work.bytes,
                of: item.bytes(),
                text: format!("{} of {}", size(work.bytes), size(item.bytes())),
            }),
            buttons: self.row_buttons(found, &id, work.is_some()),
            id,
        }
    }

    fn row_buttons(&self, found: &Found, id: &str, working: bool) -> Vec<Button> {
        let item: &'static Item = found.item;
        let busy = self.is_busy().then_some(WAIT);
        let button = |key: &str, label: &'static str, ask: Option<String>, action| Button {
            id: format!("{id}.{key}"),
            role: Role::Button,
            label,
            name: format!("{label}: {}", item.name),
            ask,
            disabled: busy,
            action,
        };
        let key = || item.id.clone();
        if working {
            let stop = button("stop", "Stop", None, Action::Stop);
            return vec![Button { disabled: None, ..stop }];
        }
        let (state, origin) = (found.state.state, found.state.origin);
        let mut buttons = Vec::new();
        let ours = state == State::Present && origin == Some(Origin::Handshake);
        if item.can_be_fetched() && !ours {
            let label = match state {
                _ if found.fetched > 0 => "Continue",
                State::Damaged => "Repair",
                State::TooOld => "Update",
                State::Missing => "Install",
                State::Present => "Install the one of Handshake",
            };
            buttons.push(button("fetch", label, Some(agree(&self.with_needs(&item.id))), Action::Fetch(key())));
        }
        if found.installed {
            buttons.push(button("check", "Check", None, Action::Check(key())));
        }
        if let Some(version) = &found.previous {
            let ask = format!("Use {} {version} again?", item.name);
            buttons.push(button("go-back", "Go back", Some(ask), Action::GoBack(key())));
        }
        if let Some(other) = &found.other {
            let ask = format!("Use {} instead of the one of Handshake?", other.display());
            let action = Action::UseOwn(key(), other.clone());
            buttons.push(button("use-other", "Use the one on this computer", Some(ask), action));
        }
        buttons.push(button("choose-file", "Choose your own copy", None, Action::ChooseFile(key())));
        if origin == Some(Origin::Chosen) {
            buttons.push(button("forget-own", "Stop using your own copy", None, Action::ForgetOwn(key())));
        }
        if found.installed || found.fetched > 0 {
            let ask = format!(
                "Remove {}? What does not work without it: {}. Your own files stay.",
                item.name,
                item.needed_for.join(", ")
            );
            buttons.push(button("remove", "Remove", Some(ask), Action::Remove(key())));
        }
        buttons
    }
}
