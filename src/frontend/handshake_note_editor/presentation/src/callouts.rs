//! The types of callouts: those of Obsidian and the person's own.

/// Red, green and blue.
pub type Rgb = [u8; 3];

/// How a type of callout looks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CalloutType {
    /// The word in `[!word]`, in small letters.
    pub name: String,
    /// Other words for the same type.
    pub aliases: Vec<String>,
    pub colour: Rgb,
    /// One character before the title.
    pub icon: String,
}

/// All types that a note can use. The person's own win over those of Obsidian with the same name.
#[derive(Clone, Debug)]
pub struct CalloutTypes {
    own: Vec<CalloutType>,
    stock: Vec<CalloutType>,
}

/// The names and aliases of Obsidian. The first stands in for a type that nobody knows.
const STOCK: &[(&str, &[&str], Rgb, &str)] = &[
    ("note", &[], [8, 109, 221], "\u{270E}"),
    ("abstract", &["summary", "tldr"], [0, 191, 188], "\u{2261}"),
    ("info", &[], [8, 109, 221], "i"),
    ("todo", &[], [8, 109, 221], "\u{2713}"),
    ("tip", &["hint", "important"], [0, 191, 188], "\u{2605}"),
    ("success", &["check", "done"], [8, 185, 78], "\u{2713}"),
    ("question", &["help", "faq"], [236, 117, 0], "?"),
    ("warning", &["caution", "attention"], [236, 117, 0], "!"),
    ("failure", &["fail", "missing"], [233, 49, 71], "\u{00D7}"),
    ("danger", &["error"], [233, 49, 71], "!"),
    ("bug", &[], [233, 49, 71], "\u{00A4}"),
    ("example", &[], [120, 82, 238], "\u{2022}"),
    ("quote", &["cite"], [158, 158, 158], "\u{201D}"),
];

impl Default for CalloutTypes {
    fn default() -> Self {
        let stock = STOCK.iter().map(|(name, aliases, colour, icon)| CalloutType {
            name: (*name).to_owned(),
            aliases: aliases.iter().map(|alias| (*alias).to_owned()).collect(),
            colour: *colour,
            icon: (*icon).to_owned(),
        });
        Self { own: Vec::new(), stock: stock.collect() }
    }
}

impl CalloutTypes {
    /// The person's own types, in the order of the list to choose from.
    pub fn set_own(&mut self, own: Vec<CalloutType>) {
        self.own = own;
    }

    pub fn own(&self) -> &[CalloutType] {
        &self.own
    }

    /// The type that a callout names. An unknown one looks like a note, as in Obsidian.
    pub fn of(&self, name: &str) -> &CalloutType {
        let named = |kind: &&CalloutType| {
            kind.name.eq_ignore_ascii_case(name) || kind.aliases.iter().any(|alias| alias.eq_ignore_ascii_case(name))
        };
        self.all().find(named).unwrap_or(&self.stock[0])
    }

    pub fn all(&self) -> impl Iterator<Item = &CalloutType> {
        self.own.iter().chain(&self.stock)
    }
}

/// What a callout without a title is called: its own word with a capital.
pub(crate) fn title_of(name: &str) -> String {
    let mut letters = name.chars();
    letters.next().map(|first| first.to_uppercase().chain(letters).collect()).unwrap_or_default()
}
