//! Styled-line layout for the WYSIWYG renderer (WP-KERNEL-012 MT-012).
//!
//! ## Engine decision (contract RENDERING ENGINE RECONCILIATION + verified egui-0.33 fact)
//!
//! The MT contract's scope summary first describes a `cosmic-text` glyph-shaping path,
//! but its own `implementation_notes` (KERNEL_BUILDER gate 2026-06-22 + research
//! wf_ffa74d6d) OVERRIDE that: "PREFER egui LayoutJob + epaint Galley as the
//! rendering+caret engine over cosmic-text … Use cosmic-text ONLY if the mandatory
//! vertical-slice spike proves egui LayoutJob insufficient." A vertical-slice
//! implementation on `egui::text::LayoutJob` + [`epaint::Galley`] renders multi-run
//! styled text (bold/italic/code per [`TextLeaf`] mark set) in ONE galley and gives
//! NATIVE caret pixel hit-testing via [`Galley::pos_from_cursor`] /
//! [`Galley::cursor_from_pos`] — so cosmic-text is NOT used and is NOT added as a
//! dependency (it would also be a brand-new dependency family). This de-risks the
//! research's #1 hardest gap (no hand-rolled glyph-advance caret).
//!
//! ## Italic: native epaint skew, NOT a bundled font (verified deviation from the
//! contract's stale ITALIC NOTE)
//!
//! The contract's ITALIC NOTE says "egui does NOT synthesize italic" and asks to bundle
//! `Inter-Italic`. That is STALE for egui/epaint 0.33: `epaint-0.33.3`
//! `text/text_layout.rs:868` applies a real `0.25` horizontal skew when
//! `TextFormat.italics == true`, i.e. epaint DOES synthesize a visible italic. Verified
//! by reading the locked epaint source. No `Inter-Italic.ttf` exists on disk and
//! fetching one is a network-blocked path, so this MT uses the field-correct
//! `TextFormat.italics` flag (a genuine skewed glyph) instead of fabricating a font
//! asset. Bold uses the REAL bundled `Inter-Bold` family (`app::INTER_BOLD_FAMILY`);
//! bold+italic combines the bold family with the skew. This is documented as a
//! deviation in the handoff so a validator can re-verify the epaint behavior.

use egui::text::{LayoutJob, TextFormat};
use egui::{FontFamily, FontId, Stroke};

use crate::rich_editor::document_model::node::{BlockNode, Child, Mark};
use crate::theme::HsPalette;

/// The named font family for the bold Inter face registered by the WP-011 shell
/// (`app::INTER_BOLD_FAMILY` = `"Inter-Bold"`). Re-declared here as a `&str` so the
/// renderer does not depend on the `bundled-fonts` cfg gate: when the bold family is
/// NOT registered (e.g. `--no-default-features`), epaint falls back to the default
/// proportional face for that section, so bold text still renders (just not in the
/// bold face) rather than panicking. The default-features build (the shipped binary)
/// always has it.
pub const BOLD_FAMILY_NAME: &str = "Inter-Bold";

/// Inline code uses egui's built-in Monospace family (always present — eframe's
/// `default_fonts` registers it), so a code mark renders in a monospace face without a
/// new bundled asset.
const CODE_FAMILY: FontFamily = FontFamily::Monospace;

/// The base proportional font size (logical points) for body paragraph text. Heading
/// scale factors multiply this. Matches the shell's default body text size.
pub const BASE_FONT_SIZE: f32 = 15.0;

/// Clamp a live rich-editor font size to the same operator-facing range the code editor uses.
pub fn resolved_base_font_size(size: f32) -> f32 {
    size.clamp(6.0, 48.0)
}

/// Heading scale factors for levels 1..=3 (contract step 2: h1=1.8, h2=1.5, h3=1.25).
/// Indexed by `level - 1`. A level outside 1..=3 is already clamped by
/// [`crate::rich_editor::document_model::node::HeadingLevel`], so this never indexes
/// out of range.
pub const HEADING_SCALE: [f32; 3] = [1.8, 1.5, 1.25];

/// Vertical gap (points) painted after each top-level block so blocks do not touch.
pub const BLOCK_GAP_PTS: f32 = 6.0;

/// Blockquote left-bar width (points) — the contract's "3 px left bar".
pub const BLOCKQUOTE_BAR_WIDTH_PTS: f32 = 3.0;

/// Blockquote content indent (points) — the contract's "indent 16 px".
pub const BLOCKQUOTE_INDENT_PTS: f32 = 16.0;

/// Code-block inner padding (points) on every side of the monospace content.
pub const CODE_PADDING_PTS: f32 = 8.0;

/// List-item content indent (points): the bullet/number prefix sits left of this.
pub const LIST_INDENT_PTS: f32 = 20.0;

/// Convert logical egui POINTS to physical PIXELS through the active context scale
/// (red-team RISK-1 control: a SINGLE conversion helper, unit-tested at
/// `pixels_per_point = 2.0`). egui's own painter works in points, so the renderer
/// stays in points for all paint/caret math and only uses this where a pixel value is
/// genuinely required (e.g. a device-pixel-snapped caret width). Keeping the one helper
/// means there is exactly one place a high-DPI mismatch could live.
pub fn pts_to_px(pts: f32, ctx: &egui::Context) -> f32 {
    pts * ctx.pixels_per_point()
}

