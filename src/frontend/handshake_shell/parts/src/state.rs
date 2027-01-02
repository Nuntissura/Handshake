//! Which parts there are, which are shown and where, and which has the keyboard.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::time::Duration;

use handshake_shell_accessibility::NodeKey;
use handshake_shell_backend::Backend;
use handshake_shell_input::{CaretPlace, LogicalRect, TextFocus, TextTarget};
use handshake_shell_part::{ClipboardFiles, Closing, CursorShape, Layout, OpenTarget, Part, PartContext, PartInput, Place, WindowClipboard, WindowKeeper, Wishes};
use handshake_shell_window::{CommandSource, Control, EventTime, InputStamp, Origin};
use handshake_shortcuts::{Shortcuts, COMMANDS};
use kumihimo_ui::design::Design;
use kumihimo_ui::geom::{Point, Rect};
use kumihimo_ui::icons::IconSet;
use kumihimo_ui::semantic::fnv64;
use kumihimo_ui::text::Text;
use kumihimo_vulkan::kept::KeptFrames;
use kumihimo_ui::tokens::Theme;

use crate::draw::kept_frames;
use crate::keys::Keys;
use crate::menus::Menus;
use crate::route::{Pointer, ACCOUNT};

/// The line above the part that has the keyboard, in logical pixels.
const MARK: f32 = 2.0;
/// The line at the foot of the window, in logical pixels.
pub(crate) const FOOT: f32 = 24.0;
/// The narrowest column, in logical pixels.
const NARROWEST: f32 = 80.0;
/// Narrower than this, a text or a page cannot be read.
const READABLE: f32 = 360.0;
const NOT_SAVED: &str = "Text is not saved. Sign in to save it. Closing the window again gives it up.";
const NOT_YET: &str = "Text is not saved. Wait until the workspace is open, save it, and log out then.";

pub(crate) struct Slot {
    pub(crate) part: Box<dyn Part>,
    pub(crate) id: &'static str,
    /// Keeps its accessibility keys and text targets apart from the other parts'.
    pub(crate) salt: u64,
    pub(crate) place: Place,
    /// Where it is in the window, in logical pixels.
    pub(crate) area: Rect,
}

/// What the program has to do after a call.
#[derive(Default)]
pub(crate) struct Todo {
    pub(crate) redraw: bool,
    pub(crate) cursor: Option<CursorShape>,
    pub(crate) again: Option<Duration>,
    pub(crate) close: bool,
}

/// Who did something, when, and the stamp that gives a person's input its authority.
#[derive(Clone, Copy)]
pub(crate) struct By<'a> {
    pub(crate) at: EventTime,
    pub(crate) origin: Origin,
    pub(crate) stamp: Option<&'a InputStamp>,
}

pub(crate) struct State {
    pub(crate) scale: f64,
    /// Of the window, in logical pixels.
    pub(crate) size: (f32, f32),
    pub(crate) slots: Vec<Slot>,
    /// The parts beside each other, from the left: one or two.
    pub(crate) beside: Vec<usize>,
    pub(crate) above: Option<usize>,
    /// The sign-in page. Without one everything is always shown.
    gate: Option<usize>,
    /// Only the sign-in page is shown, and nothing else gets input or commands.
    pub(crate) locked: bool,
    /// The parts are asked because the person logs out, not because the window closes.
    leaving: bool,
    /// The window was to be closed while text of the locked parts is not saved.
    close_told: bool,
    /// The part with the keyboard, among those shown.
    pub(crate) focus: usize,
    /// The part beside that had it before one was shown above.
    before: Option<usize>,
    /// The window has the keyboard.
    pub(crate) keyboard: bool,
    /// The share of the left column.
    pub(crate) share: f32,
    pub(crate) pointer: Pointer,
    pub(crate) keys_of: Keys,
    pub(crate) menus: Menus,
    pub(crate) text: Text,
    pub(crate) icons: IconSet,
    /// What the graphics card still has of the frames before.
    pub(crate) frames: KeptFrames,
    pub(crate) design: &'static Design,
    /// Whether a frame was drawn that assistive tools were not told of.
    pub(crate) drawn: bool,
    /// Which part each accessibility key is of.
    pub(crate) keys: BTreeMap<NodeKey, usize>,
    /// The text focus as the input tracker has it.
    pub(crate) given: Option<(TextTarget, bool)>,
    /// Text targets given out, newest last: composed text can still come for one that lost the focus.
    pub(crate) targets: Vec<(TextTarget, usize, NodeKey)>,
    pub(crate) keeper: Box<dyn WindowKeeper>,
    pub(crate) backend: Rc<Backend>,
    /// Whether the parts were told of the backend at the start.
    told: bool,
    /// What the foot of the window says.
    pub(crate) foot: String,
    /// The layout as the keeper knows it.
    kept: Layout,
    pub(crate) commands: u64,
    pub(crate) todo: Todo,
}

