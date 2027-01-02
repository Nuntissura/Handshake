//! The menu bar at the top of the window, and the menus that parts open at the pointer. What stands in them is of
//! `handshake_menus`; this draws it and takes its keys, its pointer and the requests of assistive tools.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

use handshake_menus::{Bar, Item, Menu, Shown, Spot};
use handshake_shell_accessibility::accesskit::{self, Action, HasPopup, Node, Role};
use handshake_shell_accessibility::{NodeKey, SemanticFrame, SemanticNode};
use handshake_shell_input::{KeyInput, KeyPhase, LogicalKey, NamedKey};
use handshake_shell_part::node_key;
use handshake_shell_window::Control;
use handshake_shortcuts::{Context, COMMANDS};
use kumihimo_ui::display::{Border, DisplayList, Prim};
use kumihimo_ui::geom::{Point, Rect};
use kumihimo_ui::tokens::{ColorToken, TextToken};

use crate::state::{By, State};

/// The height of the menu bar, in logical pixels.
const BAR: f32 = 28.0;
const ROW: f32 = 24.0;
const LINE: f32 = 9.0;
/// Around the rows of an open menu.
const EDGE: f32 = 4.0;
/// Beside a title of the bar.
const PAD: f32 = 8.0;
/// Beside the text of a row.
const SIDE: f32 = 12.0;
/// Between a title and its keys.
const GAP: f32 = 32.0;
const ARROW: f32 = 12.0;
const NARROWEST: f32 = 160.0;

/// What the program gives for the menus.
#[derive(Clone)]
pub struct MenuSource {
    /// How the person wants the menu bar. Asked before every frame.
    pub bar: Rc<dyn Fn() -> Bar>,
    /// Where the person works, or worked before a part was shown above: the host writes it, the list of commands reads it.
    pub place: Rc<RefCell<Context>>,
}

impl Default for MenuSource {
    fn default() -> Self {
        Self { bar: Rc::new(Bar::default), place: Rc::default() }
    }
}

/// One open menu.
struct Level {
    title: &'static str,
    items: Vec<Item>,
    area: Rect,
    chosen: Option<usize>,
    /// How far its rows are moved up, when it is higher than the window.
    offset: f32,
}

#[derive(Clone, Copy)]
enum Asked {
    Title(usize),
    Item(usize, usize),
}

#[derive(Default)]
pub(crate) struct Menus {
    source: MenuSource,
    how: Bar,
    bar: Vec<Menu>,
    titles: Vec<Rect>,
    /// The title that has the keyboard, or whose menu is open.
    at: Option<usize>,
    /// The open menu, and those opened from it.
    open: Vec<Level>,
    /// Alt went down, and nothing else since.
    alt: bool,
    nodes: BTreeMap<NodeKey, Asked>,
}

fn height(item: &Item) -> f32 {
    if *item == Item::Line {
        LINE
    } else {
        ROW
    }
}

fn title(item: &Item) -> &'static str {
    match item {
        Item::Command { title, .. } | Item::Menu { title, .. } => title,
        Item::Line => "",
    }
}

impl Level {
    /// The rows with their places in the window.
    fn rows(&self) -> impl Iterator<Item = (usize, &Item, Rect)> {
        let (x0, x1) = (self.area.x0 + EDGE, self.area.x1 - EDGE);
        let mut y = self.area.y0 + EDGE - self.offset;
        self.items.iter().enumerate().map(move |(number, item)| {
            let row = Rect::new(x0, y, x1, y + height(item));
            y = row.y1;
            (number, item, row)
        })
    }

    fn at(&self, at: Point) -> Option<usize> {
        let found = self.rows().find(|(_, item, row)| **item != Item::Line && row.contains(at));
        found.map(|(number, ..)| number).filter(|_| self.area.contains(at))
    }

    /// The next row that can be chosen, from the chosen one on, around the ends.
    fn step(&mut self, back: bool) {
        let many = self.items.len();
        let start = self.chosen.unwrap_or(if back { 0 } else { many.saturating_sub(1) });
        let mut steps = (1..=many).map(|step| if back { (start + many - step) % many } else { (start + step) % many });
        self.chosen = steps.find(|number| self.items[*number] != Item::Line);
        self.reveal();
    }

