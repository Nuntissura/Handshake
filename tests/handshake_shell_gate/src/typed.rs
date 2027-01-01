//! For a person: a window that takes the focus, with a field to type into with the real Japanese and Chinese input
//! methods. Close it when done; what arrived is printed.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;

use handshake_shell_gate::kumihimo_frame::{install_window_painter, FrameSlot};
use handshake_shell_input::{Composition, FocusBy, Input, InputTracker, KeyPhase, TextFocus, TextTarget};
use handshake_shell_surface::{PresentConfig, PresentHost, Shell, ShellApp, DEFAULT_RESERVE_PER_WINDOW};
use handshake_shell_window::{
    run as run_loop, CommandSource, Event, LogicalKey, LogicalSize, LoopConfig, NamedKey, PhysicalPosition, Placement,
    WindowClass, WindowCommand, WindowEvent, WindowKey, WindowSpec,
};
use handshake_vulkan_renderer::{ModuleId, NullDiagnostics, PolicyRevision, QuotaPolicy};
use kumihimo_ui::composition::CompositionEvent;

use crate::page::{self, Page};

static SLOT: FrameSlot = FrameSlot::new();
const TARGET: TextTarget = TextTarget(1);
const HELP: &str = "Type with the Japanese, then the Chinese input method. Escape cancels. Close the window when done.";

struct Typed {
    window: Cell<Option<WindowKey>>,
    tracker: RefCell<InputTracker>,
    page: Rc<RefCell<Page>>,
}

impl Typed {
    fn follow(&self, shell: &Shell<'_>, window: WindowKey) {
        let _ = self.page.borrow_mut().semantics();
        let _ = self.tracker.borrow_mut().move_caret(window, TARGET, self.page.borrow().caret_place());
        for (window, request) in self.tracker.borrow_mut().take_requests() {
            let _ = shell.control().command(&CommandSource::host(3), window, request.command());
        }
        let _ = shell.damage(window);
    }

    fn take(&self, input: &Input) -> bool {
        let page = &mut *self.page.borrow_mut();
        match input {
            Input::Ime(ime) => {
                let change = match &ime.change {
                    Composition::Enabled => CompositionEvent::Enabled,
                    Composition::Preedit { text, cursor } => {
                        CompositionEvent::Preedit { text: text.as_str().to_owned(), cursor: cursor.clone() }
                    }
                    Composition::Commit(text) => {
                        println!("committed {}", text.as_str());
                        CompositionEvent::Commit(text.as_str().to_owned())
                    }
                    Composition::Cancel => CompositionEvent::Cancel,
                    _ => CompositionEvent::Disabled,
                };
                let _ = page.edit.compose(change);
            }
            Input::Text(text) => {
                let _ = page.edit.insert(text.as_str());
            }
            Input::Key(key) if key.phase != KeyPhase::Release && key.logical == LogicalKey::Named(NamedKey::Backspace) => {
                page.backspace();
            }
            _ => return false,
        }
        true
    }
}

impl ShellApp for Typed {
    fn may_claim(&self) -> Result<(), &'static str> {
        Ok(())
    }

    fn on_event(&self, shell: &Shell<'_>, event: &Event) {
        let now = shell.control().now();
        let made = self.tracker.borrow_mut().feed(now, event);
        let changed = made.iter().filter(|event| self.take(event.input())).count();
        match event {
            Event::LoopStarted => {
                let spec = WindowSpec {
                    title: "Typing test".to_owned(),
                    inner: LogicalSize::new(760.0, 360.0),
                    min_inner: None,
                    placement: Placement::At(PhysicalPosition::new(200, 200)),
                    class: WindowClass::Operator,
                };
                self.window.set(Some(shell.open_window(&CommandSource::host(1), spec).expect("a window")));
            }
            Event::Window { window, event: WindowEvent::Created { .. } } => {
                let scale = shell.control().window_state(*window).map_or(1.0, |state| state.scale.factor() as f32);
                let page = self.page.clone();
                let source = move |_: &_, extent: handshake_vulkan_renderer::Extent| {
                    Ok((page.borrow_mut().draw((extent.width, extent.height), scale), page::ground()))
                };
                install_window_painter(shell, *window, &SLOT, source).expect("the painter");
                let caret = self.page.borrow().caret_place();
                let focus = TextFocus { target: TARGET, accepts_ime: true, caret };
                let _ = self.tracker.borrow_mut().focus_text(*window, Some(focus), FocusBy::Host, now);
                let launch = shell.control().take_launch_source(2).unwrap_or(CommandSource::host(2));
                let show = WindowCommand::Show { activate: true };
                shell.control().command(&launch, *window, show).expect("the window is shown");
                self.follow(shell, *window);
            }
            Event::Window { event: WindowEvent::CloseRequested, .. } => {
                let _ = shell.shutdown(0);
            }
            Event::Window { window, event } if changed > 0 || matches!(event, WindowEvent::FocusChanged { .. }) => {
                self.follow(shell, *window);
            }
            _ => {}
        }
    }
}

pub fn run() {
    let policy = QuotaPolicy::Configured {
        revision: PolicyRevision(1),
        limit_bytes: DEFAULT_RESERVE_PER_WINDOW,
        max_claims: 1,
        max_in_flight_per_claim: 16,
    };
    let page = Rc::new(RefCell::new(Page::new(&page::fonts(), HELP, "")));
    page.borrow_mut().focused = true;
    let _ = page.borrow_mut().semantics();
    let app = Typed { window: Cell::default(), tracker: RefCell::new(InputTracker::new()), page: page.clone() };
    let host = PresentHost::open(PresentConfig::new(policy, ModuleId(213)), Arc::new(NullDiagnostics), Rc::new(app));
    let host = host.unwrap_or_else(|reason| panic!("no device: {reason:?}"));
    let ended = run_loop(LoopConfig { launched_by_operator: true, ..LoopConfig::default() }, host);
    println!("The field holds: {}\n{ended:?}", page.borrow().edit.text());
}
