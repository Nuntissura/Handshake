//! The row of buttons above a note, in the part for notes and in any other place that holds a note.
//!
//! [`Tools`] draws the row and its menus and takes the pointer, the keyboard and what assistive tools ask. It changes no
//! note: after each call the holder asks [`Tools::take_wish`] and gives a command to the note that it holds, in the same
//! context, so that it stays clear who did it.

mod file;
mod tools;

use std::cell::RefCell;
use std::rc::Rc;

use handshake_shell_part::accessibility::accesskit::{Action, Node, Rect as Bounds, Role, Toggled};
use handshake_shell_part::accessibility::SemanticNode;
use handshake_shell_part::{node_key, PartAction, PartContext, PartFrame, PartInput, PartTree};
use handshake_shell_window::PointerButton;
use handshake_shortcuts::{Context, Shortcuts};
use handshake_text_pane::Popup;
use handshake_text_view_session::ListEntry;
use kumihimo_ui::controls::Key;
use kumihimo_ui::display::{Border, Prim};
use kumihimo_ui::geom::{Point, Rect, Rgba8};
use kumihimo_ui::icons;
use kumihimo_ui::paragraph::{ParagraphRequest, RunStyle};
use kumihimo_ui::tokens::ColorToken;

pub use file::FileChoice;
use tools::{Sign, Tool, What, COLOURS, HEADINGS, MORE, TOOLS};

/// The height of the row.
pub const HEIGHT: f32 = 36.0;
const SIDE: f32 = 8.0;
const BUTTON: f32 = 28.0;
/// The arrow beside another button.
const NARROW: f32 = 16.0;
/// Around the line between two groups.
const GROUP: f32 = 9.0;
const SIGN: f32 = 16.0;

/// What the holder has to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wish {
    /// Run this command on the note.
    Run(&'static str),
    /// Begin a tag at the cursor.
    Tag,
    /// Let the person choose a file, and put it in the note.
    AddFile,
}

/// A button as it was drawn.
struct Shown {
    tool: &'static Tool,
    rect: Rect,
    on: bool,
}

/// An open menu: of which button, what its entries do, and the chosen one.
struct Menu {
    of: &'static str,
    entries: Vec<(String, What)>,
    chosen: usize,
}

pub struct Tools {
    id: String,
    shortcuts: Rc<RefCell<Shortcuts>>,
    /// The holder can add files.
    files: bool,
    area: Rect,
    shown: Vec<Shown>,
    /// The commands that hold at the cursor.
    on: Vec<&'static str>,
    /// The tools that did not fit: the last ones, from this number.
    hidden: usize,
    hovered: Option<&'static str>,
    /// The button with the keyboard, when the row has it.
    at: usize,
    focused: bool,
    menu: Option<Menu>,
    list: Popup,
    wish: Option<Wish>,
}

impl Tools {
    /// `id` begins with that of the part and a dot. `files`: the holder answers [`Wish::AddFile`]; otherwise there is no
    /// button for it.
    pub fn new(id: &str, shortcuts: Rc<RefCell<Shortcuts>>, files: bool) -> Self {
        Self {
            id: id.to_owned(),
            shortcuts,
            files,
            area: Rect::default(),
            shown: Vec::new(),
            on: Vec::new(),
            hidden: TOOLS.len(),
            hovered: None,
            at: 0,
            focused: false,
            menu: None,
            list: Popup::default(),
            wish: None,
        }
    }

    /// What was pressed since the last time.
    pub fn take_wish(&mut self) -> Option<Wish> {
        self.wish.take()
    }

    /// Whether the pointer is on the row or on its open menu.
    pub fn contains(&self, at: Point) -> bool {
        self.area.contains(at) || self.list.contains(at)
    }

    pub fn is_open(&self) -> bool {
        self.menu.is_some()
    }

    /// The row is not there now.
    pub fn hide(&mut self) {
        self.close();
        (self.area, self.hovered, self.focused) = (Rect::default(), None, false);
        self.shown.clear();
    }

