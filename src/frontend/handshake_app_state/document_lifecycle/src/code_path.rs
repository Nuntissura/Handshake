//! Which file a code document or a link to code means. A relative path never counts from the folder of the process.

use std::collections::HashSet;
use std::fmt::Display;
use std::path::{Path, PathBuf};

fn percent_decoded(raw: &str) -> Result<String, String> {
    fn hex(value: u8) -> Option<u8> {
        match value {
            b'0'..=b'9' => Some(value - b'0'),
            b'a'..=b'f' => Some(value - b'a' + 10),
            b'A'..=b'F' => Some(value - b'A' + 10),
            _ => None,
        }
    }

    let bytes = raw.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let (Some(high), Some(low)) = (
                bytes.get(index + 1).copied().and_then(hex),
                bytes.get(index + 2).copied().and_then(hex),
            ) else {
                return Err(format!(
                    "invalid percent escape in navigation target '{raw}'"
                ));
            };
            decoded.push((high << 4) | low);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).map_err(|_| {
        format!("navigation target is not valid UTF-8 after percent decoding: '{raw}'")
    })
}

fn normalized(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut normalized = PathBuf::new();
    let mut anchored = false;
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            Component::RootDir => {
                normalized.push(component.as_os_str());
                anchored = true;
            }
            Component::CurDir => {}
            Component::ParentDir => match normalized.components().next_back() {
                Some(Component::Normal(_)) => {
                    normalized.pop();
                }
                Some(Component::ParentDir) | None if !anchored => normalized.push(".."),
                _ => {}
            },
            Component::Normal(segment) => normalized.push(segment),
        }
    }
    normalized
}

pub fn canonical(path: &Path) -> PathBuf {
    path.canonicalize()
        .unwrap_or_else(|_| normalized(path))
}

pub fn navigation_target(
    raw: &Path,
    source_file: &str,
    workspace_root: &Result<String, impl Display>,
) -> Result<PathBuf, String> {
    let raw = raw.to_string_lossy();
    let is_file_uri = raw
        .get(..7)
        .map(|prefix| prefix.eq_ignore_ascii_case("file://"))
        .unwrap_or(false);
    let candidate = if is_file_uri {
        let uri = url::Url::parse(&raw)
            .map_err(|error| format!("invalid file URI '{raw}': {error}"))?;
        if uri.scheme() != "file" {
            return Err(format!("navigation URI is not a file URI: '{raw}'"));
        }
        match uri.to_file_path() {
            Ok(path) => path,
            Err(_)
                if uri
                    .host_str()
                    .is_none_or(|host| host.eq_ignore_ascii_case("localhost")) =>
            {
                // Language servers can emit a platform-neutral `file:///sibling.rs`. On Windows that
                // URI has no drive and cannot become an absolute native path; retain its decoded relative
                // identity so the source-document directory below can anchor it deterministically.
                PathBuf::from(percent_decoded(
                    uri.path().trim_start_matches('/'),
                )?)
            }
            Err(_) => {
                return Err(format!(
                    "remote/UNC file URI cannot be represented on this host: '{raw}'"
                ));
            }
        }
    } else {
        PathBuf::from(percent_decoded(&raw)?)
    };

    if candidate.is_absolute() {
        return Ok(canonical(&candidate));
    }
    // Every relative target is relative to the source document, including explicit `./` and `../`
    // forms. Language servers define these paths in document/workspace context; resolving either form
    // against process CWD can silently open an unrelated shadow file when the app starts elsewhere.
    // Without a source document, the only anchor is the chosen workspace root (MT-125); an unbound or
    // stale root is a typed failure, never a process-CWD fallback.
    let source = Path::new(source_file);
    if !source_file.trim().is_empty() {
        if let Some(parent) = source.parent() {
            return Ok(normalized(&parent.join(candidate)));
        }
    }
    let workspace = workspace_root.as_ref().map_err(|error| {
        format!(
            "relative navigation target has no source document or chosen workspace root: {error}"
        )
    })?;
    Ok(canonical(
        &Path::new(workspace).join(candidate),
    ))
}

/// Resolve a persisted code-ref path to a real readable file. Unlike generic LSP navigation, a
/// code-ref may carry a repository-relative path while the mounted source panel contains an unrelated
/// file. Search source ancestors (the repository-root direction), then the chosen workspace root
/// (MT-125: never process CWD), and reject an unbacked path rather than jumping inside the wrong
/// buffer. An unbound/stale workspace root surfaces its typed failure when nothing else matches.
pub fn reference_target(
    raw: &Path,
    source_file: &str,
    workspace_root: &Result<String, impl Display>,
) -> Result<PathBuf, String> {
    let decoded = raw.to_string_lossy();
    let explicit = raw.is_absolute()
        || decoded
            .get(..7)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("file://"));
    if explicit {
        let path = navigation_target(raw, source_file, workspace_root)?;
        return path
            .is_file()
            .then(|| canonical(&path))
            .ok_or_else(|| {
                format!(
                    "code-ref target is not a readable file: '{}'",
                    path.display()
                )
            });
    }

    let relative = PathBuf::from(percent_decoded(&decoded)?);
    let source = Path::new(source_file);
    let mut matches = Vec::new();
    let mut seen = HashSet::new();
    if source.is_file() {
        if let Some(parent) = source.parent() {
            for ancestor in parent.ancestors() {
                let candidate = ancestor.join(&relative);
                if candidate.is_file() {
                    let candidate = canonical(&candidate);
                    if seen.insert(key(&candidate)) {
                        matches.push(candidate);
                    }
                }
            }
        }
    }
    if let Ok(workspace) = workspace_root {
        let candidate = Path::new(workspace).join(&relative);
        if candidate.is_file() {
            let candidate = canonical(&candidate);
            if seen.insert(key(&candidate)) {
                matches.push(candidate);
            }
        }
    }
    match matches.as_slice() {
        [path] => Ok(path.clone()),
        [] => Err(match workspace_root {
            Ok(workspace) => format!(
                "code-ref target '{}' is not backed by a readable file from source '{}' or workspace root '{}'",
                raw.display(),
                source_file,
                workspace
            ),
            Err(error) => format!(
                "code-ref target '{}' is not backed by a readable file from source '{}' and no chosen workspace root is usable: {error}",
                raw.display(),
                source_file
            ),
        }),
        _ => Err(format!(
            "code-ref target '{}' is ambiguous across readable runtime roots: {}",
            raw.display(),
            matches
                .iter()
                .map(|path| path.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

pub fn key(path: &Path) -> String {
    let path = canonical(path)
        .to_string_lossy()
        .replace('\\', "/");
    #[cfg(windows)]
    {
        path.to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        path
    }
}

pub fn label(path: &Path) -> String {
    path.file_name()
        .and_then(|value| value.to_str())
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| path.to_string_lossy().to_string())
}

/// Collision-free, disk-agnostic identity for one exact code block inside one rich document. Both
/// the UTF-8 document id and every model-path index are encoded, so two notes or two blocks in the
/// same note cannot share a native code panel.
pub fn note_block_key(document_id: &str, block_path: &[usize]) -> String {
    use std::fmt::Write as _;
    let mut encoded_document = String::with_capacity(document_id.len() * 2);
    for byte in document_id.as_bytes() {
        let _ = write!(encoded_document, "{byte:02x}");
    }
    let encoded_path = block_path
        .iter()
        .map(usize::to_string)
        .collect::<Vec<_>>()
        .join(".");
    format!("rich-code-block:{encoded_document}:{encoded_path}")
}
