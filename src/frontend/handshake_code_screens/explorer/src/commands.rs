//! What can be done with the files of the tree. Only the person changes files here.

use std::path::{Path, PathBuf};

use handshake_code_documents::Actor;
use handshake_code_editor_explorer::{Edit, Kind, OpenFile, Work};
use handshake_shell_part::shortcuts::Command;
use handshake_shell_part::PartContext;
use handshake_shell_window::Origin;

use crate::field::Field;
use crate::foot::Question;
use crate::part::{actor, ExplorerPart, Typing};
use crate::PART;

pub(crate) const RUNS: &[&str] = &[
    "show_explorer",
    "open_folder",
    "close_folder",
    "add_folder",
    "remove_folder",
    "explorer_new_file",
    "explorer_new_folder",
    "explorer_rename",
    "explorer_delete",
    "explorer_copy_path",
    "explorer_copy_relative_path",
    "explorer_reveal",
    "explorer_collapse_all",
    "explorer_refresh",
    "explorer_select_all",
];

const PERSON_ONLY: &str = "Only a person can change files here.";

impl ExplorerPart {
    pub(crate) fn run_command(&mut self, command: &Command, context: &mut PartContext<'_>) -> bool {
        self.error = None;
        let focus = self.explorer.focus().map(Path::to_owned);
        match command.name {
            "show_explorer" => context.show(PART),
            "open_folder" => self.choose_folder(false, context.origin),
            "add_folder" => self.choose_folder(true, context.origin),
            "close_folder" => {
                for folder in self.files.folders() {
                    self.close_folder(&folder, context.origin);
                }
            }
            "remove_folder" => match focus.as_deref().and_then(|path| self.explorer.root_of(path)).map(Path::to_owned) {
                Some(root) => self.close_folder(&root, context.origin),
                None => return false,
            },
            "explorer_new_file" => return self.new_entry(false, context),
            "explorer_new_folder" => return self.new_entry(true, context),
            "explorer_rename" => match focus {
                Some(path) => self.rename(path, context),
                None => return false,
            },
            "explorer_delete" => return self.ask_to_delete(context.origin),
            "explorer_copy_path" | "explorer_copy_relative_path" => {
                let text = self.explorer.paths_as_text(None, command.name == "explorer_copy_relative_path");
                if text.is_empty() {
                    return false;
                }
                if context.copy(&text).is_err() {
                    self.error = Some("This could not be copied. Another program may be using the clipboard.".to_owned());
                }
            }
            "explorer_reveal" => match focus.filter(|path| !self.explorer.is_in_place(path)) {
                Some(path) if actor(context.origin) == Actor::Person => self.error = show_in_windows(&path).err(),
                Some(_) => self.error = Some("Only a person can open another program.".to_owned()),
                None => return false,
            },
            "explorer_collapse_all" => self.explorer.close_all(),
            "explorer_refresh" => self.explorer.refresh(),
            "explorer_select_all" => self.explorer.pick_all(),
            _ => return false,
        }
        true
    }

    pub(crate) fn choose_folder(&mut self, beside: bool, origin: Origin) {
        // The dialog takes the keyboard, so a model does not open it.
        self.error = match (actor(origin), self.waker.get()) {
            (Actor::Person, Some(waker)) => {
                self.beside = beside;
                self.choosing.start(waker.clone()).err()
            }
            (Actor::Person, None) => None,
            _ => Some("Only a person can choose a folder.".to_owned()),
        };
    }

    fn close_folder(&mut self, folder: &Path, origin: Origin) {
        if let Err(error) = self.files.remove_folder(folder, actor(origin)) {
            self.error = Some(error);
        }
    }

    fn new_entry(&mut self, folder: bool, context: &mut PartContext<'_>) -> bool {
        if actor(context.origin) != Actor::Person {
            self.error = Some(PERSON_ONLY.to_owned());
            return true;
        }
        let Some(dir) = self.explorer.target(None) else { return false };
        self.clear_filter();
        let (edit, label) = if folder {
            (Edit::NewFolder { dir }, "Name of the new folder")
        } else {
            (Edit::NewFile { dir }, "Name of the new file")
        };
        self.explorer.edit(edit);
        self.name = Field::new("explorer.name", label, "", "");
        self.type_name(context);
        true
    }

    fn rename(&mut self, path: PathBuf, context: &mut PartContext<'_>) {
        if actor(context.origin) != Actor::Person {
            self.error = Some(PERSON_ONLY.to_owned());
            return;
        }
        if self.explorer.roots().any(|root| root == path) {
            self.error = Some("An opened folder keeps its name while it is open here.".to_owned());
            return;
        }
        let Some(name) = path.file_name().map(|name| name.to_string_lossy().into_owned()) else { return };
        self.name = Field::new("explorer.name", "New name", "", &name);
        if let Some(field) = &mut self.name {
            field.select_stem();
        }
        self.explorer.edit(Edit::Rename { path });
        self.type_name(context);
    }

