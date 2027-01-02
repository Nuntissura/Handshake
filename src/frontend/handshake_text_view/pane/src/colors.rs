//! The colours of code. They are those of the editor that this one replaces.

use handshake_text_view_session::{HighlightScope, MarkKind};
use kumihimo_ui::design::Design;
use kumihimo_ui::geom::Rgba8;
use kumihimo_ui::tokens::{ColorToken, Theme};

pub(crate) fn of_scope(design: &Design, scope: HighlightScope) -> Rgba8 {
    let (dark, light) = match scope {
        HighlightScope::Keyword => (0x56_9c_d6, 0x00_00_ff),
        HighlightScope::String => (0xce_91_78, 0xa3_15_15),
        HighlightScope::Comment => (0x6a_99_55, 0x00_80_00),
        HighlightScope::Number => (0xb5_ce_a8, 0x09_86_58),
        HighlightScope::Type => (0x4e_c9_b0, 0x26_7f_99),
        HighlightScope::Function => (0xdc_dc_aa, 0x79_5e_26),
        HighlightScope::Operator => return design.color(ColorToken::TextSecondary),
        HighlightScope::Other => return design.color(ColorToken::TextPrimary),
    };
    let [_, r, g, b] = u32::to_be_bytes(if design.base() == Theme::Dark { dark } else { light });
    Rgba8 { r, g, b, a: 255 }
}

pub(crate) fn of_mark(design: &Design, kind: MarkKind) -> Rgba8 {
    design.color(match kind {
        MarkKind::Error => ColorToken::StatusError,
        MarkKind::Warning => ColorToken::StatusWarning,
        MarkKind::Information | MarkKind::Spelling => ColorToken::StatusInfo,
        MarkKind::Hint => ColorToken::TextTertiary,
    })
}
