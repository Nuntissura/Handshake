//! What opens over the terminals: a list to choose from, a question, a field for a name, the bar to find text. Each is
//! a page of `handshake_page_view`; what the person chose comes back as [`Deed`]s.

use std::cell::RefCell;
use std::rc::Rc;

use document_state::Actor;
use handshake_page_view::{Act, Block, Button, Field, List, Look, Page, PageView, Row, Words};
use handshake_shell_part::{PartAction, PartContext, PartFrame, PartInput, PartText, PartTree};
use handshake_terminal_panel::screen::Search;
use kumihimo_ui::controls::Key;
use kumihimo_ui::design::MetricToken as M;
use kumihimo_ui::display::{Border, Prim};
use kumihimo_ui::geom::{Rect, Rgba8};
use kumihimo_ui::tokens::ColorToken;

use crate::deed::Deed;

const FIELD: &str = "terminal.sheet.field";
const LIST: &str = "terminal.sheet.list";
/// Rows of a list in view at most.
const ROWS: usize = 14;

type Out = Rc<RefCell<Vec<Deed>>>;

fn only_a_person(by: Actor) -> Result<(), String> {
    if by == Actor::Person { Ok(()) } else { Err("Only a person uses the terminal.".to_owned()) }
}

fn button(number: usize, label: &str, name: &str, on: Option<bool>) -> Button {
    Button {
        id: format!("terminal.sheet.button-{number}"),
        label: label.to_owned(),
        name: name.to_owned(),
        ask: None,
        disabled: None,
        on,
    }
}

fn button_number(id: &str) -> Option<usize> {
    id.strip_prefix("terminal.sheet.button-")?.parse().ok()
}

fn field(name: &str, value: &str, hint: &str) -> Block {
    Block::Field(Field {
        id: FIELD.to_owned(),
        name: name.to_owned(),
        value: value.to_owned(),
        hint: hint.to_owned(),
        error: None,
    })
}

/// A row to choose.
pub(crate) struct Item {
    pub text: String,
    /// Less important, such as a key or a state.
    pub note: String,
    pub deed: Deed,
}

impl Item {
    pub fn new(text: impl Into<String>, note: impl Into<String>, deed: Deed) -> Self {
        Self { text: text.into(), note: note.into(), deed }
    }
}

struct Choose {
    title: String,
    items: Rc<Vec<Item>>,
    /// The items that have what was typed in them.
    shown: Rc<Vec<usize>>,
    typed: String,
    at: usize,
    out: Out,
}

impl Page for Choose {
    fn blocks(&self) -> Vec<Block> {
        let (items, shown) = (self.items.clone(), self.shown.clone());
        let row = move |at: usize| {
            let Some(item) = shown.get(at).and_then(|item| items.get(*item)) else {
                return Row::default();
            };
            // A command of several lines stays one row.
            let text = item.text.split_whitespace().collect::<Vec<_>>().join(" ");
            let mut words = vec![Words::new(text, Look::Normal)];
            if !item.note.is_empty() {
                words.push(Words::new(format!("    {}", item.note), Look::Quiet));
            }
            Row { words, ..Row::default() }
        };
        vec![
            field(&self.title, &self.typed, &self.title),
            Block::List(List {
                id: LIST.to_owned(),
                name: self.title.clone(),
                rows: self.shown.len(),
                selected: (!self.shown.is_empty()).then_some(self.at),
                shown: 0,
                field: Some(FIELD.to_owned()),
                row: Rc::new(row),
            }),
        ]
    }

    fn act(&mut self, act: Act, by: Actor) -> Result<(), String> {
        only_a_person(by)?;
        match act {
            Act::Type(_, text) => {
                let words: Vec<String> = text.to_lowercase().split_whitespace().map(str::to_owned).collect();
                let has = |item: &Item| {
                    let text = item.text.to_lowercase();
                    words.iter().all(|word| text.contains(word))
                };
                self.shown = Rc::new((0..self.items.len()).filter(|at| has(&self.items[*at])).collect());
                (self.typed, self.at) = (text, 0);
            }
            Act::Move(_, at) => self.at = at,
            Act::Pick(_, at) => {
                if let Some(item) = self.shown.get(at).and_then(|item| self.items.get(*item)) {
                    self.out.borrow_mut().push(item.deed.clone());
                }
            }
            _ => {}
        }
        Ok(())
    }
}

