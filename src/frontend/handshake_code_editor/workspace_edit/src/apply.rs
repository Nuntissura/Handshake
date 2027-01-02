use std::fs;
use std::path::{Path, PathBuf};

use handshake_code_editor_files::{
    atomic_save, delete_to_recycle_bin, disk_hash, is_inside, move_to, new_file, read_text_file, Hash,
};
use handshake_code_editor_helper_process::FolderTrust;

use crate::place::{after, before, same};
use crate::{plan, OpenDocument, Plan, Step};

/// What the editor does after all steps have been done.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Applied {
    /// The new texts of open documents, by the path that they were opened from.
    pub texts: Vec<(PathBuf, String)>,
    steps: Vec<Step>,
}

impl Applied {
    /// Where the file is now that was at `path`, for its tab; nothing when it is in the Recycle Bin.
    pub fn place_of(&self, path: &Path) -> Option<PathBuf> {
        after(&self.steps, path)
    }
}

/// It was not done. The steps before the one that failed were taken back, except these.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub why: String,
    /// What is in the Recycle Bin; a person can bring it back from there.
    pub in_the_bin: Vec<PathBuf>,
    /// What could not be taken back, and why.
    pub left: Vec<String>,
}

impl From<String> for Failure {
    fn from(why: String) -> Self {
        Self { why, in_the_bin: Vec::new(), left: Vec::new() }
    }
}

/// How one thing is taken back.
enum Undo {
    Folder(PathBuf),
    File(PathBuf),
    Move { from: PathBuf, to: PathBuf },
    Text { path: PathBuf, bytes: Vec<u8>, written: Option<Hash> },
    Bin(PathBuf),
}

impl Plan {
    /// Does all steps, or none. `open` holds the documents as they are now.
    pub fn apply(self, trust: &dyn FolderTrust, open: &[OpenDocument<'_>]) -> Result<Applied, Failure> {
        // What the person saw must still be what happens.
        if plan(&self.edit, &self.folder, trust, open)?.steps != self.steps {
            return Err("The files have changed since. Look at the edit again.".to_owned().into());
        }
        let mut texts: Vec<(PathBuf, String)> = Vec::new();
        let mut done = Vec::new();
        for (at, step) in self.steps.iter().enumerate() {
            let outcome = match step {
                Step::Text { path, before: old, after: new, .. } => {
                    let origin = before(&self.steps[..at], path);
                    match origin.filter(|origin| open.iter().any(|document| same(document.path, origin))) {
                        Some(origin) => {
                            texts.retain(|(path, _)| !same(path, &origin));
                            texts.push((origin, new.clone()));
                            Ok(())
                        }
                        None => self.write(path, old, new, &mut done),
                    }
                }
                Step::Create { path } => self.create(path, &mut done),
                Step::Rename { from, to } => self.rename(from, to, &mut done),
                Step::Delete { path, .. } => self.inside(path).and_then(|()| {
                    delete_to_recycle_bin(path)?;
                    done.push(Undo::Bin(path.clone()));
                    Ok(())
                }),
            };
            if let Err(why) = outcome {
                return Err(take_back(&self.folder, why, done));
            }
        }
        Ok(Applied { texts, steps: self.steps })
    }

    fn write(&self, path: &Path, old: &str, new: &str, done: &mut Vec<Undo>) -> Result<(), String> {
        if !is_inside(&self.folder, path) {
            return Err(format!("{} leads out of the folder.", path.display()));
        }
        let file = read_text_file(path)?;
        if file.text != old {
            return Err(format!("{} has changed since.", path.display()));
        }
        let bytes = fs::read(path).map_err(|error| error.to_string())?;
        let mark = &bytes[..bytes.len() - old.len()];
        atomic_save(path, &[mark, new.as_bytes()].concat(), Some(file.form.hash))?;
        done.push(Undo::Text { path: path.to_owned(), bytes, written: disk_hash(path)? });
        Ok(())
    }

    fn create(&self, path: &Path, done: &mut Vec<Undo>) -> Result<(), String> {
        let name = self.folder_for(path, done)?;
        new_file(path.parent().unwrap_or(&self.folder), &name)?;
        done.push(Undo::File(path.to_owned()));
        Ok(())
    }

    fn rename(&self, from: &Path, to: &Path, done: &mut Vec<Undo>) -> Result<(), String> {
        self.folder_for(to, done)?;
        move_to(&self.folder, from, to)?;
        done.push(Undo::Move { from: from.to_owned(), to: to.to_owned() });
        Ok(())
    }

    /// Makes the folders above `path` that are missing. The result is its last name.
    fn folder_for(&self, path: &Path, done: &mut Vec<Undo>) -> Result<String, String> {
        let missing: Vec<_> = path.ancestors().skip(1).take_while(|folder| !folder.exists()).collect();
        for folder in missing.into_iter().rev() {
            self.inside(folder)?;
            fs::create_dir(folder).map_err(|error| format!("Cannot create {}: {error}", folder.display()))?;
            done.push(Undo::Folder(folder.to_owned()));
        }
        self.inside(path)?;
        let name = path.file_name().and_then(|name| name.to_str());
        name.map(str::to_owned).ok_or_else(|| format!("{} has no usable name.", path.display()))
    }

    /// Again just before each step: a link may have come in between.
    fn inside(&self, path: &Path) -> Result<(), String> {
        match path.parent() {
            Some(parent) if is_inside(&self.folder, parent) => Ok(()),
            _ => Err(format!("{} leads out of the folder.", path.display())),
        }
    }
}

fn take_back(folder: &Path, why: String, done: Vec<Undo>) -> Failure {
    let mut failure = Failure::from(why);
    for undo in done.into_iter().rev() {
        let (path, outcome) = match undo {
            Undo::Bin(path) => {
                failure.in_the_bin.insert(0, path);
                continue;
            }
            Undo::Folder(path) => (path.clone(), fs::remove_dir(&path).map_err(|error| error.to_string())),
            Undo::File(path) => (path.clone(), match path.metadata() {
                // Somebody else has written into it meanwhile.
                Ok(data) if data.len() > 0 => Err("it is no longer empty".to_owned()),
                _ => fs::remove_file(&path).map_err(|error| error.to_string()),
            }),
            Undo::Move { from, to } => (to.clone(), move_to(folder, &to, &from)),
            Undo::Text { path, bytes, written } => (path.clone(), atomic_save(&path, &bytes, Some(written))),
        };
        if let Err(why) = outcome {
            failure.left.push(format!("{}: {why}", path.display()));
        }
    }
    failure
}
