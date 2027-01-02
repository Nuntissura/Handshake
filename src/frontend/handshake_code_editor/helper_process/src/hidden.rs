use std::borrow::Cow;

/// What the person typed as a hidden answer, to keep it out of every text that a screen or a log shows.
#[derive(Clone, Default)]
pub struct Hidden(Vec<String>);

impl Hidden {
    /// What stands in place of a hidden answer. It does not tell how long the answer is.
    pub const DOTS: &'static str = "•••••";

    pub fn new<'a>(answers: impl IntoIterator<Item = &'a str>) -> Self {
        let escaped = |text: &str| text.replace('\\', "\\\\").replace('"', "\\\"");
        let answers = answers.into_iter().filter(|text| !text.is_empty());
        let mut all: Vec<_> = answers.flat_map(|text| [text.to_owned(), escaped(text)]).collect();
        // An answer can be a part of another one.
        all.sort_by_key(|text| std::cmp::Reverse(text.len()));
        all.dedup();
        Self(all)
    }

    /// The same text with dots for every hidden answer in it.
    pub fn cover<'a>(&self, text: &'a str) -> Cow<'a, str> {
        self.0.iter().fold(Cow::Borrowed(text), |text, hidden| match text.contains(hidden) {
            true => text.replace(hidden, Self::DOTS).into(),
            false => text,
        })
    }
}

/// Without the answers, as this can end up in a log.
impl std::fmt::Debug for Hidden {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Hidden")
    }
}
