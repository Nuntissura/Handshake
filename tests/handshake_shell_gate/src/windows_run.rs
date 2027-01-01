//! Own windows of the gate, with the input tracker and the presenter as a program uses them:
//! composed text (AC213-2), the corpus on screen (AC213-5), a view that moves to a detached window and back (AC213-7),
//! and the memory of a hundred detached windows (AC213-10). One step follows the other; a step that takes too long fails
//! and the next one begins.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use handshake_shell_gate::kumihimo_frame::{install_window_painter, FrameSlot};
use handshake_shell_input::{Composition, FocusBy, ImeRequest, Input, InputEvent, InputTracker, TextFocus, TextTarget, TypedText};
use handshake_shell_surface::{PresentConfig, PresentHost, Shell, ShellApp, DEFAULT_RESERVE_PER_WINDOW};
use handshake_shell_window::{
    run as run_loop, Attribution, ClientRect, CommandSource, DispatchedWake, Event, ImeChange, ImeInput, InputStamp,
    LogicalSize, LoopConfig, PhysicalPosition, Placement, WakeLane, WindowClass, WindowCommand, WindowEvent, WindowKey,
    WindowSpec,
};
use handshake_vulkan_renderer::{ModuleId, NullDiagnostics, PolicyRevision, QuotaPolicy};
use kumihimo_ui::composition::CompositionEvent;
use kumihimo_ui::geom::Rect;
use windows_sys::Win32::Foundation::{HWND, RECT};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetWindowRect, SendMessageTimeoutW, SMTO_NORMAL, WM_DPICHANGED,
};

use crate::page::{self, Page, FIELD_AT, FIELD_SIZE};
use crate::picture::Picture;
use crate::{check, corpus, fact};

const TARGET: TextTarget = TextTarget(1);
const CYCLES: u32 = 100;
const PATIENCE: Duration = Duration::from_secs(20);

static ROOT: FrameSlot = FrameSlot::new();
static SIDE: FrameSlot = FrameSlot::new();

type Shared = Rc<RefCell<Page>>;

enum Flow {
    Next,
    /// Look again in a moment.
    Again,
}
use Flow::{Again, Next};

type Step = (&'static str, Box<dyn FnMut(&Gate, &Shell<'_>) -> Flow>);

/// What the painters look up for each frame: the page of a window, and its scale.
#[derive(Default)]
struct Painted {
    pages: RefCell<BTreeMap<WindowKey, Shared>>,
    scales: RefCell<BTreeMap<WindowKey, f32>>,
}

pub struct Gate {
    fonts: page::Fonts,
    lane: RefCell<Option<WakeLane>>,
    steps: RefCell<std::collections::VecDeque<Step>>,
    began: Cell<Instant>,
    tracker: RefCell<InputTracker>,
    painted: Rc<Painted>,
    root: Cell<Option<WindowKey>>,
    side: Cell<Option<WindowKey>>,
    /// The view that moves.
    view: Shared,
    /// Frames handed over, by window.
    frames: RefCell<BTreeMap<WindowKey, u32>>,
    closed: Cell<u32>,
    /// The last place the input method was given, and what else it was asked.
    area: Cell<Option<(WindowKey, ClientRect)>>,
    asked: RefCell<Vec<(WindowKey, ImeRequest)>>,
    commits: Cell<u32>,
    refused: RefCell<Vec<String>>,
}

impl Gate {
    fn root(&self) -> WindowKey {
        self.root.get().expect("the root window")
    }

    fn side(&self) -> WindowKey {
        self.side.get().expect("the detached window")
    }

    fn open(&self, shell: &Shell<'_>, title: &str, at: i32) -> WindowKey {
        let spec = WindowSpec {
            title: title.to_owned(),
            inner: LogicalSize::new(640.0, 560.0),
            min_inner: None,
            placement: Placement::At(PhysicalPosition::new(at, at)),
            class: WindowClass::Quiet,
        };
        shell.open_window(&CommandSource::host(1), spec).expect("a window")
    }

    fn scale(shell: &Shell<'_>, window: WindowKey) -> f32 {
        shell.control().window_state(window).map_or(1.0, |state| state.scale.factor() as f32)
    }

