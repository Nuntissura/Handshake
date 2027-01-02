//! The host of the parts of the product window.
//!
//! [`PartHost`] holds the parts, divides the window among those that are shown, draws them as one frame and routes what
//! the window gets to the part it is for. Two parts stand beside each other with a divider that can be dragged, and one
//! can lie above them. Keys of the window itself: F6 and Shift+F6 go to the next and the previous part, Ctrl+F6 puts the
//! next hidden part in the place of this one, Escape closes the part above. Every other key is looked up in the
//! shortcuts, which `open` gets, and goes to the part when it is none there.
//!
//! While the keeper says that nobody's work may be seen, only the part "account" is shown, and no other part gets input
//! or commands.
//!
//! The program calls it on the window's thread, with its loop's events; it never waits.

mod access;
mod draw;
mod fonts;
mod keys;
mod menus;
mod route;
mod state;

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use handshake_shell_accessibility::{AccessRequest, SemanticFrame};
use handshake_shell_backend::Backend;
use handshake_shell_input::{FocusBy, InputEvent, InputTracker};
use handshake_shell_part::{Part, PartFrame, PartWaker, WindowKeeper};
use handshake_shell_surface::{ContentRefusal, Shell};
use handshake_shell_window::{
    CommandSource, DispatchedWake, Event, WakeLane, WindowCommand, WindowEvent, WindowKey,
};
use handshake_shortcuts::Shortcuts;
use handshake_vulkan_renderer::RecordAborted;
use handshake_window_painter::painter;

pub use menus::MenuSource;
use state::State;

/// Command numbers of this crate begin here; the program counts its own from 1.
const FIRST_COMMAND: u64 = 1 << 32;

/// Stands in for a part that went, for the events until the window is closed.
struct Gone;

impl Part for Gone {
    fn id(&self) -> &'static str {
        "gone"
    }

    fn title(&self) -> String {
        String::new()
    }

    fn draw(&mut self, _: &mut PartFrame<'_>) {}
}

/// The parts of one window.
pub struct PartHost {
    state: Rc<RefCell<State>>,
    window: WindowKey,
    lane: WakeLane,
    /// Frames asked for after a time. Apart, because a later request replaces an earlier one of the same lane.
    timer: WakeLane,
    calls: WakeLane,
}

