//! Handshake-native theme token system (WP-KERNEL-011 MT-003).
//!
//! All colors in handshake-native come from `HsPalette`. Do not use `Color32` literals
//! outside this module (`theme/palette.rs` and `theme/syntax.rs`). Widget code consumes
//! semantic tokens (`palette.bg`, `palette.accent`, `palette.syntax.keyword`, ...) so the
//! whole app can switch dark/light at runtime and accept per-workspace token overrides
//! without touching widget code (CONTROL-4).
//!
//! The light values are ported from the CSS custom properties of the former web app. The dark
//! values are the accepted dark palette of commit f909c2cb1; `palette.rs` names both origins.

pub mod egui_apply;
pub mod palette;
pub mod syntax;

pub use egui_apply::apply_to_ctx;
pub use palette::{parse_color, HsPalette, HsTheme};
pub use syntax::{
    HsDiagnosticTokens, HsSyntaxTokens, SyntaxPaletteEntry, MUTED_PALETTE, STANDARD_PALETTE,
};