    fn available(&self) -> impl Iterator<Item = &'static Tool> {
        let files = self.files;
        TOOLS.iter().filter(move |tool| files || tool.what != What::File)
    }

    /// Draws the row at the top of `area`, which is [`HEIGHT`] high. `on`: what holds at the cursor
    /// (`NotePane::tools_on`). Call [`Self::draw_menu`] after the note, because the menu lies over it.
    pub fn draw(&mut self, area: Rect, on: Vec<&'static str>, focused: bool, frame: &mut PartFrame<'_>) {
        (self.area, self.on, self.focused) = (area, on, focused);
        self.place();
        let design = frame.design;
        frame.list.push(Prim::PushScissor(area));
        let edge = design.color(ColorToken::EdgeControl);
        for (index, shown) in self.shown.iter().enumerate() {
            let rect = shown.rect;
            if shown.tool.begins && index > 0 {
                let x = rect.x0 - (GROUP + 1.0) / 2.0;
                frame.list.push(Prim::Rect { rect: Rect::new(x, rect.y0 + 6.0, x + 1.0, rect.y1 - 6.0), color: edge });
            }
            let is_open = self.menu.as_ref().is_some_and(|menu| menu.of == shown.tool.id);
            let fill = match () {
                _ if shown.on || is_open => Some(ColorToken::SurfaceRowSelected),
                _ if self.hovered == Some(shown.tool.id) => Some(ColorToken::SurfaceControlHover),
                _ => None,
            };
            let border = (focused && index == self.at)
                .then(|| Border { width: 1.0, color: design.color(ColorToken::AccentBase) });
            if fill.is_some() || border.is_some() {
                let fill = fill.map_or(Rgba8::TRANSPARENT, |fill| design.color(fill));
                frame.list.push(Prim::RRect { rect, radius: 4.0, fill, border });
            }
            let color = design.color(if shown.on { ColorToken::AccentText } else { ColorToken::TextPrimary });
            draw_sign(&shown.tool.sign, rect, color, frame);
        }
        frame.list.push(Prim::PopScissor);
    }

    /// Gives the tools that fit their places; the last ones go to the menu of [`MORE`].
    fn place(&mut self) {
        let wide = |tool: &Tool| if tool.what == What::Colours { NARROW } else { BUTTON };
        let gap = |tool: &Tool, first: bool| if tool.begins && !first { GROUP } else { 0.0 };
        let all: Vec<_> = self.available().collect();
        let total = |tools: &[&Tool]| -> f32 {
            tools.iter().enumerate().map(|(at, tool)| wide(tool) + gap(tool, at == 0)).sum()
        };
        let room = self.area.w() - 2.0 * SIDE;
        let mut many = all.len();
        if total(&all) > room {
            let room = room - BUTTON - GROUP;
            many = (0..all.len()).rev().find(|many| total(&all[..*many]) <= room).unwrap_or(0);
            // The arrow for the colours stays beside its button.
            if many > 0 && all.get(many).is_some_and(|tool| tool.what == What::Colours) {
                many -= 1;
            }
        }
        self.hidden = many;
        let more = (many < all.len()).then_some(&MORE);
        let (mut x, y) = (self.area.x0 + SIDE, self.area.y0 + (HEIGHT - BUTTON) / 2.0);
        self.shown.clear();
        for tool in all[..many].iter().copied().chain(more) {
            x += gap(tool, self.shown.is_empty());
            let rect = Rect::xywh(x, y, wide(tool), BUTTON);
            x = rect.x1;
            let on = match tool.what {
                What::More => all[many..].iter().any(|tool| self.is_on(tool.what)),
                what => self.is_on(what),
            };
            self.shown.push(Shown { tool, rect, on });
        }
        self.at = self.at.min(self.shown.len().saturating_sub(1));
        // A menu whose button went is closed.
        if self.menu.as_ref().is_some_and(|menu| self.button(menu.of).is_none()) {
            self.close();
        }
    }

    fn button(&self, id: &str) -> Option<&Shown> {
        self.shown.iter().find(|shown| shown.tool.id == id)
    }

    fn is_on(&self, what: What) -> bool {
        match what {
            What::Run(command) => self.on.contains(&command),
            What::Headings => HEADINGS[1..].iter().any(|(command, _)| self.on.contains(command)),
            What::Colours | What::Tag | What::File | What::More => false,
        }
    }

    /// The keys of a tool, as a menu shows them.
    fn keys(&self, what: What) -> Option<String> {
        let What::Run(command) = what else { return None };
        let context = Context::of(&["noteFocus", "textInputFocus", "inputFocus"]);
        self.shortcuts.borrow().label(command, &context)
    }

    /// Draws the open menu, or the name of the button under the pointer, over what is in `area`.
    pub fn draw_menu(&mut self, area: Rect, frame: &mut PartFrame<'_>) {
        if self.menu.is_none() {
            self.list.close();
        }
        let button = |id: &str| self.button(id).map(|shown| (shown.tool, shown.rect));
        if let Some((menu, (_, anchor))) = self.menu.as_ref().and_then(|menu| Some((menu, button(menu.of)?))) {
            let entry = |(name, what): &(String, What)| ListEntry {
                // The sign says it also without the colour of a button.
                text: if self.is_on(*what) { format!("\u{2713} {name}") } else { name.clone() },
                detail: self.keys(*what).unwrap_or_default(),
                ..ListEntry::default()
            };
            let entries = menu.entries.iter().map(entry).collect();
            let tools = (frame.design, &mut *frame.text, &mut *frame.list);
            self.list.draw(entries, Some(menu.chosen), anchor, area, tools);
            return;
        }
        let pointed = self.hovered.or_else(|| Some(self.shown.get(self.at).filter(|_| self.focused)?.tool.id));
        let Some((tool, anchor)) = pointed.and_then(button) else { return };
        let words = match self.keys(tool.what) {
            Some(keys) => format!("{}  {keys}", tool.name),
            None => tool.name.to_owned(),
        };
        let style = RunStyle { size: 12.0, weight: 400, mono: false, tnum: false };
        let Ok(words) = frame.text.paragraph(&ParagraphRequest::new(&words, style, 18.0)) else { return };
        let (width, height) = (words.width + 16.0, 24.0);
        let x = (anchor.x0).min(area.x1 - width).max(area.x0);
        let rect = Rect::xywh(x, anchor.y1 + 4.0, width, height);
        let border = Some(Border { width: 1.0, color: frame.design.color(ColorToken::EdgeControl) });
        let fill = frame.design.color(ColorToken::SurfaceRaised);
        frame.list.push(Prim::RRect { rect, radius: 4.0, fill, border });
        let color = frame.design.color(ColorToken::TextPrimary);
        words.draw(frame.list, Point::new(rect.x0 + 8.0, rect.y0 + 3.0), 0..words.lines.len(), color, &[]);
    }

    fn close(&mut self) {
        self.menu = None;
        self.list.close();
    }

    fn open(&mut self, of: &'static str, entries: Vec<(String, What)>) {
        let chosen = entries.iter().position(|(_, what)| self.is_on(*what)).unwrap_or(0);
        self.hovered = None;
        self.menu = Some(Menu { of, entries, chosen });
    }

    /// A button, or an entry of a menu, was pressed. `of`: the button where the next menu opens.
    fn press(&mut self, what: What, of: &'static str) {
        let was_open = self.menu.take().is_some_and(|menu| menu.of == of && what != What::Headings && what != What::Colours);
        let named = |all: &[(&'static str, &str)]| {
            all.iter().map(|(command, name)| ((*name).to_owned(), What::Run(command))).collect()
        };
        match what {
            What::Run(command) => self.wish = Some(Wish::Run(command)),
            What::Tag => self.wish = Some(Wish::Tag),
            What::File => self.wish = Some(Wish::AddFile),
            What::Headings => self.open(of, named(&HEADINGS)),
            What::Colours => self.open(of, named(&COLOURS)),
            What::More if was_open => {}
            What::More => {
                let hidden = self.available().skip(self.hidden);
                let entries = hidden.map(|tool| (tool.name.to_owned(), tool.what)).collect();
                self.open(of, entries);
            }
        }
    }

    fn press_button(&mut self, index: usize) {
        let Some(tool) = self.shown.get(index).map(|shown| shown.tool) else { return };
        self.at = index;
        if self.menu.as_ref().is_some_and(|menu| menu.of == tool.id) {
            return self.close();
        }
        self.press(tool.what, tool.id);
    }

    fn pick(&mut self, entry: usize) {
        let picked = self.menu.as_ref().and_then(|menu| Some((menu.entries.get(entry)?.1, menu.of)));
        if let Some((what, of)) = picked {
            self.press(what, of);
        }
    }

    /// The pointer, and the keys while the row has the keyboard: the arrows go along it, Enter presses (not
    /// Space, whose character would then go to the note), Escape closes a menu. Whether it was for the row. Give it every [`PartInput::PointerMoved`], and while
    /// [`Self::is_open`] everything first.
    pub fn input(&mut self, input: &PartInput<'_>, context: &mut PartContext<'_>) -> bool {
        match input {
            PartInput::PointerMoved { at, .. } => {
                let on_list = self.list.contains(*at);
                if let (Some(entry), Some(menu)) = (self.list.entry_at(*at), &mut self.menu) {
                    if menu.chosen != entry {
                        menu.chosen = entry;
                        context.redraw();
                    }
                }
                let hovered = self.shown.iter().find(|shown| !on_list && shown.rect.contains(*at));
                let hovered = hovered.map(|shown| shown.tool.id);
                if hovered != self.hovered {
                    self.hovered = hovered;
                    context.redraw();
                }
                self.contains(*at)
            }
            PartInput::PointerLeft => {
                if self.hovered.take().is_some() {
                    context.redraw();
                }
                false
            }
            PartInput::PointerDown { at, button, .. } => {
                let primary = *button == PointerButton::Primary;
                if self.list.contains(*at) {
                    if let Some(entry) = self.list.entry_at(*at).filter(|_| primary) {
                        self.pick(entry);
                    }
                    return true;
                }
                let index = self.shown.iter().position(|shown| shown.rect.contains(*at));
                match index.filter(|_| primary) {
                    Some(index) => self.press_button(index),
                    None => self.close(),
                }
                self.area.contains(*at)
            }
            PartInput::PointerUp { at, .. } | PartInput::Wheel { at, .. } => self.contains(*at),
            PartInput::Key { key: Some(key), .. } if self.menu.is_some() => self.menu_key(*key),
            PartInput::Key { key: Some(key), .. } if self.focused => match key {
                Key::Left | Key::Right => {
                    let many = self.shown.len().max(1);
                    self.at = (self.at + if *key == Key::Right { 1 } else { many - 1 }) % many;
                    true
                }
                Key::Enter | Key::Down => {
                    self.press_button(self.at);
                    true
                }
                _ => false,
            },
            PartInput::Focus(false) => {
                self.close();
                false
            }
            _ => false,
        }
    }

    fn menu_key(&mut self, key: Key) -> bool {
        let Some(menu) = &mut self.menu else { return false };
        let many = menu.entries.len().max(1);
        match key {
            Key::Down => menu.chosen = (menu.chosen + 1) % many,
            Key::Up => menu.chosen = (menu.chosen + many - 1) % many,
            Key::Enter => {
                let chosen = menu.chosen;
                self.pick(chosen);
            }
            Key::Escape => self.close(),
            Key::Tab => {
                self.close();
                return false;
            }
            _ => {}
        }
        true
    }

    fn button_id(&self, tool: &Tool) -> String {
        format!("{}.{}", self.id, tool.id)
    }

    fn list_id(&self) -> String {
        format!("{}.menu", self.id)
    }

    pub fn accessibility(&self, tree: &mut PartTree) {
        let bounds = |rect: Rect| Bounds::new(rect.x0.into(), rect.y0.into(), rect.x1.into(), rect.y1.into());
        let mut row = Node::new(Role::Toolbar);
        row.set_author_id(self.id.clone());
        row.set_label("Tools for the note");
        row.set_bounds(bounds(self.area));
        let parent = node_key(&self.id);
        tree.add(None, SemanticNode::new(parent, row));
        for (index, shown) in self.shown.iter().enumerate() {
            let id = self.button_id(shown.tool);
            let mut node = Node::new(Role::Button);
            node.set_author_id(id.clone());
            node.set_label(shown.tool.name);
            match shown.tool.what {
                What::Run(_) => node.set_toggled(if shown.on { Toggled::True } else { Toggled::False }),
                What::Headings | What::Colours | What::More => {
                    node.set_expanded(self.menu.as_ref().is_some_and(|menu| menu.of == shown.tool.id));
                }
                What::Tag | What::File => {}
            }
            if let Some((_, name)) = HEADINGS[1..].iter().find(|(command, _)| self.on.contains(command)) {
                if shown.tool.what == What::Headings {
                    node.set_value(*name);
                }
            }
            if let Some(keys) = self.keys(shown.tool.what) {
                node.set_keyboard_shortcut(keys);
            }
            node.set_bounds(bounds(shown.rect));
            node.add_action(Action::Click);
            tree.add(Some(parent), SemanticNode::new(node_key(&id), node));
            if self.focused && index == self.at {
                tree.focus = Some(node_key(&id));
            }
        }
        let name = self.menu.as_ref().and_then(|menu| Some(self.button(menu.of)?.tool.name));
        self.list.accessibility(&self.list_id(), name.unwrap_or_default(), tree);
    }

    /// What an assistive tool or a model asked. Whether it was for the row.
    pub fn action(&mut self, action: &PartAction<'_>) -> bool {
        if let Some(entry) = self.list.entry_of(&self.list_id(), |id| action.is_for(id)) {
            if action.action == Action::Click {
                self.pick(entry);
            }
            return true;
        }
        let index = self.shown.iter().position(|shown| action.is_for(&self.button_id(shown.tool)));
        if let Some(index) = index.filter(|_| action.action == Action::Click) {
            self.press_button(index);
        }
        index.is_some() || action.is_for(&self.id)
    }
}

