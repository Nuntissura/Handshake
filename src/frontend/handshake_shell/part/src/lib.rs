//! What a part of the product window implements: the code editor, the terminal, the files, the settings.
//!
//! A part gets an area of the window and knows nothing else of it. It draws a Kumihimo display list in logical pixels of
//! its own area (0,0 is its top left), takes its input in the same pixels, and describes itself to assistive tools with
//! Kumihimo's semantic tree. The window (crate `handshake_shell_parts`) divides the space, draws all parts as one frame
//! within the window's memory allowance, and routes input, focus and closing. A part never touches the graphics device.
//!
//! ```ignore
//! struct Hello { panel: Panel, clicks: u32 }
//! impl Part for Hello {
//!     fn id(&self) -> &'static str { "hello" }
//!     fn title(&self) -> String { "Hello".into() }
//!     fn draw(&mut self, f: &mut PartFrame<'_>) {
//!         let ui = Interaction::default();
//!         let inputs = PanelInputs { state_rev: self.clicks.into(), ui: &ui, viewport: f.area(), scale: f.scale, design: f.design, author_ids: None };
//!         let label = format!("Pressed {} times", self.clicks);
//!         let _ = self.panel.update_with(inputs, f.text, |b| { widgets::button(b, "hello.button", &label, true); });
//!         f.list.items.extend_from_slice(&self.panel.display_list().items);
//!     }
//!     fn input(&mut self, input: &PartInput<'_>, _: &mut PartContext<'_>) {
//!         if let PartInput::PointerDown { .. } = input { self.clicks += 1; }
//!     }
//!     fn accessibility(&self, tree: &mut PartTree) { tree.panel(&self.panel.semantic(1000)); }
//! }
//! ```
//!
//! Mounting is one line in the list of parts of the program (`handshake_shell/shell/src/mounted.rs`). Calls come on the
//! window's thread: never wait in them. Work runs on threads of the part, which ask for a frame with a [`PartWaker`].

mod context;
mod input;
mod tree;
mod window;

use std::time::Duration;

pub use context::{OpenTarget, PartContext, PartWaker, Wishes, WindowClipboard};
pub use handshake_menus::Spot;
pub use handshake_shell_backend as backend;
pub use handshake_shell_accessibility as accessibility;
pub use handshake_shell_input::{CaretPlace, LogicalRect};
pub use handshake_shell_window::{ClipboardFiles, CursorShape};
pub use input::{key_of, PartInput, WHEEL_LINE};
pub use kumihimo_ui as kumihimo;
pub use tree::{node_key, PartAction, PartTree};
pub use window::{Layout, MotionPreference, NoKeeper, WindowKeeper};

pub use handshake_shortcuts as shortcuts;

use handshake_shortcuts::{Command, Context};
use kumihimo_ui::design::Design;
use kumihimo_ui::display::{DisplayList, ImageId};
use kumihimo_ui::geom::{Rect, Scale};
use kumihimo_ui::paint::ImageRef;
use kumihimo_ui::text::Text;
use serde_json::Value as Json;

/// Where a part is shown.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Place {
    /// Beside the other parts, over the whole height of the window.
    #[default]
    Beside,
    /// Above the others, centred near the top, in at most this many logical pixels: a list to choose from, a question.
    /// It is shown with [`PartContext::show`] and goes with Escape or [`PartContext::hide`].
    Above { width: f32, height: f32 },
    /// In the corner at the bottom right, above everything, while [`Part::height`] is not 0. It never gets the keyboard.
    Corner { width: f32 },
    /// Under the menus, centred, in at most this many logical pixels, and always there while somebody's work is open. The
    /// parts beside each other begin below its [`Part::strip`]; what is higher than that lies over them. It can have the
    /// keyboard. [`PartContext::hide`] gives that back to the part that had it before, and this one stays; Escape reaches
    /// it like any other key. One part of the window has this place.
    Top { width: f32 },
}

impl Place {
    pub fn is_corner(self) -> bool {
        matches!(self, Self::Corner { .. })
    }

    pub fn is_top(self) -> bool {
        matches!(self, Self::Top { .. })
    }
}

/// Whether a part lets the window close.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Closing {
    /// Nothing is lost.
    Ready,
    /// It asks the person first, in its own area: it is shown and focused, and calls [`PartContext::close_window`] once
    /// that is answered.
    Asks,
}

/// The text field of a part that has the keyboard.
#[derive(Clone, Copy, Debug)]
pub struct PartText {
    /// Which field: the accessibility key of its node ([`node_key`] of its author id).
    pub field: accessibility::NodeKey,
    /// Whether it takes composed text (Japanese, Chinese). Not for a password.
    pub accepts_ime: bool,
    /// Its caret and the visible field, in logical pixels of the part.
    pub caret: CaretPlace,
}

