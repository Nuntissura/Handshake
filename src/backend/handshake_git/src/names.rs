//! Checks of paths and names before they reach Git.

use std::path::{Component, Path};

use crate::{Error, ErrorKind};

fn invalid(reason: impl Into<String>) -> Error {
    Error::new(ErrorKind::Invalid, reason)
}

/// A path inside the repository, with `/` between its parts.
pub(crate) fn inside(path: &str) -> Result<String, Error> {
    let mut parts = Vec::new();
    for part in Path::new(path).components() {
        match part {
            Component::Normal(part) => parts.push(part.to_string_lossy()),
            Component::CurDir => {}
            _ => return Err(invalid(format!("{path} is not a path inside the repository."))),
        }
    }
    if parts.is_empty() || path.contains('\0') {
        return Err(invalid("A path is missing."));
    }
    Ok(parts.join("/"))
}

pub(crate) fn all_inside(paths: &[String]) -> Result<Vec<String>, Error> {
    paths.iter().map(|path| inside(path)).collect()
}

/// A name that Git cannot take for an option, a pattern or something relative. Git checks the rest.
pub(crate) fn plain<'a>(what: &str, name: &'a str) -> Result<&'a str, Error> {
    let name = name.trim();
    let odd = name.is_empty()
        || name.starts_with(['-', '+', ':', '^'])
        || name.starts_with("refs/")
        || name == "@"
        || name == "HEAD"
        || name.contains("@{")
        || name.contains("..")
        || name.contains(|letter: char| letter.is_control() || " ~^:?*[\\".contains(letter));
    if odd {
        return Err(invalid(format!("\"{name}\" cannot be the name of a {what}.")));
    }
    Ok(name)
}

/// The id of a commit, in full or its first letters.
pub(crate) fn id(id: &str) -> Result<&str, Error> {
    if (7..=64).contains(&id.len()) && id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Ok(id);
    }
    Err(invalid("This is not the id of a commit."))
}

/// The address of a remote. Sign-in details do not belong in it: Git would write them into a readable file.
pub(crate) fn address(url: &str) -> Result<&str, Error> {
    let url = url.trim();
    if url.is_empty() || url.starts_with('-') || url.contains(char::is_control) {
        return Err(invalid("This is not the address of a repository."));
    }
    // `name::address` starts a helper program of that name.
    let scheme_end = url.find([':', '/']).unwrap_or(url.len());
    if url[scheme_end..].starts_with("::") {
        return Err(invalid("This kind of address is not supported."));
    }
    if let Some((_, rest)) = url.split_once("://") {
        let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
        if host.rsplit_once('@').is_some_and(|(person, _)| person.contains(':')) {
            return Err(invalid("Leave the password out of the address. Git asks for it and keeps it safe."));
        }
    }
    Ok(url)
}
