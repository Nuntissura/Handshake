//! What a program finds in its environment when the backend starts it.
//!
//! Never the environment of the backend itself: its settings and credentials are in there. Everything starts from what
//! Windows gives to any program of this person, so a variable that only the backend has cannot get through, whatever
//! its name is.

use std::{ffi::OsStr, io, process::Command};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reader {
    /// A program of the person. Gets what the person set for their own programs too.
    Person,
    /// A program of a model, or one that the backend needs for itself. Gets what Windows sets and the folders of installed tools. What else a person set for themselves may be a
    /// credential, and is not for a model.
    Model,
}

/// How the names begin that the backend reads its own settings from. They are its own also when the person stored them
/// with their account.
const OF_THE_BACKEND: [&str; 4] = ["HANDSHAKE_", "HSK_", "HS_", "OPENAI_COMPAT_"];

/// A command for `program` that starts with this environment and nothing else. Variables that the caller adds come on top.
///
/// `also` names variables of the backend itself that this program really needs; a name that ends with `*` stands for all
/// that begin like it. The caller says beside them why.
pub fn command(program: impl AsRef<OsStr>, reader: Reader, also: &[&str]) -> io::Result<Command> {
    let mut command = Command::new(program);
    command.env_clear().envs(environment(reader)?);
    if !also.is_empty() {
        let wanted = |name: &str| {
            also.iter().any(|also| match also.strip_suffix('*') {
                Some(start) => name.get(..start.len()).is_some_and(|begin| begin.eq_ignore_ascii_case(start)),
                None => name.eq_ignore_ascii_case(also),
            })
        };
        command.envs(std::env::vars_os().filter(|(name, _)| name.to_str().is_some_and(wanted)));
    }
    Ok(command)
}

/// The variables themselves, for a program that is not started with a `Command`.
pub fn environment(reader: Reader) -> io::Result<Vec<(String, String)>> {
    let mut variables = system::of_this_person()?;
    // Names the variable that holds the key for the model provider of the backend.
    let key = std::env::var("OPENAI_COMPAT_API_KEY_ENV").unwrap_or_default();
    variables.retain(|(name, value)| {
        let upper = name.to_ascii_uppercase();
        !OF_THE_BACKEND.iter().any(|start| upper.starts_with(start))
            && !name.eq_ignore_ascii_case(key.trim())
            && (reader == Reader::Person || system::is_for_models(&upper, value))
    });
    Ok(variables)
}

#[cfg(windows)]
mod system {
    use std::io;
    use std::path::{Component, Path, Prefix};

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::Security::{TOKEN_DUPLICATE, TOKEN_QUERY};
    use windows_sys::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    /// Those of the variables of Windows that do not name a folder.
    const OF_WINDOWS: [&str; 17] = [
        "COMPUTERNAME", "HOMEDRIVE", "HOMEPATH", "LOGONSERVER", "NUMBER_OF_PROCESSORS", "OS", "PATH", "PATHEXT",
        "PROCESSOR_ARCHITECTURE", "PROCESSOR_IDENTIFIER", "PROCESSOR_LEVEL", "PROCESSOR_REVISION", "SESSIONNAME",
        "SYSTEMDRIVE", "USERDOMAIN", "USERDOMAIN_ROAMINGPROFILE", "USERNAME",
    ];

    /// The variables of the computer and of the account of this person, as Windows gives them to a new program.
    pub fn of_this_person() -> io::Result<Vec<(String, String)>> {
        let mut text = Vec::new();
        // SAFETY: the token and the block are owned here and released once. The block is a list of texts that each end
        // with a zero, and an empty text ends the list.
        unsafe {
            let mut token: HANDLE = std::ptr::null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY | TOKEN_DUPLICATE, &mut token) == 0 {
                return Err(io::Error::last_os_error());
            }
            let mut block = std::ptr::null_mut();
            let made = CreateEnvironmentBlock(&mut block, token, 0);
            let error = io::Error::last_os_error();
            CloseHandle(token);
            if made == 0 {
                return Err(error);
            }
            let mut at = block.cast::<u16>().cast_const();
            while *at != 0 {
                let length = (0..).take_while(|&place| *at.add(place) != 0).count();
                text.push(String::from_utf16(std::slice::from_raw_parts(at, length)));
                at = at.add(length + 1);
            }
            DestroyEnvironmentBlock(block);
        }
        // A text that is not valid cannot be handed on as it is. Names that begin with `=` are notes of cmd.
        let split = |text: String| text.split_once('=').map(|(name, value)| (name.to_owned(), value.to_owned()));
        Ok(text.into_iter().flatten().filter_map(split).filter(|(name, _)| !name.is_empty()).collect())
    }

    /// `name` in capitals.
    pub fn is_for_models(name: &str, value: &str) -> bool {
        OF_WINDOWS.contains(&name) || names_places(value)
    }

    /// Whether the value is nothing but full names of files or folders on a drive, like `JAVA_HOME`.
    fn names_places(value: &str) -> bool {
        let on_a_drive = |part: &str| {
            let mut start = Path::new(part).components();
            matches!(start.next(), Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::Disk(_)))
                && start.next() == Some(Component::RootDir)
        };
        let mut parts = value.split(';').filter(|part| !part.is_empty()).peekable();
        parts.peek().is_some() && parts.all(on_a_drive)
    }
}

/// Other systems do not keep the variables of an account apart from those of a process, so the names decide.
#[cfg(not(windows))]
mod system {
    use std::io;

    const KNOWN: [&str; 14] = [
        "HOME", "USER", "LOGNAME", "SHELL", "PATH", "LANG", "LANGUAGE", "TZ", "TMPDIR", "TERM", "COLORTERM", "DISPLAY",
        "WAYLAND_DISPLAY", "XAUTHORITY",
    ];

    pub fn of_this_person() -> io::Result<Vec<(String, String)>> {
        let text = std::env::vars_os().filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)));
        let known = |name: &str| KNOWN.contains(&name) || name.starts_with("LC_") || name.starts_with("XDG_");
        Ok(text.filter(|(name, _)| known(name)).collect())
    }

    pub fn is_for_models(_name: &str, _value: &str) -> bool {
        true
    }
}
