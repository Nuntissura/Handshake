//! The list of comments with a tag such as TODO.

use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::Arc;

use handshake_code_documents::OpenFiles;
use handshake_code_editor_folder_search::FolderSearch;
use handshake_code_editor_todo_comments::{Tags, Todo};
use handshake_code_tools::Wake;
use handshake_page_view::{Act, Actor, Block, Look, Page, Row, Wish, Words};
use handshake_search_rows::{button, field, list, many, toggle};
use handshake_shell_part::shortcuts::Command;
use handshake_shell_part::{OpenTarget, PartWaker};
use serde_json::Value;

use crate::common::Rules;

pub const PART: &str = "todos";
const FILTER: &str = "todos.filter";
/// Before the place of a tag in the chosen tags: the tag itself may have capitals and signs, which an id cannot have.
const TAG: &str = "todos.tag.";
const AGAIN: &str = "todos.again";
const STATUS: &str = "todos.status";
const LIST: &str = "todos.list";

pub struct TodoList {
    files: OpenFiles,
    rules: Rules,
    wake: Wake,
    tags: Tags,
    /// A search for each opened folder.
    searches: Vec<FolderSearch>,
    /// What was searched: after another folder is opened it is searched again.
    folders: Vec<std::path::PathBuf>,
    todos: Vec<Todo>,
    filter: String,
    /// Only comments with this tag.
    tag: Option<String>,
    rows: Rc<Vec<Row>>,
    targets: Vec<OpenTarget>,
    error: Option<String>,
    wishes: Vec<Wish>,
}

impl TodoList {
    pub fn new(files: OpenFiles, rules: Rules) -> Self {
        Self {
            files,
            rules,
            wake: Wake::default(),
            tags: Tags::default(),
            searches: Vec::new(),
            folders: Vec::new(),
            todos: Vec::new(),
            filter: String::new(),
            tag: None,
            rows: Rc::default(),
            targets: Vec::new(),
            error: None,
            wishes: Vec::new(),
        }
    }

    fn search(&mut self) {
        self.searches.clear();
        self.error = None;
        self.folders = self.files.folders();
        for root in self.folders.clone() {
            let rules = (self.rules)();
            self.tags = rules.tags.clone();
            let Some(query) = self.tags.query() else {
                self.error = Some("The settings have no word that marks a comment.".to_owned());
                break;
            };
            let wake = self.wake.clone();
            let mut search = FolderSearch::new(Arc::new(move || wake.wake()));
            match search.search(&rules.scope(root), &query) {
                Ok(()) => self.searches.push(search),
                Err(error) => self.error = Some(error),
            }
        }
        self.read();
    }

    fn read(&mut self) {
        self.todos = self.searches.iter().flat_map(|search| self.tags.read(search.found())).collect();
        self.list();
    }

    fn list(&mut self) {
        let wanted = self.filter.to_lowercase();
        let is_wanted = |todo: &&Todo| {
            self.tag.as_ref().is_none_or(|tag| *tag == todo.tag)
                && (wanted.is_empty()
                    || [&todo.text, &todo.who, &todo.name].iter().any(|own| own.to_lowercase().contains(&wanted)))
        };
        let (mut rows, mut targets, mut file) = (Vec::new(), Vec::new(), None);
        for todo in self.todos.iter().filter(is_wanted) {
            if file != Some(&todo.path) {
                file = Some(&todo.path);
                rows.push(Row { words: vec![Words::new(todo.name.clone(), Look::Strong)], ..Row::default() });
                targets.push(OpenTarget::File { path: todo.path.clone(), line: None, column: None });
            }
            let mut words = vec![
                Words::new(format!("{}  ", todo.line + 1), Look::Quiet),
                Words::new(format!("{}  ", todo.tag), Look::Strong),
            ];
            if !todo.who.is_empty() {
                words.push(Words::new(format!("{}: ", todo.who), Look::Quiet));
            }
            words.push(Words::new(todo.text.clone(), Look::Normal));
            rows.push(Row { words, level: 1, ..Row::default() });
            let line = u32::try_from(todo.line + 1).ok();
            targets.push(OpenTarget::File { path: todo.path.clone(), line, column: None });
        }
        self.rows = Rc::new(rows);
        self.targets = targets;
    }