/// The resolved per-block text style inputs the layout builder needs. Derived once per
/// block from its [`BlockNode::kind`] so heading scale / code-block monospace are
/// applied uniformly to the whole block.
#[derive(Clone, Copy, Debug)]
pub struct BlockTextStyle {
    /// The font size (points) for this block's body text (base size * heading scale, or
    /// base size for a paragraph). A code block uses the base size in monospace.
    pub size: f32,
    /// Force every run into the monospace family (true only for a `code_block`), so a
    /// stray mark inside a code block can never escape the monospace face.
    pub force_monospace: bool,
}

impl BlockTextStyle {
    /// Body paragraph style (base size, proportional).
    pub fn body() -> Self {
        Self::body_with_base(BASE_FONT_SIZE)
    }

    /// Body paragraph style for a live editor base size.
    pub fn body_with_base(base_font_size: f32) -> Self {
        Self {
            size: resolved_base_font_size(base_font_size),
            force_monospace: false,
        }
    }

    /// Heading style: base size scaled by the level factor.
    pub fn heading(level: u8) -> Self {
        Self::heading_with_base(level, BASE_FONT_SIZE)
    }

    /// Heading style for a live editor base size.
    pub fn heading_with_base(level: u8, base_font_size: f32) -> Self {
        let idx = (level.clamp(1, 3) - 1) as usize;
        Self {
            size: resolved_base_font_size(base_font_size) * HEADING_SCALE[idx],
            force_monospace: false,
        }
    }

    /// Code-block style: base size, monospace forced.
    pub fn code_block() -> Self {
        Self::code_block_with_base(BASE_FONT_SIZE)
    }

    /// Code-block style for a live editor base size.
    pub fn code_block_with_base(base_font_size: f32) -> Self {
        Self {
            size: resolved_base_font_size(base_font_size),
            force_monospace: true,
        }
    }
}

/// Build the [`TextFormat`] for one inline run given its marks, the block style, the
/// theme palette, and whether the bold Inter family is bound in the active context.
/// Resolves color, font family (bold/code), italic skew, underline, and strike-through
/// from the marks. All colors come from the theme palette ([`HsPalette`]) — NEVER a
/// hardcoded hex (CONTROL-4 reuse of the theme layer).
///
/// `bold_available` MUST be true only when `FontFamily::Name("Inter-Bold")` is actually
/// bound (the WP-011 shell binds it via `app::install_fonts`; a bare context without the
/// shell fonts does NOT). When it is false, a bold run degrades to the proportional
/// family rather than requesting an unbound family — epaint PANICS on an unbound named
/// family, so this guard makes the renderer panic-proof when mounted before fonts load.
pub fn text_format_for_run(
    marks: &[Mark],
    style: BlockTextStyle,
    palette: &HsPalette,
    bold_available: bool,
) -> TextFormat {
    let has = |probe: &Mark| marks.iter().any(|m| m.same_type(probe));
    let bold = has(&Mark::Bold);
    let italic = has(&Mark::Italic);
    let code = has(&Mark::Code);
    let underline = has(&Mark::Underline);
    let strike = has(&Mark::Strike);
    let is_link = marks.iter().any(|m| matches!(m, Mark::Link { .. }));

    // Family precedence: a code mark (or a code_block) forces monospace; else a bold
    // mark selects the bold Inter family WHEN it is bound; else the default proportional
    // family. The `bold_available` guard prevents an unbound-family panic (RISK control).
    let family = if code || style.force_monospace {
        CODE_FAMILY
    } else if bold && bold_available {
        FontFamily::Name(BOLD_FAMILY_NAME.into())
    } else {
        FontFamily::Proportional
    };

    // Color: a link reads in the accent color (matching the React link styling); inline
    // code reads in the subtle text color over its tinted background; everything else is
    // the primary text color. All theme tokens.
    let color = if is_link {
        palette.accent
    } else if code {
        palette.text_subtle
    } else {
        palette.text
    };

    let underline_stroke = if underline || is_link {
        // Links are underlined too (the React link affordance); a 1px line in the run
        // color reads as the standard underline.
        Stroke::new(1.0_f32, color)
    } else {
        Stroke::NONE
    };
    let strike_stroke = if strike {
        Stroke::new(1.0_f32, color)
    } else {
        Stroke::NONE
    };

    TextFormat {
        font_id: FontId::new(style.size, family),
        color,
        // epaint 0.33 synthesizes a real italic via a 0.25 skew (verified in
        // text_layout.rs:868); a code run is never italicized (monospace code stays
        // upright like every editor).
        italics: italic && !code,
        underline: underline_stroke,
        strikethrough: strike_stroke,
        ..Default::default()
    }
}

/// A built layout job for one block plus the flat plain text it covers, so the caret
/// layer can map a per-block CHAR offset to a [`epaint::text::cursor::CCursor`] index
/// and then to a pixel rect via the galley.
///
/// `plain_text` is the concatenation of every inline child's contributed text in the
/// SAME order the job appends sections, so a char offset into `plain_text` is exactly
/// the `CCursor.index` for the galley. An `hsLink` inline atom contributes its CHIP
/// label (`inline_view::chip_label` — the MT-068 glyph-overlap fix: the layout reserves
/// the chip's true text, decorations included) so it occupies the chip's real span; the
/// model's "atom = size 1" rule is intentionally NOT applied to the laid-out text. The
/// caret layer treats text-leaf offsets only, which is the MT-012 vertical-slice scope
/// (wikilink caret interplay is MT-015).
pub struct BlockLayout {
    /// The styled job to hand to `painter.layout_job` / `ui.fonts(|f| f.layout_job(..))`.
    pub job: LayoutJob,
    /// The flat plain text the job renders, char-for-char aligned with the galley's
    /// CCursor indices.
    pub plain_text: String,
}

