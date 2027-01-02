//! The place of Notes Media, the one folder with the pictures and other files of all notes.

use std::path::{Path, PathBuf};

use handshake_dependencies::data_folder;
use handshake_settings_registry::{Kind, Level, Place, Setting};
use handshake_settings_values::Settings;
use serde_json::json;

/// It has a page of its own, which asks whether the files move along.
pub const MEDIA_FOLDER: &str = "handshake.notes.mediaFolder";

pub fn settings() -> Vec<Setting> {
    vec![Setting::new(
        MEDIA_FOLDER,
        Place::Notes,
        Kind::TextThat(is_folder),
        json!(""),
        "Notes Media",
        "The folder with the pictures and other files of your notes. Nothing chosen: a folder in the data of Handshake.",
        "handshake_settings_pages: MediaPage",
    )
    .up_to(Level::Person)
    .other_words("attachment folder path images files media location")]
}

fn is_folder(path: &str) -> Result<(), String> {
    if path.is_empty() || Path::new(path).is_absolute() {
        return Ok(());
    }
    Err("Give the whole path of the folder, such as D:\\Notes Media.".to_owned())
}

/// Where Notes Media is when nothing was chosen.
pub fn start_folder() -> Option<PathBuf> {
    data_folder().map(|data| data.join("Notes Media"))
}

/// The folder that counts. `None` when this computer has no data folder.
pub fn folder(settings: &Settings) -> Result<Option<PathBuf>, String> {
    let chosen: String = settings.get(MEDIA_FOLDER, None)?;
    Ok(if chosen.is_empty() { start_folder() } else { Some(PathBuf::from(chosen)) })
}