    fn status(&self) -> Words {
        let shown = self.rows.iter().filter(|row| row.level > 0).count();
        match &self.error {
            Some(error) => Words::new(error.clone(), Look::Bad),
            None if self.folders.is_empty() => Words::new("Open a folder first.", Look::Quiet),
            None if self.searches.iter().any(FolderSearch::busy) => {
                Words::new(format!("Searching: {} so far.", many(shown, "comment", "comments")), Look::Busy)
            }
            None if self.searches.iter().any(FolderSearch::unfinished) => {
                Words::new(format!("{}. There are more.", many(shown, "comment", "comments")), Look::Quiet)
            }
            None => Words::new(many(shown, "comment", "comments"), Look::Quiet),
        }
    }
}

impl Page for TodoList {
    fn started(&mut self, waker: PartWaker) {
        self.wake.set(waker);
    }

    fn person_left(&mut self) {
        *self = Self { wake: self.wake.clone(), ..Self::new(self.files.clone(), Rc::clone(&self.rules)) };
    }

    fn blocks(&self) -> Vec<Block> {
        let mut count = BTreeMap::<&str, usize>::new();
        self.todos.iter().for_each(|todo| *count.entry(&todo.tag).or_default() += 1);
        let tag = |(tag, count): (&str, usize)| {
            let at = self.tags.all().iter().position(|own| own == tag)?;
            let name = format!("Only {tag}");
            Some(toggle(&format!("{TAG}{at}"), &format!("{tag} {count}"), &name, self.tag.as_deref() == Some(tag)))
        };
        let mut buttons: Vec<_> = count.into_iter().filter_map(tag).collect();
        buttons.push(button(AGAIN, "Search again", None));
        let mut blocks = vec![
            field(FILTER, "Only comments with", &self.filter, "Words, a name or a file"),
            Block::Buttons(buttons),
            Block::Message { id: STATUS.to_owned(), words: self.status() },
        ];
        if !self.rows.is_empty() {
            blocks.push(list(LIST, "Comments", Rc::clone(&self.rows), None, 0));
        }
        blocks
    }

    fn act(&mut self, act: Act, _by: Actor) -> Result<(), String> {
        match act {
            Act::Type(id, text) if id == FILTER => {
                self.filter = text;
                self.list();
            }
            Act::Press(id) if id == AGAIN => self.search(),
            Act::Press(id) => {
                let at = id.strip_prefix(TAG).and_then(|at| at.parse::<usize>().ok());
                if let Some(tag) = at.and_then(|at| self.tags.all().get(at)) {
                    self.tag = (self.tag.as_ref() != Some(tag)).then(|| tag.clone());
                    self.list();
                }
            }
            Act::Pick(id, row) if id == LIST => {
                self.wishes.extend(self.targets.get(row).cloned().map(Wish::Open));
            }
            _ => {}
        }
        Ok(())
    }

    fn runs(&self) -> &[&'static str] {
        &["show_todos"]
    }

    fn run(&mut self, command: &'static Command, _args: Option<&Value>, _by: Actor) -> bool {
        let is_own = command.name == "show_todos";
        if is_own {
            self.search();
            self.wishes.extend([Wish::Show(PART), Wish::Focus(FILTER.to_owned())]);
        }
        is_own
    }

    /// Runs only while the part is shown, so the folder is not searched for nobody.
    fn update(&mut self) {
        if self.files.folders() != self.folders {
            self.search();
        }
        let mut news = false;
        for search in &mut self.searches {
            news |= search.poll();
            self.error = search.take_error().or(self.error.take());
        }
        if news {
            self.read();
        }
    }

    fn wishes(&mut self) -> Vec<Wish> {
        std::mem::take(&mut self.wishes)
    }
}
