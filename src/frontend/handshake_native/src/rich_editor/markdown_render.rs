//! Shared CommonMark markdown -> displayable-blocks adapter (WP-KERNEL-012 MT-059).
//!
//! ## What this is and why it is shared
//!
//! This module is the SINGLE markdown-string-to-rendered-blocks rendering path the project reuses for
//! every surface that displays an already-rendered markdown STRING (as opposed to the live editable
//! [`crate::rich_editor::document_model`] tree, which the MT-012 WYSIWYG renderer owns). Its first
//! consumer is the read-only Loom wiki-page projection ([`crate::graph::wiki_page_panel`]): MT-025
//! shipped that read-only view as a single raw [`egui::Label`] that printed the
//! `LoomWikiProjection.rendered_content` string verbatim — so a page whose content is `"# Title\n- item"`
//! showed the literal `#` and `-` characters instead of a formatted heading and bullet. This MT resolves
//! that explicit MT-025 deferral by parsing `rendered_content` as CommonMark and painting headings,
//! lists, tables, blockquotes, fenced code blocks, and links with the SAME visual rules the MT-012 block
//! renderer uses.
//!
//! ## Two layers
//!
//! 1. **Parse** ([`parse_markdown`]): runs `pulldown-cmark` (GFM tables + strikethrough enabled) over the
//!    source string and folds its FLAT event stream into a typed [`MdBlock`]/[`MdSpan`] tree. pulldown's
//!    events are a flat `Start(Tag)`/`End(TagEnd)`/inline stream, NOT a tree, so this keeps an explicit
//!    CONTAINER STACK (list items, quotes, table cells) and pops/attaches on each `End` (RISK-2 / MC-2 —
//!    correct nesting of e.g. a list-in-quote or a table).
//! 2. **Render** ([`render_blocks`]): walks the `[MdBlock]` and paints each block into an [`egui::Ui`],
//!    REUSING the MT-012 styling source of truth: the block-level look constants
//!    (`HEADING_SCALE` / `BLOCK_GAP_PTS` / `BLOCKQUOTE_BAR_WIDTH_PTS` / `BLOCKQUOTE_INDENT_PTS` /
//!    `CODE_PADDING_PTS` / `LIST_INDENT_PTS` / `BASE_FONT_SIZE`) come straight from
//!    [`crate::rich_editor::renderer::line_layout`], and the per-span inline styling comes from the
//!    [`crate::rich_editor::renderer::block_renderer::md_span_text_format`] shim (which itself delegates to
//!    the editor's `text_format_for_run`). NOTHING here re-declares a heading scale, quote-bar width, code
//!    frame, or table stroke — keeping ONE look for wiki pages, reading mode, and the editor (RISK-1 / MC-1
//!    / AC5).
//!
//! ## Best-effort, panic-free contract (RISK-3 / MC-3 / AC3)
//!
//! Wiki pages are USER-authored, so the source can be malformed: an unterminated code fence, a table with
//! ragged column counts, a heading with no text, pathologically deep nesting. Parse + render are
//! best-effort and MUST NOT panic: heading levels are clamped to `1..=6`, every table row/cell access is
//! bounds-checked, and any inline run left over when the stream ends is folded into a trailing
//! [`MdBlock::Paragraph`] rather than dropped.
//!
//! ## Theme + links
//!
//! Every color comes from the shared [`crate::theme::HsPalette`] (no `Color32` literal). Link spans render
//! via [`egui::Ui::hyperlink_to`] so they are clickable and inherit egui's `Link` AccessKit role
//! automatically (the contract's link rule).

pub use handshake_rich_editor_markdown::{parse_markdown, MdBlock, MdSpan};

use crate::rich_editor::renderer::block_renderer::{md_span_text_format, MdSpanStyle};
use crate::rich_editor::renderer::line_layout::{
    bold_family_available, BASE_FONT_SIZE, BLOCKQUOTE_BAR_WIDTH_PTS, BLOCKQUOTE_INDENT_PTS,
    BLOCK_GAP_PTS, CODE_PADDING_PTS, HEADING_SCALE, LIST_INDENT_PTS,
};
use crate::theme::HsPalette;

/// The styling flags of a span; the link address itself is not part of them.
fn span_style(span: &MdSpan) -> MdSpanStyle {
    MdSpanStyle {
        bold: span.bold,
        italic: span.italic,
        code: span.code,
        strikethrough: span.strikethrough,
        link: span.link.is_some(),
    }
}