/// How an `hsLink` atom's laid-out label run is painted (WP-KERNEL-012 MT-068 chip
/// glyph-overlap fix). The laid-out TEXT is `chip_label` in BOTH modes (one span
/// authority — chip rects, find/replace cursors, and caret rows all agree); only the
/// glyph COLOR differs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AtomPaint {
    /// Paint the atom's label glyphs normally (nested list/quote/code/table content —
    /// contexts with NO chip overlay, where a transparent run would make the atom
    /// invisible).
    Visible,
    /// Reserve the layout space but paint the run transparent: the chip painter
    /// (`paint_one_wikilink_chip`) draws the only visible pill + label over the exact
    /// span, so the underlying glyphs can never double up around the chip.
    ChipCovered,
}

/// Build a [`BlockLayout`] for an inline-content block (`paragraph`, `heading`,
/// `code_block`). Iterates the block's inline children, appending one [`LayoutJob`]
/// section per text run (with its mark-derived [`TextFormat`]) and the CHIP label
/// (`inline_view::chip_label`) for each `hsLink` atom. `wrap_width` bounds the line
/// wrap (the available content width in points); `0.0` disables wrapping. Atom runs
/// paint visibly ([`AtomPaint::Visible`]); the chip-covered paint path uses
/// [`layout_block_atoms`].
///
/// Empty-block control (red-team RISK-5 / RISK empty TextLeaf): a block with no inline
/// children, or whose only child is a zero-length text leaf, still produces a job
/// containing a single empty section so the galley has one row of the correct height
/// and the caret has a position to sit at — layout never panics on a 0-length rope (the
/// epaint layouter handles "" by producing an empty row; we additionally guarantee at
/// least one section so the row height is the block's font size).
pub fn layout_block(
    block: &BlockNode,
    palette: &HsPalette,
    wrap_width: f32,
    bold_available: bool,
) -> BlockLayout {
    layout_block_with_base(block, palette, wrap_width, bold_available, BASE_FONT_SIZE)
}

pub fn layout_block_with_base(
    block: &BlockNode,
    palette: &HsPalette,
    wrap_width: f32,
    bold_available: bool,
    base_font_size: f32,
) -> BlockLayout {
    layout_block_atoms_with_base(
        block,
        palette,
        wrap_width,
        bold_available,
        AtomPaint::Visible,
        base_font_size,
    )
}

/// [`layout_block`] with an explicit [`AtomPaint`] mode (MT-068): the top-level
/// paragraph/heading paint path passes [`AtomPaint::ChipCovered`] so the chip overlay is
/// the ONLY visible rendering of an `hsLink` atom; every other caller (nested contexts,
/// span math, plain-text derivation) keeps [`AtomPaint::Visible`] via [`layout_block`].
/// Metrics are IDENTICAL between modes (color does not affect layout).
pub fn layout_block_atoms(
    block: &BlockNode,
    palette: &HsPalette,
    wrap_width: f32,
    bold_available: bool,
    atom_paint: AtomPaint,
) -> BlockLayout {
    layout_block_atoms_with_base(
        block,
        palette,
        wrap_width,
        bold_available,
        atom_paint,
        BASE_FONT_SIZE,
    )
}

