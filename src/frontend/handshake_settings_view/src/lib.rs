//! The settings as a part of the product window.
//!
//! [`part`] shows the places at the left and the page of the chosen one beside it. Each [`Entry`] is a place with its
//! page; [`DependenciesPage`] is the one with the programs of Handshake. Another part opens a page, and a row on it, with
//! [`OpenTarget::Record`](handshake_shell_part::OpenTarget) of the kind [`KIND`] and the id, such as
//! `settings.notes.dependencies.git`.

mod dependencies;
mod part;
mod places;

pub use dependencies::DependenciesPage;
pub use part::{part, Entry, KIND};
