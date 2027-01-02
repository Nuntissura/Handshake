//! Which value counts.

use std::collections::BTreeSet;
use std::sync::Arc;

use handshake_settings_registry::{Level, Registry, Setting};
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::layer::{self, Layer};
use crate::{Account, Change, Target, FIRST_PROFILE};

/// The `.vscode/settings.json` of the folder that the person works in.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Folder {
    pub text: String,
    /// The person trusts what is in the folder.
    pub trusted: bool,
}

/// The value that counts, and why.
#[derive(Clone, Debug, PartialEq)]
pub struct Found {
    pub value: Value,
    /// The strongest place where it was chosen; `None` for the start value.
    pub from: Option<Level>,
    /// It was chosen for this language.
    pub for_language: bool,
    pub ignored: Vec<Ignored>,
}

/// A choice that does not count.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ignored {
    pub level: Level,
    pub why: String,
}

/// The settings of the signed-in person, at the place where the person is.
#[derive(Clone, Debug)]
pub struct Settings {
    registry: Arc<Registry>,
    account: Account,
    workspace: Option<String>,
    folder: Option<Folder>,
    person_layer: Layer,
    workspace_layer: Layer,
    folder_layer: Layer,
    folder_problem: Option<String>,
    revision: u64,
}

/// Why a choice at this level does not count.
pub(crate) fn refusal(setting: &Setting, level: Level, for_language: bool, trusted: bool) -> Option<String> {
    if level > setting.up_to {
        let whose = if setting.up_to == Level::Person { "the person" } else { "the person or a workspace" };
        return Some(format!("{} can only be chosen for {whose}.", setting.name));
    }
    if for_language && !setting.per_language {
        return Some(format!("{} cannot differ for a language.", setting.name));
    }
    match setting.danger {
        Some(danger) if level == Level::Folder && !trusted => {
            Some(format!("{danger} That is why a folder that you do not trust cannot choose it."))
        }
        _ => None,
    }
}

impl Settings {
    pub fn new(registry: Arc<Registry>, account: Account) -> Self {
        let mut settings = Self {
            registry,
            account,
            workspace: None,
            folder: None,
            person_layer: Layer::default(),
            workspace_layer: Layer::default(),
            folder_layer: Layer::default(),
            folder_problem: None,
            revision: 0,
        };
        settings.read_again();
        settings
    }

    fn read_again(&mut self) {
        // A text that cannot be read is never kept with the account.
        let read = |target: Option<Target>| target.map_or_else(Layer::default, |target| Layer::read(self.account.text(&target)).unwrap_or_default());
        let (mut person, workspace) = (read(self.target(Level::Person)), read(self.target(Level::Workspace)));
        if self.account.profile_in(self.workspace.as_deref()) != FIRST_PROFILE {
            let first = read(Some(Target::Profile(FIRST_PROFILE.to_owned())));
            person.take_over(&first, &self.account.in_all_profiles());
        }
        let folder = Layer::read(self.folder.as_ref().map_or("", |folder| &folder.text));
        (self.person_layer, self.workspace_layer) = (person, workspace);
        self.folder_problem = folder.as_ref().err().cloned();
        self.folder_layer = folder.unwrap_or_default();
        self.revision += 1;
    }

    pub fn registry(&self) -> &Registry {
        &self.registry
    }

    pub fn account(&self) -> &Account {
        &self.account
    }

    /// Goes up with every change. What was made from the settings is made again when it differs.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Why the settings of the folder are not used at all.
    pub fn folder_problem(&self) -> Option<&str> {
        self.folder_problem.as_deref()
    }

    pub fn set_account(&mut self, account: Account) {
        if self.account != account {
            self.account = account;
            self.read_again();
        }
    }

    pub fn set_workspace(&mut self, id: Option<String>) {
        if self.workspace != id {
            self.workspace = id;
            self.read_again();
        }
    }

    pub fn set_folder(&mut self, folder: Option<Folder>) {
        if self.folder != folder {
            self.folder = folder;
            self.read_again();
        }
    }

    /// Where a choice at this level is kept. `None` for a folder, which has a file of its own, and without a workspace.
    pub fn target(&self, level: Level) -> Option<Target> {
        match level {
            Level::Person => Some(Target::Profile(self.account.profile_in(self.workspace.as_deref()).to_owned())),
            Level::Workspace => self.workspace.clone().map(Target::Workspace),
            Level::Folder => None,
        }
    }

