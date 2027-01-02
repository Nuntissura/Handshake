use std::io;
use std::path::Path;
use std::process::Command;

use crate::{Places, Profile};

/// Opens a terminal of Windows itself at a folder, outside Handshake. Its window comes to the front, so this is only for
/// when a person asks for it. It runs with the person's own rights and Handshake records nothing of it.
pub fn open_outside(profile: &Profile, folder: &Path, places: &Places) -> io::Result<()> {
    if !folder.is_dir() {
        return Err(io::Error::new(io::ErrorKind::NotFound, "the folder does not exist"));
    }
    profile.may_start(places).map_err(|why| io::Error::new(io::ErrorKind::PermissionDenied, why))?;
    let mut command = Command::new(&profile.program);
    command.args(&profile.args).envs(profile.environment(places, profile.env.clone())).current_dir(folder);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NEW_CONSOLE: u32 = 0x10;
        command.creation_flags(CREATE_NEW_CONSOLE);
    }
    command.spawn().map(drop)
}
