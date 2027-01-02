//! One of many, above the text: typing makes the list shorter, Enter takes the chosen row, Escape leaves it.

use std::cell::RefCell;
use std::rc::Rc;

use handshake_code_documents::Actor;
use handshake_page_view::{Act, Block, Field, List, Look, Page, PageView, Row, Words};
use handshake_shell_part::PartFrame;
use kumihimo_ui::geom::{Point, Rect};

const FIELD: &str = "text.pick.search";
const ROWS: &str = "text.pick.rows";
/// How many rows are seen at once.
const SHOWN: usize = 14;
const WIDTH: f32 = 480.0;

/// What is offered for what was typed, if that means something.
type Read = Box<dyn Fn(&str) -> Option<String>>;

struct Choices {
    title: String,
    /// Without it, typing makes the list shorter.
    read: Option<Read>,
    options: Rc<Vec<String>>,
    search: Rc<RefCell<String>>,
    /// The numbers of the options that fit what was typed.
    fitting: Rc<Vec<usize>>,
    at: usize,
    picked: Rc<RefCell<Option<(usize, Actor)>>>,
}

impl Choices {
    fn pick(&self, row: usize, by: Actor) {
        if let Some(option) = self.fitting.get(row) {
            *self.picked.borrow_mut() = Some((*option, by));
        }
    }
}

/// Every word that was typed is somewhere in it.
fn fits(option: &str, search: &str) -> bool {
    let option = option.to_lowercase();
    search.to_lowercase().split_whitespace().all(|word| option.contains(word))
}

impl Page for Choices {
    fn blocks(&self) -> Vec<Block> {
        let (options, fitting) = (Rc::clone(&self.options), Rc::clone(&self.fitting));
        let row = move |at: usize| {
            let text = fitting.get(at).and_then(|option| options.get(*option)).cloned().unwrap_or_default();
            Row { words: vec![Words::new(text, Look::Normal)], ..Row::default() }
        };
        let field = Field {
            id: FIELD.to_owned(),
            name: self.title.clone(),
            value: self.search.borrow().clone(),
            hint: self.title.clone(),
            error: None,
        };
        let rows = self.fitting.len();
        let list = List {
            id: ROWS.to_owned(),
            name: self.title.clone(),
            rows,
            selected: (rows > 0).then_some(self.at),
            shown: SHOWN.min(rows.max(1)),
            field: Some(FIELD.to_owned()),
            row: Rc::new(row),
        };
        vec![Block::Field(field), Block::List(list)]
    }

    fn act(&mut self, act: Act, by: Actor) -> Result<(), String> {
        match act {
            Act::Type(_, search) => {
                if let Some(read) = &self.read {
                    self.options = Rc::new(read(&search).into_iter().collect());
                }
                let options = self.options.iter().enumerate();
                let fitting = options.filter(|(_, option)| self.read.is_some() || fits(option, &search));
                self.fitting = Rc::new(fitting.map(|(at, _)| at).collect());
                self.at = 0;
                *self.search.borrow_mut() = search;
            }
            Act::Enter(_) => self.pick(self.at, by),
            Act::Pick(_, row) => self.pick(row, by),
            Act::Move(_, row) => self.at = row,
            _ => {}
        }
        Ok(())
    }
}

pub(crate) struct Picker {
    pub view: PageView,
    /// The keyboard is in its field. That is drawn first.
    is_entered: bool,
    area: Rect,
    typed: Rc<RefCell<String>>,
    picked: Rc<RefCell<Option<(usize, Actor)>>>,
}

impl Picker {
    pub fn new(title: &str, options: Vec<String>, now: Option<usize>) -> Self {
        Self::with(title, options, now, None)
    }

    /// Offers what `read` makes of the typed text.
    pub fn reading(title: &str, read: Read) -> Self {
        Self::with(title, Vec::new(), None, Some(read))
    }

    fn with(title: &str, options: Vec<String>, now: Option<usize>, read: Option<Read>) -> Self {
        let (picked, typed) = (Rc::default(), Rc::default());
        let choices = Choices {
            title: title.to_owned(),
            fitting: Rc::new((0..options.len()).collect()),
            options: Rc::new(options),
            search: Rc::clone(&typed),
            read,
            at: now.unwrap_or(0),
            picked: Rc::clone(&picked),
        };
        Self { view: PageView::new("text.pick", title, Box::new(choices)), is_entered: false, area: Rect::default(), typed, picked }
    }

    /// Above the text, in the middle of `area`.
    pub fn draw(&mut self, area: Rect, focused: bool, frame: &mut PartFrame<'_>) {
        let wide = WIDTH.min(area.w());
        let wanted = if self.is_entered { self.view.height() } else { area.h() };
        let place = Rect::xywh(area.x0 + (area.w() - wide) / 2.0, area.y0, wide, wanted.min(area.h()));
        self.area = place;
        let before = frame.list.items.len();
        self.view.draw(place, focused, frame);
        if !self.is_entered {
            self.is_entered = true;
            self.view.enter(false);
            frame.list.items.truncate(before);
            self.draw(area, focused, frame);
        }
    }

    pub fn contains(&self, at: Point) -> bool {
        self.area.contains(at)
    }

    pub fn typed(&self) -> String {
        self.typed.borrow().clone()
    }

    /// The number of the option that was taken.
    pub fn take(&self) -> Option<(usize, Actor)> {
        self.picked.borrow_mut().take()
    }
}