/// The font size (points) for a heading of `level` (1..=6), REUSING the MT-012 [`HEADING_SCALE`] table.
/// `line_layout::HEADING_SCALE` only defines h1..h3 explicitly (its values 1.8 / 1.5 / 1.25); h4..h6 step
/// down to 1.1 / 1.0 / 1.0 — extending, not re-declaring, the editor's table (the first three levels read
/// straight from `HEADING_SCALE`, so the shared look is preserved — AC5).
fn heading_size(level: u8) -> f32 {
    let scale = match level {
        1 => HEADING_SCALE[0],
        2 => HEADING_SCALE[1],
        3 => HEADING_SCALE[2],
        4 => 1.1,
        _ => 1.0,
    };
    BASE_FONT_SIZE * scale
}

/// Paint a parsed [`MdBlock`] sequence into `ui`, REUSING the MT-012 look (see module docs). Best-effort
/// and panic-free for any block shape (RISK-3 / MC-3). `palette` supplies every color (no `Color32`
/// literal). Links render via [`egui::Ui::hyperlink_to`] (clickable + egui `Link` AccessKit role).
pub fn render_blocks(ui: &mut egui::Ui, blocks: &[MdBlock]) {
    let palette = active_palette(ui);
    let bold_available = bold_family_available(ui.ctx());
    for block in blocks {
        render_block(ui, block, &palette, bold_available);
        ui.add_space(BLOCK_GAP_PTS);
    }
}

/// Resolve the active [`HsPalette`] from egui's current visuals so colors track the live theme without
/// threading a palette argument (matches the reading-mode precedent). The editor host seeds egui's
/// Visuals from the active `HsTheme`, so dark visuals -> the dark palette and vice versa.
fn active_palette(ui: &egui::Ui) -> HsPalette {
    if ui.visuals().dark_mode {
        HsPalette::dark()
    } else {
        HsPalette::light()
    }
}

/// Paint a single block.
fn render_block(ui: &mut egui::Ui, block: &MdBlock, palette: &HsPalette, bold_available: bool) {
    match block {
        MdBlock::Heading { level, spans } => {
            let size = heading_size(*level);
            // A heading is bold by convention (matches the editor's heading weight); fold the bold flag
            // into every span so the heading reads heavier than body text.
            render_span_line(
                ui,
                spans,
                size,
                palette,
                bold_available,
                /*force_bold=*/ true,
            );
        }
        MdBlock::Paragraph { spans } => {
            render_span_line(ui, spans, BASE_FONT_SIZE, palette, bold_available, false);
        }
        MdBlock::BulletList { items } => {
            render_list(ui, items, None, palette, bold_available);
        }
        MdBlock::OrderedList { start, items } => {
            render_list(ui, items, Some(*start), palette, bold_available);
        }
        MdBlock::Quote { children } => {
            render_quote(ui, children, palette, bold_available);
        }
        MdBlock::CodeBlock { lang, code } => {
            render_code_block(ui, lang.as_deref(), code, palette);
        }
        MdBlock::Table { headers, rows } => {
            render_table(ui, headers, rows, palette, bold_available);
        }
        MdBlock::Rule => {
            ui.separator();
        }
    }
}

/// Render one line of inline spans at `size`, wrapping. Each span is appended to a single horizontal,
/// wrapping run so bold/italic/code/strikethrough mix inline; link spans break out to
/// [`egui::Ui::hyperlink_to`] so they stay clickable.
fn render_span_line(
    ui: &mut egui::Ui,
    spans: &[MdSpan],
    size: f32,
    palette: &HsPalette,
    bold_available: bool,
    force_bold: bool,
) {
    // An empty heading/paragraph (RISK-3: "a heading with no text") still consumes a line so layout stays
    // sane; render a zero-width space label rather than nothing.
    if spans.is_empty() {
        ui.label(egui::RichText::new(" ").size(size));
        return;
    }
    ui.horizontal_wrapped(|ui| {
        // Tighten inter-span spacing so adjacent runs read as one line of prose.
        ui.spacing_mut().item_spacing.x = 0.0;
        for span in spans {
            if let Some(href) = &span.link {
                // Links are clickable + inherit egui's Link AccessKit role (the contract rule). Style the
                // label text via the shared shim so the link color/underline matches the editor.
                let mut style = span_style(span);
                if force_bold {
                    style.bold = true;
                }
                let fmt = md_span_text_format(style, size, palette, bold_available);
                let rich = rich_text_from_format(&span.text, &fmt);
                ui.hyperlink_to(rich, href);
            } else {
                let mut style = span_style(span);
                if force_bold {
                    style.bold = true;
                }
                let fmt = md_span_text_format(style, size, palette, bold_available);
                ui.label(rich_text_from_format(&span.text, &fmt));
            }
        }
    });
}