pub fn layout_block_atoms_with_base(
    block: &BlockNode,
    palette: &HsPalette,
    wrap_width: f32,
    bold_available: bool,
    atom_paint: AtomPaint,
    base_font_size: f32,
) -> BlockLayout {
    let style = block_style_with_base(block, base_font_size);
    let mut job = LayoutJob::default();
    job.wrap.max_width = wrap_width;
    let mut plain = String::new();

    for child in &block.children {
        match child {
            Child::Text(leaf) => {
                let text = leaf.text.to_string();
                let fmt = text_format_for_run(&leaf.marks, style, palette, bold_available);
                job.append(&text, 0.0, fmt);
                plain.push_str(&text);
            }
            Child::HsLink(link) => {
                // WP-KERNEL-012 MT-068 (chip glyph-overlap fix): lay out EXACTLY the text the chip
                // painter shows (`chip_label` — including the `? `/`(unresolved)`/code/locus glyph
                // decorations), so the atom CONSUMES the chip's true layout space and the chip rect
                // covers the whole span. Before this, the galley laid out `label`/`refKind:refValue`
                // while the chip span/label math used `chip_label`, so the two glyph runs doubled up
                // and stuck out around the pill (the Wave-B audit's garbled-chip defect).
                //
                // In [`AtomPaint::ChipCovered`] contexts (top-level paragraphs/headings, where
                // `paint_one_wikilink_chip` overlays the pill) the run is painted TRANSPARENT: the
                // layout reserves the space (wrapping, caret rows, chip-span hit tests all see it)
                // while the ONLY visible glyphs are the chip's own. `Color32::TRANSPARENT` is
                // structural ("paint nothing"), not a theme-color literal — the visible chip colors
                // stay theme tokens in `chip_colors`. In [`AtomPaint::Visible`] contexts (nested
                // list/quote/code/table content, which has NO chip overlay) the label paints
                // normally in the link style so the atom never becomes invisible.
                let label = crate::rich_editor::wikilinks::inline_view::chip_label(link);
                let mut fmt = text_format_for_run(
                    &[Mark::Link {
                        href: String::new(),
                    }],
                    style,
                    palette,
                    bold_available,
                );
                if atom_paint == AtomPaint::ChipCovered {
                    fmt.color = egui::Color32::TRANSPARENT;
                }
                job.append(&label, 0.0, fmt);
                plain.push_str(&label);
            }
            Child::Transclusion(t) => {
                // A loomTransclusion inline atom that is NOT a standalone embed block (e.g. mixed
                // into a paragraph) shows a short reference label in the subtle/link style so it is
                // visible in the inline flow. A STANDALONE transclusion block is routed to the
                // interactive transclusion_view by the renderer (the embed-dispatch seam), exactly
                // like a media embed; this inline fallback keeps a mixed-paragraph transclusion
                // visible rather than dropping it.
                let label = transclusion_label(t);
                let fmt = text_format_for_run(
                    &[Mark::Link {
                        href: String::new(),
                    }],
                    style,
                    palette,
                    bold_available,
                );
                job.append(&label, 0.0, fmt);
                plain.push_str(&label);
            }
            Child::Block(_) => {
                // An inline-content block holds no block children (schema-enforced); a
                // stray block child is ignored here rather than panicking. Structural
                // block rendering is the caller's job (block_renderer recurses).
            }
        }
    }

    // Empty-block guarantee: ensure at least one (possibly empty) section so the galley
    // produces a row of the block's font height and the caret has somewhere to sit.
    if job.sections.is_empty() {
        let fmt = text_format_for_run(&[], style, palette, bold_available);
        job.append("", 0.0, fmt);
    }

    BlockLayout {
        job,
        plain_text: plain,
    }
}

fn transclusion_label(node: &crate::rich_editor::document_model::node::TransclusionNode) -> String {
    format!("⟢ {}", node.ref_value)
}

/// How many glyphs the layouts above give each inline child, next to the caret offsets it counts for in
/// the document.
pub(super) fn inline_spans(
    block: &BlockNode,
) -> Vec<crate::rich_editor::layout_requests::InlineSpan> {
    use crate::rich_editor::layout_requests::InlineSpan;
    block
        .children
        .iter()
        .filter_map(|child| {
            let glyphs = match child {
                Child::Text(leaf) => leaf.text.len_chars(),
                Child::HsLink(link) => {
                    crate::rich_editor::wikilinks::inline_view::chip_label(link).chars().count()
                }
                Child::Transclusion(node) => transclusion_label(node).chars().count(),
                Child::Block(_) => return None,
            };
            Some(InlineSpan { glyphs, offsets: child.char_len() })
        })
        .collect()
}

/// True when the bold Inter family (`FontFamily::Name("Inter-Bold")`) is actually bound in
/// the active context. The renderer queries this ONCE per frame and threads it into
/// [`layout_block`] so a bold run never requests an unbound family (which epaint would
/// panic on). The WP-011 shell binds it at startup via `app::install_fonts`.
pub fn bold_family_available(ctx: &egui::Context) -> bool {
    let target = FontFamily::Name(BOLD_FAMILY_NAME.into());
    ctx.fonts(|f| f.families().into_iter().any(|fam| fam == target))
}

/// Resolve the per-block [`BlockTextStyle`] from a block's kind. Paragraph/other inline
/// blocks use the body style; a heading uses its level scale; a code block forces
/// monospace.
pub fn block_style(block: &BlockNode) -> BlockTextStyle {
    block_style_with_base(block, BASE_FONT_SIZE)
}

/// Resolve the per-block [`BlockTextStyle`] from a live editor base font size.
pub fn block_style_with_base(block: &BlockNode, base_font_size: f32) -> BlockTextStyle {
    use crate::rich_editor::document_model::node::NodeKind;
    match block.kind {
        NodeKind::Heading(level) => BlockTextStyle::heading_with_base(level.get(), base_font_size),
        NodeKind::CodeBlock => BlockTextStyle::code_block_with_base(base_font_size),
        _ => BlockTextStyle::body_with_base(base_font_size),
    }
}

