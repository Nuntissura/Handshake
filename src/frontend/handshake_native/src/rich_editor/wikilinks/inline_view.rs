//! Inline wikilink chip rendering + the editor-event enqueue (WP-KERNEL-012 MT-015).
//!
//! A wikilink is the `hsLink` inline atom ([`HsLinkNode`]). This module renders it as a colored,
//! rounded, clickable chip over the paragraph's egui [`epaint::Galley`] glyph positions
//! (MT-012's layout engine — NOT cosmic-text), at the chip's char span. Per the MT-068
//! glyph-overlap fix, the galley LAYS OUT exactly [`chip_label`]'s text for the atom and (on the
//! chip-covered top-level paint path) paints that run TRANSPARENT — the chip CONSUMES the atom's
//! text layout space and its pill + label are the only visible glyphs, so no doubled runs can stick
//! out around the chip. Clicking enqueues a [`EditorEvent::WikilinkActivated`] into
//! `RichEditorState.pending_events` for the WP-011 shell to drain + route (E11/MT-069 host wiring)
//! — this MT does NOT route it.
//!
//! ## Chip color (theme tokens only — CONTROL-4, no hardcoded hex)
//!
//! - resolved known kind  -> `accent_soft` background + `accent` text (the standard link affordance),
//! - unresolved / unknown -> `error_bg` background + `error_text` text + a `?` prefix (a broken link
//!   is VISIBLE, never silent — RISK-5).
//!
//! ## Scroll-adjusted Y (RISK-1 / MC-001)
//!
//! The chip rect is computed in GALLEY-LOCAL coordinates from `Galley::pos_from_cursor`, then offset
//! by the block's painted screen origin. Because the renderer paints blocks at their already
//! scroll-adjusted screen origin (the ScrollArea translates the content), the chip Y is correct under
//! scroll WITHOUT a second manual subtraction — the single source of the paint origin is the
//! scroll-adjusted `top` the renderer threads in. [`chip_rect_for_span`] is unit-tested to prove the
//! local rect maps to the right screen rect for a non-zero origin (the scroll-offset case).

use egui::accesskit;
use egui::{Color32, Rect};

use crate::rich_editor::document_model::node::HsLinkNode;
use crate::theme::HsPalette;

