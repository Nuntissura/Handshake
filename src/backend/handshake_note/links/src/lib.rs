//! Links between notes, in the exact text and without a store: which note, heading or block a link means, how a link is
//! written, which places change when one of these gets another name or place, and where a text names a note without a
//! link. Names are compared as Obsidian does it: without regard to capitals, and a title alone is enough.

mod asked;
mod files;
mod link;
mod mentions;
mod names;
mod relink;
mod spots;

pub use asked::{
    FromNote, LinkMentions, LinkedNotes, Mention, Place, RenameBlock, RenameHeading, SpotFound, SpotKind, Spots, Tag,
};
pub use files::{is_address, FilesMoved};
pub use link::{links, write, Form, Link, Paths, Spot, Style};
pub use mentions::{linked, mentions};
pub use names::{title_key, Found, Named, Names};
pub use relink::{Edit, Move, Relink, SpotMove};
pub use spots::{around, blocks, clean, find_heading, headings, section, Block, Heading};
