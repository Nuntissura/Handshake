//! What belongs to the whole window and not to one part: the saved layout, the motion setting and the end.

pub use handshake_app_state_motion::MotionPreference;

use crate::PartWaker;

/// Which parts are shown and how the window is divided, to save and to put back.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Layout {
    /// The ids of the parts beside each other, from the left: one or two.
    pub beside: Vec<String>,
    /// The share of the left one, between 0 and 1.
    pub share: f32,
    /// The id of the one with the keyboard.
    pub focus: String,
}

/// Keeps what outlives the window. Called on the window's thread: never wait, but in [`WindowKeeper::ending`].
pub trait WindowKeeper {
    /// Called once. Wake it when there is a layout to put back, or the motion setting changed.
    fn started(&mut self, waker: PartWaker) {
        let _ = waker;
    }

    /// Asked at every frame and input.
    fn motion(&self) -> MotionPreference {
        MotionPreference::Normal
    }

    /// A layout to put back now, given once: a saved one, after signing in. Ids that no part has are left out.
    fn restore(&mut self) -> Option<Layout> {
        None
    }

    /// Whether the work of a person may be seen and used now. While it may not, the window shows only its sign-in page.
    /// Asked after [`restore`](Self::restore).
    fn is_open(&self) -> bool {
        true
    }

    /// True once after the person whose work was open left it: then every part forgets what belongs to them. Asked after
    /// [`restore`](Self::restore).
    fn person_left(&mut self) -> bool {
        false
    }

    /// The person changed the layout. Dragging the divider counts once, when it is let go.
    fn changed(&mut self, layout: &Layout) {
        let _ = layout;
    }

    /// Whether the part with this id is a list that fits in the narrow side, such as the tree of files. Lists and other
    /// parts do not take each other's side.
    fn is_list(&self, part: &str) -> bool {
        let _ = part;
        false
    }

    /// The window closes now, whatever this does: send what is unsaved, within a second.
    fn ending(&mut self) {}
}

/// Keeps nothing.
pub struct NoKeeper;

impl WindowKeeper for NoKeeper {}
