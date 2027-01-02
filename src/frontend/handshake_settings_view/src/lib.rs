//! The settings as a part of the product window.
//!
//! [`part`] shows the places at the left, with a field to search all settings, and the page of the chosen one beside it. A
//! place shows its settings, each changed by its kind, and under them the page of its own that the host gave, such as
//! [`DependenciesPage`]. Another part opens a page, and a row on it, with
//! [`OpenTarget::Record`](handshake_shell_part::OpenTarget) of the kind [`KIND`] and the id:
//! `settings.notes.dependencies.git`, or `settings.value.` and the key of a setting.

mod dependencies;
mod found;
mod part;
mod places;
mod value;
mod values;

pub use dependencies::{DependenciesPage, Opened};
pub use part::{part, Bring, Entry, KIND};