impl PartHost {
    /// Put the parts into `window`, before it is first shown. The first two that stand beside others are shown.
    ///
    /// # Errors
    ///
    /// A code: no readable font, or the window took no content.
    pub fn open(
        shell: &Shell<'_>,
        window: WindowKey,
        parts: Vec<Box<dyn Part>>,
        keeper: Box<dyn WindowKeeper>,
        shortcuts: Rc<RefCell<Shortcuts>>,
        menus: MenuSource,
        backend: Rc<Backend>,
        [lane, timer, calls]: [WakeLane; 3],
    ) -> Result<Self, &'static str> {
        let scale = shell.control().window_state(window).map_or(1.0, |state| state.scale.factor());
        let mut state = State::new(scale, parts, keeper, shortcuts, backend, fonts::text()?);
        state.set_menus(menus);
        let call = calls.waker();
        state.backend.woken_with(move || {
            let _ = call.wake(0);
        });
        // The first look at the backend.
        let _ = calls.request(0, Duration::ZERO);
        let waker = lane.waker();
        let waker = PartWaker::new(move || {
            let _ = waker.wake(0);
        });
        state.keeper.started(waker.clone());
        for slot in &mut state.slots {
            slot.part.started(waker.clone());
        }
        let state = Rc::new(RefCell::new(state));
        let drawn = state.clone();
        let content = painter(move |info, extent, anew| match drawn.try_borrow_mut() {
            Ok(mut state) => state.frame(info.reserved_bytes, (extent.width, extent.height), anew),
            Err(_) => Err(RecordAborted),
        });
        shell.set_content(window, content).map_err(|refusal| match refusal {
            ContentRefusal::AlreadyInstalled => "content.already_installed",
            ContentRefusal::Window(refusal) => refusal.code(),
        })?;
        Ok(Self { state, window, lane, timer, calls })
    }

    pub fn window(&self) -> WindowKey {
        self.window
    }

    /// Whether this is a wake of this host: a part has something new, or asked for a frame after a time.
    pub fn owns(&self, wake: &DispatchedWake<'_>) -> bool {
        [&self.lane, &self.timer, &self.calls].iter().any(|lane| wake.lane() == lane.id())
    }

    /// Take a wake that it owns. Says whether a part asks to close the window.
    pub fn woken(&self, shell: &Shell<'_>, wake: &DispatchedWake<'_>, tracker: &RefCell<InputTracker>) -> bool {
        if wake.inside_host_call() {
            let lane = [&self.timer, &self.calls].into_iter().find(|lane| wake.lane() == lane.id()).unwrap_or(&self.lane);
            let _ = lane.request(0, Duration::from_millis(1));
            return false;
        }
        if wake.lane() == self.calls.id() {
            self.state.borrow_mut().follow_backend(shell.control());
            // A part's own call can have ended.
            self.state.borrow_mut().woken(shell.control());
            return self.settle(shell, tracker, FocusBy::Host);
        }
        let _ = shell.damage(self.window);
        self.state.borrow_mut().woken(shell.control());
        self.settle(shell, tracker, FocusBy::Host)
    }

    /// The window closes now. The parts go while the session still holds, because some end work of their own then.
    pub fn ending(&self) {
        let mut state = self.state.borrow_mut();
        for slot in &mut state.slots {
            slot.part = Box::new(Gone);
        }
        state.backend.end();
        state.keeper.ending();
    }

    /// Follow an event of the loop, with the typed input made of it. Says whether a part asks to close the window.
    pub fn event(&self, shell: &Shell<'_>, event: &Event, typed: &[InputEvent], tracker: &RefCell<InputTracker>) -> bool {
        let Event::Window { window, event } = event else {
            return false;
        };
        if *window != self.window {
            return false;
        }
        let control = shell.control();
        {
            let mut state = self.state.borrow_mut();
            for input in typed {
                state.input(control, input);
            }
            match event {
                WindowEvent::ScaleChanged { to, .. } | WindowEvent::Resized { scale: to, .. } => {
                    state.scale = to.factor();
                }
                WindowEvent::FocusChanged { focused } => state.keyboard(control, *focused),
                WindowEvent::FilesDropped(files) => state.files(control, files),
                _ => {}
            }
        }
        let by = typed.last().map_or(FocusBy::Host, FocusBy::Input);
        self.settle(shell, tracker, by)
    }

    /// Carry out what an assistive tool or a model asked for. Says whether a part asks to close the window.
    pub fn request(&self, shell: &Shell<'_>, request: &AccessRequest, tracker: &RefCell<InputTracker>) -> bool {
        if request.window() != self.window {
            return false;
        }
        self.state.borrow_mut().request(shell.control(), request);
        self.settle(shell, tracker, request.focus_by().unwrap_or(FocusBy::OtherProgram))
    }

    /// Whether the window may close now. A part that wants to ask first is shown and has the keyboard.
    pub fn may_close(&self, shell: &Shell<'_>, tracker: &RefCell<InputTracker>) -> bool {
        let may = self.state.borrow_mut().may_close(shell.control());
        if !may {
            self.settle(shell, tracker, FocusBy::Host);
        }
        may
    }

    /// The nodes of every shown part, once after each frame that was drawn.
    pub fn accessibility(&self, title: &str) -> Option<SemanticFrame> {
        self.state.borrow_mut().accessibility(title)
    }

    /// After every call into parts: the text focus and its caret, the pointer's shape and the next frame.
    fn settle(&self, shell: &Shell<'_>, tracker: &RefCell<InputTracker>, by: FocusBy<'_>) -> bool {
        let control = shell.control();
        let requests = {
            let mut tracker = tracker.borrow_mut();
            let mut state = self.state.borrow_mut();
            state.keep(control);
            let wanted = state.text_focus();
            let now = wanted.as_ref().map(|focus| (focus.target, focus.accepts_ime));
            if now != state.given {
                // What the input method had begun ends in the field that it was for.
                if let Ok(ended) = tracker.focus_text(self.window, wanted, by, control.now()) {
                    state.given = now;
                    for input in &ended {
                        state.input(control, input);
                    }
                }
            } else if let Some(focus) = wanted {
                let _ = tracker.move_caret(self.window, focus.target, focus.caret);
            }
            tracker.take_requests()
        };
        for (window, request) in requests {
            let _ = control.command(&self.source(), window, request.command());
        }
        let todo = std::mem::take(&mut self.state.borrow_mut().todo);
        if let Some(shape) = todo.cursor {
            let _ = control.command(&self.source(), self.window, WindowCommand::SetCursor(shape));
        }
        if let Some(after) = todo.again {
            let _ = self.timer.request(0, after);
        }
        if todo.redraw {
            let _ = shell.damage(self.window);
        }
        todo.close
    }

    fn source(&self) -> CommandSource {
        let mut state = self.state.borrow_mut();
        state.commands += 1;
        CommandSource::host(FIRST_COMMAND + state.commands)
    }
}
