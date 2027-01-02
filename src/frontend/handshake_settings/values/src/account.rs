//! What is kept with the account of the person.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::layer::{self, Layer};

const SCHEMA: &str = "hsk.account_settings@1";
/// It is always there and keeps its name.
pub const FIRST_PROFILE: &str = "Default";
/// The setting with the keys of the settings that are the same in every profile. Like those, it is kept in the first one.
pub const IN_ALL_PROFILES: &str = "workbench.settings.applyToAllProfiles";
const LONGEST_NAME: usize = 60;

/// A set of choices with a name.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Profile {
    pub name: String,
    /// The text of its `settings.json`.
    pub settings: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Workspace {
    /// The profile in this workspace; `None` for the one that is used everywhere.
    profile: Option<String>,
    settings: String,
}

/// The profiles of a person and what differs for a workspace.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Account {
    schema: String,
    profiles: Vec<Profile>,
    chosen: String,
    workspaces: BTreeMap<String, Workspace>,
}

/// Which text of the account is changed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    /// By its name.
    Profile(String),
    /// By its id.
    Workspace(String),
}

/// A change that can be made again on a newer state, when another device saved in between.
#[derive(Clone, Debug, PartialEq)]
pub enum Change {
    Set { target: Target, key: String, language: Option<String>, value: Value },
    /// Back to what counts without this choice.
    Reset { target: Target, key: String, language: Option<String> },
    /// The whole text, from the JSON editor. `before` is the text that the person started from.
    Text { target: Target, before: String, after: String },
    AddProfile(Profile),
    RenameProfile { from: String, to: String },
    RemoveProfile(String),
    /// In one workspace, or everywhere. Without a name the workspace uses what is used everywhere.
    UseProfile { workspace: Option<String>, profile: Option<String> },
}

impl Default for Account {
    fn default() -> Self {
        Self {
            schema: SCHEMA.to_owned(),
            profiles: vec![Profile { name: FIRST_PROFILE.to_owned(), settings: String::new() }],
            chosen: FIRST_PROFILE.to_owned(),
            workspaces: BTreeMap::new(),
        }
    }
}

impl Account {
    /// From what was kept. An error means that it is from a newer Handshake or damaged; then nothing may be saved over it.
    pub fn read(kept: &Value) -> Result<Self, String> {
        if kept.is_null() || kept.as_object().is_some_and(|kept| kept.is_empty()) {
            return Ok(Self::default());
        }
        if kept["schema"] != SCHEMA {
            return Err("These settings were saved by another version of Handshake.".to_owned());
        }
        let account = Self::deserialize(kept).map_err(|error| format!("The saved settings cannot be read: {error}"))?;
        if account.profile(FIRST_PROFILE).is_none() {
            return Err("The saved settings have no first profile.".to_owned());
        }
        Ok(account)
    }

    pub fn kept(&self) -> Value {
        serde_json::to_value(self).unwrap_or_default()
    }

    pub fn profiles(&self) -> &[Profile] {
        &self.profiles
    }

    pub fn profile(&self, name: &str) -> Option<&Profile> {
        self.profiles.iter().find(|profile| profile.name == name)
    }

    /// The name of the profile that counts there.
    pub fn profile_in(&self, workspace: Option<&str>) -> &str {
        let own = workspace.and_then(|id| self.workspaces.get(id)?.profile.as_deref());
        own.unwrap_or(&self.chosen)
    }

    /// The profile that was chosen for this workspace alone.
    pub fn own_profile(&self, workspace: &str) -> Option<&str> {
        self.workspaces.get(workspace)?.profile.as_deref()
    }

    /// The text of a target; empty when nothing was chosen there.
    pub fn text(&self, target: &Target) -> &str {
        match target {
            Target::Profile(name) => self.profile(name).map_or("", |profile| &profile.settings),
            Target::Workspace(id) => self.workspaces.get(id).map_or("", |workspace| &workspace.settings),
        }
    }

    /// The settings that are the same in every profile.
    pub(crate) fn in_all_profiles(&self) -> Vec<String> {
        let first = Layer::read(self.text(&Target::Profile(FIRST_PROFILE.to_owned()))).unwrap_or_default();
        let named = first.get(IN_ALL_PROFILES, None).and_then(Value::as_array);
        let named = named.into_iter().flatten().filter_map(Value::as_str).map(str::to_owned);
        named.chain([IN_ALL_PROFILES.to_owned()]).collect()
    }

    /// Where a choice for this target is kept.
    fn keeper(&self, target: &Target, key: &str) -> Target {
        match target {
            Target::Profile(name) if name != FIRST_PROFILE && self.in_all_profiles().iter().any(|one| one == key) => {
                Target::Profile(FIRST_PROFILE.to_owned())
            }
            _ => target.clone(),
        }
    }