    fn scroll(&mut self, by: f32) {
        let content: f32 = self.items.iter().map(height).sum();
        let most = (content + 2.0 * EDGE - self.area.h()).max(0.0);
        self.offset = (self.offset + by).clamp(0.0, most);
    }

    fn reveal(&mut self) {
        let Some(row) = self.chosen.and_then(|chosen| self.rows().nth(chosen)).map(|(.., row)| row) else { return };
        let (top, end) = (self.area.y0 + EDGE, self.area.y1 - EDGE);
        self.scroll((row.y1 - end).max(0.0) - (top - row.y0).max(0.0));
    }
}

impl State {
    /// The program's side of the menus, once the parts said what they carry out.
    pub(crate) fn set_menus(&mut self, source: MenuSource) {
        self.menus.source = source;
        self.menus.bar = handshake_menus::bar(&self.keys_of.shortcuts.borrow(), &Context::default());
    }

    /// Where the parts begin, below the menu bar.
    pub(crate) fn top(&self) -> f32 {
        let shown = match self.menus.how.shown {
            Shown::Always => true,
            Shown::WithAlt => self.menus.at.is_some(),
            Shown::Never => false,
        };
        if shown && !self.menus.bar.is_empty() {
            BAR
        } else {
            0.0
        }
    }

    /// Before the parts get their places.
    pub(crate) fn lay_out_bar(&mut self) {
        self.menus.how = (self.menus.source.bar)();
        if self.locked {
            self.menus.how.shown = Shown::Never;
        }
        let mut x = EDGE;
        let mut titles = Vec::new();
        for menu in &self.menus.bar {
            let width = self.text.measure(menu.title, TextToken::Body, 0) + 2.0 * PAD;
            titles.push(Rect::new(x, 2.0, x + width, BAR - 2.0));
            x += width;
        }
        self.menus.titles = titles;
    }

    /// Remembers where the person works, for the list of commands.
    pub(crate) fn note_place(&self) {
        let context = self.slots[self.focus].part.key_context();
        *self.menus.source.place.borrow_mut() = context;
    }

    /// A menu is open or the bar has the keyboard: keys and typed text are for the menus.
    pub(crate) fn menus_open(&self) -> bool {
        self.menus.at.is_some() || !self.menus.open.is_empty()
    }

    pub(crate) fn close_menus(&mut self) {
        if self.menus_open() {
            self.menus.at = None;
            self.menus.open.clear();
            self.todo.redraw = true;
        }
    }

    /// Opens the menu of a title of the bar.
    fn open_title(&mut self, number: usize, by_key: bool) {
        let context = self.slots[self.focus].part.key_context();
        // Shortcuts can have changed since.
        let bar = handshake_menus::bar(&self.keys_of.shortcuts.borrow(), &context);
        self.menus.bar = bar;
        let Some(menu) = self.menus.bar.get(number) else { return };
        let (title, items) = (menu.title, menu.items.clone());
        let x = self.menus.titles.get(number).map_or(EDGE, |title| title.x0);
        self.menus.at = Some(number);
        self.menus.open.clear();
        self.open_level(title, items, Rect::new(x, 0.0, x, BAR), false, by_key);
    }

    /// Opens what can be done at a spot of a part, at a point of the window.
    pub(crate) fn open_spot(&mut self, spot: Spot, at: Point, without: &[&str]) {
        self.close_menus();
        let context = self.slots[self.focus].part.key_context();
        let items = handshake_menus::at(spot, without, &self.keys_of.shortcuts.borrow(), &context);
        if !items.is_empty() {
            self.open_level("What can be done here", items, Rect::new(at.x, at.y, at.x, at.y), false, false);
        }
    }

