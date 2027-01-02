//! What can be done with the files of the tree. Only the person changes files here.

use std::path::{Path, PathBuf};

use handshake_code_documents::{Actor, FileInfo};
use handshake_code_editor_explorer::{Edit, Kind, OpenFile, Row, Work};
use handshake_shell_part::shortcuts::Command;
use handshake_shell_part::{ClipboardFiles, OpenTarget, PartContext};
use handshake_shell_window::Origin;

use crate::field::Field;
use crate::foot::{AfterYes, Question};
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
    "explorer_show_uses",
    "explorer_compare_with_selected",
    "explorer_compare_selected",
    "explorer_collapse_all",
    "explorer_refresh",
    "explorer_select_all",
    "undo",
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
            "explorer_delete" => return self.delete(context.origin),
            "undo" => return self.undo(context.origin),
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
            "explorer_reveal" => match focus.and_then(|path| self.explorer.disk_path(&path)) {
                Some(path) if actor(context.origin) == Actor::Person => self.error = handshake_file_dialog::reveal(&path).err(),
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
            "explorer_show_uses" => match focus.and_then(|path| self.explorer.uses(&path)) {
                Some((kind, id)) => context.open(OpenTarget::Record { kind, id }),
                None => return false,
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
        if let Err(why) = self.explorer.edit(edit) {
            self.error = Some(why);
            return true;
        }
        self.proposed = self.explorer.proposed().unwrap_or_default().to_owned();
        self.name = Field::new("explorer.name", label, "", &self.proposed);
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
        if let Err(why) = self.explorer.edit(Edit::Rename { path }) {
            self.error = Some(why);
            return;
        }
        self.name = Field::new("explorer.name", "New name", "", &name);
        self.type_name(context);
    }

    fn type_name(&mut self, context: &mut PartContext<'_>) {
        if let Some(field) = &mut self.name {
            field.select_start(self.explorer.stem(field.edit.text()));
        }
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
            return;
        }
        match self.explorer.finish_edit(field.edit.text()) {
            Ok(Some(work)) => self.start(work, origin),
            Ok(None) => {}
            Err(why) => self.error = Some(why),
        }
    }

    /// The tree was read again while a name is typed: the entry can be gone, and a proposed name that nobody changed can
    /// be taken by now.
    pub(crate) fn follow_name(&mut self) {
        let Some(field) = &mut self.name else { return };
        if self.explorer.editing().is_none() {
            let why = self.explorer.edit_error().map(str::to_owned);
            self.cancel_name();
            self.error = why;
            return;
        }
        let Some(proposed) = self.explorer.proposed().filter(|name| *name != self.proposed) else { return };
        if field.edit.text() == self.proposed && !field.edit.composing() {
            let _ = field.edit.set_text(proposed);
            field.select_start(self.explorer.stem(proposed));
        }
        self.proposed = proposed.to_owned();
    }

    pub(crate) fn cancel_name(&mut self) {
        self.typing = None;
        self.name = None;
        self.explorer.cancel_edit();
    }

    /// Without a question, because [`undo`](Self::undo) brings it back.
    fn delete(&mut self, origin: Origin) -> bool {
        let paths = self.explorer.meant(None);
        if paths.is_empty() {
            return false;
        }
        self.start(Work::Delete { paths }, origin);
        true
    }

    /// Only while the tree has the keyboard. Then no other part may take a change of its text back instead.
    fn undo(&mut self, origin: Origin) -> bool {
        if !self.focused || self.typing.is_some() {
            return false;
        }
        self.error = match actor(origin) {
            Actor::Person => self.explorer.undo(self.open_files()).err(),
            _ => Some(PERSON_ONLY.to_owned()),
        };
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
        self.question = Some(Question { text, yes: "Delete", after: AfterYes::DeleteForGood(paths) });
        true
    }

    /// Files were dropped on a folder: from this tree, or from another program.
    pub(crate) fn dropped(&mut self, from: Vec<PathBuf>, into: PathBuf, copies: bool, origin: Origin) {
        if copies || from.iter().any(|path| self.explorer.crosses(path, &into)) {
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
            self.error = match question.after {
                AfterYes::DeleteForGood(paths) => self.explorer.delete_for_good(paths, self.open_files()),
                AfterYes::Start(work) => self.explorer.start_sure(work),
            }
            .err();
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
            if let Some((text, work)) = done.ask {
                let yes = if matches!(work, Work::Delete { .. }) { "Delete" } else { "Go on" };
                self.question = Some(Question { text, yes, after: AfterYes::Start(work) });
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
        self.explorer.choices().drags && matches!(kind, Kind::File { .. } | Kind::Folder { .. }) && self.name.is_none() && self.question.is_none()
    }
}

fn name_of(path: &Path) -> String {
    path.file_name().map_or_else(|| path.to_string_lossy(), |name| name.to_string_lossy()).into_owned()
}
