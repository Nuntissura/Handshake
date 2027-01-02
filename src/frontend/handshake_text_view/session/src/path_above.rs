//! The path above the text: folders, file, and the symbols around the cursor.

use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;

use crate::{Icon, TextDocument};

/// What a step of the path, or a row of the list that it opens, stands for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Stand {
    Folder(PathBuf),
    File(PathBuf),
    /// The name of a symbol in the text, in bytes.
    Symbol(Range<usize>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Step {
    pub text: String,
    pub icon: Icon,
    /// How far it is moved to the right in a list.
    pub level: u8,
    pub stand: Stand,
}

/// What can be picked instead of a step.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Steps {
    pub all: Vec<Step>,
    /// The one that is there now.
    pub chosen: usize,
}

/// Gives the path above the text of a file.
pub trait PathAbove {
    /// From the opened folder to the symbol at the cursor, which is at byte `at`.
    fn steps(&self, document: &Arc<TextDocument>, at: usize) -> Vec<Step>;

    /// What stands beside a step.
    fn beside(&self, document: &Arc<TextDocument>, step: &Step) -> Steps;

    /// Goes there. For a folder comes what is in it, to go on picking.
    fn pick(&self, document: &Arc<TextDocument>, step: &Step) -> Option<Steps>;
}