// ── WP-KERNEL-012 MT-077 (E13): CJK line-breaking ──────────────────────────────────────────────────
//
// CJK WRAP MECHANISM (verified — the MT-077 RISK-2 "verify egui Galley wrap FIRST" steer):
//
// The rich editor wraps via egui's `LayoutJob` -> `Galley` (this module builds the job; the renderer
// calls `painter.layout_job`). egui's `epaint::Galley` does its OWN line-breaking and ALREADY wraps CJK
// natively. Verified by reading the locked source `epaint-0.33.3/src/text/text_layout.rs`
// (`RowBreakCandidates::add`) + `epaint-0.33.3/src/text/font.rs`:
//   - `is_cjk(c)` = ideographs (U+4E00..=U+9FFF, ext-A) + Hiragana + Katakana → each is a break
//     candidate, so a spaceless Han/Kana paragraph WRAPS to multiple rows within the wrap width with the
//     MT-075 bundled NotoSansSC font. This is the AC1 base case — NO break-table is needed for it.
//   - `is_cjk_break_allowed(next)` encodes KINSOKU: it FORBIDS a break before a closing
//     bracket/punctuation (`）」』】、。` …), exactly the AC2 "no break BEFORE a closing bracket/period"
//     rule. So the common kinsoku case is correct in egui.
//
// The GAPS egui misses (and where the shared `text_intl::linebreak` UAX#14 table SUPPLEMENTS it):
//   1. Korean Hangul — egui has an explicit `TODO: Add support for Korean Hangul`, so a long Hangul run
//      does NOT wrap. [`is_hangul_break_supplement_needed`] detects a Hangul-bearing paragraph so a
//      renderer can opt into the supplemental break opportunities from `text_intl::break_opportunities`.
//   2. "No break AFTER an opening bracket" — egui forbids breaking before a closing bracket but not
//      after an opening one; `text_intl::linebreak` carries that UAX#14 rule.
//
// HONEST SCOPE: the rich editor relies on egui's native Galley wrap for the proven AC1/AC2 CJK (Han +
// Kana) path (the screenshot is a Chinese paragraph). The `text_intl::linebreak` module is the UAX#14
// authority for the Hangul + opening-bracket gaps, exposed for renderer use; the helper below lets a
// renderer cheaply decide when egui's native wrap is insufficient. Full RTL/bidi + Arabic/Indic shaping
// remains MT-078.

/// Whether `text` contains Korean Hangul, which egui's native Galley wrap does NOT treat as a CJK break
/// candidate (the `TODO: Add support for Korean Hangul` gap). A renderer that must wrap a long Hangul run
/// consults `text_intl::break_opportunities` for the UAX#14 break points egui omits; for Han/Kana/Latin
/// it can rely on egui's native wrap. Cheap O(n) scan; returns `false` for the common (non-Hangul) case
/// so the supplemental path is only taken when genuinely needed.
pub fn is_hangul_break_supplement_needed(text: &str) -> bool {
    text.chars().any(|c| {
        crate::text_intl::linebreak::break_class(c) == crate::text_intl::BreakClass::Hangul
    })
}

/// Lay out a single CJK/Latin paragraph string into a [`epaint::Galley`] at `wrap_width`, returning the
/// galley so a caller (a test or a renderer) can inspect its `.rows`. This is the headless AC1 proof
/// surface: it drives egui's REAL Galley wrapping (the same path the renderer uses) so a test can assert
/// a spaceless CJK run wider than `wrap_width` produces more than one visual row. Uses the proportional
/// family (which the MT-075 fallback chain backs with NotoSansSC) at [`BASE_FONT_SIZE`].
pub fn layout_paragraph_galley(
    ctx: &egui::Context,
    text: &str,
    wrap_width: f32,
    palette: &HsPalette,
) -> std::sync::Arc<egui::Galley> {
    let mut job = LayoutJob::default();
    job.wrap.max_width = wrap_width;
    job.append(
        text,
        0.0,
        TextFormat {
            font_id: FontId::new(BASE_FONT_SIZE, FontFamily::Proportional),
            color: palette.text,
            ..Default::default()
        },
    );
    ctx.fonts_mut(|f| f.layout_job(job))
}

// ── WP-KERNEL-012 MT-078 (E13): RTL + bidi-aware paragraph layout ─────────────────────────────────────
//
// egui's `LayoutJob` lays text out LTR and does NOT perform the Unicode Bidirectional Algorithm. The
// shared `text_intl::bidi` module (UAX#9) supplies the two pieces egui lacks:
//   1. base-direction detection (first-strong char) so an RTL paragraph is RIGHT-ALIGNED, and
//   2. logical→visual REORDERING so a mixed/RTL line displays in the correct visual order.
//
// HONEST SCOPE (the MT-078 Tier design): we reorder the line into VISUAL order and lay THAT out LTR with
// `halign = RIGHT` for an RTL base. This makes Hebrew (non-joining) correct end-to-end. Arabic/Indic
// glyphs are placed at the right visual position but remain UNSHAPED (egui does not run GSUB/GPOS) — that
// is the typed limitation `text_intl::bidi::shaping_limitation` surfaces; the renderer paints a visible
// note for it (block_renderer). The rope stays LOGICAL order; bidi is applied ONLY here at render time.

/// The result of laying out a single block's plain text with the MT-078 bidi pass applied: the styled job
/// (already reordered to visual order + right-aligned for RTL) plus the resolved base direction and any
/// typed shaping limitation the caller should surface visibly.
pub struct BidiBlockLayout {
    /// The styled job to paint. Its text is in VISUAL order and `halign` is RIGHT for an RTL base.
    pub job: LayoutJob,
    /// The plain text in LOGICAL order (for caret mapping — the model is always logical-order).
    pub logical_text: String,
    /// The resolved paragraph base direction (RTL ⇒ right-aligned).
    pub base: crate::text_intl::Direction,
    /// `Some` when the block contains Arabic/Indic content egui cannot shape (Tier-3 typed limitation),
    /// so the renderer paints the visible "shaping limited" note. `None` for LTR/CJK/Hebrew.
    pub shaping_limitation: Option<crate::text_intl::ShapingLimitation>,
}