    fn created(&self, shell: &Shell<'_>, window: WindowKey) {
        let first = self.root.get().is_none() || self.root.get() == Some(window);
        if first {
            self.root.set(Some(window));
        } else {
            self.side.set(Some(window));
        }
        let page = if first { self.view.clone() } else { self.blank("a detached window") };
        self.painted.pages.borrow_mut().insert(window, page);
        self.painted.scales.borrow_mut().insert(window, Self::scale(shell, window));
        self.paint(shell, window, if first { &ROOT } else { &SIDE });
        let show = WindowCommand::Show { activate: false };
        shell.control().command(&CommandSource::host(2), window, show).expect("the window is shown");
    }

    fn blank(&self, title: &str) -> Shared {
        Rc::new(RefCell::new(Page::new(&self.fonts, title, "")))
    }

    fn paint(&self, shell: &Shell<'_>, window: WindowKey, slot: &'static FrameSlot) {
        let painted = self.painted.clone();
        let source = move |_: &_, extent: handshake_vulkan_renderer::Extent| {
            let page = painted.pages.borrow().get(&window).cloned().ok_or(handshake_vulkan_renderer::RecordAborted)?;
            let scale = painted.scales.borrow().get(&window).copied().unwrap_or(1.0);
            let frame = page.borrow_mut().draw((extent.width, extent.height), scale);
            Ok((frame, page::ground()))
        };
        install_window_painter(shell, window, slot, source).expect("the painter");
    }

    /// The tracker's events for the view.
    fn take(&self, events: Vec<InputEvent>) {
        for event in events {
            let Input::Ime(ime) = event.input() else { continue };
            if ime.target != TARGET {
                self.refused.borrow_mut().push(format!("an event for {:?}", ime.target));
                continue;
            }
            let change = match &ime.change {
                Composition::Enabled => CompositionEvent::Enabled,
                Composition::Preedit { text, cursor } => {
                    CompositionEvent::Preedit { text: text.as_str().to_owned(), cursor: cursor.clone() }
                }
                Composition::Commit(text) => {
                    self.commits.set(self.commits.get() + 1);
                    CompositionEvent::Commit(text.as_str().to_owned())
                }
                Composition::Cancel => CompositionEvent::Cancel,
                _ => CompositionEvent::Disabled,
            };
            if let Err(error) = self.view.borrow_mut().edit.compose(change) {
                self.refused.borrow_mut().push(format!("the field refused {:?}: {error:?}", ime.change));
            }
        }
    }

    /// The candidate window follows the caret, and the window gets what the tracker asks for.
    fn follow(&self, shell: &Shell<'_>) {
        {
            let mut view = self.view.borrow_mut();
            let _ = view.semantics();
            let place = view.caret_place();
            for window in [self.root.get(), self.side.get()].into_iter().flatten() {
                let _ = self.tracker.borrow_mut().move_caret(window, TARGET, place);
            }
        }
        let requests = self.tracker.borrow_mut().take_requests();
        for (window, request) in requests {
            if let ImeRequest::Area(area) = request {
                self.area.set(Some((window, area)));
            }
            self.asked.borrow_mut().push((window, request));
            let done = shell.control().command(&CommandSource::host(3), window, request.command());
            if done.is_err() {
                self.refused.borrow_mut().push(format!("{request:?}: {done:?}"));
            }
        }
        for window in [self.root.get(), self.side.get()].into_iter().flatten() {
            let _ = shell.damage(window);
        }
    }

    fn feed(&self, shell: &Shell<'_>, window: WindowKey, event: WindowEvent) {
        let made = self.tracker.borrow_mut().feed(shell.control().now(), &Event::Window { window, event });
        self.take(made);
        self.follow(shell);
    }

    /// What the input method says, as the window would report it.
    fn ime(&self, shell: &Shell<'_>, window: WindowKey, change: ImeChange) {
        let script = Attribution { actor: 1, session: 1, correlation: 1 };
        let stamp = InputStamp::model_action(script, shell.control().now());
        self.feed(shell, window, WindowEvent::Ime(ImeInput { change, stamp }));
    }

