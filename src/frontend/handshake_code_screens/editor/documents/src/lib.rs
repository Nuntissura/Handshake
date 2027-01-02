//! The files that are open in the code editor of the new window, without a screen.
//!
//! # Public interface
//!
//! - [`form`]: reading a file in its encoding, or in one that the person chose, and writing it back in the same form.
//!   A file that another program changed is never written over.
//! - [`viewer`]: in which view a file opens, and the lines of the view byte by byte.
//! - [`Recent`]: the order for Ctrl+Tab and for the files opened lately.

pub mod form;
mod recent;
pub mod viewer;

pub use recent::Recent;
