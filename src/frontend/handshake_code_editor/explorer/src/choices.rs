//! What a person can choose about the tree besides what it hides, as plain data.

use std::cmp::Ordering;
use std::path::Path;

use handshake_app_state_code_folder::Entry;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Order {
    #[default]
    FoldersFirst,
    FilesFirst,
    /// Folders and files by their names only.
    Mixed,
    /// Folders first, and files by the ending of their names.
    Ending,
}

/// How names are put in order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Names {
    /// Capitals make no difference.
    #[default]
    Alike,
    /// Names that begin with a capital come first.
    CapitalsFirst,
    SmallFirst,
    /// By the numbers of the characters in Unicode.
    Unicode,
}

/// The order of the list of open files.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OpenOrder {
    #[default]
    Tabs,
    Name,
    Path,
}

/// What stands between the names of a copied path.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Separator {
    Slash,
    Backslash,
    /// As Windows or the other system writes it.
    #[default]
    OfSystem,
}

impl Separator {
    pub(crate) fn write(self, path: &str) -> String {
        match self {
            Self::Slash => path.replace('\\', "/"),
            Self::Backslash => path.replace('/', "\\"),
            Self::OfSystem if cfg!(windows) => path.replace('/', "\\"),
            Self::OfSystem => path.to_owned(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Choices {
    pub order: Order,
    pub names: Names,
    pub is_reversed: bool,
    /// The file that comes to the front is chosen in the tree.
    pub follows_front: bool,
    /// The names have the colour of what Git and the language programs say.
    pub colors: bool,
    /// The letter of Git and the number of problems stand behind a name.
    pub letters: bool,
    pub full_paths: Separator,
    pub relative_paths: Separator,
    /// The list of open files stands above the folders.
    pub lists_open: bool,
    pub open_order: OpenOrder,
    /// Files and folders can be dragged to another folder.
    pub drags: bool,
}

impl Default for Choices {
    fn default() -> Self {
        Self {
            order: Order::default(),
            names: Names::default(),
            is_reversed: false,
            follows_front: true,
            colors: true,
            letters: true,
            full_paths: Separator::default(),
            relative_paths: Separator::Slash,
            lists_open: true,
            open_order: OpenOrder::default(),
            drags: true,
        }
    }
}

impl Choices {
    /// The order of two entries of a folder.
    pub(crate) fn compare(&self, one: &Entry, other: &Entry) -> Ordering {
        let is_capital = |entry: &Entry| entry.name.chars().next().is_some_and(char::is_uppercase);
        let group = |entry: &Entry| match self.names {
            Names::Alike | Names::Unicode => false,
            Names::CapitalsFirst => !is_capital(entry),
            Names::SmallFirst => is_capital(entry),
        };
        let folded = |entry: &Entry| if self.names == Names::Unicode { String::new() } else { entry.name.to_lowercase() };
        let name = |entry: &Entry| (group(entry), folded(entry), entry.name.clone());
        let ending = |entry: &Entry| {
            let ending = Path::new(&entry.name).extension().filter(|_| !entry.is_dir);
            ending.map(|ending| ending.to_string_lossy().to_lowercase())
        };
        let first = match self.order {
            Order::FoldersFirst => other.is_dir.cmp(&one.is_dir),
            Order::FilesFirst => one.is_dir.cmp(&other.is_dir),
            Order::Mixed => Ordering::Equal,
            Order::Ending => other.is_dir.cmp(&one.is_dir).then_with(|| ending(one).cmp(&ending(other))),
        };
        let order = first.then_with(|| name(one).cmp(&name(other)));
        if self.is_reversed { order.reverse() } else { order }
    }
}
