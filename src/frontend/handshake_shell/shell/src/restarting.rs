//! The time in which a lost graphics device is replaced, for the person at the windows (MT-214 AC214-9).
//!
//! No frame can be drawn then, so nothing can be said in one. When it lasts longer than [`PATIENCE`], the title and the
//! accessible name of every window say [`NOTICE`] until that window draws again.
//!
//! What the person does meanwhile is kept and carried out in its order once the windows draw. Refusing it would lose
//! typed text, and would say so only to a person who has an assistive tool running; carrying it out at once would change
//! things that nobody can see. Closing a window is not kept: that works at any time.

use std::collections::{BTreeMap, VecDeque};
use std::time::Duration;

use handshake_shell_surface::{DeviceState, Shell};
use handshake_shell_window::{Control, DispatchedWake, Display, Event, WakeLane, WindowEvent, WindowKey};

pub(super) const NOTICE: &str = "Handshake, graphics are restarting";
/// A shorter time says nothing: the title would only flicker.
const PATIENCE: Duration = Duration::from_millis(500);

/// One window that has not drawn since the device was lost.
struct Waiting {
    /// Its frames presented before.
    presented: u64,
    told: bool,
}

#[derive(Default)]
pub(super) struct Restarting {
    titles: BTreeMap<WindowKey, String>,
    waiting: BTreeMap<WindowKey, Waiting>,
    /// One order for all windows, as the person made it.
    kept: VecDeque<Event>,
    lane: Option<WakeLane>,
}

impl Restarting {
    pub(super) fn opened(&mut self, window: WindowKey, title: &str) {
        self.titles.insert(window, title.to_owned());
    }

    pub(super) fn closed(&mut self, window: WindowKey) {
        self.titles.remove(&window);
        self.waiting.remove(&window);
        self.kept.retain(|event| !matches!(event, Event::Window { window: of, .. } if *of == window));
    }

    /// The device was lost: every window that is shown waits for its next frame. Again during a restart: the same wait.
    pub(super) fn began(&mut self, control: &Control) {
        let first = !self.under_way();
        for window in self.titles.keys() {
            let shown = control.window_state(*window).is_some_and(|state| state.display != Display::Hidden);
            if shown {
                let presented = control.frame_progress(*window).map_or(0, |progress| progress.presented);
                let told = self.waiting.get(window).is_some_and(|waiting| waiting.told);
                self.waiting.insert(*window, Waiting { presented, told });
            }
        }
        if self.lane.is_none() {
            self.lane = control.open_wake_lane().ok();
        }
        if self.waiting.values().any(|waiting| waiting.told) {
            self.rearm();
        } else if let (true, Some(lane)) = (first, &self.lane) {
            let _ = lane.request(0, PATIENCE);
        }
    }

    /// A window waits, or what was kept is not all carried out.
    pub(super) fn under_way(&self) -> bool {
        !self.waiting.is_empty() || !self.kept.is_empty()
    }

    pub(super) fn owns(&self, wake: &DispatchedWake<'_>) -> bool {
        self.lane.as_ref().is_some_and(|lane| lane.id() == wake.lane())
    }

    pub(super) fn rearm(&self) {
        if let Some(lane) = &self.lane {
            let _ = lane.request(0, Duration::ZERO);
        }
    }

    /// The windows that have to say it now.
    pub(super) fn told(&mut self) -> Vec<WindowKey> {
        let untold = self.waiting.iter_mut().filter(|(_, waiting)| !waiting.told);
        untold
            .map(|(window, waiting)| {
                waiting.told = true;
                *window
            })
            .collect()
    }

    /// Keep `event` when it is the person's input during a restart. Whether it was kept.
    pub(super) fn keep(&mut self, event: &Event) -> bool {
        if !self.under_way() || !is_input(event) {
            return false;
        }
        // Only the newest place of a pointer on its way is of use.
        if let (Some(last), true) = (self.kept.back_mut(), is_move(event)) {
            if is_move(last) && of(last) == of(event) {
                *last = event.clone();
                return true;
            }
        }
        self.kept.push_back(event.clone());
        true
    }

    /// The windows that draw again, or cannot show a frame (minimised), and wait no more: those that said it, with their
    /// own titles.
    pub(super) fn drawn(&mut self, shell: &Shell<'_>) -> Vec<(WindowKey, String)> {
        if shell.device_state() != DeviceState::Healthy {
            return Vec::new();
        }
        let (control, titles) = (shell.control(), &self.titles);
        let mut named = Vec::new();
        self.waiting.retain(|window, waiting| {
            let drawn = control.frame_progress(*window).is_none_or(|progress| progress.presented > waiting.presented);
            let unseen = control
                .window_state(*window)
                .is_none_or(|state| matches!(state.display, Display::Hidden | Display::Minimized));
            if (drawn || unseen) && waiting.told {
                named.extend(titles.get(window).map(|title| (*window, title.clone())));
            }
            !(drawn || unseen)
        });
        if self.waiting.is_empty() {
            if let Some(lane) = &self.lane {
                lane.cancel();
            }
        }
        named
    }

    /// The next kept input, in order, once its window waits no more.
    pub(super) fn next(&mut self) -> Option<Event> {
        let ready = match self.kept.front()? {
            Event::Window { window, .. } => !self.waiting.contains_key(window),
            _ => self.waiting.is_empty(),
        };
        if ready { self.kept.pop_front() } else { None }
    }
}

fn of(event: &Event) -> Option<WindowKey> {
    match event {
        Event::Window { window, .. } => Some(*window),
        _ => None,
    }
}

fn is_move(event: &Event) -> bool {
    matches!(event, Event::Window { event: WindowEvent::PointerMoved(_), .. })
}

/// What the person does in a window, and what says how to read it: the keyboard came or went, events were lost.
fn is_input(event: &Event) -> bool {
    match event {
        Event::EventsLost { .. } => true,
        Event::Window { event, .. } => matches!(
            event,
            WindowEvent::Key(_)
                | WindowEvent::Text(_)
                | WindowEvent::Ime(_)
                | WindowEvent::ModifiersChanged { .. }
                | WindowEvent::FocusChanged { .. }
                | WindowEvent::PointerMoved(_)
                | WindowEvent::PointerEntered(_)
                | WindowEvent::PointerLeft(_)
                | WindowEvent::PointerButton(_)
                | WindowEvent::Wheel(_)
                | WindowEvent::Contact(_)
                | WindowEvent::FilesDropped(_)
        ),
        _ => false,
    }
}
