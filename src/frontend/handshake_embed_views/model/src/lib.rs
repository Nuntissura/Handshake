//! What an embed in a note shows, as plain data. Who loads it and who draws it both use this crate; neither knows the
//! other. Sizes are logical pixels.

mod pixels;
mod size;

pub use pixels::{decode, Pixels};
pub use size::{asked_size, fit, Asked};

use std::ops::Range;
use std::sync::Arc;

pub use handshake_embed_views_core::album_view::ALBUM_COLUMNS;
pub use handshake_embed_views_core::slideshow_view::SlideshowViewState;

/// Between the pictures of an album.
pub const ALBUM_GAP: f32 = 8.0;
/// Around an enlarged picture, for its name and the button that closes it.
pub const ENLARGED_MARGIN: f32 = 56.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Picture {
    /// The number that the window asks the pixels with. None while they are on their way; the place is kept free.
    pub image: Option<u32>,
    pub width: f32,
    pub height: f32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Failure {
    /// For the person who reads the note.
    pub why: String,
    /// Trying again may help.
    pub retry: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum View {
    Loading,
    Failed(Failure),
    Ready(Picture),
}

/// One picture of several.
#[derive(Clone, Debug, PartialEq)]
pub struct Tile {
    pub name: String,
    pub view: View,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mark {
    Bold,
    Italic,
    Code,
    Strike,
    Link,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Look {
    Heading(u8),
    Text,
    Code,
    /// A line across; its text is empty.
    Rule,
}

/// One paragraph of an embedded note.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Line {
    pub look: Look,
    /// How deep it stands in lists.
    pub depth: u8,
    /// How deep it stands in quotes.
    pub quote: u8,
    /// The sign before the first line of a list item.
    pub sign: Option<String>,
    pub text: String,
    /// In order of their beginning; they may lie inside each other.
    pub marks: Vec<(Range<usize>, Mark)>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Shown {
    Loading,
    Failed(Failure),
    Picture(Picture),
    /// The still picture of a video, when there is one.
    Video(View),
    Album(Vec<Tile>),
    /// One picture of several at a time; `at` counts from 0.
    Slideshow { at: usize, count: usize, tile: Tile },
    /// A note, or the part of it that was asked for. `more`: it goes on.
    Note { lines: Arc<Vec<Line>>, more: bool },
    /// A file that is shown in a view of its own.
    File,
    /// A picture on the web. It is not loaded by showing the note.
    Web,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Embed {
    /// What a person calls it: the name of the file, the title of the note, the words the author gave it.
    pub name: String,
    pub shown: Shown,
    /// Something the reader should know besides, for example that two files have this name.
    pub hint: Option<String>,
}

/// The picture at its full size, above the page.
#[derive(Clone, Debug, PartialEq)]
pub struct Enlarged {
    pub tile: Tile,
}

/// What a person, or a tool for them, does with an embed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EmbedAct {
    Open,
    Remove,
    Retry,
    Previous,
    Next,
    /// Show the picture with this number in the embed at its full size.
    Enlarge(usize),
}