impl State {
    pub(crate) fn new(scale: f64, parts: Vec<Box<dyn Part>>, keeper: Box<dyn WindowKeeper>, shortcuts: Rc<RefCell<Shortcuts>>, backend: Rc<Backend>, text: Text) -> Self {
        let slots: Vec<Slot> = parts
            .into_iter()
            .map(|part| Slot { id: part.id(), salt: fnv64(part.id()), place: part.place(), area: Rect::default(), part })
            .collect();
        let keys_of = Keys::new(shortcuts, slots.iter().flat_map(|slot| slot.part.runs().iter().copied()));
        let beside: Vec<usize> = (0..slots.len()).filter(|at| slots[*at].place == Place::Beside).take(2).collect();
        let gate = slots.iter().position(|slot| slot.id == ACCOUNT);
        let locked = gate.is_some() && !keeper.is_open();
        let first = beside.first().copied();
        let mut state = Self {
            scale,
            size: (0.0, 0.0),
            gate,
            locked,
            leaving: false,
            close_told: false,
            focus: gate.filter(|_| locked).or(first).unwrap_or(0),
            before: first.filter(|_| locked),
            beside,
            above: gate.filter(|_| locked),
            slots,
            keyboard: false,
            share: 0.28,
            pointer: Pointer::default(),
            keys_of,
            menus: Menus::default(),
            text,
            icons: IconSet::default(),
            frames: kept_frames(),
            design: Design::builtin(Theme::Dark),
            drawn: false,
            keys: BTreeMap::new(),
            given: None,
            targets: Vec::new(),
            keeper,
            backend,
            told: false,
            foot: String::new(),
            kept: Layout::default(),
            commands: 0,
            todo: Todo::default(),
        };
        state.kept = state.layout();
        state
    }

    /// The shown parts, in the order they are drawn.
    pub(crate) fn shown(&self) -> Vec<usize> {
        if self.locked {
            return self.gate.into_iter().collect();
        }
        let corner = (0..self.slots.len())
            .filter(|part| self.slots[*part].place.is_corner() && !self.slots[*part].area.is_empty());
        self.beside.iter().copied().chain(self.top_part()).chain(self.above).chain(corner).collect()
    }

    /// The part under the menus that is always there.
    pub(crate) fn top_part(&self) -> Option<usize> {
        self.slots.iter().position(|slot| slot.place.is_top()).filter(|_| !self.locked)
    }

    /// The height that stays free for it.
    pub(crate) fn strip(&self) -> f32 {
        self.top_part().map_or(0.0, |part| self.slots[part].part.strip().max(0.0))
    }

    /// The height that it gets.
    pub(crate) fn top_height(&self, part: usize) -> f32 {
        self.slots[part].part.height().min(self.size.1 - FOOT - self.top() - 16.0).max(0.0)
    }

    /// Where the parts beside each other begin.
    pub(crate) fn body(&self) -> f32 {
        self.top() + self.strip()
    }

    /// The part beside that has the keyboard, or gets it back.
    fn under(&self) -> usize {
        let elsewhere = self.above.is_some() || self.slots.get(self.focus).is_some_and(|slot| slot.place.is_top());
        self.before.filter(|_| elsewhere).unwrap_or(self.focus)
    }

    /// Whether this part may do something now.
    pub(crate) fn is_free(&self, part: usize) -> bool {
        !self.locked || self.gate == Some(part)
    }

