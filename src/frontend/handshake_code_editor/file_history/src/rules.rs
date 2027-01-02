//! What is kept, and for how long.

use handshake_code_editor_file_patterns::Patterns;

/// Files that hold passwords or keys by their name. They are never kept.
pub const ALWAYS_LEFT_OUT: &[&str] = &[
    "**/.env", "**/.env.*", "**/*.env", "**/.envrc", "**/*.pem", "**/*.key", "**/*.p12", "**/*.pfx", "**/*.jks",
    "**/*.keystore", "**/*.kdbx", "**/*.ppk", "**/id_rsa*", "**/id_dsa*", "**/id_ecdsa*", "**/id_ed25519*", "**/.ssh",
    "**/.gnupg", "**/.aws", "**/.npmrc", "**/.pypirc", "**/.netrc", "**/_netrc", "**/.git-credentials", "**/.pgpass",
    "**/.htpasswd", "**/.git", "**/credentials", "**/credentials.*", "**/secrets", "**/secrets.*", "**/*.tfstate",
    "**/*.tfvars",
];

/// How much is kept. The person sets these. The newest version of a file stays, whatever they say.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Versions of one file.
    pub per_file: usize,
    /// Older versions go. `None`: age does not count.
    pub days: Option<u32>,
    /// A larger file is not kept.
    pub file_bytes: u64,
    /// All versions together, as the store packs them. The oldest go first.
    pub all_bytes: u64,
    /// Saves this soon after each other become one version.
    pub together_seconds: u32,
}

impl Default for Limits {
    fn default() -> Self {
        const MB: u64 = 1024 * 1024;
        Self { per_file: 50, days: Some(90), file_bytes: 5 * MB, all_bytes: 1024 * MB, together_seconds: 10 }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Rules {
    pub limits: Limits,
    left_out: Patterns,
    secret: Patterns,
}

impl Rules {
    /// `left_out` are the patterns that the person typed, with commas between them.
    pub fn new(limits: Limits, left_out: &str) -> Result<Self, String> {
        Ok(Self { limits, left_out: Patterns::typed(left_out)?, secret: Patterns::whole(ALWAYS_LEFT_OUT)? })
    }

    /// Why a file with this name is not kept.
    pub(crate) fn not_by_name(&self, name: &str) -> Option<&'static str> {
        if self.secret.matches(name) {
            Some("files with this name can hold passwords or keys")
        } else if self.left_out.matches(name) {
            Some("your settings leave this file out")
        } else {
            None
        }
    }

    pub(crate) fn not_by_size(&self, size: u64) -> Option<&'static str> {
        (size > self.limits.file_bytes).then_some("the file is larger than your limit")
    }

    /// Why this content is not kept.
    pub(crate) fn not_by_content(&self, content: &[u8]) -> Option<&'static str> {
        self.not_by_size(content.len() as u64)
            .or_else(|| has_private_key(content).then_some("there is a private key in the file"))
    }
}

/// `-----BEGIN ... PRIVATE KEY`, also in UTF-16 text.
fn has_private_key(content: &[u8]) -> bool {
    let plain: Vec<u8> = content.iter().copied().filter(|byte| *byte != 0).collect();
    let (begin, key) = (b"-----BEGIN ".as_slice(), b"PRIVATE KEY".as_slice());
    plain.windows(begin.len()).enumerate().filter(|(_, part)| *part == begin).any(|(at, _)| {
        let rest = &plain[at + begin.len()..];
        let line = rest.split(|byte| *byte == b'\n').next().unwrap_or_default();
        line[..line.len().min(80)].windows(key.len()).any(|part| part == key)
    })
}