    /// Checks the change and makes it. Nothing is changed when it is refused.
    pub fn change(&mut self, change: &Change) -> Result<(), String> {
        match change {
            Change::Set { target, key, language, value } => {
                let level = match target {
                    Target::Profile(_) => Level::Person,
                    Target::Workspace(_) => Level::Workspace,
                };
                self.check(level, key, language.as_deref(), value)?;
            }
            Change::Text { after, .. } => drop(Layer::read(after)?),
            _ => {}
        }
        let mut account = self.account.clone();
        account.apply(change)?;
        self.set_account(account);
        Ok(())
    }

    /// The text for the `.vscode/settings.json` of the folder with this choice, or without it. The host writes the
    /// file and then calls [`Settings::set_folder`].
    pub fn folder_text(&self, key: &str, language: Option<&str>, value: Option<&Value>) -> Result<String, String> {
        let text = self.folder.as_ref().map_or("", |folder| &folder.text);
        match value {
            Some(value) => {
                self.check(Level::Folder, key, language, value)?;
                layer::set(text, key, language, value)
            }
            None => layer::reset(text, key, language),
        }
    }

    fn check(&self, level: Level, key: &str, language: Option<&str>, value: &Value) -> Result<(), String> {
        let setting = self.registry.get(key).ok_or_else(|| format!("There is no setting {key}."))?;
        if let Some(why) = refusal(setting, level, language.is_some(), self.is_trusted()) {
            return Err(why);
        }
        setting.kind.faults(value).into_iter().next().map_or(Ok(()), |fault| Err(fault.text))
    }

    fn is_trusted(&self) -> bool {
        self.folder.as_ref().is_some_and(|folder| folder.trusted)
    }

    fn layer(&self, level: Level) -> &Layer {
        match level {
            Level::Person => &self.person_layer,
            Level::Workspace => &self.workspace_layer,
            Level::Folder => &self.folder_layer,
        }
    }

    /// What was chosen at exactly this place, whether it counts or not. This is the mark "changed".
    pub fn chosen(&self, level: Level, key: &str, language: Option<&str>) -> Option<&Value> {
        self.layer(level).get(key, language)
    }

    /// The languages for which something was chosen, at any level.
    pub fn languages(&self) -> BTreeSet<&str> {
        let layers = [&self.person_layer, &self.workspace_layer, &self.folder_layer];
        layers.into_iter().flat_map(|layer| &layer.languages).flat_map(|(names, _)| names).map(String::as_str).collect()
    }

    /// The registered settings that were changed at this level, also for a language only.
    pub fn changed(&self, level: Level) -> Vec<&Setting> {
        let layer = self.layer(level);
        self.registry.all().filter(|setting| layer.entries().any(|(key, ..)| key == setting.key)).collect()
    }

    /// `None` when no part of Handshake registered this key.
    pub fn found(&self, key: &str, language: Option<&str>) -> Option<Found> {
        let setting = self.registry.get(key)?;
        let mut found = Found { value: setting.start.clone(), from: None, for_language: false, ignored: Vec::new() };
        let languages = [None, language.filter(|_| setting.per_language)];
        for (at, language) in languages.into_iter().enumerate() {
            if at == 1 && language.is_none() {
                break;
            }
            for level in [Level::Person, Level::Workspace, Level::Folder] {
                let Some(value) = self.layer(level).get(key, language) else { continue };
                let why = refusal(setting, level, language.is_some(), self.is_trusted())
                    .or_else(|| setting.kind.faults(value).into_iter().next().map(|fault| fault.text));
                if let Some(why) = why {
                    found.ignored.push(Ignored { level, why });
                    continue;
                }
                (found.from, found.for_language) = (Some(level), language.is_some());
                match (&mut found.value, value) {
                    (Value::Object(known), Value::Object(more)) if setting.kind.is_added_to() => {
                        known.extend(more.clone());
                    }
                    (known, value) => known.clone_from(value),
                }
            }
        }
        Some(found)
    }

    /// The value that counts, for the code that acts on it. The error is a mistake in that code, not of the person.
    pub fn get<T: DeserializeOwned>(&self, key: &str, language: Option<&str>) -> Result<T, String> {
        let found = self.found(key, language).ok_or_else(|| format!("The setting {key} is not registered."))?;
        serde_json::from_value(found.value).map_err(|error| format!("The setting {key} is read in another form: {error}"))
    }
}