    fn compose(&self, shell: &Shell<'_>, window: WindowKey, text: &str) {
        let cursor = Some((text.len(), text.len()));
        self.ime(shell, window, ImeChange::Preedit { text: TypedText::new(text), cursor });
    }

    fn commit(&self, shell: &Shell<'_>, window: WindowKey, text: &str) {
        self.ime(shell, window, ImeChange::Commit(TypedText::new(text)));
    }

    /// Give the view's field the text focus of `window`, or take it away. `last`: what the input method still commits
    /// when it is told to finish.
    fn focus(&self, shell: &Shell<'_>, window: WindowKey, on: bool, last: Option<&str>) {
        self.view.borrow_mut().focused = on;
        let caret = self.view.borrow().caret_place();
        let focus = on.then_some(TextFocus { target: TARGET, accepts_ime: true, caret });
        let made = self.tracker.borrow_mut().focus_text(window, focus, FocusBy::Host, shell.control().now());
        match made {
            Ok(events) => self.take(events),
            Err(error) => self.refused.borrow_mut().push(format!("the focus: {error:?}")),
        }
        if let Some(text) = last {
            let script = Attribution { actor: 1, session: 1, correlation: 1 };
            let stamp = InputStamp::model_action(script, shell.control().now());
            let change = ImeChange::Commit(TypedText::new(text));
            let event = Event::Window { window, event: WindowEvent::Ime(ImeInput { change, stamp }) };
            let made = self.tracker.borrow_mut().feed(shell.control().now(), &event);
            self.take(made);
        }
        self.follow(shell);
    }

    fn text(&self) -> String {
        self.view.borrow().edit.text().to_owned()
    }

    /// The caret's rectangle in the window, logical.
    fn caret(&self) -> Option<Rect> {
        let at = self.view.borrow().edit.caret_rect(page::design(), FIELD_SIZE)?;
        Some(at.translate(FIELD_AT.x, FIELD_AT.y))
    }

    /// Whether the place the input method has is the caret's, in pixels of `window`.
    fn candidate_at_caret(&self, shell: &Shell<'_>, window: WindowKey) -> (bool, String) {
        let (scale, caret) = (Self::scale(shell, window), self.caret());
        let (Some((on, area)), Some(caret)) = (self.area.get(), caret) else { return (false, format!("{caret:?}")) };
        let close = |pixel: i32, logical: f32| (pixel as f32 - logical * scale).abs() <= 1.0;
        let good = on == window && close(area.x, caret.x0) && close(area.y, caret.y0);
        (good && close(area.y + area.height as i32, caret.y1), format!("{area:?} for {caret:?} at scale {scale}"))
    }

    fn next(&self, delay: u64) {
        let lane = self.lane.borrow();
        let _ = lane.as_ref().map(|lane| lane.request(0, Duration::from_millis(delay)));
    }
}