/// Build a bidi-aware [`BidiBlockLayout`] for a paragraph/heading block's text (MT-078 AC1/AC2/AC3/AC5).
///
/// Concatenates the block's inline text (logical order), then:
///   1. resolves the base direction via [`crate::text_intl::base_direction`] (RTL ⇒ `halign = RIGHT`),
///   2. reorders the line into VISUAL order via [`crate::text_intl::reorder_line`] (no-op/identity for
///      pure-LTR text — AC6, so the existing LTR/CJK render is unchanged),
///   3. lays the VISUAL-order text out LTR (correct because the text is already visually reordered), and
///   4. records any Arabic/Indic typed shaping limitation for the renderer to surface visibly (AC5).
///
/// The single-format path (one [`TextFormat`] for the whole paragraph) is used because the bidi visual
/// string is a reordered character stream — per-run mark styling across a bidi boundary is a follow-on;
/// this MT's scope is correct RTL/bidi ORDER + alignment + the honest limitation, not mark interplay with
/// reordering. The caller still gets `logical_text` for caret mapping (the model stays logical-order).
pub fn layout_block_bidi(
    block: &BlockNode,
    palette: &HsPalette,
    wrap_width: f32,
    bold_available: bool,
) -> BidiBlockLayout {
    layout_block_bidi_with_base(block, palette, wrap_width, bold_available, BASE_FONT_SIZE)
}