/// An editor event enqueued into `RichEditorState.pending_events` for the WP-011 host shell to drain
/// and route (E11/MT-069). This MT only ENQUEUES; routing (open the Loom block / navigate to the
/// document) is owned by the parent shell (`app.rs` + `event_bus.rs` + `command_registry.rs`).
///
/// EXPECTED EVENT SHAPE (documented per MT impl note): the shell matches on the variant and uses the
/// carried `ref_kind`/`ref_value` (for a wikilink) or `source_document_id` (for a backlink) to route
/// through the existing navigation bus. The events are intentionally small value types (no borrows)
/// so they survive being parked across frames.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditorEvent {
    NoteEmbedActivated {
        embed: serde_json::Value,
        context: crate::rich_editor::document_owner::EditorSaveContext,
    },
    /// WP-KERNEL-012 MT-043: the operator or an AccessKit agent selected one exact rich-note code
    /// block for editing in the native code editor. `block_path` is the stable document-model path
    /// captured from the rendered block; the shell binds that exact path and original text to the
    /// code panel so `editor.code.save` can reject a stale/replaced block instead of overwriting the
    /// first code block it happens to find.
    CodeBlockOpenRequested {
        /// The SurrealDB-backed rich document that owns the code block.
        document_id: String,
        /// Exact owning-document structural snapshot captured with the block path. The save bridge
        /// rejects any intervening document change, including identical-text positional drift.
        document_snapshot: serde_json::Value,
        /// Exact child-index path from the document root to the selected code block.
        block_path: Vec<usize>,
        /// Optional Tiptap `attrs.language` value used to seed native syntax highlighting.
        language: String,
        /// Exact code snapshot displayed when the native code panel was opened.
        code: String,
    },
    /// A wikilink chip was clicked. The shell routes `ref_kind`/`ref_value` to Loom or the document
    /// viewer (e.g. `ref_kind="wp"` -> open the WP record; `ref_kind="note"` -> open the document).
    WikilinkActivated {
        /// The backend ref kind (`wp`, `file`, `note`, … or `unknown`).
        ref_kind: String,
        /// The target value the shell resolves.
        ref_value: String,
        /// Whether the link resolved to a known kind (an unknown link still emits the event so the
        /// shell can show a "cannot resolve" toast rather than silently doing nothing).
        resolved: bool,
    },
    /// A persisted block or heading reference retains its full typed identity.
    NoteReferenceActivated { reference: HsLinkNode },
    /// A backlink entry was clicked. The shell navigates to `source_document_id`.
    BacklinkActivated {
        /// The document that links to the current one (the navigation target).
        source_document_id: String,
    },
    /// A transclusion's "Open block" button was clicked. The shell opens the referenced LoomBlock.
    TransclusionOpenRequested {
        /// The transcluded block id.
        ref_value: String,
    },
    /// WP-KERNEL-012 MT-057: the operator confirmed "Create note \"{title}\"" on an UNRESOLVED
    /// wikilink. This is the COMMAND-BUS intent the click handler emits INSTEAD of calling
    /// `POST /knowledge/documents` inline on the egui frame (RISK-007 / MC-007 — frame-freeze
    /// avoidance). The async intent handler ([`super::runtime::WikilinkRuntime::dispatch_create_note`])
    /// performs the create, then rewrites the originating mark Unresolved -> Resolved (AC-002).
    CreateNote {
        /// The (trimmed) title of the unresolved link to create.
        title: String,
    },
    /// WP-KERNEL-012 MT-058: an inline `#tag` chip was clicked. The shell routes the tag onto the
    /// WP-011 navigation/command bus (`command_registry` + `event_bus`) so the MT-023 tag hub for the
    /// tag opens — the chip NEVER opens the hub directly (RISK-005 / MC-005, mirroring the wikilink
    /// navigation-request pattern). Carries the persisted hub ID, or a legacy typed-tag name,
    /// and the original display name.
    TagActivated {
        /// Preserve the typed discriminator and exact persisted value/label across frames.
        reference: HsLinkNode,
    },
}

/// WP-KERNEL-012 MT-057: the editor command-bus intent vocabulary is carried on [`EditorEvent`]
/// (the events the shell drains from `RichEditorState.pending_events`). The MT contract names the
/// create intent `EditorIntent::CreateNote`; this alias makes that name available without forking a
/// second event enum, so `EditorIntent::CreateNote { title }` and `EditorEvent::CreateNote { title }`
/// are the SAME value type (one command bus, one drain path — REUSE-NOT-FORK).
pub type EditorIntent = EditorEvent;

/// WP-KERNEL-012 MT-057: the AccessKit author_id for the "Create note" affordance on an UNRESOLVED
/// wikilink, of the contract form `wikilink-create-{hash}` where `{hash}` is a short STABLE hex hash
/// of the NORMALIZED title (so the same unresolved title yields the same id across repaints, and a
/// swarm agent / kittest can target it deterministically — MC-005). The hash is over the NORMALIZED
/// title (trim + collapse-whitespace + lower-case) so `[[Foo]]` and `[[ foo ]]` — the same logical
/// target — share one create affordance id.
pub fn create_affordance_author_id(title: &str) -> String {
    let norm = crate::rich_editor::wikilinks::resolver::normalize_target(title);
    format!("wikilink-create-{}", short_hex_hash(norm.as_bytes()))
}

