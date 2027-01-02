//! The colours of code. They are those of the editor that this one replaces.

use handshake_text_view_session::{HighlightScope, MarkKind, Tone};
use kumihimo_ui::design::Design;
use kumihimo_ui::geom::Rgba8;
use kumihimo_ui::tokens::{ColorToken, Theme};

/// The colour of a part of code.
pub fn code_color(design: &Design, scope: HighlightScope) -> Rgba8 {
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
    either(design, dark, light)
}

fn either(design: &Design, dark: u32, light: u32) -> Rgba8 {
    let [_, r, g, b] = u32::to_be_bytes(if design.base() == Theme::Dark { dark } else { light });
    Rgba8 { r, g, b, a: 255 }
}

/// `depth` is counted from 0. A bracket without its other half stands out.
pub(crate) fn of_bracket(design: &Design, depth: usize, has_partner: bool) -> Rgba8 {
    const DEPTHS: [(u32, u32); 3] = [(0xff_d7_00, 0x04_31_fa), (0xda_70_d6, 0x31_93_31), (0x17_9f_ff, 0x7b_38_14)];
    if !has_partner {
        return design.color(ColorToken::StatusError);
    }
    let (dark, light) = DEPTHS[depth % DEPTHS.len()];
    either(design, dark, light)
}

pub(crate) fn of_tone(design: &Design, tone: Tone) -> Rgba8 {
    design.color(match tone {
        Tone::Quiet => ColorToken::TextTertiary,
        Tone::Error | Tone::Removed => ColorToken::StatusError,
        Tone::Warning => ColorToken::StatusWarning,
        Tone::Information | Tone::Changed => ColorToken::StatusInfo,
        Tone::Added => ColorToken::StatusSuccess,
    })
}

pub(crate) fn of_mark(design: &Design, kind: MarkKind) -> Rgba8 {
    design.color(match kind {
        MarkKind::Error => ColorToken::StatusError,
        MarkKind::Warning => ColorToken::StatusWarning,
        MarkKind::Information | MarkKind::Spelling => ColorToken::StatusInfo,
        MarkKind::Hint => ColorToken::TextTertiary,
    })
}
