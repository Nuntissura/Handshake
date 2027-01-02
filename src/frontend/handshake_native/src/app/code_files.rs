//! What the folder panel does with files on disk; it all is in the files crate.

pub(super) use handshake_code_editor_files::{
    delete_to_recycle_bin, is_inside, keep_inside, new_file, new_folder, rename,
};