    /// Shows only the sign-in page, or the work again, as the keeper says.
    fn follow_gate(&mut self, control: &Control) {
        let Some(gate) = self.gate else { return };
        let locked = !self.keeper.is_open();
        if locked == self.locked {
            return;
        }
        self.locked = locked;
        self.close_told = false;
        self.keys_of.forget();
        self.close_menus();
        self.pointer.let_go();
        self.todo.redraw = true;
        if locked {
            self.leaving = false;
            if self.slots[self.focus].place == Place::Beside {
                self.before = Some(self.focus);
            }
            self.above = Some(gate);
            self.move_focus(control, By::window(control), gate);
        } else if self.backend.sign_in_seen(|sign_in| sign_in.error().is_none()) {
            self.hide(control, By::window(control), gate);
        }
    }

    /// The person wants to log out: first the parts ask about what would be lost.
    fn leave(&mut self, control: &Control) {
        self.leaving = true;
        if self.locked && self.slots.iter_mut().any(|slot| slot.part.closing() == Closing::Asks) {
            self.leaving = false;
            self.keys_of.said = Some(NOT_YET.to_owned());
            self.todo.redraw = true;
        } else if self.locked || self.are_ready(control) {
            self.leaving = false;
            self.backend.log_out();
        }
    }

    fn layout(&self) -> Layout {
        let id = |part: &usize| self.slots.get(*part).map(|slot| slot.id.to_owned()).unwrap_or_default();
        // A part above or under the menus is not part of it; the one below gets the keyboard back.
        Layout { beside: self.beside.iter().map(id).collect(), share: self.share, focus: id(&self.under()) }
    }

    /// Put back the layout that the keeper has, and tell it of a change that was made here.
    pub(crate) fn keep(&mut self, control: &Control) {
        let layout = self.keeper.restore();
        if self.keeper.person_left() {
            for slot in &mut self.slots {
                slot.part.person_left();
            }
            self.todo.redraw = true;
        }
        self.follow_gate(control);
        if self.locked {
            return;
        }
        if let Some(layout) = layout {
            let find = |id: &String| self.slots.iter().position(|slot| slot.id == id && slot.place == Place::Beside);
            let mut beside: Vec<usize> = Vec::new();
            for part in layout.beside.iter().filter_map(find) {
                if beside.len() < 2 && !beside.contains(&part) {
                    beside.push(part);
                }
            }
            let focus = find(&layout.focus);
            if let Some(first) = beside.first().copied() {
                self.beside = beside;
                if layout.share.is_finite() {
                    self.share = layout.share.clamp(0.05, 0.95);
                }
                let focus = focus.filter(|part| self.beside.contains(part)).unwrap_or(first);
                if self.above.is_some() || self.slots[self.focus].place.is_top() {
                    self.before = Some(focus);
                } else {
                    self.move_focus(control, By::window(control), focus);
                }
                self.todo.redraw = true;
            }
            self.kept = self.layout();
        } else if !self.pointer.divider {
            let now = self.layout();
            if now != self.kept {
                self.keeper.changed(&now);
                self.kept = now;
            }
        }
    }

    /// Where the divider is, when there are two columns.
    pub(crate) fn divider(&self) -> Option<f32> {
        (self.beside.len() == 2).then(|| {
            let most = (self.size.0 - NARROWEST).max(NARROWEST);
            (self.size.0 * self.share).round().clamp(NARROWEST, most)
        })
    }

