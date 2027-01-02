/// How well a name fits what is typed; the smallest is the best.
pub(crate) type Fit = (u8, usize);

/// What is typed, in small letters.
pub(crate) struct Words {
    whole: String,
    each: Vec<String>,
}

impl Words {
    pub fn new(typed: &str) -> Self {
        let whole = typed.trim().to_lowercase();
        let each = whole.split_whitespace().map(str::to_owned).collect();
        Self { whole, each }
    }

    pub fn is_empty(&self) -> bool {
        self.whole.is_empty()
    }

    /// The same name comes first, then those that begin with it, those with a word that begins with it, those that have
    /// it anywhere, those that have all words, and last those that have all letters in this order.
    pub fn fit(&self, name: &str) -> Option<Fit> {
        let small = name.to_lowercase();
        let in_word = |at: usize| small[..at].chars().next_back().is_some_and(char::is_alphanumeric);
        let kind = if self.is_empty() {
            0
        } else if let Some(at) = small.find(&self.whole) {
            match at {
                0 if small.len() == self.whole.len() => 0,
                0 => 1,
                _ if small.match_indices(&self.whole).any(|(at, _)| !in_word(at)) => 2,
                _ => 3,
            }
        } else if self.each.iter().all(|word| small.contains(word)) {
            4
        } else {
            let mut letters = small.chars();
            let mut typed = self.whole.chars().filter(|letter| !letter.is_whitespace());
            if !typed.all(|wanted| letters.any(|letter| letter == wanted)) {
                return None;
            }
            5
        };
        Some((kind, small.len()))
    }
}
