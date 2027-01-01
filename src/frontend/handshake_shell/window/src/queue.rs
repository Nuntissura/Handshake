//! The events between the operating system's callbacks and the host. Bounded, and in order.

use std::collections::VecDeque;

use crate::event::{Event, WindowEvent};

/// The most events kept for a host that does not take them.
pub(crate) const MAX_EVENTS: usize = 4096;

/// Events in the order they happened. A run of pointer moves, sizes or positions of one window is kept as its newest
/// member, so the order between different events never changes.
///
/// A loss is reported where it happened: [`Event::EventsLost`] comes after every event that was queued when the newest
/// loss of the report happened, and before every later one (MT-214 W7).
#[derive(Debug, Default)]
pub(crate) struct EventQueue {
    events: VecDeque<Event>,
    /// Events left out that the host was not told about yet.
    lost: u64,
    /// How many queued events come before that report.
    lost_after: usize,
}

impl EventQueue {
    pub(crate) fn push(&mut self, event: Event) {
        // An event after a loss is not folded into one from before it.
        let behind_loss = self.lost > 0 && self.lost_after == self.events.len();
        if let Some(last) = self.events.back_mut() {
            if !behind_loss && replaces(&event, last) {
                *last = event;
                return;
            }
        }
        let full = self.events.len() >= MAX_EVENTS && !self.make_room();
        if full && (!is_vital(&event) || self.events.len() >= MAX_EVENTS * 2) {
            self.note_loss();
            return;
        }
        self.events.push_back(event);
    }

    pub(crate) fn pop(&mut self) -> Option<Event> {
        if self.lost > 0 && self.lost_after == 0 {
            let count = std::mem::take(&mut self.lost);
            return Some(Event::EventsLost { count });
        }
        let event = self.events.pop_front()?;
        if self.lost > 0 {
            self.lost_after -= 1;
        }
        Some(event)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.events.is_empty() && self.lost == 0
    }

    /// An event was left out now, after everything queued.
    fn note_loss(&mut self) {
        self.lost = self.lost.saturating_add(1);
        self.lost_after = self.events.len();
    }

    /// Leave out the oldest pointer move. Nothing else can be left out without the host noticing.
    fn make_room(&mut self) -> bool {
        let Some(at) = self.events.iter().position(is_move) else {
            return false;
        };
        self.events.remove(at);
        self.note_loss();
        true
    }
}

fn is_move(event: &Event) -> bool {
    matches!(
        event,
        Event::Window {
            event: WindowEvent::PointerMoved(_),
            ..
        }
    )
}

/// Events without which the host would keep or wait for something that is gone.
fn is_vital(event: &Event) -> bool {
    match event {
        Event::Window { event, .. } => matches!(
            event,
            WindowEvent::Created { .. }
                | WindowEvent::CreateFailed { .. }
                | WindowEvent::Destroyed
                | WindowEvent::CloseRequested
                | WindowEvent::FrameDue { .. }
        ),
        Event::LoopStarted
        | Event::SystemSuspending
        | Event::SystemResumed
        | Event::SessionEnding
        | Event::ShutdownBegan
        | Event::LoopEnding => true,
        Event::MonitorsChanged | Event::EventsLost { .. } => false,
    }
}

fn replaces(newer: &Event, older: &Event) -> bool {
    match (newer, older) {
        (
            Event::Window { window, event },
            Event::Window {
                window: older_window,
                event: older_event,
            },
        ) if window == older_window => match (event, older_event) {
            (WindowEvent::PointerMoved(newer), WindowEvent::PointerMoved(older)) => {
                newer.stamp.origin == older.stamp.origin
                    && newer.stamp.device == older.stamp.device
                    && newer.stamp.modifiers == older.stamp.modifiers
            }
            (WindowEvent::Resized { .. }, WindowEvent::Resized { .. })
            | (WindowEvent::Moved { .. }, WindowEvent::Moved { .. })
            | (WindowEvent::CloseRequested, WindowEvent::CloseRequested) => true,
            _ => false,
        },
        (Event::MonitorsChanged, Event::MonitorsChanged) => true,
        _ => false,
    }
}