    /// Below `from`, or beside it, where there is room.
    fn open_level(&mut self, name: &'static str, items: Vec<Item>, from: Rect, beside: bool, by_key: bool) {
        let mut width = NARROWEST;
        for item in &items {
            let keys = match item {
                Item::Command { keys: Some(keys), .. } => self.text.measure(keys, TextToken::Body, 0) + GAP,
                Item::Menu { .. } => ARROW + GAP,
                _ => 0.0,
            };
            width = width.max(self.text.measure(title(item), TextToken::Body, 0) + keys + 2.0 * SIDE);
        }
        let width = (width + 2.0 * EDGE).ceil();
        let room = (self.size.1 - 2.0 * EDGE).max(ROW);
        let height = (items.iter().map(height).sum::<f32>() + 2.0 * EDGE).min(room);
        let x = if !beside {
            from.x0
        } else if from.x1 + width <= self.size.0 {
            from.x1
        } else {
            from.x0 - width
        };
        let y = if beside { from.y0 - EDGE } else { from.y1 };
        let (x, y) = (x.min(self.size.0 - width).max(0.0), y.min(self.size.1 - height - EDGE).max(EDGE));
        let mut level = Level { title: name, items, area: Rect::xywh(x, y, width, height), chosen: None, offset: 0.0 };
        if by_key {
            level.step(false);
        }
        self.menus.open.push(level);
        self.todo.redraw = true;
    }

    /// Chooses a row, and opens its menu. Whether the row has one.
    fn open_below(&mut self, level: usize, number: usize, by_key: bool) -> bool {
        self.todo.redraw = true;
        self.menus.open.truncate(level + 1);
        let Some(from) = self.menus.open.get_mut(level) else { return false };
        from.chosen = Some(number);
        let found = from.rows().nth(number).and_then(|(_, item, row)| match item {
            Item::Menu { title, items } => {
                Some((*title, items.clone(), Rect::new(from.area.x0, row.y0, from.area.x1, row.y1)))
            }
            _ => None,
        });
        let Some((title, items, row)) = found else { return false };
        self.open_level(title, items, row, true, by_key);
        true
    }

    fn pick(&mut self, control: &Control, by: By<'_>, level: usize, number: usize, by_key: bool) {
        let item = self.menus.open.get(level).and_then(|level| level.items.get(number));
        let command = match item {
            Some(Item::Command { name, .. }) => COMMANDS.iter().find(|command| command.name == *name),
            _ => None,
        };
        if let Some(command) = command {
            self.close_menus();
            self.ask_command(control, by, command);
        } else {
            self.open_below(level, number, by_key);
        }
    }

    /// Follows Alt: pressed and let go alone, it gives the keyboard to the menu bar. Whether the key did that.
    pub(crate) fn alt_alone(&mut self, key: &KeyInput, control: bool) -> bool {
        let is_alt = key.logical == LogicalKey::Named(NamedKey::Alt);
        if key.phase != KeyPhase::Release {
            self.menus.alt = is_alt && !control && !key.focus_sync && (key.phase == KeyPhase::Press || self.menus.alt);
            return false;
        }
        let alone = std::mem::take(&mut self.menus.alt) && is_alt && !key.focus_sync;
        if !alone || !self.menus.how.alt || self.menus.how.shown == Shown::Never || self.menus.bar.is_empty() {
            return false;
        }
        if self.menus_open() {
            self.close_menus();
        } else {
            self.menus.at = Some(0);
            self.todo.redraw = true;
        }
        true
    }

    /// A key while a menu is open or the bar has the keyboard. Whether that was so.
    pub(crate) fn menu_key(&mut self, control: &Control, by: By<'_>, key: &LogicalKey) -> bool {
        if !self.menus_open() {
            return false;
        }
        self.todo.redraw = true;
        let level = self.menus.open.len().checked_sub(1);
        let chosen = self.menus.open.last().and_then(|level| level.chosen);
        match key {
            LogicalKey::Named(named) => match (named, level) {
                (NamedKey::Escape, Some(level)) if level > 0 => self.menus.open.truncate(level),
                (NamedKey::Escape, Some(_)) if self.menus.at.is_some() => self.menus.open.clear(),
                (NamedKey::Escape | NamedKey::Tab, _) => self.close_menus(),
                (NamedKey::ArrowDown | NamedKey::ArrowUp, Some(level)) => {
                    self.menus.open[level].step(*named == NamedKey::ArrowUp);
                }
                (NamedKey::Home | NamedKey::End, Some(level)) => {
                    self.menus.open[level].chosen = None;
                    self.menus.open[level].step(*named == NamedKey::End);
                }
                (NamedKey::Enter | NamedKey::Space, Some(level)) => {
                    if let Some(chosen) = chosen {
                        self.pick(control, by, level, chosen, true);
                    }
                }
                (NamedKey::ArrowDown | NamedKey::Enter | NamedKey::Space, None) => {
                    self.open_title(self.menus.at.unwrap_or(0), true);
                }
                (NamedKey::ArrowLeft, _) => self.menu_side(false),
                (NamedKey::ArrowRight, _) => self.menu_side(true),
                _ => {}
            },
            LogicalKey::Text(typed) => match level {
                None => {
                    if let Some(number) = self.title_of(typed.as_str()) {
                        self.open_title(number, true);
                    }
                }
                Some(level) => self.menus.open[level].find(typed.as_str()),
            },
            _ => {}
        }
        true
    }

