//! What can be done with the files of the tree. Only the person changes files here.

use std::path::{Path, PathBuf};

use handshake_code_documents::{Actor, FileInfo};
use handshake_code_editor_explorer::{Edit, Kind, OpenFile, Row, Work};
use handshake_shell_part::shortcuts::Command;
use handshake_shell_part::{ClipboardFiles, OpenTarget, PartContext};
use handshake_shell_window::Origin;

use crate::field::Field;
use crate::foot::{Asked, Question};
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
    "explorer_cut",
    "explorer_copy",
    "explorer_paste",
    "explorer_cancel_cut",
    "explorer_rename",
    "explorer_delete",
    "explorer_delete_for_good",
    "explorer_copy_path",
    "explorer_copy_relative_path",
    "explorer_reveal",
    "explorer_terminal",
    "explorer_find_in_folder",
    "explorer_open_to_side",
    "explorer_select_to_compare",
    "explorer_compare_with_selected",
    "explorer_compare_selected",
    "explorer_collapse_all",
    "explorer_refresh",
    "explorer_select_all",
];

/// So many files are named before the question only counts the rest.
const NAMED: usize = 6;
const CLIPBOARD_BUSY: &str = "The clipboard cannot be used now. Another program may be using it.";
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
            "explorer_delete_for_good" => return self.ask_to_delete_for_good(context.origin),
            "explorer_copy_path" | "explorer_copy_relative_path" => {
                let text = self.explorer.paths_as_text(None, command.name == "explorer_copy_relative_path");
                if text.is_empty() {
                    return false;
                }
                if context.copy(&text).is_err() {
                    self.error = Some(CLIPBOARD_BUSY.to_owned());
                }
            }
            "explorer_reveal" => match focus.filter(|path| !self.explorer.is_in_place(path)) {
                Some(path) if actor(context.origin) == Actor::Person => self.error = show_in_windows(&path).err(),
                Some(_) => self.error = Some("Only a person can open another program.".to_owned()),
                None => return false,
            },
            "explorer_cut" | "explorer_copy" => return self.copy_files(command.name == "explorer_cut", context),
            "explorer_paste" => return self.paste_files(context),
            "explorer_cancel_cut" => return self.cancel_cut(context),
            "explorer_terminal" | "explorer_find_in_folder" => match self.explorer.target(None) {
                Some(folder) if !self.explorer.is_in_place(&folder) => context.open(if command.name == "explorer_terminal" {
                    OpenTarget::Terminal { folder }
                } else {
                    OpenTarget::Search { folder }
                }),
                _ => return false,
            },
            "explorer_open_to_side" => return self.open_to_side(context),
            "explorer_select_to_compare" => match self.file_to_compare() {
                Some(file) => self.to_compare = Some(file),
                None => return false,
            },
            "explorer_compare_with_selected" => match (self.to_compare.clone(), self.file_to_compare()) {
                (Some(old), Some(new)) if old != new => context.open(OpenTarget::Compare { old, new }),
                _ => return false,
            },
            "explorer_compare_selected" => match self.pair_to_compare() {
                Some((old, new)) => context.open(OpenTarget::Compare { old, new }),
                None => return false,
            },
            "explorer_collapse_all" => self.explorer.close_all(),
            "explorer_refresh" => self.explorer.refresh(),
            "explorer_select_all" => self.explorer.pick_all(),
            _ => return false,
        }
        true
    }

    /// The chosen files, each in the side next to the text that the person works in. A note has no such side yet.
    fn open_to_side(&mut self, context: &mut PartContext<'_>) -> bool {
        let mut files = self.explorer.meant(None);
        files.retain(|path| !self.explorer.is_in_place(path));
        let rows = self.explorer.rows();
        files.retain(|path| rows.iter().any(|row| matches!(row.kind, Kind::File { .. }) && row.path == *path));
        if files.is_empty() {
            return false;
        }
        for file in &files {
            self.files.open_beside(file);
        }
        context.show("text");
        true
    }

    /// The file that the keys are on. A note is not on the disk, so it is not compared here.
    pub(crate) fn file_to_compare(&mut self) -> Option<PathBuf> {
        let focus = self.explorer.focus().filter(|path| !self.explorer.is_in_place(path))?.to_owned();
        let is_file = |row: &Row| matches!(row.kind, Kind::File { .. }) && row.path == focus;
        self.explorer.rows().iter().any(is_file).then_some(focus)
    }

    pub(crate) fn pair_to_compare(&self) -> Option<(PathBuf, PathBuf)> {
        self.explorer.pair().filter(|(old, new)| !self.explorer.is_in_place(old) && !self.explorer.is_in_place(new))
    }

    fn copy_files(&mut self, cut: bool, context: &mut PartContext<'_>) -> bool {
        if actor(context.origin) != Actor::Person {
            self.error = Some(PERSON_ONLY.to_owned());
            return true;
        }
        if cut && self.explorer.meant(None).iter().any(|path| self.explorer.roots().any(|root| root == path)) {
            self.error = Some("An opened folder stays where it is while it is open here.".to_owned());
            return true;
        }
        let paths = self.explorer.take_for_clipboard(None, cut);
        let Some(first) = paths.first() else { return false };
        let in_place = self.explorer.is_in_place(first);
        let files = ClipboardFiles { paths, cut };
        if in_place {
            self.held = Some(files);
        } else if context.copy_files(&files).is_ok() {
            self.held = None;
        } else {
            self.explorer.cancel_cut();
            self.error = Some(CLIPBOARD_BUSY.to_owned());
        }
        true
    }

    fn paste_files(&mut self, context: &mut PartContext<'_>) -> bool {
        let Some(into) = self.explorer.target(None) else { return false };
        let files = if self.explorer.is_in_place(&into) {
            self.held.clone()
        } else {
            match context.paste_files() {
                Ok(files) => files,
                Err(_) => {
                    self.error = Some(CLIPBOARD_BUSY.to_owned());
                    return true;
                }
            }
        };
        let Some(ClipboardFiles { paths, cut }) = files else {
            self.error = Some("There are no files on the clipboard.".to_owned());
            return true;
        };
        if actor(context.origin) != Actor::Person {
            self.error = Some(PERSON_ONLY.to_owned());
        } else if let Some(work) = self.explorer.paste(paths, cut, None) {
            if cut {
                self.held = None;
            }
            self.start(work, context.origin);
        }
        true
    }

    /// The files stay on the clipboard, but are copied from there.
    fn cancel_cut(&mut self, context: &mut PartContext<'_>) -> bool {
        if !self.explorer.cancel_cut() {
            return false;
        }
        if let Some(held) = &mut self.held {
            held.cut = false;
        } else if let Ok(Some(files)) = context.paste_files() {
            if files.cut && context.copy_files(&ClipboardFiles { cut: false, ..files }).is_err() {
                self.error = Some(CLIPBOARD_BUSY.to_owned());
            }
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
        self.question = Some(Question { text, yes: "Delete", asked: Asked::Work(Work::Delete { paths }) });
        true
    }

    /// Names what goes. Notes are not on the disk, so this is not for them.
    fn ask_to_delete_for_good(&mut self, origin: Origin) -> bool {
        let paths = self.explorer.meant(None);
        if paths.is_empty() || paths.iter().any(|path| self.explorer.is_in_place(path)) {
            return false;
        }
        if actor(origin) != Actor::Person {
            self.error = Some(PERSON_ONLY.to_owned());
            return true;
        }
        if let Some(root) = paths.iter().find(|path| self.explorer.roots().any(|root| root == path.as_path())) {
            self.error = Some(format!("“{}” is an opened folder, so it is not deleted here.", name_of(root)));
            return true;
        }
        let named = |path: &PathBuf| {
            if path.symlink_metadata().is_ok_and(|entry| entry.is_dir()) {
                format!("the folder “{}” with everything in it", name_of(path))
            } else {
                format!("“{}”", name_of(path))
            }
        };
        let mut names: Vec<_> = paths.iter().take(NAMED).map(named).collect();
        if paths.len() > NAMED {
            names.push(format!("{} more", paths.len() - NAMED));
        }
        let last = names.pop().unwrap_or_default();
        let names = if names.is_empty() { last } else { format!("{} and {last}", names.join(", ")) };
        let text = format!("Delete {names} permanently? It does not go to the Recycle Bin, and this cannot be undone.");
        self.question = Some(Question { text, yes: "Delete", asked: Asked::DeleteForGood(paths) });
        true
    }

    /// Files were dropped on a folder: from this tree, or from another program.
    pub(crate) fn dropped(&mut self, from: Vec<PathBuf>, into: PathBuf, copies: bool, origin: Origin) {
        if copies {
            return self.start(Work::Copy { from, into }, origin);
        }
        let from: Vec<_> = from.into_iter().filter(|path| path.parent() != Some(&into) && self.explorer.may_move(path, &into)).collect();
        if !from.is_empty() {
            self.start(Work::Move { from, into }, origin);
        }
    }

    pub(crate) fn answer(&mut self, yes: bool, origin: Origin) {
        if yes && actor(origin) != Actor::Person {
            return;
        }
        if let Some(question) = self.question.take().filter(|_| yes) {
            match question.asked {
                Asked::Work(work) => self.start(work, origin),
                Asked::DeleteForGood(paths) => self.error = self.explorer.delete_for_good(paths, self.open_files()).err(),
            }
        }
    }

    pub(crate) fn start(&mut self, work: Work, origin: Origin) {
        if actor(origin) != Actor::Person {
            self.error = Some(PERSON_ONLY.to_owned());
            return;
        }
        self.error = self.explorer.start(work, self.open_files()).err();
    }

    fn open_files(&self) -> Vec<OpenFile> {
        let open = |file: FileInfo| Some(OpenFile { path: file.path?, unsaved: file.unsaved });
        self.files.files().into_iter().filter_map(open).collect()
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