    pub(crate) fn lay_out(&mut self, size: (f32, f32)) {
        self.size = size;
        self.lay_out_bar();
        let (bar, top) = (self.top(), self.body());
        let (width, height) = (size.0, (size.1 - FOOT).max(0.0));
        match (self.divider(), self.beside.as_slice()) {
            (Some(x), &[left, right]) => {
                self.slots[left].area = Rect::new(0.0, top + MARK, x.min(width), height.max(top + MARK));
                self.slots[right].area = Rect::new((x + 1.0).min(width), top + MARK, width, height.max(top + MARK));
            }
            (_, &[only]) => self.slots[only].area = Rect::new(0.0, top, width, height.max(top)),
            _ => {}
        }
        if let Some(part) = self.top_part() {
            let high = self.top_height(part);
            let slot = &mut self.slots[part];
            if let Place::Top { width: w } = slot.place {
                let w = w.min(width - 32.0).max(0.0);
                slot.area = Rect::xywh(((width - w) / 2.0).round(), bar, w, high);
            }
        }
        // In the corner, one part above the other.
        let mut end = height - 16.0;
        for slot in &mut self.slots {
            if let Place::Corner { width: w } = slot.place {
                let (w, h) = (w.min(width - 32.0).max(0.0), slot.part.height().min(end - top - 16.0).max(0.0));
                slot.area = if h > 0.0 { Rect::xywh(width - w - 16.0, end - h, w, h) } else { Rect::default() };
                end -= if h > 0.0 { h + 8.0 } else { 0.0 };
            }
        }
        if let Some(above) = self.above {
            let slot = &mut self.slots[above];
            if let Place::Above { width: w, height: h } = slot.place {
                let (w, h) = (w.min(width - 32.0).max(0.0), h.min(height - 64.0).max(0.0));
                slot.area = Rect::xywh(((width - w) / 2.0).round(), 48.0_f32.min((height - h) / 2.0).max(top), w, h);
            }
        }
    }

    /// The topmost part at a place of the window.
    pub(crate) fn part_at(&self, at: Point) -> Option<usize> {
        self.shown().into_iter().rev().find(|part| self.slots[*part].area.contains(at))
    }

    pub(crate) fn local(&self, part: usize, at: Point) -> Point {
        let area = self.slots[part].area;
        Point::new(at.x - area.x0, at.y - area.y0)
    }

    /// Give a part its input and carry out what it asks for.
    pub(crate) fn give(&mut self, control: &Control, by: By<'_>, part: usize, input: &PartInput<'_>) {
        if !matches!(input, PartInput::PointerMoved { .. } | PartInput::PointerLeft) {
            self.todo.redraw = true;
        }
        let ((), wishes) = self.call(control, by, part, |part, context| part.input(input, context));
        self.carry_out(control, by, part, wishes);
    }