/// One frame of one part.
pub struct PartFrame<'a> {
    /// Width and height in logical pixels. What lies outside is not shown.
    pub size: (f32, f32),
    /// Pixels of the screen to a logical one.
    pub scale: Scale,
    /// Colours, sizes and styles of text.
    pub design: &'a Design,
    /// Shapes and measures text; its fonts and caches are shared by the whole window.
    pub text: &'a mut Text,
    /// What is drawn, in order.
    pub list: &'a mut DisplayList,
    /// The part has the keyboard.
    pub focused: bool,
    /// Whether the person wants less motion: then nothing moves, it is at its end at once.
    pub motion: MotionPreference,
    /// Ask for the next frame after this time (a blinking caret, scrolling while dragging). None: when something changes.
    pub again: Option<Duration>,
}

impl PartFrame<'_> {
    /// The whole area.
    pub fn area(&self) -> Rect {
        Rect::xywh(0.0, 0.0, self.size.0, self.size.1)
    }
}

/// A part of the product window. Only the name and the drawing are required.
pub trait Part {
    /// Its stable name: lower case, digits and hyphens. Author ids of its nodes begin with it and a dot.
    fn id(&self) -> &'static str;

    /// What a person calls it.
    fn title(&self) -> String;

    fn place(&self) -> Place {
        Place::Beside
    }

    /// How high it is now, for [`Place::Corner`] and [`Place::Top`]; 0 while it has nothing to show. Asked before and
    /// after every frame.
    fn height(&self) -> f32 {
        0.0
    }

    /// The part of its height that stays free for it, for [`Place::Top`]. Asked like the height.
    fn strip(&self) -> f32 {
        0.0
    }

    /// Called once, before the first frame. The waker asks for a frame from any thread.
    fn started(&mut self, waker: PartWaker) {
        let _ = waker;
    }

    /// A waker of the window was used, by this part or another one: take what is ready, for example close the window after
    /// saving.
    fn woken(&mut self, context: &mut PartContext<'_>) {
        let _ = context;
    }

    /// Called at the start, after every sign-in and sign-out, and when the backend went away or answers again: look at
    /// `context.backend`. What belongs to a person who is no longer signed in must go.
    fn backend_changed(&mut self, context: &mut PartContext<'_>) {
        let _ = context;
    }

    /// The person logged out, or another one signed in: nothing that was typed, opened or found here may stay. A session
    /// that ended by itself does not count, because then the same person can go on.
    fn person_left(&mut self) {}

    /// Draw what it shows now.
    fn draw(&mut self, frame: &mut PartFrame<'_>);

    /// A key that is no shortcut, text, the pointer or the focus. A new frame follows by itself, but for a pointer that only moves
    /// ([`PartContext::redraw`]).
    fn input(&mut self, input: &PartInput<'_>, context: &mut PartContext<'_>) {
        let _ = (input, context);
    }

    /// The field that is typed into, when there is one. Asked after every input and frame.
    fn text_focus(&self) -> Option<PartText> {
        None
    }

    /// Describe what the last frame showed.
    fn accessibility(&self, tree: &mut PartTree) {
        let _ = tree;
    }

    /// What an assistive tool or a model asked of one of its nodes. Do the same as for the pointer or the keys.
    fn action(&mut self, action: &PartAction<'_>, context: &mut PartContext<'_>) {
        let _ = (action, context);
    }

    /// The commands of `handshake_shortcuts` that it carries out. Asked once.
    fn runs(&self) -> &[&'static str] {
        &[]
    }

    /// Where the person works in it now, by the names of `handshake_shortcuts::NAMES`.
    fn key_context(&self) -> Context {
        Context::default()
    }

    /// Carry out a command of [`Part::runs`]. The part with the keyboard is asked first, then the others. False: not
    /// now, and the key goes on as if it were no shortcut.
    fn run(&mut self, command: &'static Command, args: Option<&Json>, context: &mut PartContext<'_>) -> bool {
        let _ = (command, args, context);
        false
    }

    /// True while it records a shortcut: then it gets every key, and none runs a command.
    fn records(&self) -> bool {
        false
    }

    /// Open this, if it can; the first part that says yes is shown.
    fn open(&mut self, target: &OpenTarget, context: &mut PartContext<'_>) -> bool {
        let _ = (target, context);
        false
    }

    /// A picture that its display list names. Numbers below 2^24, its own.
    fn image(&self, image: ImageId) -> Option<ImageRef<'_>> {
        let _ = image;
        None
    }

    /// The window is asked to close.
    fn closing(&mut self) -> Closing {
        Closing::Ready
    }
}