struct Question {
    text: String,
    answers: Vec<(String, Deed)>,
    out: Out,
}

impl Page for Question {
    fn blocks(&self) -> Vec<Block> {
        let buttons = self.answers.iter().enumerate();
        vec![
            Block::Text(Words::new(self.text.clone(), Look::Normal)),
            Block::Buttons(buttons.map(|(number, (label, _))| button(number, label, label, None)).collect()),
        ]
    }

    fn act(&mut self, act: Act, by: Actor) -> Result<(), String> {
        only_a_person(by)?;
        if let Act::Press(id) = act {
            if let Some((_, deed)) = button_number(&id).and_then(|number| self.answers.get(number)) {
                self.out.borrow_mut().push(deed.clone());
            }
        }
        Ok(())
    }
}

struct Name {
    value: String,
    out: Out,
}

impl Page for Name {
    fn blocks(&self) -> Vec<Block> {
        vec![field("Name of the terminal", &self.value, "Empty: the name that the shell gives it")]
    }

    fn act(&mut self, act: Act, by: Actor) -> Result<(), String> {
        only_a_person(by)?;
        match act {
            Act::Type(_, text) => self.value = text,
            Act::Enter(_) => self.out.borrow_mut().push(Deed::Name(self.value.trim().to_owned())),
            _ => {}
        }
        Ok(())
    }
}

struct Find {
    search: Search,
    said: Rc<RefCell<(String, bool)>>,
    out: Out,
}

impl Page for Find {
    fn blocks(&self) -> Vec<Block> {
        let (said, bad) = self.said.borrow().clone();
        vec![
            field("Find in the terminal", &self.search.text, "Find"),
            Block::Buttons(vec![
                button(0, "Up", "The hit before this one", None),
                button(1, "Down", "The next hit", None),
                button(2, "Aa", "Match capital letters", Some(self.search.match_case)),
                button(3, "Word", "Whole words only", Some(self.search.whole_word)),
                button(4, ".*", "Regular expression", Some(self.search.regex)),
                button(5, "Close", "Close the find bar", None),
            ]),
            Block::Message {
                id: "terminal.sheet.hits".to_owned(),
                words: Words::new(said, if bad { Look::Bad } else { Look::Small }),
            },
        ]
    }

    fn act(&mut self, act: Act, by: Actor) -> Result<(), String> {
        only_a_person(by)?;
        let deed = match act {
            Act::Type(_, text) => {
                self.search.text = text;
                Deed::Find(self.search.clone())
            }
            // The last hit is shown first, so Enter goes up.
            Act::Enter(_) => Deed::FindNext { back: true },
            Act::Press(id) => match button_number(&id) {
                Some(0) => Deed::FindNext { back: true },
                Some(1) => Deed::FindNext { back: false },
                Some(number @ 2..=4) => {
                    let Search { match_case, whole_word, regex, .. } = &mut self.search;
                    let of = match number {
                        2 => match_case,
                        3 => whole_word,
                        _ => regex,
                    };
                    *of = !*of;
                    Deed::Find(self.search.clone())
                }
                _ => Deed::Nothing,
            },
            _ => return Ok(()),
        };
        self.out.borrow_mut().push(deed);
        Ok(())
    }
}

pub(crate) struct Sheet {
    view: PageView,
    out: Out,
    size: (f32, f32),
    /// The find bar stands at the right; the terminal stays readable beside it.
    said: Option<Rc<RefCell<(String, bool)>>>,
    /// Shows commands, folders or an address, which stay out of the accessibility tree.
    private: bool,
    pub title: String,
    /// Not drawn yet, so nothing in it has the keyboard.
    fresh: bool,
    area: Rect,
}

impl Sheet {
    fn new(title: &str, page: Box<dyn Page>, out: Out, size: (f32, f32)) -> Self {
        Self {
            view: PageView::new("terminal.sheet", title, page),
            out,
            size,
            said: None,
            private: false,
            title: title.to_owned(),
            fresh: true,
            area: Rect::default(),
        }
    }