    /// Left and right: into a menu and out of it, and to the next title of the bar.
    fn menu_side(&mut self, right: bool) {
        let level = self.menus.open.len().checked_sub(1);
        let chosen = self.menus.open.last().and_then(|level| level.chosen);
        if let Some((level, chosen)) = level.zip(chosen).filter(|_| right) {
            if self.open_below(level, chosen, true) {
                return;
            }
        }
        if let Some(level) = level.filter(|level| !right && *level > 0) {
            self.menus.open.truncate(level);
            return;
        }
        let titles = self.menus.bar.len();
        if let Some(at) = self.menus.at.filter(|_| titles > 0) {
            let next = (at + if right { 1 } else { titles - 1 }) % titles;
            if level.is_some() {
                self.open_title(next, true);
            } else {
                self.menus.at = Some(next);
            }
        }
    }

    fn title_of(&self, typed: &str) -> Option<usize> {
        self.menus.bar.iter().position(|menu| typed.eq_ignore_ascii_case(menu.letter.encode_utf8(&mut [0; 4])))
    }

    /// Alt with the letter of a title, when that is no shortcut.
    pub(crate) fn menu_letter(&mut self, key: &LogicalKey, alt: bool, control: bool) -> bool {
        let LogicalKey::Text(typed) = key else { return false };
        let how = self.menus.how;
        if !alt || control || !how.letters || how.shown == Shown::Never {
            return false;
        }
        let number = self.title_of(typed.as_str());
        if let Some(number) = number {
            self.open_title(number, true);
        }
        number.is_some()
    }

    /// Whether a press was for the menus: on one, or beside an open one, which closes it.
    pub(crate) fn menu_pressed(&mut self, control: &Control, by: By<'_>, at: Point) -> bool {
        self.menus.alt = false;
        if let Some(level) = self.menus.open.iter().rposition(|open| open.area.contains(at)) {
            if let Some(number) = self.menus.open[level].at(at) {
                self.pick(control, by, level, number, false);
            }
            return true;
        }
        if at.y < self.top() {
            let number = self.menus.titles.iter().position(|title| title.contains(at));
            match number.filter(|number| self.menus.open.is_empty() || self.menus.at != Some(*number)) {
                Some(number) => self.open_title(number, false),
                None => self.close_menus(),
            }
            return true;
        }
        let open = self.menus_open();
        self.close_menus();
        open
    }

    /// Whether the pointer is over the menus or one is open, so that the parts get nothing of it.
    pub(crate) fn menu_moved(&mut self, at: Point) -> bool {
        let over_bar = at.y < self.top();
        if let Some(level) = self.menus.open.iter().rposition(|open| open.area.contains(at)) {
            let number = self.menus.open[level].at(at);
            if let Some(number) = number.filter(|_| number != self.menus.open[level].chosen) {
                self.open_below(level, number, false);
            }
        } else if over_bar && self.menus.at.is_some() && !self.menus.open.is_empty() {
            let title = self.menus.titles.iter().position(|title| title.contains(at));
            if let Some(number) = title.filter(|_| title != self.menus.at) {
                self.open_title(number, false);
            }
        }
        over_bar || self.menus_open()
    }

    /// The wheel while a menu is open. Whether that was so.
    pub(crate) fn menu_wheel(&mut self, at: Point, down: f32) -> bool {
        if let Some(open) = self.menus.open.iter_mut().rev().find(|open| open.area.contains(at)) {
            open.scroll(down);
            self.todo.redraw = true;
        }
        self.menus_open()
    }

