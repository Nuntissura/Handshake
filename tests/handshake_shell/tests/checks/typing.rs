//! Composed text, as an input method sends it, for two text fields of one window.

use std::collections::BTreeMap;

use handshake_shell_input::{
    Attribution, CaretPlace, Composition, EventTime, FocusBy, Input, InputStamp, InputTracker, LogicalRect, ScaleFactor,
    TextFocus, TextTarget, TypedText, WindowKey,
};
use handshake_shell_window::{
    Display, Event, ImeChange, ImeInput, PhysicalRect, PhysicalSize, WindowClass, WindowEvent, WindowState,
};

const WINDOW: WindowKey = WindowKey::from_number(1);
const WHO: Attribution = Attribution { actor: 1, session: 1, correlation: 1 };

fn place(scroll_y: f64) -> CaretPlace {
    CaretPlace {
        viewport: LogicalRect { x: 10.0, y: 20.0, width: 100.0, height: 50.0 },
        caret: LogicalRect { x: 5.0, y: 30.0, width: 1.0, height: 10.0 },
        scroll_x: 0.0,
        scroll_y,
    }
}

/// AC214-6, PROT-060: in every order of eight things that can happen, five at a time, each composition belongs to one
/// field and ends once, each text is entered once, what was not entered is dropped once, and nothing follows the end.
#[test]
fn composed_text_is_entered_once() {
    const KINDS: u32 = 8;
    const LENGTH: u32 = 5;
    let mut wrong = Vec::new();
    for order in 0..KINDS.pow(LENGTH) {
        let now = |at: u32| EventTime::from_nanos(u64::from(at) + 1);
        let window = |event| Event::Window { window: WINDOW, event };
        let ime = |change, at| {
            window(WindowEvent::Ime(ImeInput { change, stamp: InputStamp::model_action(WHO, now(at)) }))
        };
        let state = WindowState {
            class: WindowClass::Quiet,
            display: Display::Normal,
            focused: true,
            outer: PhysicalRect::new(0, 0, 200, 100),
            inner: PhysicalSize::new(200, 100),
            scale: ScaleFactor::ONE,
            monitor: None,
            native_tokens: 0,
        };
        let mut tracker = InputTracker::new();
        let focus = |target| Some(TextFocus { target: TextTarget(target), accepts_ime: true, caret: place(0.0) });
        let mut events = tracker.feed(now(0), &window(WindowEvent::Created { command: 1, state }));
        events.extend(tracker.feed(now(0), &window(WindowEvent::FocusChanged { focused: true })));
        events.extend(tracker.focus_text(WINDOW, focus(1), FocusBy::Host, now(0)).expect("the first field"));
        let text = || TypedText::new("かな");
        // Every order begins with a composition and ends with the window gone.
        let steps = (0..LENGTH).map(|at| order / KINDS.pow(at) % KINDS);
        for (at, step) in std::iter::once(0).chain(steps).chain([KINDS]).enumerate() {
            let at = at as u32 + 1;
            let event = match step {
                0 => ime(ImeChange::Started, at),
                1 => ime(ImeChange::Preedit { text: text(), cursor: None }, at),
                2 => ime(ImeChange::Commit(text()), at),
                3 => ime(ImeChange::Ended, at),
                4 => ime(ImeChange::Completed, at),
                5 | 6 => {
                    let moved = tracker.focus_text(WINDOW, focus(u64::from(step) - 4), FocusBy::Host, now(at));
                    events.extend(moved.expect("the host moves the focus"));
                    continue;
                }
                7 => window(WindowEvent::FocusChanged { focused: false }),
                _ => window(WindowEvent::Destroyed),
            };
            events.extend(tracker.feed(now(at), &event));
        }
        // For each composition: its field, whether it shows text that was not entered yet, and whether it ended.
        let mut seen: BTreeMap<u64, (TextTarget, bool, bool)> = BTreeMap::new();
        let (mut good, mut entered) = (true, 0);
        for event in &events {
            let Input::Ime(ime) = event.input() else { continue };
            let id = ime.composition.number();
            if ime.change == Composition::Enabled {
                good &= seen.insert(id, (ime.target, false, false)).is_none();
                continue;
            }
            let Some((target, open, ended)) = seen.get_mut(&id) else {
                good = false;
                continue;
            };
            good &= *target == ime.target && !*ended;
            match ime.change {
                Composition::Preedit { .. } => *open = true,
                Composition::Commit(_) => {
                    entered += 1;
                    *open = false;
                }
                Composition::Cancel => good &= std::mem::take(open),
                _ => {
                    good &= !*open;
                    *ended = true;
                }
            }
        }
        let sent = (0..LENGTH).filter(|at| order / KINDS.pow(*at) % KINDS == 2).count();
        good &= !seen.is_empty() && seen.values().all(|(_, _, ended)| *ended) && entered <= sent;
        if !good && wrong.len() < 5 {
            wrong.push(format!("order {order}: {events:?}"));
        }
    }
    // The place for the candidate list follows the caret when the text scrolls and when the scale changes.
    let area = |scroll, dpi| {
        let area = place(scroll).candidate_area(ScaleFactor::from_dpi(dpi).expect("a scale")).expect("a place");
        (area.x, area.y, area.width, area.height)
    };
    let places = [area(0.0, 96), area(20.0, 96), area(20.0, 192)];
    if places != [(15, 50, 1, 10), (15, 30, 1, 10), (30, 60, 2, 20)] {
        wrong.push(format!("the candidate list is at {places:?}"));
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}