    fn type_name(&mut self, context: &mut PartContext<'_>) {
        self.typing = self.name.is_some().then_some(Typing::Name);
        self.reveal_name = true;
        context.show(PART);
    }

    /// The name was typed to its end. What a model typed is not carried out.
    pub(crate) fn finish_name(&mut self, origin: Origin) {
        self.typing = None;
        let Some(field) = self.name.take() else { return };
        if actor(origin) != Actor::Person || field.by_model {
            self.explorer.cancel_edit();
            self.error = Some(PERSON_ONLY.to_owned());
        } else if let Some(work) = self.explorer.finish_edit(field.edit.text()) {
            self.start(work, origin);
        }
    }

    pub(crate) fn cancel_name(&mut self) {
        self.typing = None;
        self.name = None;
        self.explorer.cancel_edit();
    }

    fn ask_to_delete(&mut self, origin: Origin) -> bool {
        let paths = self.explorer.meant(None);
        if paths.is_empty() {
            return false;
        }
        if actor(origin) != Actor::Person {
            self.error = Some(PERSON_ONLY.to_owned());
            return true;
        }
        let text = if self.explorer.is_in_place(&paths[0]) {
            format!("Delete {}?", what(&paths))
        } else {
            format!("Move {} to the Recycle Bin?", what(&paths))
        };
        self.question = Some(Question { text, yes: "Delete", work: Work::Delete { paths } });
        true
    }

    /// Files were dropped on a folder: from this tree, or from another program.
    pub(crate) fn dropped(&mut self, from: Vec<PathBuf>, into: PathBuf, copies: bool, origin: Origin) {
        if copies {
            return self.start(Work::Copy { from, into }, origin);
        }
        let from: Vec<_> = from.into_iter().filter(|path| path.parent() != Some(&into) && !into.starts_with(path)).collect();
        if from.is_empty() {
            return;
        }
        if actor(origin) != Actor::Person {
            self.error = Some(PERSON_ONLY.to_owned());
            return;
        }
        let text = format!("Move {} into “{}”?", what(&from), name_of(&into));
        self.question = Some(Question { text, yes: "Move", work: Work::Move { from, into } });
    }

    pub(crate) fn answer(&mut self, yes: bool, origin: Origin) {
        if yes && actor(origin) != Actor::Person {
            return;
        }
        if let Some(question) = self.question.take().filter(|_| yes) {
            self.start(question.work, origin);
        }
    }

    pub(crate) fn start(&mut self, work: Work, origin: Origin) {
        if actor(origin) != Actor::Person {
            self.error = Some(PERSON_ONLY.to_owned());
            return;
        }
        let open = self.files.files().into_iter().filter_map(|file| Some(OpenFile { path: file.path?, unsaved: file.unsaved }));
        self.error = self.explorer.start(work, open.collect()).err();
    }

    /// Takes the chosen folder, and what came of the work with files.
    pub(crate) fn settle(&mut self, context: &mut PartContext<'_>) {
        match self.choosing.take() {
            Ok(None) => {}
            // Chosen in the dialog of Windows, which only the person opens.
            Ok(Some(folder)) if self.beside => self.error = self.files.add_folder(folder, Actor::Person).err(),
            Ok(Some(folder)) => self.error = self.files.open_folder(folder, Actor::Person).err(),
            Err(error) => self.error = Some(error),
        }
        for done in self.explorer.take_finished() {
            if !done.moved.is_empty() {
                self.files.moved(&done.moved);
            }
            if let Some(path) = done.to_open {
                self.open(path, context);
            }
            if !done.failed.is_empty() {
                self.error = Some(done.failed.join("\n"));
            }
        }
    }

    /// Whether this line can be dragged.
    pub(crate) fn can_drag(&self, kind: Kind) -> bool {
        matches!(kind, Kind::File { .. } | Kind::Folder { .. }) && self.name.is_none() && self.question.is_none()
    }
}

fn name_of(path: &Path) -> String {
    path.file_name().map_or_else(|| path.to_string_lossy(), |name| name.to_string_lossy()).into_owned()
}

fn what(paths: &[PathBuf]) -> String {
    match paths {
        [one] => format!("“{}”", name_of(one)),
        many => format!("these {} files and folders", many.len()),
    }
}

/// Opens the folder in Windows Explorer with the file selected.
#[cfg(windows)]
fn show_in_windows(path: &Path) -> Result<(), String> {
    use std::os::windows::process::CommandExt;

    // Windows Explorer reads its own command line; a path holds no quotation marks.
    let mut selected = std::ffi::OsString::from("/select,\"");
    selected.push(path);
    selected.push("\"");
    let started = std::process::Command::new("explorer.exe").raw_arg(selected).spawn();
    started.map(drop).map_err(|error| format!("Windows Explorer could not be opened: {error}"))
}

#[cfg(not(windows))]
fn show_in_windows(_path: &Path) -> Result<(), String> {
    Err("This works only on Windows.".to_owned())
}
