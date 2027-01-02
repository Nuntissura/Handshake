//! The snippets of an opened folder, where VS Code keeps them: `.vscode/*.code-snippets`.

use std::path::Path;

use handshake_code_editor_snippets::Library;

/// Adds them to `library`. Gives a sentence for each file that cannot be used. Reads the disk, so call it on a thread
/// that may wait.
pub fn folder_snippets(folder: &Path, library: &mut Library) -> Vec<String> {
    let Ok(files) = std::fs::read_dir(folder.join(".vscode")) else { return Vec::new() };
    let mut wrong = Vec::new();
    for path in files.flatten().map(|file| file.path()) {
        if path.extension().is_none_or(|ending| !ending.eq_ignore_ascii_case("code-snippets")) {
            continue;
        }
        let name = path.to_string_lossy();
        let read = std::fs::read_to_string(&path).map_err(|error| error.to_string());
        if let Err(error) = read.and_then(|text| library.set(&name, &text, None)) {
            wrong.push(format!("{name}: {error}"));
        }
    }
    wrong
}
