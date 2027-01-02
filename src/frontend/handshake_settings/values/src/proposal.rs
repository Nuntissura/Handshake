//! What a model wants changed. It counts only after a person accepted it.

use serde::Deserialize;
use serde_json::Value;

use crate::{Change, Target};

/// As the backend hands it out. Show the person who asks, the reason, and both the present and the wanted value; the
/// setting itself says whether it starts a program or opens access.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Proposal {
    pub id: String,
    /// Who handed it in, from the login and not from what the model says.
    pub by: String,
    pub reason: String,
    pub change: Wanted,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Wanted {
    pub key: String,
    pub language: Option<String>,
    /// Without a value the setting goes back to its start value.
    pub value: Option<Value>,
}

impl Proposal {
    /// For [`Settings::change`](crate::Settings::change), once the person accepted it. That refuses a value that the
    /// setting does not allow.
    pub fn accepted(&self, target: Target) -> Change {
        let Wanted { key, language, value } = self.change.clone();
        match value {
            Some(value) => Change::Set { target, key, language, value },
            None => Change::Reset { target, key, language },
        }
    }
}
