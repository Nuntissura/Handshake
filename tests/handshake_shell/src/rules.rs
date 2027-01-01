//! Who may do what in a real window loop: the person, a model, another program. One loop, step by step.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use handshake_shell_input::{
    CaretPlace, Composition, FocusBy, FocusRefusal, Input, InputEvent, InputTracker, LogicalRect, ModelInput,
    ModelRefusal, TextFocus, TextTarget, TypedText,
};
use handshake_shell_window::{
    run as run_loop, Attribution, ClipboardError, CommandSource, Control, CursorShape, DispatchedWake, Event,
    FrameOutcome, InputStamp, LogicalSize, LoopConfig, Origin, PhysicalPosition, Placement, Refusal, ShellHost, WakeLane,
    WindowClass, WindowCommand, WindowEvent, WindowKey, WindowSpec,
};
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetActiveWindow, SetKeyboardState, VK_MENU};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    PostMessageW, WM_CHAR, WM_DROPFILES, WM_IME_COMPOSITION, WM_IME_ENDCOMPOSITION, WM_IME_STARTCOMPOSITION, WM_KEYDOWN,
    WM_KEYUP, WM_KILLFOCUS, WM_NCACTIVATE, WM_SETFOCUS, WM_SYSKEYDOWN,
};

use crate::{check, clip, wide};

const MODEL: Attribution = Attribution { actor: 7, session: 8, correlation: 9 };
const FIELD: TextTarget = TextTarget(1);
const DROPPED: &str = "C:\\dropped\\file.txt";

#[derive(Default)]
struct Rules {
    lane: RefCell<Option<WakeLane>>,
    /// The window the person works in, and another one.
    keys: RefCell<Vec<WindowKey>>,
    handles: RefCell<Vec<isize>>,
    step: Cell<u32>,
    tracker: RefCell<InputTracker>,
    inputs: RefCell<Vec<InputEvent>>,
    /// Stamps of the posted key, and every key and text event as a log would print it.
    stamps: RefCell<Vec<InputStamp>>,
    printed: RefCell<Vec<String>>,
    dropped: RefCell<Vec<PathBuf>>,
    /// The text events, and whether each counts as the person's.
    texts: RefCell<Vec<(String, bool)>>,
}

/// Windows says of every message that it is from the keyboard. No hardware key reaches a hidden desktop, so this stands
/// for one; a text message must not count by it.
static KEYBOARD: AtomicBool = AtomicBool::new(false);

unsafe extern "system" fn message_source(source: *mut [i32; 2]) -> i32 {
    // INPUT_MESSAGE_SOURCE: IMDT_KEYBOARD, IMO_HARDWARE.
    *source = [1, 1];
    i32::from(KEYBOARD.load(Ordering::SeqCst))
}

fn same<T: PartialEq + std::fmt::Debug>(what: &str, got: T, wanted: T) {
    check(got == wanted, || format!("{what}: {got:?}, not {wanted:?}"));
}

fn show(activate: bool) -> WindowCommand {
    WindowCommand::Show { activate }
}

/// Files dropped on a window, as the system hands them over.
fn dropped_files() -> usize {
    // DROPFILES: where the names begin, the point, whether it is outside the client area, and that the names are wide.
    let mut units: Vec<u16> = vec![20, 0, 5, 0, 5, 0, 0, 0, 1, 0];
    units.extend(wide(DROPPED));
    units.push(0);
    // SAFETY: as many bytes as were allocated; the receiver frees it.
    unsafe {
        let memory = GlobalAlloc(GMEM_MOVEABLE, size_of_val(&units[..]));
        std::ptr::copy_nonoverlapping(units.as_ptr(), GlobalLock(memory).cast(), units.len());
        GlobalUnlock(memory);
        memory as usize
    }
}

impl Rules {
    fn key(&self, at: usize) -> WindowKey {
        self.keys.borrow()[at]
    }

    /// Put messages into the first window's queue, as another program can.
    fn post(&self, messages: &[(u32, usize, isize)]) {
        let window = self.handles.borrow()[0] as HWND;
        for (message, first, second) in messages {
            // SAFETY: plain values, to a window of this thread.
            unsafe { PostMessageW(window, *message, *first, *second) };
        }
    }

    fn in_front(&self, at: usize) -> bool {
        // SAFETY: no arguments.
        unsafe { GetActiveWindow() as isize == self.handles.borrow()[at] }
    }

    fn place(scroll_y: f64) -> CaretPlace {
        CaretPlace {
            viewport: LogicalRect { x: 0.0, y: 0.0, width: 150.0, height: 80.0 },
            caret: LogicalRect { x: 12.0, y: 40.0, width: 1.0, height: 14.0 },
            scroll_x: 0.0,
            scroll_y,
        }
    }

