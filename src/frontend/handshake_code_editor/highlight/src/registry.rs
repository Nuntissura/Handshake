//! Names that the native app still re-exports. It uses none of them; they go when it drops those lines.

use crate::{Highlighter, Language};

pub type SafeLanguage = tree_sitter::Language;

#[derive(Default)]
pub struct LanguageRegistry;

impl LanguageRegistry {
    pub fn with_bundled_languages() -> Self {
        Self
    }

    pub fn highlighter_for_extension(&self, extension: &str) -> Option<Highlighter> {
        Highlighter::for_language(Language::by_extension(extension)?)
    }
}

pub fn language_id_for_extension(extension: &str) -> Option<&'static str> {
    Language::by_extension(extension).map(|language| language.id)
}
