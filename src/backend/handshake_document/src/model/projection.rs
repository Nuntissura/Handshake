//! MT-150 DocumentProjectionExport.
//!
//! Deterministic projection RENDERERS that derive markdown / HTML / plain text /
//! wiki-Loom / context-bundle views FROM the canonical block tree. Projections
//! are regenerable and NEVER authority (spec 2.3.13.11): the same block tree
//! always renders the same bytes, and a projection can be thrown away and
//! rebuilt. The persistence of a projection row (through
//! `knowledge_wiki_projections`) and the negative proof that deleting it never
//! mutates authority live in the storage/api layer; this module is the pure,
//! deterministic content renderer those use.

use serde::{Deserialize, Serialize};

use super::block_tree::{Block, BlockKind, BlockTree};
use super::embed::{block_embed_target_raw, url_scheme, EmbedTarget};

/// URL schemes a projection may emit into a link target (adversarial-v2
/// MT-150 hardening): web links, mail links, and internal `hsk:` refs.
/// Everything else — `javascript:`, `data:`, `vbscript:`, `file:` — is
/// neutralized. Scheme detection runs on the obfuscation-stripped value
/// (see [`url_scheme`]) so case/tab/newline tricks cannot smuggle a scheme.
const SAFE_LINK_SCHEMES: [&str; 4] = ["http", "https", "mailto", "hsk"];

/// Sanitize a link target for rendering (MT-150): returns the target when it
/// is scheme-less (relative/internal ref) or carries an allowlisted scheme,
/// else `None` (the renderer neutralizes the link instead of emitting it).
fn sanitize_link_target(target: &str) -> Option<&str> {
    match url_scheme(target) {
        None => Some(target),
        Some(scheme) if SAFE_LINK_SCHEMES.contains(&scheme.as_str()) => Some(target),
        Some(_) => None,
    }
}

/// Resolve a block's embed target through the typed [`EmbedTarget`] law
/// (MT-150/152 hardening: projections no longer trust raw `attrs` — the same
/// validation that guards the side table governs what renders). Returns the
/// validated value, or `None` when the target is absent or fails validation
/// (absolute path, non-http URL, scheme-bearing pseudo-id).
fn validated_embed_target(block: &Block) -> Option<String> {
    let raw = block_embed_target_raw(block)?;
    EmbedTarget::parse_raw(&raw).ok().map(|target| target.value)
}

/// Supported projection output formats (MT-150).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectionFormat {
    Markdown,
    Html,
    PlainText,
    /// Wiki / Loom view (markdown-with-wikilinks flavor).
    WikiLoom,
    /// A compact context-bundle text view (title + plain text blocks).
    ContextBundle,
}

impl ProjectionFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Markdown => "markdown",
            Self::Html => "html",
            Self::PlainText => "plain_text",
            Self::WikiLoom => "wiki_loom",
            Self::ContextBundle => "context_bundle",
        }
    }
}

/// A rendered projection of a document (MT-150). Regenerable; never authority.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenderedProjection {
    pub format: ProjectionFormat,
    pub content: String,
}

/// Render a document title + block tree into the requested projection format
/// (MT-150). Deterministic: identical inputs always yield identical output.
pub fn render_projection(
    title: &str,
    tree: &BlockTree,
    format: ProjectionFormat,
) -> RenderedProjection {
    let content = match format {
        ProjectionFormat::Markdown => render_markdown(title, tree, false),
        ProjectionFormat::WikiLoom => render_markdown(title, tree, true),
        ProjectionFormat::Html => render_html(title, tree),
        ProjectionFormat::PlainText => render_plain_text(title, tree),
        ProjectionFormat::ContextBundle => render_context_bundle(title, tree),
    };
    RenderedProjection { format, content }
}

fn render_markdown(title: &str, tree: &BlockTree, wiki: bool) -> String {
    let mut out = String::new();
    out.push_str("# ");
    out.push_str(title);
    out.push_str("\n\n");
    for block in &tree.blocks {
        out.push_str(&markdown_block(block, wiki));
        out.push_str("\n\n");
    }
    out.trim_end().to_string()
}

fn markdown_block(block: &Block, wiki: bool) -> String {
    let text = &block.content.derived.plain_text;
    match block.kind {
        BlockKind::Heading => {
            let level = block.heading_level.unwrap_or(1).clamp(1, 6) as usize;
            format!("{} {}", "#".repeat(level), text)
        }
        BlockKind::Blockquote => text
            .lines()
            .map(|line| format!("> {line}"))
            .collect::<Vec<_>>()
            .join("\n"),
        BlockKind::CodeBlock => format!("```\n{text}\n```"),
        BlockKind::BulletList => text
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|line| format!("- {}", line.trim()))
            .collect::<Vec<_>>()
            .join("\n"),
        BlockKind::OrderedList => text
            .lines()
            .filter(|l| !l.trim().is_empty())
            .enumerate()
            .map(|(i, line)| format!("{}. {}", i + 1, line.trim()))
            .collect::<Vec<_>>()
            .join("\n"),
        BlockKind::TaskList => text
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|line| format!("- [ ] {}", line.trim()))
            .collect::<Vec<_>>()
            .join("\n"),
        BlockKind::ImportedRaw => {
            // MT-151: a repairable imported node renders as a fenced block so
            // its captured source text stays INERT in markdown renderers
            // (raw HTML inside markdown would otherwise execute as markup).
            let lang = imported_raw_source_format(block);
            format!("```{lang}\n{text}\n```")
        }
        kind if kind.is_typed_link() => {
            let target = typed_link_target(block).unwrap_or_default();
            if wiki {
                format!("[[{target}]]")
            } else {
                let label = if text.is_empty() { &target } else { text };
                match sanitize_link_target(&target) {
                    // MT-150: only allowlisted schemes become markdown links;
                    // a javascript:/data: target degrades to the plain label.
                    Some(safe) => format!("[{label}]({safe})"),
                    None => label.clone(),
                }
            }
        }
        kind if kind.is_embed() => {
            let alt = if text.is_empty() { "embed" } else { text };
            match validated_embed_target(block) {
                // MT-150/152: embed targets render only through the typed
                // EmbedTarget law; an invalid target degrades to the alt text.
                Some(target) => format!("![{alt}]({target})"),
                None => alt.to_string(),
            }
        }
        _ => text.clone(),
    }
}