/// WP-KERNEL-012 MT-057: the AccessKit author_id for one alias-autocomplete candidate row, of the
/// canonical form `editor.rich.wikilink.candidate.{document_id}` (the document the row inserts a link to). The
/// document id is used verbatim (it is already a stable opaque id), so a swarm agent / kittest targets
/// a candidate by the document it resolves to.
pub fn candidate_author_id(document_id: &str) -> String {
    format!("editor.rich.wikilink.candidate.{document_id}")
}

/// A short, stable 32-bit hex hash for create-affordance ids. Generic wikilink chip identity does not
/// use this lossy hash; [`chip_author_id`] encodes the complete target bytes injectively.
fn short_hex_hash(bytes: &[u8]) -> String {
    format!("{:08x}", fnv1a_hash(bytes))
}

/// The canonical base AccessKit author_id for a generic wikilink chip. The complete UTF-8 target is
/// hex encoded byte-for-byte, so distinct targets cannot collide through a truncated hash.
pub fn chip_author_id(ref_value: &str) -> String {
    use std::fmt::Write as _;
    let mut encoded = String::with_capacity(ref_value.len() * 2);
    for byte in ref_value.as_bytes() {
        let _ = write!(encoded, "{byte:02x}");
    }
    format!("editor.rich.wikilink.chip.v{encoded}")
}

/// Collision-safe identity for one exact generic wikilink occurrence. `document_path` is encoded as
/// an unambiguous sequence of hexadecimal indices and never includes screen position, so duplicate
/// links remain distinct and stable across wrapping/repaint changes.
pub fn chip_occurrence_author_id(ref_value: &str, document_path: &[usize]) -> String {
    let path = if document_path.is_empty() {
        "root".to_owned()
    } else {
        document_path
            .iter()
            .map(|index| format!("{index:x}"))
            .collect::<Vec<_>>()
            .join("-")
    };
    format!("{}.path.{path}", chip_author_id(ref_value))
}