pub fn layout_block_bidi_with_base(
    block: &BlockNode,
    palette: &HsPalette,
    wrap_width: f32,
    bold_available: bool,
    base_font_size: f32,
) -> BidiBlockLayout {
    // Reuse the existing plain-text concatenation by building the standard layout first (it gives us the
    // logical plain text in the exact order the model holds it).
    let logical =
        layout_block_with_base(block, palette, wrap_width, bold_available, base_font_size)
            .plain_text;
    let style = block_style_with_base(block, base_font_size);

    let reordered = crate::text_intl::reorder_line(&logical);
    let shaping_limitation = crate::text_intl::shaping_limitation(&logical);

    let mut job = LayoutJob::default();
    job.wrap.max_width = wrap_width;
    // RTL base ⇒ right-align the paragraph (AC1). LTR base keeps the default left alignment (unchanged).
    job.halign = if reordered.base.is_rtl() {
        egui::Align::RIGHT
    } else {
        egui::Align::LEFT
    };
    let fmt = text_format_for_run(&[], style, palette, bold_available);
    // Lay out the VISUAL-order text (already reordered). For a pure-LTR line this equals the logical text
    // (identity — AC6), so the LTR render is byte-for-byte unchanged.
    job.append(&reordered.visual_text, 0.0, fmt);
    if job.sections.is_empty() {
        let fmt2 = text_format_for_run(&[], style, palette, bold_available);
        job.append("", 0.0, fmt2);
    }

    BidiBlockLayout {
        job,
        logical_text: logical,
        base: reordered.base,
        shaping_limitation,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rich_editor::document_model::node::{BlockNode, HeadingLevel, NodeKind, TextLeaf};
    use crate::theme::HsTheme;

    fn dark() -> HsPalette {
        HsTheme::Dark.palette()
    }

    // RISK-1 control: the single pts->px helper is exact at pixels_per_point = 2.0.
    #[test]
    fn pts_to_px_at_2x() {
        let ctx = egui::Context::default();
        // egui applies `set_pixels_per_point` on the NEXT frame, so run one frame to make
        // the 2.0 scale live before reading it back through the helper.
        ctx.set_pixels_per_point(2.0);
        let _ = ctx.run(Default::default(), |_| {});
        assert_eq!(
            ctx.pixels_per_point(),
            2.0,
            "scale must be live after one frame"
        );
        assert_eq!(pts_to_px(10.0, &ctx), 20.0);
        assert_eq!(pts_to_px(0.0, &ctx), 0.0);
        assert_eq!(pts_to_px(7.5, &ctx), 15.0);
    }

    #[test]
    fn heading_scale_is_at_least_1_5x_for_h1() {
        // AC-7: h1 must be >= 1.5x paragraph height. h1 = 1.8x by table.
        let body = BlockTextStyle::body().size;
        let h1 = BlockTextStyle::heading(1).size;
        assert!(h1 / body >= 1.5, "h1 {h1} / body {body} must be >= 1.5x");
        // h2/h3 monotonic-decreasing but still > body.
        assert!(BlockTextStyle::heading(2).size > body);
        assert!(BlockTextStyle::heading(3).size > body);
    }

    #[test]
    fn bold_run_uses_bold_family_when_available() {
        // bold_available=true -> the bold Inter family is selected.
        let fmt = text_format_for_run(&[Mark::Bold], BlockTextStyle::body(), &dark(), true);
        assert_eq!(
            fmt.font_id.family,
            FontFamily::Name(BOLD_FAMILY_NAME.into())
        );
        assert!(!fmt.italics);
    }

    #[test]
    fn bold_run_degrades_to_proportional_when_unavailable() {
        // bold_available=false -> proportional family (no unbound-family panic risk).
        let fmt = text_format_for_run(&[Mark::Bold], BlockTextStyle::body(), &dark(), false);
        assert_eq!(fmt.font_id.family, FontFamily::Proportional);
    }

    #[test]
    fn italic_run_sets_italics_skew() {
        // The verified egui-0.33 behavior: italics is a real skew, no bundled font.
        let fmt = text_format_for_run(&[Mark::Italic], BlockTextStyle::body(), &dark(), true);
        assert!(
            fmt.italics,
            "italic mark must set TextFormat.italics (epaint skews it)"
        );
        assert_eq!(fmt.font_id.family, FontFamily::Proportional);
    }

    #[test]
    fn code_run_is_monospace_never_italic() {
        let fmt = text_format_for_run(
            &[Mark::Code, Mark::Italic],
            BlockTextStyle::body(),
            &dark(),
            true,
        );
        assert_eq!(fmt.font_id.family, FontFamily::Monospace);
        assert!(
            !fmt.italics,
            "code is upright even with an italic mark present"
        );
    }

    #[test]
    fn code_block_forces_monospace_for_every_run() {
        let style = BlockTextStyle::code_block();
        // Even an unmarked run is monospace in a code block.
        let fmt = text_format_for_run(&[], style, &dark(), true);
        assert_eq!(fmt.font_id.family, FontFamily::Monospace);
    }

    #[test]
    fn colors_come_from_theme_not_literals() {
        let pal = dark();
        let plain = text_format_for_run(&[], BlockTextStyle::body(), &pal, true);
        assert_eq!(plain.color, pal.text);
        let link = text_format_for_run(
            &[Mark::Link { href: "x".into() }],
            BlockTextStyle::body(),
            &pal,
            true,
        );
        assert_eq!(link.color, pal.accent);
        assert!(link.underline.width > 0.0, "links are underlined");
    }

    #[test]
    fn layout_block_plain_text_matches_runs_in_order() {
        // "Hello " regular + "world" bold -> plain text "Hello world", two sections.
        let block = BlockNode::with_children(
            NodeKind::Paragraph,
            vec![
                Child::Text(TextLeaf::new("Hello ")),
                Child::Text(TextLeaf::with_marks("world", vec![Mark::Bold])),
            ],
        );
        let bl = layout_block(&block, &dark(), 400.0, true);
        assert_eq!(bl.plain_text, "Hello world");
        assert_eq!(bl.job.sections.len(), 2, "one section per run");
    }

    #[test]
    fn empty_block_yields_one_section_no_panic() {
        // A paragraph holding a single empty leaf must still produce a non-empty job
        // (one empty section) so the row has height and the caret can sit (RISK-5).
        let block =
            BlockNode::with_children(NodeKind::Paragraph, vec![Child::Text(TextLeaf::new(""))]);
        let bl = layout_block(&block, &dark(), 400.0, true);
        assert_eq!(bl.plain_text, "");
        assert_eq!(bl.job.sections.len(), 1);

        // A block with NO children at all also yields one section.
        let empty = BlockNode::new(NodeKind::Paragraph);
        let bl2 = layout_block(&empty, &dark(), 400.0, true);
        assert!(!bl2.job.sections.is_empty());
    }

    #[test]
    fn heading_block_style_scales() {
        let h1 = BlockNode::heading(1, "Title");
        let style = block_style(&h1);
        assert_eq!(style.size, BASE_FONT_SIZE * HEADING_SCALE[0]);
        let para = BlockNode::paragraph("body");
        assert_eq!(block_style(&para).size, BASE_FONT_SIZE);
        // A clamped heading level still indexes safely.
        let h = BlockNode::with_children(
            NodeKind::Heading(HeadingLevel::new(9)),
            vec![Child::Text(TextLeaf::new("x"))],
        );
        assert_eq!(block_style(&h).size, BASE_FONT_SIZE * HEADING_SCALE[2]);
    }

    #[test]
    fn block_style_respects_live_base_font_size() {
        let para = BlockNode::paragraph("body");
        let h1 = BlockNode::heading(1, "Title");
        let code = BlockNode::with_children(
            NodeKind::CodeBlock,
            vec![Child::Text(TextLeaf::new("let x = 1;"))],
        );

        assert_eq!(block_style_with_base(&para, 22.0).size, 22.0);
        assert_eq!(
            block_style_with_base(&h1, 22.0).size,
            22.0 * HEADING_SCALE[0]
        );
        assert_eq!(block_style_with_base(&code, 22.0).size, 22.0);
        assert_eq!(
            block_style_with_base(&para, 1.0).size,
            resolved_base_font_size(1.0)
        );
        assert_eq!(
            layout_block_with_base(&para, &dark(), 400.0, true, 22.0)
                .job
                .sections[0]
                .format
                .font_id
                .size,
            22.0
        );
    }

    // ── MT-077 AC1/AC2: CJK line-breaking via egui's native Galley wrap ────────────────────────────

    /// Build a headless egui Context with the MT-075 bundled CJK font fallback chain installed so the
    /// galley layouter can shape Han/Kana glyphs (without fonts, a CJK run renders as tofu boxes that may
    /// not measure the same). Runs one frame so `set_fonts` takes effect before the test lays out.
    #[cfg(feature = "bundled-fonts")]
    fn ctx_with_cjk_fonts() -> egui::Context {
        let ctx = egui::Context::default();
        ctx.set_fonts(crate::app::HandshakeApp::build_font_definitions());
        let _ = ctx.run(Default::default(), |_| {});
        ctx
    }

    /// A long spaceless Chinese paragraph (no whitespace anywhere) — the canonical AC1 CJK run.
    const CJK_PARAGRAPH: &str =
        "这是一个很长的中文段落里面完全没有任何空格所以传统的按空白换行的算法要么会让文字溢出可视区域要么永远不会换行必须按照统一码标准在表意文字之间断行";

    #[test]
    #[cfg(feature = "bundled-fonts")]
    fn cjk_paragraph_wraps_to_multiple_rows() {
        // AC1: a spaceless CJK run WIDER than the wrap width must wrap to >1 visual row (egui's native
        // Galley CJK wrap), not overflow and not collapse to a single line.
        let ctx = ctx_with_cjk_fonts();
        let pal = dark();
        // A narrow wrap width forces multiple rows for the long paragraph.
        let galley = layout_paragraph_galley(&ctx, CJK_PARAGRAPH, 120.0, &pal);
        assert!(
            galley.rows.len() > 1,
            "AC1: a long spaceless CJK paragraph must wrap to >1 row at a 120pt wrap width; got {} row(s)",
            galley.rows.len()
        );
        // It must also actually fit the wrap width (no catastrophic overflow): every row's width is
        // within a glyph of the wrap bound (egui may overrun by at most one un-breakable glyph).
        let max_row_w = galley
            .rows
            .iter()
            .map(|r| r.rect().width())
            .fold(0.0_f32, f32::max);
        assert!(
            max_row_w <= 120.0 + BASE_FONT_SIZE * 2.0,
            "AC1: wrapped rows stay near the wrap width (max row width {max_row_w} vs wrap 120)"
        );
    }

    #[test]
    #[cfg(feature = "bundled-fonts")]
    fn ascii_paragraph_wrap_unchanged_no_regression() {
        // AC7: an ASCII paragraph still wraps at spaces (word wrap), unchanged. A long ASCII line at a
        // narrow width wraps to multiple rows broken at spaces.
        let ctx = ctx_with_cjk_fonts();
        let pal = dark();
        let ascii = "the quick brown fox jumps over the lazy dog and then keeps running far away";
        let galley = layout_paragraph_galley(&ctx, ascii, 120.0, &pal);
        assert!(
            galley.rows.len() > 1,
            "ASCII still wraps at spaces; got {} row(s)",
            galley.rows.len()
        );
    }

    #[test]
    fn hangul_supplement_detection() {
        // AC2-adjacent: the renderer can detect the egui Hangul gap so it knows when to consult the
        // text_intl UAX#14 supplement. Han/Latin do NOT need it; Hangul does.
        assert!(
            !is_hangul_break_supplement_needed("这是中文"),
            "Han is handled by egui natively"
        );
        assert!(
            !is_hangul_break_supplement_needed("hello world"),
            "Latin needs no supplement"
        );
        assert!(
            is_hangul_break_supplement_needed("오늘"),
            "Hangul needs the supplemental break table"
        );
    }

    // ── MT-078 AC1/AC3/AC5/AC6: bidi-aware block layout ───────────────────────────────────────────────

    #[test]
    fn ltr_block_bidi_layout_is_left_aligned_and_unchanged() {
        // AC6 / MC-3: an LTR paragraph through layout_block_bidi keeps LEFT alignment and the visual text
        // equals the logical text (bidi is identity for LTR — no regression to MT-075/077).
        let para = BlockNode::paragraph("hello world");
        let bl = layout_block_bidi(&para, &dark(), 400.0, true);
        assert_eq!(bl.base, crate::text_intl::Direction::Ltr);
        assert_eq!(
            bl.job.halign,
            egui::Align::LEFT,
            "LTR paragraph stays left-aligned"
        );
        assert_eq!(bl.logical_text, "hello world");
        // The single section's text is the unchanged (identity) visual order.
        assert_eq!(bl.job.sections.len(), 1);
        assert!(
            bl.shaping_limitation.is_none(),
            "Latin raises no shaping limitation"
        );
    }

    #[test]
    fn hebrew_block_bidi_layout_is_right_aligned() {
        // AC1: a Hebrew paragraph resolves to RTL base and is RIGHT-aligned. Hebrew is non-joining, so no
        // shaping limitation is raised (the honest RTL case).
        let para = BlockNode::paragraph("שלום עולם");
        let bl = layout_block_bidi(&para, &dark(), 400.0, true);
        assert_eq!(
            bl.base,
            crate::text_intl::Direction::Rtl,
            "Hebrew base is RTL"
        );
        assert_eq!(
            bl.job.halign,
            egui::Align::RIGHT,
            "AC1: RTL paragraph is right-aligned"
        );
        assert_eq!(
            bl.logical_text, "שלום עולם",
            "logical text is preserved (model stays logical-order)"
        );
        assert!(
            bl.shaping_limitation.is_none(),
            "Hebrew is non-joining — no shaping limitation"
        );
    }

    #[test]
    fn arabic_block_bidi_layout_carries_typed_limitation() {
        // AC5: an Arabic paragraph is RTL + right-aligned AND carries the typed shaping limitation so the
        // renderer can paint the visible note (never silently-broken Arabic).
        let para = BlockNode::paragraph("العربية");
        let bl = layout_block_bidi(&para, &dark(), 400.0, true);
        assert_eq!(bl.base, crate::text_intl::Direction::Rtl);
        assert_eq!(bl.job.halign, egui::Align::RIGHT);
        let lim = bl
            .shaping_limitation
            .expect("AC5: Arabic must carry a typed shaping limitation");
        assert_eq!(lim.script, crate::text_intl::ComplexScript::Arabic);
    }
}
