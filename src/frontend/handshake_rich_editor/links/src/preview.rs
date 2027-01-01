//! The first lines of an embedded note as plain text.

/// Project a transclusion `content_json` (a Tiptap doc value) into a plain-text preview, truncated to
/// `max_lines` lines (the contract's "content_preview truncated to 3 lines"). Walks every node's
/// `text` field in document order, joining block nodes with newlines. Pure + unit-testable.
pub fn preview_text(content_json: &serde_json::Value, max_lines: usize) -> String {
    let mut lines: Vec<String> = Vec::new();
    collect_block_lines(content_json, &mut lines);
    if lines.len() > max_lines {
        lines.truncate(max_lines);
        lines.push("…".to_owned());
    }
    lines.join("\n")
}

/// Collect one line of plain text per top-level block in `node.content`, concatenating the text of
/// each block's inline descendants.
fn collect_block_lines(node: &serde_json::Value, lines: &mut Vec<String>) {
    let Some(content) = node.get("content").and_then(|c| c.as_array()) else {
        return;
    };
    for block in content {
        let mut line = String::new();
        collect_inline_text(block, &mut line);
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            lines.push(trimmed.to_owned());
        }
    }
}

/// Recursively concatenate every `text` field under `node` into `out` (inline text of a block).
fn collect_inline_text(node: &serde_json::Value, out: &mut String) {
    if let Some(text) = node.get("text").and_then(|t| t.as_str()) {
        out.push_str(text);
    }
    if let Some(content) = node.get("content").and_then(|c| c.as_array()) {
        for child in content {
            collect_inline_text(child, out);
        }
    }
}

