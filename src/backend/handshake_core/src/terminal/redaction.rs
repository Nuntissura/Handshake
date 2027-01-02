//! Which parts of a text are secrets.
//!
//! Two kinds. Either a name or a word in front says that the value is one (`TOKEN=…`, `"password": "…"`, `Bearer …`),
//! or the value itself is made in a known way (`sk-…`, a JWT, a private key). The second kind is known only after a few
//! characters; `unfinished` tells how much of the end of a text may still become one.

use std::ops::Range;

use once_cell::sync::Lazy;
use regex::bytes::Regex;

/// What stands in the place of a secret.
pub(crate) const REDACTED: &str = "***REDACTED***";

#[derive(Clone, Debug)]
pub struct RedactionResult {
    pub redacted: String,
    pub matched: bool,
}

pub trait SecretRedactor: Send + Sync {
    fn redact_command(&self, command: &str) -> RedactionResult;
    fn redact_output(&self, stdout: &[u8], stderr: &[u8]) -> RedactionResult;

    /// Redact a single output chunk (one stream, no stdout/stderr join). Used by
    /// the interactive PTY relay and the capture seam, where output arrives as a
    /// stream of byte slices and the `stdout\nstderr` framing of
    /// [`SecretRedactor::redact_output`] would inject a spurious trailing
    /// newline into every redacted chunk. Byte-faithful: a non-matching chunk is
    /// returned unchanged; a matching chunk has only the secret substituted, no
    /// added separators.
    fn redact_chunk(&self, chunk: &[u8]) -> RedactionResult {
        redact(chunk)
    }

    /// Where the secrets in `text` stand, in order and without overlap. In a text that goes on, a secret that reaches
    /// to the end goes on with it.
    fn secrets(&self, text: &[u8]) -> Vec<Range<usize>> {
        find_secrets(text)
    }

    /// How many bytes at the end of `text` may be the beginning of a secret that is not yet known as one. Never more
    /// than `MAX_UNFINISHED`.
    fn unfinished(&self, text: &[u8]) -> usize {
        find_unfinished(text)
    }
}

pub struct PatternRedactor;

pub(crate) const MAX_UNFINISHED: usize = 96;

/// Between a name, its sign and its value: spaces, and the colours that a program gives to each of them.
const GAP: &str = r"(?:\s|\x1b\[[0-9;]*m)*";
const GAP_IN_LINE: &str = r"(?:[ \t]|\x1b\[[0-9;]*m)*";
/// A text in quotes, or what there is of it on this line. In JSON that is itself a text, `\` stands before the quotes.
const QUOTED: &str = r#"\\*(?:"(?:\\.|[^"\\\r\n])*"?|'(?:\\.|[^'\\\r\n])*'?)+"#;
const SECRET_NAME: &str = r#"(?:api[_-]?key|secret|token|passwd|password)(?:[_-][A-Z0-9_-]{0,64})?[\\"'\]}]{0,4}"#;

