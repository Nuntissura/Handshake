use std::path::{Path, PathBuf};

use crate::Shell;

/// A file name as one argument for this shell, such as for a file dropped on the terminal. `None` for a name that the
/// shell has no safe way to write.
pub fn quote_path(shell: Shell, path: &Path) -> Option<String> {
    let name = path.to_str()?;
    if name.chars().any(char::is_control) {
        return None;
    }
    let plain = name.chars().all(|ch| ch.is_alphanumeric() || "_-.:/\\".contains(ch));
    Some(match shell {
        Shell::Bash | Shell::Wsl => {
            let name = unix_name(shell, name);
            let plain = name.chars().all(|ch| ch.is_alphanumeric() || "_-.:/".contains(ch));
            if plain {
                name
            } else {
                format!("'{}'", name.replace('\'', r"'\''"))
            }
        }
        Shell::PowerShell if plain => name.to_owned(),
        // PowerShell takes the typographic quotes for quotes too.
        Shell::PowerShell => {
            let doubled = name.chars().flat_map(|ch| std::iter::repeat_n(ch, if "'‘’‚‛".contains(ch) { 2 } else { 1 }));
            format!("'{}'", doubled.collect::<String>())
        }
        // cmd fills in %NAME% also between quotes.
        Shell::Cmd if name.contains(['%', '"']) => return None,
        Shell::Cmd | Shell::Other if plain => name.to_owned(),
        Shell::Cmd | Shell::Other if name.contains('"') => return None,
        Shell::Cmd | Shell::Other => format!("\"{name}\""),
    })
}

/// `C:\folder` as Git Bash and WSL name it.
fn unix_name(shell: Shell, name: &str) -> String {
    let drive = name.as_bytes().first().filter(|letter| letter.is_ascii_alphabetic());
    match (drive, name.get(1..3)) {
        (Some(letter), Some(":\\" | ":/")) => {
            let mount = if shell == Shell::Wsl { "/mnt" } else { "" };
            format!("{mount}/{}/{}", letter.to_ascii_lowercase() as char, name[3..].replace('\\', "/"))
        }
        _ if cfg!(windows) => name.replace('\\', "/"),
        _ => name.to_owned(),
    }
}

/// The folder a shell reports, as this computer names it. `None` for one inside a Linux distribution.
pub fn folder_on_this_computer(shell: Shell, folder: &str) -> Option<PathBuf> {
    if !cfg!(windows) || !matches!(shell, Shell::Bash | Shell::Wsl) {
        return Some(PathBuf::from(folder));
    }
    let inside = if shell == Shell::Wsl { folder.strip_prefix("/mnt/")? } else { folder.strip_prefix('/')? };
    let (drive, rest) = inside.split_once('/').unwrap_or((inside, ""));
    (drive.len() == 1 && drive.as_bytes()[0].is_ascii_alphabetic())
        .then(|| PathBuf::from(format!("{}:\\{}", drive.to_ascii_uppercase(), rest.replace('/', "\\"))))
}

/// The line that runs a file, such as the active one of the code editor.
pub fn run_file(shell: Shell, path: &Path) -> Option<String> {
    let name = quote_path(shell, path)?;
    Some(if shell == Shell::PowerShell && name.starts_with('\'') { format!("& {name}") } else { name })
}

/// The line that goes to a folder.
pub fn change_folder(shell: Shell, folder: &Path) -> Option<String> {
    let name = quote_path(shell, folder)?;
    Some(if shell == Shell::Cmd { format!("cd /d {name}") } else { format!("cd {name}") })
}
