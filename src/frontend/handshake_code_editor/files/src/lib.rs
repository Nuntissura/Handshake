//! Code files on disk, without a screen toolkit: what is opened as text, what a save may overwrite, what
//! changed outside the app, the safety copies of unsaved code, and new, rename and delete.

mod decision;
mod entries;
mod outside;
mod recovery;
mod replace;
mod text;

pub use decision::Decision;
pub use entries::{copy_as, copy_into, delete_for_good, delete_to_recycle_bin, is_inside, keep_inside, move_into, move_to, new_file, new_folder, recycle, rename, restore};
pub use outside::{look, Conflict, OnDisk, Seen, Stamp, Watch};
pub use recovery::{
    opened_folders, records_to_restore, recovery_dir, remember_folder, short_name, Keeper, Unsaved,
};
pub use replace::atomic_save;
#[cfg(windows)]
pub use replace::{atomic_save_with, FileReplacer};
pub use text::{
    disk_hash, plain, read_text_file, save_as, Baseline, Baselines, DiskText, Hash, CHANGED_ON_DISK,
};
