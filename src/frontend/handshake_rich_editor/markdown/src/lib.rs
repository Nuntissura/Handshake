//! Markdown text as blocks a screen can draw.

use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};

/// One inline run of text inside a block, carrying the active style flags. Mirrors the editor's inline
/// mark set; `link` holds the destination URL when the run is a link (so [`render_blocks`] can route it
/// through [`egui::Ui::hyperlink_to`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MdSpan {
    pub text: String,
    pub bold: bool,
    pub italic: bool,
    pub code: bool,
    pub strikethrough: bool,
    /// `Some(href)` when this run is a link; `None` for plain text.
    pub link: Option<String>,
}

impl MdSpan {
    /// A plain-text span (no marks).
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            ..Default::default()
        }
    }
}

/// A parsed top-level (or nested) markdown block. A flat-ish sequence: containers (lists, quotes, tables)
/// hold child blocks/spans so nesting folds correctly, but inline-only blocks (paragraph, heading) hold a
/// flat span vector.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MdBlock {
    /// A heading; `level` is clamped to `1..=6` at parse time (RISK-3).
    Heading { level: u8, spans: Vec<MdSpan> },
    /// A paragraph of inline runs.
    Paragraph { spans: Vec<MdSpan> },
    /// A bullet list; each item is its own block sequence (so an item can hold nested lists/quotes).
    BulletList { items: Vec<Vec<MdBlock>> },
    /// An ordered list starting at `start`; each item is its own block sequence.
    OrderedList {
        start: u64,
        items: Vec<Vec<MdBlock>>,
    },
    /// A blockquote wrapping child blocks (paragraphs, nested lists, nested quotes).
    Quote { children: Vec<MdBlock> },
    /// A fenced/indented code block; `lang` is the fence info string when present.
    CodeBlock { lang: Option<String>, code: String },
    /// A GFM table: a header row of cells (each a span vector) + body rows (each a vector of cells).
    Table {
        headers: Vec<Vec<MdSpan>>,
        rows: Vec<Vec<Vec<MdSpan>>>,
    },
    /// A horizontal rule.
    Rule,
}

/// Parse `src` as CommonMark (GFM tables + strikethrough enabled) into a typed [`MdBlock`] sequence.
///
/// Folds pulldown-cmark's FLAT event stream with an explicit container stack so nested lists / quotes /
/// table cells attach to the correct parent (RISK-2 / MC-2). Best-effort and panic-free for arbitrary
/// user input (RISK-3 / MC-3): heading levels are clamped `1..=6`, and any inline run still open when the
/// stream ends is flushed into a trailing [`MdBlock::Paragraph`] rather than dropped (the "trailing
/// remainder" rule). An empty input yields an empty `Vec`.
pub fn parse_markdown(src: &str) -> Vec<MdBlock> {
    let mut opts = Options::empty();
    opts.insert(Options::ENABLE_TABLES);
    opts.insert(Options::ENABLE_STRIKETHROUGH);

    let mut folder = Folder::new();
    for event in Parser::new_ext(src, opts) {
        folder.on_event(event);
    }
    folder.finish()
}

/// Active inline style flags while folding text events (a small bit-set tracked as counts so nested
/// emphasis — e.g. bold inside a link — is handled by depth, not a single bool).
#[derive(Clone, Copy, Debug, Default)]
struct InlineStyle {
    bold: u32,
    italic: u32,
    strikethrough: u32,
}

/// A frame on the container stack: a block container currently being filled. Inline content accumulates
/// into `spans`; child blocks accumulate into `blocks`; the [`Folder`] folds a frame into a concrete
/// [`MdBlock`] (or list item / table parts) when its matching `End` arrives.
#[derive(Clone, Debug)]
enum Frame {
    Paragraph {
        spans: Vec<MdSpan>,
    },
    Heading {
        level: u8,
        spans: Vec<MdSpan>,
    },
    /// A code block accumulates raw text (NOT spans — code is verbatim).
    CodeBlock {
        lang: Option<String>,
        code: String,
    },
    Quote {
        children: Vec<MdBlock>,
    },
    List {
        ordered: bool,
        start: u64,
        items: Vec<Vec<MdBlock>>,
    },
    /// A single list item collecting its own child blocks.
    Item {
        children: Vec<MdBlock>,
    },
    Table {
        headers: Vec<Vec<MdSpan>>,
        rows: Vec<Vec<Vec<MdSpan>>>,
        in_head: bool,
        current_row: Vec<Vec<MdSpan>>,
    },
    /// A single table cell collecting its inline spans.
    TableCell {
        spans: Vec<MdSpan>,
    },
    /// A link wraps inline content; its spans inherit the href on flush.
    Link {
        href: String,
        spans: Vec<MdSpan>,
    },
}