fn draw_sign(sign: &Sign, button: Rect, color: Rgba8, frame: &mut PartFrame<'_>) {
    let x = (button.x0 + button.x1 - SIGN) / 2.0;
    let y = (button.y0 + button.y1 - SIGN) / 2.0;
    match sign {
        Sign::Strokes(strokes) => {
            let point = |at: f32, to: f32| Point::new(x + at, y + to);
            let lines = strokes.iter().map(|[x0, y0, x1, y1]| Prim::Line {
                a: point(*x0, *y0),
                b: point(*x1, *y1),
                width: 1.4,
                color,
            });
            frame.list.items.extend(lines);
        }
        Sign::Letter(letter) => {
            let style = RunStyle { size: 15.0, weight: 600, mono: false, tnum: false };
            if let Ok(words) = frame.text.paragraph(&ParagraphRequest::new(letter, style, SIGN)) {
                let at = Point::new(x + (SIGN - words.width) / 2.0, y);
                words.draw(frame.list, at, 0..words.lines.len(), color, &[]);
            }
        }
        Sign::Icon(name) => {
            let rect = Rect::xywh(x, y, SIGN, SIGN);
            frame.list.items.extend(icons::ui(name).map(|icon| Prim::Icon { rect, icon, form: color, hot: color }));
        }
    }
}
