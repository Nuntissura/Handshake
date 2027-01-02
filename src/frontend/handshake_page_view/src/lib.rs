//! Draws a page of the new window that is given as data.
//!
//! A part of Handshake implements [`Page`]: [`Page::blocks`] says what stands on it, [`Page::act`] gets what a person or
//! a model did. [`part`] makes it a part of the product window. [`PageView`] draws it with the controls of Kumihimo and
//! does what every page needs: lines that wrap, scrolling, the focus with Tab, text fields, lists to choose from, and a
//! question before a button that has one. A part with more than one page beside each other holds a view for each.
//!
//! Ids are in lower case with digits, `-` and `.`, at least two parts, and each one only once on a page.

mod area;
mod block;
mod choose;
mod draw;
mod grid;
mod part;
mod rows;
mod view;

pub use block::{
    Act, Area, Ask, Bar, Block, Button, Card, Choice, Field, Head, Lanes, List, Look, Mark, Page, Row, Table, Wish, Words,
};
pub use document_state::Actor;
pub use handshake_shell_part::{OpenTarget, PartWaker, Place};
pub use handshake_shortcuts::{Chord, Command, Context};
pub use part::{part, part_up_to};
pub use view::PageView;
