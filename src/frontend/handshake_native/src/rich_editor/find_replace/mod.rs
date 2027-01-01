//! The find and replace panel; its state and replaces are in the find_replace crate.

pub mod highlight_layer;
pub mod panel;

use egui::accesskit;

pub use handshake_rich_editor_find_replace::*;

/// The AccessKit role of the panel container. The MT scope frames the panel as a search surface;
/// accesskit 0.21.1 exposes `Role::SearchInput` for a search container, but to keep the role
/// field-correct as a generic grouping container (the panel holds two inputs + buttons, it is not
/// itself a single text input) we use `Role::Group` — the nearest correct container role
/// (ACCESSKIT VARIANT impl note: field-correct nearest role). The find/replace INPUTS carry the
/// text-input role below.
pub const FIND_PANEL_ROLE: accesskit::Role = accesskit::Role::Group;

/// The AccessKit role of the find/replace text inputs (`Role::TextInput`).
pub const FIND_INPUT_ROLE: accesskit::Role = accesskit::Role::TextInput;

/// The AccessKit role of the inline regex-error text. The React panel marks it `role="alert"`;
/// accesskit 0.21.1's nearest is `Role::Label` with a live-region semantics — we use `Role::Label`
/// (the field-correct nearest variant) so the error text is a labeled, readable node.
pub const FIND_ERROR_ROLE: accesskit::Role = accesskit::Role::Label;