/// Values that are secrets because of what stands in front of them. Each character of such a value is known as soon as
/// it is there.
static NAMED: Lazy<Vec<Regex>> = Lazy::new(|| {
    [
        format!(r#"{SECRET_NAME}{GAP}==?>?{GAP}(?:{QUOTED}[^\s"]*|[^\s"]+)"#),
        // JSON and YAML. What comes after the closing quote is the next field.
        format!(r#"{SECRET_NAME}{GAP_IN_LINE}:=?{GAP_IN_LINE}(?:{QUOTED}\\?|[^\s"]+)"#),
        format!(r#"[A-Z0-9_]{{3,}}{GAP}={GAP}(?:{QUOTED}[^\s"]*|[^\s"]+)"#),
        r"bearer\s+[A-Z0-9._~+/=-]+".to_owned(),
    ]
    .iter()
    .map(|pattern| Regex::new(&format!("(?i-u){pattern}")).expect("fixed pattern"))
    .collect()
});

/// How the keys of known makers begin, and how many characters must follow before it is one.
const KEYS: [(&str, usize); 16] = [
    ("sk-", 16), ("ghp_", 20), ("gho_", 20), ("ghu_", 20), ("ghs_", 20), ("ghr_", 20), ("github_pat_", 20),
    ("xoxb-", 10), ("xoxa-", 10), ("xoxp-", 10), ("xoxr-", 10), ("xoxs-", 10), ("xapp-", 10), ("AIza", 30),
    ("AKIA", 16),
    // A JWT: its first part is an object in JSON.
    ("eyJ", 10),
];

fn in_key(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.')
}

static KEY_PATTERN: Lazy<Regex> = Lazy::new(|| {
    let forms: Vec<String> = KEYS
        .iter()
        .map(|(start, least)| {
            // `task-…` is no key; `\nsk-…` and a colour before it are no part of a word.
            let before = if *start == "sk-" { r"(?:\b|\\[nrt]|\x1b\[[0-9;]*m)" } else { "" };
            format!("{before}{start}[A-Za-z0-9_.-]{{{least},}}")
        })
        .collect();
    Regex::new(&format!("(?-u){}", forms.join("|"))).expect("fixed pattern")
});

const KEY_BLOCK: &[u8] = b"-----BEGIN ";

/// A private key from its first line on. Without its last line it goes as far as the text can be one.
static KEY_BLOCK_PATTERN: Lazy<Regex> = Lazy::new(|| {
    let inside = r#"[A-Za-z0-9+/=\s\\:;,.?\[\]\x1b"'-]"#;
    let first = "-----BEGIN [A-Z0-9 ]{0,40}PRIVATE KEY(?: BLOCK)?-----";
    Regex::new(&format!("(?-u){first}(?:{inside}*?-----END [A-Z0-9 ]{{0,60}}-----|{inside}*)")).expect("fixed pattern")
});

/// Whether there is a private key in `secret`, which goes on over the ends of lines.
pub(crate) fn is_key_block(secret: &[u8]) -> bool {
    secret.windows(KEY_BLOCK.len()).any(|part| part == KEY_BLOCK)
}

fn find_secrets(text: &[u8]) -> Vec<Range<usize>> {
    let patterns = NAMED.iter().chain([&*KEY_PATTERN, &*KEY_BLOCK_PATTERN]);
    let mut found: Vec<Range<usize>> =
        patterns.flat_map(|pattern| pattern.find_iter(text).map(|secret| secret.range())).collect();
    found.sort_by_key(|secret| secret.start);
    let mut secrets: Vec<Range<usize>> = Vec::with_capacity(found.len());
    for secret in found {
        match secrets.last_mut().filter(|last| secret.start < last.end) {
            Some(last) => last.end = last.end.max(secret.end),
            None => secrets.push(secret),
        }
    }
    secrets
}

fn find_unfinished(text: &[u8]) -> usize {
    let end = &text[text.len().saturating_sub(MAX_UNFINISHED)..];
    let may_become_a_secret = |rest: &[u8]| {
        let key = KEYS.iter().any(|(start, least)| {
            let start = start.as_bytes();
            match rest.strip_prefix(start) {
                Some(after) => after.len() < *least && after.iter().copied().all(in_key),
                None => start.starts_with(rest),
            }
        });
        key || match rest.strip_prefix(KEY_BLOCK) {
            Some(kind) => kind.iter().all(|byte| matches!(byte, b'A'..=b'Z' | b'0'..=b'9' | b' ' | b'-')),
            None => KEY_BLOCK.starts_with(rest),
        }
    };
    (0..end.len()).find(|&from| may_become_a_secret(&end[from..])).map_or(0, |from| end.len() - from)
}

fn redact(text: &[u8]) -> RedactionResult {
    let secrets = find_secrets(text);
    let mut out = Vec::with_capacity(text.len());
    let mut at = 0;
    for secret in &secrets {
        out.extend_from_slice(&text[at..secret.start]);
        out.extend_from_slice(REDACTED.as_bytes());
        at = secret.end;
    }
    out.extend_from_slice(&text[at..]);
    RedactionResult { redacted: String::from_utf8_lossy(&out).into_owned(), matched: !secrets.is_empty() }
}

impl SecretRedactor for PatternRedactor {
    fn redact_command(&self, command: &str) -> RedactionResult {
        redact(command.as_bytes())
    }

    fn redact_output(&self, stdout: &[u8], stderr: &[u8]) -> RedactionResult {
        redact(&[stdout, b"\n", stderr].concat())
    }
}
