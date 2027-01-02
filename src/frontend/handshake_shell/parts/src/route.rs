//! Input of the window to the part it is for.

use handshake_shell_input::{Composition, Input, InputEvent, KeyPhase, LogicalKey, NamedKey};
use handshake_shell_part::{key_of, CursorShape, OpenTarget, PartInput, Place, WHEEL_LINE};
use handshake_shell_window::{
    ClientPoint, ContactPhase, Control, FilesDropped, Modifiers, PointerButton, PressState, WHEEL_DETENT,
};
use kumihimo_ui::composition::CompositionEvent;
use kumihimo_ui::controls::Mods;
use kumihimo_ui::geom::Point;

use crate::state::{By, State, FOOT};

/// How close to the divider it is taken, in logical pixels.
const GRAB: f32 = 4.0;
/// Two presses are a double click within this time (nanoseconds) and distance.
const DOUBLE: u64 = 500_000_000;
const NEAR: f32 = 4.0;
/// The part with the account page.
pub(crate) const ACCOUNT: &str = "account";

#[derive(Default)]
pub(crate) struct Pointer {
    at: Point,
    /// The part the pointer is over, or is held by while a button is down.
    over: Option<usize>,
    held: u32,
    pub(crate) divider: bool,
    contact: Option<u64>,
    click: Option<(Point, u64, PointerButton, u32)>,
    mods: Modifiers,
    /// What is dragged from one part to another.
    carried: Option<Vec<OpenTarget>>,
}

impl Pointer {
    /// What it was over is not shown any more.
    pub(crate) fn let_go(&mut self) {
        (self.over, self.divider, self.click, self.carried) = (None, false, None, None);
    }
}

fn mods(held: Modifiers) -> Mods {
    Mods { shift: held.shift, command: held.control, alt: held.alt }
}

impl State {
    fn place(&self, at: ClientPoint) -> Point {
        Point::new((at.x / self.scale) as f32, (at.y / self.scale) as f32)
    }

    pub(crate) fn input(&mut self, control: &Control, event: &InputEvent) {
        if self.slots.is_empty() {
            return;
        }
        let by = By { at: event.at(), origin: event.origin(), stamp: event.stamp() };
        let held = mods(self.pointer.mods);
        if let Input::Key(key) = event.input() {
            if self.alt_alone(key, held.command) {
                return;
            }
        }
        match event.input() {
            Input::Modifiers(now) => self.pointer.mods = *now,
            Input::Key(key) if key.phase != KeyPhase::Release && !key.focus_sync => {
                let repeat = key.phase == KeyPhase::Repeat;
                let now = self.pointer.mods;
                if self.menu_key(control, by, &key.logical) {
                    return;
                }
                if self.records()
                    || !self.own_key(control, by, &key.logical)
                        && !self.shortcut(control, by, key, now, repeat)
                        && !self.menu_letter(&key.logical, now.alt, now.control)
                {
                    let input = PartInput::Key { key: key_of(key), mods: held, repeat, exact: key };
                    self.give(control, by, self.focus, &input);
                }
            }
            Input::Text(_) if self.menus_open() || self.typed_by_shortcut() => {}
            Input::Text(text) => self.give(control, by, self.focus, &PartInput::Text(text.as_str())),
            Input::Ime(ime) => {
                let known = self.targets.iter().rev().find(|known| known.0 == ime.target).copied();
                if let Some((_, part, field)) = known.filter(|known| self.is_free(known.1)) {
                    let change = composed(&ime.change);
                    self.give(control, by, part, &PartInput::Compose { field, change });
                }
            }
            Input::PointerMoved(at) => self.moved(control, by, self.place(*at)),
            Input::PointerLeft if self.pointer.held == 0 => self.over(control, by, None),
            Input::PointerButton { button, state, position } => {
                let at = position.map_or(self.pointer.at, |at| self.place(at));
                match state {
                    PressState::Pressed => self.pressed(control, by, at, *button),
                    PressState::Released => self.released(control, by, at, *button),
                }
            }
            Input::Contact { contact, phase, position, .. } => {
                let at = self.place(*position);
                match phase {
                    ContactPhase::Started if self.pointer.contact.is_none() => {
                        self.pointer.contact = Some(*contact);
                        self.moved(control, by, at);
                        self.pressed(control, by, at, PointerButton::Primary);
                    }
                    _ if self.pointer.contact != Some(*contact) => {}
                    ContactPhase::Started | ContactPhase::Moved => self.moved(control, by, at),
                    ContactPhase::Ended | ContactPhase::Cancelled => {
                        self.pointer.contact = None;
                        self.released(control, by, at, PointerButton::Primary);
                    }
                }
            }
            Input::Wheel(wheel) => {
                let at = wheel.position.map_or(self.pointer.at, |at| self.place(at));
                let lines = control.wheel_settings().lines.unwrap_or(3) as f32;
                if self.menu_wheel(at, wheel.y as f32 / WHEEL_DETENT as f32 * lines * WHEEL_LINE) {
                    return;
                }
                if let Some(part) = self.part_at(at) {
                    let settings = control.wheel_settings();
                    let page = self.slots[part].area.h();
                    let line = settings.lines.map_or(page, |lines| lines as f32 * WHEEL_LINE);
                    let detents = |turn: i32| turn as f32 / WHEEL_DETENT as f32;
                    let input = PartInput::Wheel {
                        at: self.local(part, at),
                        x: detents(wheel.x) * settings.characters as f32 * WHEEL_LINE / 2.0,
                        y: detents(wheel.y) * line,
                        mods: held,
                    };
                    self.give(control, by, part, &input);
                }
            }
            _ => {}
        }
    }