/// The event-fold state machine that turns the flat pulldown stream into the [`MdBlock`] tree.
struct Folder {
    /// Finished top-level blocks.
    out: Vec<MdBlock>,
    /// The open-container stack (innermost last).
    stack: Vec<Frame>,
    /// Active inline emphasis depth (bold/italic/strike), applied to every text run while open.
    inline: InlineStyle,
}

impl Folder {
    fn new() -> Self {
        Self {
            out: Vec::new(),
            stack: Vec::new(),
            inline: InlineStyle::default(),
        }
    }

    /// Process one pulldown event.
    fn on_event(&mut self, event: Event<'_>) {
        match event {
            Event::Start(tag) => self.on_start(tag),
            Event::End(tag_end) => self.on_end(tag_end),
            Event::Text(t) => self.push_text(&t, false),
            Event::Code(t) => self.push_text(&t, true),
            // Inline math / HTML: render their raw text best-effort as plain text rather than dropping it.
            Event::InlineMath(t) | Event::DisplayMath(t) => self.push_text(&t, true),
            Event::Html(t) | Event::InlineHtml(t) => self.push_text(&t, false),
            // A footnote reference shows its label inline (best-effort; full footnote defs are out of scope).
            Event::FootnoteReference(label) => self.push_text(&format!("[^{label}]"), false),
            Event::SoftBreak => self.push_text(" ", false),
            Event::HardBreak => self.push_text("\n", false),
            Event::Rule => self.push_block(MdBlock::Rule),
            // A task-list marker renders as a checkbox glyph prefix on its list item's first line.
            Event::TaskListMarker(checked) => {
                let glyph = if checked { "\u{2611} " } else { "\u{2610} " };
                self.push_text(glyph, false);
            }
        }
    }

    fn on_start(&mut self, tag: Tag<'_>) {
        match tag {
            Tag::Paragraph => self.stack.push(Frame::Paragraph { spans: Vec::new() }),
            Tag::Heading { level, .. } => self.stack.push(Frame::Heading {
                level: clamp_heading(level),
                spans: Vec::new(),
            }),
            Tag::BlockQuote(_) => self.stack.push(Frame::Quote {
                children: Vec::new(),
            }),
            Tag::CodeBlock(kind) => {
                let lang = match kind {
                    CodeBlockKind::Fenced(info) => {
                        let s = info.trim().to_string();
                        if s.is_empty() {
                            None
                        } else {
                            Some(s)
                        }
                    }
                    CodeBlockKind::Indented => None,
                };
                self.stack.push(Frame::CodeBlock {
                    lang,
                    code: String::new(),
                })
            }
            Tag::List(start) => self.stack.push(Frame::List {
                ordered: start.is_some(),
                start: start.unwrap_or(1),
                items: Vec::new(),
            }),
            Tag::Item => self.stack.push(Frame::Item {
                children: Vec::new(),
            }),
            Tag::Table(_) => self.stack.push(Frame::Table {
                headers: Vec::new(),
                rows: Vec::new(),
                in_head: false,
                current_row: Vec::new(),
            }),
            Tag::TableHead => {
                if let Some(Frame::Table {
                    in_head,
                    current_row,
                    ..
                }) = self.stack.last_mut()
                {
                    *in_head = true;
                    current_row.clear();
                }
            }
            Tag::TableRow => {
                if let Some(Frame::Table { current_row, .. }) = self.stack.last_mut() {
                    current_row.clear();
                }
            }
            Tag::TableCell => self.stack.push(Frame::TableCell { spans: Vec::new() }),
            Tag::Emphasis => self.inline.italic += 1,
            Tag::Strong => self.inline.bold += 1,
            Tag::Strikethrough => self.inline.strikethrough += 1,
            Tag::Link { dest_url, .. } => self.stack.push(Frame::Link {
                href: dest_url.into_string(),
                spans: Vec::new(),
            }),
            // Images: render the alt text (collected as inline text) inline; the destination is dropped
            // (no image fetch in this read-only markdown path). The Start opens nothing; alt text flows as
            // normal Text events into the current frame, which is the best-effort behavior.
            Tag::Image { .. } => { /* alt text flows into the current inline frame */ }
            // HTML blocks / metadata / footnote defs: open a paragraph so their inner text is not dropped.
            Tag::HtmlBlock | Tag::MetadataBlock(_) | Tag::FootnoteDefinition(_) => {
                self.stack.push(Frame::Paragraph { spans: Vec::new() })
            }
        }
    }