/// Build an [`egui::RichText`] from the editor's [`egui::text::TextFormat`] (the shim output) so the same
/// font family / size / color / italic-skew / underline / strikethrough the WYSIWYG editor uses are
/// applied here. Keeps ONE styling source (AC5).
fn rich_text_from_format(text: &str, fmt: &egui::text::TextFormat) -> egui::RichText {
    let mut rich = egui::RichText::new(text)
        .font(fmt.font_id.clone())
        .color(fmt.color);
    if fmt.italics {
        rich = rich.italics();
    }
    if fmt.underline != egui::Stroke::NONE {
        rich = rich.underline();
    }
    if fmt.strikethrough != egui::Stroke::NONE {
        rich = rich.strikethrough();
    }
    rich
}

/// Render a list: a `•` prefix (bullet) or `N.` prefix (ordered), each item indented by [`LIST_INDENT_PTS`]
/// (the MT-012 list indent), with item children rendered recursively (so a nested list-in-item folds).
fn render_list(
    ui: &mut egui::Ui,
    items: &[Vec<MdBlock>],
    ordered_start: Option<u64>,
    palette: &HsPalette,
    bold_available: bool,
) {
    let mut number = ordered_start.unwrap_or(1);
    for item in items {
        ui.horizontal_top(|ui| {
            ui.add_space(LIST_INDENT_PTS * 0.25);
            let prefix = match ordered_start {
                Some(_) => format!("{number}."),
                None => "\u{2022}".to_string(), // bullet •
            };
            ui.label(
                egui::RichText::new(prefix)
                    .size(BASE_FONT_SIZE)
                    .color(palette.text_subtle),
            );
            ui.add_space(4.0);
            // The item body is its own block sequence; render it in an indented vertical group so nested
            // lists/quotes inside the item fold correctly (RISK-2 nesting).
            ui.vertical(|ui| {
                for child in item {
                    render_block(ui, child, palette, bold_available);
                }
            });
        });
        number = number.saturating_add(1);
    }
}

/// Render a blockquote: a [`BLOCKQUOTE_BAR_WIDTH_PTS`]-wide accent left bar + child blocks indented by
/// [`BLOCKQUOTE_INDENT_PTS`] (the exact MT-012 quote chrome). Children render recursively so a nested
/// quote / list inside the quote folds.
fn render_quote(
    ui: &mut egui::Ui,
    children: &[MdBlock],
    palette: &HsPalette,
    bold_available: bool,
) {
    ui.horizontal_top(|ui| {
        // The 3px accent left bar (BLOCKQUOTE_BAR_WIDTH_PTS): draw a thin filled rect spanning the quote.
        let (rect, _resp) = ui.allocate_exact_size(
            egui::vec2(BLOCKQUOTE_BAR_WIDTH_PTS, 1.0),
            egui::Sense::hover(),
        );
        // Defer the bar paint until we know the content height: paint a full-height bar by capturing the
        // group's rect. egui paints children first, so draw the bar over the group's min rect afterward.
        let bar_x = rect.min.x;
        ui.add_space(BLOCKQUOTE_INDENT_PTS - BLOCKQUOTE_BAR_WIDTH_PTS);
        let inner = ui.vertical(|ui| {
            for child in children {
                render_block(ui, child, palette, bold_available);
            }
        });
        let bar_rect = egui::Rect::from_min_max(
            egui::pos2(bar_x, inner.response.rect.min.y),
            egui::pos2(bar_x + BLOCKQUOTE_BAR_WIDTH_PTS, inner.response.rect.max.y),
        );
        ui.painter().rect_filled(bar_rect, 0.0, palette.accent);
    });
}

/// Render a fenced/indented code block: a rounded [`egui::Frame`] filled with the theme code background,
/// padded by [`CODE_PADDING_PTS`] (the MT-012 code-frame chrome), with monospace verbatim code.
fn render_code_block(ui: &mut egui::Ui, lang: Option<&str>, code: &str, palette: &HsPalette) {
    let pad = CODE_PADDING_PTS as i8;
    egui::Frame::new()
        .fill(palette.surface)
        .stroke(egui::Stroke::new(1.0_f32, palette.border))
        .inner_margin(egui::Margin::same(pad))
        .corner_radius(6.0)
        .show(ui, |ui| {
            // A trailing newline from the fence is trimmed so the frame does not show an empty last line.
            let body = code.strip_suffix('\n').unwrap_or(code);
            if let Some(lang) = lang {
                if !lang.is_empty() {
                    ui.label(
                        egui::RichText::new(lang)
                            .monospace()
                            .size(BASE_FONT_SIZE * 0.85)
                            .color(palette.text_subtle),
                    );
                }
            }
            ui.label(
                egui::RichText::new(body)
                    .monospace()
                    .size(BASE_FONT_SIZE)
                    .color(palette.text_subtle),
            );
        });
}

