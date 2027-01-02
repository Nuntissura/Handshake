//! The page as a part of the window: it also needs the backend and the clipboard.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use handshake_page_view::{Act, Actor, Block, Page, PageView, Wish};
use handshake_shell_part::shortcuts::{Command, Context};
use handshake_shell_part::{OpenTarget, Part, PartAction, PartContext, PartFrame, PartInput, PartText, PartTree, PartWaker};
use serde_json::Value;

use crate::page::Search;
use crate::Given;

pub const ID: &str = "note-search";

type Shared = Rc<RefCell<Search>>;

pub struct NoteSearch {
    search: Shared,
    view: PageView,
}

impl NoteSearch {
    pub fn new(given: Given) -> Self {
        let search = Rc::new(RefCell::new(Search::new(given)));
        let page = OnPage(search.clone());
        Self { search, view: PageView::new("note-search.view", "Search in notes", Box::new(page)) }
    }

    /// The clipboard can only be written while something of the person is handled.
    fn copy(&self, context: &PartContext<'_>) {
        let text = self.search.borrow_mut().take_copy();
        if let Some(text) = text {
            let done = context.copy(&text);
            self.search.borrow_mut().copied(done);
        }
    }
}

struct OnPage(Shared);

impl Page for OnPage {
    fn blocks(&self) -> Vec<Block> {
        self.0.borrow().blocks()
    }

    fn act(&mut self, act: Act, _by: Actor) -> Result<(), String> {
        self.0.borrow_mut().act(act);
        Ok(())
    }

    fn update(&mut self) {
        self.0.borrow_mut().update();
    }

    fn again(&self) -> Option<Duration> {
        self.0.borrow().again()
    }

    fn wishes(&mut self) -> Vec<Wish> {
        self.0.borrow_mut().take_wishes()
    }

    fn carries(&self, list: &str, row: usize) -> Option<OpenTarget> {
        self.0.borrow().carries(list, row)
    }

    fn runs(&self) -> &[&'static str] {
        &["show_note_search"]
    }

    fn key_context(&self) -> Context {
        let mut context = Context::default();
        context.set("noteSearchFocus", handshake_shell_part::shortcuts::Value::Yes);
        context
    }

    fn run(&mut self, command: &'static Command, _args: Option<&Value>, _by: Actor) -> bool {
        let is_it = command.name == "show_note_search";
        if is_it {
            self.0.borrow_mut().begin();
        }
        is_it
    }
}

impl Part for NoteSearch {
    fn id(&self) -> &'static str {
        ID
    }

    fn title(&self) -> String {
        "Search in notes".to_owned()
    }

    fn started(&mut self, waker: PartWaker) {
        self.view.started(waker);
    }

    fn backend_changed(&mut self, context: &mut PartContext<'_>) {
        self.search.borrow_mut().backend(context.backend);
    }

    fn person_left(&mut self) {
        self.search.borrow_mut().person_left();
        self.view.person_left();
    }

    fn draw(&mut self, frame: &mut PartFrame<'_>) {
        self.view.draw(frame.area(), frame.focused, frame);
    }

    fn runs(&self) -> &[&'static str] {
        self.view.runs()
    }

    fn run(&mut self, command: &'static Command, args: Option<&Value>, context: &mut PartContext<'_>) -> bool {
        self.view.run(command, args, context)
    }

    fn key_context(&self) -> Context {
        self.view.key_context()
    }

    fn input(&mut self, input: &PartInput<'_>, context: &mut PartContext<'_>) {
        self.view.input(input, context);
        self.copy(context);
    }

    fn text_focus(&self) -> Option<PartText> {
        self.view.text_focus()
    }

    fn accessibility(&self, tree: &mut PartTree) {
        self.view.accessibility(tree);
    }

    fn action(&mut self, action: &PartAction<'_>, context: &mut PartContext<'_>) {
        self.view.action(action, context);
        self.copy(context);
    }
}