    pub fn choose(title: &str, items: Vec<Item>) -> Self {
        let out = Out::default();
        let rows = items.len().clamp(3, ROWS);
        let page = Choose {
            title: title.to_owned(),
            shown: Rc::new((0..items.len()).collect()),
            items: Rc::new(items),
            typed: String::new(),
            at: 0,
            out: out.clone(),
        };
        Self::new(title, Box::new(page), out, (520.0, 72.0 + 24.0 * rows as f32))
    }

    pub fn question(text: String, answers: Vec<(&str, Deed)>) -> Self {
        let out = Out::default();
        let lines = text.lines().map(|line| 1 + line.chars().count() / 60).sum::<usize>();
        let answers = answers.into_iter().map(|(label, deed)| (label.to_owned(), deed)).collect();
        let page = Question { text, answers, out: out.clone() };
        Self::new("Question", Box::new(page), out, (460.0, 76.0 + 20.0 * lines as f32))
    }

    pub fn name(value: String) -> Self {
        let out = Out::default();
        let page = Name { value, out: out.clone() };
        Self::new("Name of the terminal", Box::new(page), out, (460.0, 60.0))
    }

    pub fn find(text: String) -> Self {
        let (out, said) = (Out::default(), Rc::default());
        let search = Search { text, ..Search::default() };
        // What was selected is searched at once.
        out.borrow_mut().push(Deed::Find(search.clone()));
        let page = Find { search, said: Rc::clone(&said), out: out.clone() };
        let sheet = Self::new("Find in the terminal", Box::new(page), out, (440.0, 124.0));
        Self { said: Some(said), private: true, ..sheet }
    }

    pub fn private(self) -> Self {
        Self { private: true, ..self }
    }

    pub fn is_find(&self) -> bool {
        self.said.is_some()
    }

    /// What the find bar says about the hits.
    pub fn say(&self, text: String, bad: bool) {
        if let Some(said) = &self.said {
            *said.borrow_mut() = (text, bad);
        }
    }

    pub fn take(&self) -> Vec<Deed> {
        std::mem::take(&mut *self.out.borrow_mut())
    }

    /// Draws it at the top of this room.
    pub fn draw(&mut self, room: Rect, focused: bool, frame: &mut PartFrame<'_>) {
        let (width, height) = (self.size.0.min(room.w() - 16.0).max(1.0), self.size.1.min(room.h() - 8.0).max(1.0));
        let x = if self.is_find() { room.x1 - width - 16.0 } else { room.x0 + (room.w() - width) / 2.0 };
        self.area = Rect::xywh(x.round().max(0.0), room.y0 + 4.0, width, height);
        let radius = frame.design.metric(M::RadiusR2Field);
        let shadow = Rgba8 { r: 0, g: 0, b: 0, a: 110 };
        frame.list.push(Prim::Shadow { rect: self.area, radius, offset_y: 4.0, blur: 16.0, color: shadow });
        let start = frame.list.items.len();
        self.view.draw(self.area, focused, frame);
        if std::mem::take(&mut self.fresh) {
            self.view.enter(false);
            frame.list.items.truncate(start);
            self.view.draw(self.area, focused, frame);
        }
        let border = Some(Border { width: 1.0, color: frame.design.color(ColorToken::EdgeControl) });
        frame.list.push(Prim::RRect { rect: self.area, radius: 0.0, fill: Rgba8 { r: 0, g: 0, b: 0, a: 0 }, border });
    }

    pub fn contains(&self, at: kumihimo_ui::geom::Point) -> bool {
        self.area.contains(at)
    }

    /// False: it closes now.
    pub fn input(&mut self, input: &PartInput<'_>, context: &mut PartContext<'_>) -> bool {
        let taken = self.view.input(input, context);
        taken || !matches!(input, PartInput::Key { key: Some(Key::Escape), .. })
    }

    pub fn text_focus(&self) -> Option<PartText> {
        self.view.text_focus()
    }

    /// False when it is private; the part then only tells its title.
    pub fn accessibility(&self, tree: &mut PartTree) {
        if !self.private {
            self.view.accessibility(tree);
        }
    }

    pub fn is_private(&self) -> bool {
        self.private
    }

    pub fn action(&mut self, action: &PartAction<'_>, context: &mut PartContext<'_>) -> bool {
        self.view.action(action, context)
    }
}
