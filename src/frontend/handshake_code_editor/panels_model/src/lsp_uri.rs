fn decode_percent_encoded_path(path: &str) -> Option<std::path::PathBuf> {
    let bytes = path.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let high = *bytes.get(index + 1)?;
            let low = *bytes.get(index + 2)?;
            let hex = |byte: u8| match byte {
                b'0'..=b'9' => Some(byte - b'0'),
                b'a'..=b'f' => Some(byte - b'a' + 10),
                b'A'..=b'F' => Some(byte - b'A' + 10),
                _ => None,
            };
            decoded.push((hex(high)? << 4) | hex(low)?);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    let decoded = String::from_utf8(decoded).ok()?;
    Some(std::path::PathBuf::from(
        decoded.replace('/', std::path::MAIN_SEPARATOR_STR),
    ))
}

/// The file that a language server names.
pub fn path_from_lsp_uri(uri: &lsp_types::Url) -> Option<std::path::PathBuf> {
    uri.to_file_path().ok().or_else(|| {
        // A platform-neutral server may emit `file:///sibling.rs`. Windows cannot convert that URI to
        // an absolute path because it has no drive letter. Preserve the decoded relative path; the
        // navigation application step anchors it against the current document directory.
        (uri.scheme() == "file")
            .then(|| uri.path().trim_start_matches('/'))
            .filter(|path| !path.is_empty())
            .and_then(decode_percent_encoded_path)
    })
}

/// One spelling for all spellings of a path.
pub fn normalized_path_key(path: &std::path::Path) -> String {
    let mut key = path.to_string_lossy().replace('\\', "/");
    while key.contains("//") {
        key = key.replace("//", "/");
    }
    #[cfg(windows)]
    {
        key.make_ascii_lowercase();
    }
    key
}

/// Whether two spellings name one document.
pub fn same_lsp_document_uri(expected: &str, actual: &str) -> bool {
    if expected == actual {
        return true;
    }
    let Some(expected) = lsp_types::Url::parse(expected).ok() else {
        return false;
    };
    let Some(actual) = lsp_types::Url::parse(actual).ok() else {
        return false;
    };
    match (path_from_lsp_uri(&expected), path_from_lsp_uri(&actual)) {
        (Some(expected), Some(actual)) => {
            normalized_path_key(&expected) == normalized_path_key(&actual)
        }
        _ => expected == actual,
    }
}
