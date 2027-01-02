//! Taking back what was made, moved, renamed or deleted. Like every [`Work`](crate::Work), it replaces nothing.

use std::path::{Path, PathBuf};

use handshake_code_editor_files::{move_into, recycle, rename, restore};

use crate::work::{name_of, Around, Done, OpenFile};

/// One step back. A [`Done`] has them in the order in which the work was done.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Back {
    /// It went from `to` to `from`.
    Move { from: PathBuf, to: PathBuf },
    /// It was made, and goes to the Recycle Bin with what was written in it since.
    Remove { path: PathBuf },
    /// It was deleted. Without a place, Windows did not tell where it is in the Recycle Bin.
    Restore { in_the_bin: Option<PathBuf>, path: PathBuf },
    /// A [`Place`](crate::Place) takes back the whole work with [`take_back`](crate::Place::take_back). `root` is its root.
    InPlace { root: PathBuf, action: String },
}

impl Back {
    /// Where it stands after the step.
    pub(crate) fn path(&self) -> &Path {
        match self {
            Self::Move { to: path, .. } | Self::Remove { path } | Self::Restore { path, .. } | Self::InPlace { root: path, .. } => path,
        }
    }

    /// Whether another try can go better: what the step needs is still there.
    fn can_wait(&self) -> bool {
        let needed = match self {
            Self::Move { from, .. } => Some(from),
            Self::Remove { path } => Some(path),
            Self::Restore { in_the_bin, .. } => in_the_bin.as_ref(),
            Self::InPlace { .. } => None,
        };
        needed.is_some_and(|path| path.symlink_metadata().is_ok())
    }

    fn take(&self, around: &Around<'_>, done: &mut Done) -> Result<(), String> {
        match self {
            Self::Move { from, to } => {
                let dir = to.parent().ok_or("This cannot be moved back.")?;
                around.allow_leaving(from)?;
                around.allow_dir(Some(dir))?;
                let now = match to.file_name().and_then(|name| name.to_str()) {
                    Some(name) if from.parent() == Some(dir) => rename(from, name)?,
                    _ => move_into(from, dir)?,
                };
                done.moved.push((from.clone(), Some(now)));
            }
            Self::Remove { path } => {
                around.allow_leaving(path)?;
                recycle(path)?;
                done.moved.push((path.clone(), None));
            }
            Self::Restore { in_the_bin: Some(in_the_bin), path } => {
                around.allow_dir(path.parent())?;
                restore(in_the_bin, path)?;
                done.made.push(path.clone());
            }
            Self::Restore { in_the_bin: None, path } => {
                return Err(format!("Windows did not tell where {} is in the Recycle Bin. Put it back from there.", name_of(path)));
            }
            Self::InPlace { .. } => return Err("This is not on the disk.".to_owned()),
        }
        Ok(())
    }
}

/// The last step first. What did not go and still can is in the answer again.
pub(crate) fn run(steps: Vec<Back>, open: &[OpenFile], roots: &[PathBuf]) -> Done {
    let around = Around { roots, open };
    let mut done = Done::default();
    for step in steps.into_iter().rev() {
        if let Err(why) = step.take(&around, &mut done) {
            done.failed.push(why);
            if step.can_wait() {
                done.undo.insert(0, step);
            }
        }
    }
    done
}
