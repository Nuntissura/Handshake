//! Which language a document is in: the person's choice, then a `#!` line, then its file name, then its content.

use crate::Language;

/// The id of a language in the table, empty for plain text.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LanguageId(String);

impl LanguageId {
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    pub fn plain_text() -> Self {
        Self(String::new())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn is_plain_text(&self) -> bool {
        self.0.is_empty()
    }

    /// The row of the table. An id that is not in it counts as plain text.
    pub fn language(&self) -> &'static Language {
        Language::by_id(&self.0).unwrap_or(Language::plain())
    }

    /// The name that the person sees.
    pub fn display_label(&self) -> String {
        self.language().label.to_owned()
    }
}

/// What decided the language of a document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetectionSource {
    /// The person chose it.
    UserOverride,
    /// A `#!` line names a program, such as `#!/usr/bin/env python`.
    Shebang,
    /// The text starts like one language does.
    Content,
    /// The file name or its extension, or nothing at all: plain text.
    Extension,
}

/// The language of a document and what decided it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LanguageDetection {
    pub detected: LanguageId,
    pub source: DetectionSource,
}

/// Every language the person can choose, plain text first.
pub fn available_languages() -> Vec<LanguageId> {
    Language::all()
        .iter()
        .map(|language| LanguageId::new(language.id))
        .collect()
}

/// The first that says something decides: the person's choice, a `#!` line, the file name, the text.
/// `first_bytes` is the start of the document with at least its first line.
pub fn detect_language(
    override_id: Option<&LanguageId>,
    path: Option<&str>,
    first_bytes: &[u8],
    full_text: &str,
) -> LanguageDetection {
    let found = |id: &str, source| LanguageDetection {
        detected: LanguageId::new(id),
        source,
    };
    if let Some(id) = override_id {
        return found(id.as_str(), DetectionSource::UserOverride);
    }
    if let Some(id) = detect_shebang(first_bytes) {
        return found(id, DetectionSource::Shebang);
    }
    // A file name that is known decides over what the text looks like: Java also starts with `package`.
    if let Some(language) = path.and_then(Language::by_path) {
        return found(language.id, DetectionSource::Extension);
    }
    match detect_content(full_text) {
        Some(id) => found(id, DetectionSource::Content),
        None => found("", DetectionSource::Extension),
    }
}

/// Sniff a `#!` shebang on the first line and map the interpreter to a family id, or `None` when the
/// document does not start with `#!`. Handles both the direct (`#!/bin/bash`) and `env`
/// (`#!/usr/bin/env python3`) forms. Reads only the first line of `first_bytes`.
fn detect_shebang(first_bytes: &[u8]) -> Option<&'static str> {
    let text = std::str::from_utf8(first_bytes).ok()?;
    let first_line = text.lines().next()?;
    let rest = first_line.strip_prefix("#!")?.trim();
    // The interpreter is the basename of the program (or the arg after `env`).
    let mut tokens = rest.split_whitespace();
    let program = tokens.next()?;
    let basename = program.rsplit(['/', '\\']).next().unwrap_or(program);
    // `env <prog>`: the real interpreter is the next token (strip a leading `-S`/flag if present).
    let interp = if basename == "env" {
        tokens
            .find(|t| !t.starts_with('-'))
            .map(|t| t.rsplit(['/', '\\']).next().unwrap_or(t))
            .unwrap_or(basename)
    } else {
        basename
    };
    interpreter_to_family(interp)
}

/// Map an interpreter basename (possibly version-suffixed like `python3`) to a family id.
fn interpreter_to_family(interp: &str) -> Option<&'static str> {
    let lower = interp.to_ascii_lowercase();
    // Strip a trailing version number (`python3` -> `python`, `node18` -> `node`).
    let base: String = lower
        .trim_end_matches(|c: char| c.is_ascii_digit() || c == '.')
        .to_owned();
    match base.as_str() {
        "python" => Some("python"),
        "bash" | "sh" | "zsh" | "dash" | "ksh" => Some("shell"),
        "node" | "nodejs" | "bun" => Some("javascript"),
        "deno" | "ts-node" | "tsx" => Some("typescript"),
        "pwsh" | "powershell" => Some("powershell"),
        "ruby" => Some("ruby"),
        "perl" => Some("perl"),
        "lua" => Some("lua"),
        "php" => Some("php"),
        _ => None,
    }
}

/// What the first characters of the text, after blank lines, say about its language.
fn detect_content(full_text: &str) -> Option<&'static str> {
    let trimmed = full_text.trim_start_matches(['\u{feff}', ' ', '\t', '\r', '\n']);
    let lower_head: String = trimmed
        .chars()
        .take(64)
        .collect::<String>()
        .to_ascii_lowercase();

    if lower_head.starts_with("<?php") {
        return Some("php");
    }
    if lower_head.starts_with("<?xml") {
        return Some("xml");
    }
    if lower_head.starts_with("<!doctype html") || lower_head.starts_with("<html") {
        return Some("html");
    }
    // `package main` (Go) — the first non-blank line begins with `package `.
    if let Some(first_line) = trimmed.lines().find(|l| !l.trim().is_empty()) {
        if first_line.trim_start().starts_with("package ") {
            return Some("go");
        }
    }
    // JSON shape: starts with `{` or `[` AND the trimmed tail closes it. A bare `{` of a Rust/JS block
    // is NOT JSON, so require a closing brace/bracket at the end of the trimmed document (a cheap shape
    // check that avoids misclassifying a code file whose first char is `{`).
    let trimmed_end = trimmed.trim_end();
    let starts_obj = trimmed.starts_with('{') && trimmed_end.ends_with('}');
    let starts_arr = trimmed.starts_with('[') && trimmed_end.ends_with(']');
    if (starts_obj || starts_arr) && looks_like_json(trimmed_end) {
        return Some("json");
    }
    None
}

/// A cheap JSON-shape confirmation: the document contains a quoted key or is an array/object of
/// primitives, and does NOT contain obvious code tokens (`fn `, `function `, `;` at line end). This
/// keeps a `{ let x = 1; }` code block from being mis-read as JSON (RISK-007 spirit — wrong detection
/// flipping editor behavior). Conservative: when unsure, returns false so the extension layer decides.
fn looks_like_json(s: &str) -> bool {
    // Must contain a `:` (object) or be a pure array; reject obvious code markers.
    let has_code_marker = s.contains("fn ")
        || s.contains("function ")
        || s.contains("=>")
        || s.contains("println!")
        || s.contains("//");
    if has_code_marker {
        return false;
    }
    // An object needs a `"key":` pair; an array is accepted on its bracket shape alone.
    s.starts_with('[') || s.contains("\":") || s.contains("\" :")
}