    /// The input method's requests to the window; each must be taken.
    fn carry_out(&self, control: &Control) {
        for (window, request) in self.tracker.borrow_mut().take_requests() {
            same("an input method request", control.command(&CommandSource::host(0), window, request.command()), Ok(()));
        }
    }

    /// The person works in the first window. A model may not touch it, its place, or the clipboard.
    fn a_model(&self, control: &Control) {
        let first = self.key(0);
        let host = CommandSource::host(1);
        same("the shell itself may not activate", control.command(&host, first, show(true)), Err(Refusal::NeedsOperator));
        let launch = control.take_launch_source(2).expect("the person's launch");
        same("the person's launch", control.command(&launch, first, show(true)), Ok(()));
        same("a launch counts once", control.command(&launch, self.key(1), show(true)), Err(Refusal::NeedsOperator));
        check(self.in_front(0), || "the launched window is not in front".into());
        clip::put("the person's text");
        for (command, refusal) in [
            (WindowCommand::Hide, Refusal::WouldMoveFocus),
            (WindowCommand::Minimize, Refusal::WouldMoveFocus),
            (WindowCommand::Destroy, Refusal::WouldMoveFocus),
            (WindowCommand::MoveTo(PhysicalPosition::new(5, 5)), Refusal::OperatorsWindow),
            (WindowCommand::SetInnerSize(LogicalSize::new(90.0, 90.0)), Refusal::OperatorsWindow),
            (show(true), Refusal::NeedsOperator),
        ] {
            let what = format!("a model's {command:?}");
            same(&what, control.command(&CommandSource::model(MODEL, 3), first, command), Err(refusal));
        }
        let answer = CommandSource::from_input(&InputStamp::model_action(MODEL, control.now()), 4);
        for source in [&CommandSource::model(MODEL, 5), &answer, &host] {
            same("a clipboard write", control.write_clipboard(source, "other"), Err(ClipboardError::NeedsOperator));
        }
        same("the clipboard", control.read_clipboard(), Ok(Some("the person's text".to_owned())));

        // The shell itself may do the ordinary things.
        let to = PhysicalPosition::new(60, 70);
        let monitor = control.monitors()[0].key;
        for command in [
            WindowCommand::MoveToMonitor(monitor),
            WindowCommand::MoveTo(to),
            WindowCommand::SetInnerSize(LogicalSize::new(240.0, 160.0)),
            WindowCommand::SetCursor(CursorShape::Text),
        ] {
            let what = format!("{command:?}");
            same(&what, control.command(&host, first, command), Ok(()));
        }
        same("its place", control.window_state(first).map(|state| state.outer.origin), Some(to));
        self.post(&[(WM_NCACTIVATE, 1, 0), (WM_SETFOCUS, 0, 0), (WM_KEYDOWN, 0x51, 0x0010_0001)]);
        self.post(&[(WM_DROPFILES, dropped_files(), 0)]);
    }

    /// A key another program posted is not the person's. And a failed copy keeps what was on the clipboard.
    fn another_program(&self, control: &Control) {
        let stamps = self.stamps.borrow();
        check(!stamps.is_empty(), || "the posted key did not arrive".into());
        check(stamps.iter().all(|stamp| stamp.origin() != Origin::OperatorDevice), || {
            format!("a posted key counts as the person's: {stamps:?}")
        });
        let printed = self.printed.borrow();
        check(printed.len() > 1, || "no key and text to print".into());
        for line in printed.iter() {
            check(!["KeyQ", "\"q\"", "\"Q\"", "'q'", "scancode"].iter().any(|typed| line.contains(typed)), || {
                format!("a log line shows what was typed: {line}")
            });
        }
        same("dropped files", self.dropped.borrow().clone(), vec![PathBuf::from(DROPPED)]);
        let Some(stamp) = stamps.last() else { return };
        let source = CommandSource::from_input(stamp, 6);
        clip::refuse_next();
        let refused = control.write_clipboard(&source, "new text");
        check(matches!(refused, Err(ClipboardError::System(_))), || format!("a refused copy: {refused:?}"));
        same("the clipboard after it", control.read_clipboard(), Ok(Some("the person's text".to_owned())));
        same("the next copy", control.write_clipboard(&source, "new text"), Ok(()));
        same("the clipboard then", control.read_clipboard(), Ok(Some("new text".to_owned())));
        // Without a window of ours in front it may bring nothing to the front and copy nothing.
        for at in [1, 0] {
            same("hide", control.command(&CommandSource::host(7), self.key(at), WindowCommand::Hide), Ok(()));
        }
        same("activate", control.command(&source, self.key(1), show(true)), Err(Refusal::NeedsOperator));
        same("copy", control.write_clipboard(&source, "late"), Err(ClipboardError::NeedsOperator));
    }