    pub(crate) fn files(&mut self, control: &Control, files: &FilesDropped) {
        let at = files.position.map_or(self.pointer.at, |at| {
            self.place(ClientPoint { x: f64::from(at.x), y: f64::from(at.y) })
        });
        if let Some(part) = self.part_at(at) {
            let by = By { at: files.stamp.received(), origin: files.stamp.origin(), stamp: Some(&files.stamp) };
            self.move_focus(control, by, part);
            let at = self.local(part, at);
            self.give(control, by, part, &PartInput::Files { at, paths: &files.paths });
        }
    }

    /// Keys of the window itself; whether it was one.
    fn own_key(&mut self, control: &Control, by: By<'_>, key: &LogicalKey) -> bool {
        if *key == LogicalKey::Named(NamedKey::Escape) && self.stop_carrying(control, by) {
            return true;
        }
        match (key, self.above) {
            (LogicalKey::Named(NamedKey::Escape), Some(above)) => {
                self.hide(control, by, above);
                true
            }
            (LogicalKey::Named(NamedKey::F6), None) => {
                let held = self.pointer.mods;
                if held.control {
                    let many = self.slots.len();
                    let next = (1..many).map(|step| (self.focus + step) % many).find(|part| {
                        !self.beside.contains(part) && self.slots[*part].place == Place::Beside
                    });
                    if let Some(next) = next {
                        self.show(control, by, next);
                    }
                } else {
                    let round: Vec<usize> = self.beside.iter().copied().chain(self.top_part()).collect();
                    let many = round.len();
                    let at = round.iter().position(|part| *part == self.focus).unwrap_or(0);
                    let step = if held.shift { many.saturating_sub(1) } else { 1 };
                    if let Some(part) = round.get((at + step) % many.max(1)).copied() {
                        self.move_focus(control, by, part);
                    }
                }
                true
            }
            _ => false,
        }
    }

    /// The part that it came from hears no more of this press.
    pub(crate) fn begin_carrying(&mut self, control: &Control, by: By<'_>, part: usize, what: Vec<OpenTarget>) {
        if self.pointer.held > 0 && !what.is_empty() {
            (self.pointer.over, self.pointer.click) = (None, None);
            self.pointer.carried = Some(what);
            self.give(control, by, part, &PartInput::PointerLeft);
        }
    }

    /// Nothing is dropped. False: nothing was dragged.
    fn stop_carrying(&mut self, control: &Control, by: By<'_>) -> bool {
        let was = self.pointer.carried.take().is_some();
        if was {
            if let Some(part) = self.pointer.over.take() {
                self.give(control, by, part, &PartInput::CarriedAway);
            }
            self.todo.cursor = Some(CursorShape::Arrow);
            self.todo.redraw = true;
        }
        was
    }

    fn carried(&mut self, control: &Control, by: By<'_>, at: Point, what: &[OpenTarget]) {
        let part = self.part_at(at);
        if self.pointer.over != part {
            if let Some(before) = std::mem::replace(&mut self.pointer.over, part) {
                self.give(control, by, before, &PartInput::CarriedAway);
            }
        }
        self.todo.cursor = Some(CursorShape::NotAllowed);
        if let Some(part) = part {
            self.give(control, by, part, &PartInput::Carried { at: self.local(part, at), what });
        }
    }

    fn at_divider(&self, at: Point) -> bool {
        let on_top = self.top_part().is_some_and(|part| self.slots[part].area.contains(at));
        self.above.is_none() && !on_top && at.y >= self.body() && self.divider().is_some_and(|x| (at.x - x).abs() <= GRAB)
    }

    /// The pointer went to another part, or away.
    fn over(&mut self, control: &Control, by: By<'_>, part: Option<usize>) {
        if self.pointer.over != part {
            if let Some(before) = std::mem::replace(&mut self.pointer.over, part) {
                self.give(control, by, before, &PartInput::PointerLeft);
            }
        }
    }