    fn write(&mut self, list: &mut DisplayList, text: &str, x: f32, row: Rect, color: ColorToken) {
        if let Ok(line) = self.text.shape(text, TextToken::Body, 0) {
            let origin = Point::new(x, ((row.y0 + row.y1 + line.cap_height) / 2.0).round());
            list.push(Prim::Glyphs { origin, token: TextToken::Body, glyphs: line.glyphs, color: self.design.color(color) });
        }
    }

    /// The bar and the open menus, above everything else.
    pub(crate) fn draw_menus(&mut self, list: &mut DisplayList) {
        if self.top() > 0.0 {
            let strip = Rect::new(0.0, 0.0, self.size.0, BAR);
            list.push(Prim::PushScissor(strip));
            list.push(Prim::Rect { rect: strip, color: self.design.color(ColorToken::SurfaceStrip) });
            for number in 0..self.menus.titles.len().min(self.menus.bar.len()) {
                let (rect, title) = (self.menus.titles[number], self.menus.bar[number].title);
                if self.menus.at == Some(number) {
                    list.push(Prim::Rect { rect, color: self.design.color(ColorToken::SurfaceRowSelected) });
                }
                self.write(list, title, rect.x0 + PAD, rect, ColorToken::TextPrimary);
                if self.menus.how.letters && self.menus.at.is_some() {
                    let width = self.text.measure(&title[..1], TextToken::Body, 0);
                    let line = Rect::xywh(rect.x0 + PAD, rect.y1 - 5.0, width, 1.0);
                    list.push(Prim::Rect { rect: line, color: self.design.color(ColorToken::TextPrimary) });
                }
            }
            list.push(Prim::PopScissor);
        }
        let open = std::mem::take(&mut self.menus.open);
        for level in &open {
            self.draw_level(list, level);
        }
        self.menus.open = open;
    }

    fn draw_level(&mut self, list: &mut DisplayList, level: &Level) {
        let mut shade = self.design.color(ColorToken::SurfaceFrame);
        shade.a = 160;
        let edge = self.design.color(ColorToken::EdgeSubtle);
        let fill = self.design.color(ColorToken::SurfaceRaised);
        list.push(Prim::Shadow { rect: level.area, radius: 6.0, offset_y: 4.0, blur: 16.0, color: shade });
        list.push(Prim::RRect { rect: level.area, radius: 6.0, fill, border: Some(Border { width: 1.0, color: edge }) });
        list.push(Prim::PushScissor(level.area.inset(0.0, EDGE, 0.0, EDGE)));
        for (number, item, row) in level.rows() {
            if *item == Item::Line {
                let y = ((row.y0 + row.y1) / 2.0).floor();
                list.push(Prim::Rect { rect: Rect::new(row.x0, y, row.x1, y + 1.0), color: edge });
                continue;
            }
            if level.chosen == Some(number) {
                list.push(Prim::Rect { rect: row, color: self.design.color(ColorToken::SurfaceRowSelected) });
            }
            self.write(list, title(item), row.x0 + SIDE, row, ColorToken::TextPrimary);
            match item {
                Item::Command { keys: Some(keys), .. } => {
                    let width = self.text.measure(keys, TextToken::Body, 0);
                    self.write(list, keys, row.x1 - SIDE - width, row, ColorToken::TextSecondary);
                }
                Item::Menu { .. } => {
                    let color = self.design.color(ColorToken::TextSecondary);
                    let rect = Rect::xywh(row.x1 - SIDE - ARROW, row.y0 + (ROW - ARROW) / 2.0, ARROW, ARROW);
                    let icon = kumihimo_ui::icons::ui("chev_right");
                    list.items.extend(icon.map(|icon| Prim::Icon { rect, icon, form: color, hot: color }));
                }
                _ => {}
            }
        }
        list.push(Prim::PopScissor);
    }