fn render_html(title: &str, tree: &BlockTree) -> String {
    let mut out = String::new();
    out.push_str("<h1>");
    out.push_str(&escape_html(title));
    out.push_str("</h1>");
    for block in &tree.blocks {
        out.push_str(&html_block(block));
    }
    out
}

fn html_block(block: &Block) -> String {
    let text = escape_html(&block.content.derived.plain_text);
    match block.kind {
        BlockKind::Heading => {
            let level = block.heading_level.unwrap_or(1).clamp(1, 6);
            format!("<h{level}>{text}</h{level}>")
        }
        BlockKind::Blockquote => format!("<blockquote>{text}</blockquote>"),
        BlockKind::CodeBlock => format!("<pre><code>{text}</code></pre>"),
        BlockKind::BulletList | BlockKind::TaskList => {
            list_html("ul", &block.content.derived.plain_text)
        }
        BlockKind::OrderedList => list_html("ol", &block.content.derived.plain_text),
        BlockKind::ImportedRaw => {
            // MT-151: the captured source renders escaped inside a pre/code
            // block tagged as repairable — visible, inert, never executed.
            let lang = escape_html(&imported_raw_source_format(block));
            format!("<pre data-hsk-imported-raw=\"{lang}\"><code>{text}</code></pre>")
        }
        kind if kind.is_typed_link() => {
            let raw_target = typed_link_target(block).unwrap_or_default();
            // MT-150 (adversarial-v2): only allowlisted schemes may become an
            // href. A javascript:/data:/vbscript: target — including case,
            // tab/newline, and entity obfuscations — is neutralized into a
            // non-link span carrying the label only (stored XSS closed).
            match sanitize_link_target(&raw_target) {
                Some(safe) => {
                    let target = escape_html(safe);
                    let label = if text.is_empty() {
                        target.clone()
                    } else {
                        text
                    };
                    format!("<a href=\"{target}\">{label}</a>")
                }
                None => {
                    let label = if text.is_empty() {
                        escape_html("blocked link")
                    } else {
                        text
                    };
                    format!("<span data-hsk-blocked-link=\"true\">{label}</span>")
                }
            }
        }
        kind if kind.is_embed() => {
            // MT-150/152 (adversarial-v2): embeds render only through the
            // typed EmbedTarget law — never raw attrs. An invalid target
            // renders as a repairable placeholder span, not a live src.
            match validated_embed_target(block) {
                Some(valid) => {
                    let target = escape_html(&valid);
                    format!("<img src=\"{target}\" alt=\"{text}\" />")
                }
                None => {
                    let alt = if text.is_empty() {
                        escape_html("broken embed")
                    } else {
                        text
                    };
                    format!("<span data-hsk-broken-embed=\"true\">{alt}</span>")
                }
            }
        }
        _ => format!("<p>{text}</p>"),
    }
}

fn list_html(tag: &str, text: &str) -> String {
    let items: String = text
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|line| format!("<li>{}</li>", escape_html(line.trim())))
        .collect();
    format!("<{tag}>{items}</{tag}>")
}

fn render_plain_text(title: &str, tree: &BlockTree) -> String {
    let mut out = String::from(title);
    out.push_str("\n\n");
    out.push_str(&tree.plain_text());
    out.trim_end().to_string()
}

fn render_context_bundle(title: &str, tree: &BlockTree) -> String {
    // A compact view for context bundles: the title, then each non-empty
    // block's preview line, so a retrieval bundle gets a stable digest of the
    // document without the full body.
    let mut out = format!("DOCUMENT: {title}\n");
    for block in &tree.blocks {
        let preview = &block.content.derived.preview;
        if !preview.is_empty() {
            out.push_str(&format!("- [{}] {}\n", block.kind.as_node_type(), preview));
        }
    }
    out.trim_end().to_string()
}

fn typed_link_target(block: &Block) -> Option<String> {
    block
        .content
        .raw
        .as_object()
        .and_then(|o| o.get("attrs"))
        .and_then(|a| a.as_object())
        .and_then(|a| a.get("target"))
        .and_then(|t| t.as_str())
        .map(ToOwned::to_owned)
}

/// The `attrs.source_format` of an importedRaw block (MT-151), used to tag the
/// rendered fence/pre so the original format stays visible for repair.
fn imported_raw_source_format(block: &Block) -> String {
    block
        .content
        .raw
        .as_object()
        .and_then(|o| o.get("attrs"))
        .and_then(|a| a.as_object())
        .and_then(|a| a.get("source_format"))
        .and_then(|s| s.as_str())
        .unwrap_or("")
        .to_string()
}

fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}
