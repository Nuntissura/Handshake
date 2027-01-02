//! What a part may ask of the window while it handles something.

use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use handshake_menus::Spot;
use handshake_shell_backend::Backend;
use handshake_shell_window::{ClipboardFiles, CursorShape, EventTime, Origin};
use kumihimo_ui::design::Design;
use kumihimo_ui::geom::Point;
use kumihimo_ui::text::Text;

use crate::MotionPreference;

/// Something another part can open, for example a line of a file named in the terminal.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum OpenTarget {
    /// A file, at a line and column counted from 1.
    File { path: PathBuf, line: Option<u32>, column: Option<u32> },
    /// Anything else, by the id that the backend gives it.
    Record { kind: String, id: String },
    /// A terminal that starts in this folder.
    Terminal { folder: PathBuf },
    /// A search in the files of this folder.
    Search { folder: PathBuf },
    /// What changed from one file to the other.
    Compare { old: PathBuf, new: PathBuf },
}

/// Asks for a frame of the window, from any thread. Many asks before a frame become one.
#[derive(Clone)]
pub struct PartWaker(Arc<dyn Fn() + Send + Sync>);

impl PartWaker {
    pub fn new(wake: impl Fn() + Send + Sync + 'static) -> Self {
        Self(Arc::new(wake))
    }

    pub fn wake(&self) {
        (self.0)();
    }
}

/// The clipboard of Windows as the window gives it to parts.
pub trait WindowClipboard {
    fn read(&self) -> Result<Option<String>, &'static str>;
    /// Only for input of the person; a model's is refused.
    fn write(&self, text: &str) -> Result<(), &'static str>;
    fn read_files(&self) -> Result<Option<ClipboardFiles>, &'static str>;
    /// Only for input of the person; a model's is refused.
    fn write_files(&self, files: &ClipboardFiles) -> Result<(), &'static str>;
}

/// What a part asked for during one call. The window carries it out after it.
#[derive(Debug, Default)]
pub struct Wishes {
    pub redraw: bool,
    pub cursor: Option<CursorShape>,
    pub show: Option<&'static str>,
    pub reveal: Option<&'static str>,
    pub hide: bool,
    pub open: Option<OpenTarget>,
    pub carry: Option<Vec<OpenTarget>>,
    pub run: Option<&'static str>,
    pub menu: Option<(Spot, Point, Vec<&'static str>)>,
    pub close_window: bool,
}

/// The window, for the length of one call.
pub struct PartContext<'a> {
    /// When it happened. A clock that only goes forward.
    pub at: EventTime,
    /// Who did it: the person, a model or another program.
    pub origin: Origin,
    /// The same as in [`crate::PartFrame`]: text fields measure text when a key moves their caret.
    pub design: &'a Design,
    pub text: &'a mut Text,
    pub motion: MotionPreference,
    /// The person's backend: who is signed in, whether it answers, and requests to it. Also without one, a part works.
    pub backend: &'a Rc<Backend>,
    clipboard: &'a dyn WindowClipboard,
    wishes: Wishes,
}

impl<'a> PartContext<'a> {
    pub fn new(
        at: EventTime,
        origin: Origin,
        design: &'a Design,
        text: &'a mut Text,
        motion: MotionPreference,
        backend: &'a Rc<Backend>,
        clipboard: &'a dyn WindowClipboard,
    ) -> Self {
        Self { at, origin, design, text, motion, backend, clipboard, wishes: Wishes::default() }
    }

    /// Draw again. Only needed after [`crate::PartInput::PointerMoved`] and `PointerLeft`.
    pub fn redraw(&mut self) {
        self.wishes.redraw = true;
    }

    /// The pointer's shape, until it moves again.
    pub fn cursor(&mut self, shape: CursorShape) {
        self.wishes.cursor = Some(shape);
    }

    /// Show the part with this id and give it the keyboard.
    pub fn show(&mut self, part: &'static str) {
        self.wishes.show = Some(part);
    }

    /// Show the part with this id beside the one with the keyboard, which stays where it is.
    pub fn reveal(&mut self, part: &'static str) {
        self.wishes.reveal = Some(part);
    }

    /// Hide this part, when it is shown above the others.
    pub fn hide(&mut self) {
        self.wishes.hide = true;
    }

    /// Have the part that can open it do so.
    pub fn open(&mut self, target: OpenTarget) {
        self.wishes.open = Some(target);
    }

    /// Begin to drag this out of the part, while the button of the pointer is down. From now on the parts under the pointer
    /// get [`crate::PartInput::Carried`] and [`crate::PartInput::Dropped`], and this part hears no more of this press.
    pub fn carry(&mut self, what: Vec<OpenTarget>) {
        self.wishes.carry = Some(what);
    }

    /// Run this command of `handshake_shortcuts` after this call, as if its keys were pressed where the person works. A part
    /// above the others that also hides itself gives the keyboard back first.
    pub fn run(&mut self, command: &'static str) {
        self.wishes.run = Some(command);
    }

    /// Open the menu of this spot at a point of the part, for the right mouse button or the three dots. `without`: commands
    /// that do not fit what is there now.
    pub fn menu(&mut self, spot: Spot, at: Point, without: &[&'static str]) {
        self.wishes.menu = Some((spot, at, without.to_vec()));
    }

    /// Run something for a part inside this one, whose top left is `corner`: the place of a menu it asks for is moved there.
    pub fn inside<T>(&mut self, corner: Point, run: impl FnOnce(&mut Self) -> T) -> T {
        let before = self.wishes.menu.take();
        let done = run(self);
        match &mut self.wishes.menu {
            Some((_, at, _)) => *at = Point::new(at.x + corner.x, at.y + corner.y),
            none => *none = before,
        }
        done
    }

    /// Ask to close the window: every part is asked again with [`crate::Part::closing`].
    pub fn close_window(&mut self) {
        self.wishes.close_window = true;
    }

    /// The text on the clipboard of Windows.
    ///
    /// # Errors
    ///
    /// A code, for example while another program holds the clipboard.
    pub fn paste(&self) -> Result<Option<String>, &'static str> {
        self.clipboard.read()
    }

    /// Put text on the clipboard of Windows. Works while handling input of the person, once for one input.
    ///
    /// # Errors
    ///
    /// A code, for example for a model's input.
    pub fn copy(&self, text: &str) -> Result<(), &'static str> {
        self.clipboard.write(text)
    }

    /// The files on the clipboard of Windows, from this program or another one.
    ///
    /// # Errors
    ///
    /// As [`paste`](Self::paste).
    pub fn paste_files(&self) -> Result<Option<ClipboardFiles>, &'static str> {
        self.clipboard.read_files()
    }

    /// Put files on the clipboard of Windows, for this program and others. Works as [`copy`](Self::copy) does.
    ///
    /// # Errors
    ///
    /// As [`copy`](Self::copy).
    pub fn copy_files(&self, files: &ClipboardFiles) -> Result<(), &'static str> {
        self.clipboard.write_files(files)
    }

    /// For the window: what was asked.
    pub fn into_wishes(self) -> Wishes {
        self.wishes
    }
}
