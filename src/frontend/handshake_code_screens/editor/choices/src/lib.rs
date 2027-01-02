//! What the person chose in the settings, for the open files and the text in the product window.
//!
//! [`follow`] gives the settings to [`OpenFiles`]; call it after each change of them. [`Chosen`] is for the text part: how
//! a text looks, how typing behaves, and what is formatted by itself.

use std::ops::Range;
use std::path::Path;
use std::sync::Arc;

use handshake_app_state_settings_host::{SettingsHost, Shared};
use handshake_code_documents::{Actor, AutoSave, OpenFiles, Options, TextDocument};
use handshake_code_editor_editor_config::settings_for;
use handshake_code_editor_highlight::Language;
use handshake_code_language::Languages;
use handshake_settings_catalogue::saving::{self, When};
use handshake_settings_catalogue::{editor, files, language_name, tabs};
use handshake_text_pane::TextPane;
use handshake_text_part::{Choices, Format, FormatChoice};

/// Saving, encodings, line ends, indents and languages follow the settings.
///
/// # Errors
///
/// A mistake in the code of Handshake, not of the person.
pub fn follow(host: &SettingsHost, files: &OpenFiles) -> Result<(), String> {
    let (settings, options) = (host.settings(), host.options());
    let auto_save = match saving::by_itself(settings)? {
        When::Never => AutoSave::Off,
        When::After(delay) => AutoSave::AfterDelay(delay),
        When::FileLeft => AutoSave::OnFocusChange,
        When::WindowLeft => AutoSave::OnWindowChange,
    };
    let (settings, typing) = (settings.clone(), Arc::new(options.typing.clone()));
    let associations = Arc::clone(&typing);
    let on_save = move |path: &Path| {
        let language = associations.language_for(&path.to_string_lossy()).or_else(|| Language::by_path(&path.to_string_lossy())).unwrap_or_else(Language::plain);
        files::on_save(&settings, language, settings_for(path)?)
    };
    let tabs = tabs::choices(host.settings())?;
    files.set_options(Options { auto_save, other: options.other_encoding, on_save: Arc::new(on_save), typing, tabs });
    Ok(())
}

/// The settings for the texts in view, and the programs that format them.
pub struct Chosen {
    pub settings: Shared,
    pub languages: Languages,
}

impl Choices for Chosen {
    fn revision(&self) -> u64 {
        self.settings.borrow().settings().revision()
    }

    fn dress(&self, pane: &mut TextPane) -> Result<(), String> {
        let host = self.settings.borrow();
        let document = Arc::clone(pane.view().document());
        let language = document.language();
        pane.set_options(&editor::look(host.settings(), Some(language_name(language)))?);
        let path = document.path().map(|path| path.to_string_lossy().into_owned());
        *pane.view().rules() = host.options().typing.chosen(language, path.as_deref()).rules();
        Ok(())
    }

    fn formatting(&self, language: &'static Language) -> Result<FormatChoice, String> {
        let host = self.settings.borrow();
        let chosen = saving::formatting(host.settings(), language)?;
        Ok(FormatChoice {
            on_save: chosen.on_save,
            on_paste: chosen.on_paste,
            on_type: chosen.on_type,
            actions_on_save: chosen.actions_on_save,
        })
    }
}

impl Format for Chosen {
    fn before_save(
        &self,
        document: &Arc<TextDocument>,
        format: bool,
        actions: Vec<String>,
        by: Actor,
        then: Box<dyn FnOnce()>,
    ) {
        self.languages.before_save(document, format, actions, by, then);
    }

    fn pasted(&self, document: &Arc<TextDocument>, range: Range<usize>, by: Actor) {
        self.languages.format_pasted(document, range, by);
    }

    fn typed(&self, document: &Arc<TextDocument>, at: usize, typed: char, by: Actor) {
        self.languages.format_typed(document, at, typed, by);
    }
}