    fn on_end(&mut self, tag_end: TagEnd) {
        match tag_end {
            TagEnd::Emphasis => self.inline.italic = self.inline.italic.saturating_sub(1),
            TagEnd::Strong => self.inline.bold = self.inline.bold.saturating_sub(1),
            TagEnd::Strikethrough => {
                self.inline.strikethrough = self.inline.strikethrough.saturating_sub(1)
            }
            TagEnd::Link => self.close_link(),
            // Image end: nothing was pushed on Start, so nothing to pop.
            TagEnd::Image => {}
            // A TableHead/TableRow opens NO stack frame (only TableCell does), so their End must commit the
            // accumulated row state WITHOUT popping the enclosing Table frame.
            TagEnd::TableHead | TagEnd::TableRow => self.on_end_table_row(),
            // The block-container ends (Item / BlockQuote / List). In a TIGHT list (no blank line between
            // items) pulldown emits item text DIRECTLY as `Text` inside the `Item` with NO surrounding
            // Start/End(Paragraph), so `push_text` auto-opens a `Frame::Paragraph` (RISK-2). Before closing
            // the container we must flush that dangling auto-opened inline frame into the container, else
            // the container's End would pop the stray Paragraph instead of the container (mis-nesting every
            // tight list item into one). This makes tight + loose lists fold identically.
            TagEnd::Item | TagEnd::BlockQuote | TagEnd::List(_) => {
                self.auto_close_dangling_inline();
                self.close_frame();
            }
            _ => self.close_frame(),
        }
    }

    /// Flush a dangling auto-opened inline frame (a `Paragraph`/`Heading` opened by loose `Text` inside a
    /// block container in a tight list) into its parent container, so the subsequent container `End` pops
    /// the CONTAINER, not the stray inline frame. Only pops an inline frame; a real block container is left
    /// for its own `End`.
    fn auto_close_dangling_inline(&mut self) {
        if matches!(
            self.stack.last(),
            Some(Frame::Paragraph { .. }) | Some(Frame::Heading { .. })
        ) {
            self.close_frame();
        }
    }

    /// Close the innermost link frame, merging its accumulated spans (tagged with the href) into the
    /// parent inline context.
    fn close_link(&mut self) {
        if let Some(Frame::Link { href, spans }) = pop_if_link(&mut self.stack) {
            for mut span in spans {
                // Preserve any inner emphasis already baked into the span; set the link href.
                span.link = Some(href.clone());
                self.push_span(span);
            }
        }
    }

    /// Close the innermost (non-link) container frame and attach the resulting block(s) to its parent.
    fn close_frame(&mut self) {
        let Some(frame) = self.stack.pop() else {
            return;
        };
        match frame {
            Frame::Paragraph { spans } => self.push_block(MdBlock::Paragraph { spans }),
            Frame::Heading { level, spans } => self.push_block(MdBlock::Heading { level, spans }),
            Frame::CodeBlock { lang, code } => self.push_block(MdBlock::CodeBlock { lang, code }),
            Frame::Quote { children } => self.push_block(MdBlock::Quote { children }),
            Frame::List {
                ordered,
                start,
                items,
            } => {
                let block = if ordered {
                    MdBlock::OrderedList { start, items }
                } else {
                    MdBlock::BulletList { items }
                };
                self.push_block(block);
            }
            Frame::Item { children } => {
                if let Some(Frame::List { items, .. }) = self.stack.last_mut() {
                    items.push(children);
                } else {
                    // An Item with no enclosing List (malformed): keep its children at the parent level
                    // rather than dropping them.
                    for child in children {
                        self.push_block(child);
                    }
                }
            }
            Frame::Table { headers, rows, .. } => self.push_block(MdBlock::Table { headers, rows }),
            Frame::TableCell { spans } => {
                // Attach the finished cell to the enclosing table's head or current row.
                if let Some(Frame::Table {
                    headers,
                    current_row,
                    in_head,
                    ..
                }) = self.stack.last_mut()
                {
                    if *in_head {
                        headers.push(spans);
                    } else {
                        current_row.push(spans);
                    }
                }
            }
            // A link should be closed by close_link; reaching here means an unbalanced stream — flush its
            // spans into the parent so nothing is dropped.
            Frame::Link { spans, .. } => {
                for span in spans {
                    self.push_span(span);
                }
            }
        }
    }

