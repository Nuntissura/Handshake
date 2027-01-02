//! Changes one setting of the person, from a page that is not of the settings.

use std::time::Instant;

use handshake_app_state_settings_host::{By, Shared};
use handshake_page_view::Actor;
use handshake_settings_registry::Level;
use handshake_settings_values::Change;
use serde_json::Value;

pub(crate) fn set(settings: &Shared, key: &str, value: Value, actor: Actor) -> Result<(), String> {
    let mut host = settings.borrow_mut();
    let by = match actor {
        Actor::Person => By::Person,
        Actor::Model => By::Model,
    };
    // Where the choice counts now, so that the change is seen.
    let level = host.settings().found(key, None).and_then(|found| found.from).unwrap_or(Level::Person);
    let target = host.settings().target(level).ok_or("This is set in the folder. Change it in the settings.")?;
    host.change(Change::Set { target, key: key.to_owned(), language: None, value }, by, Instant::now())
}
