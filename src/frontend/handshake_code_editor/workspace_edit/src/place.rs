//! Where a file is before and after the steps of a plan.

use std::path::{Path, PathBuf};

use handshake_code_editor_panels_model::normalized_path_key;

use crate::Step;

pub(crate) fn same(one: &Path, other: &Path) -> bool {
    normalized_path_key(one) == normalized_path_key(other)
}

/// The rest of `path` when it is `folder` itself or something in it.
pub(crate) fn within(path: &Path, folder: &Path) -> Option<PathBuf> {
    let (mut path, mut folder) = (path.components(), folder.components());
    loop {
        let rest = path.as_path().to_owned();
        match (folder.next(), path.next()) {
            (None, _) => return Some(rest),
            (Some(one), Some(other)) if same(one.as_ref(), other.as_ref()) => {}
            _ => return None,
        }
    }
}

fn under(folder: &Path, rest: &Path) -> PathBuf {
    if rest.as_os_str().is_empty() { folder.to_owned() } else { folder.join(rest) }
}

/// What is at a path after some steps.
pub(crate) enum Now<'a> {
    /// What was at this path before them.
    Disk(PathBuf),
    Text(&'a str),
    Empty,
    Nothing,
}

pub(crate) fn now<'a>(steps: &'a [Step], path: &Path) -> Now<'a> {
    let mut path = path.to_owned();
    for step in steps.iter().rev() {
        match step {
            Step::Text { path: changed, after, .. } if same(changed, &path) => return Now::Text(after),
            Step::Create { path: new } if same(new, &path) => return Now::Empty,
            Step::Delete { path: gone, .. } if within(&path, gone).is_some() => return Now::Nothing,
            Step::Rename { from, to } => {
                if let Some(rest) = within(&path, to) {
                    path = under(from, &rest);
                } else if within(&path, from).is_some() {
                    return Now::Nothing;
                }
            }
            _ => {}
        }
    }
    Now::Disk(path)
}

/// Where the file at `path` was before the steps; nothing when they created it.
pub(crate) fn before(steps: &[Step], path: &Path) -> Option<PathBuf> {
    let mut path = path.to_owned();
    for step in steps.iter().rev() {
        match step {
            Step::Create { path: new } if same(new, &path) => return None,
            Step::Rename { from, to } => {
                if let Some(rest) = within(&path, to) {
                    path = under(from, &rest);
                }
            }
            _ => {}
        }
    }
    Some(path)
}

/// Where the file that was at `path` is after the steps; nothing when they deleted it.
pub(crate) fn after(steps: &[Step], path: &Path) -> Option<PathBuf> {
    let mut path = path.to_owned();
    for step in steps {
        match step {
            Step::Delete { path: gone, .. } if within(&path, gone).is_some() => return None,
            Step::Rename { from, to } => {
                if let Some(rest) = within(&path, from) {
                    path = under(to, &rest);
                }
            }
            _ => {}
        }
    }
    Some(path)
}
