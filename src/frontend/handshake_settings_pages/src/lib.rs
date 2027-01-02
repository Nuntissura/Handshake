//! Pages of the settings, without drawing code. Each implements [`Page`](handshake_page_view::Page) and works on the one
//! [`SettingsHost`](handshake_app_state_settings_host::SettingsHost) of the window. Who shows them calls its `update`.
//!
//! A model may read them. It changes nothing here.

mod json;
mod parts;
mod profiles;
mod proposals;

pub use json::JsonPage;
pub use profiles::ProfilesPage;
pub use proposals::ProposalsPage;