    /// The person types a letter.
    fn a_person(&self, control: &Control) {
        same("show", control.command(&CommandSource::host(8), self.key(0), show(false)), Ok(()));
        self.texts.borrow_mut().clear();
        KEYBOARD.store(true, Ordering::SeqCst);
        self.post(&[(WM_NCACTIVATE, 1, 0), (WM_SETFOCUS, 0, 0), (WM_KEYDOWN, 0x51, 0x0010_0001)]);
    }

    /// The person presses F5, and another program posts a character right behind it.
    fn a_posted_character(&self) {
        self.post(&[(WM_KEYDOWN, 0x74, 0x003F_0001), (WM_CHAR, usize::from(b'x'), 0x003F_0001)]);
    }

    /// Alt held and 0233 on the numeric keypad: from the keyboard, or from another program.
    fn digits(&self, keyboard: bool) {
        KEYBOARD.store(keyboard, Ordering::SeqCst);
        let mut held = [0u8; 256];
        held[usize::from(VK_MENU)] = 0x80;
        // SAFETY: a buffer of the size the call reads; this thread's own keyboard state.
        unsafe { SetKeyboardState(held.as_ptr()) };
        self.post(&[(WM_SYSKEYDOWN, 0x12, 0x2038_0001), (WM_SYSKEYDOWN, 0x60, 0x2052_0001)]);
        self.post(&[(WM_SYSKEYDOWN, 0x62, 0x2050_0001), (WM_SYSKEYDOWN, 0x63, 0x2051_0001)]);
        self.post(&[(WM_SYSKEYDOWN, 0x63, 0x2051_0001)]);
    }

    /// The person holds Alt and types 2, 3, 3. After the 2 another program posts a press of Alt, which starts the number
    /// again: 33 is the character it then posts.
    fn begun_again(&self, part: u32) {
        KEYBOARD.store(part != 1, Ordering::SeqCst);
        match part {
            0 => self.post(&[(WM_SYSKEYDOWN, 0x12, 0x2038_0001), (WM_SYSKEYDOWN, 0x62, 0x2050_0001)]),
            1 => self.post(&[(WM_SYSKEYDOWN, 0x12, 0x2038_0001)]),
            _ => {
                self.post(&[(WM_SYSKEYDOWN, 0x63, 0x2051_0001), (WM_SYSKEYDOWN, 0x63, 0x2051_0001)]);
                self.post(&[(WM_KEYUP, 0x12, 0xC038_0001u32 as i32 as isize), (WM_CHAR, 0x21, 0x0038_0001)]);
            }
        }
    }

    /// The person releases Alt, and the character comes.
    fn alt_released(&self) {
        KEYBOARD.store(true, Ordering::SeqCst);
        self.post(&[(WM_KEYUP, 0x12, 0xC038_0001u32 as i32 as isize), (WM_CHAR, 0xE9, 0x0038_0001)]);
    }

    fn typed(&self) {
        KEYBOARD.store(false, Ordering::SeqCst);
        // SAFETY: as above.
        unsafe { SetKeyboardState([0u8; 256].as_ptr()) };
        let typed: Vec<_> = self.texts.borrow().iter().map(|(text, own)| (text.to_lowercase(), *own)).collect();
        let wanted = [("q", true), ("x", false), ("é", true), ("é", false), ("!", false)].map(|(text, own)| (text.to_owned(), own));
        same("a key's text, a posted one, Alt+0233, one with posted digits, one begun again", typed, wanted.to_vec());
        self.post(&[(WM_KILLFOCUS, 0, 0)]);
    }

    /// The person composes text with an input method.
    fn compose(&self, control: &Control) {
        let window = self.key(0);
        same("show", control.command(&CommandSource::host(8), window, show(false)), Ok(()));
        let focus = TextFocus { target: FIELD, accepts_ime: true, caret: Self::place(0.0) };
        let focused = self.tracker.borrow_mut().focus_text(window, Some(focus), FocusBy::Host, control.now());
        check(focused.is_ok(), || format!("{focused:?}"));
        self.carry_out(control);
        self.post(&[(WM_NCACTIVATE, 1, 0), (WM_SETFOCUS, 0, 0), (WM_IME_STARTCOMPOSITION, 0, 0), (WM_IME_COMPOSITION, 0, 0)]);
    }

    fn a_model_while_composing(&self, control: &Control) {
        let window = self.key(0);
        let text = ModelInput::Text(TypedText::new("x"));
        let mut tracker = self.tracker.borrow_mut();
        let refused = tracker.model_input(window, MODEL, control.now(), text).map(|_| ());
        same("a model types into it", refused, Err(ModelRefusal::OperatorComposing));
        let taken = tracker.focus_text(window, None, FocusBy::Model(MODEL), control.now()).map(|_| ());
        same("a model takes the focus", taken, Err(FocusRefusal::OperatorComposing));
        same("scroll", tracker.scroll_text(window, FIELD, 0.0, 10.0), Ok(()));
        drop(tracker);
        self.carry_out(control);
        self.post(&[(WM_KILLFOCUS, 0, 0), (WM_IME_ENDCOMPOSITION, 0, 0)]);
    }

