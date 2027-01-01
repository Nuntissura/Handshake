//! Canonical-JSON SHA-256 of a `content_json` value — the LOAD-BEARING draft-hash seam
//! (WP-KERNEL-012 MT-020, MC-005).
//!
//! ## Why this is NOT `serde_json::to_vec`
//!
//! The MT contract body proposed computing `base_content_sha256` over "compact
//! serde_json::to_vec, deterministic field order". That is WRONG against the real backend
//! (the MT-011 hsLink lesson: verify the real backend, never trust the contract wording).
//! The backend computes the document `content_sha256` as
//! `sha256_hex(canonical_json_bytes(content_json))` (verified READ-ONLY in
//! `src/backend/handshake_core/src/storage/knowledge.rs::knowledge_canonical_json_sha256`
//! -> `kernel/context_bundle.rs::{canonical_json_bytes, sha256_hex}`), where the CANONICAL
//! form is:
//! - object keys sorted lexicographically (ascending by Rust `String` ord),
//! - NO whitespace between tokens (`{"a":1,"b":[2,3]}`),
//! - numbers rendered by `serde_json::Number::to_string`,
//! - strings escape ONLY `"`, `\`, `\n`, `\r`, `\t` (NOT `/`, `<`, `>`, or non-ASCII —
//!   those pass through verbatim).
//!
//! The draft `base_content_sha256` MUST equal this exact value or the backend's draft
//! endpoint rejects the upsert with HTTP 409 ("draft base content hash does not match the
//! current document" — verified in `upsert_document_draft`). So this module ports the
//! backend's canonical writer byte-for-byte and proves byte-equality in the unit tests.
//!
//! ## Why a hand-rolled hex encoder (no `hex` crate)
//!
//! The backend uses `hex::encode`; the frontend crate does not carry `hex`. The output is a
//! plain lowercase hex string, so a 4-line encoder is preferable to pulling a new dependency
//! family. The `sha256` digest itself uses the already-present `sha2` crate (a workspace dep).

use serde_json::Value as JsonValue;
use sha2::{Digest, Sha256};

/// The canonical SHA-256 hex (lowercase) of a `content_json` value, byte-identical to the
/// backend's `knowledge_canonical_json_sha256`. This is the value sent as
/// `base_content_sha256` in a draft upsert (MC-005), so it MUST match the backend's stored
/// `content_sha256` for the SAME doc node or the upsert 409s.
pub fn canonical_content_sha256(content_json: &JsonValue) -> String {
    sha256_hex(&canonical_json_bytes(content_json))
}

/// SHA-256 over `bytes`, rendered as a lowercase hex string (mirrors the backend's
/// `sha256_hex` = `hex::encode(Sha256::digest(bytes))`).
fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    encode_hex(&hasher.finalize())
}

/// Lowercase-hex encode (the same output as `hex::encode`): each byte -> two hex chars.
fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// The canonical JSON byte encoding of `value` — a DIRECT port of the backend's
/// `canonical_json_bytes` / `write_canonical_json` (verified read-only). Object keys are
/// sorted, no whitespace is emitted, and only the five backend-escaped chars are escaped.
pub fn canonical_json_bytes(value: &JsonValue) -> Vec<u8> {
    let mut output = String::new();
    write_canonical_json(&mut output, value);
    output.into_bytes()
}

/// Recursively write the canonical encoding of `value` into `output`. Byte-for-byte mirror of
/// the backend writer (any divergence here would silently break draft hashing — the unit
/// tests pin the exact output for objects, arrays, escapes, and nested docs).
fn write_canonical_json(output: &mut String, value: &JsonValue) {
    match value {
        JsonValue::Null => output.push_str("null"),
        JsonValue::Bool(b) => output.push_str(if *b { "true" } else { "false" }),
        JsonValue::Number(n) => output.push_str(&n.to_string()),
        JsonValue::String(s) => write_canonical_string(output, s),
        JsonValue::Array(items) => {
            output.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    output.push(',');
                }
                write_canonical_json(output, item);
            }
            output.push(']');
        }
        JsonValue::Object(map) => {
            output.push('{');
            // Keys sorted ascending — the backend collects `map.keys()` then `keys.sort()`,
            // which is the default `String` lexicographic (byte) order.
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            for (i, key) in keys.iter().enumerate() {
                if i > 0 {
                    output.push(',');
                }
                write_canonical_string(output, key);
                output.push(':');
                if let Some(v) = map.get(*key) {
                    write_canonical_json(output, v);
                }
            }
            output.push('}');
        }
    }
}

/// Write a JSON string token with the backend's EXACT escape set: only `"`, `\`, `\n`, `\r`,
/// `\t` are escaped; every other char (including `/`, `<`, control chars beyond the four, and
/// non-ASCII) passes through verbatim. This deliberately does NOT match `serde_json`'s escaping
/// (which also escapes other control chars) because the HASH must match the backend, not serde.
fn write_canonical_string(output: &mut String, s: &str) {
    output.push('"');
    for ch in s.chars() {
        match ch {
            '"' => output.push_str("\\\""),
            '\\' => output.push_str("\\\\"),
            '\n' => output.push_str("\\n"),
            '\r' => output.push_str("\\r"),
            '\t' => output.push_str("\\t"),
            other => output.push(other),
        }
    }
    output.push('"');
}
