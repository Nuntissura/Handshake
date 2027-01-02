use std::path::Path;
use std::sync::LazyLock;

use serde::{Deserialize, Serialize};

/// One program or package, in one fixed version for Windows on x64.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Item {
    pub id: String,
    pub group: Group,
    pub name: String,
    /// What it is for, in a sentence.
    pub purpose: String,
    /// What does not work without it.
    pub needed_for: Vec<String>,
    /// The page of its maker.
    pub home: String,
    pub licence: String,
    pub version: String,
    /// Comes with the first installation. The others only when a person asks for them.
    pub first_install: bool,
    /// The ids of what it needs itself. They stand before it in the list.
    pub needs: Vec<String>,
    /// What can be found in it. The first one is the item itself.
    pub programs: Vec<NamedProgram>,
    /// Arguments for the first program that only print its version. Empty: it is not started after installing.
    pub start_check: Vec<String>,
    pub downloads: Vec<Download>,
    /// For a download without a licence text in it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notice: Option<Notice>,
}

/// Where it stands on a page with all items, in this order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Group {
    /// What others of the list run on, or what has a use of its own.
    Basics,
    Build,
    Languages,
    Debuggers,
    Notebooks,
    Engines,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NamedProgram {
    /// The name to ask for.
    pub name: String,
    /// The end of its path in the package.
    pub file: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Download {
    pub url: String,
    pub bytes: u64,
    /// Empty: its maker publishes none and nobody has fixed one yet.
    pub sha256: String,
    /// Where the maker publishes this sum instead. Without either of them it is not fetched.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub sha512: String,
    pub archive: Archive,
    /// How many folders at the top to leave out. What lies above them is left out too.
    #[serde(default)]
    pub strip: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Archive {
    Zip,
    TarGz,
    TarXz,
    TarBz2,
    /// The download is the file itself.
    None,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Notice {
    pub terms: Terms,
    /// As the maker writes it. Empty: the maker names nobody.
    pub copyright: Vec<String>,
    /// The licence of this version at its maker.
    pub source: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Terms {
    #[serde(rename = "MIT")]
    Mit,
    #[serde(rename = "Apache-2.0")]
    Apache,
}

/// The fixed list. What an item needs stands before it.
pub static LIST: LazyLock<Vec<Item>> =
    LazyLock::new(|| serde_json::from_str(include_str!("list.json")).expect("list.json is part of this program"));

pub fn item(id: &str) -> Option<&'static Item> {
    LIST.iter().find(|item| item.id == id)
}

impl Item {
    /// The size of all its downloads.
    pub fn bytes(&self) -> u64 {
        self.downloads.iter().map(|download| download.bytes).sum()
    }

    /// Whether the checksum of each download is fixed.
    pub fn can_be_fetched(&self) -> bool {
        self.downloads.iter().all(|download| download.checksum().is_some())
    }

    pub(crate) fn program(&self, name: &str) -> Option<&NamedProgram> {
        self.programs.iter().find(|program| program.name == name)
    }
}

impl Download {
    /// The name of the fixed checksum and the sum itself.
    pub fn checksum(&self) -> Option<(&'static str, &str)> {
        match (self.sha256.len(), self.sha512.len()) {
            (64, _) => Some(("SHA-256", &self.sha256)),
            (_, 128) => Some(("SHA-512", &self.sha512)),
            _ => None,
        }
    }

    /// The name of its file while it is being fetched. Half of a long sum is enough for that.
    pub(crate) fn part_name(&self) -> &str {
        self.checksum().map_or("", |(_, sum)| &sum[..64])
    }
}

impl NamedProgram {
    pub(crate) fn file_name(&self) -> &str {
        Path::new(&self.file).file_name().and_then(|name| name.to_str()).unwrap_or(&self.file)
    }
}

impl Notice {
    pub(crate) fn text(&self, item: &Item) -> String {
        let terms = match self.terms {
            Terms::Mit => include_str!("../licences/MIT.txt"),
            Terms::Apache => include_str!("../licences/Apache-2.0.txt"),
        };
        let copyright = self.copyright.join("\n");
        format!("{} {}\nLicence: {}\n{}\n\n{copyright}\n\n{terms}", item.name, item.version, item.licence, self.source)
    }
}