    fn ended(&self) {
        let inputs = self.inputs.borrow();
        let count = |wanted: fn(&Composition) -> bool| {
            inputs.iter().filter(|event| matches!(event.input(), Input::Ime(ime) if wanted(&ime.change))).count()
        };
        same("compositions begun", count(|change| *change == Composition::Enabled), 1);
        same("compositions ended", count(|change| *change == Composition::Disabled), 1);
        let results = count(|change| matches!(change, Composition::Commit(_) | Composition::Cancel));
        check(results <= 1, || format!("{results} results of one composition"));
    }
}

impl ShellHost for Rules {
    fn on_event(&self, control: &Control, event: Event) {
        let made = self.tracker.borrow_mut().feed(control.now(), &event);
        self.inputs.borrow_mut().extend(made);
        self.carry_out(control);
        let printed = format!("{event:?}");
        match event {
            Event::LoopStarted => {
                *self.lane.borrow_mut() = Some(control.open_wake_lane().expect("a lane"));
                for at in [40, 300] {
                    let spec = WindowSpec {
                        title: "hsk check rules".to_owned(),
                        inner: LogicalSize::new(220.0, 140.0),
                        min_inner: None,
                        placement: Placement::At(PhysicalPosition::new(at, at)),
                        class: WindowClass::Operator,
                    };
                    let key = control.create_window(&CommandSource::host(0), spec).expect("a window");
                    self.keys.borrow_mut().push(key);
                }
            }
            Event::Window { window, event } => match event {
                WindowEvent::Created { .. } => {
                    let native = control.native_window(window).expect("its handle").win32().hwnd.get();
                    self.handles.borrow_mut().push(native);
                    if self.handles.borrow().len() == 2 {
                        self.next();
                    }
                }
                WindowEvent::Key(key) => {
                    self.stamps.borrow_mut().push(key.stamp);
                    self.printed.borrow_mut().push(printed);
                }
                WindowEvent::Text(text) => {
                    let own = text.stamp.origin() == Origin::OperatorDevice;
                    self.texts.borrow_mut().push((text.text.as_str().to_owned(), own));
                    self.stamps.borrow_mut().push(text.stamp);
                    self.printed.borrow_mut().push(printed);
                }
                WindowEvent::FilesDropped(files) => self.dropped.borrow_mut().extend(files.paths),
                WindowEvent::FrameDue { ticket, .. } => {
                    let _ = control.frame_done(window, ticket, FrameOutcome::Unchanged);
                }
                _ => {}
            },
            Event::ShutdownBegan => same("finish", control.finish(0), Ok(())),
            _ => {}
        }
    }

    fn on_wake(&self, control: &Control, _: &DispatchedWake<'_>) {
        match self.step.get() {
            1 => self.a_model(control),
            2 => self.another_program(control),
            3 => self.a_person(control),
            4 => self.a_posted_character(),
            5 => self.digits(true),
            6 => self.alt_released(),
            7 => self.digits(false),
            8 => self.alt_released(),
            part @ 9..=11 => self.begun_again(part - 9),
            12 => {
                self.typed();
                self.compose(control);
            }
            13 => self.a_model_while_composing(control),
            _ => {
                self.ended();
                for key in self.keys.borrow().iter() {
                    same("close", control.command(&CommandSource::host(9), *key, WindowCommand::Destroy), Ok(()));
                }
                return same("shutdown", control.begin_shutdown(), Ok(()));
            }
        }
        self.next();
    }
}

impl Rules {
    fn next(&self) {
        self.step.set(self.step.get() + 1);
        let lane = self.lane.borrow();
        let asked = lane.as_ref().map(|lane| lane.request(0, Duration::from_millis(150)).is_ok());
        check(asked == Some(true), || "the next step could not be asked for".into());
    }
}

pub fn run() -> i32 {
    if let Err(missing) = clip::install().and_then(|()| clip::redirect(&[(c"GetCurrentInputMessageSource", message_source as _)])) {
        // The Operator's clipboard would be opened: stop.
        check(false, || missing);
        return 1;
    }
    let config = LoopConfig { launched_by_operator: true, ..LoopConfig::default() };
    let rules = Rc::new(Rules::default());
    let report = run_loop(config, rules.clone());
    check(report.is_ok() && rules.step.get() == 14, || format!("step {}: {report:?}", rules.step.get()));
    0
}
