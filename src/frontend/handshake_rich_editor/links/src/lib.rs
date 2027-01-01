//! Links between notes: wikilinks, backlinks, embedded notes and inline tags.

pub mod autocomplete;
pub mod client;
pub mod confirm;
pub mod events;
pub mod outgoing;
pub mod preview;
pub mod resolver;
pub mod runtime;
pub mod tag_menu;
pub mod tags;
pub mod transclusion_resolver;

/// The `ref_kind` of a link to a code symbol.
pub const CODE_REF_KIND: &str = "code";