impl ShellApp for Gate {
    fn may_claim(&self) -> Result<(), &'static str> {
        Ok(())
    }

    fn on_event(&self, shell: &Shell<'_>, event: &Event) {
        let made = self.tracker.borrow_mut().feed(shell.control().now(), event);
        self.take(made);
        match event {
            Event::LoopStarted => {
                *self.lane.borrow_mut() = Some(shell.control().open_wake_lane().expect("a wake lane"));
                self.open(shell, "gate root", 20);
                self.began.set(Instant::now());
                self.next(10);
            }
            Event::Window { window, event } => match event {
                WindowEvent::Created { .. } => self.created(shell, *window),
                WindowEvent::FrameDue { .. } => *self.frames.borrow_mut().entry(*window).or_default() += 1,
                WindowEvent::ScaleChanged { to, .. } => {
                    self.painted.scales.borrow_mut().insert(*window, to.factor() as f32);
                    self.follow(shell);
                }
                WindowEvent::Destroyed => {
                    self.painted.pages.borrow_mut().remove(window);
                    self.painted.scales.borrow_mut().remove(window);
                    self.frames.borrow_mut().remove(window);
                    self.closed.set(self.closed.get() + 1);
                    if self.side.get() == Some(*window) {
                        self.side.set(None);
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }

    fn on_wake(&self, shell: &Shell<'_>, _: &DispatchedWake<'_>) {
        let Some((name, mut step)) = self.steps.borrow_mut().pop_front() else {
            let _ = shell.shutdown(0);
            return;
        };
        match step(self, shell) {
            Next => self.began.set(Instant::now()),
            Again if self.began.get().elapsed() > PATIENCE => {
                check(criterion(name), false, name, "took longer than 20 s");
                self.began.set(Instant::now());
            }
            Again => self.steps.borrow_mut().push_front((name, step)),
        }
        self.next(5);
    }
}

/// A step's name begins with the number of its criterion.
fn criterion(name: &str) -> u32 {
    name.split(':').next().and_then(|number| number.parse().ok()).unwrap_or(7)
}

impl Gate {
    fn drawn(&self, window: WindowKey) -> u32 {
        self.frames.borrow().get(&window).copied().unwrap_or(0)
    }

    /// A picture of the window as it is now, once it is there.
    fn shoot(&self, shell: &Shell<'_>, window: WindowKey, name: &str) -> Option<Picture> {
        match shell.take_capture(window) {
            Some(Ok(shot)) => {
                let picture = Picture::read(&shot);
                picture.save(name);
                return Some(picture);
            }
            Some(Err(error)) => self.refused.borrow_mut().push(format!("no picture {name}: {error:?}")),
            None => {}
        }
        if !shell.capture_outstanding(window) {
            let _ = shell.capture_next(window);
            let _ = shell.damage(window);
        }
        None
    }

    fn ground(picture: &Picture, scale: f32) -> [u8; 3] {
        let (x, y) = (FIELD_AT.x + FIELD_SIZE.0 - 12.0, FIELD_AT.y + FIELD_SIZE.1 / 2.0);
        picture.at((x * scale) as u32, (y * scale) as u32)
    }

    fn refusals(&self) -> String {
        std::mem::take(&mut *self.refused.borrow_mut()).join("; ")
    }

    /// Everything charged to a module or held on the device.
    fn held(shell: &Shell<'_>) -> String {
        let owner = shell.owner();
        let usage = owner.usage();
        format!(
            "{:?} charged {} reserved {} claims {} resources {} of {} bytes; device {:?}",
            owner.usage_by_module(), usage.charged_bytes, usage.reserved_bytes, usage.open_claims, usage.owned_resources,
            usage.owned_bytes, owner.memory_use()
        )
    }
}

/// Compose `preedit`, look at it, commit `committed`, and look again.
fn composition(steps: &mut Vec<Step>, language: &'static str, preedit: &'static str, committed: &'static str) {
    let place: Rc<Cell<Option<(Rect, String)>>> = Rc::default();
    let line: Rc<Cell<Rect>> = Rc::new(Cell::new(Rect::new(0.0, 0.0, 0.0, 0.0)));
    let (start, drawn) = (place.clone(), line.clone());
    steps.push(("2: a composition begins", Box::new(move |gate, shell| {
        let root = gate.root();
        gate.focus(shell, root, true, None);
        let (before, text) = (gate.caret().expect("a caret"), gate.text());
        gate.ime(shell, root, ImeChange::Started);
        gate.compose(shell, root, preedit);
        let after = gate.caret().expect("a caret");
        drawn.set(Rect::new(before.x0, before.y0, after.x0, before.y1 + 2.0));
        let (good, numbers) = gate.candidate_at_caret(shell, root);
        check(2, good, &format!("{language}: the candidate window is at the caret"), numbers);
        let kept = gate.text() == text && gate.view.borrow().edit.composing() && after.x0 > before.x0 + 20.0;
        check(2, kept, &format!("{language}: composed text is not in the document"), gate.text());
        start.set(Some((before, text)));
        Next
    })));
    steps.push(("2: a picture of composed text", Box::new(move |gate, shell| {
        let root = gate.root();
        let Some(picture) = gate.shoot(shell, root, &format!("composed-{language}")) else { return Again };
        let scale = Gate::scale(shell, root);
        let good = picture.has_line(line.get(), scale, Gate::ground(&picture, scale));
        check(2, good, &format!("{language}: composed text is underlined on screen"), format!("{:?}", line.get()));
        gate.commits.set(0);
        gate.compose(shell, root, "");
        gate.commit(shell, root, committed);
        gate.ime(shell, root, ImeChange::Ended);
        Next
    })));
    steps.push(("2: a picture of committed text", Box::new(move |gate, shell| {
        let root = gate.root();
        let Some(picture) = gate.shoot(shell, root, &format!("committed-{language}")) else { return Again };
        let Some((before, text)) = place.take() else { return Next };
        let (scale, after) = (Gate::scale(shell, root), gate.caret().expect("a caret"));
        let area = Rect::new(before.x0, before.y0, after.x0, before.y1 + 2.0);
        let ground = Gate::ground(&picture, scale);
        let (under, ink) = (picture.has_line(area, scale, ground), picture.drawn(area, scale, ground));
        let once = gate.text() == format!("{text}{committed}") && gate.commits.get() == 1;
        let numbers = format!("{} commits, {:?}, {ink} pixels, line {under}", gate.commits.get(), gate.text());
        check(2, once && !under && ink > 40, &format!("{language}: committed once, without the line"), numbers);
        Next
    })));
}

fn steps() -> Vec<Step> {
    let mut steps: Vec<Step> = Vec::new();
    steps.push(("2: the first frame", Box::new(|gate, shell| {
        if gate.root.get().is_none_or(|root| gate.drawn(root) == 0) {
            return Again;
        }
        gate.feed(shell, gate.root(), WindowEvent::FocusChanged { focused: true });
        Next
    })));
    composition(&mut steps, "Japanese", "\u{306B}\u{307B}\u{3093}\u{3054}", "\u{65E5}\u{672C}\u{8A9E}");
    composition(&mut steps, "Chinese", "ni hao", "\u{4F60}\u{597D}");
    steps.push(("2: cancel and lost focus", Box::new(|gate, shell| {
        let (root, text) = (gate.root(), gate.text());
        gate.commits.set(0);
        gate.ime(shell, root, ImeChange::Started);
        gate.compose(shell, root, "\u{304B}\u{306A}");
        gate.ime(shell, root, ImeChange::Ended);
        let good = gate.text() == text && !gate.view.borrow().edit.composing() && gate.commits.get() == 0;
        check(2, good, "a cancelled composition leaves nothing", gate.text());

        gate.ime(shell, root, ImeChange::Started);
        gate.compose(shell, root, "\u{3068}\u{3046}\u{304D}\u{3087}\u{3046}");
        gate.feed(shell, root, WindowEvent::FocusChanged { focused: false });
        let away = gate.text() == text && gate.commits.get() == 0;
        // The window tells the input method to finish when it loses the keyboard: the result comes after the loss.
        gate.commit(shell, root, "\u{6771}\u{4EAC}");
        gate.ime(shell, root, ImeChange::Ended);
        gate.feed(shell, root, WindowEvent::FocusChanged { focused: true });
        let good = away && gate.text() == format!("{text}\u{6771}\u{4EAC}") && gate.commits.get() == 1;
        check(2, good, "a composition survives its window losing the keyboard, committed once", gate.text());

        let text = gate.text();
        gate.commits.set(0);
        gate.ime(shell, root, ImeChange::Started);
        gate.compose(shell, root, "\u{304A}\u{304A}\u{3055}\u{304B}");
        gate.asked.borrow_mut().clear();
        gate.focus(shell, root, false, Some("\u{5927}\u{962A}"));
        let told = gate.asked.borrow().contains(&(root, ImeRequest::Complete));
        gate.ime(shell, root, ImeChange::Completed);
        gate.ime(shell, root, ImeChange::Ended);
        gate.focus(shell, root, true, None);
        let good = told && gate.text() == format!("{text}\u{5927}\u{962A}") && gate.commits.get() == 1;
        check(2, good, "a field that loses the focus keeps what was composed, once", format!("{:?}, told {told}", gate.text()));
        let refused = gate.refusals();
        check(2, refused.is_empty(), "nothing was refused", refused);

        let missing = corpus::missing_line();
        let text = format!("{}\n{missing}", corpus::lines());
        let edit = kumihimo_text::editor::TextEdit::new(
            kumihimo_text::editor::EditKind::Lines, &text, kumihimo_ui::tokens::TextToken::Body,
        );
        gate.view.borrow_mut().document = edit;
        let _ = shell.damage(root);
        Next
    })));
    steps.push(("5: a picture of the corpus", Box::new(|gate, shell| {
        let root = gate.root();
        let Some(picture) = gate.shoot(shell, root, "corpus") else { return Again };
        let (scale, mut view) = (Gate::scale(shell, root), gate.view.borrow_mut());
        let size = view.document_size();
        let document = view.document.take().expect("the corpus");
        drop(view);
        let runs = document.text_runs(page::design(), size);
        let blank: Vec<String> = runs.iter().filter_map(|run| {
            let text = document.text()[run.range.clone()].trim();
            let at = run.bounds.translate(page::DOCUMENT_AT.x, page::DOCUMENT_AT.y);
            let ink = picture.drawn(at, scale, crate::picture::first(page::ground()));
            (!text.is_empty() && ink < 20).then(|| format!("{text:?} at {at:?}: {ink}"))
        }).collect();
        check(5, blank.is_empty() && runs.len() > 13, "every text is on screen, the missing character as a box", format!("{} runs; {blank:?}", runs.len()));
        Next
    })));
    moving(&mut steps);
    memory(&mut steps);
    steps
}

/// AC213-7.
fn moving(steps: &mut Vec<Step>) {
    let before: Rc<RefCell<String>> = Rc::default();
    let id = || kumihimo_ui::semantic::fnv64(page::FIELD);
    steps.push(("7: a second window", Box::new(|gate, shell| { gate.open(shell, "gate detached", 720); Next })));
    let kept = before.clone();
    steps.push(("7: the view moves out", Box::new(move |gate, shell| {
        if gate.side.get().is_none_or(|side| gate.drawn(side) == 0) {
            return Again;
        }
        let (root, side) = (gate.root(), gate.side());
        gate.commits.set(0);
        *kept.borrow_mut() = gate.text();
        gate.ime(shell, root, ImeChange::Started);
        gate.compose(shell, root, "\u{304D}\u{3087}\u{3046}\u{3068}");
        gate.focus(shell, root, false, Some("\u{4EAC}\u{90FD}"));
        gate.ime(shell, root, ImeChange::Completed);
        gate.ime(shell, root, ImeChange::Ended);
        let blank = gate.blank("the view is in the other window");
        let mut pages = gate.painted.pages.borrow_mut();
        pages.insert(root, blank);
        pages.insert(side, gate.view.clone());
        drop(pages);
        gate.feed(shell, root, WindowEvent::FocusChanged { focused: false });
        gate.feed(shell, side, WindowEvent::FocusChanged { focused: true });
        gate.focus(shell, side, true, None);
        // The composition goes on in the new window.
        gate.ime(shell, side, ImeChange::Started);
        gate.compose(shell, side, "kobe");
        let (at_caret, numbers) = gate.candidate_at_caret(shell, side);
        check(7, at_caret, "the candidate window follows the view to its new window", numbers);
        gate.compose(shell, side, "");
        gate.commit(shell, side, "\u{795E}\u{6238}");
        gate.ime(shell, side, ImeChange::Ended);
        kept.borrow_mut().push_str("\u{4EAC}\u{90FD}\u{795E}\u{6238}");
        let good = gate.text() == *kept.borrow() && gate.commits.get() == 2;
        check(7, good, "text composed across the move is kept, each part once", gate.text());
        let focus = gate.view.borrow_mut().semantics().focus.map(|key| key.0);
        check(7, focus == Some(id()), "the view keeps its identity and its focus", format!("{focus:?}"));
        Next
    })));
    steps.push(("7: 150 percent", Box::new(|gate, shell| {
        let side = gate.side();
        let window = shell.control().native_window(side).expect("the window").win32().hwnd.get();
        // From another thread, as the system's own message comes from outside.
        std::thread::spawn(move || {
            // SAFETY: a window of this process and a rectangle that outlives the call.
            unsafe {
                let mut area: RECT = std::mem::zeroed();
                GetWindowRect(window as HWND, &mut area);
                let mut answer = 0;
                let to = &raw const area as isize;
                SendMessageTimeoutW(window as HWND, WM_DPICHANGED, 144 << 16 | 144, to, SMTO_NORMAL, 3000, &mut answer);
            }
        });
        Next
    })));
    steps.push(("7: a picture at 150 percent", Box::new(|gate, shell| {
        let (root, side) = (gate.root(), gate.side());
        if Gate::scale(shell, side) != 1.5 {
            return Again;
        }
        let Some(picture) = gate.shoot(shell, side, "detached-150") else { return Again };
        let inner = shell.control().window_state(side).expect("its state").inner;
        // The field's own line, from its left to its right end.
        let (bottom, right) = (FIELD_AT.y + FIELD_SIZE.1, FIELD_AT.x + FIELD_SIZE.0);
        let line = |right| picture.has_line(Rect::new(FIELD_AT.x, bottom - 2.0, right, bottom + 1.0), 1.5, Gate::ground(&picture, 1.5));
        let drawn = line(right) && !line(right + 8.0);
        let fits = (picture.width, picture.height) == (inner.width, inner.height);
        let numbers = format!("{}x{} of {inner:?}, the line of the field at its place {drawn}, root at {}", picture.width, picture.height, Gate::scale(shell, root));
        check(7, fits && drawn, "the window draws at its own scale", numbers);
        let (at_caret, numbers) = gate.candidate_at_caret(shell, side);
        check(7, at_caret, "the candidate window follows the scale", numbers);
        Next
    })));
    steps.push(("7: the view moves back", Box::new(move |gate, shell| {
        let (root, side) = (gate.root(), gate.side());
        gate.focus(shell, side, false, None);
        let blank = gate.blank("empty again");
        let mut pages = gate.painted.pages.borrow_mut();
        pages.insert(side, blank);
        pages.insert(root, gate.view.clone());
        drop(pages);
        gate.feed(shell, side, WindowEvent::FocusChanged { focused: false });
        gate.feed(shell, root, WindowEvent::FocusChanged { focused: true });
        gate.focus(shell, root, true, None);
        let (at_caret, numbers) = gate.candidate_at_caret(shell, root);
        let good = at_caret && gate.text() == *before.borrow() && gate.view.borrow().focused;
        check(7, good, "the view is back with its text, focus and candidate window", format!("{:?} {numbers}", gate.text()));
        // Closed with a frame and a picture on their way.
        let asked = shell.capture_next(side).and_then(|()| shell.damage(side));
        let closed = shell.close_window(side);
        check(7, closed.is_ok(), "closed with work on its way", format!("{asked:?} {closed:?}"));
        Next
    })));
    steps.push(("7: the other window goes on", Box::new(|gate, shell| {
        if gate.side.get().is_some() {
            return Again;
        }
        let Some(_) = gate.shoot(shell, gate.root(), "after-the-detached-window") else { return Again };
        let (report, counters, usage) = (shell.report(), shell.owner().counters(), shell.owner().usage());
        let good = report.errors == 0 && counters.generations == 1 && counters.double_release == 0 && usage.open_claims == 1;
        check(7, good, "one device for both, nothing released early", format!("{report:?} {counters:?}"));
        let refused = gate.refusals();
        check(7, refused.is_empty(), "nothing was refused", refused);
        // SAFETY: a plain question.
        let front = unsafe { GetForegroundWindow() };
        let root = shell.control().native_window(gate.root()).expect("the window").win32().hwnd.get();
        check(7, front as isize != root, "no window of the gate came to the front", format!("{front:?}"));
        Next
    })));
}

/// AC213-10.
fn memory(steps: &mut Vec<Step>) {
    let baseline: Rc<RefCell<String>> = Rc::default();
    let most = Rc::new(Cell::new(0u64));
    let (first, quiet) = (baseline.clone(), Rc::new(Cell::new(0u32)));
    steps.push(("10: the baseline", Box::new(move |_, shell| {
        // The same numbers for a while: nothing is on its way any more.
        let now = Gate::held(shell);
        quiet.set(if *first.borrow() == now { quiet.get() + 1 } else { 0 });
        *first.borrow_mut() = now;
        if quiet.get() < 40 { Again } else { Next }
    })));
    for _ in 0..CYCLES {
        steps.push(("10: open", Box::new(|gate, shell| { gate.open(shell, "gate cycle", 300); Next })));
        let peak = most.clone();
        steps.push(("10: close", Box::new(move |gate, shell| {
            let Some(side) = gate.side.get().filter(|side| gate.drawn(*side) > 0) else { return Again };
            let usage = shell.owner().usage();
            if usage.owned_bytes > usage.charged_bytes || usage.open_claims != 2 {
                gate.refused.borrow_mut().push(format!("not charged: {usage:?}"));
            }
            peak.set(peak.get().max(usage.owned_bytes));
            shell.close_window(side).expect("the window closes");
            Next
        })));
        steps.push(("10: closed", Box::new(|gate, _| if gate.side.get().is_some() { Again } else { Next })));
    }
    steps.push(("10: back at the baseline", Box::new(move |gate, shell| {
        let now = Gate::held(shell);
        if now != *baseline.borrow() && gate.began.get().elapsed() < Duration::from_secs(5) {
            return Again;
        }
        let good = now == *baseline.borrow() && gate.closed.get() == CYCLES + 1;
        let numbers = format!("{} closed; most {} bytes; before {}; after {now}", gate.closed.get(), most.get(), baseline.borrow());
        check(10, good, "100 windows opened and closed: all back at the baseline", numbers);
        let refused = gate.refusals();
        check(10, refused.is_empty(), "every allocation charged to a claim", refused);
        Next
    })));
}

pub fn run() {
    let fonts = page::fonts();
    corpus::run(&fonts);
    let policy = QuotaPolicy::Configured {
        revision: PolicyRevision(1),
        limit_bytes: 3 * DEFAULT_RESERVE_PER_WINDOW,
        max_claims: 3,
        max_in_flight_per_claim: 16,
    };
    let view = Rc::new(RefCell::new(Page::new(&fonts, "The view that moves", "")));
    let gate = Rc::new(Gate {
        fonts,
        lane: RefCell::default(),
        steps: RefCell::new(steps().into()),
        began: Cell::new(Instant::now()),
        tracker: RefCell::new(InputTracker::new()),
        painted: Rc::default(),
        root: Cell::default(),
        side: Cell::default(),
        view,
        frames: RefCell::default(),
        closed: Cell::default(),
        area: Cell::default(),
        asked: RefCell::default(),
        commits: Cell::default(),
        refused: RefCell::default(),
    });
    let host = PresentHost::open(PresentConfig::new(policy, ModuleId(213)), Arc::new(NullDiagnostics), gate.clone());
    let host = host.unwrap_or_else(|reason| panic!("no device: {reason:?}"));
    let ended = run_loop(LoopConfig::default(), host.clone());
    let (owner, report) = (host.owner(), host.report());
    let quiet = ended.as_ref().is_ok_and(|run| run.quiet_broken == 0);
    check(7, quiet, "no quiet window was ever active", format!("{ended:?}"));
    let (by_module, counters, usage) = (owner.usage_by_module(), owner.counters(), owner.usage());
    let empty = by_module.iter().all(|m| m.charged_bytes == 0 && m.open_claims == 0 && m.retained_claims == 0);
    let settled = report.shutdown.is_some_and(|end| end.is_settled()) && usage.owned_bytes == 0 && usage.in_flight == 0;
    let numbers = format!("{by_module:?} {counters:?} {:?}", report.shutdown);
    check(10, empty && settled && counters.double_release == 0, "after the end nothing is charged, nothing released twice", numbers);
    fact("windows run", format!("{report:?}"));
    let left = gate.steps.borrow().len();
    check(7, left == 0, "every step was taken", left);
}
