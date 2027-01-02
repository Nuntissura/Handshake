//! What an app does around the settings, without a screen.
//!
//! [`SettingsHost`] keeps the settings with the signed-in person, reads and writes those of the folder on disk, holds
//! what models propose, and gives each part of Handshake its [`Options`]. The app calls [`SettingsHost::update`]
//! whenever it draws; `wake` asks for that when something came in.
//!
//! A model may read all of this. It changes nothing itself: it hands in a proposal, and a person accepts that here.

mod folder;
mod host;
mod options;

pub use handshake_app_state_language_host::{By, Wake};
pub use host::{SettingsHost, Update};
pub use options::Options;

/// The one host of the window. Nobody keeps it borrowed while another page is called.
pub type Shared = std::rc::Rc<std::cell::RefCell<SettingsHost>>;