    /// Push a finished block to the current container (an open item/quote) or to the top-level output.
    fn push_block(&mut self, block: MdBlock) {
        match self.stack.last_mut() {
            Some(Frame::Item { children }) => children.push(block),
            Some(Frame::Quote { children }) => children.push(block),
            _ => self.out.push(block),
        }
    }

    /// Push a styled span into the current inline frame (paragraph/heading/table-cell/link). If no inline
    /// frame is open (loose inline text at the top level — malformed), open a paragraph so the run is not
    /// dropped (the trailing-remainder rule applied eagerly).
    fn push_span(&mut self, span: MdSpan) {
        match self.stack.last_mut() {
            Some(Frame::Paragraph { spans })
            | Some(Frame::Heading { spans, .. })
            | Some(Frame::TableCell { spans })
            | Some(Frame::Link { spans, .. }) => spans.push(span),
            _ => {
                self.stack.push(Frame::Paragraph { spans: vec![span] });
            }
        }
    }

    /// Push raw text into the current frame. Code blocks accumulate verbatim text; everything else
    /// becomes an [`MdSpan`] carrying the active emphasis flags (or an inline-code flag when `is_code`).
    fn push_text(&mut self, text: &str, is_code: bool) {
        // A code BLOCK swallows text verbatim (no span styling).
        if let Some(Frame::CodeBlock { code, .. }) = self.stack.last_mut() {
            code.push_str(text);
            return;
        }
        let span = MdSpan {
            text: text.to_string(),
            bold: self.inline.bold > 0,
            italic: self.inline.italic > 0,
            code: is_code,
            strikethrough: self.inline.strikethrough > 0,
            link: None,
        };
        self.push_span(span);
    }

    /// Flush any still-open frames when the stream ends (RISK-3 trailing-remainder rule): pop every
    /// remaining frame so no content is dropped. Returns the finished top-level block sequence.
    fn finish(mut self) -> Vec<MdBlock> {
        // Commit a final partial body row if a table was left open mid-row.
        while let Some(frame) = self.stack.last() {
            match frame {
                Frame::Link { .. } => self.close_link(),
                _ => self.close_frame(),
            }
            // close_frame/close_link pop one frame each iteration; guard against an Item/Cell that
            // re-pushes nothing by checking length monotonically.
            // (Both close_* always pop exactly one frame, so the loop terminates.)
        }
        self.out
    }
}

/// Commit the table's accumulated `current_row` into `rows` and reset it — called on a `TableRow` end.
/// Kept separate from [`Folder::close_frame`] because a `TableRow` opens no stack frame (cells do).
impl Folder {
    fn on_end_table_row(&mut self) {
        if let Some(Frame::Table {
            rows,
            current_row,
            in_head,
            ..
        }) = self.stack.last_mut()
        {
            if *in_head {
                // The header row is captured cell-by-cell into `headers`; nothing to commit here.
                *in_head = false;
            } else if !current_row.is_empty() {
                rows.push(std::mem::take(current_row));
            }
        }
    }
}

/// Pop the innermost frame ONLY if it is a [`Frame::Link`], returning it; otherwise leave the stack and
/// return `None`. Avoids accidentally popping a non-link frame on an unbalanced `Link` end.
fn pop_if_link(stack: &mut Vec<Frame>) -> Option<Frame> {
    if matches!(stack.last(), Some(Frame::Link { .. })) {
        stack.pop()
    } else {
        None
    }
}

/// Clamp a pulldown [`HeadingLevel`] to a `1..=6` `u8` (RISK-3: never an out-of-range index into
/// the heading-scale table downstream).
fn clamp_heading(level: HeadingLevel) -> u8 {
    let n = match level {
        HeadingLevel::H1 => 1,
        HeadingLevel::H2 => 2,
        HeadingLevel::H3 => 3,
        HeadingLevel::H4 => 4,
        HeadingLevel::H5 => 5,
        HeadingLevel::H6 => 6,
    };
    n.clamp(1, 6)
}
