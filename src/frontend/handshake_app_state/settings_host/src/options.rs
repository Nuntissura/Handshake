use std::path::PathBuf;

use handshake_app_state_start_page::StartPage;
use handshake_code_editor_emmet::Settings as Emmet;
use handshake_code_editor_explorer_rules::{Hidden, Nesting};
use handshake_code_editor_file_history::Rules;
use handshake_code_editor_run_tasks::Shell;
use handshake_code_editor_spelling::Language;
use handshake_code_editor_text_encoding::Encoding;
use handshake_code_editor_todo_comments::Tags;
use handshake_code_editor_typing::TypingSettings;
use handshake_command_list::Choices;
use handshake_git::PullHow;
use handshake_menus::Bar;
use handshake_messages::Quiet;
use handshake_note_links::Style;
use handshake_note_presentation::{CalloutType, NoteOptions, View};
use handshake_settings_catalogue::{app, compare, emmet, files, git, history, media, notes, remarks, search, spelling, tasks, todo, tree, typing, workbench};
use handshake_settings_values::Settings;

/// The settings as the options of each part. What also depends on a document or on the colours is asked with
/// [`SettingsHost::settings`](crate::SettingsHost::settings): `files::on_save`, `typing::format`, `emmet::syntax` and
/// `terminal::terminal` of `handshake_settings_catalogue`.
pub struct Options {
    pub start_page: StartPage,
    pub commands: Choices,
    pub menu_bar: Bar,
    /// How the settings themselves are shown.
    pub settings_screen: workbench::Screen,
    /// For `Messages::in_view`.
    pub quiet: Quiet,
    /// The output stays where the person is, and follows at its end.
    pub output_stays: bool,
    /// For `Shortcuts::read`.
    pub shortcuts: String,
    pub typing: TypingSettings,
    /// For a file that is not UTF-8.
    pub other_encoding: Encoding,
    pub hidden: Hidden,
    pub hidden_from_search: Vec<String>,
    /// For the search in files.
    pub search: handshake_code_editor_folder_search::Choices,
    pub nesting: Nesting,
    /// For `Signs::set_choices` of the explorer.
    pub tree: handshake_code_editor_explorer::Choices,
    /// For the `View` of the explorer.
    pub compact_folders: bool,
    pub hide_ignored: bool,
    /// `None` when no versions of files are kept.
    pub history: Option<Rules>,
    /// How the compare view begins.
    pub compare: compare::Start,
    pub emmet: Emmet,
    /// How a newly opened note is shown.
    pub note_view: View,
    pub callout_types: Vec<CalloutType>,
    pub note_options: NoteOptions,
    /// What search, graph and suggestions leave out, for `Excluded::read`.
    pub excluded_notes: Vec<String>,
    /// How new links in notes are written.
    pub note_links: Style,
    /// The folder with the files of all notes. `None` when this computer has no data folder.
    pub media_folder: Option<PathBuf>,
    pub remarks: handshake_remarks::Choices,
    /// None when spelling is not checked.
    pub spelling: Vec<Language>,
    pub own_words: spelling::Words,
    pub todo: Tags,
    /// `None` when Git does not fetch by itself.
    pub fetch_every: Option<i64>,
    pub sync_how: PullHow,
    /// The error is for the person who starts a task: the chosen shell is not on this computer.
    pub task_shell: Result<Option<Shell>, String>,
}

impl Options {
    /// The error is a mistake in the code of Handshake, not of the person.
    pub(crate) fn read(settings: &Settings) -> Result<Self, String> {
        let (note_view, callout_types) = notes::notes(settings)?;
        Ok(Self {
            start_page: app::start_page(settings)?,
            commands: workbench::commands(settings)?,
            menu_bar: workbench::menu_bar(settings)?,
            settings_screen: workbench::screen(settings)?,
            quiet: workbench::quiet(settings)?,
            output_stays: workbench::smart_scroll(settings)?,
            shortcuts: app::shortcuts(settings)?,
            typing: typing::typing(settings)?,
            other_encoding: files::other_encoding(settings)?,
            hidden: files::hidden(settings)?,
            hidden_from_search: files::hidden_from_search(settings)?,
            search: search::choices(settings)?,
            nesting: files::nesting(settings)?,
            tree: tree::choices(settings)?,
            compact_folders: files::compact_folders(settings)?,
            hide_ignored: files::hide_ignored(settings)?,
            history: history::rules(settings)?,
            compare: compare::start(settings)?,
            emmet: emmet::emmet(settings)?,
            note_view,
            callout_types,
            note_options: notes::options(settings)?,
            excluded_notes: notes::excluded(settings)?,
            note_links: notes::links(settings)?,
            media_folder: media::folder(settings)?,
            remarks: remarks::choices(settings)?,
            spelling: spelling::languages(settings)?,
            own_words: spelling::words(settings)?,
            todo: todo::tags(settings)?,
            fetch_every: git::fetch_every(settings)?,
            sync_how: git::sync_how(settings)?,
            task_shell: tasks::shell(settings),
        })
    }
}