    /// The bar and the open menus for assistive tools. What the keyboard is on in them has the focus.
    pub(crate) fn menu_nodes(&mut self, frame: &mut SemanticFrame) {
        let mut nodes = Nodes { frame, asked: BTreeMap::new() };
        let mut focus = None;
        if self.top() > 0.0 {
            let strip = Rect::new(0.0, 0.0, self.size.0, BAR);
            let bar = nodes.group("window.menu-bar", Role::MenuBar, "Menu bar", strip);
            for (number, (menu, area)) in self.menus.bar.iter().zip(&self.menus.titles).enumerate() {
                let chosen = self.menus.at == Some(number);
                let mut node = with_menu(Node::new(Role::MenuItem));
                node.set_label(menu.title);
                node.set_access_key(format!("Alt+{}", menu.letter));
                let name = format!("window.menu-bar.{}", id(menu.title));
                let key = nodes.item(bar, &name, node, *area, Asked::Title(number));
                focus = focus.or(chosen.then_some(key));
            }
        }
        for (depth, level) in self.menus.open.iter().enumerate() {
            let menu = nodes.group(&format!("window.menu-{depth}"), Role::Menu, level.title, level.area);
            for (number, item, row) in level.rows() {
                let mut node = Node::new(Role::MenuItem);
                node.set_label(title(item));
                let name = match item {
                    Item::Command { name, keys, .. } => {
                        if let Some(keys) = keys {
                            node.set_keyboard_shortcut(keys.as_str());
                        }
                        format!("window.menu-{depth}.{}", id(name))
                    }
                    Item::Menu { title, .. } => {
                        node = with_menu(node);
                        format!("window.menu-{depth}.more-{}", id(title))
                    }
                    Item::Line => continue,
                };
                let area = row.translate(-level.area.x0, -level.area.y0);
                let key = nodes.item(menu, &name, node, area, Asked::Item(depth, number));
                if level.chosen == Some(number) {
                    focus = Some(key);
                }
            }
        }
        self.menus.nodes = nodes.asked;
        if focus.is_some() {
            frame.focus = focus;
        }
    }

    /// Whether the node is of a menu; then it did what was asked.
    pub(crate) fn menu_request(&mut self, control: &Control, by: By<'_>, key: NodeKey, action: Action) -> bool {
        let Some(asked) = self.menus.nodes.get(&key).copied().filter(|_| !self.locked) else { return false };
        if action == Action::Click {
            match asked {
                Asked::Title(number) if self.menus.at == Some(number) && !self.menus.open.is_empty() => self.close_menus(),
                Asked::Title(number) => self.open_title(number, true),
                Asked::Item(level, number) => self.pick(control, by, level, number, true),
            }
        }
        true
    }
}

impl Level {
    /// The next row that begins with what was typed.
    fn find(&mut self, typed: &str) {
        let typed = typed.to_lowercase();
        let many = self.items.len();
        let after = self.chosen.map_or(0, |chosen| chosen + 1);
        let mut order = (0..many).map(|step| (after + step) % many);
        let found = order.find(|number| title(&self.items[*number]).to_lowercase().starts_with(&typed));
        if !typed.is_empty() && found.is_some() {
            self.chosen = found;
            self.reveal();
        }
    }
}

/// An item that opens a menu. It does not say whether the menu is open: UI Automation gets no way to press an item that
/// does. The open menu has a node of its own.
fn with_menu(mut node: Node) -> Node {
    node.set_has_popup(HasPopup::Menu);
    node
}

/// A name as a part of an id.
fn id(name: &str) -> String {
    name.to_lowercase().replace([' ', '_'], "-")
}

/// Puts nodes into the frame, and remembers what each of them does.
struct Nodes<'a> {
    frame: &'a mut SemanticFrame,
    asked: BTreeMap<NodeKey, Asked>,
}

impl Nodes<'_> {
    fn put(&mut self, name: &str, mut node: Node, area: Rect) -> NodeKey {
        let key = node_key(name);
        node.set_author_id(name);
        node.set_bounds(accesskit::Rect::new(area.x0.into(), area.y0.into(), area.x1.into(), area.y1.into()));
        self.frame.nodes.push(SemanticNode::new(key, node));
        key
    }

    fn group(&mut self, name: &str, role: Role, label: &str, area: Rect) -> NodeKey {
        let mut node = Node::new(role);
        node.set_label(label);
        let key = self.put(name, node, area);
        self.frame.top.push(key);
        key
    }

    /// `area` is in the coordinates of the group.
    fn item(&mut self, group: NodeKey, name: &str, mut node: Node, area: Rect, asked: Asked) -> NodeKey {
        node.add_action(Action::Click);
        let key = self.put(name, node, area);
        self.asked.insert(key, asked);
        if let Some(group) = self.frame.nodes.iter_mut().find(|node| node.key == group) {
            group.children.push(key);
        }
        key
    }
}
