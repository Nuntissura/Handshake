//! The file by which the started backend knows this window: it signs in people only for the program that the file names.

use std::io;
use std::path::{Path, PathBuf};

use mcp_wire::binding::{process_birth_identity, write_binding_at, McpBinding};

/// A folder of its own, readable for this Windows user only.
const FOLDER: &str = "window-channel";

/// Each window has its own file, so that a second one does not take the first one's sessions.
pub(crate) fn write(data: &Path, token: &str) -> io::Result<PathBuf> {
    let folder = data.join(FOLDER);
    remove_ended(&folder);
    let path = folder.join(format!("{}.json", std::process::id()));
    // No address: this window takes no requests of other programs.
    let binding = McpBinding::for_current_process(String::new(), None, token.to_owned());
    binding.and_then(|binding| write_binding_at(&path, &binding)).map_err(io::Error::other)?;
    Ok(path)
}

/// The files of windows that have ended.
fn remove_ended(folder: &Path) {
    let Ok(files) = std::fs::read_dir(folder) else { return };
    for path in files.flatten().map(|file| file.path()).filter(|path| path.extension().is_some_and(|end| end == "json")) {
        let binding = std::fs::read(&path).ok().and_then(|text| serde_json::from_slice::<McpBinding>(&text).ok());
        let lives = binding.is_some_and(|known| process_birth_identity(known.pid).ok() == Some(known.process_birth));
        if !lives {
            let _ = std::fs::remove_file(path);
        }
    }
}