/// Render a GFM table: header cells in bold + body rows, every cell border stroked via
/// [`egui::Painter::rect_stroke`] and clipped to its bounds (the MT-012 table chrome — a long cell never
/// overflows its neighbor). Column count is the MAX cell count across header + rows; a ragged row's
/// missing cells render empty (RISK-3 bounds-checked: never index past a row's cells).
fn render_table(
    ui: &mut egui::Ui,
    headers: &[Vec<MdSpan>],
    rows: &[Vec<Vec<MdSpan>>],
    palette: &HsPalette,
    bold_available: bool,
) {
    let cols = headers
        .len()
        .max(rows.iter().map(|r| r.len()).max().unwrap_or(0))
        .max(1);
    let avail_w = ui.available_width().max(1.0);
    let col_w = (avail_w / cols as f32).max(1.0);
    let row_h = BASE_FONT_SIZE + 10.0;

    // Allocate the whole table area, then paint cell borders + clipped content with the painter (the
    // MT-012 painter table path) so a long cell cannot overflow its neighbor (RISK-3 / MC-006 parity).
    let total_rows = if headers.is_empty() {
        rows.len()
    } else {
        rows.len() + 1
    };
    let total_h = row_h * total_rows as f32;
    let (rect, _resp) = ui.allocate_exact_size(
        egui::vec2(avail_w, total_h.max(row_h)),
        egui::Sense::hover(),
    );
    let painter = ui.painter();

    let mut y = rect.min.y;
    // Header row (bold).
    if !headers.is_empty() {
        paint_table_row(
            painter,
            headers,
            rect.min.x,
            y,
            col_w,
            row_h,
            cols,
            palette,
            bold_available,
            true,
        );
        y += row_h;
    }
    for row in rows {
        paint_table_row(
            painter,
            row,
            rect.min.x,
            y,
            col_w,
            row_h,
            cols,
            palette,
            bold_available,
            false,
        );
        y += row_h;
    }
}

/// Paint one table row of `cols` cells starting at `(x0, y)`. Each cell gets a stroked border and its
/// inline spans painted as a single clipped galley (RISK-3: a `cell_idx` past the row's cell count renders
/// an empty cell rather than panicking).
#[allow(clippy::too_many_arguments)]
fn paint_table_row(
    painter: &egui::Painter,
    cells: &[Vec<MdSpan>],
    x0: f32,
    y: f32,
    col_w: f32,
    row_h: f32,
    cols: usize,
    palette: &HsPalette,
    bold_available: bool,
    header: bool,
) {
    for c in 0..cols {
        let x = x0 + c as f32 * col_w;
        let cell_rect = egui::Rect::from_min_size(egui::pos2(x, y), egui::vec2(col_w, row_h));
        painter.rect_stroke(
            cell_rect,
            0.0,
            egui::Stroke::new(1.0_f32, palette.border),
            egui::StrokeKind::Inside,
        );
        // Bounds-checked cell access: a ragged row with fewer cells than `cols` paints an empty cell.
        let Some(spans) = cells.get(c) else { continue };
        // Build a single layout job for the cell's spans, clipped to the cell rect (no overflow).
        let cell_painter = painter.with_clip_rect(cell_rect);
        let mut job = egui::text::LayoutJob::default();
        job.wrap.max_width = (col_w - 6.0).max(1.0);
        for span in spans {
            let mut style = span_style(span);
            if header {
                style.bold = true;
            }
            let fmt = md_span_text_format(style, BASE_FONT_SIZE, palette, bold_available);
            job.append(&span.text, 0.0, fmt);
        }
        if job.sections.is_empty() {
            // An empty cell still lays out one (empty) section so the row height is consistent.
            let fmt = md_span_text_format(
                MdSpanStyle::default(),
                BASE_FONT_SIZE,
                palette,
                bold_available,
            );
            job.append("", 0.0, fmt);
        }
        let galley = cell_painter.layout_job(job);
        cell_painter.galley(egui::pos2(x + 3.0, y + 4.0), galley, palette.text);
    }
}
