use std::collections::BTreeMap;

use crate::{Place, Setting};

/// Something on a page that is no setting but has to be found, such as a helper program on the page Dependencies.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    pub id: String,
    pub place: Place,
    pub name: String,
    pub explanation: String,
}

/// All settings of Handshake.
#[derive(Clone, Debug, Default)]
pub struct Registry {
    settings: BTreeMap<&'static str, Setting>,
    /// The keys in the order in which the parts gave them, which is the order on the screen.
    order: Vec<&'static str>,
    items: Vec<Item>,
}

impl Registry {
    /// Adds the settings of one part. The error names a setting that is not right; then none of them is added.
    pub fn add(&mut self, settings: Vec<Setting>) -> Result<(), String> {
        for (at, setting) in settings.iter().enumerate() {
            let key = setting.key;
            if self.settings.contains_key(key) || settings[..at].iter().any(|other| other.key == key) {
                return Err(format!("The setting {key} is registered twice."));
            }
            if setting.read_by.trim().is_empty() {
                return Err(format!("The setting {key} does not say which code reads it."));
            }
            if let Some(fault) = setting.kind.faults(&setting.start).first() {
                return Err(format!("The start value of {key} cannot be used: {}", fault.text));
            }
        }
        for setting in settings {
            self.order.push(setting.key);
            self.settings.insert(setting.key, setting);
        }
        Ok(())
    }

    /// Puts these in the place of the items of that page.
    pub fn set_items(&mut self, place: Place, items: Vec<Item>) {
        self.items.retain(|item| item.place != place);
        self.items.extend(items);
    }

    pub fn get(&self, key: &str) -> Option<&Setting> {
        self.settings.get(key)
    }

    pub fn all(&self) -> impl Iterator<Item = &Setting> {
        self.order.iter().filter_map(|key| self.settings.get(key))
    }

    pub fn items(&self) -> &[Item] {
        &self.items
    }

    /// The pages with something on them, in the order of the screen. Notes is always there, with the pages under it.
    pub fn places(&self) -> Vec<Place> {
        let used = |place: Place| {
            self.all().any(|setting| setting.place == place) || self.items.iter().any(|item| item.place == place)
        };
        Place::ALL.into_iter().filter(|place| *place == Place::Notes || used(*place)).collect()
    }
}