    pub(crate) fn call<R>(
        &mut self,
        control: &Control,
        by: By<'_>,
        part: usize,
        does: impl FnOnce(&mut dyn Part, &mut PartContext<'_>) -> R,
    ) -> (R, Wishes) {
        self.commands += 1;
        let clipboard = Clipboard { control, by, id: crate::FIRST_COMMAND + self.commands };
        let mut context = PartContext::new(by.at, by.origin, self.design, &mut self.text, self.keeper.motion(), &self.backend, &clipboard);
        let result = does(self.slots[part].part.as_mut(), &mut context);
        (result, context.into_wishes())
    }

    pub(crate) fn carry_out(&mut self, control: &Control, by: By<'_>, part: usize, wishes: Wishes) {
        if !self.is_free(part) {
            return;
        }
        self.todo.redraw |= wishes.redraw;
        self.todo.cursor = wishes.cursor.or(self.todo.cursor);
        if wishes.close_window && self.leaving {
            self.leave(control);
            return;
        }
        self.todo.close |= wishes.close_window;
        if wishes.hide {
            self.hide(control, by, part);
        }
        if let Some(part) = wishes.show.and_then(|id| self.slots.iter().position(|slot| slot.id == id)) {
            self.show(control, by, part);
        }
        if let Some(part) = wishes.reveal.and_then(|id| self.slots.iter().position(|slot| slot.id == id)) {
            self.reveal(part);
        }
        if let Some(target) = wishes.open {
            self.open(control, by, &target);
        }
        if let Some(what) = wishes.carry {
            self.begin_carrying(control, by, part, what);
        }
        if let Some((spot, at, without)) = wishes.menu {
            let area = self.slots[part].area;
            self.open_spot(spot, Point::new(area.x0 + at.x, area.y0 + at.y), &without);
        }
        if let Some(command) = wishes.run.and_then(|name| COMMANDS.iter().find(|command| command.name == name)) {
            self.ask_command(control, by, command);
        }
    }

    /// The side that a part takes when there are two: a list the one with a list, everything else one without that is
    /// wide enough. `wished` is the one that it gets when both would do.
    fn side_for(&self, part: usize, wished: usize) -> usize {
        let wide = |at: usize| {
            let left = self.divider().unwrap_or(0.0);
            if at == 0 { left } else { self.size.0 - left }
        };
        let is_list = self.keeper.is_list(self.slots[part].id);
        let has_list = |at: usize| self.keeper.is_list(self.slots[self.beside[at]].id);
        let fits = |at: usize| has_list(at) == is_list && (is_list || wide(at) >= READABLE);
        let wider = usize::from(wide(1) > wide(0));
        match (fits(wished), fits(1 - wished)) {
            (true, _) => wished,
            (false, true) => 1 - wished,
            (false, false) if is_list => 1 - wider,
            (false, false) => wider,
        }
    }

    /// Shows a part beside the one with the keyboard.
    fn reveal(&mut self, part: usize) {
        if self.locked || self.slots[part].place != Place::Beside || self.beside.contains(&part) {
            return;
        }
        let under = self.under();
        match self.beside.iter().position(|shown| *shown == under) {
            Some(at) if self.beside.len() == 2 => {
                let at = self.side_for(part, 1 - at);
                self.beside[at] = part;
            }
            _ if self.beside.len() < 2 => self.beside.push(part),
            _ => return,
        }
        self.todo.redraw = true;
    }

    fn open(&mut self, control: &Control, by: By<'_>, target: &OpenTarget) {
        if self.locked {
            return;
        }
        for part in 0..self.slots.len() {
            let (opened, mut wishes) = self.call(control, by, part, |part, context| part.open(target, context));
            // A part that is asked to open something must not hand it on again.
            wishes.open = None;
            if opened {
                // It does not take the place of the part that asked, such as the tree of files.
                self.reveal(part);
                self.show(control, by, part);
            }
            self.carry_out(control, by, part, wishes);
            if opened {
                return;
            }
        }
    }

    pub(crate) fn show(&mut self, control: &Control, by: By<'_>, part: usize) {
        if self.slots[part].place.is_corner() || !self.is_free(part) {
            return;
        }
        if matches!(self.slots[part].place, Place::Above { .. }) {
            if self.slots[self.focus].place == Place::Beside {
                self.note_place();
            }
            self.above = Some(part);
        } else if self.slots[part].place.is_top() {
            self.above = None;
        } else {
            let under = if self.slots[self.focus].place.is_top() { self.under() } else { self.focus };
            self.above = None;
            if !self.beside.contains(&part) {
                match self.beside.len() {
                    2 => {
                        let at = usize::from(self.beside[1] == under);
                        let at = self.side_for(part, at);
                        self.beside[at] = part;
                    }
                    _ => self.beside.push(part),
                }
            }
        }
        self.todo.redraw = true;
        self.move_focus(control, by, part);
    }

    pub(crate) fn hide(&mut self, control: &Control, by: By<'_>, part: usize) {
        let leaves_top = self.focus == part && self.slots[part].place.is_top();
        if (self.above == Some(part) || leaves_top) && !self.locked {
            self.above = None;
            self.todo.redraw = true;
            let next = self.before.filter(|part| self.beside.contains(part)).or(self.beside.first().copied());
            if let Some(next) = next {
                self.move_focus(control, by, next);
            }
        }
    }

    pub(crate) fn move_focus(&mut self, control: &Control, by: By<'_>, part: usize) {
        // What is in the corner never takes the keyboard.
        if self.focus == part || self.slots[part].place.is_corner() || !self.is_free(part) {
            return;
        }
        self.keys_of.forget();
        let before = std::mem::replace(&mut self.focus, part);
        if self.slots[before].place == Place::Beside {
            self.before = Some(before);
        }
        self.todo.redraw = true;
        if self.keyboard {
            self.give(control, by, before, &PartInput::Focus(false));
            self.give(control, by, part, &PartInput::Focus(true));
        }
    }

    pub(crate) fn keyboard(&mut self, control: &Control, has: bool) {
        if self.keyboard != has && !self.slots.is_empty() {
            self.keyboard = has;
            self.keys_of.forget();
            self.give(control, By::window(control), self.focus, &PartInput::Focus(has));
        }
    }

    pub(crate) fn woken(&mut self, control: &Control) {
        for part in 0..self.slots.len() {
            let by = By::window(control);
            let ((), wishes) = self.call(control, by, part, |part, context| part.woken(context));
            self.carry_out(control, by, part, wishes);
        }
    }

    /// Take in what came from the backend, and tell the parts of a change.
    pub(crate) fn follow_backend(&mut self, control: &Control) {
        let driven = self.backend.drive();
        self.backend.tell(&driven);
        let foot = self.backend.foot();
        self.todo.redraw |= driven.changed || driven.redraw || foot != self.foot;
        self.foot = foot;
        if driven.changed || !std::mem::replace(&mut self.told, true) {
            for part in 0..self.slots.len() {
                let by = By::window(control);
                let ((), wishes) = self.call(control, by, part, |part, context| part.backend_changed(context));
                self.carry_out(control, by, part, wishes);
            }
        }
        if self.backend.take_log_out_asked() {
            self.leave(control);
        }
    }

    /// Whether the window may close now.
    pub(crate) fn may_close(&mut self, control: &Control) -> bool {
        self.leaving = false;
        if !self.locked {
            return self.are_ready(control);
        }
        // The question would show the work of somebody who is not signed in.
        let asks = self.slots.iter_mut().any(|slot| slot.part.closing() == Closing::Asks);
        if asks && !std::mem::replace(&mut self.close_told, true) {
            self.keys_of.said = Some(NOT_SAVED.to_owned());
            self.todo.redraw = true;
            return false;
        }
        true
    }

    /// Shows the first part that has something to ask; true when none has.
    fn are_ready(&mut self, control: &Control) -> bool {
        for part in 0..self.slots.len() {
            if self.slots[part].part.closing() == Closing::Asks {
                self.show(control, By::window(control), part);
                return false;
            }
        }
        true
    }

    /// The text focus of the part with the keyboard, in the window's pixels.
    pub(crate) fn text_focus(&mut self) -> Option<TextFocus> {
        let slot = self.slots.get(self.focus)?;
        let text = slot.part.text_focus()?;
        let target = TextTarget(slot.salt ^ text.field.0);
        let known = (target, self.focus, text.field);
        if self.targets.last() != Some(&known) {
            self.targets.retain(|entry| entry.0 != target);
            self.targets.push(known);
            if self.targets.len() > 16 {
                self.targets.remove(0);
            }
        }
        let viewport = text.caret.viewport;
        let viewport = LogicalRect {
            x: viewport.x + f64::from(slot.area.x0),
            y: viewport.y + f64::from(slot.area.y0),
            ..viewport
        };
        Some(TextFocus { target, accepts_ime: text.accepts_ime, caret: CaretPlace { viewport, ..text.caret } })
    }
}

impl By<'_> {
    /// The window itself.
    pub(crate) fn window(control: &Control) -> Self {
        Self { at: control.now(), origin: Origin::Unattributed, stamp: None }
    }
}

struct Clipboard<'a> {
    control: &'a Control,
    by: By<'a>,
    id: u64,
}

impl Clipboard<'_> {
    fn source(&self) -> CommandSource {
        match (self.by.stamp, self.by.origin) {
            (Some(stamp), _) => CommandSource::from_input(stamp, self.id),
            (None, Origin::ModelAction(attribution)) => CommandSource::model(attribution, self.id),
            (None, _) => CommandSource::host(self.id),
        }
    }
}

impl WindowClipboard for Clipboard<'_> {
    fn read(&self) -> Result<Option<String>, &'static str> {
        self.control.read_clipboard().map_err(|error| error.code())
    }

    fn write(&self, text: &str) -> Result<(), &'static str> {
        self.control.write_clipboard(&self.source(), text).map_err(|error| error.code())
    }

    fn read_files(&self) -> Result<Option<ClipboardFiles>, &'static str> {
        self.control.read_clipboard_files().map_err(|error| error.code())
    }

    fn write_files(&self, files: &ClipboardFiles) -> Result<(), &'static str> {
        self.control.write_clipboard_files(&self.source(), files).map_err(|error| error.code())
    }
}