    fn text_mut(&mut self, target: &Target) -> Result<&mut String, String> {
        match target {
            Target::Profile(name) => {
                let found = self.profiles.iter_mut().find(|profile| profile.name == *name);
                found.map(|profile| &mut profile.settings).ok_or_else(|| no_profile(name))
            }
            Target::Workspace(id) => Ok(&mut self.workspaces.entry(id.clone()).or_default().settings),
        }
    }

    /// Makes the change, or changes nothing and says why. [`Settings::change`](crate::Settings::change) also checks
    /// the value.
    pub fn apply(&mut self, change: &Change) -> Result<(), String> {
        match change {
            Change::Set { target, key, language, value } => {
                let text = self.text_mut(&self.keeper(target, key))?;
                *text = layer::set(text, key, language.as_deref(), value)?;
            }
            Change::Reset { target, key, language } => {
                let text = self.text_mut(&self.keeper(target, key))?;
                *text = layer::reset(text, key, language.as_deref())?;
            }
            Change::Text { target, before, after } => {
                let text = self.text_mut(target)?;
                *text = if text == before { after.clone() } else { carried_over(text, before, after)? };
            }
            Change::AddProfile(profile) => {
                let name = self.free_name(&profile.name)?;
                Layer::read(&profile.settings)?;
                self.profiles.push(Profile { name, settings: profile.settings.clone() });
            }
            Change::RenameProfile { from, to } => {
                if from == FIRST_PROFILE {
                    return Err(format!("The profile {FIRST_PROFILE} keeps its name."));
                }
                let to = self.free_name(to)?;
                let profile = self.profiles.iter_mut().find(|profile| profile.name == *from);
                profile.ok_or_else(|| no_profile(from))?.name.clone_from(&to);
                let users = self.workspaces.values_mut().filter_map(|workspace| workspace.profile.as_mut());
                for user in users.chain([&mut self.chosen]).filter(|name| *name == from) {
                    user.clone_from(&to);
                }
            }
            Change::RemoveProfile(name) => {
                if name == FIRST_PROFILE {
                    return Err(format!("The profile {FIRST_PROFILE} cannot be removed."));
                }
                self.profiles.retain(|profile| profile.name != *name);
                for workspace in self.workspaces.values_mut().filter(|workspace| workspace.profile.as_ref() == Some(name)) {
                    workspace.profile = None;
                }
                if self.chosen == *name {
                    self.chosen = FIRST_PROFILE.to_owned();
                }
            }
            Change::UseProfile { workspace, profile } => {
                if let Some(name) = profile.as_ref().filter(|name| self.profile(name).is_none()) {
                    return Err(no_profile(name));
                }
                match workspace {
                    Some(id) => self.workspaces.entry(id.clone()).or_default().profile.clone_from(profile),
                    None => self.chosen = profile.clone().unwrap_or_else(|| FIRST_PROFILE.to_owned()),
                }
            }
        }
        Ok(())
    }

    fn free_name(&self, name: &str) -> Result<String, String> {
        let name = name.trim();
        if name.is_empty() || name.chars().count() > LONGEST_NAME {
            return Err(format!("Give the profile a name of at most {LONGEST_NAME} characters."));
        }
        if self.profiles.iter().any(|profile| profile.name.to_lowercase() == name.to_lowercase()) {
            return Err(format!("There is already a profile {name}."));
        }
        Ok(name.to_owned())
    }
}

fn no_profile(name: &str) -> String {
    format!("There is no profile {name}.")
}

/// `now` with what the person changed between `before` and `after`. The comments are those of `now`.
fn carried_over(now: &str, before: &str, after: &str) -> Result<String, String> {
    let (before, after) = (Layer::read(before)?, Layer::read(after)?);
    let places = |layer: &Layer| -> BTreeSet<(String, Option<String>)> {
        let one_each = layer.entries().flat_map(|(key, languages, _)| {
            let languages = languages.map_or(vec![None], |names| names.iter().cloned().map(Some).collect());
            languages.into_iter().map(move |language| (key.to_owned(), language))
        });
        one_each.collect()
    };
    let mut text = now.to_owned();
    for (key, language) in places(&before).union(&places(&after)) {
        let (key, language) = (key.as_str(), language.as_deref());
        let wanted = after.get(key, language);
        if wanted != before.get(key, language) {
            text = match wanted {
                Some(value) => layer::set(&text, key, language, value)?,
                None => layer::reset(&text, key, language)?,
            };
        }
    }
    Ok(text)
}