    fn moved(&mut self, control: &Control, by: By<'_>, at: Point) {
        self.pointer.at = at;
        if self.pointer.divider {
            if self.size.0 > 0.0 {
                self.share = (at.x / self.size.0).clamp(0.05, 0.95);
                self.todo.redraw = true;
            }
            return;
        }
        if let Some(what) = self.pointer.carried.take() {
            self.carried(control, by, at, &what);
            self.pointer.carried = Some(what);
            return;
        }
        if self.pointer.held == 0 && self.menu_moved(at) {
            self.todo.cursor = Some(CursorShape::Arrow);
            self.over(control, by, None);
            return;
        }
        if self.pointer.held == 0 {
            let divider = self.at_divider(at);
            self.todo.cursor = Some(if divider { CursorShape::ResizeColumns } else { CursorShape::Arrow });
            let part = if divider { None } else { self.part_at(at) };
            self.over(control, by, part);
        }
        if let Some(part) = self.pointer.over {
            let input = PartInput::PointerMoved { at: self.local(part, at), mods: mods(self.pointer.mods) };
            self.give(control, by, part, &input);
        }
    }

    fn pressed(&mut self, control: &Control, by: By<'_>, at: Point, button: PointerButton) {
        self.pointer.at = at;
        if self.pointer.held == 0 && self.menu_pressed(control, by, at) {
            self.over(control, by, None);
            self.pointer.held = 1;
            return;
        }
        // The foot says who is signed in; the account page stands behind it.
        if self.pointer.held == 0 && button == PointerButton::Primary && at.y >= self.size.1 - FOOT {
            self.over(control, by, None);
            self.pointer.held = 1;
            if let Some(account) = self.slots.iter().position(|slot| slot.id == ACCOUNT) {
                match self.above == Some(account) {
                    true => self.hide(control, by, account),
                    false => self.show(control, by, account),
                }
            }
            return;
        }
        if self.pointer.held == 0 {
            if self.at_divider(at) {
                self.pointer.divider = button == PointerButton::Primary;
                self.over(control, by, None);
            } else {
                let part = self.part_at(at);
                if let Some(above) = self.above.filter(|above| part != Some(*above)) {
                    self.hide(control, by, above);
                }
                self.over(control, by, part);
            }
        }
        self.pointer.held += 1;
        self.keys_of.forget();
        let Some(part) = self.pointer.over else {
            return;
        };
        let now = by.at.nanos();
        let clicks = match self.pointer.click {
            Some((before, then, same, clicks))
                if same == button
                    && now.saturating_sub(then) <= DOUBLE
                    && (before.x - at.x).abs() <= NEAR
                    && (before.y - at.y).abs() <= NEAR =>
            {
                clicks % 3 + 1
            }
            _ => 1,
        };
        self.pointer.click = Some((at, now, button, clicks));
        self.move_focus(control, by, part);
        let input = PartInput::PointerDown { at: self.local(part, at), button, clicks, mods: mods(self.pointer.mods) };
        self.give(control, by, part, &input);
    }

    fn released(&mut self, control: &Control, by: By<'_>, at: Point, button: PointerButton) {
        self.pointer.at = at;
        self.pointer.held = self.pointer.held.saturating_sub(1);
        if self.pointer.divider {
            self.pointer.divider = self.pointer.held > 0;
            return;
        }
        if self.pointer.held == 0 {
            if let Some(what) = self.pointer.carried.take() {
                self.carried(control, by, at, &what);
                self.todo.cursor = Some(CursorShape::Arrow);
                if let Some(part) = self.pointer.over {
                    self.move_focus(control, by, part);
                    self.give(control, by, part, &PartInput::Dropped { at: self.local(part, at), what: &what });
                }
                return;
            }
        }
        if let Some(part) = self.pointer.over.filter(|_| self.pointer.carried.is_none()) {
            let input = PartInput::PointerUp { at: self.local(part, at), button, mods: mods(self.pointer.mods) };
            self.give(control, by, part, &input);
        }
        if self.pointer.held == 0 {
            self.over(control, by, self.part_at(at));
        }
    }
}

fn composed(change: &Composition) -> CompositionEvent {
    match change {
        Composition::Enabled => CompositionEvent::Enabled,
        Composition::Preedit { text, cursor } => {
            CompositionEvent::Preedit { text: text.as_str().to_owned(), cursor: cursor.clone() }
        }
        Composition::Commit(text) => CompositionEvent::Commit(text.as_str().to_owned()),
        Composition::Cancel => CompositionEvent::Cancel,
        _ => CompositionEvent::Disabled,
    }
}