/// Deterministic 32-bit FNV-1a hash retained for create-affordance and malformed specialized-link
/// fallbacks. Generic chip identity uses the injective full-byte encoding above.
fn fnv1a_hash(bytes: &[u8]) -> u32 {
    const FNV_OFFSET: u32 = 0x811c_9dc5;
    const FNV_PRIME: u32 = 0x0100_0193;
    let mut hash = FNV_OFFSET;
    for &b in bytes {
        hash ^= b as u32;
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

/// True when this hsLink atom is a WP-KERNEL-012 MT-034 CODE cross-reference (ref_kind="code"). A code
/// ref gets a distinct chip author_id (`code-ref-chip-{ref_value}`) and a code-styled short label so
/// it reads as a code-symbol pill, not a generic wikilink.
pub fn is_code_ref(link: &HsLinkNode) -> bool {
    link.ref_kind == crate::interop::cross_ref::CODE_REF_KIND
}

/// The AccessKit author_id for a CODE-reference chip (`code-ref-chip-{symbol_entity_id}` per the MT-034
/// contract). For a code ref the `ref_value` IS the symbol entity id / resolution key, so it is used
/// verbatim (NOT the hashed generic wikilink-chip id) — the contract names the id by the symbol entity id so a
/// swarm agent / kittest can target the chip by the symbol it references.
pub fn code_ref_chip_author_id(symbol_ref: &str) -> String {
    format!("code-ref-chip-{symbol_ref}")
}

/// True when this hsLink atom is a WP-KERNEL-012 MT-068 LOCUS cross-reference (ref_kind="locus"). A locus
/// ref gets a distinct chip author_id (`locus-ref-chip-{kind}-{id}`) and a work-unit-styled label so it
/// reads as a Locus WP/MT pill, not a generic wikilink. The SIBLING of [`is_code_ref`].
pub fn is_locus_ref(link: &HsLinkNode) -> bool {
    link.ref_kind == crate::interop::locus_interop::LOCUS_REF_KIND
}

/// The AccessKit author_id for a LOCUS-reference chip (`locus-ref-chip-{kind}-{id}` per the MT-068
/// contract, e.g. `locus-ref-chip-wp-WP-KERNEL-012`). The `kind` (`wp`/`mt`) + the work-unit `id` are
/// parsed from the chip's `ref_value` (the `locus://` ref); a `ref_value` that does not parse falls back to
/// hashing the raw value so the chip is still addressable (never a panic). Ids are stable across frames so
/// a swarm agent / kittest can target the chip by the work unit it references. Parsed ids escape the
/// occurrence/view-suffix grammar injectively: ordinary ids keep the canonical raw contract form, while
/// `%` and the reserved `--path-` / `--view-` tokens are encoded so an authored id can never alias a
/// repeated occurrence or a secondary-pane view.
pub fn locus_ref_chip_author_id(ref_value: &str) -> String {
    match crate::interop::locus_interop::parse_locus_ref(ref_value) {
        Some(r) => format!(
            "locus-ref-chip-{}-{}",
            r.kind.as_str(),
            encode_locus_author_id_component(&r.id)
        ),
        // A non-parsing locus ref (defensive) is still addressable via the deterministic hash.
        None => format!(
            "locus-ref-chip-unknown-{}",
            fnv1a_hash(ref_value.as_bytes())
        ),
    }
}

const LOCUS_OCCURRENCE_PATH_MARKER: &str = "--path-";
const LOCUS_PANE_VIEW_MARKER: &str = "--view-";

/// Escape the reserved author-id suffix tokens without changing normal WP/MT ids. `%` is escaped first,
/// making the mapping injective even when an authored id literally contains an escape spelling.
fn encode_locus_author_id_component(id: &str) -> String {
    id.replace('%', "%25")
        .replace(LOCUS_OCCURRENCE_PATH_MARKER, "%2D%2Dpath%2D")
        .replace(LOCUS_PANE_VIEW_MARKER, "%2D%2Dview%2D")
}

/// Return the stable AccessKit identity for one occurrence of a Locus chip. The first occurrence keeps
/// the MT-068 contract id (`locus-ref-chip-{kind}-{id}`); repeated identical refs append their stable
/// document-tree path so every live node remains uniquely addressable without depending on screen
/// position or line wrapping. `occurrence_index` is counted in document order for this base identity.
pub fn locus_ref_chip_occurrence_author_id(
    ref_value: &str,
    document_path: &[usize],
    occurrence_index: usize,
) -> String {
    let base = locus_ref_chip_author_id(ref_value);
    if occurrence_index == 0 {
        return base;
    }
    let path = document_path
        .iter()
        .map(usize::to_string)
        .collect::<Vec<_>>()
        .join("-");
    if path.is_empty() {
        format!("{base}{LOCUS_OCCURRENCE_PATH_MARKER}root")
    } else {
        format!("{base}{LOCUS_OCCURRENCE_PATH_MARKER}{path}")
    }
}

/// Decode one escaped Locus author-id component. The exact inverse of
/// [`encode_locus_author_id_component`]: the reserved markers are restored first and `%25` last, so the
/// mapping stays injective in both directions.
fn decode_locus_author_id_component(encoded: &str) -> String {
    encoded
        .replace("%2D%2Dpath%2D", LOCUS_OCCURRENCE_PATH_MARKER)
        .replace("%2D%2Dview%2D", LOCUS_PANE_VIEW_MARKER)
        .replace("%25", "%")
}

/// Recover the exact canonical `locus://{kind}/{id}` URI a mounted Locus chip author id addresses — the
/// inverse of [`locus_ref_chip_author_id`] / [`locus_ref_chip_occurrence_author_id`].
///
/// WP-KERNEL-012 MT-068 V5 uses this so the SHELL can publish a chip's click-completion declaration
/// straight from the authoritative MCP snapshot: the declaration a chip carries and the identity its
/// completion binds are then the same tuple the click path itself stages, with no second source of
/// truth. The occurrence/view suffixes are split at their FIRST marker, which is unambiguous because
/// [`encode_locus_author_id_component`] escapes any literal marker inside an authored id.
///
/// Returns `None` for any id that is not a canonical Locus chip id (including the defensive
/// `locus-ref-chip-unknown-{hash}` fallback, which is deliberately not invertible), and for any id
/// whose decoded identity does not reproduce the same author id through the forward mapping.
pub fn locus_ref_uri_from_chip_author_id(author_id: &str) -> Option<String> {
    let rest = author_id.strip_prefix("locus-ref-chip-")?;
    let (kind_segment, encoded) = rest.split_once('-')?;
    if !matches!(kind_segment, "wp" | "mt") {
        return None;
    }
    let encoded = encoded
        .split_once(LOCUS_OCCURRENCE_PATH_MARKER)
        .map_or(encoded, |(head, _)| head);
    let encoded = encoded
        .split_once(LOCUS_PANE_VIEW_MARKER)
        .map_or(encoded, |(head, _)| head);
    if encoded.is_empty() {
        return None;
    }
    let id = decode_locus_author_id_component(encoded);
    let uri = format!(
        "{}{kind_segment}/{id}",
        crate::interop::locus_interop::LOCUS_URI_SCHEME
    );
    // Fail closed unless the decoded identity reproduces this exact base author id through the SAME
    // forward mapping the renderer uses. A lossy or non-canonical id is never silently mis-addressed.
    (locus_ref_chip_author_id(&uri) == format!("locus-ref-chip-{kind_segment}-{encoded}"))
        .then_some(uri)
}

/// The SHORT display name for a Locus `locus://` ref: the work-unit id (e.g. `locus://wp/WP-KERNEL-012` ->
/// `WP-KERNEL-012`). Falls back to the whole value when it does not parse (never a panic).
pub fn locus_ref_short_name(ref_value: &str) -> String {
    match crate::interop::locus_interop::parse_locus_ref(ref_value) {
        Some(r) => r.id,
        None => ref_value.to_owned(),
    }
}

/// The SHORT display name for a code-symbol key/label (the last `::` segment, then the last `#`
/// segment — `path/to/file.rs#Mod::MyStruct` -> `MyStruct`), per the MT-034 chip rendering note
/// ("Show the symbol_key short form: last '::' segment"). Falls back to the whole string when there is
/// no separator.
pub fn code_ref_short_name(symbol_key_or_label: &str) -> String {
    let after_hash = symbol_key_or_label
        .rsplit('#')
        .next()
        .unwrap_or(symbol_key_or_label);
    let last_seg = after_hash.rsplit("::").next().unwrap_or(after_hash);
    let trimmed = last_seg.trim();
    if trimmed.is_empty() {
        symbol_key_or_label.to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// The chip's display label: the explicit label, else `ref_kind:ref_value` (the React `hsLink`
/// default), with a `?` prefix for an unresolved/unknown link so a broken chip is visible (RISK-5).
///
/// MT-034: a CODE ref renders the SHORT symbol name (the last `::`/`#` segment) with a small code
/// glyph prefix, so it reads as a monospace code-symbol pill. An UNRESOLVED code ref (the symbol was
/// deleted -> a 404 marked it `resolved=false`) shows `unresolved` text + the `?` prefix, greyed (the
/// caller's `chip_colors` gives it the error affordance), without crashing (AC-4 / RISK pt(e)).
pub fn chip_label(link: &HsLinkNode) -> String {
    if let Some(reference) = link.tag_reference() {
        return reference.display_label().into_owned();
    }
    if is_code_ref(link) {
        let name = if link.label.trim().is_empty() {
            code_ref_short_name(&link.ref_value)
        } else {
            code_ref_short_name(&link.label)
        };
        return if link.resolved {
            format!("‹›{name}")
        } else {
            format!("? {name} (unresolved)")
        };
    }
    if is_locus_ref(link) {
        // MT-068: a Locus chip shows the short work-unit id with a small work-unit glyph (a clipboard/task
        // marker), so it reads as a Locus WP/MT pill. An UNRESOLVED/UNAVAILABLE locus ref (the record was
        // not found, or — the designed path in this build — the Locus READ API is not exposed) shows the
        // greyed `unresolved` text + the `?` prefix, without crashing (AC-005 / AC-006).
        let name = locus_ref_short_name(&link.ref_value);
        return if link.resolved {
            format!("⎘ {name}")
        } else {
            format!("? {name} (unresolved)")
        };
    }
    let base = if link.label.is_empty() {
        format!("{}:{}", link.ref_kind, link.ref_value)
    } else {
        link.label.clone()
    };
    if link.resolved {
        base
    } else {
        format!("? {base}")
    }
}

/// The chip's (background, text) colors from the theme palette — resolved links use the accent
/// affordance; unresolved/unknown links use the error affordance so they read as broken. NEVER a
/// hardcoded hex (CONTROL-4).
pub fn chip_colors(link: &HsLinkNode, palette: &HsPalette) -> (Color32, Color32) {
    if link.resolved {
        (palette.accent_soft, palette.accent)
    } else {
        (palette.error_bg, palette.error_text)
    }
}

/// Compute the chip's SCREEN rect from the galley-local glyph span rect + the block's painted screen
/// origin. `local_min`/`local_max` are the `Galley::pos_from_cursor` rects for the chip's start/end
/// char offsets (galley-local, top=0); `origin` is the block's painted top-left in SCREEN space (the
/// scroll-adjusted paint origin the renderer threads in — RISK-1 / MC-001: scroll adjustment lives in
/// the single paint origin, so this is a pure offset). A small vertical padding makes the chip read
/// as a pill around the glyphs.
pub fn chip_rect_for_span(local_start: Rect, local_end: Rect, origin: egui::Pos2) -> Rect {
    // A long atom can cross a wrapped-row boundary, where the end cursor's X is left of the start
    // cursor's X. Never construct a negative-width Rect: egui normalizes it for accessibility output,
    // but pointer/AccessKit activation still hit-tests the original invalid response rect and drops the
    // click. Enclose both cursor rects, including both rows when wrapped, then add the pill's 1px
    // horizontal padding.
    let start = local_start.translate(origin.to_vec2());
    let end = local_end.translate(origin.to_vec2());
    Rect::from_min_max(
        egui::pos2(start.min.x.min(end.min.x) - 1.0, start.min.y.min(end.min.y)),
        egui::pos2(start.max.x.max(end.max.x) + 1.0, start.max.y.max(end.max.y)),
    )
}

/// WP-KERNEL-012 MT-124: ONE wrapped-row slice of a chip atom, in GALLEY-LOCAL coordinates.
///
/// [`chip_rect_for_span`] collapses an atom into a SINGLE bounding rect built from its first and last
/// cursor. For an atom that fits on one galley row that is exact. For an atom that WRAPS across rows it
/// is geometrically wrong: the region the atom actually occupies is the UNION of one rect PER ROW (each
/// spanning that row from the atom's first char on it to its last), not the narrow x-band between the
/// two cursor positions. Painting a pill from the collapsed rect while painting the label in one
/// unwrapped `Painter::text` run made the pill and the label obey two different rules — the pill stayed
/// narrow while the label ran on past the reading column onto the page.
///
/// A one-row atom yields exactly ONE span whose `local_rect` reproduces [`chip_rect_for_span`]'s rect
/// bit for bit (same `Row::x_offset` x, same row y band, same 1px pill padding), so unwrapped chip
/// rendering — and the MT-116 pill/label containment guard over it — is unchanged.
#[derive(Clone, Debug, PartialEq)]
pub struct ChipRowSpan {
    /// Galley-local rect of the atom's slice on this row, carrying the pill's 1px horizontal padding.
    pub local_rect: Rect,
    /// The chars of the chip label painted on this row, as a range into the label's `char` sequence.
    /// Slicing the label by these ranges paints each glyph exactly once (MT-068: no doubled runs).
    pub label_chars: std::ops::Range<usize>,
    /// True for the atom's FIRST row — the pill rounds its LEFT corners there.
    pub first_row: bool,
    /// True for the atom's LAST row — the pill rounds its RIGHT corners there.
    pub last_row: bool,
}

/// Derive one [`ChipRowSpan`] per galley row the atom's `[start_char, end_char)` span occupies.
///
/// The geometry mirrors [`egui::Galley::pos_from_cursor`] exactly (x from `Row::x_offset`, y from the
/// row's own band) so this is the SAME measuring rule the chip rect has always used — it is applied per
/// row instead of once across the whole atom. Returns an empty vec for an empty galley, which the
/// caller treats as "fall back to the collapsed rect".
pub fn chip_row_spans(galley: &egui::Galley, start_char: usize, end_char: usize) -> Vec<ChipRowSpan> {
    use egui::epaint::text::cursor::CCursor;

    if galley.rows.is_empty() {
        return Vec::new();
    }
    let end_char = end_char.max(start_char);
    // The START cursor prefers the NEXT row (an atom beginning exactly at a wrap point paints on the
    // row it occupies, not at the end of the row before it); the END cursor prefers the PREVIOUS row
    // for the mirrored reason. Together they bound the atom's real row range.
    let start_lc = galley.layout_from_cursor(CCursor {
        index: start_char,
        prefer_next_row: true,
    });
    let end_lc = galley.layout_from_cursor(CCursor {
        index: end_char,
        prefer_next_row: false,
    });

    let mut spans = Vec::new();
    // Char index at the start of the row being visited — advanced by `char_count_including_newline`,
    // exactly as `Galley::layout_from_cursor` advances its own cursor, so the columns resolved above
    // line up with these bases.
    let mut row_base = 0usize;
    for (row_index, row) in galley.rows.iter().enumerate() {
        let row_chars = row.char_count_excluding_newline();
        if row_index >= start_lc.row && row_index <= end_lc.row {
            let col_lo = if row_index == start_lc.row {
                start_lc.column.min(row_chars)
            } else {
                0
            };
            let col_hi = if row_index == end_lc.row {
                end_lc.column.min(row_chars)
            } else {
                row_chars
            }
            .max(col_lo);
            let local_rect = Rect::from_min_max(
                egui::pos2(row.x_offset(col_lo) - 1.0, row.min_y()),
                egui::pos2(row.x_offset(col_hi) + 1.0, row.max_y()),
            );
            spans.push(ChipRowSpan {
                local_rect,
                label_chars: (row_base + col_lo).saturating_sub(start_char)
                    ..(row_base + col_hi).saturating_sub(start_char),
                first_row: row_index == start_lc.row,
                last_row: row_index == end_lc.row,
            });
        }
        row_base += row.char_count_including_newline();
    }
    spans
}

/// The chip's whole-atom SCREEN rect: the union of every row slice offset by the block's painted
/// (already scroll-adjusted) origin.
///
/// This is what the chip's pointer/AccessKit activation rect is built from. It ENCLOSES every row the
/// atom occupies, so it is a superset of the historical collapsed rect and pointer activation, swarm
/// targeting, and the MT-068 hit-test contract can only widen, never narrow. Returns `None` for an
/// empty span list so the caller can fall back to [`chip_rect_for_span`].
pub fn chip_rect_for_row_spans(spans: &[ChipRowSpan], origin: egui::Pos2) -> Option<Rect> {
    spans
        .iter()
        .map(|span| span.local_rect.translate(origin.to_vec2()))
        .reduce(Rect::union)
}

/// The AccessKit role for a wikilink chip — the field-correct nearest variant in accesskit 0.21.1
/// (the MT names `Role::Link`).
pub const CHIP_ROLE: accesskit::Role = accesskit::Role::Link;
