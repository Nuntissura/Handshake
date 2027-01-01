//! State of the source control screen, without drawing and without network.
//!
//! [`SourceControl`] is the whole screen: it turns what a person does into [`Request`]s, takes the answers, and says
//! what to ask next. The other parts can also be used alone: the code editor uses [`Markers`], [`BlameView`] and
//! [`conflict_markers`], and the merge view uses [`Merge`].

mod blame;
mod changes;
pub mod conflict_markers;
mod graph;
mod markers;
mod merge;
mod message;
mod screen;
mod selection;

pub use blame::{ago, BlameView};
pub use changes::{same_file_key, Changes, Code, Entry, Group, Row, Status, TreeLine};
pub use graph::{Graph, GraphRow, Lanes, Segment, Travel};
pub use markers::{Marker, MarkerKind, Markers, TextEdit};
pub use merge::{Choice, Merge, Region, RegionKind, WholeSideOnly};
pub use message::{Drafts, Message, Recall};
pub use screen::{Ask, Busy, Question, Reply, RepositoryView, Request, SourceControl};
pub use selection::Selection;
