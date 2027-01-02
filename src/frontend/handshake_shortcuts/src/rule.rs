use serde_json::Value as Json;

use crate::{Command, Keys, When};

/// Who set a shortcut.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Start,
    Person,
}

/// One shortcut in force. Of two with the same keys the later one goes first.
#[derive(Clone, Debug)]
pub(crate) struct Rule {
    pub keys: Keys,
    /// `None` takes the keys from every command before it.
    pub command: Option<&'static Command>,
    pub when: When,
    pub args: Option<Json>,
    pub source: Source,
}

/// One line of the list of shortcuts: a command, with its keys when it has any.
#[derive(Clone, Debug)]
pub struct Row {
    pub command: &'static Command,
    pub keys: Option<Keys>,
    pub when: When,
    pub args: Option<Json>,
    pub source: Source,
}

impl Row {
    pub(crate) fn of(rule: &Rule) -> Option<Self> {
        Some(Self {
            command: rule.command?,
            keys: Some(rule.keys.clone()),
            when: rule.when.clone(),
            args: rule.args.clone(),
            source: rule.source,
        })
    }
}
